//! cloudflared 版本检测与升级。
//!
//! 升级流程（需要管理员权限）：
//!   下载 GitHub 发布的 exe → 校验 SHA256 → 试运行确认版本 → 停止服务
//!   → 备份旧 exe 为 .bak → 替换 → 启动服务 → 启动失败则自动回滚。

use std::io::{Read, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use windows_service::service::ServiceAccess;
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

use crate::local::{self, SvcAction};

const RELEASE_API: &str = "https://api.github.com/repos/cloudflare/cloudflared/releases/latest";
pub const RELEASES_PAGE: &str = "https://github.com/cloudflare/cloudflared/releases";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, Deserialize)]
pub struct Asset {
    pub name: String,
    pub browser_download_url: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub digest: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Release {
    pub tag_name: String,
    #[serde(default)]
    pub html_url: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub published_at: String,
    #[serde(default)]
    pub assets: Vec<Asset>,
}

/// 本机安装信息
#[derive(Debug, Clone)]
pub struct LocalInstall {
    pub exe: PathBuf,
    pub version: String,
    /// "amd64" / "386" / "arm64"
    pub arch: &'static str,
}

/// 把 "2026.11.1" 解析为可比较的数字序列
pub fn parse_version(v: &str) -> Vec<u64> {
    v.trim()
        .trim_start_matches('v')
        .split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty())
        .filter_map(|s| s.parse().ok())
        .collect()
}

pub fn is_newer(latest: &str, current: &str) -> bool {
    let (a, b) = (parse_version(latest), parse_version(current));
    !a.is_empty() && !b.is_empty() && a > b
}

/// 从服务配置中取 cloudflared.exe 路径
pub fn service_exe_path(service: &str) -> Result<PathBuf> {
    let mgr = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)?;
    let svc = mgr.open_service(service, ServiceAccess::QUERY_CONFIG).map_err(|e| match e {
        windows_service::Error::Winapi(ref w) if w.raw_os_error() == Some(1060) => {
            anyhow!("未安装 cloudflared 服务")
        }
        e => anyhow!("无法读取服务配置：{e}"),
    })?;
    let cmd = svc.query_config()?.executable_path.to_string_lossy().to_string();
    let cmd = cmd.trim();
    let path = if let Some(rest) = cmd.strip_prefix('"') {
        rest.split('"').next().unwrap_or("").to_string()
    } else {
        match cmd.to_ascii_lowercase().find(".exe") {
            Some(i) => cmd[..i + 4].to_string(),
            None => cmd.split_whitespace().next().unwrap_or("").to_string(),
        }
    };
    if path.is_empty() {
        bail!("无法解析服务程序路径：{cmd}");
    }
    Ok(PathBuf::from(path))
}

/// 读取 PE 头判断 exe 架构
fn exe_arch(path: &Path) -> Result<&'static str> {
    let mut f = std::fs::File::open(path)?;
    let mut buf = vec![0u8; 4096];
    let n = f.read(&mut buf)?;
    buf.truncate(n);
    let pe = u32::from_le_bytes(buf.get(0x3c..0x40).context("不是有效的 exe")?.try_into()?) as usize;
    if buf.get(pe..pe + 4) != Some(b"PE\0\0") {
        bail!("不是有效的 PE 文件");
    }
    let machine = u16::from_le_bytes(buf.get(pe + 4..pe + 6).context("PE 头损坏")?.try_into()?);
    Ok(match machine {
        0x8664 => "amd64",
        0x014c => "386",
        0xAA64 => "arm64",
        _ => "amd64",
    })
}

/// 运行 `cloudflared --version`，返回版本号（如 "2026.11.1"）
pub fn exe_version(path: &Path) -> Result<String> {
    let out = std::process::Command::new(path)
        .arg("--version")
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .with_context(|| format!("无法运行 {}", path.display()))?;
    let text = String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
    // "cloudflared version 2026.11.1 (built 2026-11-17T05:28 UTC)"
    text.split_whitespace()
        .skip_while(|w| *w != "version")
        .nth(1)
        .map(|s| s.to_string())
        .ok_or_else(|| anyhow!("无法识别版本输出：{}", text.trim()))
}

pub fn local_install(service: &str) -> Result<LocalInstall> {
    let exe = service_exe_path(service)?;
    if !exe.exists() {
        bail!("找不到 {}", exe.display());
    }
    Ok(LocalInstall {
        version: exe_version(&exe)?,
        arch: exe_arch(&exe).unwrap_or("amd64"),
        exe,
    })
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(15))
        .timeout_read(Duration::from_secs(60))
        .user_agent("cf-tunnel-manager")
        .build()
}

pub fn latest_release() -> Result<Release> {
    let resp = agent()
        .get(RELEASE_API)
        .set("Accept", "application/vnd.github+json")
        .call()
        .map_err(|e| match e {
            ureq::Error::Status(403, _) => anyhow!("GitHub API 访问次数超限，请稍后再试"),
            e => anyhow!("访问 GitHub 失败：{e}"),
        })?;
    Ok(resp.into_json()?)
}

impl Release {
    pub fn asset_for(&self, arch: &str) -> Option<&Asset> {
        let name = format!("cloudflared-windows-{arch}.exe");
        self.assets.iter().find(|a| a.name == name)
    }

