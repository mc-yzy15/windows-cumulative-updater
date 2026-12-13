//! 本地状态持久化（state.json）。
//!
//! 记录已验证安装包的哈希（pin）：同一 KB 再次下载时哈希不一致视为异常。
//! 状态不是关键数据，文件缺失 / 损坏时静默回退默认值。

use std::collections::HashMap;
use std::fs;

use serde::{Deserialize, Serialize};

use crate::Result;
use crate::paths;

/// 已验证安装包的哈希记录。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifiedHash {
    pub sha256: String,
    pub size_bytes: u64,
    /// 记录时间（RFC3339）。
    pub verified_at: String,
}

/// GUI 界面的持久化设置（对应 CLI 全局参数）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GuiSettings {
    /// Catalog 数据来源："auto" / "com" / "http"。
    #[serde(default)]
    pub source: Option<String>,
    /// 并行下载连接数（实际分段封顶 8）。
    #[serde(default)]
    pub connections: Option<usize>,
    /// 是否允许 Preview（"C"版）更新。
    #[serde(default)]
    pub allow_preview: Option<bool>,
}

/// 应用本地状态。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct State {
    /// 上次检查时间（RFC3339）。
    #[serde(default)]
    pub last_check: Option<String>,
    #[serde(default)]
    pub last_installed_kb: Option<u32>,
    /// KB 号 → 已验证哈希。
    #[serde(default)]
    pub verified_hashes: HashMap<String, VerifiedHash>,
    /// GUI 设置（CLI 不使用）。
    #[serde(default)]
    pub settings: GuiSettings,
}

impl State {
    /// 读取状态；文件不存在或损坏时返回默认值。
    pub fn load() -> State {
        let Ok(path) = paths::state_path() else {
            return State::default();
        };
        let Ok(text) = fs::read_to_string(&path) else {
            return State::default();
        };
        serde_json::from_str(&text)
            .inspect_err(|e| tracing::warn!("state.json 解析失败，忽略: {e}"))
            .unwrap_or_default()
    }

    /// 保存状态到 state.json。
    pub fn save(&self) -> Result<()> {
        let path = paths::state_path()?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&path, serde_json::to_string_pretty(self)?)?;
        Ok(())
    }

    /// 记录一次通过校验的安装包哈希。
    pub fn record_verified(&mut self, kb: u32, sha256: String, size_bytes: u64) {
        self.verified_hashes.insert(
            kb.to_string(),
            VerifiedHash {
                sha256,
                size_bytes,
                verified_at: chrono::Utc::now().to_rfc3339(),
            },
        );
    }

    /// 查询某个 KB 的已验证哈希。
    pub fn verified_hash(&self, kb: u32) -> Option<&VerifiedHash> {
        self.verified_hashes.get(&kb.to_string())
    }
}
