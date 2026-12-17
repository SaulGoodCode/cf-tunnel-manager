//! egui 界面

use std::collections::HashSet;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

use eframe::egui::{self, Color32, RichText};
use serde_json::Map;

use crate::cf_api::IngressRule;
use crate::config::{self, AppConfig};
use crate::local::{Probe, SvcAction, SvcState};
use crate::monitor::{self, Shared, SharedRef};
use crate::tray::{Tray, TrayCmd};

#[derive(PartialEq, Clone, Copy)]
enum InstallMode {
    Paste,
    Existing,
    Create,
}

#[derive(PartialEq, Clone, Copy)]
enum Tab {
    Monitor,
    Routes,
    Settings,
}

#[derive(Clone, Default)]
struct EditRow {
    hostname: String,
    path: String,
    service: String,
    extra: Map<String, serde_json::Value>,
}

impl From<&IngressRule> for EditRow {
    fn from(r: &IngressRule) -> Self {
        Self {
            hostname: r.hostname.clone().unwrap_or_default(),
            path: r.path.clone().unwrap_or_default(),
            service: r.service.clone(),
            extra: r.extra.clone(),
        }
    }
}

impl EditRow {
    fn to_rule(&self) -> IngressRule {
        let opt = |s: &str| {
            let s = s.trim();
            (!s.is_empty()).then(|| s.to_string())
        };
        IngressRule {
            hostname: opt(&self.hostname),
            path: opt(&self.path),
            service: self.service.trim().to_string(),
            extra: self.extra.clone(),
        }
    }
}

pub struct App {
    shared: SharedRef,
    wake: Sender<()>,
    tab: Tab,

    // 设置页的编辑副本
    cfg_edit: AppConfig,
    token_input: String,
    show_token: bool,

    // 路由页
    route_tunnel: String,
    loaded_for: Option<(String, i64)>,
    rows: Vec<EditRow>,
    dirty: bool,
    sync_dns: bool,
    new_row: EditRow,
    /// 添加路由：子域名 + 选中的域名
    new_sub: String,
    new_zone: String,

    /// 显示升级确认对话框
    confirm_upgrade: bool,
    /// 协议选择（None=跟随当前配置）；值 None=auto
    proto_choice: Option<Option<String>>,

    // 安装引导
    install_mode: InstallMode,
    install_token: String,
    install_show_token: bool,
    install_tunnel: String,
    install_new_name: String,

    // 托盘
    tray: Option<Tray>,
    quitting: bool,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        crate::setup_fonts(&cc.egui_ctx);
        #[allow(unused_mut)]
        let mut cfg = AppConfig::load();
        // 仅调试版：用不存在的服务名预览“未安装”界面，不会写入配置
        #[cfg(debug_assertions)]
        if let Ok(n) = std::env::var("CFTM_TEST_SERVICE") {
            cfg.service_name = n;
        }
        let token = config::load_token();
        let has_token = token.is_some();
        let shared = Arc::new(Mutex::new(Shared::new(cfg.clone(), token)));
        shared.lock().unwrap().log("程序启动");

        let (tx, rx) = std::sync::mpsc::channel();
        {
            let shared = shared.clone();
            let ctx = cc.egui_ctx.clone();
            std::thread::spawn(move || monitor::run(shared, rx, move || ctx.request_repaint()));
        }
        if has_token {
            spawn_load_accounts(shared.clone(), cc.egui_ctx.clone());
        }

