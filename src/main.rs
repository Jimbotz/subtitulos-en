#![windows_subsystem = "windows"]
//! Subtítulos EN: overlay que transcribe en tiempo real el audio en inglés que suena en el PC.

mod asr;
mod audio;
mod spm;
mod translate;

use asr::{Cmd, Event, Shared};
use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontFamily, FontId, Rect, RichText, Sense, Stroke, Vec2,
    ViewportCommand,
};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::Instant;

const ACCENT: Color32 = Color32::from_rgb(88, 160, 255);
const TEXT_DIM: Color32 = Color32::from_gray(150);
/// Alto mínimo de la ventana mientras el panel de ajustes está abierto.
const SETTINGS_H: f32 = 680.0;

/// Glifos de Segoe Fluent Icons / Segoe MDL2 Assets (mismos códigos en ambas).
mod icon {
    pub const PLAY: &str = "\u{E768}";
    pub const PAUSE: &str = "\u{E769}";
    pub const COPY: &str = "\u{E8C8}";
    pub const DELETE: &str = "\u{E74D}";
    pub const FOLDER: &str = "\u{E8B7}";
    pub const SETTINGS: &str = "\u{E713}";
    pub const CLOSE: &str = "\u{E8BB}";
    pub const CHECK: &str = "\u{E73E}";
    pub const MIC: &str = "\u{E720}";
    pub const SPEED: &str = "\u{EC4A}";
    pub const COLOR: &str = "\u{E790}";
    pub const GLOBE: &str = "\u{E774}";
}

fn icons() -> FontFamily {
    FontFamily::Name("icons".into())
}
fn bold() -> FontFamily {
    FontFamily::Name("bold".into())
}

#[derive(serde::Serialize, serde::Deserialize, Clone)]
#[serde(default)]
struct Settings {
    model: String,
    opacity: f32,
    font_size: f32,
    sensitivity: f32, // umbral RMS
    live_preview: bool,
    threads: u32,
    translate: bool,
    /// 0 = EN, 1 = EN+ES, 2 = ES
    view: u8,
}

impl Default for Settings {
    fn default() -> Self {
        let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4) as u32;
        Self {
            model: "small".into(),
            opacity: 0.72,
            font_size: 20.0,
            sensitivity: 0.006,
            live_preview: true,
            threads: (cores / 3).clamp(2, 4),
            translate: false,
            view: 1,
        }
    }
}

const ES_COLOR: Color32 = Color32::from_rgb(255, 214, 110);
const VIEW_LABELS: [&str; 3] = ["EN", "EN+ES", "ES"];

struct Line {
    id: u64,
    time: String,
    text: String,
    es: Option<String>,
    selected: bool,
}

impl Line {
    /// Lo que se muestra y se copia según el modo EN / EN+ES / ES.
    fn shown(&self, view: u8) -> String {
        match (view, &self.es) {
            (2, Some(es)) => es.clone(),
            (1, Some(es)) => format!("{}\n{es}", self.text),
            _ => self.text.clone(),
        }
    }
}

struct App {
    lines: Vec<Line>,
    next_id: u64,
    partial: String,
    status: String,
    /// estado del traductor (descarga/carga); se muestra encima del de reconocimiento
    tr_status: Option<String>,
    tr: Sender<(u64, String)>,
    rx: Receiver<Event>,
    cmd: Sender<Cmd>,
    shared: Arc<Shared>,
    s: Settings,
    show_settings: bool,
    /// tamaño de la ventana antes de abrir ajustes, para regresar a él al cerrarlos
    size_before: Option<Vec2>,
    toast: Option<(String, Instant)>,
    history_dir: PathBuf,
    _stream: Option<cpal::Stream>,
}

