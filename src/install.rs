//! wusa.exe 静默安装。
//!
//! 一律使用 `/quiet /norestart`：绝不主动重启，重启时机永远由用户决定。

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::{Error, Result};

/// 安装结果。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub enum InstallOutcome {
    /// 安装成功。
    Installed,
    /// 安装成功，需要重启才能生效。
    InstalledRebootRequired,
    /// 该更新已安装。
    AlreadyInstalled,
    /// 更新不适用于本机（可能已被更新版本取代）。
    NotApplicable,
}

/// wusa.exe 的绝对路径（System32 下，避免 PATH 劫持）。
fn wusa_path() -> Result<PathBuf> {
    let root = std::env::var_os("SystemRoot")
        .ok_or_else(|| Error::Install("SystemRoot 未设置".to_string()))?;
    Ok(PathBuf::from(root).join("System32").join("wusa.exe"))
}

/// 以 `/quiet /norestart` 静默安装 .msu 包。
pub fn install_msu(path: &Path) -> Result<InstallOutcome> {
    let wusa = wusa_path()?;
    tracing::info!("调用 wusa 静默安装: {}", path.display());
    let status = Command::new(&wusa)
        .arg(path)
        .arg("/quiet")
        .arg("/norestart")
        .status()
        .map_err(|e| Error::Install(format!("启动 wusa 失败: {e}")))?;
    let code = status.code().unwrap_or(-1);
    match code as u32 {
        0 => Ok(InstallOutcome::Installed),
        // ERROR_SUCCESS_REBOOT_REQUIRED
        3010 => Ok(InstallOutcome::InstalledRebootRequired),
        // WU_S_ALREADY_INSTALLED
        0x240007 => Ok(InstallOutcome::AlreadyInstalled),
        // CBS_E_ILLEGAL_COMPONENT_UPDATE / WU_E_NOTAPPLICABLE：更新不适用
        0x800F081E | 0x80240017 => Ok(InstallOutcome::NotApplicable),
        other => Err(Error::Install(format!(
            "wusa 退出码 {other}（{other:#010x}）。常见：0x8024002E=Windows Update 功能被禁用"
        ))),
    }
}
