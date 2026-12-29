//! GUI：egui 界面 + 与后台 tokio 服务的交互。

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use egui::{Color32, RichText};
use tokio::runtime::Runtime;

use crate::config::{self, Config, RowConfig};
use crate::inbound::{probe_entry, push_log, Entry, MuxService, ProbeState};
use crate::proxy::{dedupe, parse_line, parse_lines, Kind, Proxy};

// Apple-style dark palette: system colors, layered neutrals, and quiet separators.
const BG: Color32 = Color32::from_rgb(0x0c, 0x0e, 0x12);
const SURFACE: Color32 = Color32::from_rgb(0x16, 0x18, 0x1e);
const SURFACE_2: Color32 = Color32::from_rgb(0x1d, 0x20, 0x27);
const SURFACE_3: Color32 = Color32::from_rgb(0x27, 0x2b, 0x34);
const SEPARATOR: Color32 = Color32::from_rgb(0x32, 0x36, 0x40);
const TEXT: Color32 = Color32::from_rgb(0xf5, 0xf5, 0xf7);
const SECONDARY: Color32 = Color32::from_rgb(0xa1, 0xa7, 0xb3);
const TERTIARY: Color32 = Color32::from_rgb(0x6f, 0x77, 0x85);
const ACCENT: Color32 = Color32::from_rgb(0x0a, 0x84, 0xff);
const ACCENT_SOFT: Color32 = Color32::from_rgb(0x10, 0x2a, 0x4a);
const OK_GREEN: Color32 = Color32::from_rgb(0x30, 0xd1, 0x58);
const OK_GREEN_SOFT: Color32 = Color32::from_rgb(0x14, 0x35, 0x22);
const FAIL_RED: Color32 = Color32::from_rgb(0xff, 0x45, 0x3a);
const FAIL_RED_SOFT: Color32 = Color32::from_rgb(0x3a, 0x1d, 0x20);
const WARN_ORANGE: Color32 = Color32::from_rgb(0xff, 0x9f, 0x0a);
const WARN_ORANGE_SOFT: Color32 = Color32::from_rgb(0x3a, 0x2c, 0x14);

const INPUT_HINT: &str = "http://user:pass@1.2.3.4:8080\nsocks5://5.6.7.8:1080\n9.9.9.9:3128:user:pass\nuser:pass@10.0.0.5:1080";

#[derive(Clone)]
struct Row {
    raw: String,
    proxy: Option<Proxy>,
    parse_error: String,
    name: String,
    port_text: String,
    enabled: bool,
    entry: Option<Arc<Entry>>,
}

impl Row {
    fn from_config(rc: &RowConfig, default_kind: Kind) -> Self {
        let (proxy, parse_error) = match parse_line(&rc.raw, default_kind) {
            Ok(p) => (Some(p), String::new()),
            Err(e) => (None, e),
        };
        let name = if rc.name.is_empty() {
            proxy.as_ref().map(|p| p.default_name()).unwrap_or_default()
        } else {
            rc.name.clone()
        };
        Self {
            raw: rc.raw.clone(),
            proxy,
            parse_error,
            name,
            port_text: if rc.port == 0 {
                String::new()
            } else {
                rc.port.to_string()
            },
            enabled: rc.enabled,
            entry: None,
        }
    }

    fn port(&self) -> Option<u16> {
        self.port_text
            .trim()
            .parse::<u16>()
            .ok()
            .filter(|p| *p >= 1024)
    }

    fn valid(&self) -> bool {
        self.parse_error.is_empty() && self.proxy.is_some() && self.port().is_some()
    }
}