fn base_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Segoe UI para la interfaz, Segoe UI Bold para los subtítulos y Segoe Fluent Icons para los
/// íconos, leídas de C:\Windows\Fonts (no se empaquetan). Si falta alguna, quedan las de egui.
fn setup_fonts(ctx: &egui::Context) {
    let dir = PathBuf::from(std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".into())).join("Fonts");
    let mut fonts = egui::FontDefinitions::default();
    let mut load = |name: &str, files: &[&str]| -> bool {
        for f in files {
            if let Ok(bytes) = std::fs::read(dir.join(f)) {
                fonts.font_data.insert(name.into(), Arc::new(egui::FontData::from_owned(bytes)));
                return true;
            }
        }
        false
    };
    let has_ui = load("segoe", &["segoeui.ttf"]);
    let has_bold = load("segoe-bold", &["segoeuib.ttf", "seguisb.ttf"]);
    let has_icons = load("icons", &["SegoeIcons.ttf", "segmdl2.ttf"]);

    let defaults = fonts.families.get(&FontFamily::Proportional).cloned().unwrap_or_default();
    let mut prop = defaults.clone();
    if has_ui {
        prop.insert(0, "segoe".into());
    }
    let mut bold_fam = defaults.clone();
    if has_bold {
        bold_fam.insert(0, "segoe-bold".into());
    }
    let mut icon_fam = defaults;
    if has_icons {
        prop.push("icons".into());
        bold_fam.push("icons".into());
        icon_fam.insert(0, "icons".into());
    }
    fonts.families.insert(FontFamily::Proportional, prop);
    fonts.families.insert(bold(), bold_fam);
    fonts.families.insert(icons(), icon_fam);
    ctx.set_fonts(fonts);
}

fn setup_style(ctx: &egui::Context) {
    let mut style = (*ctx.global_style()).clone();
    style.visuals = egui::Visuals::dark();
    let v = &mut style.visuals;
    v.window_fill = Color32::TRANSPARENT;
    v.panel_fill = Color32::TRANSPARENT;
    v.selection.bg_fill = ACCENT;
    v.selection.stroke = Stroke::new(1.0, Color32::WHITE);
    v.slider_trailing_fill = true;
    v.extreme_bg_color = Color32::from_rgb(20, 22, 28);
    let r = CornerRadius::same(6);
    for (w, fill) in [
        (&mut v.widgets.noninteractive, Color32::from_rgb(34, 36, 44)),
        (&mut v.widgets.inactive, Color32::from_rgb(46, 49, 60)),
        (&mut v.widgets.hovered, Color32::from_rgb(60, 64, 78)),
        (&mut v.widgets.active, Color32::from_rgb(70, 76, 94)),
        (&mut v.widgets.open, Color32::from_rgb(46, 49, 60)),
    ] {
        w.corner_radius = r;
        w.bg_fill = fill;
        w.weak_bg_fill = fill;
    }
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, Color32::from_white_alpha(14));
    style.spacing.slider_width = 150.0;
    style.spacing.item_spacing = egui::vec2(8.0, 6.0);
    style.spacing.interact_size.y = 22.0;
    use egui::TextStyle as T;
    style.text_styles.insert(T::Body, FontId::proportional(13.5));
    style.text_styles.insert(T::Button, FontId::proportional(13.5));
    style.text_styles.insert(T::Small, FontId::proportional(11.5));
    ctx.set_global_style(style);
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        setup_fonts(&cc.egui_ctx);
        setup_style(&cc.egui_ctx);

        let s: Settings = cc
            .storage
            .and_then(|st| eframe::get_value(st, "settings"))
            .unwrap_or_default();

        let shared = Arc::new(Shared {
            paused: AtomicBool::new(false),
            live_preview: AtomicBool::new(s.live_preview),
            threshold: AtomicU32::new((s.sensitivity * 10000.0) as u32),
            threads: AtomicU32::new(s.threads),
        });

        let (audio_tx, audio_rx) = channel();
        let (ev_tx, ev_rx) = channel();
        let (cmd_tx, cmd_rx) = channel();

        let (stream, status) = match audio::start_loopback(audio_tx) {
            Ok((st, name)) => (Some(st), format!("Audio: {name}")),
            Err(e) => (None, e),
        };

        let (tr_tx, tr_rx) = channel();
        let ctx = cc.egui_ctx.clone();
        translate::spawn(base_dir().join("modelos"), tr_rx, ev_tx.clone(), move || ctx.request_repaint());

        let ctx = cc.egui_ctx.clone();
        asr::spawn(
            base_dir().join("modelos"),
            asr::model_by_id(&s.model),
            audio_rx,
            cmd_rx,
            ev_tx,
            shared.clone(),
            move || ctx.request_repaint(),
        );

        Self {
            lines: Vec::new(),
            next_id: 0,
            partial: String::new(),
            status,
            tr_status: None,
            tr: tr_tx,
            rx: ev_rx,
            cmd: cmd_tx,
            shared,
            s,
            show_settings: false,
            size_before: None,
            toast: None,
            history_dir: base_dir().join("historial"),
            _stream: stream,
        }
    }

    fn save_history(&self, entry: &str) {
        let _ = std::fs::create_dir_all(&self.history_dir);
        let file = self
            .history_dir
            .join(format!("{}.txt", chrono::Local::now().format("%Y-%m-%d")));
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(file) {
            let _ = writeln!(f, "{entry}");
        }
    }

    /// Modo efectivo: sin traducción activada siempre es EN.
    fn view(&self) -> u8 {
        if self.s.translate { self.s.view } else { 0 }
    }

    /// Manda a traducir las últimas líneas que aún no tienen español (al activar la traducción).
    fn queue_recent(&self) {
        for l in self.lines.iter().rev().take(20).filter(|l| l.es.is_none()).collect::<Vec<_>>().into_iter().rev() {
            let _ = self.tr.send((l.id, l.text.clone()));
        }
    }

    fn copy(&mut self, ctx: &egui::Context) {
        let any = self.lines.iter().any(|l| l.selected);
        let view = self.view();
        let text: Vec<String> = self
            .lines
            .iter()
            .filter(|l| !any || l.selected)
            .map(|l| l.shown(view))
            .collect();
        if text.is_empty() {
            return;
        }
        let n = text.len();
        ctx.copy_text(text.join("\n"));
        for l in &mut self.lines {
            l.selected = false;
        }
        self.toast(format!("{n} línea(s) copiadas"));
    }

    fn toast(&mut self, msg: String) {
        self.toast = Some((format!("{}  {msg}", icon::CHECK), Instant::now()));
    }

    fn open_history(&self) {
        let _ = std::fs::create_dir_all(&self.history_dir);
        let _ = std::process::Command::new("explorer.exe").arg(&self.history_dir).spawn();
    }

    /// Abre/cierra ajustes; la ventana crece mientras están abiertos y luego regresa a su tamaño.
    fn toggle_settings(&mut self, ctx: &egui::Context) {
        self.show_settings = !self.show_settings;
        let Some(size) = ctx.input(|i| i.viewport().inner_rect).map(|r| r.size()) else { return };
        if self.show_settings {
            self.size_before = Some(size);
            if size.y < SETTINGS_H || size.x < 480.0 {
                ctx.send_viewport_cmd(ViewportCommand::InnerSize(egui::vec2(size.x.max(480.0), size.y.max(SETTINGS_H))));
            }
        } else if let Some(prev) = self.size_before.take() {
            ctx.send_viewport_cmd(ViewportCommand::InnerSize(prev));
        }
    }
}

