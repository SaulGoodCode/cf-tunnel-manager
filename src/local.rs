//! 本机 cloudflared 状态：Windows 服务状态 + metrics `/ready` 探测 + 服务重启。

use std::ffi::OsStr;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use serde::Deserialize;
use windows_service::service::{ServiceAccess, ServiceState};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

/// cloudflared 默认在 20241-20245 中第一个空闲端口上开启 metrics。
pub const DEFAULT_METRICS_PORTS: std::ops::RangeInclusive<u16> = 20241..=20245;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadyInfo {
    #[serde(default)]
    pub status: u16,
    #[serde(default)]
    pub ready_connections: u32,
    #[serde(default)]
    pub connector_id: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Probe {
    /// /ready 返回 200，隧道有可用连接
    Ready(ReadyInfo),
    /// metrics 可达，但返回非 200（进程活着，隧道断了——“假在线”）
    NotReady(ReadyInfo),
    /// metrics 端口不可达（进程不在或 metrics 被关闭）
    Unreachable(String),
}

impl PartialEq for ReadyInfo {
    fn eq(&self, o: &Self) -> bool {
        self.status == o.status && self.ready_connections == o.ready_connections
    }
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(3))
        .build()
}

/// 探测指定端口的 /ready。
pub fn probe_ready(port: u16) -> Probe {
    let url = format!("http://127.0.0.1:{port}/ready");
    match agent().get(&url).call() {
        Ok(resp) => match resp.into_json::<ReadyInfo>() {
            Ok(info) => Probe::Ready(info),
            Err(e) => Probe::Unreachable(format!("解析 /ready 失败: {e}")),
        },
        Err(ureq::Error::Status(_, resp)) => {
            let info = resp.into_json::<ReadyInfo>().unwrap_or_default();
            Probe::NotReady(info)
        }
        Err(e) => Probe::Unreachable(e.to_string()),
    }
}

/// 在默认端口范围内查找 cloudflared 的 metrics 端口（返回第一个能响应 /ready 的端口）。
pub fn discover_metrics_port() -> Option<u16> {
    let quick = ureq::AgentBuilder::new()
        .timeout(Duration::from_millis(800))
        .build();
    DEFAULT_METRICS_PORTS.into_iter().find(|p| {
        let url = format!("http://127.0.0.1:{p}/ready");
        match quick.get(&url).call() {
            Ok(_) => true,
            // 503 也说明这是 cloudflared 的 metrics 服务
            Err(ureq::Error::Status(code, _)) => code == 503,
            Err(_) => false,
        }
    })
}

#[derive(Debug, Clone, PartialEq)]
pub enum SvcState {
    Running,
    Stopped,
    Pending(String),
    NotInstalled,
    Error(String),
}

impl SvcState {
    pub fn label(&self) -> String {
        match self {
            SvcState::Running => "运行中".into(),
            SvcState::Stopped => "已停止".into(),
            SvcState::Pending(s) => format!("切换中 ({s})"),
            SvcState::NotInstalled => "未安装".into(),
            SvcState::Error(e) => format!("查询失败: {e}"),
        }
    }
}

pub fn service_state(name: &str) -> SvcState {
    let mgr = match ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT) {
        Ok(m) => m,
        Err(e) => return SvcState::Error(e.to_string()),
    };
    let svc = match mgr.open_service(name, ServiceAccess::QUERY_STATUS) {
        Ok(s) => s,
        // 1060 = ERROR_SERVICE_DOES_NOT_EXIST
        Err(windows_service::Error::Winapi(e)) if e.raw_os_error() == Some(1060) => {
            return SvcState::NotInstalled;
        }
        Err(e) => return SvcState::Error(e.to_string()),
    };
    match svc.query_status() {
        Ok(st) => match st.current_state {
            ServiceState::Running => SvcState::Running,
            ServiceState::Stopped => SvcState::Stopped,
            other => SvcState::Pending(format!("{other:?}")),
        },
        Err(e) => SvcState::Error(e.to_string()),
    }
}

