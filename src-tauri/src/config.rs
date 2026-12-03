use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

/// Границы памяти Java (MiB), доступны в настройках лаунчера.
pub const MIN_MEMORY_LIMIT_MB: u32 = 256;
pub const MAX_MEMORY_LIMIT_MB: u32 = 32768;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub nickname: Option<String>,
    pub source_url: String,
    pub poll_interval_secs: u64,
    /// Начальный размер heap Java, MiB (-Xms).
    pub min_memory_mb: u32,
    /// Предел heap Java, MiB (-Xmx).
    pub max_memory_mb: u32,
    pub installed: Vec<InstalledModpack>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            nickname: None,
            source_url: String::new(),
            poll_interval_secs: 60,
            min_memory_mb: 512,
            max_memory_mb: 4096,
            installed: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstalledModpack {
    pub id: String,
    pub name: String,
    pub instance_name: String,
    pub download_url: String,
    pub file_name: String,
    pub installed_at: String,
    #[serde(default)]
    pub remote_marker: Option<String>,
}

pub fn config_path(data_dir: &Path) -> PathBuf {
    data_dir.join("config.json")
}

pub fn load(data_dir: &Path) -> Result<AppConfig> {
    let path = config_path(data_dir);
    if !path.exists() {
        return Ok(AppConfig::default());
    }
    let raw = fs::read_to_string(&path)
        .with_context(|| format!("failed to read config: {}", path.display()))?;
    let cfg = serde_json::from_str(&raw)
        .with_context(|| format!("failed to parse config: {}", path.display()))?;
    Ok(cfg)
}

pub fn save(data_dir: &Path, cfg: &AppConfig) -> Result<()> {
    fs::create_dir_all(data_dir)
        .with_context(|| format!("failed to create data dir: {}", data_dir.display()))?;
    let path = config_path(data_dir);
    let raw = serde_json::to_string_pretty(cfg).context("failed to serialize config")?;
    fs::write(&path, raw).with_context(|| format!("failed to write config: {}", path.display()))?;
    Ok(())
}
