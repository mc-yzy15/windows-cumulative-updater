//! Catalog 更新标题的解析与过滤。
//!
//! 安全原则「精确匹配」在这里落地：标题必须与目标版本 / 架构完全吻合，
//! 默认排除 Preview（“C”版）；Dynamic 更新与 .NET 更新的标题结构不同，
//! 会被正则天然拒绝。

use regex::Regex;

use crate::catalog::{Arch, CatalogEntry, SearchCriteria};
use crate::version_map::VersionTarget;

/// 从标题中解析出的信息。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ParsedTitle {
    /// 标题前缀 “YYYY-MM” 中的年份与月份。
    pub year: i32,
    pub month: u32,
    /// 是否为 Preview（可选预览版）。
    pub is_preview: bool,
    pub arch: Arch,
    pub kb: u32,
}

/// 构造针对指定目标的标题正则。
///
/// 形如：
/// `2026-01 Cumulative Update for Windows 10 Version 22H2 for x64-based Systems (KB5034123)`
/// Preview 版在 `Cumulative Update` 后多一个 `Preview`。
fn title_regex(target: &VersionTarget) -> Regex {
    // product_family 与 display_version 都是 crate 内静态字符串，
    // 不含正则元字符，正则构造不可能失败。
    Regex::new(&format!(
        r"^(?P<y>\d{{4}})-(?P<m>\d{{2}})\s+Cumulative\s+Update(?P<pre>\s+Preview)?\s+for\s+{}\s+Version\s+{}\s+for\s+(?P<arch>x64|x86|ARM64)-based\s+Systems\s+\(KB(?P<kb>\d+)\)$",
        target.product_family, target.display_version
    ))
    .expect("由编译期常量构造的正则必然有效")
}

/// 解析 Catalog 更新标题；不符合目标版本风格的标题返回 `None`。
pub fn parse_title(title: &str, target: &VersionTarget) -> Option<ParsedTitle> {
    let re = title_regex(target);
    let caps = re.captures(title)?;
    Some(ParsedTitle {
        year: caps["y"].parse().ok()?,
        month: caps["m"].parse().ok()?,
        is_preview: caps.name("pre").is_some(),
        arch: Arch::from_catalog_str(&caps["arch"])?,
        kb: caps["kb"].parse().ok()?,
    })
}

/// 按条件过滤条目：架构精确匹配，默认排除 Preview，KB 指定时精确 KB。
pub fn filter_entries(entries: Vec<CatalogEntry>, criteria: &SearchCriteria) -> Vec<CatalogEntry> {
    entries
        .into_iter()
        .filter(|e| {
            e.parsed.arch == criteria.arch
                && (criteria.allow_preview || !e.parsed.is_preview)
                && criteria.kb.is_none_or(|kb| e.kb == kb)
        })
        .collect()
}

/// 选出最新的累积更新（按标题年月，其次 Catalog 日期）。
pub fn pick_latest(entries: &[CatalogEntry]) -> Option<&CatalogEntry> {
    entries
        .iter()
        .max_by_key(|e| (e.parsed.year, e.parsed.month, e.last_updated))
}

