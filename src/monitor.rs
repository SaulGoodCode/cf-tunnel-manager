//! 后台监控线程：周期性探测本地 cloudflared、拉取云端隧道状态，必要时自动重启服务。

use std::collections::VecDeque;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::cf_api::{Account, CfClient, Tunnel, TunnelConfig, Zone};
use crate::config::AppConfig;
use crate::local::{self, Probe, SvcAction, SvcState};
use crate::installer;
use crate::updater::{self, LocalInstall, Release};

pub struct Shared {
    pub cfg: AppConfig,
    pub token: Option<String>,

    // 本地
    pub svc: SvcState,
    pub can_control: bool,
    /// 本程序是否以管理员身份运行
    pub is_admin: bool,
    /// 服务配置的连接协议：None=未知（未安装/读取失败），Some(None)=自动，Some(Some(x))=指定
    pub svc_protocol: Option<Option<String>>,
    pub metrics_port: Option<u16>,
    pub probe: Option<Probe>,
    pub fail_count: u32,
    pub last_check: Option<String>,
    pub last_ok: Option<String>,
    pub last_restart: Option<Instant>,
    pub restart_count: u32,
    /// 正在执行的服务操作（启动/停止/重启）
    pub busy_action: Option<SvcAction>,

    // 云端
    pub accounts: Vec<Account>,
    pub zones: Vec<Zone>,
    pub zones_err: Option<String>,
    pub tunnels: Vec<Tunnel>,
    pub tunnels_err: Option<String>,
    pub tunnels_updated: Option<String>,

    // 路由
    pub route_cfg: Option<(String, TunnelConfig)>,
    pub route_busy: bool,
    pub route_err: Option<String>,

    // cloudflared 版本
    pub local_ver: Option<LocalInstall>,
    pub local_ver_err: Option<String>,
    pub latest: Option<Release>,
    pub latest_err: Option<String>,
    pub ver_checked: Option<String>,
    pub ver_checking: bool,
    pub upgrading: bool,
    pub upgrade_progress: Option<String>,

    // 全新安装
    pub installing: bool,
    pub install_progress: Option<String>,
    /// 检测到代理 fake-ip 时为被解析成的地址
    pub fake_ip: Option<String>,

    pub log: VecDeque<String>,
}

impl Shared {
    pub fn new(cfg: AppConfig, token: Option<String>) -> Self {
        Self {
            cfg,
            token,
            svc: SvcState::Pending("检测中".into()),
            can_control: false,
            is_admin: false,
            svc_protocol: None,
            metrics_port: None,
            probe: None,
            fail_count: 0,
            last_check: None,
            last_ok: None,
            last_restart: None,
            restart_count: 0,
            busy_action: None,
            accounts: vec![],
            zones: vec![],
            zones_err: None,
            tunnels: vec![],
            tunnels_err: None,
            tunnels_updated: None,
            route_cfg: None,
            route_busy: false,
            route_err: None,
            local_ver: None,
            local_ver_err: None,
            latest: None,
            latest_err: None,
            ver_checked: None,
            ver_checking: false,
            upgrading: false,
            upgrade_progress: None,
            installing: false,
            install_progress: None,
            fake_ip: None,
            log: VecDeque::new(),
        }
    }

    pub fn log(&mut self, msg: impl AsRef<str>) {
        let line = format!("{}  {}", now(), msg.as_ref());
        self.log.push_front(line);
        self.log.truncate(500);
    }

    /// 是否有可用升级
    pub fn upgrade_available(&self) -> bool {
        match (&self.latest, &self.local_ver) {
            (Some(r), Some(l)) => updater::is_newer(&r.tag_name, &l.version),
            _ => false,
        }
    }

    pub fn client(&self) -> Option<CfClient> {
        self.token.as_ref().map(CfClient::new)
    }
}

pub type SharedRef = Arc<Mutex<Shared>>;

pub fn now() -> String {
    chrono::Local::now().format("%m-%d %H:%M:%S").to_string()
}

