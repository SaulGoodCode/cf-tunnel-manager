//! 全新安装 cloudflared 并注册为 Windows 服务。
//!
//! 流程：校验隧道令牌 → 下载 GitHub 最新 exe → 校验 SHA256 → 复制到
//! C:\Program Files (x86)\cloudflared → `cloudflared service install <令牌>` → 等待服务运行。

use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

use crate::local::{self, SvcAction, SvcState};
use crate::updater;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// cloudflared 注册的服务名固定为 Cloudflared
pub const SERVICE_NAME: &str = "Cloudflared";

pub fn install_dir() -> PathBuf {
    let base = std::env::var_os("ProgramFiles(x86)")
        .or_else(|| std::env::var_os("ProgramFiles"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Program Files (x86)"));
    base.join("cloudflared")
}

/// 是否有创建服务的权限（即是否以管理员运行）
pub fn is_admin() -> bool {
    ServiceManager::local_computer(
        None::<&str>,
        ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
    )
    .is_ok()
}

/// 隧道令牌是 base64 编码的 JSON：{"a": 账户ID, "t": 隧道ID, "s": 密钥}
/// 返回 (账户ID, 隧道ID)，不返回密钥。
pub fn parse_token(token: &str) -> Result<(String, String)> {
    let token = token.trim();
    // 兼容用户直接粘贴整条安装命令
    let token = token
        .split_whitespace()
        .last()
        .ok_or_else(|| anyhow!("令牌为空"))?;
    let engines = [
        base64::engine::general_purpose::STANDARD,
        base64::engine::general_purpose::STANDARD_NO_PAD,
        base64::engine::general_purpose::URL_SAFE,
        base64::engine::general_purpose::URL_SAFE_NO_PAD,
    ];
    let bytes = engines
        .iter()
        .find_map(|e| e.decode(token).ok())
        .ok_or_else(|| anyhow!("令牌格式不正确（不是有效的 base64）"))?;
    let v: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|_| anyhow!("令牌格式不正确（内容不是 JSON）"))?;
    let get = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
    let (a, t, s) = (get("a"), get("t"), get("s"));
    if a.is_empty() || t.is_empty() || s.is_empty() {
        bail!("令牌缺少必要字段，请确认复制的是完整的隧道令牌");
    }
    Ok((a, t))
}

/// 去掉用户可能粘贴进来的命令前缀，只保留令牌本身
pub fn clean_token(token: &str) -> String {
    token.split_whitespace().last().unwrap_or("").to_string()
}

fn release_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86" => "386",
        _ => "amd64",
    }
}

/// 执行安装，返回 (安装版本, 隧道ID)
pub fn install(token: &str, progress: impl Fn(String)) -> Result<(String, String)> {
    let token = clean_token(token);
    let (_, tunnel_id) = parse_token(&token)?;
    if !is_admin() {
        bail!("需要管理员权限：请以管理员身份运行本程序后再安装");
    }
    if local::service_state(SERVICE_NAME) != SvcState::NotInstalled {
        bail!("系统中已存在 {SERVICE_NAME} 服务，无需重复安装");
    }

    progress("获取最新版本信息…".into());
    let release = updater::latest_release()?;
    let arch = release_arch();
    let file = updater::download_verified(&release, arch, |done, total| {
        let mb = |b: u64| b as f64 / 1048576.0;
        progress(if total > 0 {
            format!(
                "下载 cloudflared {} 中 {:.1}/{:.1} MB（{:.0}%）",
                release.tag_name,
                mb(done),
                mb(total),
                done as f64 * 100.0 / total as f64
            )
        } else {
            format!("下载中 {:.1} MB", mb(done))
        });
    })?;
    progress("下载完成，SHA256 校验通过".into());
    let ver = updater::exe_version(&file).context("下载的程序无法运行")?;

    let dir = install_dir();
    std::fs::create_dir_all(&dir).with_context(|| format!("无法创建目录 {}", dir.display()))?;
    let exe = dir.join("cloudflared.exe");
    if exe.exists() {
        let bak = exe.with_extension("exe.bak");
        let _ = std::fs::remove_file(&bak);
        std::fs::rename(&exe, &bak).context("无法备份已有的 cloudflared.exe")?;
    }
    std::fs::copy(&file, &exe).with_context(|| format!("无法写入 {}", exe.display()))?;
    let _ = std::fs::remove_file(&file);
    progress(format!("已安装到 {}", exe.display()));

    progress("注册 Windows 服务…".into());
    let out = std::process::Command::new(&exe)
        .args(["service", "install", &token])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .context("无法运行 cloudflared service install")?;
    if !out.status.success() {
        let msg = String::from_utf8_lossy(&out.stderr).to_string() + &String::from_utf8_lossy(&out.stdout);
        // 输出里不会包含完整令牌，但保险起见仍做替换
        bail!("注册服务失败：{}", msg.replace(&token, "<令牌>").trim());
    }

    progress("等待服务启动…".into());
    for i in 0..40 {
        match local::service_state(SERVICE_NAME) {
            SvcState::Running => return Ok((ver, tunnel_id)),
            SvcState::Stopped if i == 6 => {
                let _ = local::control_service_direct(SERVICE_NAME, SvcAction::Start);
            }
            _ => {}
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    if local::service_state(SERVICE_NAME) == SvcState::Running {
        Ok((ver, tunnel_id))
    } else {
        Err(anyhow!("服务已注册，但未能启动，请在监控页点“启动服务”重试"))
    }
}

/// 检测 Cloudflare 隧道域名是否被代理软件（Clash/mihomo 等）解析成 fake-ip（198.18.0.0/15）
pub fn fake_ip_detected() -> Option<String> {
    use std::net::{IpAddr, ToSocketAddrs};
    let addrs = ("region1.v2.argotunnel.com", 7844).to_socket_addrs().ok()?;
    addrs.map(|a| a.ip()).find_map(|ip| match ip {
        IpAddr::V4(v4) if v4.octets()[0] == 198 && (v4.octets()[1] & 0xFE) == 18 => Some(v4.to_string()),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_parsing() {
        let raw = r#"{"a":"acc123","t":"tun-456","s":"c2VjcmV0"}"#;
        let tok = base64::engine::general_purpose::STANDARD.encode(raw);
        assert_eq!(parse_token(&tok).unwrap(), ("acc123".into(), "tun-456".into()));
        let cmd = format!("cloudflared.exe service install {tok}");
        assert_eq!(parse_token(&cmd).unwrap().1, "tun-456");
        assert_eq!(clean_token(&cmd), tok);
        assert!(parse_token("not-a-token").is_err());
        let missing = base64::engine::general_purpose::STANDARD.encode(r#"{"a":"x","t":"y"}"#);
        assert!(parse_token(&missing).is_err());
    }

    #[test]
    fn detect_fake_ip() {
        println!("fake-ip: {:?}", fake_ip_detected());
    }
}
