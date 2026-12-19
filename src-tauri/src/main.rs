//! wcu GUI（Tauri 2）入口：把核心库的检测 / 搜索 / 下载 / 校验 / 安装能力
//! 暴露为前端可调用的 command。长任务在阻塞线程池执行，进度经事件推给前端。
//!
//! 线程约定：WUA COM 的 STA 约束要求 COM 来源在同一线程内创建并使用，
//! 因此每个任务的 `spawn_blocking` 内部自行 `build_source`，绝不跨线程复用。
//!
//! 事件约定：`download-progress`（节流快照）与 `download-done`（校验完成，
//! 含缓存命中）由后端推送；任务的最终成败由 command 的返回值表达
//! （`Err` → 前端 promise reject），错误不经事件通道。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::{Datelike, Local, Utc};
use serde_json::{Value, json};
use tauri::Emitter;

use wcu::catalog::{Arch, SearchCriteria, SourceKind, build_source, filter};
use wcu::detect;
use wcu::download;
use wcu::install;
use wcu::paths;
use wcu::state::State;
use wcu::verify;
use wcu::version_map;
use windows_cumulative_updater as wcu;

/// 单任务闸：同一时间只允许一个下载 / 安装任务（前端按钮另有禁用态兜底）。
static JOB_BUSY: AtomicBool = AtomicBool::new(false);

fn err_s<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

fn parse_source(s: &str) -> SourceKind {
    match s {
        "com" => SourceKind::Com,
        "http" => SourceKind::Http,
        _ => SourceKind::Auto,
    }
}

/// 与 CLI 相同的搜索窗口起点：当月 1 日。
fn month_start() -> chrono::NaiveDate {
    let today = Local::now().date_naive();
    today.with_day(1).unwrap_or(today)
}

fn make_criteria(
    target: &'static wcu::version_map::VersionTarget,
    arch: Arch,
    allow_preview: bool,
    kb: Option<u32>,
) -> SearchCriteria {
    SearchCriteria {
        target,
        arch,
        allow_preview,
        kb,
        month_start: month_start(),
    }
}

/// 启动时的一次性状态：系统信息、持久化状态、数据目录与权限事实。
#[tauri::command]
fn boot_state() -> Result<Value, String> {
    let sys = detect::detect_system().map_err(err_s)?;
    let supported = version_map::target_for(&sys.display_version, sys.build_number);
    let state = State::load();
    Ok(json!({
        "system": {
            "displayVersion": sys.display_version,
            "build": sys.full_build(),
            "arch": sys.arch,
            "editionId": sys.edition_id,
            "productFamily": supported.map_or("", |t| t.product_family),
            "supported": supported.is_some(),
        },
        "state": state,
        "downloadsDir": paths::downloads_dir().map_err(err_s)?.display().to_string(),
        "logsDir": paths::logs_dir().map_err(err_s)?.display().to_string(),
        "isElevated": detect::is_elevated().unwrap_or(false),
        "rebootPending": detect::reboot_pending().unwrap_or(false),
    }))
}

/// 搜索 Catalog 候选（不改动任何本地状态）。
#[tauri::command]
async fn search_candidates(source: String, allow_preview: bool) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || search_job(&source, allow_preview))
        .await
        .map_err(|e| format!("搜索任务异常退出: {e}"))?
}

fn search_job(source: &str, allow_preview: bool) -> Result<Value, String> {
    let sys = detect::detect_system().map_err(err_s)?;
    let target =
        version_map::require_target(&sys.display_version, sys.build_number).map_err(err_s)?;
    let criteria = make_criteria(target, sys.arch, allow_preview, None);
    let src = build_source(parse_source(source)).map_err(err_s)?;
    let entries = filter::filter_entries(src.search(&criteria).map_err(err_s)?, &criteria);
    let best = filter::pick_latest(&entries).cloned();
    Ok(json!({
        "source": src.name(),
        "entries": entries,
        "best": best,
    }))
}