        let tray = match Tray::new(&cc.egui_ctx) {
            Ok(t) => Some(t),
            Err(e) => {
                shared.lock().unwrap().log(format!("创建系统托盘失败：{e}"));
                None
            }
        };
        let route_tunnel = cfg.local_tunnel_id.clone();
        Self {
            shared,
            wake: tx,
            tab: if has_token { Tab::Monitor } else { Tab::Settings },
            cfg_edit: cfg,
            token_input: String::new(),
            show_token: false,
            route_tunnel,
            loaded_for: None,
            rows: vec![],
            dirty: false,
            sync_dns: true,
            new_row: EditRow {
                service: "http://localhost:8080".into(),
                ..Default::default()
            },
            new_sub: String::new(),
            new_zone: String::new(),
            confirm_upgrade: false,
            proto_choice: None,
            install_mode: InstallMode::Paste,
            install_token: String::new(),
            install_show_token: false,
            install_tunnel: String::new(),
            install_new_name: "my-pc".into(),
            tray,
            quitting: false,
        }
    }

    /// 在后台线程执行服务操作
    fn spawn_service(&self, action: SvcAction, reason: &'static str) {
        let sh = self.shared.clone();
        let wake = self.wake.clone();
        std::thread::spawn(move || {
            monitor::do_service(&sh, action, reason);
            let _ = wake.send(());
        });
    }

    fn ui_install(&mut self, ui: &mut egui::Ui, s: &Shared) {
        let has_api = s.token.is_some() && !s.cfg.account_id.is_empty();
        card(ui, "🚀 安装 cloudflared", |ui| {
            ui.label("本机尚未安装 cloudflared 服务。选择要运行的隧道后，程序会自动完成：");
            ui.label(format!(
                "下载 GitHub 最新版 → 校验 SHA256 → 安装到 {} → 注册为开机自启的 Windows 服务 → 启动",
                crate::installer::install_dir().display()
            ));
            ui.add_space(8.0);

            ui.horizontal(|ui| {
                ui.radio_value(&mut self.install_mode, InstallMode::Paste, "粘贴隧道令牌");
                ui.add_enabled_ui(has_api, |ui| {
                    ui.radio_value(&mut self.install_mode, InstallMode::Existing, "从我的账户选择隧道");
                    ui.radio_value(&mut self.install_mode, InstallMode::Create, "新建隧道");
                });
                if !has_api {
                    ui.label(RichText::new("（在“设置”填写 API 令牌后可直接选择或新建隧道）").weak().small());
                }
            });
            if !has_api && self.install_mode != InstallMode::Paste {
                self.install_mode = InstallMode::Paste;
            }
            ui.add_space(6.0);

            // 选择的来源及是否可以开始
            let mut source: Option<monitor::InstallSource> = None;
            match self.install_mode {
                InstallMode::Paste => {
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.install_token)
                                .password(!self.install_show_token)
                                .hint_text("eyJhIjoi…（也可以直接粘贴整条安装命令）")
                                .desired_width(520.0),
                        );
                        ui.checkbox(&mut self.install_show_token, "显示");
                    });
                    ui.label(RichText::new(
                        "获取方式：Cloudflare 面板 → 联网 → Tunnels → 选择隧道 → 安装 cloudflared 连接器，复制命令里 eyJ 开头的令牌",
                    ).weak().small());
                    if !self.install_token.trim().is_empty() {
                        match crate::installer::parse_token(&self.install_token) {
                            Ok((_, tid)) => {
                                let name = s.tunnels.iter().find(|t| t.id == tid).map(|t| format!("「{}」", t.name)).unwrap_or_default();
                                ui.colored_label(Color32::from_rgb(40, 160, 70), format!("✔ 令牌有效，隧道{name} ID：{tid}"));
                                source = Some(monitor::InstallSource::Token(self.install_token.clone()));
                            }
                            Err(e) => {
                                ui.colored_label(Color32::from_rgb(210, 50, 50), format!("✘ {e}"));
                            }
                        }
                    }
                }
                InstallMode::Existing => {
                    let cur = s.tunnels.iter().find(|t| t.id == self.install_tunnel)
                        .map(|t| t.name.clone()).unwrap_or_else(|| "请选择隧道".into());
                    egui::ComboBox::from_id_salt("install_tun")
                        .selected_text(cur)
                        .width(320.0)
                        .show_ui(ui, |ui| {
                            for t in &s.tunnels {
                                ui.selectable_value(
                                    &mut self.install_tunnel,
                                    t.id.clone(),
                                    format!("{}  [{}，{} 个连接]", t.name, status_label(&t.status), t.connections.len()),
                                );
                            }
                        });
                    if let Some(t) = s.tunnels.iter().find(|t| t.id == self.install_tunnel) {
                        if !t.connections.is_empty() {
                            ui.colored_label(
                                Color32::from_rgb(220, 150, 20),
                                "该隧道已有其他机器在运行，本机将作为额外副本加入（流量会在多台机器间分配）",
                            );
                        }
                        source = Some(monitor::InstallSource::Existing(t.id.clone()));
                    }
                }
                InstallMode::Create => {
                    ui.horizontal(|ui| {
                        ui.label("隧道名称");
                        ui.add(egui::TextEdit::singleline(&mut self.install_new_name).desired_width(240.0));
                    });
                    let name = self.install_new_name.trim();
                    let dup = s.tunnels.iter().any(|t| t.name == name);
                    if dup {
                        ui.colored_label(Color32::from_rgb(210, 50, 50), "已存在同名隧道，请换一个名称或改用“从我的账户选择隧道”");
                    } else if !name.is_empty() {
                        ui.label(RichText::new("将在你的账户中新建隧道，安装后可在“路由”页添加公共主机名").weak().small());
                        source = Some(monitor::InstallSource::Create(name.to_string()));
                    }
                }
            }

            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let can = source.is_some() && s.is_admin && !s.installing;
                if ui.add_enabled(can, egui::Button::new(RichText::new("⬇ 安装并启动").strong())).clicked() {
                    if let Some(src) = source.take() {
                        let sh = self.shared.clone();
                        let wake = self.wake.clone();
                        self.install_token.clear();
                        std::thread::spawn(move || {
                            monitor::do_install(&sh, src);
                            let _ = wake.send(());
                        });
                    }
                }
                if s.installing {
                    ui.spinner();
                    ui.label(s.install_progress.as_deref().unwrap_or("安装中…"));
                } else if !s.is_admin {
                    ui.colored_label(Color32::from_rgb(220, 150, 20), "需以管理员身份运行本程序才能安装");
                }
            });
        });
    }

    fn start_upgrade(&self) {
        let sh = self.shared.clone();
        let wake = self.wake.clone();
        std::thread::spawn(move || {
            monitor::do_upgrade(&sh);
            let _ = wake.send(());
        });
    }

    fn ui_upgrade_dialog(&mut self, ctx: &egui::Context) {
        if !self.confirm_upgrade {
            return;
        }
        let (cur, latest, exe, size) = {
            let s = self.shared.lock().unwrap();
            let l = s.local_ver.as_ref();
            let r = s.latest.as_ref();
            let size = match (r, l) {
                (Some(r), Some(l)) => r.asset_for(l.arch).map(|a| a.size).unwrap_or(0),
                _ => 0,
            };
            (
                l.map(|l| l.version.clone()).unwrap_or_default(),
                r.map(|r| r.tag_name.clone()).unwrap_or_default(),
                l.map(|l| l.exe.display().to_string()).unwrap_or_default(),
                size,
            )
        };
        let mut open = true;
        egui::Window::new("升级 cloudflared")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .open(&mut open)
            .show(ctx, |ui| {
                ui.label(RichText::new(format!("{cur}  →  {latest}")).size(18.0).strong());
                ui.add_space(6.0);
                ui.label("升级将依次执行：");
                ui.label(format!("1. 从 GitHub 下载 cloudflared-windows 程序（约 {:.0} MB）", size as f64 / 1048576.0));
                ui.label("2. 校验 SHA256，并试运行确认新版本可用");
                ui.label("3. 停止 cloudflared 服务（隧道会短暂中断，通常 10 秒内）");
                ui.label("4. 备份旧程序为 .bak 并替换为新版本");
                ui.label("5. 启动服务；若启动失败自动回滚到旧版本");
                ui.add_space(4.0);
                ui.label(RichText::new(format!("安装位置：{exe}")).weak().small());
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button(RichText::new("开始升级").strong()).clicked() {
                        self.confirm_upgrade = false;
                        self.start_upgrade();
                    }
                    if ui.button("取消").clicked() {
                        self.confirm_upgrade = false;
                    }
                });
            });
        if !open {
            self.confirm_upgrade = false;
        }
    }

    fn show_window(ctx: &egui::Context) {
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
    }
}