/// 解析 Catalog “Last Updated” 日期（en-US 格式 `M/d/YYYY`）。
pub fn parse_catalog_date(s: &str) -> Option<chrono::NaiveDate> {
    chrono::NaiveDate::parse_from_str(s.trim(), "%m/%d/%Y").ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::version_map::VersionTarget;

    const TARGET: VersionTarget = VersionTarget {
        display_version: "22H2",
        build_number: 19045,
        product_family: "Windows 10",
    };

    #[test]
    fn parse_title_should_extract_all_fields_for_security_b_release() {
        let t = parse_title(
            "2026-01 Cumulative Update for Windows 10 Version 22H2 for x64-based Systems (KB5034123)",
            &TARGET,
        )
        .unwrap();
        assert_eq!(t.year, 2026);
        assert_eq!(t.month, 1);
        assert!(!t.is_preview);
        assert_eq!(t.arch, Arch::X64);
        assert_eq!(t.kb, 5034123);
    }

    #[test]
    fn parse_title_should_flag_preview_releases() {
        let t = parse_title(
            "2026-01 Cumulative Update Preview for Windows 10 Version 22H2 for x64-based Systems (KB5034123)",
            &TARGET,
        )
        .unwrap();
        assert!(t.is_preview);
        assert_eq!(t.kb, 5034123);
    }

    #[test]
    fn parse_title_should_reject_dynamic_update_titles() {
        let title = "2026-01 Windows 10 Dynamic Cumulative Update for Windows 10 Version 22H2 for x64-based Systems (KB5034123)";
        assert!(parse_title(title, &TARGET).is_none());
    }

    #[test]
    fn parse_title_should_reject_dotnet_framework_updates() {
        let title = "2026-01 Cumulative Update for .NET Framework 4.8 for Windows 10 Version 22H2 for x64-based Systems (KB5034123)";
        assert!(parse_title(title, &TARGET).is_none());
    }

    #[test]
    fn parse_title_should_reject_other_windows_versions() {
        let title = "2026-01 Cumulative Update for Windows 10 Version 21H2 for x64-based Systems (KB5034123)";
        assert!(parse_title(title, &TARGET).is_none());
    }

    #[test]
    fn parse_title_should_reject_windows_11_titles() {
        let title = "2026-01 Cumulative Update for Windows 11 Version 22H2 for x64-based Systems (KB5034123)";
        assert!(parse_title(title, &TARGET).is_none());
    }

    #[test]
    fn parse_title_should_reject_unrelated_text() {
        assert!(parse_title("Update Rollup for Windows 10", &TARGET).is_none());
        assert!(parse_title("", &TARGET).is_none());
    }

    #[test]
    fn parse_title_should_handle_arm64_and_x86() {
        let arm = parse_title(
            "2025-11 Cumulative Update for Windows 10 Version 22H2 for ARM64-based Systems (KB5034123)",
            &TARGET,
        )
        .unwrap();
        assert_eq!(arm.arch, Arch::Arm64);
        let x86 = parse_title(
            "2025-11 Cumulative Update for Windows 10 Version 22H2 for x86-based Systems (KB5034123)",
            &TARGET,
        )
        .unwrap();
        assert_eq!(x86.arch, Arch::X86);
    }

    #[test]
    fn filter_entries_should_drop_wrong_arch() {
        let criteria = SearchCriteria {
            target: &TARGET,
            arch: Arch::X64,
            allow_preview: false,
            kb: None,
            month_start: chrono::NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
        };
        let make = |arch: Arch, is_preview: bool, kb: u32| CatalogEntry {
            update_id: "00000000-0000-0000-0000-000000000000".to_string(),
            kb,
            title: "title".to_string(),
            classification: String::new(),
            product: String::new(),
            last_updated: chrono::NaiveDate::from_ymd_opt(2026, 1, 13).unwrap(),
            size_bytes: 0,
            parsed: ParsedTitle {
                year: 2026,
                month: 1,
                is_preview,
                arch,
                kb,
            },
        };
        let entries = vec![
            make(Arch::X64, false, 1111),
            make(Arch::Arm64, false, 2222),
            make(Arch::X64, true, 3333),
        ];
        let kept = filter_entries(entries, &criteria);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].kb, 1111);
    }

    #[test]
    fn filter_entries_should_keep_only_requested_kb_when_given() {
        let criteria = SearchCriteria {
            target: &TARGET,
            arch: Arch::X64,
            allow_preview: false,
            kb: Some(2222),
            month_start: chrono::NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
        };
        let make = |kb: u32| CatalogEntry {
            update_id: "00000000-0000-0000-0000-000000000000".to_string(),
            kb,
            title: "title".to_string(),
            classification: String::new(),
            product: String::new(),
            last_updated: chrono::NaiveDate::from_ymd_opt(2026, 1, 13).unwrap(),
            size_bytes: 0,
            parsed: ParsedTitle {
                year: 2026,
                month: 1,
                is_preview: false,
                arch: Arch::X64,
                kb,
            },
        };
        let kept = filter_entries(vec![make(1111), make(2222)], &criteria);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].kb, 2222);
    }

    #[test]
    fn pick_latest_should_return_the_newest_month() {
        let make = |year: i32, month: u32| CatalogEntry {
            update_id: "00000000-0000-0000-0000-000000000000".to_string(),
            kb: 1234,
            title: "title".to_string(),
            classification: String::new(),
            product: String::new(),
            last_updated: chrono::NaiveDate::from_ymd_opt(year, month, 13).unwrap(),
            size_bytes: 0,
            parsed: ParsedTitle {
                year,
                month,
                is_preview: false,
                arch: Arch::X64,
                kb: 1234,
            },
        };
        let entries = [make(2025, 11), make(2026, 1), make(2025, 12)];
        let best = pick_latest(&entries).unwrap();
        assert_eq!((best.parsed.year, best.parsed.month), (2026, 1));
    }

    #[test]
    fn parse_catalog_date_should_parse_us_mdy_format() {
        let d = parse_catalog_date("1/13/2026").unwrap();
        assert_eq!(d, chrono::NaiveDate::from_ymd_opt(2026, 1, 13).unwrap());
    }
}