/// 下载（命中已验证缓存则跳过）+ 校验；`then_install` 为 true 时继续静默安装。
fn fetch_job(
    app: &tauri::AppHandle,
    kb: Option<u32>,
    source: &str,
    connections: usize,
    allow_preview: bool,
    then_install: bool,
) -> Result<Value, String> {
    let sys = detect::detect_system().map_err(err_s)?;
    let target =
        version_map::require_target(&sys.display_version, sys.build_number).map_err(err_s)?;
    let criteria = make_criteria(target, sys.arch, allow_preview, kb);
    let src = build_source(parse_source(source)).map_err(err_s)?;
    let entries = filter::filter_entries(src.search(&criteria).map_err(err_s)?, &criteria);
    let best = filter::pick_latest(&entries)
        .ok_or_else(|| format!("Catalog 上没有匹配的累积更新（来源 {}）", src.name()))?
        .clone();
    let kb = best.kb;

    let state = State::load();
    let dir = paths::downloads_dir().map_err(err_s)?;
    let dest = dir.join(format!("KB{kb}.msu"));

    // 已有通过校验的本地缓存 → 跳过下载，直接复用
    let cached = state.verified_hash(kb).is_some_and(|pin| {
        dest.exists() && verify::sha256_file(&dest).is_ok_and(|sha| sha == pin.sha256)
    });

    let dl = if cached {
        let v = verify::verify_msu(&dest, kb, &state).map_err(err_s)?;
        if !then_install {
            let _ = app.emit(
                "download-done",
                json!({
                    "kb": kb, "cached": true,
                    "path": dest.display().to_string(),
                    "sha256": v.sha256, "signer": v.signer, "sizeBytes": v.size_bytes,
                }),
            );
        }
        download::DownloadResult {
            path: dest,
            sha256: v.sha256.clone(),
            size_bytes: v.size_bytes,
        }
    } else {
        let urls = src.download_urls(&best).map_err(err_s)?;
        let connections = connections.clamp(1, 16);
        let emitter = Arc::new(app.clone());
        let callback: download::ProgressCallback = Arc::new(move |snap| {
            let _ = emitter.emit("download-progress", snap);
        });
        let dl = download::download_msu_with_report(&best, &urls, &dir, connections, callback)
            .map_err(err_s)?;
        let v = verify::verify_msu(&dl.path, kb, &state).map_err(err_s)?;
        let mut state = State::load();
        state.record_verified(kb, v.sha256.clone(), v.size_bytes);
        state.last_check = Some(Utc::now().to_rfc3339());
        state.save().map_err(err_s)?;
        if !then_install {
            let _ = app.emit(
                "download-done",
                json!({
                    "kb": kb, "cached": false,
                    "path": dl.path.display().to_string(),
                    "sha256": v.sha256, "signer": v.signer, "sizeBytes": v.size_bytes,
                }),
            );
        }
        download::DownloadResult {
            path: dl.path,
            sha256: v.sha256,
            size_bytes: v.size_bytes,
        }
    };

    if !then_install {
        return Ok(json!({ "started": true, "cached": cached, "kb": kb }));
    }

    let outcome = install::install_msu(&dl.path).map_err(err_s)?;
    let mut state = State::load();
    state.last_installed_kb = Some(kb);
    state.save().map_err(err_s)?;
    let reboot_pending = detect::reboot_pending().unwrap_or(false);
    Ok(json!({
        "started": true, "cached": cached, "kb": kb,
        "outcome": outcome, "rebootPending": reboot_pending,
    }))
}

/// 开始下载并校验最新（或指定 KB）累积更新；进度与完成走事件。
#[tauri::command]
async fn start_download(
    kb: Option<u32>,
    source: String,
    connections: usize,
    allow_preview: bool,
    app: tauri::AppHandle,
) -> Result<Value, String> {
    if JOB_BUSY.swap(true, Ordering::SeqCst) {
        return Ok(json!({ "started": false, "reason": "已有任务进行中，请等待其完成" }));
    }
    let app_for_task = app.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        let out = fetch_job(
            &app_for_task,
            kb,
            &source,
            connections,
            allow_preview,
            false,
        );
        JOB_BUSY.store(false, Ordering::SeqCst);
        out
    })
    .await
    .map_err(|e| {
        JOB_BUSY.store(false, Ordering::SeqCst);
        format!("下载任务异常退出: {e}")
    })?;
    if let Err(msg) = &result {
        let _ = app.emit("download-error", json!({ "message": msg }));
    }
    result
}