pub struct App {
    rt: Arc<Runtime>,
    input: String,
    default_kind: Kind,
    head_enabled: bool,
    head_kind: Kind,
    head_host: String,
    head_port: String,
    head_user: String,
    head_pass: String,
    base_port_text: String,
    listen_lan: bool,
    probe_url: String,
    auto_probe: bool,
    show_options: bool,
    rows: Vec<Row>,
    service: Option<Arc<MuxService>>,
    logs: Arc<Mutex<Vec<String>>>,
    error_lines: Vec<(usize, String, String)>,
    toast: String,
    toast_at: Option<Instant>,
    dirty: bool,
    /// 上次写盘内容（JSON），用于判断是否需要自动保存
    saved_json: String,
    /// 检测到配置变化的时刻；静止一小段时间后自动写盘
    changed_at: Option<Instant>,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        crate::install_fonts(&cc.egui_ctx);
        // 使用与 macOS 深色模式一致的克制配色，避免系统主题下输入框刺眼。
        cc.egui_ctx.set_theme(egui::Theme::Dark);
        let mut visuals = egui::Visuals::dark();
        visuals.panel_fill = BG;
        visuals.window_fill = SURFACE;
        visuals.extreme_bg_color = SURFACE_2;
        visuals.faint_bg_color = SURFACE_2;
        visuals.text_edit_bg_color = Some(SURFACE_2);
        visuals.code_bg_color = SURFACE_2;
        visuals.window_corner_radius = 14.into();
        visuals.menu_corner_radius = 12.into();
        visuals.window_stroke = egui::Stroke::new(1.0, SEPARATOR);
        visuals.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0, TEXT);
        visuals.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0, SEPARATOR);
        visuals.widgets.inactive.bg_fill = SURFACE_2;
        visuals.widgets.inactive.weak_bg_fill = SURFACE_2;
        visuals.widgets.inactive.bg_stroke = egui::Stroke::NONE;
        visuals.widgets.inactive.corner_radius = 9.into();
        visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.0, TEXT);
        visuals.widgets.hovered.bg_fill = SURFACE_3;
        visuals.widgets.hovered.weak_bg_fill = SURFACE_3;
        visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.0, SEPARATOR);
        visuals.widgets.hovered.corner_radius = 9.into();
        visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.0, TEXT);
        visuals.widgets.active.bg_fill = Color32::from_rgb(0x32, 0x37, 0x42);
        visuals.widgets.active.weak_bg_fill = Color32::from_rgb(0x32, 0x37, 0x42);
        visuals.widgets.active.bg_stroke = egui::Stroke::new(1.0, SEPARATOR);
        visuals.widgets.active.corner_radius = 9.into();
        visuals.widgets.active.fg_stroke = egui::Stroke::new(1.0, TEXT);
        visuals.widgets.open.bg_fill = SURFACE_3;
        visuals.widgets.open.weak_bg_fill = SURFACE_3;
        visuals.widgets.open.bg_stroke = egui::Stroke::new(1.0, SEPARATOR);
        visuals.widgets.open.corner_radius = 9.into();
        visuals.widgets.open.fg_stroke = egui::Stroke::new(1.0, TEXT);
        visuals.selection.bg_fill = ACCENT_SOFT;
        visuals.selection.stroke = egui::Stroke::new(1.0, ACCENT);
        cc.egui_ctx.set_visuals(visuals);
        cc.egui_ctx.all_styles_mut(|style| {
            style.spacing.item_spacing = egui::vec2(10.0, 8.0);
            style.spacing.button_padding = egui::vec2(12.0, 6.0);
            style.spacing.interact_size = egui::vec2(40.0, 32.0);
            style.spacing.icon_width = 18.0;
            style.spacing.icon_width_inner = 10.0;
            style.spacing.menu_margin = egui::Margin::same(8);
            style.text_styles.insert(
                egui::TextStyle::Body,
                egui::FontId::new(14.0, egui::FontFamily::Proportional),
            );
            style.text_styles.insert(
                egui::TextStyle::Button,
                egui::FontId::new(14.0, egui::FontFamily::Proportional),
            );
            style.text_styles.insert(
                egui::TextStyle::Small,
                egui::FontId::new(12.0, egui::FontFamily::Proportional),
            );
            style.text_styles.insert(
                egui::TextStyle::Heading,
                egui::FontId::new(22.0, egui::FontFamily::Proportional),
            );
            style.text_styles.insert(
                egui::TextStyle::Monospace,
                egui::FontId::new(13.0, egui::FontFamily::Monospace),
            );
        });

        let cfg = config::load();
        let rows: Vec<Row> = cfg
            .rows
            .iter()
            .map(|rc| Row::from_config(rc, cfg.default_kind))
            .collect();
        let input = if cfg.input.trim().is_empty() {
            rows.iter()
                .map(|r| r.raw.clone())
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            cfg.input.clone()
        };

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("无法创建 tokio runtime");

        let mut app = Self {
            rt: Arc::new(rt),
            input,
            default_kind: cfg.default_kind,
            head_enabled: cfg.head_enabled,
            head_kind: cfg.head.kind,
            head_host: cfg.head.host.clone(),
            head_port: cfg.head.port.to_string(),
            head_user: cfg.head.username.clone(),
            head_pass: cfg.head.password.clone(),
            base_port_text: cfg.base_port.to_string(),
            listen_lan: cfg.listen_lan,
            probe_url: cfg.probe_url.clone(),
            auto_probe: cfg.auto_probe,
            show_options: false,
            rows,
            service: None,
            logs: Arc::new(Mutex::new(Vec::new())),
            error_lines: Vec::new(),
            toast: String::new(),
            toast_at: None,
            dirty: false,
            saved_json: String::new(),
            changed_at: None,
        };
        app.saved_json = serde_json::to_string(&app.current_config()).unwrap_or_default();
        // `--autostart`：启动即开监听并检测，配合开机自启使用
        if std::env::args().any(|a| a == "--autostart") {
            app.start();
        }
        app
    }

    fn running(&self) -> bool {
        self.service.is_some()
    }

    fn head_proxy(&self) -> Option<Proxy> {
        if !self.head_enabled {
            return None;
        }
        let port = self.head_port.trim().parse::<u16>().ok()?;
        Some(Proxy {
            kind: self.head_kind,
            host: self.head_host.trim().to_string(),
            port,
            username: self.head_user.trim().to_string(),
            password: self.head_pass.clone(),
        })
    }

    fn say(&mut self, msg: impl Into<String>) {
        self.toast = msg.into();
        self.toast_at = Some(Instant::now());
    }

    fn base_port(&self) -> u16 {
        self.base_port_text
            .trim()
            .parse::<u16>()
            .ok()
            .filter(|p| *p >= 1024)
            .unwrap_or(20000)
    }

    // ------------------------------------------------------------------ //
    // 动作
    // ------------------------------------------------------------------ //
    fn apply_input(&mut self) {
        let lines: Vec<String> = self.input.lines().map(|l| l.to_string()).collect();
        let (proxies, mut errors) = parse_lines(&lines, self.default_kind);
        // 空行不算错误
        errors.retain(|(_, raw, _)| !raw.trim().is_empty());
        let proxies = dedupe(&proxies);
        if proxies.is_empty() {
            self.error_lines = errors;
            self.say("没有解析出可用的代理");
            return;
        }

        let old_rows = std::mem::take(&mut self.rows);
        let mut used: HashSet<u16> = HashSet::new();
        let mut rows: Vec<Row> = Vec::with_capacity(proxies.len());
        for p in proxies {
            let old = old_rows
                .iter()
                .find(|r| r.proxy.as_ref().map(|q| q.same_node(&p)).unwrap_or(false))
                .cloned();
            let (name, enabled, port) = match old {
                Some(o) => {
                    let port = o.port();
                    (o.name, o.enabled, port)
                }
                None => (p.default_name(), true, None),
            };
            let port = match port {
                Some(p) if !used.contains(&p) => p,
                _ => next_port(&mut used, self.base_port()),
            };
            used.insert(port);
            rows.push(Row {
                raw: p.to_line(),
                proxy: Some(p),
                parse_error: String::new(),
                name,
                port_text: port.to_string(),
                enabled,
                entry: None,
            });
        }
        self.rows = rows;
        self.input = self
            .rows
            .iter()
            .map(|r| r.raw.clone())
            .collect::<Vec<_>>()
            .join("\n");
        self.error_lines = errors;
        self.dirty = true;
        self.say(format!("解析完成，共 {} 个代理", self.rows.len()));
    }

    fn start(&mut self) {
        if self.running() {
            return;
        }
        let head = self.head_proxy();
        if self.head_enabled && head.is_none() {
            self.say("前置代理的地址或端口不合法");
            return;
        }
        let mut used: HashSet<u16> = HashSet::new();
        let mut slots: Vec<(usize, Arc<Entry>)> = Vec::new();
        let mut notes: Vec<String> = Vec::new();
        let mut id = 0u64;
        let mut skipped = 0usize;
        for (i, row) in self.rows.iter().enumerate() {
            if !row.enabled {
                continue;
            }
            if !row.valid() {
                skipped += 1;
                continue;
            }
            let Some(port) = row.port() else { continue };
            if !used.insert(port) {
                notes.push(format!("端口 {port} 重复，已跳过：{}", row.name));
                continue;
            }
            id += 1;
            let entry = Entry::new(id, row.proxy.clone().unwrap(), port, row.name.clone());
            slots.push((i, entry));
        }
        if slots.is_empty() {
            self.say("没有可启动的条目（检查端口与解析结果）");
            return;
        }

        let entries: Vec<Arc<Entry>> = slots.iter().map(|(_, e)| Arc::clone(e)).collect();
        let count = entries.len();
        let service = MuxService::new(entries, head, self.listen_lan, Arc::clone(&self.logs));
        for (i, entry) in slots {
            self.rows[i].entry = Some(entry);
        }
        let svc = Arc::clone(&service);
        self.rt.spawn(async move {
            svc.log(format!(
                "启动 {} 个端口，前置：{}",
                count,
                if svc.head.is_some() {
                    "已启用".to_string()
                } else {
                    "直连".to_string()
                }
            ));
            svc.start().await;
        });
        self.service = Some(service);
        let mut msg = format!(
            "已启动 {count} 个端口{}",
            if skipped > 0 {
                format!("（跳过 {skipped} 个无效条目）")
            } else {
                String::new()
            }
        );
        if let Some(note) = notes.first() {
            msg.push_str(&format!("；{note}"));
        }
        self.say(msg);
        if self.auto_probe {
            self.probe_all(true);
        }
    }

    fn stop(&mut self) {
        if let Some(service) = self.service.take() {
            service.stop();
        }
        for row in &mut self.rows {
            row.entry = None;
        }
    }

    fn probe_all(&mut self, delay: bool) {
        if self.service.is_none() {
            self.say("先点「启动」再检测");
            return;
        }
        let url = self.probe_url.clone();
        let mut targets: Vec<Arc<Entry>> = Vec::new();
        for row in &self.rows {
            if let Some(entry) = &row.entry {
                targets.push(Arc::clone(entry));
            }
        }
        if targets.is_empty() {
            self.say("没有可用条目");
            return;
        }
        for entry in targets {
            let url = url.clone();
            self.rt.spawn(async move {
                if delay {
                    // 等监听 socket 就绪，避免一启动就探到“连接被拒绝”
                    tokio::time::sleep(Duration::from_millis(600)).await;
                }
                probe_entry(entry, url).await;
            });
        }
        self.say("开始检测出口 IP…");
    }

    /// 把界面当前状态整理成可落盘的配置
    fn current_config(&self) -> Config {
        // 前置代理关掉时也要保留填写的内容，不然下次打开就丢了
        let head = Proxy {
            kind: self.head_kind,
            host: self.head_host.trim().to_string(),
            port: self
                .head_port
                .trim()
                .parse::<u16>()
                .unwrap_or(Config::default().head.port),
            username: self.head_user.trim().to_string(),
            password: self.head_pass.clone(),
        };
        Config {
            head_enabled: self.head_enabled,
            head,
            default_kind: self.default_kind,
            base_port: self.base_port(),
            listen_lan: self.listen_lan,
            probe_url: self.probe_url.clone(),
            auto_probe: self.auto_probe,
            rows: self
                .rows
                .iter()
                .map(|r| RowConfig {
                    raw: r.raw.clone(),
                    name: r.name.clone(),
                    port: r.port().unwrap_or(0),
                    enabled: r.enabled,
                })
                .collect(),
            input: self.input.clone(),
        }
    }

    /// 写盘；`quiet` 为自动保存时不弹提示
    fn save_with(&mut self, quiet: bool) {
        let cfg = self.current_config();
        let json = serde_json::to_string(&cfg).unwrap_or_default();
        match config::save(&cfg) {
            Ok(_) => {
                self.dirty = false;
                self.saved_json = json;
                self.changed_at = None;
                if !quiet {
                    self.say(format!("配置已保存到 {}", config::config_path().display()));
                }
            }
            Err(e) => self.say(e),
        }
    }

    fn save(&mut self) {
        self.save_with(false);
    }

    /// 每帧调用：配置有变化且静止 1 秒后自动保存
    fn autosave_tick(&mut self) {
        let json = serde_json::to_string(&self.current_config()).unwrap_or_default();
        if json == self.saved_json {
            self.dirty = false;
            self.changed_at = None;
            return;
        }
        self.dirty = true;
        let at = *self.changed_at.get_or_insert_with(Instant::now);
        if at.elapsed() >= Duration::from_millis(1000) {
            self.save_with(true);
        }
    }

    fn reallocate_ports(&mut self) {
        let base = self.base_port();
        let mut used: HashSet<u16> = HashSet::new();
        for row in &mut self.rows {
            let port = next_port(&mut used, base);
            row.port_text = port.to_string();
        }
        self.dirty = true;
        self.say("已按起始端口重新分配");
    }

    // ------------------------------------------------------------------ //
    // 界面
    // ------------------------------------------------------------------ //
    fn header_ui(&mut self, ui: &mut egui::Ui) {
        let time = ui.input(|i| i.time);
        ui.horizontal(|ui| {
            let (mark, _) = ui.allocate_exact_size(egui::vec2(42.0, 42.0), egui::Sense::hover());
            draw_brand_mark(ui, mark, time);
            ui.add_space(12.0);
            ui.vertical(|ui| {
                ui.label(RichText::new("Clash Chain Mux").size(22.0).strong());
                ui.label(
                    RichText::new("代理池 · 独立端口 · 链式出口")
                        .small()
                        .color(SECONDARY),
                );
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if self.running() {
                    let live = self
                        .rows
                        .iter()
                        .filter(|r| r.entry.as_ref().map(|e| e.is_running()).unwrap_or(false))
                        .count();
                    live_status_pill(
                        ui,
                        &format!("运行中 · {live} 个端口"),
                        OK_GREEN,
                        OK_GREEN_SOFT,
                        time,
                    );
                } else {
                    status_pill(ui, "已停止", SECONDARY, SURFACE_2);
                }
                ui.separator();
                if quiet_button(ui, "保存") {
                    self.save();
                }
                if secondary_button(ui, "全部检测", self.running()) {
                    self.probe_all(false);
                }
                if self.running() {
                    if ui
                        .add(
                            egui::Button::new(RichText::new("停止").strong().color(TEXT))
                                .fill(FAIL_RED)
                                .corner_radius(9)
                                .min_size(egui::vec2(88.0, 34.0)),
                        )
                        .clicked()
                    {
                        self.stop();
                        self.say("已停止");
                    }
                } else if primary_button(ui, "启动", true) {
                    self.start();
                }
            });
        });
        ui.add_space(12.0);
        let separator = ui.separator();
        if self.running() {
            draw_flow_line(ui, separator.rect, time, ACCENT);
        }
    }

    fn head_ui(&mut self, ui: &mut egui::Ui) {
        let time = ui.input(|i| i.time);
        let response = card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("前置代理").strong());
                ui.add_space(4.0);
                ui.checkbox(&mut self.head_enabled, "启用链式第一跳");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if secondary_button(ui, "测试连通", self.head_enabled) {
                        self.test_head();
                    }
                    if quiet_button(ui, "用本机 Clash") {
                        self.head_enabled = true;
                        self.head_kind = Kind::Http;
                        self.head_host = "127.0.0.1".into();
                        self.head_port = "7890".into();
                        self.head_user.clear();
                        self.head_pass.clear();
                    }
                });
            });
            ui.add_space(2.0);
            ui.add_enabled_ui(self.head_enabled, |ui| {
                ui.horizontal_wrapped(|ui| {
                    egui::ComboBox::from_id_salt("head_kind")
                        .width(92.0)
                        .selected_text(self.head_kind.display())
                        .show_ui(ui, |ui| {
                            for kind in Kind::ALL {
                                ui.selectable_value(&mut self.head_kind, kind, kind.display());
                            }
                        });
                    ui.label(RichText::new("地址").small().color(SECONDARY));
                    ui.add(
                        egui::TextEdit::singleline(&mut self.head_host)
                            .desired_width(150.0)
                            .hint_text("127.0.0.1")
                            .background_color(SURFACE_2)
                            .margin(egui::Margin::symmetric(8, 5)),
                    );
                    ui.label(RichText::new("端口").small().color(SECONDARY));
                    ui.add(
                        egui::TextEdit::singleline(&mut self.head_port)
                            .desired_width(62.0)
                            .hint_text("7890")
                            .background_color(SURFACE_2)
                            .margin(egui::Margin::symmetric(8, 5)),
                    );
                    ui.label(RichText::new("账号").small().color(SECONDARY));
                    ui.add(
                        egui::TextEdit::singleline(&mut self.head_user)
                            .desired_width(90.0)
                            .hint_text("可选")
                            .background_color(SURFACE_2)
                            .margin(egui::Margin::symmetric(8, 5)),
                    );
                    ui.label(RichText::new("密码").small().color(SECONDARY));
                    ui.add(
                        egui::TextEdit::singleline(&mut self.head_pass)
                            .password(true)
                            .desired_width(90.0)
                            .hint_text("可选")
                            .background_color(SURFACE_2)
                            .margin(egui::Margin::symmetric(8, 5)),
                    );
                });
            });
        });
        if self.running() {
            let rect = egui::Rect::from_min_size(
                response.response.rect.left_top() + egui::vec2(16.0, 1.0),
                egui::vec2(response.response.rect.width() - 32.0, 2.0),
            );
            draw_flow_line(ui, rect, time, ACCENT);
        }
    }

    fn test_head(&mut self) {
        let Some(head) = self.head_proxy() else {
            self.say("前置代理配置不完整");
            return;
        };
        let rt = Arc::clone(&self.rt);
        let logs = Arc::clone(&self.logs);
        self.say(format!("正在测试前置 {}:{} …", head.host, head.port));
        rt.spawn(async move {
            let addr = format!("{}:{}", head.host, head.port);
            let started = Instant::now();
            let msg = match tokio::time::timeout(
                Duration::from_secs(6),
                tokio::net::TcpStream::connect(&addr),
            )
            .await
            {
                Ok(Ok(_)) => format!("前置 {addr} 可连接（{} ms）", started.elapsed().as_millis()),
                Ok(Err(e)) => format!("前置 {addr} 连接失败：{e}"),
                Err(_) => format!("前置 {addr} 连接超时"),
            };
            push_log(&logs, msg);
        });
    }

    fn input_ui(&mut self, ui: &mut egui::Ui) {
        card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("代理列表").size(18.0).strong());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(RichText::new("默认协议").small().color(SECONDARY));
                    egui::ComboBox::from_id_salt("default_kind")
                        .width(88.0)
                        .selected_text(self.default_kind.display())
                        .show_ui(ui, |ui| {
                            for kind in Kind::ALL {
                                ui.selectable_value(&mut self.default_kind, kind, kind.display());
                            }
                        });
                });
            });
            ui.label(
                RichText::new("每行一个代理，支持 HTTP / SOCKS / host:port:user:pass")
                    .small()
                    .color(SECONDARY),
            );
            ui.add_space(4.0);

            let footer_height = 132.0;
            let editor_height = (ui.available_height() - footer_height - 8.0).max(64.0);
            ui.allocate_ui_with_layout(
                egui::vec2(ui.available_width(), editor_height),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    let editor_rect = ui.available_rect_before_wrap();
                    let mut focused = false;
                    egui::Frame::NONE
                        .fill(SURFACE_2)
                        .stroke(egui::Stroke::new(1.0, SEPARATOR))
                        .corner_radius(10)
                        .inner_margin(10)
                        .show(ui, |ui| {
                            let response = ui.add_sized(
                                [ui.available_width(), ui.available_height()],
                                egui::TextEdit::multiline(&mut self.input)
                                    .hint_text(INPUT_HINT)
                                    .font(egui::TextStyle::Monospace)
                                    .frame(egui::Frame::NONE)
                                    .code_editor(),
                            );
                            focused = response.has_focus();
                        });
                    if focused {
                        ui.painter().rect_stroke(
                            editor_rect.shrink(1.0),
                            10,
                            egui::Stroke::new(1.5, ACCENT),
                            egui::epaint::StrokeKind::Outside,
                        );
                    }
                },
            );
            ui.add_space(8.0);
            ui.allocate_ui_with_layout(
                egui::vec2(ui.available_width(), footer_height),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    egui::ScrollArea::vertical()
                        .id_salt("input_footer_scroll")
                        .max_height(footer_height)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui.spacing_mut().item_spacing.y = 6.0;
                            ui.horizontal(|ui| {
                                if primary_button(ui, "解析并生成端口", true) {
                                    self.apply_input();
                                }
                                if secondary_button(ui, "追加示例", true) {
                                    if !self.input.is_empty() && !self.input.ends_with('\n') {
                                        self.input.push('\n');
                                    }
                                    self.input.push_str("socks5://127.0.0.1:18080");
                                }
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if danger_quiet_button(ui, "清空") {
                                            self.input.clear();
                                            self.rows.clear();
                                            self.error_lines.clear();
                                            self.dirty = true;
                                        }
                                    },
                                );
                            });

                            if !self.error_lines.is_empty() {
                                egui::Frame::NONE
                                    .fill(FAIL_RED_SOFT)
                                    .corner_radius(8)
                                    .inner_margin(8)
                                    .show(ui, |ui| {
                                        for (line_no, _, err) in self.error_lines.iter().take(4) {
                                            ui.label(
                                                RichText::new(format!("第 {line_no} 行：{err}"))
                                                    .small()
                                                    .color(FAIL_RED),
                                            );
                                        }
                                    });
                            }

                            ui.separator();
                            ui.horizontal(|ui| {
                                if secondary_button(ui, "运行选项", true) {
                                    self.show_options = true;
                                }
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        let scope = if self.listen_lan {
                                            "局域网"
                                        } else {
                                            "本机"
                                        };
                                        let probe = if self.auto_probe {
                                            "自动检测"
                                        } else {
                                            "手动检测"
                                        };
                                        ui.label(
                                            RichText::new(format!("{scope} · {probe}"))
                                                .small()
                                                .color(TERTIARY),
                                        );
                                    },
                                );
                            });
                        });
                },
            );
        });
    }

    fn options_ui(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("运行选项").size(20.0).strong());
        ui.label(
            RichText::new("配置监听范围与出口检测方式")
                .small()
                .color(SECONDARY),
        );
        ui.add_space(4.0);
        ui.separator();
        ui.checkbox(&mut self.listen_lan, "局域网可访问")
            .on_hover_text("绑定 0.0.0.0，允许同一局域网内的设备连接");
        ui.checkbox(&mut self.auto_probe, "启动后自动检测")
            .on_hover_text("启动端口后自动请求检测地址，获取出口 IP 与地区");
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("起始端口").small().color(SECONDARY));
            ui.add(
                egui::TextEdit::singleline(&mut self.base_port_text)
                    .desired_width(90.0)
                    .background_color(SURFACE_2)
                    .margin(egui::Margin::symmetric(8, 5)),
            );
            if quiet_button(ui, "重新分配") {
                self.reallocate_ports();
            }
        });
        ui.vertical(|ui| {
            ui.label(RichText::new("检测地址").small().color(SECONDARY));
            ui.add(
                egui::TextEdit::singleline(&mut self.probe_url)
                    .desired_width(ui.available_width())
                    .background_color(SURFACE_2)
                    .margin(egui::Margin::symmetric(8, 5)),
            );
            ui.label(
                RichText::new("支持返回 JSON 或纯文本 IP 的 HTTP 接口")
                    .small()
                    .color(TERTIARY),
            );
        });
        ui.add_space(8.0);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if primary_button(ui, "完成", true) {
                self.show_options = false;
            }
        });
    }

    fn table_ui(&mut self, ui: &mut egui::Ui) {
        let time = ui.input(|i| i.time);
        let rt = Arc::clone(&self.rt);
        let probe_url = self.probe_url.clone();
        let rows = &mut self.rows;
        let mut to_probe: Vec<Arc<Entry>> = Vec::new();
        let mut to_remove: Option<usize> = None;
        let mut dirty = false;

        card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("端口映射").size(18.0).strong());
                badge(ui, &rows.len().to_string(), SECONDARY, SURFACE_2);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        RichText::new("备注与本地端口可直接编辑")
                            .small()
                            .color(SECONDARY),
                    );
                });
            });
            ui.add_space(4.0);
            ui.separator();

            if rows.is_empty() {
                ui.add_space((ui.available_height() * 0.22).max(24.0));
                ui.vertical_centered(|ui| {
                    let (icon, _) =
                        ui.allocate_exact_size(egui::vec2(64.0, 64.0), egui::Sense::hover());
                    draw_empty_icon(ui, icon);
                    ui.add_space(12.0);
                    ui.label(RichText::new("还没有端口映射").strong());
                    ui.label(
                        RichText::new("在左侧粘贴代理，然后点击「解析并生成端口」")
                            .small()
                            .color(SECONDARY),
                    );
                });
                return;
            }

            egui::ScrollArea::both()
                .id_salt("rows_scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for (i, row) in rows.iter_mut().enumerate() {
                        let testing = row
                            .entry
                            .as_ref()
                            .map(|e| matches!(e.probe_info().state, ProbeState::Testing))
                            .unwrap_or(false);
                        let frame_response = egui::Frame::NONE
                            .fill(SURFACE_2)
                            .stroke(egui::Stroke::new(1.0, SEPARATOR))
                            .corner_radius(12)
                            .inner_margin(12)
                            .show(ui, |ui| {
                                ui.horizontal_wrapped(|ui| {
                                    if ui.checkbox(&mut row.enabled, "").changed() {
                                        dirty = true;
                                    }
                                    let id_text = row
                                        .entry
                                        .as_ref()
                                        .map(|e| e.id.to_string())
                                        .unwrap_or_else(|| (i + 1).to_string());
                                    ui.label(RichText::new(id_text).small().color(TERTIARY));

                                    let name_width =
                                        (ui.available_width() - 300.0).clamp(96.0, 220.0);
                                    if ui
                                        .add_sized(
                                            [name_width, 26.0],
                                            egui::TextEdit::singleline(&mut row.name)
                                                .id_salt(("rowname", i))
                                                .font(egui::TextStyle::Small)
                                                .background_color(SURFACE_2)
                                                .margin(egui::Margin::symmetric(8, 5)),
                                        )
                                        .changed()
                                    {
                                        dirty = true;
                                    }

                                    match &row.proxy {
                                        Some(p) => {
                                            protocol_badge(ui, p.kind.display());
                                            let endpoint = format!("{}:{}", p.host, p.port);
                                            ui.label(
                                                RichText::new(truncate(&endpoint, 28))
                                                    .small()
                                                    .monospace()
                                                    .color(SECONDARY),
                                            )
                                            .on_hover_text(endpoint);
                                        }
                                        None => {
                                            status_pill(ui, "解析失败", FAIL_RED, FAIL_RED_SOFT);
                                        }
                                    }

                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if let Some(entry) = &row.entry {
                                                let info = entry.probe_info();
                                                let conns = entry
                                                    .stats
                                                    .conns
                                                    .load(std::sync::atomic::Ordering::Relaxed);
                                                if conns > 0 {
                                                    let (bars, _) = ui.allocate_exact_size(
                                                        egui::vec2(18.0, 14.0),
                                                        egui::Sense::hover(),
                                                    );
                                                    draw_activity_bars(ui, bars, time, OK_GREEN);
                                                }
                                                let (text, color, bg) = match info.state {
                                                    ProbeState::Testing => {
                                                        ("检测中", ACCENT, ACCENT_SOFT)
                                                    }
                                                    ProbeState::Ok => {
                                                        ("正常", OK_GREEN, OK_GREEN_SOFT)
                                                    }
                                                    ProbeState::Fail => {
                                                        ("检测失败", FAIL_RED, FAIL_RED_SOFT)
                                                    }
                                                    ProbeState::Idle if entry.is_running() => {
                                                        ("就绪", SECONDARY, SURFACE_3)
                                                    }
                                                    ProbeState::Idle => {
                                                        let err = entry.last_error();
                                                        if err.is_empty() {
                                                            (
                                                                "未监听",
                                                                WARN_ORANGE,
                                                                WARN_ORANGE_SOFT,
                                                            )
                                                        } else {
                                                            ("监听失败", FAIL_RED, FAIL_RED_SOFT)
                                                        }
                                                    }
                                                };
                                                status_pill(ui, text, color, bg);
                                            } else if row.valid() {
                                                status_pill(ui, "待启动", SECONDARY, SURFACE_3);
                                            } else {
                                                status_pill(ui, "不可用", FAIL_RED, FAIL_RED_SOFT);
                                            }
                                        },
                                    );
                                });

                                ui.add_space(8.0);
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(RichText::new("本地端口").small().color(SECONDARY));
                                    if ui
                                        .add_sized(
                                            [64.0, 26.0],
                                            egui::TextEdit::singleline(&mut row.port_text)
                                                .id_salt(("rowport", i))
                                                .font(egui::TextStyle::Small)
                                                .background_color(SURFACE_2)
                                                .margin(egui::Margin::symmetric(8, 5)),
                                        )
                                        .changed()
                                    {
                                        dirty = true;
                                    }
                                    ui.add_space(8.0);

                                    if let Some(entry) = &row.entry {
                                        let info = entry.probe_info();
                                        let (exit_full, exit_color) = if !info.exit_ip.is_empty() {
                                            (info.exit_ip.clone(), OK_GREEN)
                                        } else if !info.message.is_empty() {
                                            (info.message.clone(), FAIL_RED)
                                        } else {
                                            ("—".to_string(), TERTIARY)
                                        };
                                        metric_block(
                                            ui,
                                            "出口 IP",
                                            &truncate(&exit_full, 18),
                                            exit_color,
                                            Some(&exit_full),
                                        );

                                        let (status_full, status_color) = match info.state {
                                            ProbeState::Testing => ("检测中…".to_string(), ACCENT),
                                            ProbeState::Ok => (
                                                format!(
                                                    "{} ms{}",
                                                    info.latency_ms.unwrap_or(0),
                                                    if info.region.is_empty() {
                                                        String::new()
                                                    } else {
                                                        format!(" · {}", info.region)
                                                    }
                                                ),
                                                OK_GREEN,
                                            ),
                                            ProbeState::Fail => ("失败".to_string(), FAIL_RED),
                                            ProbeState::Idle => ("—".to_string(), TERTIARY),
                                        };
                                        metric_block(
                                            ui,
                                            "延迟 / 地区",
                                            &truncate(&status_full, 24),
                                            status_color,
                                            Some(&status_full),
                                        );

                                        let up = entry
                                            .stats
                                            .up
                                            .load(std::sync::atomic::Ordering::Relaxed);
                                        let down = entry
                                            .stats
                                            .down
                                            .load(std::sync::atomic::Ordering::Relaxed);
                                        let conns = entry
                                            .stats
                                            .conns
                                            .load(std::sync::atomic::Ordering::Relaxed);
                                        metric_block(
                                            ui,
                                            &format!("流量 ↑/↓ · {conns} 连接"),
                                            &format!("{} / {}", human_bytes(up), human_bytes(down)),
                                            SECONDARY,
                                            None,
                                        );
                                    } else {
                                        metric_block(ui, "出口 IP", "—", TERTIARY, None);
                                        metric_block(ui, "延迟 / 地区", "—", TERTIARY, None);
                                        metric_block(ui, "流量 ↑/↓", "—", TERTIARY, None);
                                    }

                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if danger_quiet_button(ui, "删除") {
                                                to_remove = Some(i);
                                            }
                                            if quiet_button(ui, "复制") {
                                                if let Some(port) = row.port() {
                                                    ui.ctx().copy_text(format!("127.0.0.1:{port}"));
                                                }
                                            }
                                            let can_probe = row.entry.is_some();
                                            if ui
                                                .add_enabled(
                                                    can_probe,
                                                    egui::Button::new(
                                                        RichText::new("检测").small().color(ACCENT),
                                                    )
                                                    .fill(ACCENT_SOFT)
                                                    .corner_radius(7),
                                                )
                                                .clicked()
                                            {
                                                if let Some(entry) = &row.entry {
                                                    to_probe.push(Arc::clone(entry));
                                                }
                                            }
                                        },
                                    );
                                });
                            });
                        if testing {
                            draw_scanning_border(ui, frame_response.response.rect, time, ACCENT);
                        }
                        ui.add_space(8.0);
                    }
                });
        });

        if let Some(idx) = to_remove {
            rows.remove(idx);
            dirty = true;
        }
        if dirty {
            self.dirty = true;
        }
        for entry in to_probe {
            let url = probe_url.clone();
            rt.spawn(async move {
                probe_entry(entry, url).await;
            });
        }
    }

    fn log_ui(&mut self, ui: &mut egui::Ui) {
        let time = ui.input(|i| i.time);
        card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                if self.running() {
                    let (dot, _) =
                        ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
                    draw_live_dot(ui, dot, time, OK_GREEN);
                    ui.add_space(4.0);
                }
                ui.label(RichText::new("活动日志").strong());
                if self.dirty {
                    ui.label(RichText::new("● 未保存").small().color(WARN_ORANGE));
                } else {
                    ui.label(RichText::new("已自动保存").small().color(TERTIARY));
                }
                if quiet_button(ui, "清空") {
                    self.logs.lock().unwrap().clear();
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if !self.toast.is_empty() {
                        let age = self
                            .toast_at
                            .map(|t| t.elapsed().as_secs_f32())
                            .unwrap_or(6.0);
                        let alpha = toast_opacity(age);
                        let base = if age < 5.4 { ACCENT } else { TERTIARY };
                        ui.label(
                            RichText::new(truncate(&self.toast, 64))
                                .small()
                                .color(color_with_alpha(base, (255.0 * alpha) as u8)),
                        )
                        .on_hover_text(self.toast.clone());
                    } else {
                        let path = config::config_path().display().to_string();
                        ui.label(
                            RichText::new(format!("配置：{}", truncate(&path, 72)))
                                .small()
                                .color(TERTIARY),
                        )
                        .on_hover_text(path);
                    }
                });
            });
            ui.add_space(4.0);
            ui.separator();
            egui::ScrollArea::vertical()
                .id_salt("log_scroll")
                .stick_to_bottom(true)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let logs = self.logs.lock().unwrap();
                    if logs.is_empty() {
                        ui.label(
                            RichText::new("启动后会在这里看到端口监听、连接失败等信息")
                                .small()
                                .color(TERTIARY),
                        );
                        return;
                    }
                    let start = logs.len().saturating_sub(200);
                    for line in &logs[start..] {
                        let color = if line.contains("失败") || line.contains("错误") {
                            FAIL_RED
                        } else {
                            SECONDARY
                        };
                        ui.label(RichText::new(line).monospace().size(11.0).color(color));
                    }
                });
        });
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if let Some(at) = self.toast_at {
            if at.elapsed() > Duration::from_secs(6) {
                self.toast.clear();
                self.toast_at = None;
            }
        }

        egui::Panel::top("header")
            .frame(
                egui::Frame::NONE
                    .inner_margin(egui::Margin::symmetric(20, 14))
                    .fill(BG),
            )
            .show(ui, |ui| self.header_ui(ui));

        egui::Panel::top("head_cfg")
            .frame(
                egui::Frame::NONE
                    .inner_margin(egui::Margin {
                        left: 16,
                        right: 16,
                        top: 0,
                        bottom: 4,
                    })
                    .fill(BG),
            )
            .show(ui, |ui| self.head_ui(ui));

        egui::Panel::left("input_panel")
            .resizable(true)
            .show_separator_line(false)
            .default_size(388.0)
            .size_range(328.0..=520.0)
            .frame(
                egui::Frame::NONE
                    .inner_margin(egui::Margin {
                        left: 16,
                        right: 8,
                        top: 8,
                        bottom: 8,
                    })
                    .fill(BG),
            )
            .show(ui, |ui| self.input_ui(ui));

        egui::Panel::bottom("log")
            .resizable(true)
            .default_size(140.0)
            .size_range(116.0..=200.0)
            .frame(
                egui::Frame::NONE
                    .inner_margin(egui::Margin {
                        left: 8,
                        right: 16,
                        top: 4,
                        bottom: 12,
                    })
                    .fill(BG),
            )
            .show(ui, |ui| self.log_ui(ui));

        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .inner_margin(egui::Margin {
                        left: 8,
                        right: 16,
                        top: 8,
                        bottom: 8,
                    })
                    .fill(BG),
            )
            .show(ui, |ui| self.table_ui(ui));

        if self.show_options {
            let modal = egui::Modal::new(egui::Id::new("runtime_options"))
                .frame(card_frame().inner_margin(20))
                .backdrop_color(Color32::from_black_alpha(150))
                .show(ui.ctx(), |ui| {
                    ui.set_width(420.0);
                    self.options_ui(ui);
                });
            if modal.should_close() {
                self.show_options = false;
            }
        }

        if ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::S)) {
            self.save();
        }
        self.autosave_tick();

        let toast_active = self
            .toast_at
            .map(|t| t.elapsed() < Duration::from_secs(6))
            .unwrap_or(false);
        let animating = self.running() || self.show_options || toast_active;
        let repaint = if animating {
            Duration::from_millis(33)
        } else {
            Duration::from_millis(100)
        };
        ui.ctx().request_repaint_after(repaint);
    }

    fn on_exit(&mut self) {
        // 关窗口时把没来得及自动保存的改动写掉
        let json = serde_json::to_string(&self.current_config()).unwrap_or_default();
        if json != self.saved_json {
            self.save_with(true);
        }
    }
}

