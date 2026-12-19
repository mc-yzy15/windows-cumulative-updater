//! 从微软官方域名下载安装包：多线程分段下载（aria2 思路，纯 Rust 实现）。
//!
//! 安全原则「只用官方源」在这里强制执行：任何不在白名单域的 URL
//!（含重定向目标）直接拒绝；http 一律升级为 https。
//!
//! 下载策略：
//! 1. 先用 `Range: bytes=0-0` 探测 CDN 是否支持断点范围请求；
//! 2. 支持则把文件切成 N 段，`std::thread` 并行下载，每段独立写入自己的
//!    文件偏移；单段断流只影响该段，重试只补该段；
//! 3. 每段的进度持久化在 `.msu.meta`（JSON），进程重启后可续传；
//! 4. 全部段完成后对整个文件重算 SHA256，再改名就位；
//! 5. 服务器不支持 Range 时回退单流下载（同样带重试）。

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use indicatif::{ProgressBar, ProgressStyle};
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::catalog::CatalogEntry;
use crate::{Error, Result};

/// 并行分段数的上限。
const MAX_SEGMENTS: usize = 8;
/// 低于该大小的文件不分段（分段管理成本大于收益）。
const MIN_SEGMENT_SIZE: u64 = 16 * 1024 * 1024;
/// 单个分段的重试次数。微软 CDN / 代理链路偶发中途断开，
/// 每次重试都从该段已下载的字节处续传。
const SEGMENT_ATTEMPTS: u32 = 8;
/// 重试退避的上限（毫秒）。
const MAX_BACKOFF_MS: u64 = 15_000;
/// 流式读写的块大小。
const CHUNK_SIZE: usize = 256 * 1024;

/// 下载结果。
#[derive(Debug, serde::Serialize)]
pub struct DownloadResult {
    pub path: PathBuf,
    pub sha256: String,
    pub size_bytes: u64,
}

/// GUI 侧消费的下载进度快照（Tauri 事件负载）。
#[derive(Debug, Clone, Serialize)]
pub struct ProgressSnapshot {
    pub kb: u32,
    pub total_bytes: u64,
    pub downloaded_bytes: u64,
    pub overall_pct: f64,
    pub speed_bps: f64,
    /// 本次是否从 `.msu.meta` 断点续传。
    pub resumed: bool,
    pub segments: Vec<SegmentSnapshot>,
}

/// 单个分段的进度快照。
#[derive(Debug, Clone, Serialize)]
pub struct SegmentSnapshot {
    pub index: usize,
    pub done: u64,
    pub len: u64,
    pub finished: bool,
}

/// 进度回调：GUI 把快照推给前端事件循环。
pub type ProgressCallback = Arc<dyn Fn(&ProgressSnapshot) + Send + Sync>;

/// GUI 回调的节流间隔（前端重绘频率足够，事件洪峰会被吸收）。
const GUI_EMIT_INTERVAL: Duration = Duration::from_millis(120);

/// 下载进度上报目标：CLI 画 indicatif 进度条，GUI 走回调（120 ms 节流）。
#[allow(clippy::struct_field_names)] // seg_meta / seg_done 语义上就是同一分段的两个视图
pub struct ProgressReporter {
    kb: u32,
    /// CLI 模式的进度条；在 `begin` 拿到实际总长后创建。
    tui: Option<ProgressBar>,
    /// GUI 模式的回调。
    cb: Option<ProgressCallback>,
    total: AtomicU64,
    resumed: AtomicBool,
    started: Instant,
    /// (段号, 段长)，与传入的 segments 顺序一致。
    seg_meta: Mutex<Vec<(usize, u64)>>,
    /// 段号 → 已就位字节（由各分段 worker 更新）。
    seg_done: Mutex<HashMap<usize, u64>>,
    last_emit: Mutex<Option<Instant>>,
}

