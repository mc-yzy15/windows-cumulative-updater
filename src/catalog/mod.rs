//! Microsoft Update Catalog 数据来源与过滤。
//!
//! [`CatalogSource`] 抽象两个能力：按条件搜索更新条目、把条目解析成直链
//! 下载地址。[`com_source::ComSource`]（WUA COM API，结构化数据）与
//! [`http_source::HttpSource`]（Search.aspx / DownloadDialog.aspx 抓取）是
//! 两个实现；[`SourceKind::Auto`] 先走 COM，失败或无结果时自动回退 HTTP
//! ——目标机器的 WUA 服务经常被禁用，HTTP 兜底是设计要求而非可选项。

pub mod com_source;
pub mod filter;
pub mod http_source;

use clap::ValueEnum;

use crate::Result;
use crate::version_map::VersionTarget;

/// 处理器架构（与 Catalog 标题中的写法一一对应）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Arch {
    /// x86（32 位）。
    X86,
    /// x64。
    X64,
    /// ARM64。
    Arm64,
}

impl Arch {
    /// Catalog 标题中的架构词，如 `"x64"` / `"ARM64"`。
    pub fn as_catalog_str(self) -> &'static str {
        match self {
            Arch::X86 => "x86",
            Arch::X64 => "x64",
            Arch::Arm64 => "ARM64",
        }
    }

    /// 从 Catalog 标题中的架构词解析。
    pub fn from_catalog_str(s: &str) -> Option<Arch> {
        match s {
            "x64" => Some(Arch::X64),
            "x86" => Some(Arch::X86),
            "ARM64" => Some(Arch::Arm64),
            _ => None,
        }
    }
}

/// 一条 Catalog 更新条目。
#[derive(Debug, Clone, serde::Serialize)]
pub struct CatalogEntry {
    /// Catalog GUID（与 WUA 的 `UpdateID` 相同）。
    pub update_id: String,
    pub kb: u32,
    pub title: String,
    /// 分类（如 "Security Updates"）；COM 来源可能为空串。
    pub classification: String,
    /// 产品名；COM 来源可能为空串。
    pub product: String,
    pub last_updated: chrono::NaiveDate,
    pub size_bytes: u64,
    /// 标题解析结果。
    pub parsed: filter::ParsedTitle,
}

/// 搜索条件（由本机检测结果构造）。
#[derive(Debug, Clone)]
pub struct SearchCriteria {
    pub target: &'static VersionTarget,
    pub arch: Arch,
    /// 是否允许 Preview（“C”版）更新；默认只装安全 “B” 版。
    pub allow_preview: bool,
    /// 指定 KB 号时只搜该 KB。
    pub kb: Option<u32>,
    /// 日期检索窗口起点（当月 1 日）；HTTP 来源会向前回溯月份。
    pub month_start: chrono::NaiveDate,
}

/// Catalog 数据来源抽象。
pub trait CatalogSource {
    /// 来源名（用于日志）。
    fn name(&self) -> &'static str;
    /// 按条件搜索更新条目。
    fn search(&self, criteria: &SearchCriteria) -> Result<Vec<CatalogEntry>>;
    /// 解析条目的直链下载地址。
    fn download_urls(&self, entry: &CatalogEntry) -> Result<Vec<String>>;
}

/// 来源选择。
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum SourceKind {
    /// WUA COM API。
    Com,
    /// HTTP 抓取 Catalog 网页。
    Http,
    /// COM 优先，失败 / 无结果自动回退 HTTP。
    Auto,
}

/// 按 [`SourceKind`] 构造来源实例。
pub fn build_source(kind: SourceKind) -> Result<Box<dyn CatalogSource>> {
    match kind {
        SourceKind::Com => Ok(Box::new(com_source::ComSource::new()?)),
        SourceKind::Http => Ok(Box::new(http_source::HttpSource::new()?)),
        SourceKind::Auto => {
            let com = com_source::ComSource::new()
                .inspect_err(|e| tracing::warn!("WUA COM 初始化失败，将只使用 HTTP: {e}"))
                .ok();
            let http = http_source::HttpSource::new()?;
            Ok(Box::new(AutoSource { com, http }))
        }
    }
}

/// COM 优先 + HTTP 兜底的组合来源。
struct AutoSource {
    com: Option<com_source::ComSource>,
    http: http_source::HttpSource,
}

impl CatalogSource for AutoSource {
    fn name(&self) -> &'static str {
        "auto"
    }

    fn search(&self, criteria: &SearchCriteria) -> Result<Vec<CatalogEntry>> {
        if let Some(com) = &self.com {
            match com.search(criteria) {
                Ok(entries) if !entries.is_empty() => return Ok(entries),
                Ok(_) => tracing::warn!("COM 搜索无结果，回退到 HTTP 抓取"),
                Err(e) => tracing::warn!("COM 搜索失败（{e}），回退到 HTTP 抓取"),
            }
        }
        self.http.search(criteria)
    }

    fn download_urls(&self, entry: &CatalogEntry) -> Result<Vec<String>> {
        if let Some(com) = &self.com {
            match com.download_urls(entry) {
                Ok(urls) if !urls.is_empty() => return Ok(urls),
                Ok(_) => tracing::warn!("COM 未解析到下载地址，回退到 HTTP 抓取"),
                Err(e) => tracing::warn!("COM 解析下载地址失败（{e}），回退到 HTTP 抓取"),
            }
        }
        self.http.download_urls(entry)
    }
}
