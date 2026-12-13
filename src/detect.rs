//! 本机系统信息检测：版本 / 构建号 / 架构 / 管理员状态 / 待重启标记。

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows::Win32::System::SystemInformation::{
    GetNativeSystemInfo, PROCESSOR_ARCHITECTURE_AMD64, PROCESSOR_ARCHITECTURE_ARM64,
    PROCESSOR_ARCHITECTURE_INTEL, SYSTEM_INFO,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use winreg::RegKey;
use winreg::enums::{HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE};

use crate::catalog::Arch;
use crate::{Error, Result};

/// 本机系统关键信息。
#[derive(Debug, Clone, serde::Serialize)]
pub struct SystemInfo {
    /// 注册表 `DisplayVersion`，如 `"22H2"`。
    pub display_version: String,
    /// 主构建号，如 19045。
    pub build_number: u32,
    /// 更新修订号 UBR。
    pub ubr: u32,
    pub edition_id: String,
    pub arch: Arch,
}

impl SystemInfo {
    /// `"19045.4029"` 形式的完整构建号。
    pub fn full_build(&self) -> String {
        format!("{}.{}", self.build_number, self.ubr)
    }
}

/// 读取本机版本 / 构建号 / 架构。
pub fn detect_system() -> Result<SystemInfo> {
    let hk = RegKey::predef(HKEY_LOCAL_MACHINE).open_subkey_with_flags(
        r"SOFTWARE\Microsoft\Windows NT\CurrentVersion",
        KEY_QUERY_VALUE,
    )?;
    let display_version: String = hk.get_value("DisplayVersion").map_err(|_| {
        Error::Detect("注册表缺少 DisplayVersion（Windows 10 20H2 之前的版本不支持）".to_string())
    })?;
    let build_str: String = hk.get_value("CurrentBuildNumber")?;
    let build_number: u32 = build_str
        .trim()
        .parse()
        .map_err(|_| Error::Detect(format!("CurrentBuildNumber 无法解析: {build_str}")))?;
    let ubr: u32 = hk.get_value("UBR").unwrap_or(0);
    let edition_id: String = hk.get_value("EditionID").unwrap_or_default();
    let arch = detect_arch()?;
    Ok(SystemInfo {
        display_version,
        build_number,
        ubr,
        edition_id,
        arch,
    })
}

/// 通过 `GetNativeSystemInfo` 检测真实系统架构（不受 `WoW64` 伪装影响）。
fn detect_arch() -> Result<Arch> {
    let mut si = SYSTEM_INFO::default();
    unsafe { GetNativeSystemInfo(&mut si) };
    let arch = unsafe { si.Anonymous.Anonymous.wProcessorArchitecture };
    match arch {
        PROCESSOR_ARCHITECTURE_AMD64 => Ok(Arch::X64),
        PROCESSOR_ARCHITECTURE_INTEL => Ok(Arch::X86),
        PROCESSOR_ARCHITECTURE_ARM64 => Ok(Arch::Arm64),
        other => Err(Error::Detect(format!("未知处理器架构: {other:?}"))),
    }
}

/// 当前进程是否以管理员（提权令牌）身份运行。
pub fn is_elevated() -> Result<bool> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)
            .map_err(|e| Error::Detect(format!("打开进程令牌失败: {e}")))?;
        let elevation_result = {
            let mut elevation = TOKEN_ELEVATION::default();
            let mut ret_len = 0u32;
            GetTokenInformation(
                token,
                TokenElevation,
                Some(&mut elevation as *mut _ as *mut core::ffi::c_void),
                std::mem::size_of::<TOKEN_ELEVATION>() as u32,
                &mut ret_len,
            )
            .map_err(|e| Error::Detect(format!("读取令牌提权状态失败: {e}")))?;
            elevation.TokenIsElevated != 0
        };
        let _ = CloseHandle(token);
        Ok(elevation_result)
    }
}

/// 是否存在待处理的重启（已安装的更新尚未生效）。
pub fn reboot_pending() -> Result<bool> {
    let hk = RegKey::predef(HKEY_LOCAL_MACHINE);
    let cbs = hk
        .open_subkey_with_flags(
            r"SOFTWARE\Microsoft\Windows\CurrentVersion\Component Based Servicing\RebootPending",
            KEY_QUERY_VALUE,
        )
        .is_ok();
    let wu = hk
        .open_subkey_with_flags(
            r"SOFTWARE\Microsoft\Windows\CurrentVersion\WindowsUpdate\Auto Update\RebootRequired",
            KEY_QUERY_VALUE,
        )
        .is_ok();
    let session_manager = hk.open_subkey_with_flags(
        r"SYSTEM\CurrentControlSet\Control\Session Manager",
        KEY_QUERY_VALUE,
    )?;
    let pending_rename = session_manager
        .get_value::<Vec<String>, _>("PendingFileRenameOperations")
        .is_ok_and(|v| v.iter().any(|s| !s.trim().is_empty()));
    Ok(cbs || wu || pending_rename)
}