impl ProgressReporter {
    /// CLI 模式：进度条延迟到 `begin`（总长未知前无法建条）。
    pub fn tui(kb: u32) -> Self {
        Self {
            kb,
            tui: None,
            cb: None,
            total: AtomicU64::new(0),
            resumed: AtomicBool::new(false),
            started: Instant::now(),
            seg_meta: Mutex::new(Vec::new()),
            seg_done: Mutex::new(HashMap::new()),
            last_emit: Mutex::new(None),
        }
    }

    /// GUI 模式：快照经 `callback` 推送。
    pub fn gui(kb: u32, callback: ProgressCallback) -> Self {
        Self {
            cb: Some(callback),
            ..Self::tui(kb)
        }
    }

    /// 拿到总长与初始分段状态（含断点续传的既有进度）后调用。
    #[allow(clippy::option_if_let_else)] // clippy 的自动改写会与 &mut self.tui 赋值冲突（已知误报类）
    fn begin(&mut self, total: u64, resumed: bool, segments: &[SegmentState]) {
        self.total.store(total, Ordering::Relaxed);
        self.resumed.store(resumed, Ordering::Relaxed);
        let downloaded = segments.iter().map(|s| s.done).sum();
        {
            let mut meta = self
                .seg_meta
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *meta = segments.iter().map(|s| (s.index, s.len())).collect();
            let mut done = self
                .seg_done
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // 多直链重试会复用同一 reporter：换 URL 后分段从 0 开始，清掉上一轮残留
            done.clear();
            for s in segments {
                if s.done > 0 {
                    done.insert(s.index, s.done);
                }
            }
        }
        if let Some(cb) = &self.cb {
            cb(&self.snapshot(downloaded));
        } else {
            let pb = make_progress_bar(Some(total), self.kb);
            pb.set_position(downloaded);
            self.tui = Some(pb);
        }
        *self
            .last_emit
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Instant::now());
    }

    /// 分段 worker 的进度更新（每 chunk 一次；GUI 模式节流）。
    fn tick(&self, progress: &AtomicU64, seg_index: usize, seg_done: u64) {
        let downloaded = progress.load(Ordering::Relaxed);
        if let Some(pb) = &self.tui {
            pb.set_position(downloaded);
            return;
        }
        if self.cb.is_some() {
            self.seg_done
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(seg_index, seg_done);
            // 判定与更新持同一把锁，避免并发 worker 双发
            let should_emit = {
                let mut last = self
                    .last_emit
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let expired = last.map_or(true, |t| t.elapsed() >= GUI_EMIT_INTERVAL);
                if expired {
                    *last = Some(Instant::now());
                }
                expired
            };
            if should_emit {
                self.emit_force(downloaded);
            }
        }
    }

    /// 下载收尾：CLI 清除进度条，GUI 推一次无节流的终态快照。
    /// `downloaded` 传真实值（progress 原子），分段失败时不谎报 100%。
    fn finish(&self, downloaded: u64) {
        if let Some(pb) = &self.tui {
            pb.finish_and_clear();
        }
        if self.cb.is_some() {
            self.emit_force(downloaded);
        }
    }

    #[allow(clippy::cast_precision_loss)]
    fn snapshot(&self, downloaded: u64) -> ProgressSnapshot {
        let total = self.total.load(Ordering::Relaxed);
        let meta = self
            .seg_meta
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let done = self
            .seg_done
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let segments = meta
            .iter()
            .map(|(index, len)| {
                let d = done.get(index).copied().unwrap_or(0);
                SegmentSnapshot {
                    index: *index,
                    done: d,
                    len: *len,
                    finished: d >= *len,
                }
            })
            .collect();
        let pct = if total > 0 {
            (downloaded as f64 / total as f64) * 100.0
        } else {
            0.0
        };
        let secs = self.started.elapsed().as_secs_f64().max(0.001);
        ProgressSnapshot {
            kb: self.kb,
            total_bytes: total,
            downloaded_bytes: downloaded,
            overall_pct: pct.clamp(0.0, 100.0),
            speed_bps: downloaded as f64 / secs,
            resumed: self.resumed.load(Ordering::Relaxed),
            segments,
        }
    }

    fn emit_force(&self, downloaded: u64) {
        if let Some(cb) = &self.cb {
            cb(&self.snapshot(downloaded));
        }
    }
}

