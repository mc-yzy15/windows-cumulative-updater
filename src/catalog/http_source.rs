//! Microsoft Update Catalog 网页抓取（HTTP 兜底通道）。
//!
//! `Search.aspx`（GET，自由文本搜索）+ `DownloadDialog.aspx`（POST 换取直链）。
//! 结果页是经典 `ASP.NET WebForms` 表格：行 id 为 `<GUID>_R<n>`，列单元格 id
//! 为 `<GUID>_C<列号>_R<n>`（C1 标题、C2 产品、C3 分类、C4 日期、C6 大小），
//! 精确字节数在 `_originalSize` 隐藏 span 里。搜索是模糊匹配，精确过滤由
//! [`filter::parse_title`] 完成。

use std::sync::LazyLock;

use regex::Regex;
use reqwest::blocking::Client;
use scraper::{ElementRef, Html, Selector};

use crate::catalog::{CatalogEntry, CatalogSource, SearchCriteria, filter};
use crate::{Error, Result};

const SEARCH_URL: &str = "https://www.catalog.update.microsoft.com/Search.aspx";
const DOWNLOAD_DIALOG_URL: &str = "https://www.catalog.update.microsoft.com/DownloadDialog.aspx";

static ROW_ID_RE: LazyLock<Regex> = LazyLock::new(|| {
    // 结果行 id 形如 "<GUID>_R0"
    Regex::new(r"(?i)^([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})_R\d+$")
        .expect("静态正则必然有效")
});
static COL_ID_RE: LazyLock<Regex> = LazyLock::new(|| {
    // 单元格 id 形如 "<GUID>_C3_R0"
    Regex::new(r"(?i)^[0-9a-f-]{36}_C(\d+)_R\d+$").expect("静态正则必然有效")
});
static DOWNLOAD_URL_RE: LazyLock<Regex> = LazyLock::new(|| {
    // DownloadDialog 响应里的 JS 赋值：downloadInformation[n].files[m].url = '...'
    Regex::new(r"\.url\s*=\s*'([^']+)'").expect("静态正则必然有效")
});
static SIZE_MB_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"([\d.]+)\s*(KB|MB|GB)").expect("静态正则必然有效"));

/// Catalog 上不存在的日期占位值（仅用于排序展示，标题年月才是主键）。
fn unix_date() -> chrono::NaiveDate {
    // 固定字面日期，构造不可能失败
    chrono::NaiveDate::from_ymd_opt(1970, 1, 1).expect("固定日期")
}

/// HTTP 抓取来源。
pub struct HttpSource {
    client: Client,
}

impl HttpSource {
    /// 构造带 cookie jar 的 HTTP 客户端（Catalog 需要 ASP.NET 会话）。
    pub fn new() -> Result<Self> {
        // 强制英文标题：Catalog 会按出口 IP / Accept-Language 本地化标题，
        // 而标题匹配是本工具安全原则「精确匹配」的基础
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::ACCEPT_LANGUAGE,
            reqwest::header::HeaderValue::from_static("en-US,en;q=0.9"),
        );
        let client = Client::builder()
            .user_agent(
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
                 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
            )
            .default_headers(headers)
            .cookie_store(true)
            .connect_timeout(std::time::Duration::from_secs(30))
            .build()?;
        Ok(Self { client })
    }

    /// 组装搜索词列表。指定 KB 时直接搜 KB 号；否则从当月起回溯 4 个月，
    /// 覆盖补丁日前后运行的情况。
    fn search_queries(criteria: &SearchCriteria) -> Vec<String> {
        if let Some(kb) = criteria.kb {
            return vec![kb.to_string()];
        }
        let mut queries = Vec::with_capacity(4);
        let mut cursor = criteria.month_start;
        for _ in 0..4 {
            queries.push(format!(
                "{} cumulative update {} {} {}",
                cursor.format("%Y-%m"),
                criteria.target.product_family,
                criteria.target.display_version,
                criteria.arch.as_catalog_str(),
            ));
            cursor = cursor - chrono::Months::new(1);
        }
        queries
    }

    fn fetch_search_page(&self, query: &str) -> Result<String> {
        tracing::debug!("HTTP 搜索: {query}");
        let resp = self
            .client
            .get(SEARCH_URL)
            .query(&[("q", query)])
            .send()?
            .error_for_status()?;
        Ok(resp.text()?)
    }
}