/// Botón de ícono cuadrado, sin marco hasta pasar el mouse.
fn icon_button(ui: &mut egui::Ui, glyph: &str, tip: &str, active: bool, danger: bool) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(28.0, 24.0), Sense::click());
    let hover = resp.hovered();
    let fill = if hover && danger {
        Color32::from_rgb(196, 43, 28)
    } else if resp.is_pointer_button_down_on() {
        Color32::from_white_alpha(40)
    } else if hover {
        Color32::from_white_alpha(26)
    } else if active {
        ACCENT.gamma_multiply(0.35)
    } else {
        Color32::TRANSPARENT
    };
    ui.painter().rect_filled(rect, 6, fill);
    let color = if hover || active { Color32::WHITE } else { Color32::from_gray(200) };
    ui.painter().text(rect.center(), Align2::CENTER_CENTER, glyph, FontId::new(13.0, icons()), color);
    resp.on_hover_text(tip)
}

/// Una línea de subtítulo: letra gruesa con contorno y sombra para leerse sobre cualquier juego.
/// `sub` es la traducción, más chica y en amarillo, debajo del inglés.
fn subtitle(ui: &mut egui::Ui, text: &str, sub: Option<&str>, size: f32, color: Color32, bg: Color32) -> egui::Response {
    let width = ui.available_width();
    let galley = ui.painter().layout(text.to_owned(), FontId::new(size, bold()), color, width - 12.0);
    let sub = sub.map(|s| ui.painter().layout(s.to_owned(), FontId::new(size * 0.82, bold()), ES_COLOR, width - 12.0));
    let sub_h = sub.as_ref().map_or(0.0, |g| g.size().y + 1.0);
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(width, galley.size().y + sub_h + 6.0), Sense::click());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let bg = if resp.hovered() && bg == Color32::TRANSPARENT { Color32::from_white_alpha(14) } else { bg };
        p.rect_filled(rect, 6, bg);
        let pos = rect.min + egui::vec2(6.0, 3.0);
        let below = pos + egui::vec2(0.0, galley.size().y + 1.0);
        outlined(p, pos, galley, color);
        if let Some(g) = sub {
            outlined(p, below, g, ES_COLOR);
        }
    }
    resp
}