/// 单个分段的进度（`end` 为闭区间末字节偏移）。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct SegmentState {
    index: usize,
    start: u64,
    end: u64,
    done: u64,
}

impl SegmentState {
    fn len(&self) -> u64 {
        self.end - self.start + 1
    }

    fn is_complete(&self) -> bool {
        self.done >= self.len()
    }
}

/// 断点续传元数据，持久化为 `<KB>.msu.meta`。
#[derive(Debug, Serialize, Deserialize)]
struct DownloadMeta {
    url: String,
    total: u64,
    segments: Vec<SegmentState>,
}

/// URL 域名是否在微软官方下载白名单内。
fn is_allowed_host(url: &reqwest::Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    host.ends_with(".windowsupdate.com")
        || host == "catalog.update.microsoft.com"
        || host.ends_with(".update.microsoft.com")
        || host.ends_with(".delivery.mp.microsoft.com")
}

/// 把 http 升级为 https 并强制白名单校验。
fn normalize_url(url: &str) -> Result<reqwest::Url> {
    let mut parsed =
        reqwest::Url::parse(url).map_err(|e| Error::Download(format!("URL 解析失败: {e}")))?;
    if parsed.scheme() == "http" {
        parsed
            .set_scheme("https")
            .map_err(|()| Error::Download(format!("无法把 {parsed} 升级为 https")))?;
    }
    if parsed.scheme() != "https" {
        return Err(Error::Download(format!(
            "只允许 https 下载，实际: {parsed}"
        )));
    }
    if !is_allowed_host(&parsed) {
        return Err(Error::Download(format!(
            "拒绝非微软官方域名: {}（完整 URL: {parsed}）",
            parsed.host_str().unwrap_or("?")
        )));
    }
    Ok(parsed)
}

/// 重定向策略：目标也必须在微软官方域名白名单内。
fn redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 5 {
            return attempt.error("重定向次数过多");
        }
        let target = attempt.url().to_string();
        if !is_allowed_host(attempt.url()) {
            return attempt.error(format!("重定向离开微软官方域名: {target}"));
        }
        attempt.follow()
    })
}

fn build_download_client() -> Result<reqwest::blocking::Client> {
    let client = reqwest::blocking::Client::builder()
        // 微软 CDN（及部分代理）会省略 TLS close_notify，rustls 视为致命错误；
        // 改用 schannel（Windows 原生 TLS），对 CDN/代理链路容错性更好
        .use_native_tls()
        .connect_timeout(Duration::from_secs(30))
        // blocking 版没有单独的读超时；用宽松的整体超时兜住连接停滞，
        // 停滞触发错误后由分段续传恢复
        .timeout(Duration::from_hours(1))
        .redirect(redirect_policy())
        .build()?;
    Ok(client)
}

/// 下载条目对应的安装包并校验大小；多个候选直链依次尝试。CLI 用：画 indicatif 进度条。
pub fn download_msu(
    entry: &CatalogEntry,
    urls: &[String],
    dest_dir: &Path,
    connections: usize,
) -> Result<DownloadResult> {
    download_msu_report(
        entry,
        urls,
        dest_dir,
        connections,
        &mut ProgressReporter::tui(entry.kb),
    )
}

/// 同 [`download_msu`]，但进度经回调推给调用方（GUI 用，无终端进度条）。
pub fn download_msu_with_report(
    entry: &CatalogEntry,
    urls: &[String],
    dest_dir: &Path,
    connections: usize,
    callback: ProgressCallback,
) -> Result<DownloadResult> {
    download_msu_report(
        entry,
        urls,
        dest_dir,
        connections,
        &mut ProgressReporter::gui(entry.kb, callback),
    )
}