impl Drop for App {
    fn drop(&mut self) {
        if let Some(service) = self.service.take() {
            service.stop();
        }
    }
}

fn card_frame() -> egui::Frame {
    egui::Frame::NONE
        .fill(SURFACE)
        .stroke(egui::Stroke::new(1.0, SEPARATOR))
        .corner_radius(14)
        .inner_margin(14)
        .shadow(egui::epaint::Shadow {
            offset: [0, 3],
            blur: 14,
            spread: 0,
            color: Color32::from_black_alpha(36),
        })
}

fn primary_button(ui: &mut egui::Ui, text: &str, enabled: bool) -> bool {
    let response = ui.add_enabled(
        enabled,
        egui::Button::new(RichText::new(text).color(TEXT))
            .fill(ACCENT)
            .corner_radius(9)
            .min_size(egui::vec2(104.0, 34.0)),
    );
    if enabled && response.hovered() {
        let time = ui.input(|i| i.time);
        draw_button_sheen(ui, &response, time);
    }
    response.clicked()
}

fn secondary_button(ui: &mut egui::Ui, text: &str, enabled: bool) -> bool {
    ui.add_enabled(
        enabled,
        egui::Button::new(RichText::new(text).color(TEXT))
            .fill(SURFACE_3)
            .stroke(egui::Stroke::new(1.0, SEPARATOR))
            .corner_radius(9)
            .min_size(egui::vec2(0.0, 32.0)),
    )
    .clicked()
}