fn outlined(p: &egui::Painter, pos: egui::Pos2, galley: Arc<egui::Galley>, color: Color32) {
    p.galley_with_override_text_color(pos + egui::vec2(1.5, 2.0), galley.clone(), Color32::from_black_alpha(110));
    let edge = Color32::from_black_alpha(200);
    for d in [egui::vec2(-1.0, 0.0), egui::vec2(1.0, 0.0), egui::vec2(0.0, -1.0), egui::vec2(0.0, 1.0)] {
        p.galley_with_override_text_color(pos + d, galley.clone(), edge);
    }
    p.galley(pos, galley, color);
}

/// Botón con texto corto (EN / EN+ES / ES) del mismo alto que los íconos.
fn pill_button(ui: &mut egui::Ui, label: &str, tip: &str) -> egui::Response {
    let galley = ui.painter().layout_no_wrap(label.to_owned(), FontId::new(11.5, bold()), Color32::WHITE);
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(galley.size().x + 16.0, 24.0), Sense::click());
    let fill = if resp.hovered() { ACCENT.gamma_multiply(0.6) } else { ACCENT.gamma_multiply(0.35) };
    ui.painter().rect_filled(rect.shrink2(egui::vec2(0.0, 2.0)), 10, fill);
    ui.painter().galley(rect.center() - galley.size() / 2.0, galley, Color32::WHITE);
    resp.on_hover_text(tip)
}

/// Interruptor tipo Windows 11.
fn toggle(ui: &mut egui::Ui, on: &mut bool) -> egui::Response {
    let (rect, mut resp) = ui.allocate_exact_size(egui::vec2(38.0, 20.0), Sense::click());
    if resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    let t = ui.ctx().animate_bool(resp.id, *on);
    let off = Color32::from_rgb(70, 74, 88);
    let fill = Color32::from_rgb(
        (off.r() as f32 + (ACCENT.r() as f32 - off.r() as f32) * t) as u8,
        (off.g() as f32 + (ACCENT.g() as f32 - off.g() as f32) * t) as u8,
        (off.b() as f32 + (ACCENT.b() as f32 - off.b() as f32) * t) as u8,
    );
    let p = ui.painter();
    p.rect_filled(rect, 10, fill);
    let x = egui::lerp(rect.left() + 10.0..=rect.right() - 10.0, t);
    p.circle_filled(egui::pos2(x, rect.center().y), 7.0, Color32::WHITE);
    resp
}

fn section(ui: &mut egui::Ui, glyph: &str, title: &str) {
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.label(RichText::new(glyph).family(icons()).size(14.0).color(ACCENT));
        ui.label(RichText::new(title).family(bold()).size(14.0).color(Color32::WHITE));
    });
    ui.add_space(2.0);
}

/// Fila de ajuste: título y descripción a la izquierda, control a la derecha.
fn row(ui: &mut egui::Ui, title: &str, desc: &str, control: impl FnOnce(&mut egui::Ui) -> egui::Response) -> egui::Response {
    let mut out = None;
    ui.horizontal(|ui| {
        ui.allocate_ui_with_layout(
            egui::vec2(250.0, 34.0),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                ui.label(RichText::new(title).color(Color32::from_gray(235)));
                ui.label(RichText::new(desc).small().color(TEXT_DIM));
            },
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            out = Some(control(ui));
        });
    });
    out.expect("el control siempre se dibuja")
}