fn download_msu_report(
    entry: &CatalogEntry,
    urls: &[String],
    dest_dir: &Path,
    connections: usize,
    report: &mut ProgressReporter,
) -> Result<DownloadResult> {
    std::fs::create_dir_all(dest_dir)?;
    let mut last_err: Option<Error> = None;
    for url in urls {
        match download_one(url, entry, dest_dir, connections, report) {
            Ok(r) => return Ok(r),
            Err(e) => {
                tracing::warn!("下载失败 {url}: {e}");
                last_err = Some(e);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| Error::Download("没有可用的下载地址".to_string())))
}

fn download_one(
    url_str: &str,
    entry: &CatalogEntry,
    dest_dir: &Path,
    connections: usize,
    report: &mut ProgressReporter,
) -> Result<DownloadResult> {
    let url = normalize_url(url_str)?;
    let client = Arc::new(build_download_client()?);
    let dest = dest_dir.join(format!("KB{}.msu", entry.kb));
    let part = dest.with_extension("msu.part");
    let meta_path = dest.with_extension("msu.meta");

    // 已有有效 meta（同一 URL）→ 直接续传分段；否则先探测 Range 支持
    let meta = load_meta(&meta_path, url.as_str());
    let resumed = meta.is_some();
    let (total, mut segments) = match meta {
        Some(meta) => (meta.total, meta.segments),
        None => match probe_range_support(&client, &url)? {
            RangeSupport::Supported { total } => (total, split_segments(total, connections)),
            // 服务器不支持 Range：退回单流（同样带重试）
            RangeSupport::Unsupported => {
                return download_single(&client, &url, entry, &dest, &part);
            }
        },
    };

    if entry.size_bytes > 0 && total != entry.size_bytes {
        tracing::warn!(
            "Content-Range 总长 {total} 与 Catalog 记录 {} 不一致（以签名校验结果为准）",
            entry.size_bytes
        );
    }
    // 服务器报告 0 字节是病态响应（分段边界会下溢），直接拒绝
    if total == 0 {
        return Err(Error::Download("服务器报告的文件大小为 0 字节".to_string()));
    }

    // 预分配 .part 到完整大小（不存在或大小不符时重建）
    if !part.exists() || part.metadata()?.len() != total {
        let f = File::create(&part)?;
        f.set_len(total)?;
    }

    let progress = AtomicU64::new(segments.iter().map(|s| s.done).sum());
    report.begin(total, resumed, &segments);

    tracing::info!(
        "分段下载: {} 段 × {} 线程，共 {total} 字节",
        segments.len(),
        connections
    );
    run_segments_concurrently(&client, &url, &part, &mut segments, &progress, report);
    report.finish(progress.load(Ordering::Relaxed));

    let incomplete = segments.iter().filter(|s| !s.is_complete()).count();
    if incomplete > 0 {
        save_meta(&meta_path, url.as_str(), total, &segments)?;
        return Err(Error::Download(format!(
            "{incomplete} 个分段未完成，进度已保存（.msu.meta），重试将从断点续传"
        )));
    }

    // 全部段就位：整个文件重算 SHA256（分段流不能各自哈希，SHA256 必须连续）
    let sha256 = crate::verify::sha256_file(&part)?;
    std::fs::rename(&part, &dest)?;
    let _ = std::fs::remove_file(&meta_path);

    if entry.size_bytes > 0 && total != entry.size_bytes {
        tracing::warn!(
            "实际大小 {total} 与 Catalog 记录 {} 不一致（以签名校验结果为准）",
            entry.size_bytes
        );
    }
    Ok(DownloadResult {
        path: dest,
        sha256,
        size_bytes: total,
    })
}

/// 单流下载（服务器不支持 Range 时的回退路径），带重试与整体哈希。
fn download_single(
    client: &reqwest::blocking::Client,
    url: &reqwest::Url,
    entry: &CatalogEntry,
    dest: &Path,
    part: &Path,
) -> Result<DownloadResult> {
    let mut last_err: Option<Error> = None;
    for attempt in 1..=SEGMENT_ATTEMPTS {
        match try_single_stream(client, url, part) {
            Ok(size_bytes) => {
                let sha256 = crate::verify::sha256_file(part)?;
                std::fs::rename(part, dest)?;
                if entry.size_bytes > 0 && size_bytes != entry.size_bytes {
                    tracing::warn!(
                        "实际大小 {size_bytes} 与 Catalog 记录 {} 不一致（以签名校验结果为准）",
                        entry.size_bytes
                    );
                }
                return Ok(DownloadResult {
                    path: dest.to_path_buf(),
                    sha256,
                    size_bytes,
                });
            }
            Err(e) => {
                tracing::warn!("第 {attempt}/{SEGMENT_ATTEMPTS} 次下载尝试失败: {e}");
                last_err = Some(e);
                if attempt < SEGMENT_ATTEMPTS {
                    thread::sleep(backoff(attempt));
                }
            }
        }
    }
    Err(last_err.unwrap_or_else(|| Error::Download("下载重试全部失败".to_string())))
}

/// 单轮单流下载：把响应体流式写入 .part（从 0 开始，整文件粒度）。
fn try_single_stream(
    client: &reqwest::blocking::Client,
    url: &reqwest::Url,
    part: &Path,
) -> Result<u64> {
    let resp = client.get(url.clone()).send()?.error_for_status()?;
    let mut file = File::create(part)?;
    let mut chunk = alloc_chunk();
    let mut written: u64 = 0;
    let mut reader = resp;
    loop {
        let n = reader.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        file.write_all(&chunk[..n])?;
        written += n as u64;
    }
    file.flush()?;
    Ok(written)
}

/// 并发下载所有未完成分段；每个分段在 worker 内部自带重试。
fn run_segments_concurrently(
    client: &Arc<reqwest::blocking::Client>,
    url: &reqwest::Url,
    part: &Path,
    segments: &mut [SegmentState],
    progress: &AtomicU64,
    report: &ProgressReporter,
) {
    thread::scope(|scope| {
        for seg in segments.iter_mut().filter(|s| !s.is_complete()) {
            let client = Arc::clone(client);
            scope.spawn(move || {
                if let Err(e) = download_segment(&client, url, part, seg, progress, report) {
                    tracing::warn!("分段 {} 最终失败: {e}", seg.index);
                }
            });
        }
    });
}

/// 下载单个分段（`seg.done` 记录已就位字节数，重试从断点续传）。
fn download_segment(
    client: &reqwest::blocking::Client,
    url: &reqwest::Url,
    part: &Path,
    seg: &mut SegmentState,
    progress: &AtomicU64,
    report: &ProgressReporter,
) -> Result<()> {
    for attempt in 1..=SEGMENT_ATTEMPTS {
        if seg.is_complete() {
            return Ok(());
        }
        let Err(e) = stream_segment(client, url, part, seg, progress, report) else {
            return Ok(());
        };
        tracing::debug!(
            "分段 {} 第 {attempt}/{SEGMENT_ATTEMPTS} 次失败（已就位 {}/{} 字节）: {e}",
            seg.index,
            seg.done,
            seg.len()
        );
        if attempt < SEGMENT_ATTEMPTS {
            thread::sleep(backoff(attempt));
        }
    }
    Err(Error::Download(format!(
        "分段 {} 重试耗尽（已就位 {}/{} 字节）",
        seg.index,
        seg.done,
        seg.len()
    )))
}

/// 一轮分段下载：Range 请求 → 流式写入自己的文件偏移。
fn stream_segment(
    client: &reqwest::blocking::Client,
    url: &reqwest::Url,
    part: &Path,
    seg: &mut SegmentState,
    progress: &AtomicU64,
    report: &ProgressReporter,
) -> Result<()> {
    let offset = seg.start + seg.done;
    let range = format!("bytes={offset}-{}", seg.end);
    let resp = client
        .get(url.clone())
        .header(reqwest::header::RANGE, range)
        .send()?
        .error_for_status()?;
    if resp.status() != reqwest::StatusCode::PARTIAL_CONTENT {
        return Err(Error::Download(format!(
            "分段请求未返回 206（实际状态 {}）",
            resp.status()
        )));
    }
    let done_before = seg.done;
    let mut file = OpenOptions::new().write(true).open(part)?;
    file.seek(SeekFrom::Start(offset))?;
    let mut chunk = alloc_chunk();
    let mut reader = resp;
    loop {
        let n = reader.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        file.write_all(&chunk[..n])?;
        seg.done += n as u64;
        progress.fetch_add(n as u64, Ordering::Relaxed);
        report.tick(progress, seg.index, seg.done);
    }
    file.flush()?;
    let expected = seg.end - offset + 1;
    if seg.done - done_before != expected {
        return Err(Error::Download(format!(
            "分段 {} 本轮不完整（{}/{} 字节）",
            seg.index,
            seg.done - done_before,
            expected
        )));
    }
    Ok(())
}

/// 探测服务器是否支持 Range 请求，并从 Content-Range 取总大小。
fn probe_range_support(
    client: &reqwest::blocking::Client,
    url: &reqwest::Url,
) -> Result<RangeSupport> {
    let resp = client
        .get(url.clone())
        .header(reqwest::header::RANGE, "bytes=0-0")
        .send()?
        .error_for_status()?;
    if resp.status() != reqwest::StatusCode::PARTIAL_CONTENT {
        return Ok(RangeSupport::Unsupported);
    }
    let Some(content_range) = resp.headers().get(reqwest::header::CONTENT_RANGE) else {
        return Ok(RangeSupport::Unsupported);
    };
    let Ok(text) = content_range.to_str() else {
        return Ok(RangeSupport::Unsupported);
    };
    match parse_total_from_content_range(text) {
        Some(total) => Ok(RangeSupport::Supported { total }),
        None => Ok(RangeSupport::Unsupported),
    }
}

enum RangeSupport {
    Supported { total: u64 },
    Unsupported,
}

/// 解析 `Content-Range: bytes 0-0/<total>` 中的总大小。
fn parse_total_from_content_range(s: &str) -> Option<u64> {
    static RE: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"^\s*bytes\s+\d+-\d+/(\d+)\s*$").expect("静态正则必然有效")
    });
    let caps = RE.captures(s)?;
    caps[1].parse().ok()
}