fn quiet_button(ui: &mut egui::Ui, text: &str) -> bool {
    ui.add(
        egui::Button::new(RichText::new(text).small().color(ACCENT))
            .frame(false)
            .min_size(egui::vec2(0.0, 28.0)),
    )
    .clicked()
}

fn danger_quiet_button(ui: &mut egui::Ui, text: &str) -> bool {
    ui.add(
        egui::Button::new(RichText::new(text).small().color(FAIL_RED))
            .frame(false)
            .min_size(egui::vec2(0.0, 28.0)),
    )
    .clicked()
}

fn badge(ui: &mut egui::Ui, text: &str, fg: Color32, bg: Color32) {
    let font_id = egui::FontId::new(12.0, egui::FontFamily::Proportional);
    let galley = ui.painter().layout_no_wrap(text.to_owned(), font_id, fg);
    let size = egui::vec2(galley.size().x + 16.0, 22.0);
    let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, 11, bg);
    painter.galley(rect.center() - galley.size() * 0.5, galley, fg);
}

fn status_pill(ui: &mut egui::Ui, text: &str, fg: Color32, bg: Color32) {
    let font_id = egui::FontId::new(12.0, egui::FontFamily::Proportional);
    let galley = ui.painter().layout_no_wrap(text.to_owned(), font_id, fg);
    let size = egui::vec2(galley.size().x + 28.0, 24.0);
    let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, 12, bg);
    painter.circle_filled(egui::pos2(rect.left() + 9.0, rect.center().y), 2.5, fg);
    painter.galley(
        egui::pos2(
            rect.left() + 16.0,
            rect.top() + (rect.height() - galley.size().y) * 0.5,
        ),
        galley,
        fg,
    );
}

