//! 配置：普通设置存 %APPDATA%\cf-tunnel-manager\config.json，API 令牌存 Windows 凭据管理器。

use std::path::PathBuf;

use anyhow::Result;
use serde::{Deserialize, Serialize};

const KEYRING_SERVICE: &str = "cf-tunnel-manager";
const KEYRING_USER: &str = "cloudflare-api-token";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    /// Windows 服务名
    pub service_name: String,
    /// metrics 端口，0 表示自动探测（20241-20245）
    pub metrics_port: u16,
    /// 本地检测间隔（秒）
    pub poll_secs: u64,
    /// 连续多少次检测失败后重启
    pub fail_threshold: u32,
    /// 两次自动重启之间的最小间隔（秒）
    pub restart_cooldown_secs: u64,
    /// 是否自动重启
    pub auto_restart: bool,
    /// 云端隧道状态刷新间隔（秒）
    pub cloud_poll_secs: u64,
    /// Cloudflare 账户 ID
    pub account_id: String,
    /// 本机运行的隧道 ID（用于高亮/默认选择）
    pub local_tunnel_id: String,
    /// 用户手动停止了服务：此时不自动重启，直到用户再次启动/重启
    pub manual_stop: bool,
    /// 点击窗口关闭按钮时最小化到托盘（而不是退出）
    pub close_to_tray: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            service_name: "Cloudflared".into(),
            metrics_port: 0,
            poll_secs: 15,
            fail_threshold: 4,
            restart_cooldown_secs: 180,
            auto_restart: true,
            cloud_poll_secs: 60,
            account_id: String::new(),
            local_tunnel_id: String::new(),
            manual_stop: false,
            close_to_tray: true,
        }
    }
}

fn config_path() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("cf-tunnel-manager")
        .join("config.json")
}

impl AppConfig {
    pub fn load() -> Self {
        std::fs::read_to_string(config_path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) -> Result<()> {
        let p = config_path();
        if let Some(dir) = p.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(p, serde_json::to_string_pretty(self)?)?;
        Ok(())
    }
}

pub fn load_token() -> Option<String> {
    keyring::Entry::new(KEYRING_SERVICE, KEYRING_USER)
        .ok()?
        .get_password()
        .ok()
        .filter(|s| !s.is_empty())
}

pub fn save_token(token: &str) -> Result<()> {
    let e = keyring::Entry::new(KEYRING_SERVICE, KEYRING_USER)?;
    if token.is_empty() {
        let _ = e.delete_credential();
    } else {
        e.set_password(token)?;
    }
    Ok(())
}