fn spawn_load_accounts(shared: SharedRef, ctx: egui::Context) {
    std::thread::spawn(move || {
        let client = shared.lock().unwrap().client();
        let Some(client) = client else { return };
        let verify = client.verify();
        let accounts = client.accounts();
        let mut s = shared.lock().unwrap();
        match verify {
            Ok(st) => s.log(format!("API 令牌校验：{st}")),
            Err(e) => s.log(format!("API 令牌校验失败：{e}")),
        }
        match accounts {
            Ok(a) => {
                if s.cfg.account_id.is_empty() && a.len() == 1 {
                    s.cfg.account_id = a[0].id.clone();
                    let _ = s.cfg.save();
                    s.log(format!("已自动选择账户：{}", a[0].name));
                }
                s.accounts = a;
            }
            Err(e) => s.log(format!("获取账户列表失败：{e}（可在设置里手动填写账户 ID）")),
        }
        drop(s);
        monitor::refresh_tunnels(&shared);
        monitor::refresh_zones(&shared);
        ctx.request_repaint();
    });
}

fn spawn_load_routes(shared: SharedRef, ctx: egui::Context, tunnel: String) {
    {
        let mut s = shared.lock().unwrap();
        if s.route_busy {
            return;
        }
        s.route_busy = true;
        s.route_err = None;
    }
    std::thread::spawn(move || {
        let (client, account) = {
            let s = shared.lock().unwrap();
            (s.client(), s.cfg.account_id.clone())
        };
        let res = match client {
            Some(c) => c.tunnel_config(&account, &tunnel),
            None => Err(anyhow::anyhow!("未设置 API 令牌")),
        };
        let mut s = shared.lock().unwrap();
        s.route_busy = false;
        match res {
            Ok(cfg) => s.route_cfg = Some((tunnel, cfg)),
            Err(e) => s.route_err = Some(e.to_string()),
        }
        ctx.request_repaint();
    });
}

/// 用默认浏览器打开链接（仅允许 https）
fn open_url(url: &str) {
    use std::os::windows::process::CommandExt;
    if url.starts_with("https://") {
        let _ = std::process::Command::new("rundll32")
            .args(["url.dll,FileProtocolHandler", url])
            .creation_flags(0x0800_0000)
            .spawn();
    }
}

fn proto_label(p: Option<&str>) -> String {
    match p {
        None => "自动（auto：优先 quic，失败回退 http2）".into(),
        Some("http2") => "http2（TCP 7844）".into(),
        Some("quic") => "quic（UDP 7844）".into(),
        Some(o) => o.to_string(),
    }
}

fn proto_help(p: Option<&str>) -> &'static str {
    match p {
        Some("http2") => "http2：走 TCP 7844，最稳定，容易通过代理和防火墙；你当前的网络环境推荐用它。",
        Some("quic") => "quic：走 UDP 7844，延迟更低、断线恢复更快；但部分运营商/代理会丢弃或限速 UDP，可能导致连不上。",
        _ => "自动：由 cloudflared 先尝试 quic，连不上再回退 http2；回退过程可能耗时较久。",
    }
}

fn fmt_time(iso: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(iso)
        .map(|t| t.with_timezone(&chrono::Local).format("%m-%d %H:%M").to_string())
        .unwrap_or_else(|_| iso.to_string())
}

fn status_color(status: &str) -> Color32 {
    match status {
        "healthy" => Color32::from_rgb(40, 160, 70),
        "degraded" => Color32::from_rgb(220, 150, 20),
        "down" | "inactive" => Color32::from_rgb(210, 50, 50),
        _ => Color32::GRAY,
    }
}

fn status_label(status: &str) -> &str {
    match status {
        "healthy" => "正常",
        "degraded" => "降级",
        "down" => "已关闭",
        "inactive" => "离线",
        other => other,
    }
}

fn card(ui: &mut egui::Ui, title: &str, add: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::group(ui.style())
        .inner_margin(12.0)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(title).strong().size(16.0));
            ui.add_space(6.0);
            add(ui);
        });
    ui.add_space(8.0);
}

impl eframe::App for App {
    /// 窗口隐藏时也会被调用：处理托盘事件、更新托盘状态、拦截关闭按钮
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let cmds: Vec<TrayCmd> = self.tray.as_ref().map(|t| t.rx.try_iter().collect()).unwrap_or_default();
        for cmd in cmds {
            match cmd {
                TrayCmd::Show => Self::show_window(ctx),
                TrayCmd::CheckNow => {
                    let _ = self.wake.send(());
                }
                TrayCmd::Start => self.spawn_service(SvcAction::Start, "托盘菜单"),
                TrayCmd::Stop => self.spawn_service(SvcAction::Stop, "托盘菜单"),
                TrayCmd::Restart => self.spawn_service(SvcAction::Restart, "托盘菜单"),
                TrayCmd::Quit => {
                    self.quitting = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }

        let (health, text, busy, close_to_tray) = {
            let s = self.shared.lock().unwrap();
            let (h, t) = monitor::health(&s);
            let t = match s.busy_action {
                Some(a) => format!("正在{}服务…", a.label()),
                None => t,
            };
            (h, t, s.busy_action.is_some(), s.cfg.close_to_tray)
        };
        if let Some(t) = self.tray.as_mut() {
            t.update(health, &text, busy);
        }

        // 点关闭按钮时隐藏到托盘
        if ctx.input(|i| i.viewport().close_requested())
            && !self.quitting
            && close_to_tray
            && self.tray.is_some()
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        egui::Panel::top("tabs").show(ui, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.heading("Cloudflare Tunnel 管理器");
                ui.add_space(16.0);
                ui.selectable_value(&mut self.tab, Tab::Monitor, "📡 监控");
                ui.selectable_value(&mut self.tab, Tab::Routes, "🔀 路由");
                ui.selectable_value(&mut self.tab, Tab::Settings, "⚙ 设置");
            });
            ui.add_space(4.0);
        });
        self.ui_upgrade_dialog(&ctx);
        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| match self.tab {
                Tab::Monitor => self.ui_monitor(ui, &ctx),
                Tab::Routes => self.ui_routes(ui, &ctx),
                Tab::Settings => self.ui_settings(ui, &ctx),
            });
        });
    }
}