fn color_with_alpha(color: Color32, alpha: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), alpha)
}

fn toast_opacity(age: f32) -> f32 {
    let fade_in = (age / 0.16).clamp(0.0, 1.0);
    let fade_out = ((6.0 - age) / 0.6).clamp(0.0, 1.0);
    fade_in * fade_out
}

fn live_status_pill(ui: &mut egui::Ui, text: &str, fg: Color32, bg: Color32, time: f64) {
    let font_id = egui::FontId::new(12.0, egui::FontFamily::Proportional);
    let galley = ui.painter().layout_no_wrap(text.to_owned(), font_id, fg);
    let size = egui::vec2(galley.size().x + 28.0, 24.0);
    let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
    let painter = ui.painter();
    let pulse = 0.5 + 0.5 * (time * 3.2).sin() as f32;
    let dot = egui::pos2(rect.left() + 9.0, rect.center().y);
    painter.rect_filled(rect, 12, bg);
    painter.circle_filled(
        dot,
        2.5 + pulse * 0.7,
        color_with_alpha(fg, (210.0 + 45.0 * pulse) as u8),
    );
    painter.circle_stroke(
        dot,
        4.0 + pulse * 2.5,
        egui::Stroke::new(1.0, color_with_alpha(fg, (90.0 * (1.0 - pulse)) as u8)),
    );
    painter.galley(
        egui::pos2(
            rect.left() + 16.0,
            rect.top() + (rect.height() - galley.size().y) * 0.5,
        ),
        galley,
        fg,
    );
}

