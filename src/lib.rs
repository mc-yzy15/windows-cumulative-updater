//! windows-cumulative-updater（`wcu`）
//!
//! 当 Windows Update / ESU 不再推送每月累积更新时，从 Microsoft Update
//! Catalog 查找、下载、校验并安装最新的 Windows 累积更新。
//!
//! 模块划分：
//! - [`detect`]：本机系统信息与管理员 / 待重启状态
//! - [`version_map`]：受支持的 Windows 版本与 Catalog 标题的映射
//! - [`catalog`]：Catalog 数据来源（WUA COM 优先，HTTP 抓取兜底）与过滤
//! - [`download`]：官方域名白名单内的流式下载 + SHA256
//! - [`verify`]：Authenticode 签名与哈希校验
//! - [`install`]：wusa.exe 静默安装
//! - [`state`]：本地状态（已验证哈希等）
//! - [`paths`]：应用数据目录布局
//! - [`log`]：日志初始化

pub mod catalog;
pub mod detect;
pub mod download;
pub mod install;
pub mod log;
pub mod paths;
pub mod state;
pub mod verify;
pub mod version_map;

use thiserror::Error;

/// 全 crate 统一错误类型。
#[derive(Debug, Error)]
pub enum Error {
    #[error("读取系统信息失败: {0}")]
    Detect(String),
    #[error("本机版本不受支持: {found}（本工具支持: {supported}）")]
    UnsupportedVersion { found: String, supported: String },
    #[error("Update Catalog 查询失败（{channel}）: {message}")]
    Catalog {
        channel: &'static str,
        message: String,
    },
    #[error("下载失败: {0}")]
    Download(String),
    #[error("安装包校验失败: {0}")]
    Verify(String),
    #[error("安装失败: {0}")]
    Install(String),
    #[error("需要管理员权限: {0}")]
    NotElevated(String),
    #[error("IO 错误: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON 错误: {0}")]
    Json(#[from] serde_json::Error),
    #[error("HTTP 请求错误: {0}")]
    Http(#[from] reqwest::Error),
    #[error("Windows API 错误: {0}")]
    Windows(#[from] windows::core::Error),
}

/// 全 crate 统一 Result 别名。
pub type Result<T> = std::result::Result<T, Error>;
