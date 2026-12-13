//! WUA COM API 数据来源（首选通道）。
//!
//! 通过 `IUpdateSearcher` 指向 Windows Update Catalog 服务（ServiceID
//! `3da21691-e39d-4307-9a31-635d4de4b04d`），直接拿结构化的目录数据：
//! 标题、UpdateID(GUID)、日期、大小与直链，无需解析网页。
//! 本通道依赖本机 WUA 服务；被策略禁用或损坏时由 [`super::SourceKind::Auto`]
//! 自动回退到 HTTP 抓取。

use windows::Win32::Foundation::DECIMAL;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoUninitialize,
};
use windows::Win32::System::UpdateAgent::{
    ICategoryCollection, ISearchResult, IUpdate, IUpdateCollection, IUpdateSearcher,
    IUpdateSession, UpdateSession, ssOthers,
};
use windows::core::BSTR;

use crate::catalog::{CatalogEntry, CatalogSource, SearchCriteria, filter};
use crate::{Error, Result};

/// Windows Update Catalog 服务的 `ServiceID`。
const CATALOG_SERVICE_ID: &str = "3da21691-e39d-4307-9a31-635d4de4b04d";

/// WUA COM 来源。所有调用必须在创建它的同一线程上进行（STA 单元）。
pub struct ComSource {}

impl ComSource {
    /// 初始化 COM 单元。进程内其余 COM 调用也都在主线程，共享同一单元。
    pub fn new() -> Result<Self> {
        // S_FALSE（已初始化过）也是成功，.ok() 会放行
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()? };
        Ok(Self {})
    }

    /// 创建指向 Catalog 服务的 `IUpdateSearcher`。
    fn create_searcher() -> Result<IUpdateSearcher> {
        unsafe {
            let session: IUpdateSession =
                CoCreateInstance(&UpdateSession, None, CLSCTX_INPROC_SERVER)?;
            let searcher = session.CreateUpdateSearcher()?;
            searcher.SetServerSelection(ssOthers)?;
            searcher.SetServiceID(&BSTR::from(CATALOG_SERVICE_ID))?;
            Ok(searcher)
        }
    }

    fn run_search(&self, query: &str) -> Result<ISearchResult> {
        let searcher = Self::create_searcher()?;
        unsafe { searcher.Search(&BSTR::from(query)) }.map_err(|e| Error::Catalog {
            channel: "com",
            message: format!("WUA Search 失败: {e}"),
        })
    }
}

impl Drop for ComSource {
    fn drop(&mut self) {
        // 与 new() 中的 CoInitializeEx 配对
        unsafe { CoUninitialize() };
    }
}

impl CatalogSource for ComSource {
    fn name(&self) -> &'static str {
        "com"
    }

    fn search(&self, criteria: &SearchCriteria) -> Result<Vec<CatalogEntry>> {
        if let Some(kb) = criteria.kb {
            let query = format!("IsInstalled=0 and Type='Software' and KBArticleID='{kb}'");
            tracing::debug!("COM 搜索: {query}");
            let result = self.run_search(&query)?;
            return Ok(collect_entries(&result, criteria));
        }
        // 先查当月窗口；无匹配再扩到上月窗口（“B”版固定在每月补丁日前后发布）
        let mut entries = Vec::new();
        for window_start in [
            criteria.month_start,
            criteria.month_start - chrono::Months::new(1),
        ] {
            let query = format!(
                "IsInstalled=0 and Type='Software' and LastDeploymentChangeTime>='{}'",
                window_start.format("%Y-%m-%d")
            );
            tracing::info!(
                "COM 搜索窗口 {}（可能需要数十秒）…",
                window_start.format("%Y-%m")
            );
            let result = self.run_search(&query)?;
            entries = collect_entries(&result, criteria);
            if !entries.is_empty() {
                break;
            }
        }
        Ok(entries)
    }

    fn download_urls(&self, entry: &CatalogEntry) -> Result<Vec<String>> {
        let query = format!(
            "IsInstalled=0 and Type='Software' and UpdateID='{}'",
            entry.update_id
        );
        let result = self.run_search(&query)?;
        let updates: IUpdateCollection = unsafe { result.Updates()? };
        let count = unsafe { updates.Count()? };
        if count == 0 {
            return Err(Error::Catalog {
                channel: "com",
                message: format!("UpdateID {} 在 COM 通道未找到", entry.update_id),
            });
        }
        let update: IUpdate = unsafe { updates.get_Item(0)? };
        let urls = collect_download_urls(&update);
        if urls.is_empty() {
            return Err(Error::Catalog {
                channel: "com",
                message: format!("UpdateID {} 未含 .msu 直链", entry.update_id),
            });
        }
        Ok(urls)
    }
}