/// 刷新云端隧道列表（可在任意线程调用）
pub fn refresh_tunnels(shared: &SharedRef) {
    let (client, account) = {
        let s = shared.lock().unwrap();
        (s.client(), s.cfg.account_id.clone())
    };
    let Some(client) = client else { return };
    if account.is_empty() {
        return;
    }
    let res = client.tunnels(&account);
    let mut s = shared.lock().unwrap();
    match res {
        Ok(t) => {
            s.tunnels = t;
            s.tunnels_err = None;
            s.tunnels_updated = Some(now());
        }
        Err(e) => {
            let msg = e.to_string();
            if s.tunnels_err.as_deref() != Some(msg.as_str()) {
                s.log(format!("获取隧道列表失败: {msg}"));
            }
            s.tunnels_err = Some(msg);
        }
    }
}

/// 执行服务操作（在后台线程调用，会阻塞直到完成）
/// 刷新账户下的域名列表
pub fn refresh_zones(shared: &SharedRef) {
    let (client, account) = {
        let s = shared.lock().unwrap();
        (s.client(), s.cfg.account_id.clone())
    };
    let Some(client) = client else { return };
    let res = client.zones(&account);
    let mut s = shared.lock().unwrap();
    match res {
        Ok(z) => {
            s.zones = z;
            s.zones_err = None;
        }
        Err(e) => {
            s.log(format!("获取域名列表失败：{e}（令牌需要 区域:读取 权限）"));
            s.zones_err = Some(e.to_string());
        }
    }
}

/// 读取本机版本；`online` 为 true 时同时查询 GitHub 最新版本
pub fn check_versions(shared: &SharedRef, online: bool) {
    let name = {
        let mut s = shared.lock().unwrap();
        if s.ver_checking {
            return;
        }
        s.ver_checking = true;
        s.cfg.service_name.clone()
    };
    let local = updater::local_install(&name);
    let latest = online.then(updater::latest_release);
    let mut s = shared.lock().unwrap();
    s.ver_checking = false;
    match local {
        Ok(l) => {
            s.local_ver = Some(l);
            s.local_ver_err = None;
        }
        Err(e) => s.local_ver_err = Some(format!("{e:#}")),
    }
    if let Some(latest) = latest {
        s.ver_checked = Some(now());
        match latest {
            Ok(r) => {
                s.latest = Some(r);
                s.latest_err = None;
            }
            Err(e) => s.latest_err = Some(format!("{e:#}")),
        }
        if s.upgrade_available() {
            let (l, c) = (
                s.latest.as_ref().unwrap().tag_name.clone(),
                s.local_ver.as_ref().unwrap().version.clone(),
            );
            s.log(format!("发现 cloudflared 新版本 {l}（当前 {c}）"));
        }
    }
}

/// 下载、校验并安装最新版 cloudflared（阻塞，在后台线程调用）
pub fn do_upgrade(shared: &SharedRef) {
    let (name, release, local) = {
        let mut s = shared.lock().unwrap();
        let (Some(r), Some(l)) = (s.latest.clone(), s.local_ver.clone()) else {
            s.log("升级失败：尚未获取版本信息");
            return;
        };
        if s.upgrading || s.busy_action.is_some() {
            return;
        }
        s.upgrading = true;
        s.upgrade_progress = Some("准备下载…".into());
        s.log(format!("开始升级 cloudflared：{} → {}", l.version, r.tag_name));
        (s.cfg.service_name.clone(), r, l)
    };

    let set_progress = |msg: String| {
        shared.lock().unwrap().upgrade_progress = Some(msg);
    };
    let log = |msg: String| {
        let mut s = shared.lock().unwrap();
        s.upgrade_progress = Some(msg.clone());
        s.log(msg);
    };

    let result = (|| -> anyhow::Result<String> {
        let file = updater::download_verified(&release, local.arch, |done, total| {
            let mb = |b: u64| b as f64 / 1048576.0;
            set_progress(if total > 0 {
                format!("下载中 {:.1}/{:.1} MB（{:.0}%）", mb(done), mb(total), done as f64 * 100.0 / total as f64)
            } else {
                format!("下载中 {:.1} MB", mb(done))
            });
        })?;
        log("下载完成，SHA256 校验通过".into());
        updater::install(&name, &local.exe, &file, log)
    })();

    let mut s = shared.lock().unwrap();
    s.upgrading = false;
    s.upgrade_progress = None;
    s.fail_count = 0;
    s.last_restart = Some(Instant::now());
    match result {
        Ok(v) => s.log(format!("cloudflared 升级成功，当前版本 {v}")),
        Err(e) => s.log(format!("cloudflared 升级失败：{e:#}")),
    }
    drop(s);
    check_versions(shared, false);
}