fn draw_live_dot(ui: &mut egui::Ui, rect: egui::Rect, time: f64, color: Color32) {
    let pulse = 0.5 + 0.5 * (time * 3.6).sin() as f32;
    let center = rect.center();
    let painter = ui.painter();
    painter.circle_filled(center, 2.0 + pulse * 0.8, color);
    painter.circle_stroke(
        center,
        3.5 + pulse * 2.5,
        egui::Stroke::new(1.0, color_with_alpha(color, (110.0 * (1.0 - pulse)) as u8)),
    );
}

fn draw_flow_line(ui: &mut egui::Ui, rect: egui::Rect, time: f64, color: Color32) {
    if rect.width() < 2.0 {
        return;
    }
    let painter = ui.painter();
    let y = rect.center().y;
    painter.line_segment(
        [egui::pos2(rect.left(), y), egui::pos2(rect.right(), y)],
        egui::Stroke::new(1.0, SEPARATOR),
    );
    let phase = (time * 0.22).fract() as f32;
    for i in 0..3 {
        let p = (phase + i as f32 / 3.0).fract();
        let x = egui::lerp(rect.left()..=rect.right(), p);
        let edge = (p * (1.0 - p) * 4.0).clamp(0.0, 1.0);
        let x0 = (x - 14.0).max(rect.left());
        let x1 = (x + 14.0).min(rect.right());
        painter.line_segment(
            [egui::pos2(x0, y), egui::pos2(x1, y)],
            egui::Stroke::new(2.0, color_with_alpha(color, (190.0 * edge) as u8)),
        );
    }
}

