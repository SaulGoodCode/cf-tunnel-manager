#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod cf_api;
mod config;
mod installer;
mod local;
mod monitor;
mod tray;
mod updater;

use std::sync::Arc;

use eframe::egui;

/// 加载系统中文字体，否则 egui 无法显示中文。
pub fn setup_fonts(ctx: &egui::Context) {
    let candidates = [
        r"C:\Windows\Fonts\msyh.ttc",
        r"C:\Windows\Fonts\msyh.ttf",
        r"C:\Windows\Fonts\simhei.ttf",
        r"C:\Windows\Fonts\simsun.ttc",
    ];
    let Some(bytes) = candidates.iter().find_map(|p| std::fs::read(p).ok()) else {
        return;
    };
    let mut fonts = egui::FontDefinitions::default();
    fonts
        .font_data
        .insert("cjk".into(), Arc::new(egui::FontData::from_owned(bytes)));
    for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
        // 放在默认字体之后作为回退，英文仍用 egui 自带字体
        fonts.families.entry(family).or_default().push("cjk".into());
    }
    ctx.set_fonts(fonts);
}

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Cloudflare Tunnel 管理器")
            .with_inner_size([980.0, 720.0])
            .with_min_inner_size([720.0, 480.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Cloudflare Tunnel 管理器",
        options,
        Box::new(|cc| Ok(Box::new(app::App::new(cc)))),
    )
}