    /// 期望的 SHA256：优先用 API 的 digest 字段，其次从发布说明里找 "文件名: 哈希"
    pub fn sha256_for(&self, asset: &Asset) -> Option<String> {
        if let Some(d) = asset.digest.as_deref().and_then(|d| d.strip_prefix("sha256:")) {
            return Some(d.to_ascii_lowercase());
        }
        self.body.lines().find_map(|l| {
            let l = l.trim();
            let rest = l.strip_prefix(&asset.name)?.trim_start_matches([':', ' ']);
            let h = rest.split_whitespace().next()?;
            (h.len() == 64 && h.chars().all(|c| c.is_ascii_hexdigit())).then(|| h.to_ascii_lowercase())
        })
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// 下载并校验，返回临时文件路径。`progress(已下载, 总大小)`
pub fn download_verified(
    release: &Release,
    arch: &str,
    progress: impl Fn(u64, u64),
) -> Result<PathBuf> {
    let asset = release
        .asset_for(arch)
        .ok_or_else(|| anyhow!("该版本没有 windows-{arch} 的 exe"))?;
    let expected = release
        .sha256_for(asset)
        .ok_or_else(|| anyhow!("发布信息中没有 SHA256，无法校验，已取消"))?;

    let dir = std::env::temp_dir().join("cf-tunnel-manager");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("cloudflared-{}-{arch}.exe", release.tag_name));

    let resp = agent()
        .get(&asset.browser_download_url)
        .call()
        .map_err(|e| anyhow!("下载失败：{e}"))?;
    let total = resp
        .header("Content-Length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(asset.size);
    let mut reader = resp.into_reader();
    let mut file = std::fs::File::create(&path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut done = 0u64;
    loop {
        let n = reader.read(&mut buf).context("下载中断")?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        file.write_all(&buf[..n])?;
        done += n as u64;
        progress(done, total);
    }
    file.flush()?;
    drop(file);

    let actual = hex(&hasher.finalize());
    if actual != expected {
        let _ = std::fs::remove_file(&path);
        bail!("SHA256 校验失败（期望 {expected}，实际 {actual}），已删除下载文件");
    }
    Ok(path)
}

/// 用新 exe 替换服务程序并重启服务；失败时回滚。返回升级后的版本。
pub fn install(service: &str, target: &Path, new_exe: &Path, log: impl Fn(String)) -> Result<String> {
    if !local::can_control_service(service) {
        bail!("需要管理员权限：请以管理员身份运行本程序后再升级");
    }
    let new_ver = exe_version(new_exe).context("新版本无法运行")?;
    log(format!("新程序自检通过：{new_ver}"));

    log("停止服务…".into());
    local::control_service_direct(service, SvcAction::Stop)?;

    let backup = target.with_extension("exe.bak");
    let _ = std::fs::remove_file(&backup);
    // 服务停止后进程可能还要片刻才退出，重试几次
    let mut renamed = Err(anyhow!("未尝试"));
    for _ in 0..20 {
        renamed = std::fs::rename(target, &backup).map_err(Into::into);
        if renamed.is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    if let Err(e) = renamed {
        let _ = local::control_service_direct(service, SvcAction::Start);
        bail!("无法替换旧程序（{e}），已重新启动原服务");
    }
    log(format!("旧版本已备份为 {}", backup.display()));

    let rollback = |why: String| -> anyhow::Error {
        let _ = std::fs::remove_file(target);
        let _ = std::fs::rename(&backup, target);
        let _ = local::control_service_direct(service, SvcAction::Start);
        anyhow!("{why}；已回滚到旧版本")
    };

    if let Err(e) = std::fs::copy(new_exe, target) {
        return Err(rollback(format!("复制新程序失败：{e}")));
    }
    log("启动服务…".into());
    if let Err(e) = local::control_service_direct(service, SvcAction::Start) {
        return Err(rollback(format!("新版本服务启动失败：{e:#}")));
    }
    let _ = std::fs::remove_file(new_exe);
    exe_version(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_compare() {
        assert!(is_newer("2026.12.1", "2026.11.1"));
        assert!(is_newer("2026.12.10", "2026.12.9"));
        assert!(!is_newer("2026.11.1", "2026.11.1"));
        assert!(!is_newer("2026.1.0", "2026.11.1"));
    }

    #[test]
    fn local_and_latest() {
        let l = local_install("Cloudflared").expect("local");
        println!("local: {} {} {}", l.exe.display(), l.version, l.arch);
        let r = latest_release().expect("latest");
        let a = r.asset_for(l.arch).expect("asset");
        println!("latest: {} asset={} sha={:?} newer={}", r.tag_name, a.name, r.sha256_for(a), is_newer(&r.tag_name, &l.version));
        // 发布说明中的哈希与 digest 字段一致
        let mut no_digest = a.clone();
        no_digest.digest = None;
        assert_eq!(r.sha256_for(a), r.sha256_for(&no_digest));
    }

    #[test]
    #[ignore]
    fn download_386() {
        let r = latest_release().unwrap();
        let p = download_verified(&r, "386", |_, _| {}).expect("download");
        println!("downloaded {} version {}", p.display(), exe_version(&p).unwrap());
        std::fs::remove_file(p).unwrap();
    }
}