impl eframe::App for App {
    fn clear_color(&self, _v: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0]
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(storage, "settings", &self.s);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                Event::Status(s) => self.status = s,
                Event::TrStatus(s) => self.tr_status = s,
                Event::Partial(p) => self.partial = p,
                Event::Translated(id, es) => {
                    if let Some(l) = self.lines.iter_mut().rev().find(|l| l.id == id) {
                        let entry = format!("[{}] ES: {es}", l.time);
                        l.es = Some(es);
                        self.save_history(&entry);
                    }
                }
                Event::Final(t) => {
                    let line = Line {
                        id: self.next_id,
                        time: chrono::Local::now().format("%H:%M:%S").to_string(),
                        text: t,
                        es: None,
                        selected: false,
                    };
                    self.next_id += 1;
                    self.save_history(&format!("[{}] {}", line.time, line.text));
                    if self.s.translate {
                        let _ = self.tr.send((line.id, line.text.clone()));
                    }
                    self.lines.push(line);
                    if self.lines.len() > 500 {
                        self.lines.remove(0);
                    }
                }
            }
        }

        let alpha = (self.s.opacity * 255.0) as u8;
        let bg = Color32::from_rgba_unmultiplied(14, 15, 20, alpha);
        let fs = self.s.font_size;

        egui::Frame::NONE
            .fill(bg)
            .corner_radius(10)
            .inner_margin(egui::Margin::symmetric(10, 6))
            .show(ui, |ui| {
                ui.set_min_size(ui.available_size());

                // ── barra superior (arrastrar para mover) ──
                // La zona de arrastre se registra ANTES que los botones: en egui gana el último
                // widget registrado, así los botones quedan encima y reciben sus clics.
                let header_rect = Rect::from_min_size(ui.cursor().min, egui::vec2(ui.available_width(), 24.0));
                let drag = ui.interact(header_rect, ui.scope_id().with("drag"), Sense::drag());
                if drag.drag_started() {
                    ctx.send_viewport_cmd(ViewportCommand::StartDrag);
                }
                ui.horizontal(|ui| {
                    let paused = self.shared.paused.load(Ordering::Relaxed);
                    let busy = self.tr_status.is_some() || self.status.starts_with("Cargando") || self.status.starts_with("Descargando");
                    let dot = if paused {
                        Color32::GRAY
                    } else if busy {
                        Color32::from_rgb(240, 180, 60)
                    } else {
                        Color32::from_rgb(80, 220, 120)
                    };
                    let (r, _) = ui.allocate_exact_size(egui::vec2(10.0, 24.0), Sense::hover());
                    ui.painter().circle_filled(r.center(), 4.5, dot);
                    let status = if paused { "En pausa" } else { self.tr_status.as_deref().unwrap_or(&self.status) };
                    ui.label(RichText::new(status).small().color(Color32::from_gray(175)));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 2.0;
                        if icon_button(ui, icon::CLOSE, "Cerrar", false, true).clicked() {
                            ctx.send_viewport_cmd(ViewportCommand::Close);
                        }
                        if icon_button(ui, icon::SETTINGS, "Ajustes", self.show_settings, false).clicked() {
                            self.toggle_settings(&ctx);
                        }
                        if icon_button(ui, icon::FOLDER, "Abrir historial guardado", false, false).clicked() {
                            self.open_history();
                        }
                        if icon_button(ui, icon::DELETE, "Limpiar pantalla (el historial se conserva)", false, false).clicked() {
                            self.lines.clear();
                            self.partial.clear();
                        }
                        let n = self.lines.iter().filter(|l| l.selected).count();
                        let tip = if n > 0 {
                            format!("Copiar {n} línea(s) seleccionada(s)")
                        } else {
                            "Copiar todo (o selecciona líneas con clic)".into()
                        };
                        let r = icon_button(ui, icon::COPY, &tip, n > 0, false);
                        if n > 0 {
                            let c = r.rect.right_top() + egui::vec2(-5.0, 5.0);
                            ui.painter().circle_filled(c, 7.0, ACCENT);
                            ui.painter().text(c, Align2::CENTER_CENTER, n.to_string(), FontId::proportional(10.0), Color32::WHITE);
                        }
                        if r.clicked() {
                            self.copy(&ctx);
                        }
                        let (g, tip) = if paused { (icon::PLAY, "Reanudar") } else { (icon::PAUSE, "Pausar") };
                        if icon_button(ui, g, tip, paused, false).clicked() {
                            self.shared.paused.store(!paused, Ordering::Relaxed);
                        }
                        if self.s.translate {
                            let label = VIEW_LABELS[self.s.view as usize % 3];
                            if pill_button(ui, label, "Mostrar: inglés / inglés + español / español").clicked() {
                                self.s.view = (self.s.view + 1) % 3;
                            }
                        }
                    });
                });

                if self.show_settings {
                    let max_h = (ui.available_height() - 50.0).max(120.0);
                    egui::ScrollArea::vertical()
                        .id_salt("ajustes")
                        .max_height(max_h)
                        .show(ui, |ui| self.settings_ui(ui));
                }
                ui.add_space(2.0);

                // ── texto transcrito ──
                let avail = ui.available_height() - 4.0;
                egui::ScrollArea::vertical()
                    .stick_to_bottom(true)
                    .auto_shrink([false, false])
                    .max_height(avail.max(20.0))
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        let mut copy_one = None;
                        let view = self.view();
                        for (i, line) in self.lines.iter_mut().enumerate() {
                            let fill = if line.selected { ACCENT.gamma_multiply(0.45) } else { Color32::TRANSPARENT };
                            let r = match (view, line.es.as_deref()) {
                                (1, es) => subtitle(ui, &line.text, es, fs, Color32::WHITE, fill),
                                (2, Some(es)) => subtitle(ui, es, None, fs, Color32::WHITE, fill),
                                // ES sin traducción todavía: el inglés atenuado mientras llega
                                (2, None) => subtitle(ui, &line.text, None, fs, Color32::from_gray(150), fill),
                                _ => subtitle(ui, &line.text, None, fs, Color32::WHITE, fill),
                            };
                            if r.double_clicked() {
                                copy_one = Some(i);
                            } else if r.clicked() {
                                line.selected = !line.selected;
                            }
                            r.on_hover_text(format!("{}  ·  clic: seleccionar · doble clic: copiar", line.time));
                        }
                        if let Some(i) = copy_one {
                            ctx.copy_text(self.lines[i].shown(view));
                            self.lines[i].selected = false;
                            self.toast("Línea copiada".into());
                        }
                        if !self.partial.is_empty() {
                            subtitle(ui, &self.partial, None, fs, Color32::from_gray(165), Color32::TRANSPARENT);
                        }
                        if self.lines.is_empty() && self.partial.is_empty() {
                            ui.label(RichText::new("Esperando audio en inglés…").size(fs * 0.75).color(Color32::from_gray(120)));
                        }
                    });
            });

        // ── aviso de copiado ──
        if let Some((msg, t)) = &self.toast {
            let age = t.elapsed().as_secs_f32();
            if age < 1.6 {
                let rect = ctx.content_rect();
                let font = FontId::proportional(13.0);
                let galley = ui.painter().layout_no_wrap(msg.clone(), font, Color32::WHITE);
                let pill = Rect::from_center_size(
                    rect.center_bottom() - egui::vec2(0.0, 22.0),
                    galley.size() + egui::vec2(24.0, 10.0),
                );
                ui.painter().rect_filled(pill, 12, Color32::from_rgb(34, 120, 70));
                ui.painter().galley(pill.min + egui::vec2(12.0, 5.0), galley, Color32::WHITE);
                ctx.request_repaint_after(std::time::Duration::from_millis(200));
            } else {
                self.toast = None;
            }
        }

        // ── esquina para redimensionar ──
        let rect = ctx.content_rect();
        let grip = Rect::from_min_max(rect.max - egui::vec2(16.0, 16.0), rect.max);
        let g = ui.interact(grip, ui.scope_id().with("grip"), Sense::drag());
        for k in 0..3 {
            let o = 4.0 + k as f32 * 4.0;
            ui.painter().line_segment(
                [grip.max - egui::vec2(o, 2.0), grip.max - egui::vec2(2.0, o)],
                Stroke::new(1.0, Color32::from_gray(110)),
            );
        }
        if g.hovered() {
            ctx.set_cursor_icon(egui::CursorIcon::ResizeNwSe);
        }
        if g.drag_started() {
            ctx.send_viewport_cmd(ViewportCommand::BeginResize(egui::ResizeDirection::SouthEast));
        }
    }
}

