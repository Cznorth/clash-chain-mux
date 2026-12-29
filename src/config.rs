//! 配置持久化：`%APPDATA%\clash-chain-mux\config.json`

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::proxy::{Kind, Proxy};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RowConfig {
    pub raw: String,
    #[serde(default)]
    pub name: String,
    pub port: u16,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub head_enabled: bool,
    pub head: Proxy,
    pub default_kind: Kind,
    pub base_port: u16,
    pub listen_lan: bool,
    pub probe_url: String,
    pub auto_probe: bool,
    pub rows: Vec<RowConfig>,
    /// 左侧输入框原文（含还没点「解析」的行），重开软件时原样恢复
    pub input: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            head_enabled: true,
            head: Proxy {
                kind: Kind::Http,
                host: "127.0.0.1".into(),
                port: 7890,
                username: String::new(),
                password: String::new(),
            },
            default_kind: Kind::Socks5,
            base_port: 20000,
            listen_lan: false,
            probe_url: crate::inbound::DEFAULT_PROBE_URL.into(),
            auto_probe: true,
            rows: Vec::new(),
            input: String::new(),
        }
    }
}

pub fn config_path() -> PathBuf {
    let base = std::env::var("APPDATA")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("clash-chain-mux").join("config.json")
}

pub fn load() -> Config {
    let path = config_path();
    match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_default(),
        Err(_) => Config::default(),
    }
}

pub fn save(config: &Config) -> Result<(), String> {
    let path = config_path();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("创建配置目录失败：{e}"))?;
    }
    let text = serde_json::to_string_pretty(config).map_err(|e| format!("序列化配置失败：{e}"))?;
    // 先写临时文件再改名，避免写到一半崩溃把配置写坏
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text).map_err(|e| format!("写入配置失败：{e}"))?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("写入配置失败：{e}"))?;
    Ok(())
}