/// 把 total 字节切成至多 `max_segments` 段（闭区间、无缝无重叠）。
/// 无论参数给多大，实际段数都不超过 [`MAX_SEGMENTS`]；小于
/// [`MIN_SEGMENT_SIZE`] 的文件不分段。
fn split_segments(total: u64, max_segments: usize) -> Vec<SegmentState> {
    // total/MIN_SEGMENT_SIZE + 1 >= 1，requested >= 1，故 count 恒 >= 1
    let requested = max_segments.clamp(1, MAX_SEGMENTS);
    let count = (((total / MIN_SEGMENT_SIZE) + 1) as usize).min(requested);
    let base = total / count as u64;
    let rem = total % count as u64;
    let mut segments = Vec::with_capacity(count);
    let mut start = 0u64;
    for index in 0..count {
        let len = base + u64::from((index as u64) < rem);
        segments.push(SegmentState {
            index,
            start,
            end: start + len - 1,
            done: 0,
        });
        start += len;
    }
    segments
}

fn load_meta(meta_path: &Path, url: &str) -> Option<DownloadMeta> {
    let text = std::fs::read_to_string(meta_path).ok()?;
    let meta: DownloadMeta = serde_json::from_str(&text).ok()?;
    if meta.url != url {
        tracing::info!("meta 的 URL 与本次不同，忽略旧进度");
        return None;
    }
    Some(meta)
}

