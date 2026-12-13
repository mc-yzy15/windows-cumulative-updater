//! 应用数据目录布局：`%LOCALAPPDATA%\WindowsCumulativeUpdater\`。

use std::path::PathBuf;

use crate::{Error, Result};

/// 应用根目录。
pub fn app_dir() -> Result<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")
        .ok_or_else(|| Error::Detect("环境变量 LOCALAPPDATA 未设置".to_string()))?;
    Ok(PathBuf::from(base).join("WindowsCumulativeUpdater"))
}

/// 下载缓存目录。
pub fn downloads_dir() -> Result<PathBuf> {
    Ok(app_dir()?.join("downloads"))
}

/// 日志目录。
pub fn logs_dir() -> Result<PathBuf> {
    Ok(app_dir()?.join("logs"))
}

/// 状态文件路径。
pub fn state_path() -> Result<PathBuf> {
    Ok(app_dir()?.join("state.json"))
}