impl CatalogSource for HttpSource {
    fn name(&self) -> &'static str {
        "http"
    }

    fn search(&self, criteria: &SearchCriteria) -> Result<Vec<CatalogEntry>> {
        let mut all = Vec::new();
        for query in Self::search_queries(criteria) {
            let html = self.fetch_search_page(&query)?;
            all.extend(parse_search_html(&html, criteria));
        }
        Ok(all)
    }

    fn download_urls(&self, entry: &CatalogEntry) -> Result<Vec<String>> {
        // DownloadDialog.aspx 接受 JSON 数组形式的 updateIDs
        let body = format!(
            "updateIDs=[{{\"size\":0,\"updateID\":\"{id}\",\"uidInfo\":\"{id}\"}}]",
            id = entry.update_id
        );
        tracing::debug!("HTTP 解析下载地址: KB{}", entry.kb);
        let resp = self
            .client
            .post(DOWNLOAD_DIALOG_URL)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(body)
            .send()?
            .error_for_status()?;
        let text = resp.text()?;
        let urls = extract_msu_urls(&text);
        if urls.is_empty() {
            return Err(Error::Catalog {
                channel: "http",
                message: format!("DownloadDialog 未返回 KB{} 的 .msu 直链", entry.kb),
            });
        }
        Ok(urls)
    }
}

/// 从 `DownloadDialog` 响应文本中提取 ` .msu` 直链（去重）。
fn extract_msu_urls(text: &str) -> Vec<String> {
    let mut urls: Vec<String> = DOWNLOAD_URL_RE
        .captures_iter(text)
        .map(|c| c[1].trim().to_string())
        .filter(|u| u.to_ascii_lowercase().ends_with(".msu"))
        .collect();
    urls.sort();
    urls.dedup();
    urls
}

/// 解析 Search.aspx 结果页为条目（未匹配目标版本风格的行直接跳过）。
fn parse_search_html(html: &str, criteria: &SearchCriteria) -> Vec<CatalogEntry> {
    let doc = Html::parse_document(html);
    let row_selector = Selector::parse("tr").expect("内置选择器必然有效");
    let cell_selector = Selector::parse("td").expect("内置选择器必然有效");
    let span_selector = Selector::parse("span").expect("内置选择器必然有效");

    let mut entries = Vec::new();
    let mut candidate_rows = 0usize;
    for row in doc.select(&row_selector) {
        let Some(row_id) = row.value().attr("id") else {
            continue;
        };
        let Some(guid) = ROW_ID_RE.captures(row_id).map(|c| c[1].to_string()) else {
            continue;
        };
        candidate_rows += 1;

        let mut title = None;
        let mut product = String::new();
        let mut classification = String::new();
        let mut last_updated = None;
        let mut size_bytes = 0u64;
        for td in row.select(&cell_selector) {
            let Some(td_id) = td.value().attr("id") else {
                continue;
            };
            let Some(col) = COL_ID_RE
                .captures(td_id)
                .and_then(|c| c[1].parse::<usize>().ok())
            else {
                continue;
            };
            match col {
                1 => title = Some(cell_text(&td)),
                2 => product = cell_text(&td),
                3 => classification = cell_text(&td),
                4 => last_updated = filter::parse_catalog_date(&cell_text(&td)),
                6 => size_bytes = cell_size_bytes(&td, &span_selector),
                _ => {}
            }
        }
        let Some(title) = title else {
            continue;
        };
        let Some(parsed) = filter::parse_title(&title, criteria.target) else {
            tracing::debug!("标题未匹配目标（{guid}）: {title}");
            continue;
        };
        entries.push(CatalogEntry {
            update_id: guid,
            kb: parsed.kb,
            title,
            classification,
            product,
            last_updated: last_updated.unwrap_or_else(unix_date),
            size_bytes,
            parsed,
        });
    }
    tracing::debug!(
        "Catalog 结果页：{candidate_rows} 行候选，{} 条匹配目标版本",
        entries.len()
    );
    entries
}