fn draw_activity_bars(ui: &mut egui::Ui, rect: egui::Rect, time: f64, color: Color32) {
    let painter = ui.painter();
    for i in 0..3 {
        let wave = (time * 5.0 + i as f64 * 0.9).sin() as f32;
        let height = 4.0 + 5.0 * (wave * 0.5 + 0.5);
        let x = rect.left() + 4.0 + i as f32 * 5.0;
        painter.line_segment(
            [
                egui::pos2(x, rect.center().y - height * 0.5),
                egui::pos2(x, rect.center().y + height * 0.5),
            ],
            egui::Stroke::new(2.0, color_with_alpha(color, 220)),
        );
    }
}

fn perimeter_point(rect: egui::Rect, distance: f32) -> egui::Pos2 {
    let width = rect.width();
    let height = rect.height();
    let perimeter = (width + height) * 2.0;
    let mut d = distance % perimeter;
    if d < 0.0 {
        d += perimeter;
    }
    if d < width {
        egui::pos2(rect.left() + d, rect.top())
    } else if d < width + height {
        egui::pos2(rect.right(), rect.top() + d - width)
    } else if d < width * 2.0 + height {
        egui::pos2(rect.right() - (d - width - height), rect.bottom())
    } else {
        egui::pos2(rect.left(), rect.bottom() - (d - width * 2.0 - height))
    }
}