/// 下载（若需要）并静默安装；需要管理员权限，永不自动重启。
#[tauri::command]
async fn start_install(
    kb: Option<u32>,
    source: String,
    connections: usize,
    allow_preview: bool,
    app: tauri::AppHandle,
) -> Result<Value, String> {
    if !detect::is_elevated().unwrap_or(false) {
        return Err(
            "install 需要管理员权限：请以管理员身份运行 wcu 后重试（本工具不会自行提权）"
                .to_string(),
        );
    }
    if JOB_BUSY.swap(true, Ordering::SeqCst) {
        return Ok(json!({ "started": false, "reason": "已有任务进行中，请等待其完成" }));
    }
    let app_for_task = app.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        let out = fetch_job(&app_for_task, kb, &source, connections, allow_preview, true);
        JOB_BUSY.store(false, Ordering::SeqCst);
        out
    })
    .await
    .map_err(|e| {
        JOB_BUSY.store(false, Ordering::SeqCst);
        format!("安装任务异常退出: {e}")
    })?;
    if let Err(msg) = &result {
        let _ = app.emit("install-error", json!({ "message": msg }));
    }
    result
}

/// 把 GUI 设置写入 state.json（对应 CLI 全局参数）。
#[tauri::command]
fn save_settings(
    source: Option<String>,
    connections: Option<usize>,
    allow_preview: Option<bool>,
) -> Result<Value, String> {
    let mut state = State::load();
    if let Some(s) = source {
        let v = s.to_lowercase();
        if v != "auto" && v != "com" && v != "http" {
            return Err("source 只允许 auto / com / http".to_string());
        }
        state.settings.source = Some(v);
    }
    if let Some(c) = connections {
        // 与 CLI 消费端一致的范围；防异常值落盘
        state.settings.connections = Some(c.clamp(1, 16));
    }
    if let Some(p) = allow_preview {
        state.settings.allow_preview = Some(p);
    }
    state.save().map_err(err_s)?;
    Ok(json!({ "saved": true }))
}

/// Windows 系统工具的绝对路径（避免 PATH / 应用目录劫持，
/// 与 install.rs 的 wusa_path 同一纪律）。
fn system_tool(relative: &str) -> Result<PathBuf, String> {
    let root =
        std::env::var_os("SystemRoot").ok_or_else(|| "环境变量 SystemRoot 未设置".to_string())?;
    Ok(PathBuf::from(root).join(relative))
}

/// 打开应用数据目录（downloads / logs）。
/// 白名单为精确匹配后端自己算出的两个已知目录——不做任何词法前缀
/// 比较，`..`、junction、编码变体一律落到匹配失败。
#[tauri::command]
fn open_data_dir(dir: String) -> Result<Value, String> {
    let allowed = [
        paths::downloads_dir().map_err(err_s)?,
        paths::logs_dir().map_err(err_s)?,
    ];
    let target = PathBuf::from(&dir);
    if !allowed.iter().any(|p| p == &target) {
        return Err("只允许打开 downloads 或 logs 数据目录".to_string());
    }
    Command::new(system_tool("explorer.exe")?)
        .arg(target)
        .spawn()
        .map_err(err_s)?;
    Ok(json!({ "ok": true }))
}

/// 用户在确认对话框里点了「重启」——由人触发的系统重启。
#[tauri::command]
fn reboot_now() -> Result<Value, String> {
    Command::new(system_tool("System32\\shutdown.exe")?)
        .args(["/r", "/t", "0"])
        .spawn()
        .map_err(err_s)?;
    Ok(json!({ "ok": true }))
}

fn main() {
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![
            boot_state,
            search_candidates,
            start_download,
            start_install,
            save_settings,
            open_data_dir,
            reboot_now,
        ])
        .run(tauri::generate_context!())
        .expect("Tauri 应用启动失败");
}