/// 收集单元格文本并压缩空白。
fn cell_text(el: &ElementRef<'_>) -> String {
    el.text()
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// C6 单元格的精确字节数（`_originalSize` 隐藏 span），缺失时按 "985.8 MB" 估算。
fn cell_size_bytes(td: &ElementRef<'_>, span_sel: &Selector) -> u64 {
    for span in td.select(span_sel) {
        let id = span.value().attr("id").unwrap_or("");
        if id.ends_with("_originalSize")
            && let Ok(n) = span.text().collect::<String>().trim().parse::<u64>()
        {
            return n;
        }
    }
    let text = td.text().collect::<String>();
    let Some(c) = SIZE_MB_RE.captures(&text) else {
        return 0;
    };
    let v: f64 = c[1].parse().unwrap_or(0.0);
    let mult = match c[2].to_uppercase().as_str() {
        "KB" => 1024.0,
        "MB" => 1024.0 * 1024.0,
        _ => 1024.0 * 1024.0 * 1024.0,
    };
    (v * mult) as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::Arch;
    use crate::version_map;

    fn load_fixture(name: &str) -> String {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name);
        std::fs::read_to_string(path).unwrap()
    }

    fn criteria() -> SearchCriteria {
        SearchCriteria {
            target: version_map::target_for("22H2", 19045).unwrap(),
            arch: Arch::X64,
            allow_preview: false,
            kb: None,
            month_start: chrono::NaiveDate::from_ymd_opt(2026, 12, 1).unwrap(),
        }
    }

    #[test]
    fn parse_search_fixture_should_yield_the_december_2026_lcu() {
        let html = load_fixture("search_page.html");
        let entries = parse_search_html(&html, &criteria());
        let x64: Vec<CatalogEntry> = entries
            .into_iter()
            .filter(|e| e.parsed.arch == Arch::X64 && !e.parsed.is_preview)
            .collect();
        assert!(!x64.is_empty(), "fixture 中应存在 x64 累积更新行");
        let best = filter::pick_latest(&x64).unwrap();
        assert_eq!(best.kb, 5143583);
        assert_eq!(best.update_id, "de28e479-3857-4d92-9d23-b18b19bc5636");
        assert_eq!(best.classification, "Security Updates");
        assert_eq!(best.size_bytes, 1_033_700_528);
        assert_eq!(best.product, "Windows 10, version 1903 and later");
    }

    #[test]
    fn parse_search_fixture_should_reject_dotnet_rows() {
        let html = load_fixture("search_page.html");
        let entries = parse_search_html(&html, &criteria());
        assert!(
            entries.iter().all(|e| !e.title.contains(".NET")),
            ".NET 更新行不应通过标题过滤"
        );
    }

    #[test]
    fn extract_msu_urls_should_return_the_catalog_cdn_link() {
        let text = load_fixture("download_dialog.html");
        let urls = extract_msu_urls(&text);
        assert_eq!(
            urls,
            vec![
                "https://catalog.s.download.windowsupdate.com/c/msdownload/update/software/secu/2026/12/windows10.0-kb5143583-x64_aa262933f1ea5287f2819bf875dfdf54c2647301.msu"
            ]
        );
    }

    #[test]
    fn search_queries_should_backtrack_four_months() {
        let queries = HttpSource::search_queries(&criteria());
        assert_eq!(queries.len(), 4);
        assert_eq!(queries[0], "2026-12 cumulative update Windows 10 22H2 x64");
        assert_eq!(queries[1], "2026-11 cumulative update Windows 10 22H2 x64");
        assert_eq!(queries[3], "2026-09 cumulative update Windows 10 22H2 x64");
    }

    #[test]
    fn search_queries_should_use_kb_directly_when_given() {
        let c = SearchCriteria {
            kb: Some(5143583),
            ..criteria()
        };
        assert_eq!(HttpSource::search_queries(&c), vec!["5143583"]);
    }
}