/// 安装来源
#[derive(Clone)]
pub enum InstallSource {
    /// 用户粘贴的隧道令牌
    Token(String),
    /// 账户中已有的隧道
    Existing(String),
    /// 新建隧道（名称）
    Create(String),
}

/// 全新安装 cloudflared 服务（阻塞，在后台线程调用）
pub fn do_install(shared: &SharedRef, source: InstallSource) {
    let (client, account) = {
        let mut s = shared.lock().unwrap();
        if s.installing {
            return;
        }
        s.installing = true;
        s.install_progress = Some("准备安装…".into());
        s.log("开始安装 cloudflared 服务");
        (s.client(), s.cfg.account_id.clone())
    };
    let log = |msg: String| {
        let mut s = shared.lock().unwrap();
        s.install_progress = Some(msg.clone());
        s.log(msg);
    };
    let progress = |msg: String| {
        shared.lock().unwrap().install_progress = Some(msg);
    };

    let result = (|| -> anyhow::Result<(String, String)> {
        let token = match source {
            InstallSource::Token(t) => t,
            InstallSource::Existing(id) => {
                let c = client.as_ref().ok_or_else(|| anyhow::anyhow!("未设置 API 令牌"))?;
                log("从 Cloudflare 获取隧道令牌…".into());
                c.tunnel_token(&account, &id)?
            }
            InstallSource::Create(name) => {
                let c = client.as_ref().ok_or_else(|| anyhow::anyhow!("未设置 API 令牌"))?;
                log(format!("在 Cloudflare 新建隧道 {name}…"));
                let t = c.create_tunnel(&account, &name)?;
                log(format!("隧道已创建：{}（{}）", t.name, t.id));
                c.tunnel_token(&account, &t.id)?
            }
        };
        installer::install(&token, |m| {
            if m.starts_with("下载") && m.contains('%') {
                progress(m)
            } else {
                log(m)
            }
        })
    })();

    let mut s = shared.lock().unwrap();
    s.installing = false;
    s.install_progress = None;
    match result {
        Ok((ver, tunnel_id)) => {
            s.cfg.service_name = installer::SERVICE_NAME.into();
            s.cfg.local_tunnel_id = tunnel_id;
            s.cfg.manual_stop = false;
            let _ = s.cfg.save();
            s.fail_count = 0;
            s.log(format!("cloudflared {ver} 安装完成，服务已启动"));
        }
        Err(e) => s.log(format!("安装失败：{e:#}")),
    }
    drop(s);
    refresh_tunnels(shared);
    check_versions(shared, false);
}

