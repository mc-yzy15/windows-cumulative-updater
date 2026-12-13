//! 受支持的 Windows 版本 ↔ Microsoft Update Catalog 标题的映射表。
//!
//! 安全原则「精确匹配」的数据基础：本机版本必须命中这里的某个目标，
//! 才允许为其查找更新。

use crate::{Error, Result};

/// 一个受支持版本的目标描述。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct VersionTarget {
    /// 注册表 `DisplayVersion`，如 `"22H2"`。
    pub display_version: &'static str,
    /// 该版本对应的 `CurrentBuildNumber`（LCU 不会改变主构建号）。
    pub build_number: u32,
    /// Catalog 标题中的产品族前缀，如 `"Windows 10"`。
    pub product_family: &'static str,
}

/// v1 只支持 Windows 10 22H2；后续版本在此追加即可。
pub const TARGETS: &[VersionTarget] = &[VersionTarget {
    display_version: "22H2",
    build_number: 19045,
    product_family: "Windows 10",
}];

/// 按本机检测值精确匹配目标版本。
pub fn target_for(display_version: &str, build_number: u32) -> Option<&'static VersionTarget> {
    TARGETS
        .iter()
        .find(|t| t.display_version == display_version && t.build_number == build_number)
}

/// 返回用于错误提示的支持列表文本。
pub fn supported_list() -> String {
    TARGETS
        .iter()
        .map(|t| {
            format!(
                "{} {} (build {})",
                t.product_family, t.display_version, t.build_number
            )
        })
        .collect::<Vec<_>>()
        .join("、")
}

/// 校验本机信息是否受支持，失败时返回带说明的错误。
pub fn require_target(display_version: &str, build_number: u32) -> Result<&'static VersionTarget> {
    target_for(display_version, build_number).ok_or_else(|| Error::UnsupportedVersion {
        found: format!("{display_version} (build {build_number})"),
        supported: supported_list(),
    })
}