impl App {
    fn settings_ui(&mut self, ui: &mut egui::Ui) {
        egui::Frame::NONE
            .fill(Color32::from_rgba_unmultiplied(26, 28, 36, 240))
            .stroke(Stroke::new(1.0, Color32::from_white_alpha(16)))
            .corner_radius(10)
            .inner_margin(egui::Margin::symmetric(14, 10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());

                section(ui, icon::MIC, "Reconocimiento");
                let cur = asr::model_by_id(&self.s.model);
                row(ui, "Modelo", "Más grande = más preciso y más CPU", |ui| {
                    egui::ComboBox::from_id_salt("model")
                        .selected_text(format!("{} · {} MB", cur.label, cur.size_mb))
                        .width(230.0)
                        .show_ui(ui, |ui| {
                            for m in asr::MODELS {
                                let text = format!("{} · {} MB", m.label, m.size_mb);
                                if ui.selectable_label(m.id == cur.id, text).clicked() && m.id != cur.id {
                                    self.s.model = m.id.into();
                                    let _ = self.cmd.send(Cmd::LoadModel(m));
                                }
                            }
                        })
                        .response
                });
                if row(ui, "Vista previa", "Texto en gris mientras hablan (más CPU)", |ui| {
                    toggle(ui, &mut self.s.live_preview)
                })
                .changed()
                {
                    self.shared.live_preview.store(self.s.live_preview, Ordering::Relaxed);
                }
                if row(ui, "Sensibilidad", "Súbela si el juego tiene mucha música", |ui| {
                    ui.add(egui::Slider::new(&mut self.s.sensitivity, 0.001..=0.05).logarithmic(true).fixed_decimals(3))
                })
                .changed()
                {
                    self.shared.threshold.store((self.s.sensitivity * 10000.0) as u32, Ordering::Relaxed);
                }

                ui.add_space(4.0);
                section(ui, icon::GLOBE, "Traducción");
                if row(ui, "Traducir al español", "Local en tu CPU · Opus-MT (113 MB)", |ui| {
                    toggle(ui, &mut self.s.translate)
                })
                .changed()
                {
                    if self.s.translate {
                        self.queue_recent();
                    } else {
                        // línea vacía = soltar el modelo y devolver sus ~200 MB
                        let _ = self.tr.send((0, String::new()));
                    }
                }
                ui.add_enabled_ui(self.s.translate, |ui| {
                    row(ui, "Mostrar", "También con el botón de la barra", |ui| {
                        let mut r = ui.selectable_value(&mut self.s.view, 2, "ES");
                        r |= ui.selectable_value(&mut self.s.view, 1, "EN+ES");
                        r |= ui.selectable_value(&mut self.s.view, 0, "EN");
                        r
                    });
                });

                ui.add_space(4.0);
                section(ui, icon::SPEED, "Rendimiento");
                if row(ui, "Hilos de CPU", "3–4 va bien mientras juegas", |ui| {
                    ui.add(egui::Slider::new(&mut self.s.threads, 1..=8))
                })
                .changed()
                {
                    self.shared.threads.store(self.s.threads, Ordering::Relaxed);
                }

                ui.add_space(4.0);
                section(ui, icon::COLOR, "Apariencia");
                row(ui, "Opacidad del fondo", "0 = transparente", |ui| {
                    ui.add(egui::Slider::new(&mut self.s.opacity, 0.0..=1.0).fixed_decimals(2))
                });
                row(ui, "Tamaño de letra", "Subtítulos en negrita con contorno", |ui| {
                    ui.add(egui::Slider::new(&mut self.s.font_size, 12.0..=40.0).fixed_decimals(0))
                });
            });
    }
}

/// Prioridad "debajo de lo normal" para todo el proceso: los hilos que whisper crea en cada
/// inferencia la heredan, así el juego siempre tiene preferencia en el CPU.
#[cfg(windows)]
fn lower_priority() {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> isize;
        fn SetPriorityClass(process: isize, class: u32) -> i32;
    }
    const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
    // SAFETY: llamadas de Win32 sin punteros; el pseudo-handle del proceso actual siempre es válido.
    unsafe {
        SetPriorityClass(GetCurrentProcess(), BELOW_NORMAL_PRIORITY_CLASS);
    }
}

fn main() -> eframe::Result {
    #[cfg(windows)]
    lower_priority();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Subtítulos EN")
            .with_inner_size([600.0, 230.0])
            .with_min_inner_size([300.0, 110.0])
            .with_decorations(false)
            .with_transparent(true)
            .with_always_on_top()
            .with_resizable(true),
        ..Default::default()
    };
    eframe::run_native("SubtitulosEN", options, Box::new(|cc| Ok(Box::new(App::new(cc)))))
}