/// 当前进程是否有权限启停该服务（通常需要管理员）。
pub fn can_control_service(name: &str) -> bool {
    ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .and_then(|m| {
            m.open_service(
                name,
                ServiceAccess::QUERY_STATUS | ServiceAccess::START | ServiceAccess::STOP,
            )
        })
        .is_ok()
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SvcAction {
    Start,
    Stop,
    Restart,
}

impl SvcAction {
    pub fn label(self) -> &'static str {
        match self {
            SvcAction::Start => "启动",
            SvcAction::Stop => "停止",
            SvcAction::Restart => "重启",
        }
    }
    fn ps_cmdlet(self) -> &'static str {
        match self {
            SvcAction::Start => "Start-Service",
            SvcAction::Stop => "Stop-Service",
            SvcAction::Restart => "Restart-Service",
        }
    }
}

fn wait_state(svc: &windows_service::service::Service, want: ServiceState) -> Result<bool> {
    for _ in 0..60 {
        if svc.query_status()?.current_state == want {
            return Ok(true);
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    Ok(false)
}

/// 直接通过 SCM 控制服务（需要管理员权限）。
pub fn control_service_direct(name: &str, action: SvcAction) -> Result<()> {
    let mgr = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)?;
    let svc = mgr
        .open_service(
            name,
            ServiceAccess::QUERY_STATUS | ServiceAccess::START | ServiceAccess::STOP,
        )
        .context("打开服务失败（需要管理员权限）")?;

    if matches!(action, SvcAction::Stop | SvcAction::Restart)
        && svc.query_status()?.current_state != ServiceState::Stopped
    {
        svc.stop().context("停止服务失败")?;
        if !wait_state(&svc, ServiceState::Stopped)? {
            return Err(anyhow!("等待服务停止超时"));
        }
    }
    if matches!(action, SvcAction::Start | SvcAction::Restart)
        && svc.query_status()?.current_state != ServiceState::Running
    {
        svc.start::<&OsStr>(&[]).context("启动服务失败")?;
        if !wait_state(&svc, ServiceState::Running)? {
            return Err(anyhow!("等待服务启动超时"));
        }
    }
    Ok(())
}

/// 通过 UAC 提权控制服务（会弹出 UAC 确认框）。
pub fn control_service_elevated(name: &str, action: SvcAction) -> Result<()> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    // 服务名只允许安全字符，防止命令注入
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(anyhow!("服务名包含非法字符"));
    }
    let inner = format!("{} -Name {name} -Force", action.ps_cmdlet());
    let status = std::process::Command::new("powershell")
        .creation_flags(CREATE_NO_WINDOW)
        .args([
            "-NoProfile",
            "-Command",
            &format!(
                "Start-Process powershell -Verb RunAs -Wait -WindowStyle Hidden -ArgumentList '-NoProfile','-Command','{inner}'"
            ),
        ])
        .status()
        .context("无法启动 powershell")?;
    if status.success() {
        Ok(())
    } else {
        Err(anyhow!("提权{}失败或被取消", action.label()))
    }
}

/// 有权限时直接控制，否则走 UAC 提权。返回执行方式说明。
pub fn control_service(name: &str, action: SvcAction) -> Result<&'static str> {
    if can_control_service(name) {
        control_service_direct(name, action).map(|_| "直接执行")
    } else {
        control_service_elevated(name, action).map(|_| "通过 UAC 提权执行")
    }
}

// ---------------------------------------------------------------------------
// 连接协议（--protocol）

/// 读取服务的完整启动命令行
pub fn service_command(name: &str) -> Result<String> {
    let mgr = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)?;
    let svc = mgr.open_service(name, ServiceAccess::QUERY_CONFIG)?;
    Ok(svc
        .query_config()?
        .executable_path
        .to_string_lossy()
        .trim()
        .to_string())
}

/// 把命令行拆成 (程序路径部分, 参数部分)
fn split_exe(cmd: &str) -> (&str, &str) {
    let cmd = cmd.trim();
    if let Some(rest) = cmd.strip_prefix('"') {
        if let Some(end) = rest.find('"') {
            return (&cmd[..end + 2], &cmd[end + 2..]);
        }
    }
    match cmd.to_ascii_lowercase().find(".exe") {
        Some(i) => (&cmd[..i + 4], &cmd[i + 4..]),
        None => match cmd.find(' ') {
            Some(i) => (&cmd[..i], &cmd[i..]),
            None => (cmd, ""),
        },
    }
}

