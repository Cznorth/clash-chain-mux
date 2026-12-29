//! Clash Chain Mux —— 把一堆 HTTP/SOCKS 代理映射成各自独立的本地端口，
//! 每个端口的流量经「前置代理（通常是本机 Clash 的 mixed 端口）→ 目标代理 → 网站」链式转发。
//!
//! 链路由本程序自己实现，不需要修改任何 Clash 配置。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod config;
mod http1;
mod inbound;
mod proxy;
mod tunnel;

use std::sync::Arc;

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1280.0, 840.0])
            .with_min_inner_size([940.0, 580.0])
            .with_title("Clash Chain Mux"),
        ..Default::default()
    };
    eframe::run_native(
        "Clash Chain Mux",
        options,
        Box::new(|cc| Ok(Box::new(app::App::new(cc)))),
    )
}

/// 把系统中文字体装进 egui，否则界面里的中文会显示成方块。
pub fn install_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();

    // 英文使用 Windows 原生 UI 字体，中文回退到微软雅黑；代码使用 Consolas。
    for (name, path, family) in [
        (
            "system",
            "C:/Windows/Fonts/segoeui.ttf",
            egui::FontFamily::Proportional,
        ),
        (
            "mono_system",
            "C:/Windows/Fonts/consola.ttf",
            egui::FontFamily::Monospace,
        ),
    ] {
        if let Ok(bytes) = std::fs::read(path) {
            fonts
                .font_data
                .insert(name.to_owned(), Arc::new(egui::FontData::from_owned(bytes)));
            fonts
                .families
                .entry(family)
                .or_default()
                .insert(0, name.to_owned());
        }
    }

    let candidates = [
        "C:/Windows/Fonts/msyh.ttc",
        "C:/Windows/Fonts/msyhbd.ttc",
        "C:/Windows/Fonts/simhei.ttf",
        "C:/Windows/Fonts/simsun.ttc",
    ];
    for path in candidates {
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        let mut data = egui::FontData::from_owned(bytes);
        data.index = 0; // .ttc 是字体集合，取第一个字面
        fonts.font_data.insert("cjk".to_owned(), Arc::new(data));
        for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
            fonts
                .families
                .entry(family)
                .or_default()
                .push("cjk".to_owned());
        }
        break;
    }
    ctx.set_fonts(fonts);
}