/// 切换连接协议：修改服务启动参数并重启服务。`proto` 为 None 表示自动
pub fn do_set_protocol(shared: &SharedRef, proto: Option<String>) {
    let label = proto.clone().unwrap_or_else(|| "auto（自动）".into());
    let name = {
        let mut s = shared.lock().unwrap();
        if s.busy_action.is_some() || s.upgrading || s.installing {
            return;
        }
        s.busy_action = Some(SvcAction::Restart);
        s.log(format!("切换连接协议为 {label}…"));
        s.cfg.service_name.clone()
    };
    let result = (|| -> anyhow::Result<String> {
        let old = local::service_command(&name)?;
        let new = local::with_protocol(&old, proto.as_deref())?;
        if new == old {
            return Ok("协议未变化".into());
        }
        local::set_service_command(&name, &new)?;
        if let Err(e) = local::control_service_direct(&name, SvcAction::Restart) {
            // 重启失败则恢复原命令行再启动
            let _ = local::set_service_command(&name, &old);
            let _ = local::control_service_direct(&name, SvcAction::Start);
            anyhow::bail!("新协议下服务启动失败（{e:#}），已恢复原配置");
        }
        Ok("服务已重启".into())
    })();
    let mut s = shared.lock().unwrap();
    s.busy_action = None;
    s.fail_count = 0;
    s.last_restart = Some(Instant::now());
    match result {
        Ok(m) => {
            s.cfg.manual_stop = false;
            let _ = s.cfg.save();
            s.svc_protocol = Some(proto);
            s.log(format!("连接协议已切换为 {label}，{m}"));
        }
        Err(e) => s.log(format!("切换协议失败：{e:#}")),
    }
}

