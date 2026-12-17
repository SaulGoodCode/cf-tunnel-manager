//! 系统托盘：状态图标 + 右键菜单。必须在主线程（winit 事件循环线程）创建。

use std::sync::mpsc::{Receiver, Sender, channel};

use eframe::egui;
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

use crate::monitor::Health;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TrayCmd {
    Show,
    Start,
    Stop,
    Restart,
    CheckNow,
    Quit,
}

pub struct Tray {
    icon: TrayIcon,
    status_item: MenuItem,
    start_item: MenuItem,
    stop_item: MenuItem,
    restart_item: MenuItem,
    pub rx: Receiver<TrayCmd>,
    last: Option<(Health, String, bool)>,
}

/// 生成 32x32 的圆形状态图标
fn make_icon(health: Health) -> Icon {
    const N: u32 = 32;
    let (r, g, b) = match health {
        Health::Online => (46, 170, 80),
        Health::Offline => (215, 55, 55),
        Health::Stopped | Health::NotInstalled => (130, 130, 130),
        Health::Unknown => (230, 160, 30),
    };
    let mut rgba = Vec::with_capacity((N * N * 4) as usize);
    let c = (N as f32 - 1.0) / 2.0;
    for y in 0..N {
        for x in 0..N {
            let d = ((x as f32 - c).powi(2) + (y as f32 - c).powi(2)).sqrt();
            // 外圈白边 + 内部实心圆，边缘抗锯齿
            let outer = (15.5 - d).clamp(0.0, 1.0);
            let inner = (12.5 - d).clamp(0.0, 1.0);
            let (pr, pg, pb) = (
                lerp(255.0, r as f32, inner),
                lerp(255.0, g as f32, inner),
                lerp(255.0, b as f32, inner),
            );
            rgba.extend_from_slice(&[pr as u8, pg as u8, pb as u8, (outer * 255.0) as u8]);
        }
    }
    Icon::from_rgba(rgba, N, N).expect("icon")
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

impl Tray {
    pub fn new(ctx: &egui::Context) -> anyhow::Result<Self> {
        let (tx, rx): (Sender<TrayCmd>, Receiver<TrayCmd>) = channel();

        let show = MenuItem::new("显示主窗口", true, None);
        let status_item = MenuItem::new("状态：检测中", false, None);
        let check = MenuItem::new("立即检测", true, None);
        let start_item = MenuItem::new("启动服务", true, None);
        let stop_item = MenuItem::new("停止服务", true, None);
        let restart_item = MenuItem::new("重启服务", true, None);
        let quit = MenuItem::new("退出", true, None);

        let menu = Menu::new();
        menu.append_items(&[
            &show,
            &PredefinedMenuItem::separator(),
            &status_item,
            &check,
            &PredefinedMenuItem::separator(),
            &start_item,
            &stop_item,
            &restart_item,
            &PredefinedMenuItem::separator(),
            &quit,
        ])?;

        let ids = [
            (show.id().clone(), TrayCmd::Show),
            (check.id().clone(), TrayCmd::CheckNow),
            (start_item.id().clone(), TrayCmd::Start),
            (stop_item.id().clone(), TrayCmd::Stop),
            (restart_item.id().clone(), TrayCmd::Restart),
            (quit.id().clone(), TrayCmd::Quit),
        ];
        {
            let tx = tx.clone();
            let ctx = ctx.clone();
            MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |e: MenuEvent| {
                if let Some((_, cmd)) = ids.iter().find(|(id, _)| *id == e.id) {
                    let _ = tx.send(*cmd);
                    ctx.request_repaint();
                }
            })));
        }
        {
            let ctx = ctx.clone();
            TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| {
                let show = match e {
                    TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } => true,
                    TrayIconEvent::DoubleClick { .. } => true,
                    _ => false,
                };
                if show {
                    let _ = tx.send(TrayCmd::Show);
                    ctx.request_repaint();
                }
            }));
        }

        let icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .with_tooltip("Cloudflare Tunnel 管理器")
            .with_icon(make_icon(Health::Unknown))
            .build()?;

        Ok(Self {
            icon,
            status_item,
            start_item,
            stop_item,
            restart_item,
            rx,
            last: None,
        })
    }

    /// 根据当前状态更新图标、提示和菜单（仅在变化时操作系统 API）
    pub fn update(&mut self, health: Health, text: &str, busy: bool) {
        let key = (health, text.to_string(), busy);
        if self.last.as_ref() == Some(&key) {
            return;
        }
        if self.last.as_ref().map(|l| l.0) != Some(health) {
            let _ = self.icon.set_icon(Some(make_icon(health)));
        }
        let _ = self
            .icon
            .set_tooltip(Some(format!("Cloudflare Tunnel 管理器\n{text}")));
        self.status_item.set_text(format!("状态：{text}"));
        let installed = health != Health::NotInstalled;
        let stopped = health == Health::Stopped || text.contains("已停止");
        self.start_item.set_enabled(installed && !busy && stopped);
        self.stop_item.set_enabled(installed && !busy && !stopped);
        self.restart_item.set_enabled(installed && !busy);
        self.last = Some(key);
    }
}