impl App {
    fn ui_monitor(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let shared = self.shared.clone();
        let s = shared.lock().unwrap();

        if s.svc == SvcState::NotInstalled || s.installing {
            self.ui_install(ui, &s);
        }

        card(ui, "本机 cloudflared", |ui| {
            egui::Grid::new("local").num_columns(2).spacing([24.0, 6.0]).show(ui, |ui| {
                ui.label("Windows 服务");
                let c = match s.svc {
                    SvcState::Running => Color32::from_rgb(40, 160, 70),
                    SvcState::Pending(_) => Color32::from_rgb(220, 150, 20),
                    _ => Color32::from_rgb(210, 50, 50),
                };
                ui.label(RichText::new(format!("{} ({})", s.svc.label(), s.cfg.service_name)).color(c));
                ui.end_row();

                ui.label("隧道连接");
                match &s.probe {
                    Some(Probe::Ready(i)) => {
                        ui.label(RichText::new(format!("● 在线  {} 条连接", i.ready_connections))
                            .color(Color32::from_rgb(40, 160, 70)).strong());
                    }
                    Some(Probe::NotReady(i)) => {
                        ui.label(RichText::new(format!("● 离线  {} 条连接（进程在运行但未连上 Cloudflare）", i.ready_connections))
                            .color(Color32::from_rgb(210, 50, 50)).strong());
                    }
                    Some(Probe::Unreachable(e)) => {
                        ui.label(RichText::new(format!("● 无法探测：{e}")).color(Color32::from_rgb(210, 50, 50)));
                    }
                    None => {
                        ui.label("检测中…");
                    }
                }
                ui.end_row();

                if let Some(Probe::Ready(i) | Probe::NotReady(i)) = &s.probe {
                    if !i.connector_id.is_empty() {
                        ui.label("Connector ID");
                        ui.monospace(&i.connector_id);
                        ui.end_row();
                    }
                }
                ui.label("连接协议");
                match &s.svc_protocol {
                    Some(p) => {
                        ui.label(proto_label(p.as_deref()));
                    }
                    None => {
                        ui.label("-");
                    }
                }
                ui.end_row();
                ui.label("Metrics 端口");
                ui.label(s.metrics_port.map(|p| format!("127.0.0.1:{p}")).unwrap_or("-".into()));
                ui.end_row();
                ui.label("最近检测 / 最近在线");
                ui.label(format!(
                    "{} / {}",
                    s.last_check.as_deref().unwrap_or("-"),
                    s.last_ok.as_deref().unwrap_or("-")
                ));
                ui.end_row();
                ui.label("连续离线次数");
                ui.label(format!("{} / 阈值 {}", s.fail_count, s.cfg.fail_threshold));
                ui.end_row();
                ui.label("本次运行已自动/手动重启");
                ui.label(format!("{} 次", s.restart_count));
                ui.end_row();
                ui.label("管理员权限");
                if s.is_admin {
                    ui.label(RichText::new("是（可自动重启）").color(Color32::from_rgb(40, 160, 70)));
                } else {
                    ui.label(RichText::new("否（自动重启不可用，手动重启会弹 UAC）").color(Color32::from_rgb(220, 150, 20)));
                }
                ui.end_row();
            });
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button("🔄 立即检测").clicked() {
                    let _ = self.wake.send(());
                }
                let installed = s.svc != SvcState::NotInstalled;
                let busy = s.busy_action.is_some() || !installed;
                let stopped = s.svc == SvcState::Stopped;
                if ui.add_enabled(!busy && stopped, egui::Button::new("▶ 启动服务")).clicked() {
                    self.spawn_service(SvcAction::Start, "手动");
                }
                if ui.add_enabled(!busy && !stopped, egui::Button::new("⏹ 停止服务")).clicked() {
                    self.spawn_service(SvcAction::Stop, "手动");
                }
                if ui.add_enabled(!busy, egui::Button::new("⟲ 重启服务")).clicked() {
                    self.spawn_service(SvcAction::Restart, "手动");
                }
                if let Some(a) = s.busy_action {
                    ui.spinner();
                    ui.label(format!("正在{}服务…", a.label()));
                }
            });
            if let Some(cur) = s.svc_protocol.clone() {
                ui.add_space(6.0);
                let choice = self.proto_choice.get_or_insert_with(|| cur.clone());
                ui.horizontal(|ui| {
                    ui.label("切换协议：");
                    for (v, text) in [(None, "自动"), (Some("http2"), "http2"), (Some("quic"), "quic")] {
                        let v = v.map(String::from);
                        ui.radio_value(choice, v, text);
                    }
                    let changed = *choice != cur;
                    let can = changed && s.is_admin && s.busy_action.is_none() && !s.upgrading;
                    if ui.add_enabled(can, egui::Button::new("应用并重启服务")).clicked() {
                        let proto = choice.clone();
                        let sh = self.shared.clone();
                        let wake = self.wake.clone();
                        std::thread::spawn(move || {
                            monitor::do_set_protocol(&sh, proto);
                            let _ = wake.send(());
                        });
                    }
                    if changed && !s.is_admin {
                        ui.colored_label(Color32::from_rgb(220, 150, 20), "需以管理员身份运行");
                    }
                });
                ui.label(RichText::new(proto_help(choice.as_deref())).weak().small());
                // 切换完成后跟随新的当前值
                if s.busy_action.is_none() && *choice == cur {
                    self.proto_choice = None;
                }
            }
            if let Some(ip) = &s.fake_ip {
                ui.add_space(4.0);
                ui.colored_label(
                    Color32::from_rgb(220, 150, 20),
                    format!(
                        "⚠ 检测到代理软件（Clash/mihomo 等）把 Cloudflare 隧道域名解析成了 {ip}（fake-ip），\
                         隧道流量会经过代理节点，可能导致连不上或频繁掉线。\n\
                         建议在代理规则中添加直连：PROCESS-NAME,cloudflared.exe,DIRECT、DOMAIN-SUFFIX,argotunnel.com,DIRECT、\
                         DOMAIN-SUFFIX,cftunnel.com,DIRECT、IP-CIDR,198.41.192.0/24,DIRECT、IP-CIDR,198.41.200.0/24,DIRECT"
                    ),
                );
            }
            if s.cfg.manual_stop {
                ui.colored_label(
                    Color32::from_rgb(220, 150, 20),
                    "服务已被手动停止，自动重启已暂停。点击“启动服务”或“重启服务”后恢复。",
                );
            }
        });

        card(ui, "cloudflared 版本", |ui| {
            let upgradable = s.upgrade_available();
            egui::Grid::new("ver").num_columns(2).spacing([24.0, 6.0]).show(ui, |ui| {
                ui.label("本机版本");
                match (&s.local_ver, &s.local_ver_err) {
                    (Some(l), _) => {
                        ui.label(format!("{}（windows-{}）", l.version, l.arch));
                    }
                    (None, Some(e)) => {
                        ui.colored_label(Color32::from_rgb(210, 50, 50), e);
                    }
                    _ => {
                        ui.label("读取中…");
                    }
                }
                ui.end_row();
                ui.label("最新版本");
                match (&s.latest, &s.latest_err) {
                    (Some(r), _) => {
                        ui.horizontal(|ui| {
                            ui.label(&r.tag_name);
                            if let Some(d) = r.published_at.get(..10) {
                                ui.label(RichText::new(format!("发布于 {d}")).weak());
                            }
                        });
                    }
                    (None, Some(e)) => {
                        ui.colored_label(Color32::from_rgb(210, 50, 50), e);
                    }
                    _ => {
                        ui.label("检查中…");
                    }
                }
                ui.end_row();
                ui.label("状态");
                if s.upgrading {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(s.upgrade_progress.as_deref().unwrap_or("升级中…"));
                    });
                } else if upgradable {
                    ui.colored_label(Color32::from_rgb(220, 150, 20), "⬆ 有新版本可升级");
                } else if s.latest.is_some() && s.local_ver.is_some() {
                    ui.colored_label(Color32::from_rgb(40, 160, 70), "✔ 已是最新版本");
                } else {
                    ui.label("-");
                }
                ui.end_row();
                if let Some(l) = &s.local_ver {
                    ui.label("安装位置");
                    ui.label(RichText::new(l.exe.display().to_string()).weak());
                    ui.end_row();
                }
            });
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let busy = s.upgrading || s.ver_checking;
                if ui.add_enabled(!busy, egui::Button::new("检查更新")).clicked() {
                    let sh = self.shared.clone();
                    let ctx = ctx.clone();
                    std::thread::spawn(move || {
                        monitor::check_versions(&sh, true);
                        ctx.request_repaint();
                    });
                }
                if upgradable {
                    let can = !busy && s.busy_action.is_none() && s.can_control;
                    let btn = ui.add_enabled(can, egui::Button::new(RichText::new("⬆ 升级到最新版").strong()));
                    if btn.clicked() {
                        self.confirm_upgrade = true;
                    }
                    if !s.can_control {
                        ui.colored_label(Color32::from_rgb(220, 150, 20), "需以管理员身份运行本程序才能升级");
                    }
                }
                if ui.button("查看发布说明").clicked() {
                    let url = s.latest.as_ref().map(|r| r.html_url.clone()).filter(|u| !u.is_empty())
                        .unwrap_or_else(|| crate::updater::RELEASES_PAGE.to_string());
                    open_url(&url);
                }
                if let Some(t) = &s.ver_checked {
                    ui.label(RichText::new(format!("上次检查 {t}")).weak().small());
                }
            });
            if upgradable {
                if let Some(r) = &s.latest {
                    egui::CollapsingHeader::new(format!("{} 更新内容", r.tag_name))
                        .id_salt("relnotes")
                        .show(ui, |ui| {
                            let notes: String = r
                                .body
                                .lines()
                                .take_while(|l| !l.contains("SHA256"))
                                .collect::<Vec<_>>()
                                .join("\n");
                            ui.label(notes.trim());
                        });
                }
            }
        });

        card(ui, "云端隧道状态", |ui| {
            if s.token.is_none() || s.cfg.account_id.is_empty() {
                ui.label("请先在“设置”中填写 API 令牌并选择账户。");
                return;
            }
            ui.horizontal(|ui| {
                ui.label(format!("更新于 {}", s.tunnels_updated.as_deref().unwrap_or("-")));
                if ui.small_button("刷新").clicked() {
                    let sh = self.shared.clone();
                    let ctx = ctx.clone();
                    std::thread::spawn(move || {
                        monitor::refresh_tunnels(&sh);
                        ctx.request_repaint();
                    });
                }
            });
            if let Some(e) = &s.tunnels_err {
                ui.colored_label(Color32::from_rgb(210, 50, 50), e);
            }
            egui::Grid::new("tunnels").striped(true).num_columns(6).spacing([18.0, 6.0]).show(ui, |ui| {
                for h in ["名称", "状态", "连接", "数据中心 / 版本", "最近断开", "隧道 ID"] {
                    ui.label(RichText::new(h).strong());
                }
                ui.end_row();
                for t in &s.tunnels {
                    let is_local = t.id == s.cfg.local_tunnel_id;
                    ui.label(if is_local { format!("{} 🖥", t.name) } else { t.name.clone() });
                    ui.label(RichText::new(status_label(&t.status)).color(status_color(&t.status)).strong());
                    ui.label(t.connections.len().to_string());
                    let colos: Vec<_> = t.connections.iter().map(|c| c.colo_name.as_str()).collect();
                    let ver = t.connections.first().map(|c| c.client_version.as_str()).unwrap_or("");
                    ui.label(if colos.is_empty() { "-".into() } else { format!("{} / {ver}", colos.join(", ")) });
                    ui.label(t.conns_inactive_at.as_deref().map(fmt_time).unwrap_or("-".into()));
                    ui.monospace(&t.id);
                    ui.end_row();
                }
            });
        });

        card(ui, "事件日志", |ui| {
            egui::ScrollArea::vertical().id_salt("log").max_height(260.0).show(ui, |ui| {
                for l in &s.log {
                    ui.monospace(l);
                }
            });
        });
    }

    fn ui_routes(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let shared = self.shared.clone();
        let (zones, zones_err, tunnels, has_api, busy, err, cfg_snapshot) = {
            let s = shared.lock().unwrap();
            (
                s.zones.clone(),
                s.zones_err.clone(),
                s.tunnels.clone(),
                s.token.is_some() && !s.cfg.account_id.is_empty(),
                s.route_busy,
                s.route_err.clone(),
                s.route_cfg.clone(),
            )
        };
        if !has_api {
            ui.label("请先在“设置”中填写 API 令牌并选择账户。");
            return;
        }

        // 选择隧道
        ui.horizontal(|ui| {
            ui.label("隧道：");
            let current = tunnels
                .iter()
                .find(|t| t.id == self.route_tunnel)
                .map(|t| t.name.clone())
                .unwrap_or_else(|| "请选择".into());
            egui::ComboBox::from_id_salt("tunnel_sel")
                .selected_text(current)
                .width(260.0)
                .show_ui(ui, |ui| {
                    for t in &tunnels {
                        ui.selectable_value(
                            &mut self.route_tunnel,
                            t.id.clone(),
                            format!("{}  [{}]", t.name, status_label(&t.status)),
                        );
                    }
                });
            if ui.add_enabled(!busy && !self.route_tunnel.is_empty(), egui::Button::new("重新加载")).clicked() {
                self.loaded_for = None;
                spawn_load_routes(shared.clone(), ctx.clone(), self.route_tunnel.clone());
            }
            if busy {
                ui.spinner();
            }
        });
        if let Some(e) = &err {
            ui.colored_label(Color32::from_rgb(210, 50, 50), e);
        }
        if self.route_tunnel.is_empty() {
            return;
        }

        // 首次选择或切换隧道时自动加载
        let have_for_this = cfg_snapshot.as_ref().is_some_and(|(id, _)| *id == self.route_tunnel);
        if !have_for_this {
            if !busy && err.is_none() {
                spawn_load_routes(shared.clone(), ctx.clone(), self.route_tunnel.clone());
            }
            return;
        }
        let (_, tcfg) = cfg_snapshot.unwrap();
        let key = (self.route_tunnel.clone(), tcfg.version);
        if self.loaded_for.as_ref() != Some(&key) && !self.dirty {
            self.rows = tcfg.routes().iter().map(EditRow::from).collect();
            self.loaded_for = Some(key);
        }

        if tcfg.source == "local" {
            ui.colored_label(
                Color32::from_rgb(220, 150, 20),
                "⚠ 此隧道使用本地 config.yml 管理，在这里修改远程配置不会生效。",
            );
        }
        ui.label(format!("配置版本 {}，来源 {}", tcfg.version, tcfg.source));
        ui.add_space(6.0);

        if self.new_zone.is_empty() {
            if let Some(z) = zones.iter().find(|z| z.status == "active").or(zones.first()) {
                self.new_zone = z.name.clone();
            }
        }

        card(ui, "我的域名", |ui| {
            ui.horizontal(|ui| {
                ui.label(format!("共 {} 个域名", zones.len()));
                if ui.small_button("刷新").clicked() {
                    let sh = shared.clone();
                    let ctx = ctx.clone();
                    std::thread::spawn(move || {
                        monitor::refresh_zones(&sh);
                        ctx.request_repaint();
                    });
                }
            });
            if let Some(e) = &zones_err {
                ui.colored_label(Color32::from_rgb(210, 50, 50), format!("{e}（API 令牌需要“区域 › 区域 › 读取”权限）"));
            }
            egui::Grid::new("zones").striped(true).num_columns(4).spacing([24.0, 6.0]).show(ui, |ui| {
                for h in ["域名", "状态", "本隧道已用路由", ""] {
                    ui.label(RichText::new(h).strong());
                }
                ui.end_row();
                for z in &zones {
                    let used = self
                        .rows
                        .iter()
                        .filter(|r| {
                            let h = r.hostname.trim();
                            h == z.name || h.ends_with(&format!(".{}", z.name))
                        })
                        .count();
                    ui.label(RichText::new(&z.name).strong());
                    let (txt, col) = match z.status.as_str() {
                        "active" => ("已生效", Color32::from_rgb(40, 160, 70)),
                        "pending" => ("待验证 NS", Color32::from_rgb(220, 150, 20)),
                        other => (other, Color32::GRAY),
                    };
                    ui.colored_label(col, txt);
                    ui.label(used.to_string());
                    if ui.small_button("用此域名添加路由").clicked() {
                        self.new_zone = z.name.clone();
                    }
                    ui.end_row();
                }
            });
        });

        card(ui, "公共主机名路由（按顺序匹配）", |ui| {
            let mut remove = None;
            let mut swap = None;
            let n = self.rows.len();
            egui::Grid::new("routes").striped(true).num_columns(5).spacing([10.0, 6.0]).show(ui, |ui| {
                for h in ["主机名 (hostname)", "路径 (可选，正则)", "服务 (service)", "", ""] {
                    ui.label(RichText::new(h).strong());
                }
                ui.end_row();
                for (i, r) in self.rows.iter_mut().enumerate() {
                    let mut ch = false;
                    ch |= ui.add(egui::TextEdit::singleline(&mut r.hostname).desired_width(220.0)).changed();
                    ch |= ui.add(egui::TextEdit::singleline(&mut r.path).desired_width(120.0)).changed();
                    ch |= ui.add(egui::TextEdit::singleline(&mut r.service).desired_width(220.0)).changed();
                    if ch {
                        self.dirty = true;
                    }
                    ui.horizontal(|ui| {
                        if ui.add_enabled(i > 0, egui::Button::new("↑").small()).clicked() {
                            swap = Some((i, i - 1));
                        }
                        if ui.add_enabled(i + 1 < n, egui::Button::new("↓").small()).clicked() {
                            swap = Some((i, i + 1));
                        }
                    });
                    if ui.button("🗑 删除").clicked() {
                        remove = Some(i);
                    }
                    ui.end_row();
                }
                // 兜底规则
                let catch_all = tcfg
                    .ingress
                    .last()
                    .filter(|r| r.hostname.is_none() && r.path.is_none())
                    .map(|r| r.service.clone())
                    .unwrap_or("http_status:404".into());
                ui.label(RichText::new("* (其他所有请求)").italics().weak());
                ui.label("");
                ui.label(RichText::new(catch_all).italics().weak());
                ui.label("");
                ui.label(RichText::new("兜底").weak());
                ui.end_row();
            });
            if let Some((a, b)) = swap {
                self.rows.swap(a, b);
                self.dirty = true;
            }
            if let Some(i) = remove {
                self.rows.remove(i);
                self.dirty = true;
            }

            ui.separator();
            ui.label(RichText::new("添加路由").strong());
            let sub = self.new_sub.trim().trim_matches('.').to_string();
            let hostname = match (sub.is_empty(), self.new_zone.is_empty()) {
                (_, true) => sub.clone(),
                (true, false) => self.new_zone.clone(),
                (false, false) => format!("{sub}.{}", self.new_zone),
            };
            let exists = self.rows.iter().any(|r| r.hostname.trim() == hostname && r.path.trim() == self.new_row.path.trim());
            ui.horizontal(|ui| {
                ui.add(egui::TextEdit::singleline(&mut self.new_sub).hint_text("子域名，如 app（留空=根域名）").desired_width(190.0));
                ui.label(".");
                egui::ComboBox::from_id_salt("zone_sel")
                    .selected_text(if self.new_zone.is_empty() { "选择域名".to_string() } else { self.new_zone.clone() })
                    .width(180.0)
                    .show_ui(ui, |ui| {
                        for z in &zones {
                            ui.selectable_value(&mut self.new_zone, z.name.clone(), &z.name);
                        }
                    });
                ui.add(egui::TextEdit::singleline(&mut self.new_row.path).hint_text("路径(可选)").desired_width(100.0));
                ui.label("→");
                ui.add(egui::TextEdit::singleline(&mut self.new_row.service).hint_text("http://localhost:8080").desired_width(200.0));
                let ok = !hostname.is_empty() && !self.new_row.service.trim().is_empty() && !exists;
                if ui.add_enabled(ok, egui::Button::new("➕ 添加")).clicked() {
                    let mut row = std::mem::take(&mut self.new_row);
                    row.hostname = hostname.clone();
                    self.rows.push(row);
                    self.new_row.service = "http://localhost:8080".into();
                    self.new_sub.clear();
                    self.dirty = true;
                }
            });
            if !hostname.is_empty() {
                if exists {
                    ui.colored_label(Color32::from_rgb(220, 150, 20), format!("{hostname} 已存在相同路由"));
                } else {
                    ui.label(RichText::new(format!("将添加：{hostname}")).weak());
                }
            }
            ui.label(RichText::new("服务示例：http://localhost:3000、https://127.0.0.1:8443、tcp://localhost:22、ssh://localhost:22、rdp://localhost:3389、http_status:404").weak().small());
        });

        ui.horizontal(|ui| {
            ui.checkbox(&mut self.sync_dns, "同步 DNS：新增主机名自动创建 CNAME，删除主机名时移除指向本隧道的 CNAME");
        });
        ui.horizontal(|ui| {
            let can_save = self.dirty && !busy;
            if ui.add_enabled(can_save, egui::Button::new(RichText::new("💾 保存到 Cloudflare").strong())).clicked() {
                self.save_routes(ctx, &tcfg);
            }
            if ui.add_enabled(self.dirty, egui::Button::new("放弃修改")).clicked() {
                self.dirty = false;
                self.loaded_for = None;
            }
            if self.dirty {
                ui.colored_label(Color32::from_rgb(220, 150, 20), "有未保存的修改");
            }
        });
    }

    fn save_routes(&mut self, ctx: &egui::Context, base: &crate::cf_api::TunnelConfig) {
        let rules: Vec<IngressRule> = self.rows.iter().map(EditRow::to_rule).collect();
        let old: HashSet<String> = base.routes().iter().filter_map(|r| r.hostname.clone()).collect();
        let new: HashSet<String> = rules.iter().filter_map(|r| r.hostname.clone()).collect();
        let added: Vec<String> = new.difference(&old).cloned().collect();
        let removed: Vec<String> = old.difference(&new).cloned().collect();
        let sync_dns = self.sync_dns;
        let tunnel = self.route_tunnel.clone();
        let base = base.clone();
        let shared = self.shared.clone();
        let ctx = ctx.clone();
        {
            let mut s = shared.lock().unwrap();
            s.route_busy = true;
            s.route_err = None;
        }
        self.dirty = false;
        self.loaded_for = None;
        std::thread::spawn(move || {
            let (client, account) = {
                let s = shared.lock().unwrap();
                (s.client().unwrap(), s.cfg.account_id.clone())
            };
            let mut msgs = vec![];
            let res = client.save_routes(&account, &tunnel, &base, &rules);
            match &res {
                Ok(()) => {
                    msgs.push(format!("路由已保存（{} 条）", rules.len()));
                    if sync_dns {
                        for h in &added {
                            msgs.push(client.upsert_tunnel_cname(h, &tunnel).unwrap_or_else(|e| format!("DNS {h} 失败：{e}")));
                        }
                        for h in &removed {
                            msgs.push(client.delete_tunnel_cname(h, &tunnel).unwrap_or_else(|e| format!("DNS {h} 失败：{e}")));
                        }
                    }
                }
                Err(e) => msgs.push(format!("保存路由失败：{e}")),
            }
            let new_cfg = client.tunnel_config(&account, &tunnel);
            let mut s = shared.lock().unwrap();
            for m in msgs {
                s.log(m);
            }
            s.route_busy = false;
            if let Err(e) = res {
                s.route_err = Some(format!("保存失败：{e}"));
            }
            match new_cfg {
                Ok(c) => s.route_cfg = Some((tunnel, c)),
                Err(e) => s.route_err = Some(e.to_string()),
            }
            ctx.request_repaint();
        });
    }

    fn ui_settings(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let shared = self.shared.clone();
        let (has_token, accounts, tunnels) = {
            let s = shared.lock().unwrap();
            (s.token.is_some(), s.accounts.clone(), s.tunnels.clone())
        };

        if self.cfg_edit.account_id.is_empty() {
            let acct = shared.lock().unwrap().cfg.account_id.clone();
            self.cfg_edit.account_id = acct;
        }

        card(ui, "Cloudflare API 令牌", |ui| {
            ui.label(if has_token { "✅ 已保存令牌（存于 Windows 凭据管理器）" } else { "尚未设置令牌" });
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.token_input)
                        .password(!self.show_token)
                        .hint_text("粘贴 API 令牌")
                        .desired_width(380.0),
                );
                ui.checkbox(&mut self.show_token, "显示");
                if ui.add_enabled(!self.token_input.trim().is_empty(), egui::Button::new("保存并验证")).clicked() {
                    let t = self.token_input.trim().to_string();
                    let mut s = shared.lock().unwrap();
                    match config::save_token(&t) {
                        Ok(()) => s.log("API 令牌已保存"),
                        Err(e) => s.log(format!("保存令牌到凭据管理器失败：{e}（本次运行仍会使用）")),
                    }
                    s.token = Some(t);
                    drop(s);
                    self.token_input.clear();
                    spawn_load_accounts(shared.clone(), ctx.clone());
                }
                if has_token && ui.button("清除").clicked() {
                    let _ = config::save_token("");
                    let mut s = shared.lock().unwrap();
                    s.token = None;
                    s.tunnels.clear();
                    s.log("API 令牌已清除");
                }
            });
            ui.label(RichText::new(
                "在 Cloudflare 面板 → 我的个人资料 → API 令牌 → 创建令牌（自定义），需要权限：\n\
                 · 账户 › Cloudflare Tunnel › 编辑\n\
                 · 账户 › 账户设置 › 读取（列出账户，可选）\n\
                 · 区域 › 区域 › 读取、区域 › DNS › 编辑（自动管理 CNAME）",
            ).weak().small());
        });

        card(ui, "账户与本机隧道", |ui| {
            egui::Grid::new("acct").num_columns(2).spacing([16.0, 8.0]).show(ui, |ui| {
                ui.label("账户 ID");
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.cfg_edit.account_id).desired_width(300.0));
                    if !accounts.is_empty() {
                        egui::ComboBox::from_id_salt("acct_sel")
                            .selected_text("从列表选择")
                            .show_ui(ui, |ui| {
                                for a in &accounts {
                                    ui.selectable_value(&mut self.cfg_edit.account_id, a.id.clone(), &a.name);
                                }
                            });
                    }
                });
                ui.end_row();
                ui.label("本机隧道");
                let cur = tunnels
                    .iter()
                    .find(|t| t.id == self.cfg_edit.local_tunnel_id)
                    .map(|t| t.name.clone())
                    .unwrap_or_else(|| if self.cfg_edit.local_tunnel_id.is_empty() { "未选择".into() } else { self.cfg_edit.local_tunnel_id.clone() });
                egui::ComboBox::from_id_salt("local_tun")
                    .selected_text(cur)
                    .width(300.0)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.cfg_edit.local_tunnel_id, String::new(), "未选择");
                        for t in &tunnels {
                            ui.selectable_value(&mut self.cfg_edit.local_tunnel_id, t.id.clone(), &t.name);
                        }
                    });
                ui.end_row();
            });
        });

        card(ui, "本地监控与自动重启", |ui| {
            let c = &mut self.cfg_edit;
            egui::Grid::new("mon").num_columns(2).spacing([16.0, 8.0]).show(ui, |ui| {
                ui.label("服务名");
                ui.text_edit_singleline(&mut c.service_name);
                ui.end_row();
                ui.label("Metrics 端口（0=自动）");
                ui.add(egui::DragValue::new(&mut c.metrics_port).range(0..=65535));
                ui.end_row();
                ui.label("检测间隔（秒）");
                ui.add(egui::DragValue::new(&mut c.poll_secs).range(3..=3600));
                ui.end_row();
                ui.label("连续离线几次后重启");
                ui.add(egui::DragValue::new(&mut c.fail_threshold).range(1..=100));
                ui.end_row();
                ui.label("重启冷却时间（秒）");
                ui.add(egui::DragValue::new(&mut c.restart_cooldown_secs).range(30..=86400));
                ui.end_row();
                ui.label("云端状态刷新（秒）");
                ui.add(egui::DragValue::new(&mut c.cloud_poll_secs).range(10..=3600));
                ui.end_row();
                ui.label("自动重启");
                ui.checkbox(&mut c.auto_restart, "离线时自动重启 cloudflared 服务（需管理员权限运行本程序）");
                ui.end_row();
                ui.label("关闭窗口");
                ui.checkbox(&mut c.close_to_tray, "点击关闭按钮时最小化到系统托盘（从托盘菜单“退出”）");
                ui.end_row();
            });
        });

        if ui.button(RichText::new("💾 保存设置").strong()).clicked() {
            let mut s = shared.lock().unwrap();
            let acct_changed = s.cfg.account_id != self.cfg_edit.account_id;
            let manual_stop = s.cfg.manual_stop;
            s.cfg = self.cfg_edit.clone();
            s.cfg.manual_stop = manual_stop; // 由服务操作维护，不被设置页覆盖
            match s.cfg.save() {
                Ok(()) => s.log("设置已保存"),
                Err(e) => s.log(format!("保存设置失败：{e}")),
            }
            if acct_changed {
                s.tunnels.clear();
                s.route_cfg = None;
            }
            if self.route_tunnel.is_empty() {
                self.route_tunnel = s.cfg.local_tunnel_id.clone();
            }
            drop(s);
            let _ = self.wake.send(());
        }
    }
}