pub fn do_service(shared: &SharedRef, action: SvcAction, reason: &str) {
    let name = {
        let mut s = shared.lock().unwrap();
        if s.busy_action.is_some() {
            return;
        }
        s.busy_action = Some(action);
        // 手动停止后不再自动重启；手动启动/重启则恢复监控
        if !reason.starts_with("自动") {
            s.cfg.manual_stop = action == SvcAction::Stop;
            let _ = s.cfg.save();
        }
        s.log(format!("正在{}服务（{reason}）…", action.label()));
        s.cfg.service_name.clone()
    };
    let res = local::control_service(&name, action);
    let mut s = shared.lock().unwrap();
    s.busy_action = None;
    s.fail_count = 0;
    if action != SvcAction::Stop {
        s.last_restart = Some(Instant::now());
    }
    match res {
        Ok(how) => {
            if action != SvcAction::Stop {
                s.restart_count += 1;
            }
            s.log(format!("服务{}成功（{how}）", action.label()));
        }
        Err(e) => {
            if action == SvcAction::Stop {
                // 停止失败时撤销“手动停止”标记，避免误关自动重启
                s.cfg.manual_stop = false;
                let _ = s.cfg.save();
            }
            s.log(format!("服务{}失败：{e:#}", action.label()));
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Health {
    Online,
    Offline,
    Stopped,
    NotInstalled,
    Unknown,
}

/// 用于托盘图标/提示的整体状态
pub fn health(s: &Shared) -> (Health, String) {
    match (&s.svc, &s.probe) {
        (SvcState::Stopped, _) if s.cfg.manual_stop => (Health::Stopped, "服务已手动停止".into()),
        (SvcState::Stopped, _) => (Health::Offline, "服务已停止".into()),
        (SvcState::NotInstalled, _) => (Health::NotInstalled, "未安装 cloudflared 服务".into()),
        (_, Some(Probe::Ready(i))) => (Health::Online, format!("在线 · {} 条连接", i.ready_connections)),
        (_, Some(Probe::NotReady(_))) => (Health::Offline, "离线 · 0 条连接".into()),
        (_, Some(Probe::Unreachable(_))) => (Health::Offline, "离线 · 无法探测".into()),
        _ => (Health::Unknown, "检测中".into()),
    }
}

fn check_local(shared: &SharedRef) {
    let (name, cfg_port, cached_port) = {
        let s = shared.lock().unwrap();
        (s.cfg.service_name.clone(), s.cfg.metrics_port, s.metrics_port)
    };
    let svc = local::service_state(&name);
    let can_control = local::can_control_service(&name);
    let svc_protocol = local::service_command(&name).ok().map(|c| local::protocol_of(&c));

    let port = if cfg_port != 0 {
        Some(cfg_port)
    } else {
        cached_port
            .filter(|p| !matches!(local::probe_ready(*p), Probe::Unreachable(_)))
            .or_else(local::discover_metrics_port)
    };
    let probe = match port {
        Some(p) => local::probe_ready(p),
        None => Probe::Unreachable("未找到 metrics 端口（20241-20245）".into()),
    };

    let healthy = matches!(probe, Probe::Ready(_));
    let not_installed = svc == SvcState::NotInstalled;
    let fake_ip = if healthy { None } else { installer::fake_ip_detected() };
    let mut s = shared.lock().unwrap();
    s.fake_ip = fake_ip;

    // 状态变化时记录日志
    let was_healthy = matches!(s.probe, Some(Probe::Ready(_)));
    if s.probe.is_some() && was_healthy != healthy && !not_installed {
        match &probe {
            Probe::Ready(i) => s.log(format!("隧道恢复在线，连接数 {}", i.ready_connections)),
            Probe::NotReady(i) => s.log(format!(
                "隧道离线：进程仍在，但可用连接数为 {}（/ready 返回 {}）",
                i.ready_connections, i.status
            )),
            Probe::Unreachable(e) => s.log(format!("无法连接 cloudflared metrics：{e}")),
        }
    }
    if s.svc != svc {
        s.log(format!("服务状态：{}", svc.label()));
    }

    s.svc = svc;
    s.can_control = can_control;
    s.svc_protocol = svc_protocol;
    s.is_admin = can_control || installer::is_admin();
    s.metrics_port = port;
    s.probe = Some(probe);
    s.last_check = Some(now());
    if healthy || not_installed || (s.cfg.manual_stop && s.svc == SvcState::Stopped) {
        if healthy {
            s.last_ok = s.last_check.clone();
        }
        s.fail_count = 0;
    } else {
        s.fail_count += 1;
    }
}

fn should_auto_restart(shared: &SharedRef) -> bool {
    let mut s = shared.lock().unwrap();
    if !s.cfg.auto_restart || s.cfg.manual_stop || s.upgrading || s.installing || s.busy_action.is_some() || s.fail_count < s.cfg.fail_threshold.max(1) {
        return false;
    }
    if matches!(s.svc, SvcState::NotInstalled) {
        return false;
    }
    if let Some(t) = s.last_restart {
        if t.elapsed() < Duration::from_secs(s.cfg.restart_cooldown_secs) {
            return false;
        }
    }
    if !s.can_control {
        // 非管理员时不在后台反复弹 UAC，只提示一次
        if s.fail_count == s.cfg.fail_threshold.max(1) {
            s.log("检测到隧道离线，但当前不是管理员，无法自动重启。请以管理员身份运行本程序，或手动点击“重启服务”。");
        }
        return false;
    }
    true
}

/// 后台监控主循环。`wake` 收到消息时立即执行一次检测。
pub fn run(shared: SharedRef, wake: Receiver<()>, repaint: impl Fn() + Send + 'static) {
    let mut last_cloud: Option<Instant> = None;
    let mut last_ver: Option<Instant> = None;
    loop {
        // 每 6 小时检查一次 cloudflared 新版本
        if last_ver.is_none_or(|t| t.elapsed() >= Duration::from_secs(6 * 3600)) {
            last_ver = Some(Instant::now());
            let sh = shared.clone();
            std::thread::spawn(move || check_versions(&sh, true));
        }
        check_local(&shared);
        if should_auto_restart(&shared) {
            let n = shared.lock().unwrap().fail_count;
            do_service(&shared, SvcAction::Restart, &format!("自动：连续 {n} 次检测离线"));
            check_local(&shared);
        }

        let cloud_secs = shared.lock().unwrap().cfg.cloud_poll_secs.max(10);
        if last_cloud.is_none_or(|t| t.elapsed() >= Duration::from_secs(cloud_secs)) {
            refresh_tunnels(&shared);
            last_cloud = Some(Instant::now());
        }
        repaint();

        let poll = shared.lock().unwrap().cfg.poll_secs.max(3);
        match wake.recv_timeout(Duration::from_secs(poll)) {
            Ok(()) => last_cloud = None, // 手动“立即检测”时也刷新云端
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}