/// 把搜索结果转成条目（标题过滤在客户端完成）。
fn collect_entries(result: &ISearchResult, criteria: &SearchCriteria) -> Vec<CatalogEntry> {
    let Ok(updates) = (unsafe { result.Updates() }) else {
        return Vec::new();
    };
    let Ok(count) = (unsafe { updates.Count() }) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    for i in 0..count {
        let Ok(update) = (unsafe { updates.get_Item(i) }) else {
            continue;
        };
        let Some(entry) = to_entry(&update, criteria) else {
            continue;
        };
        entries.push(entry);
    }
    entries
}

/// 单个 `IUpdate` → `CatalogEntry`；标题不符合目标风格时返回 None。
fn to_entry(update: &IUpdate, criteria: &SearchCriteria) -> Option<CatalogEntry> {
    let title = unsafe { update.Title() }.ok()?.display().to_string();
    let parsed = filter::parse_title(&title, criteria.target)?;
    let identity = unsafe { update.Identity() }.ok()?;
    let update_id = unsafe { identity.UpdateID() }.ok()?.display().to_string();
    let last_updated = ole_date_to_naive(unsafe { update.LastDeploymentChangeTime() }.ok()?);
    let size_bytes = decimal_to_u64(unsafe { update.MaxDownloadSize() }.ok()?);
    let classification = unsafe { update.Categories() }
        .ok()
        .map(|c| collect_category_names(&c))
        .unwrap_or_default();
    Some(CatalogEntry {
        update_id,
        kb: parsed.kb,
        title,
        classification,
        product: String::new(),
        last_updated,
        size_bytes,
        parsed,
    })
}

/// 收集分类名（分类与产品类别混在一起，仅作展示参考）。
fn collect_category_names(categories: &ICategoryCollection) -> String {
    let Ok(count) = (unsafe { categories.Count() }) else {
        return String::new();
    };
    let mut names = Vec::new();
    for i in 0..count {
        let Ok(category) = (unsafe { categories.get_Item(i) }) else {
            continue;
        };
        let Ok(name) = (unsafe { category.Name() }) else {
            continue;
        };
        let name = name.display().to_string();
        if !name.is_empty() {
            names.push(name);
        }
    }
    names.join("; ")
}

/// 收集直链：本体 + 捆绑子更新的 DownloadContents，仅保留 .msu（去重）。
fn collect_download_urls(update: &IUpdate) -> Vec<String> {
    let mut urls = Vec::new();
    collect_from(update, &mut urls);
    collect_bundled_urls(update, &mut urls);
    let mut urls: Vec<String> = urls
        .into_iter()
        .filter(|u| u.to_ascii_lowercase().ends_with(".msu"))
        .collect();
    urls.sort();
    urls.dedup();
    urls
}

/// 遍历捆绑子更新（LCU 打包了 SSU 等），同样收集其 `DownloadContents`。
fn collect_bundled_urls(update: &IUpdate, urls: &mut Vec<String>) {
    unsafe {
        let Ok(bundled) = update.BundledUpdates() else {
            return;
        };
        let Ok(n) = bundled.Count() else {
            return;
        };
        for i in 0..n {
            let Ok(child) = bundled.get_Item(i) else {
                continue;
            };
            collect_from(&child, urls);
        }
    }
}

fn collect_from(update: &IUpdate, urls: &mut Vec<String>) {
    unsafe {
        let Ok(contents) = update.DownloadContents() else {
            return;
        };
        let Ok(count) = contents.Count() else {
            return;
        };
        for i in 0..count {
            let Ok(item) = contents.get_Item(i) else {
                continue;
            };
            let Ok(url) = item.DownloadUrl() else {
                continue;
            };
            let s = url.display().to_string();
            if !s.is_empty() {
                urls.push(s);
            }
        }
    }
}

/// OLE DATE（自 1899-12-30 起的天数）转日期（仅取日期部分）。
fn ole_date_to_naive(date: f64) -> chrono::NaiveDate {
    let epoch = chrono::NaiveDate::from_ymd_opt(1899, 12, 30).expect("固定日期");
    let days = date.trunc().max(0.0) as u64;
    epoch + chrono::Days::new(days)
}

/// WUA 的大小字段是 DECIMAL（十进制定点），转为 u64 字节。
fn decimal_to_u64(d: DECIMAL) -> u64 {
    // scale（小数位数）在共享字段里；大小字段的 scale 一般为 0
    let scale = u32::from(unsafe { d.Anonymous1.Anonymous.scale });
    let value = unsafe { d.Anonymous2.Lo64 };
    if scale == 0 {
        value
    } else {
        value / 10u64.pow(scale.min(19))
    }
}