/// 从命令行中取出 --protocol 的值（未设置返回 None，即 auto）
pub fn protocol_of(cmd: &str) -> Option<String> {
    let (_, args) = split_exe(cmd);
    let toks: Vec<&str> = args.split_whitespace().collect();
    for (i, t) in toks.iter().enumerate() {
        if let Some(v) = t.strip_prefix("--protocol=") {
            return Some(v.to_string());
        }
        if *t == "--protocol" {
            return toks.get(i + 1).map(|s| s.to_string());
        }
    }
    None
}

/// 生成设置了新协议的命令行；`proto` 为 None 表示 auto（移除参数）
pub fn with_protocol(cmd: &str, proto: Option<&str>) -> Result<String> {
    let (exe, args) = split_exe(cmd);
    let mut toks: Vec<&str> = args.split_whitespace().collect();
    // 移除已有的 --protocol X / --protocol=X
    let mut i = 0;
    while i < toks.len() {
        if toks[i].starts_with("--protocol=") {
            toks.remove(i);
        } else if toks[i] == "--protocol" {
            toks.remove(i);
            if i < toks.len() {
                toks.remove(i);
            }
        } else {
            i += 1;
        }
    }
    let pos = toks
        .iter()
        .position(|t| *t == "tunnel")
        .ok_or_else(|| anyhow!("服务命令行中没有 tunnel 子命令，无法设置协议"))?;
    if let Some(p) = proto {
        toks.insert(pos + 1, p);
        toks.insert(pos + 1, "--protocol");
    }
    Ok(format!("{exe} {}", toks.join(" ")))
}

/// 修改服务的启动命令行（只改命令行，其余配置保持不变；需要管理员权限）
pub fn set_service_command(name: &str, cmd: &str) -> Result<()> {
    use windows_sys::Win32::System::Services::{ChangeServiceConfigW, SERVICE_NO_CHANGE};
    let mgr = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)?;
    let svc = mgr
        .open_service(name, ServiceAccess::CHANGE_CONFIG | ServiceAccess::QUERY_CONFIG)
        .context("打开服务失败（需要管理员权限）")?;
    let wide: Vec<u16> = cmd.encode_utf16().chain(std::iter::once(0)).collect();
    let ok = unsafe {
        ChangeServiceConfigW(
            svc.raw_handle(),
            SERVICE_NO_CHANGE,
            SERVICE_NO_CHANGE,
            SERVICE_NO_CHANGE,
            wide.as_ptr(),
            std::ptr::null(),
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    if ok == 0 {
        return Err(anyhow!("修改服务配置失败：{}", std::io::Error::last_os_error()));
    }
    let now = service_command(name)?;
    if now != cmd {
        return Err(anyhow!("修改后读回的命令行不一致：{now}"));
    }
    Ok(())
}

#[cfg(test)]
mod proto_tests {
    use super::*;

    const CUR: &str = r#""C:\Program Files (x86)\cloudflared\cloudflared.exe" tunnel --protocol http2 run --token-file C:\ProgramData\cloudflared\token"#;

    #[test]
    fn parse_and_rewrite() {
        assert_eq!(protocol_of(CUR).as_deref(), Some("http2"));
        let q = with_protocol(CUR, Some("quic")).unwrap();
        assert_eq!(
            q,
            r#""C:\Program Files (x86)\cloudflared\cloudflared.exe" tunnel --protocol quic run --token-file C:\ProgramData\cloudflared\token"#
        );
        let auto = with_protocol(CUR, None).unwrap();
        assert_eq!(
            auto,
            r#""C:\Program Files (x86)\cloudflared\cloudflared.exe" tunnel run --token-file C:\ProgramData\cloudflared\token"#
        );
        assert_eq!(protocol_of(&auto), None);
        // 往返
        assert_eq!(with_protocol(&auto, Some("http2")).unwrap(), CUR);
        // --protocol= 形式与未加引号的路径
        let c2 = r"C:\cf\cloudflared.exe tunnel --protocol=quic run --token abc";
        assert_eq!(protocol_of(c2).as_deref(), Some("quic"));
        assert_eq!(with_protocol(c2, Some("http2")).unwrap(), r"C:\cf\cloudflared.exe tunnel --protocol http2 run --token abc");
        assert!(with_protocol(r"C:\x.exe run", Some("quic")).is_err());
    }

    #[test]
    fn read_real_service() {
        let cmd = service_command("Cloudflared").unwrap();
        println!("protocol = {:?}", protocol_of(&cmd));
        assert!(with_protocol(&cmd, Some("quic")).unwrap().contains("--protocol quic"));
    }
}