fn save_meta(meta_path: &Path, url: &str, total: u64, segments: &[SegmentState]) -> Result<()> {
    let meta = DownloadMeta {
        url: url.to_string(),
        total,
        segments: segments.to_vec(),
    };
    std::fs::write(meta_path, serde_json::to_string(&meta)?)?;
    Ok(())
}

fn make_progress_bar(total: Option<u64>, kb: u32) -> ProgressBar {
    let pb = match total {
        Some(n) => ProgressBar::new(n),
        None => ProgressBar::new_spinner(),
    };
    let style = ProgressStyle::with_template(
        "{msg} [{elapsed_precise}] [{bar:30.cyan/blue}] {bytes}/{total_bytes} ({bytes_per_sec})",
    )
    .unwrap_or_else(|_| ProgressStyle::default_bar())
    .progress_chars("=>-");
    pb.set_style(style);
    pb.set_message(format!("KB{kb}"));
    pb
}

fn alloc_chunk() -> Box<[u8]> {
    vec![0u8; CHUNK_SIZE].into_boxed_slice()
}

fn backoff(attempt: u32) -> Duration {
    let ms = 500u64 << (attempt - 1).min(5);
    Duration::from_millis(ms.min(MAX_BACKOFF_MS))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url_of(s: &str) -> reqwest::Url {
        reqwest::Url::parse(s).unwrap()
    }

    #[test]
    fn allowlist_should_accept_microsoft_download_domains() {
        assert!(is_allowed_host(&url_of(
            "https://download.windowsupdate.com/a/b.msu"
        )));
        assert!(is_allowed_host(&url_of(
            "https://catalog.s.download.windowsupdate.com/c/x.msu"
        )));
        assert!(is_allowed_host(&url_of(
            "https://catalog.update.microsoft.com/Search.aspx"
        )));
        assert!(is_allowed_host(&url_of(
            "https://tlu.dl.delivery.mp.microsoft.com/file.msu"
        )));
    }

    #[test]
    fn allowlist_should_reject_non_microsoft_domains() {
        assert!(!is_allowed_host(&url_of(
            "https://evil.example.com/download.msu"
        )));
        assert!(!is_allowed_host(&url_of(
            "https://windowsupdate.com.evil.cn/x.msu"
        )));
    }

    #[test]
    fn normalize_url_should_upgrade_http_to_https() {
        let u = normalize_url("http://download.windowsupdate.com/x.msu").unwrap();
        assert_eq!(u.scheme(), "https");
    }

    #[test]
    fn normalize_url_should_reject_disallowed_and_non_https() {
        assert!(normalize_url("https://evil.example.com/x.msu").is_err());
        assert!(normalize_url("ftp://download.windowsupdate.com/x.msu").is_err());
    }

    #[test]
    fn split_segments_should_partition_range_exactly() {
        // 100MB / MIN_SEGMENT_SIZE(16MB) → 6 段候选，封顶到 4 段
        let segments = split_segments(100_000_000, 4);
        assert_eq!(segments.len(), 4);
        let mut expected_start = 0u64;
        for (i, seg) in segments.iter().enumerate() {
            assert_eq!(seg.index, i);
            assert_eq!(seg.start, expected_start, "分段应无缝衔接");
            assert_eq!(seg.done, 0);
            assert!(seg.len() >= 1);
            expected_start = seg.end + 1;
        }
        assert_eq!(expected_start, 100_000_000, "所有分段应恰好覆盖整个范围");
    }

    #[test]
    fn split_segments_should_use_single_segment_for_small_files() {
        let segments = split_segments(1_000_000, 8);
        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].start, 0);
        assert_eq!(segments[0].end, 999_999);
    }

    #[test]
    fn split_segments_should_cap_at_max_segments() {
        let segments = split_segments(1024 * 1024 * 1024, 8);
        assert_eq!(segments.len(), 8);
        assert_eq!(
            segments.iter().map(SegmentState::len).sum::<u64>(),
            1024 * 1024 * 1024
        );
    }

    #[test]
    fn parse_content_range_should_extract_total_size() {
        assert_eq!(
            parse_total_from_content_range("bytes 0-0/1033700528"),
            Some(1_033_700_528)
        );
        assert_eq!(parse_total_from_content_range("bytes */*"), None);
        assert_eq!(parse_total_from_content_range("nonsense"), None);
    }

    #[test]
    fn segment_state_should_report_completion() {
        let seg = SegmentState {
            index: 0,
            start: 0,
            end: 99,
            done: 100,
        };
        assert!(seg.is_complete());
        let partial = SegmentState {
            index: 1,
            start: 100,
            end: 199,
            done: 41,
        };
        assert!(!partial.is_complete());
    }
}