fn draw_scanning_border(ui: &mut egui::Ui, rect: egui::Rect, time: f64, color: Color32) {
    let painter = ui.painter();
    let perimeter = (rect.width() + rect.height()) * 2.0;
    let head = (time * 0.28).fract() as f32 * perimeter;
    let length = 56.0;
    for i in 0..16 {
        let t0 = i as f32 / 16.0;
        let t1 = (i + 1) as f32 / 16.0;
        let edge = (t0 * 4.0).min(1.0) * ((1.0 - t0) * 4.0).min(1.0);
        let p0 = perimeter_point(rect, head + length * t0);
        let p1 = perimeter_point(rect, head + length * t1);
        painter.line_segment(
            [p0, p1],
            egui::Stroke::new(1.5, color_with_alpha(color, (230.0 * edge) as u8)),
        );
    }
}

fn draw_button_sheen(ui: &mut egui::Ui, response: &egui::Response, time: f64) {
    let rect = response.rect.shrink2(egui::vec2(3.0, 3.0));
    let phase = (time * 0.85).fract() as f32;
    let x = egui::lerp((rect.left() - 18.0)..=(rect.right() + 18.0), phase);
    let painter = ui.painter();
    for i in 0..3 {
        let x0 = x + i as f32 * 4.0;
        if x0 < rect.left() || x0 > rect.right() {
            continue;
        }
        let x1 = (x0 + 6.0).min(rect.right());
        painter.line_segment(
            [egui::pos2(x0, rect.top()), egui::pos2(x1, rect.bottom())],
            egui::Stroke::new(2.0, Color32::from_white_alpha(54 - i as u8 * 12)),
        );
    }
}

fn protocol_badge(ui: &mut egui::Ui, text: &str) {
    badge(ui, text, ACCENT, ACCENT_SOFT);
}

fn metric_block(
    ui: &mut egui::Ui,
    caption: &str,
    value: &str,
    color: Color32,
    hover: Option<&str>,
) {
    let response = ui
        .vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.label(RichText::new(caption).size(10.0).color(TERTIARY));
            ui.label(RichText::new(value).size(12.0).color(color));
        })
        .response;
    if let Some(text) = hover {
        response.on_hover_text(text);
    }
    ui.add_space(14.0);
}

fn draw_brand_mark(ui: &mut egui::Ui, rect: egui::Rect, time: f64) {
    let painter = ui.painter();
    painter.rect_filled(rect, 12, ACCENT);
    painter.rect_stroke(
        rect.shrink(1.0),
        11,
        egui::Stroke::new(1.0, Color32::from_white_alpha(48)),
        egui::epaint::StrokeKind::Inside,
    );
    let left = egui::pos2(rect.center().x - 7.0, rect.center().y);
    let right = egui::pos2(rect.center().x + 7.0, rect.center().y);
    let stroke = egui::Stroke::new(1.8, TEXT);
    let pulse = 0.5 + 0.5 * (time * 2.4).sin() as f32;
    painter.circle_stroke(
        left,
        7.0 + pulse * 1.8,
        egui::Stroke::new(1.0, color_with_alpha(TEXT, (36.0 + 36.0 * pulse) as u8)),
    );
    painter.circle_stroke(left, 5.5, stroke);
    painter.circle_stroke(right, 5.5, stroke);
    painter.line_segment(
        [
            egui::pos2(left.x + 4.0, left.y),
            egui::pos2(right.x - 4.0, right.y),
        ],
        stroke,
    );
}

fn draw_empty_icon(ui: &mut egui::Ui, rect: egui::Rect) {
    let painter = ui.painter();
    painter.rect_filled(rect, 16, SURFACE_2);
    painter.rect_stroke(
        rect,
        16,
        egui::Stroke::new(1.0, SEPARATOR),
        egui::epaint::StrokeKind::Inside,
    );
    for i in 0..3 {
        let y = rect.top() + 18.0 + i as f32 * 12.0;
        painter.circle_filled(egui::pos2(rect.left() + 18.0, y), 2.0, ACCENT);
        painter.line_segment(
            [
                egui::pos2(rect.left() + 26.0, y),
                egui::pos2(rect.right() - 18.0, y),
            ],
            egui::Stroke::new(2.0, TERTIARY),
        );
    }
}

// --------------------------------------------------------------------------- //
// 工具函数
// --------------------------------------------------------------------------- //
fn next_port(used: &mut HashSet<u16>, mut port: u16) -> u16 {
    let start = port;
    while port < 65535 && (used.contains(&port) || port < 1024) {
        port += 1;
    }
    if port == 65535 {
        port = start.max(20000);
        while used.contains(&port) && port < 65535 {
            port += 1;
        }
    }
    used.insert(port);
    port
}

fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = n as f64;
    let mut idx = 0;
    while value >= 1024.0 && idx < UNITS.len() - 1 {
        value /= 1024.0;
        idx += 1;
    }
    if idx == 0 {
        format!("{n}{}", UNITS[0])
    } else {
        format!("{value:.1}{}", UNITS[idx])
    }
}

fn truncate(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (i, ch) in text.chars().enumerate() {
        if i >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}
