pub mod panels;
pub mod theme;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, unbounded};
use egui::{
    Align, Color32, CornerRadius, FontId, Frame, Key, Layout, Margin, Modifiers, Order, Pos2, Rect,
    ResizeDirection, RichText, Sense, Stroke, StrokeKind, TextureHandle, TextureOptions, Ui, Vec2,
    ViewportCommand,
};

use crate::audio::AudioPlayer;
use crate::ocr;
use crate::recorder::{ScreenRecorder, default_recordings_dir};
use crate::state::{
    BackendChannels, BackendCommand, BackendEvent, ConnectionTransport, DiscoveredDevice,
    DisplaySettings, FrameStore, OcrResult, RecordMicMode, Rotation, VideoFrame,
};
use crate::ui::panels::{ActiveDrawer, draw_display_drawer, draw_ocr_drawer};
use crate::ui::theme::{
    MacPalette, UiIcon, icon_tile_button, install_system_fonts, paint_card_surface,
    paint_gradient_rounded_rect, paint_icon, section_card, segment_button, semibold,
    semibold_family, tokens,
};
use crate::vcam::VirtualCamBridge;
use crate::window_fx;

pub struct ScreenXApp {
    frames: Arc<FrameStore>,
    audio: Arc<AudioPlayer>,
    backend: BackendChannels,
    settings: DisplaySettings,
    airplay_name_draft: String,

    // Connection & Auto-Driver state
    devices: Vec<DiscoveredDevice>,
    connected_name: Option<String>,
    connected_transport: Option<ConnectionTransport>,
    connecting_udid: Option<String>,
    active_udid: Option<String>,
    blocked_auto_udid: Option<String>,
    auto_connect_usb: bool,
    driver_installing: Option<String>,
    airplay_info: Option<(String, String, u16)>,
    status_line: String,

    // Native Recording & Virtual Camera
    recorder: Option<ScreenRecorder>,
    rec_saving: bool,
    rec_done_rx: Receiver<(PathBuf, Duration)>,
    rec_done_tx: Sender<(PathBuf, Duration)>,
    last_recording_path: Option<PathBuf>,
    vcam: Option<VirtualCamBridge>,

    // Video GPU texture
    texture: Option<TextureHandle>,
    last_uploaded_seq: u64,

    // Window & Hover HUD state
    drawer: ActiveDrawer,
    effects_applied: bool,
    effects_dirty: bool,
    last_always_on_top: bool,
    is_maximized: bool,
    is_fullscreen: bool,
    last_pointer_pos: Pos2,
    last_pointer_move: Instant,
    toast: Option<(String, Instant)>,

    // OCR helper
    ocr_result: Option<OcrResult>,
    ocr_busy: bool,
    ocr_show_overlay: bool,
    ocr_rx: Receiver<Result<OcrResult, String>>,
    ocr_tx: Sender<Result<OcrResult, String>>,
}

impl ScreenXApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        frames: Arc<FrameStore>,
        audio: Arc<AudioPlayer>,
        backend: BackendChannels,
        settings: DisplaySettings,
    ) -> Self {
        install_system_fonts(&cc.egui_ctx);

        let egui_ctx = cc.egui_ctx.clone();
        frames.set_repaint_callback(move || {
            egui_ctx.request_repaint();
        });

        let (ocr_tx, ocr_rx) = unbounded();
        let (rec_done_tx, rec_done_rx) = unbounded();
        let airplay_name_draft = settings.airplay_name.clone();
        let last_always_on_top = settings.always_on_top;

        Self {
            frames,
            audio,
            backend,
            settings,
            airplay_name_draft,
            devices: Vec::new(),
            connected_name: None,
            connected_transport: None,
            connecting_udid: None,
            active_udid: None,
            blocked_auto_udid: None,
            auto_connect_usb: true,
            driver_installing: None,
            airplay_info: None,
            status_line: "Siap tersambung via USB Dock Connector Murni".to_string(),
            recorder: None,
            rec_saving: false,
            rec_done_rx,
            rec_done_tx,
            last_recording_path: None,
            vcam: None,
            texture: None,
            last_uploaded_seq: 0,
            drawer: ActiveDrawer::None,
            effects_applied: false,
            effects_dirty: true,
            last_always_on_top,
            is_maximized: false,
            is_fullscreen: false,
            last_pointer_pos: Pos2::ZERO,
            last_pointer_move: Instant::now(),
            toast: None,
            ocr_result: None,
            ocr_busy: false,
            ocr_show_overlay: true,
            ocr_rx,
            ocr_tx,
        }
    }

    fn connect_usb_device(&mut self, udid: String, name: &str) {
        self.connecting_udid = Some(udid.clone());
        self.active_udid = Some(udid.clone());
        self.status_line = format!("Menyambungkan ke {name}...");
        let _ = self.backend.cmd_tx.send(BackendCommand::ConnectUsb(udid));
    }

    fn disconnect_session(&mut self) {
        if self.recorder.is_some() {
            self.stop_recording();
        }
        if let Some(udid) = self
            .connecting_udid
            .take()
            .or_else(|| self.active_udid.take())
            .or_else(|| self.devices.first().map(|d| d.id.clone()))
        {
            self.blocked_auto_udid = Some(udid);
        }
        let _ = self.backend.cmd_tx.send(BackendCommand::Disconnect);
    }

    fn toggle_recording(&mut self) {
        if self.recorder.is_some() {
            self.stop_recording();
        } else if self.rec_saving {
            self.toast = Some((
                "Sedang menyimpan rekaman sebelumnya, tunggu sebentar...".to_string(),
                Instant::now(),
            ));
        } else {
            match ScreenRecorder::start(
                Arc::clone(&self.frames),
                Arc::clone(&self.audio),
                self.settings.record_mic_mode,
                self.settings.rotation,
            ) {
                Ok(rec) => {
                    let mic_info = rec.mic_label().to_string();
                    self.recorder = Some(rec);
                    self.toast = Some((
                        format!("Mulai merekam MP4 ({mic_info})"),
                        Instant::now(),
                    ));
                }
                Err(e) => {
                    self.toast = Some((format!("Gagal merekam: {e}"), Instant::now()));
                }
            }
        }
    }

    fn stop_recording(&mut self) {
        if let Some(rec) = self.recorder.take() {
            self.rec_saving = true;
            rec.stop_async(self.rec_done_tx.clone());
            self.toast = Some((
                "Menyimpan file rekaman MP4...".to_string(),
                Instant::now(),
            ));
        }
    }

    fn toggle_vcam(&mut self) {
        if self.vcam.take().is_some() {
            self.toast = Some((
                "Virtual Camera & Virtual Audio dimatikan".into(),
                Instant::now(),
            ));
        } else {
            match VirtualCamBridge::start(
                Arc::clone(&self.frames),
                Arc::clone(&self.audio),
                self.settings.rotation,
            ) {
                Ok(bridge) => {
                    self.vcam = Some(bridge);
                    self.toast = Some((
                        "VCam aktif: pilih 'ScreenX Virtual Camera' & 'ScreenX Virtual Audio' di OBS/Discord"
                            .into(),
                        Instant::now(),
                    ));
                }
                Err(e) => {
                    self.toast = Some((
                        format!("Gagal mengaktifkan Virtual Cam: {e}"),
                        Instant::now(),
                    ));
                }
            }
        }
    }

    fn apply_rotation(&mut self, rot: Rotation) {
        if self.settings.rotation != rot {
            self.settings.rotation = rot;
            self.last_uploaded_seq = 0;
            if let Some(ref vc) = self.vcam {
                vc.set_rotation(rot);
            }
            if let Some(ref rec) = self.recorder {
                rec.set_rotation(rot);
            }
        }
    }

    fn cycle_rotation(&mut self) {
        let next = self.settings.rotation.next();
        self.apply_rotation(next);
    }

    fn open_recordings_folder(&mut self) {
        let dir = default_recordings_dir();
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::process::Command::new("explorer.exe").arg(&dir).spawn();
    }

    fn toggle_fullscreen(&mut self, ctx: &egui::Context) {
        self.is_fullscreen = !self.is_fullscreen;
        ctx.send_viewport_cmd(ViewportCommand::Fullscreen(self.is_fullscreen));
        self.last_pointer_move = Instant::now();
    }

    fn poll_backend_events(&mut self) {
        while let Ok(ev) = self.backend.event_rx.try_recv() {
            match ev {
                BackendEvent::DevicesUpdated(devs) => {
                    if let Some(ref blocked) = self.blocked_auto_udid {
                        if !devs.iter().any(|d| &d.id == blocked) {
                            self.blocked_auto_udid = None;
                        }
                    }
                    self.devices = devs;

                    // Seamless Auto-Connect into Full Screen Stage when a ready USB device is plugged in!
                    if self.auto_connect_usb
                        && self.connected_name.is_none()
                        && self.connecting_udid.is_none()
                        && self.driver_installing.is_none()
                    {
                        if let Some(ready) = self
                            .devices
                            .iter()
                            .find(|d| !d.needs_driver_install)
                            .cloned()
                        {
                            if self.blocked_auto_udid.as_deref() != Some(ready.id.as_str()) {
                                self.connect_usb_device(ready.id, &ready.name);
                            }
                        }
                    }
                }
                BackendEvent::StatusMessage(msg) => {
                    self.status_line = msg;
                }
                BackendEvent::ErrorMessage(err) => {
                    if let Some(udid) = self
                        .connecting_udid
                        .take()
                        .or_else(|| self.active_udid.take())
                        .or_else(|| self.devices.first().map(|d| d.id.clone()))
                    {
                        self.blocked_auto_udid = Some(udid);
                    }
                    let short = sanitize_toast_message(&err);
                    self.status_line = short.clone();
                    self.toast = Some((short, Instant::now()));
                }
                BackendEvent::DriverInstalling { device_name } => {
                    self.driver_installing = Some(device_name.clone());
                    self.status_line = format!("Menginstal driver {device_name} tanpa restart...");
                }
                BackendEvent::DriverInstallFinished { ok, message } => {
                    self.driver_installing = None;
                    let short = sanitize_toast_message(&message);
                    self.status_line = short.clone();
                    if ok {
                        self.blocked_auto_udid = None;
                    }
                    self.toast = Some((short, Instant::now()));
                }
                BackendEvent::Connected {
                    device_name,
                    transport,
                } => {
                    self.connected_name = Some(device_name.clone());
                    self.connected_transport = Some(transport);
                    self.connecting_udid = None;
                    self.driver_installing = None;
                    self.drawer = ActiveDrawer::None;
                    self.last_pointer_move = Instant::now();
                    self.status_line = format!("Menyiapkan layar dari {device_name}...");
                }
                BackendEvent::Disconnected => {
                    if self.recorder.is_some() {
                        self.stop_recording();
                    }
                    self.connected_name = None;
                    self.connected_transport = None;
                    self.connecting_udid = None;
                    self.active_udid = None;
                    self.texture = None;
                    self.last_uploaded_seq = 0;
                    self.ocr_result = None;
                    self.drawer = ActiveDrawer::None;
                    self.apply_rotation(Rotation::Deg0);
                    if self.is_fullscreen {
                        self.is_fullscreen = false;
                    }
                    self.status_line = "Terputus — colok kabel USB untuk menyambung ulang".to_string();
                    window_fx::trim_working_set();
                }
                BackendEvent::AirPlayReady {
                    service_name,
                    local_ip,
                    port,
                } => {
                    self.airplay_info = Some((service_name, local_ip, port));
                }
            }
        }

        while let Ok(res) = self.ocr_rx.try_recv() {
            self.ocr_busy = false;
            match res {
                Ok(ocr_res) => {
                    let count = ocr_res.lines.len();
                    self.ocr_result = Some(ocr_res);
                    self.ocr_show_overlay = true;
                    self.toast = Some((format!("OCR menemukan {count} baris teks"), Instant::now()));
                }
                Err(e) => {
                    self.toast = Some((format!("OCR gagal: {e}"), Instant::now()));
                }
            }
        }

        while let Ok((path, dur)) = self.rec_done_rx.try_recv() {
            self.rec_saving = false;
            let file_name = path
                .file_name()
                .map(|f| f.to_string_lossy().to_string())
                .unwrap_or_else(|| path.display().to_string());
            self.last_recording_path = Some(path);
            self.toast = Some((
                format!(
                    "Rekaman tersimpan ({:.0} dtk): {} di Videos\\ScreenX",
                    dur.as_secs_f32(),
                    file_name
                ),
                Instant::now(),
            ));
        }

        if let Some(auto_rot) = self.frames.take_pending_auto_rotation() {
            self.apply_rotation(auto_rot);
        }
    }

    fn trigger_ocr(&mut self) {
        if self.ocr_busy {
            return;
        }
        let Some(frame) = self.frames.latest() else {
            self.toast = Some((
                "Sambungkan layar perangkat terlebih dahulu untuk memindai teks".to_string(),
                Instant::now(),
            ));
            return;
        };
        self.ocr_busy = true;
        self.drawer = ActiveDrawer::Ocr;
        let tx = self.ocr_tx.clone();
        std::thread::Builder::new()
            .name("winrt-ocr".into())
            .spawn(move || {
                let res = ocr::recognize_frame(&frame).map_err(|e| e.to_string());
                let _ = tx.send(res);
            })
            .ok();
    }

    fn upload_latest_frame(&mut self, ctx: &egui::Context) -> Option<(Vec2, Arc<VideoFrame>)> {
        const LOW_LATENCY_TEX_OPTS: TextureOptions = TextureOptions {
            magnification: egui::TextureFilter::Linear,
            minification: egui::TextureFilter::Linear,
            wrap_mode: egui::TextureWrapMode::ClampToEdge,
            mipmap_mode: None,
        };

        let frame = self.frames.latest()?;
        if frame.seq != self.last_uploaded_seq || self.texture.is_none() {
            let img_data = egui::ImageData::Color(Arc::clone(&frame.image));
            if let Some(tex) = self.texture.as_mut() {
                tex.set(img_data, LOW_LATENCY_TEX_OPTS);
            } else {
                self.texture = Some(ctx.load_texture(
                    "ios-mirror-frame",
                    img_data,
                    LOW_LATENCY_TEX_OPTS,
                ));
            }
            self.last_uploaded_seq = frame.seq;
        }
        let raw_size = self
            .texture
            .as_ref()
            .map(|t| t.resolution_vec2())
            .unwrap_or(Vec2::new(frame.width as f32, frame.height as f32));
        let display_size = match self.settings.rotation {
            Rotation::Deg0 | Rotation::Deg180 => raw_size,
            Rotation::Deg90 | Rotation::Deg270 => Vec2::new(raw_size.y, raw_size.x),
        };
        Some((display_size, frame))
    }

    fn handle_shortcuts_and_pointer(&mut self, ctx: &egui::Context) {
        if let Some(pos) = ctx.input(|i| i.pointer.hover_pos()) {
            if pos.distance(self.last_pointer_pos) > 2.0 {
                self.last_pointer_pos = pos;
                self.last_pointer_move = Instant::now();
            }
        }

        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::F11)) {
            self.toggle_fullscreen(ctx);
        }
        if self.drawer != ActiveDrawer::None
            && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape))
        {
            self.drawer = ActiveDrawer::None;
            return;
        }
        if self.is_fullscreen
            && self.drawer == ActiveDrawer::None
            && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape))
        {
            self.toggle_fullscreen(ctx);
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::R)) {
            if self.connected_name.is_some() || self.recorder.is_some() {
                self.toggle_recording();
            }
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::V)) {
            self.toggle_vcam();
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::O)) {
            self.trigger_ocr();
        }
    }

    /// Invisible 6px frameless window resize grips.
    fn draw_frameless_resize_grips(&self, ui: &mut Ui, ctx: &egui::Context) {
        if self.is_maximized || self.is_fullscreen {
            return;
        }
        let r = ui.max_rect();
        let g = 6.0;
        let zones = [
            (
                Rect::from_min_max(r.left_top(), r.left_top() + Vec2::splat(g * 2.0)),
                ResizeDirection::NorthWest,
                egui::CursorIcon::ResizeNwSe,
            ),
            (
                Rect::from_min_max(
                    Pos2::new(r.right() - g * 2.0, r.top()),
                    Pos2::new(r.right(), r.top() + g * 2.0),
                ),
                ResizeDirection::NorthEast,
                egui::CursorIcon::ResizeNeSw,
            ),
            (
                Rect::from_min_max(
                    Pos2::new(r.left(), r.bottom() - g * 2.0),
                    Pos2::new(r.left() + g * 2.0, r.bottom()),
                ),
                ResizeDirection::SouthWest,
                egui::CursorIcon::ResizeNeSw,
            ),
            (
                Rect::from_min_max(r.right_bottom() - Vec2::splat(g * 2.0), r.right_bottom()),
                ResizeDirection::SouthEast,
                egui::CursorIcon::ResizeNwSe,
            ),
            (
                Rect::from_min_max(
                    Pos2::new(r.left() + g * 2.0, r.top()),
                    Pos2::new(r.right() - g * 2.0, r.top() + g),
                ),
                ResizeDirection::North,
                egui::CursorIcon::ResizeVertical,
            ),
            (
                Rect::from_min_max(
                    Pos2::new(r.left() + g * 2.0, r.bottom() - g),
                    Pos2::new(r.right() - g * 2.0, r.bottom()),
                ),
                ResizeDirection::South,
                egui::CursorIcon::ResizeVertical,
            ),
            (
                Rect::from_min_max(
                    Pos2::new(r.left(), r.top() + g * 2.0),
                    Pos2::new(r.left() + g, r.bottom() - g * 2.0),
                ),
                ResizeDirection::West,
                egui::CursorIcon::ResizeHorizontal,
            ),
            (
                Rect::from_min_max(
                    Pos2::new(r.right() - g, r.top() + g * 2.0),
                    Pos2::new(r.right(), r.bottom() - g * 2.0),
                ),
                ResizeDirection::East,
                egui::CursorIcon::ResizeHorizontal,
            ),
        ];

        for (idx, (zr, dir, cur)) in zones.into_iter().enumerate() {
            let resp = ui
                .interact(zr, ui.scope_id().with(("win_resize", idx)), Sense::drag())
                .on_hover_cursor(cur);
            if resp.drag_started_by(egui::PointerButton::Primary) {
                ctx.send_viewport_cmd(ViewportCommand::BeginResize(dir));
            }
        }
    }

    /// Minimalist Window Controls (Minimize, Maximize, Close).
    fn draw_window_buttons(&mut self, ui: &mut Ui, ctx: &egui::Context, fg: Color32) {
        let btns = [
            ("−", 0, "Kecilkan"),
            ("□", 1, "Maksimalkan"),
            ("×", 2, "Tutup"),
        ];
        for (glyph, act, tip) in btns {
            let is_close = act == 2;
            let btn = egui::Button::new(semibold(glyph, 13.5, fg))
                .fill(Color32::TRANSPARENT)
                .stroke(Stroke::NONE)
                .corner_radius(CornerRadius::same(8))
                .min_size(Vec2::new(28.0, 26.0));
            let resp = ui
                .add(btn)
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text(tip);
            if resp.hovered() && is_close {
                ui.painter().rect_filled(
                    resp.rect,
                    CornerRadius::same(8),
                    Color32::from_rgba_unmultiplied(239, 68, 68, 200),
                );
                ui.painter().text(
                    resp.rect.center(),
                    egui::Align2::CENTER_CENTER,
                    glyph,
                    FontId::new(13.5, semibold_family()),
                    Color32::WHITE,
                );
            }
            if resp.clicked() {
                match act {
                    0 => ctx.send_viewport_cmd(ViewportCommand::Minimized(true)),
                    1 => {
                        if self.is_fullscreen {
                            self.toggle_fullscreen(ctx);
                        } else {
                            self.is_maximized = !self.is_maximized;
                            self.effects_dirty = true;
                            ctx.send_viewport_cmd(ViewportCommand::Maximized(self.is_maximized));
                        }
                    }
                    2 => {
                        if self.recorder.is_some() {
                            self.stop_recording();
                        }
                        ctx.send_viewport_cmd(ViewportCommand::Close);
                    }
                    _ => {}
                }
            }
        }
    }

    /// Ultra-clean, simple, easy-to-understand Standby Connect Screen.
    fn draw_simple_connect_screen(
        &mut self,
        ui: &mut Ui,
        ctx: &egui::Context,
        palette: &MacPalette,
    ) {
        // 1. Slim draggable title bar (42px)
        let top_rect = Rect::from_min_size(
            ui.max_rect().min,
            Vec2::new(ui.max_rect().width(), 42.0),
        );
        let drag_resp = ui.interact(
            top_rect.shrink2(Vec2::new(150.0, 0.0)),
            ui.scope_id().with("standby-drag"),
            Sense::click_and_drag(),
        );
        if drag_resp.drag_started_by(egui::PointerButton::Primary) {
            ctx.send_viewport_cmd(ViewportCommand::StartDrag);
        }
        if drag_resp.double_clicked() {
            self.is_maximized = !self.is_maximized;
            self.effects_dirty = true;
            ctx.send_viewport_cmd(ViewportCommand::Maximized(self.is_maximized));
        }

        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(top_rect.shrink2(Vec2::new(16.0, 6.0)))
                .layout(Layout::left_to_right(Align::Center)),
            |ui| {
                let (badge_r, _) = ui.allocate_exact_size(Vec2::splat(26.0), Sense::hover());
                paint_gradient_rounded_rect(
                    ui.painter(),
                    badge_r,
                    8.0,
                    palette.accent,
                    palette.accent_indigo,
                    palette.accent_teal,
                    palette.accent,
                );
                ui.painter().text(
                    badge_r.center(),
                    egui::Align2::CENTER_CENTER,
                    "SX",
                    FontId::new(11.0, semibold_family()),
                    Color32::WHITE,
                );
                ui.add_space(7.0);
                ui.label(semibold("ScreenX", 14.5, palette.text_primary));
                ui.add_space(5.0);
                Frame::new()
                    .fill(palette.accent_soft)
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::symmetric(7, 2))
                    .show(ui, |ui| {
                        ui.label(semibold(
                            concat!("v", env!("CARGO_PKG_VERSION")),
                            tokens::text::MICRO,
                            palette.accent,
                        ));
                    });
                ui.add_space(6.0);
                ui.label(
                    RichText::new("Dock Connector Murni")
                        .size(tokens::text::CAPTION)
                        .color(palette.text_muted),
                );

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    self.draw_window_buttons(ui, ctx, palette.text_secondary);

                    if icon_tile_button(
                        ui,
                        UiIcon::Sliders,
                        self.drawer == ActiveDrawer::Display,
                        true,
                        palette,
                        28.0,
                    )
                    .on_hover_text("Pengaturan")
                    .clicked()
                    {
                        self.drawer = if self.drawer == ActiveDrawer::Display {
                            ActiveDrawer::None
                        } else {
                            ActiveDrawer::Display
                        };
                    }

                    let theme_icon = if self.settings.dark_mode {
                        UiIcon::Sun
                    } else {
                        UiIcon::Moon
                    };
                    if icon_tile_button(ui, theme_icon, false, true, palette, 28.0)
                        .on_hover_text("Ganti Tema Gelap / Terang")
                        .clicked()
                    {
                        self.settings.dark_mode = !self.settings.dark_mode;
                        self.effects_dirty = true;
                    }

                    if icon_tile_button(
                        ui,
                        UiIcon::PinTop,
                        self.settings.always_on_top,
                        true,
                        palette,
                        28.0,
                    )
                    .on_hover_text("Selalu di Atas")
                    .clicked()
                    {
                        self.settings.always_on_top = !self.settings.always_on_top;
                    }
                });
            },
        );

        // 2. Centered Clean Connect Card (airy, focused, easy to scan at a glance)
        let body_rect = Rect::from_min_max(
            Pos2::new(ui.max_rect().left(), top_rect.bottom() + 4.0),
            ui.max_rect().max,
        );
        let card_w = 456.0_f32.min((body_rect.width() - 32.0).max(300.0));
        let card_h = 372.0_f32.min((body_rect.height() - 24.0).max(300.0));
        let center_rect = Rect::from_center_size(body_rect.center(), Vec2::new(card_w, card_h));

        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(center_rect)
                .layout(Layout::top_down(Align::Min)),
            |ui| {
                section_card(ui, palette, None, |ui| {
                    ui.spacing_mut().item_spacing.y = 12.0;

                    // Title & clear 1-line explanation
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 3.0;
                        ui.label(semibold(
                            "Sambungkan iPhone / iPad",
                            tokens::text::HEADING,
                            palette.text_primary,
                        ));
                        ui.label(
                            RichText::new(
                                "Colok kabel USB — layar otomatis tampil penuh sesuai resolusi asli perangkat.",
                            )
                            .size(tokens::text::CAPTION)
                            .color(palette.text_secondary),
                        );
                    });

                    // Primary USB Device / Auto-Driver Card
                    Frame::new()
                        .fill(palette.subcard_bg)
                        .stroke(Stroke::new(1.0, palette.border))
                        .corner_radius(CornerRadius::same(tokens::radius::LG))
                        .inner_margin(Margin::symmetric(14, 14))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            if let Some(drv_name) = self.driver_installing.clone() {
                                ui.horizontal(|ui| {
                                    ui.spinner();
                                    ui.add_space(8.0);
                                    ui.vertical(|ui| {
                                        ui.spacing_mut().item_spacing.y = 2.0;
                                        ui.label(semibold(
                                            "Menyiapkan driver USB otomatis...",
                                            tokens::text::LABEL,
                                            palette.text_primary,
                                        ));
                                        ui.label(
                                            RichText::new(format!(
                                                "Memasang {drv_name} tanpa restart Windows — mohon tunggu sebentar."
                                            ))
                                            .size(tokens::text::CAPTION)
                                            .color(palette.text_secondary),
                                        );
                                    });
                                });
                            } else if let Some(connecting) = self.connecting_udid.clone() {
                                ui.horizontal(|ui| {
                                    ui.spinner();
                                    ui.add_space(8.0);
                                    ui.vertical(|ui| {
                                        ui.spacing_mut().item_spacing.y = 2.0;
                                        ui.label(semibold(
                                            &self.status_line,
                                            tokens::text::LABEL,
                                            palette.text_primary,
                                        ));
                                        ui.label(
                                            RichText::new(format!(
                                                "ID: {}",
                                                &connecting[..connecting.len().min(14)]
                                            ))
                                            .size(tokens::text::MICRO)
                                            .color(palette.text_muted),
                                        );
                                    });
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        if ui
                                            .add(
                                                egui::Button::new(semibold(
                                                    "Batal",
                                                    tokens::text::CAPTION,
                                                    palette.danger,
                                                ))
                                                .fill(palette.danger_soft)
                                                .corner_radius(CornerRadius::same(10))
                                                .min_size(Vec2::new(62.0, 28.0)),
                                            )
                                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                                            .clicked()
                                        {
                                            self.disconnect_session();
                                        }
                                    });
                                });
                            } else if self.devices.is_empty() {
                                ui.horizontal(|ui| {
                                    let (ic_r, _) =
                                        ui.allocate_exact_size(Vec2::splat(34.0), Sense::hover());
                                    ui.painter().circle_filled(
                                        ic_r.center(),
                                        17.0,
                                        palette.accent_soft,
                                    );
                                    paint_icon(
                                        ui.painter(),
                                        ic_r.shrink(8.0),
                                        UiIcon::Usb,
                                        palette.accent,
                                    );
                                    ui.add_space(8.0);
                                    ui.vertical(|ui| {
                                        ui.spacing_mut().item_spacing.y = 2.0;
                                        ui.label(semibold(
                                            "Colok kabel USB iPhone atau iPad",
                                            tokens::text::LABEL,
                                            palette.text_primary,
                                        ));
                                        ui.label(
                                            RichText::new(
                                                "Driver otomatis disiapkan untuk perangkat baru tanpa restart.",
                                            )
                                            .size(tokens::text::CAPTION)
                                            .color(palette.text_muted),
                                        );
                                    });
                                });
                            } else {
                                let devs = self.devices.clone();
                                for (idx, dev) in devs.into_iter().enumerate() {
                                    if idx > 0 {
                                        ui.add_space(8.0);
                                    }
                                    ui.horizontal(|ui| {
                                        let (ic_r, _) = ui
                                            .allocate_exact_size(Vec2::splat(34.0), Sense::hover());
                                        let (bg, fg) = if dev.needs_driver_install {
                                            (palette.warning_soft, palette.warning)
                                        } else {
                                            (palette.success_soft, palette.success)
                                        };
                                        ui.painter().circle_filled(ic_r.center(), 17.0, bg);
                                        paint_icon(
                                            ui.painter(),
                                            ic_r.shrink(8.0),
                                            UiIcon::PhoneStage,
                                            fg,
                                        );
                                        ui.add_space(8.0);
                                        ui.vertical(|ui| {
                                            ui.spacing_mut().item_spacing.y = 1.0;
                                            ui.label(semibold(
                                                &dev.name,
                                                tokens::text::SECTION,
                                                palette.text_primary,
                                            ));
                                            ui.label(
                                                RichText::new(if dev.needs_driver_install {
                                                    "Perlu driver Composite Parent (tanpa restart)"
                                                } else {
                                                    "USB Dock Connector • Siap tersambung"
                                                })
                                                .size(tokens::text::MICRO)
                                                .color(palette.text_secondary),
                                            );
                                        });
                                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                            if dev.needs_driver_install {
                                                if let Some(pid) = dev.usb_pid {
                                                    if ui
                                                        .add(
                                                            egui::Button::new(semibold(
                                                                "Instal Driver",
                                                                tokens::text::BODY,
                                                                Color32::WHITE,
                                                            ))
                                                            .fill(palette.warning)
                                                            .stroke(Stroke::NONE)
                                                            .corner_radius(CornerRadius::same(12))
                                                            .min_size(Vec2::new(108.0, 32.0)),
                                                        )
                                                        .on_hover_cursor(
                                                            egui::CursorIcon::PointingHand,
                                                        )
                                                        .clicked()
                                                    {
                                                        let comp_name =
                                                            format!("{} (Composite Parent)", dev.name);
                                                        let _ = self.backend.cmd_tx.send(
                                                            BackendCommand::InstallUsbDriver {
                                                                pid,
                                                                device_name: comp_name,
                                                            },
                                                        );
                                                    }
                                                }
                                            } else if ui
                                                .add(
                                                    egui::Button::new(semibold(
                                                        "Sambungkan",
                                                        tokens::text::BODY,
                                                        Color32::WHITE,
                                                    ))
                                                    .fill(palette.accent)
                                                    .stroke(Stroke::NONE)
                                                    .corner_radius(CornerRadius::same(12))
                                                    .min_size(Vec2::new(108.0, 32.0)),
                                                )
                                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                                .clicked()
                                            {
                                                self.blocked_auto_udid = None;
                                                self.connect_usb_device(dev.id, &dev.name);
                                            }
                                        });
                                    });
                                }
                            }

                            ui.add_space(8.0);
                            if ui
                                .checkbox(
                                    &mut self.auto_connect_usb,
                                    RichText::new("Sambungkan otomatis saat kabel USB dicolok")
                                        .size(tokens::text::CAPTION)
                                        .color(palette.text_secondary),
                                )
                                .changed()
                                && self.auto_connect_usb
                            {
                                self.blocked_auto_udid = None;
                            }
                        });

                    // Compact Recording & Virtual Cam Bar
                    Frame::new()
                        .fill(palette.subcard_bg)
                        .stroke(Stroke::new(1.0, palette.border))
                        .corner_radius(CornerRadius::same(tokens::radius::LG))
                        .inner_margin(Margin::symmetric(14, 10))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.spacing_mut().item_spacing.y = 8.0;

                            ui.horizontal(|ui| {
                                ui.label(semibold(
                                    "Suara Rekam",
                                    tokens::text::CAPTION,
                                    palette.text_secondary,
                                ));
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0;
                                    for mode in [
                                        RecordMicMode::PhoneMic,
                                        RecordMicMode::LaptopMic,
                                        RecordMicMode::PhoneOnly,
                                    ] {
                                        if segment_button(
                                            ui,
                                            mode.short_label(),
                                            self.settings.record_mic_mode == mode,
                                            palette,
                                            80.0,
                                        )
                                        .clicked()
                                        {
                                            self.settings.record_mic_mode = mode;
                                        }
                                    }
                                });
                            });

                            ui.horizontal(|ui| {
                                let vcam_on = self.vcam.is_some();
                                let vcam_fill = if vcam_on {
                                    palette.success
                                } else {
                                    palette.control_bg
                                };
                                let vcam_fg = if vcam_on {
                                    Color32::WHITE
                                } else {
                                    palette.text_primary
                                };
                                let vcam_lbl = if vcam_on {
                                    "● Virtual Cam OBS/Discord: AKTIF"
                                } else {
                                    "Virtual Cam OBS/Discord: OFF"
                                };
                                if ui
                                    .add(
                                        egui::Button::new(semibold(
                                            vcam_lbl,
                                            tokens::text::CAPTION,
                                            vcam_fg,
                                        ))
                                        .fill(vcam_fill)
                                        .stroke(Stroke::new(
                                            1.0,
                                            if vcam_on {
                                                palette.success
                                            } else {
                                                palette.border
                                            },
                                        ))
                                        .corner_radius(CornerRadius::same(10))
                                        .min_size(Vec2::new(224.0, 28.0)),
                                    )
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_text(
                                        "Salurkan gambar & suara perangkat ke OBS atau Discord",
                                    )
                                    .clicked()
                                {
                                    self.toggle_vcam();
                                }

                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if ui
                                        .add(
                                            egui::Button::new(semibold(
                                                "Folder Rekaman",
                                                tokens::text::CAPTION,
                                                palette.text_secondary,
                                            ))
                                            .fill(palette.control_bg)
                                            .stroke(Stroke::new(1.0, palette.border))
                                            .corner_radius(CornerRadius::same(10))
                                            .min_size(Vec2::new(110.0, 28.0)),
                                        )
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .on_hover_text("Buka folder hasil rekaman Videos\\ScreenX")
                                        .clicked()
                                    {
                                        self.open_recordings_folder();
                                    }
                                });
                            });
                        });

                    // Quiet single-line footer: Wi-Fi AirPlay info
                    let air_text = match &self.airplay_info {
                        Some((name, ip, _)) => format!("Wi-Fi AirPlay siap: {name} ({ip})"),
                        None => "Menyiapkan penerima Wi-Fi AirPlay...".to_string(),
                    };
                    ui.label(
                        RichText::new(air_text)
                            .size(tokens::text::MICRO)
                            .color(palette.text_muted),
                    );
                });
            },
        );
    }

    /// Pure Edge-to-Edge Full Screen Mirroring Stage with subtle auto-hide HUD.
    fn draw_full_phone_focus_stage(
        &mut self,
        ui: &mut Ui,
        ctx: &egui::Context,
        palette: &MacPalette,
    ) {
        let full_rect = ui.available_rect_before_wrap();

        // Pure OLED black backdrop behind the mirrored device screen
        ui.painter()
            .rect_filled(full_rect, CornerRadius::ZERO, Color32::from_rgb(5, 7, 10));

        if let Some((frame_size, _raw_frame)) = self.upload_latest_frame(ctx) {
            let safe_avail = full_rect.size().max(Vec2::splat(64.0));
            let scale = (safe_avail.x / frame_size.x).min(safe_avail.y / frame_size.y);
            let draw_size = (frame_size * scale).min(safe_avail);
            let screen_rect = Rect::from_center_size(full_rect.center(), draw_size);

            if let Some(tex) = &self.texture {
                draw_rotated_texture(ui.painter(), tex.id(), screen_rect, self.settings.rotation);
            }

            // Double-click anywhere to toggle Fullscreen (F11)
            let stage_bg_resp = ui.interact(
                full_rect,
                ui.scope_id().with("focus-stage-dblclick"),
                Sense::click(),
            );
            if stage_bg_resp.double_clicked() {
                self.toggle_fullscreen(ctx);
            }

            // Clickable OCR boxes when active
            if self.ocr_show_overlay {
                if let Some(ref res) = self.ocr_result {
                    for (idx, line) in res.lines.iter().enumerate() {
                        let r = Rect::from_min_size(
                            Pos2::new(
                                screen_rect.left() + line.bounds.x * screen_rect.width(),
                                screen_rect.top() + line.bounds.y * screen_rect.height(),
                            ),
                            Vec2::new(
                                (line.bounds.w * screen_rect.width()).max(16.0),
                                (line.bounds.h * screen_rect.height()).max(14.0),
                            ),
                        );
                        let resp = ui
                            .interact(r, ui.scope_id().with(("ocr_box", idx)), Sense::click())
                            .on_hover_cursor(egui::CursorIcon::PointingHand);
                        let fill = if resp.hovered() {
                            palette.ocr_fill_hover
                        } else {
                            palette.ocr_fill
                        };
                        ui.painter().rect_filled(r, CornerRadius::same(4), fill);
                        ui.painter().rect_stroke(
                            r,
                            CornerRadius::same(4),
                            Stroke::new(1.2, palette.accent),
                            StrokeKind::Inside,
                        );
                        if resp.clicked() && ocr::copy_to_clipboard(&line.text).is_ok() {
                            self.toast =
                                Some((format!("Disalin: {}", line.text), Instant::now()));
                        }
                    }
                }
            }
        } else {
            // Waiting for first decoded frame
            ui.scope_builder(
                egui::UiBuilder::new()
                    .max_rect(Rect::from_center_size(
                        full_rect.center(),
                        Vec2::new(420.0, 140.0),
                    ))
                    .layout(Layout::top_down(Align::Center)),
                |ui| {
                    ui.spinner();
                    ui.add_space(10.0);
                    ui.label(
                        RichText::new(&self.status_line)
                            .size(tokens::text::BODY)
                            .color(Color32::from_gray(225)),
                    );
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("Pastikan layar iPhone / iPad menyala (tidak terkunci)")
                            .size(tokens::text::CAPTION)
                            .color(Color32::from_gray(145)),
                    );
                    ui.add_space(12.0);
                    if ui
                        .add(
                            egui::Button::new(semibold(
                                "Batal",
                                11.5,
                                Color32::from_rgb(252, 165, 165),
                            ))
                            .fill(Color32::from_rgba_unmultiplied(220, 38, 38, 55))
                            .stroke(Stroke::new(
                                1.0,
                                Color32::from_rgba_unmultiplied(239, 68, 68, 140),
                            ))
                            .corner_radius(CornerRadius::same(14))
                            .min_size(Vec2::new(72.0, 28.0)),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    {
                        self.disconnect_session();
                    }
                },
            );
        }

        // Auto-Hide Hover Controls
        let pointer_opt = ctx.input(|i| i.pointer.hover_pos());
        let near_top = pointer_opt.is_some_and(|p| p.y <= full_rect.top() + 48.0);
        let near_bottom = pointer_opt.is_some_and(|p| p.y >= full_rect.bottom() - 72.0);
        let recently_moved = self.last_pointer_move.elapsed() < Duration::from_millis(1900);
        let waiting_first_frame = self.texture.is_none();
        let show_controls = waiting_first_frame
            || near_top
            || near_bottom
            || recently_moved
            || self.drawer != ActiveDrawer::None;

        if recently_moved {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
        if self.recorder.is_some() || self.rec_saving {
            ctx.request_repaint_after(Duration::from_millis(250));
        }

        if !show_controls {
            if let Some(ref rec) = self.recorder {
                let secs = rec.elapsed().as_secs();
                let badge_txt = format!("● {:02}:{:02}", secs / 60, secs % 60);
                let pill_r = Rect::from_min_size(
                    full_rect.left_top() + Vec2::new(12.0, 10.0),
                    Vec2::new(66.0, 22.0),
                );
                ui.painter().rect_filled(
                    pill_r,
                    CornerRadius::same(11),
                    Color32::from_rgba_unmultiplied(15, 18, 25, 135),
                );
                ui.painter().text(
                    pill_r.center(),
                    egui::Align2::CENTER_CENTER,
                    badge_txt,
                    FontId::new(10.5, semibold_family()),
                    Color32::from_rgba_unmultiplied(248, 113, 113, 215),
                );
            }
            return;
        }

        // HOVER OVERLAY 1: Thin Translucent Top Bar (Device + Native Res + Live FPS + Window)
        egui::Area::new(egui::Id::unique("focus-top-hover-bar"))
            .order(Order::Foreground)
            .fixed_pos(full_rect.left_top())
            .show(ctx, |ui| {
                let bar_rect =
                    Rect::from_min_size(full_rect.left_top(), Vec2::new(full_rect.width(), 38.0));
                ui.allocate_exact_size(bar_rect.size(), Sense::hover());

                ui.painter().rect_filled(
                    bar_rect,
                    CornerRadius::ZERO,
                    Color32::from_rgba_unmultiplied(11, 14, 21, 198),
                );

                let drag_zone = Rect::from_min_max(
                    bar_rect.left_top(),
                    Pos2::new(
                        (bar_rect.right() - 210.0).max(bar_rect.left() + 80.0),
                        bar_rect.bottom(),
                    ),
                );
                let drag_resp = ui.interact(
                    drag_zone,
                    ui.scope_id().with("focus-top-drag"),
                    Sense::click_and_drag(),
                );
                if drag_resp.drag_started_by(egui::PointerButton::Primary) && !self.is_fullscreen {
                    ctx.send_viewport_cmd(ViewportCommand::StartDrag);
                }
                if drag_resp.double_clicked() {
                    self.toggle_fullscreen(ctx);
                }

                ui.scope_builder(
                    egui::UiBuilder::new()
                        .max_rect(bar_rect.shrink2(Vec2::new(12.0, 5.0)))
                        .layout(Layout::left_to_right(Align::Center)),
                    |ui| {
                        ui.painter().circle_filled(
                            Pos2::new(ui.cursor().left() + 5.0, bar_rect.center().y),
                            3.6,
                            Color32::from_rgb(34, 197, 94),
                        );
                        ui.add_space(14.0);

                        let stats = self.frames.stats();
                        let dev_title = self.connected_name.as_deref().unwrap_or("Perangkat Apple");
                        let (disp_w, disp_h) = match self.settings.rotation {
                            Rotation::Deg0 | Rotation::Deg180 => (stats.width, stats.height),
                            Rotation::Deg90 | Rotation::Deg270 => (stats.height, stats.width),
                        };
                        let info_str = if stats.fps > 0.5 && disp_w > 0 && disp_h > 0 {
                            if stats.bitrate_mbps > 0.1 {
                                format!(
                                    "{dev_title}  •  {disp_w}×{disp_h}  •  {:.0} fps  •  {:.1} Mbps",
                                    stats.fps, stats.bitrate_mbps
                                )
                            } else {
                                format!(
                                    "{dev_title}  •  {disp_w}×{disp_h}  •  {:.0} fps",
                                    stats.fps
                                )
                            }
                        } else {
                            dev_title.to_string()
                        };
                        ui.label(semibold(info_str, 12.0, Color32::from_gray(235)));

                        if self.vcam.is_some() {
                            ui.add_space(6.0);
                            ui.label(semibold(
                                "• VCam",
                                11.0,
                                Color32::from_rgb(52, 211, 153),
                            ));
                        }

                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            self.draw_window_buttons(ui, ctx, Color32::from_gray(225));

                            if dark_glass_icon_btn(
                                ui,
                                UiIcon::Fullscreen,
                                self.is_fullscreen,
                                Color32::from_rgb(59, 130, 246),
                            )
                            .on_hover_text("Layar Penuh (F11)")
                            .clicked()
                            {
                                self.toggle_fullscreen(ctx);
                            }

                            if dark_glass_icon_btn(
                                ui,
                                UiIcon::Sliders,
                                self.drawer == ActiveDrawer::Display,
                                Color32::from_rgb(99, 102, 241),
                            )
                            .on_hover_text("Pengaturan")
                            .clicked()
                            {
                                self.drawer = if self.drawer == ActiveDrawer::Display {
                                    ActiveDrawer::None
                                } else {
                                    ActiveDrawer::Display
                                };
                            }

                            if dark_glass_icon_btn(
                                ui,
                                UiIcon::PinTop,
                                self.settings.always_on_top,
                                Color32::from_rgb(45, 212, 191),
                            )
                            .on_hover_text("Selalu di Atas")
                            .clicked()
                            {
                                self.settings.always_on_top = !self.settings.always_on_top;
                            }
                        });
                    },
                );
            });

        // HOVER OVERLAY 2: Floating Bottom Pill Dock
        let dock_w = 524.0_f32.min((full_rect.width() - 20.0).max(320.0));
        let dock_pos = Pos2::new(
            full_rect.center().x - dock_w * 0.5,
            full_rect.bottom() - 56.0,
        );

        egui::Area::new(egui::Id::unique("focus-bottom-hover-dock"))
            .order(Order::Foreground)
            .fixed_pos(dock_pos)
            .show(ctx, |ui| {
                let dock_rect = Rect::from_min_size(dock_pos, Vec2::new(dock_w, 44.0));
                ui.allocate_exact_size(dock_rect.size(), Sense::hover());

                paint_card_surface(
                    ui.painter(),
                    dock_rect,
                    tokens::radius::PILL,
                    Color32::from_rgba_unmultiplied(15, 19, 28, 224),
                    Color32::from_rgba_unmultiplied(255, 255, 255, 38),
                    palette.card_shadow(),
                );

                ui.scope_builder(
                    egui::UiBuilder::new()
                        .max_rect(dock_rect.shrink2(Vec2::new(10.0, 6.0)))
                        .layout(Layout::left_to_right(Align::Center)),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;

                        // 1. RECORD
                        let is_rec = self.recorder.is_some();
                        let rec_label = if let Some(ref r) = self.recorder {
                            let s = r.elapsed().as_secs();
                            format!("■ {:02}:{:02}", s / 60, s % 60)
                        } else {
                            "● Rekam".to_string()
                        };
                        let rec_fill = if is_rec {
                            Color32::from_rgb(220, 38, 38)
                        } else {
                            Color32::from_rgba_unmultiplied(239, 68, 68, 42)
                        };
                        let rec_fg = if is_rec {
                            Color32::WHITE
                        } else {
                            Color32::from_rgb(252, 165, 165)
                        };
                        if ui
                            .add(
                                egui::Button::new(semibold(rec_label, 12.0, rec_fg))
                                    .fill(rec_fill)
                                    .stroke(Stroke::new(
                                        1.0,
                                        Color32::from_rgba_unmultiplied(239, 68, 68, 150),
                                    ))
                                    .corner_radius(CornerRadius::same(16))
                                    .min_size(Vec2::new(82.0, 30.0)),
                            )
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text("Rekam video MP4 (Ctrl+R) -> Videos\\ScreenX")
                            .clicked()
                        {
                            self.toggle_recording();
                        }

                        // 2. MIC SOURCE FOR RECORDING
                        let mic_lbl = self.settings.record_mic_mode.short_label();
                        let mic_active = self.settings.record_mic_mode != RecordMicMode::PhoneOnly;
                        if ui
                            .add(
                                egui::Button::new(semibold(
                                    mic_lbl,
                                    11.5,
                                    if mic_active {
                                        Color32::from_rgb(165, 243, 252)
                                    } else {
                                        Color32::from_gray(220)
                                    },
                                ))
                                .fill(if mic_active {
                                    Color32::from_rgba_unmultiplied(14, 116, 144, 110)
                                } else {
                                    Color32::from_rgba_unmultiplied(255, 255, 255, 20)
                                })
                                .stroke(Stroke::new(
                                    1.0,
                                    Color32::from_rgba_unmultiplied(255, 255, 255, 36),
                                ))
                                .corner_radius(CornerRadius::same(16))
                                .min_size(Vec2::new(80.0, 30.0)),
                            )
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text("Ganti sumber audio rekaman")
                            .clicked()
                        {
                            self.settings.record_mic_mode = self.settings.record_mic_mode.next();
                            self.toast = Some((
                                format!(
                                    "Suara rekaman: {}",
                                    self.settings.record_mic_mode.label()
                                ),
                                Instant::now(),
                            ));
                        }

                        // 3. VIRTUAL CAMERA
                        let vcam_on = self.vcam.is_some();
                        let vcam_txt = if vcam_on { "VCam ON" } else { "VCam" };
                        if ui
                            .add(
                                egui::Button::new(semibold(
                                    vcam_txt,
                                    11.5,
                                    if vcam_on {
                                        Color32::WHITE
                                    } else {
                                        Color32::from_gray(225)
                                    },
                                ))
                                .fill(if vcam_on {
                                    Color32::from_rgb(16, 185, 129)
                                } else {
                                    Color32::from_rgba_unmultiplied(255, 255, 255, 20)
                                })
                                .stroke(Stroke::new(
                                    1.0,
                                    if vcam_on {
                                        Color32::from_rgb(52, 211, 153)
                                    } else {
                                        Color32::from_rgba_unmultiplied(255, 255, 255, 36)
                                    },
                                ))
                                .corner_radius(CornerRadius::same(16))
                                .min_size(Vec2::new(72.0, 30.0)),
                            )
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text("Virtual Camera & Audio untuk OBS/Discord (Ctrl+Shift+V)")
                            .clicked()
                        {
                            self.toggle_vcam();
                        }

                        // 4. ROTATE 90°
                        if dark_glass_icon_btn(
                            ui,
                            UiIcon::Rotate,
                            self.settings.rotation != Rotation::Deg0,
                            Color32::from_rgb(59, 130, 246),
                        )
                        .on_hover_text(format!(
                            "Putar layar 90° ({}°)",
                            self.settings.rotation.degrees()
                        ))
                        .clicked()
                        {
                            self.cycle_rotation();
                        }

                        // 5. PC SPEAKER MUTE
                        let aud_icon = if self.settings.audio_muted {
                            UiIcon::AudioMute
                        } else {
                            UiIcon::AudioOn
                        };
                        if dark_glass_icon_btn(
                            ui,
                            aud_icon,
                            self.settings.audio_muted,
                            Color32::from_rgb(245, 158, 11),
                        )
                        .on_hover_text("Bisukan/Nyalakan speaker laptop")
                        .clicked()
                        {
                            self.settings.audio_muted = !self.settings.audio_muted;
                        }

                        // 6. OCR SCAN
                        if dark_glass_icon_btn(
                            ui,
                            UiIcon::Ocr,
                            self.drawer == ActiveDrawer::Ocr,
                            Color32::from_rgb(99, 102, 241),
                        )
                        .on_hover_text("Salin teks dari layar (Ctrl+Shift+O)")
                        .clicked()
                        {
                            self.trigger_ocr();
                        }

                        // 7. DISCONNECT
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui
                                .add(
                                    egui::Button::new(semibold(
                                        "Putus",
                                        11.5,
                                        Color32::from_rgb(252, 165, 165),
                                    ))
                                    .fill(Color32::from_rgba_unmultiplied(220, 38, 38, 55))
                                    .stroke(Stroke::new(
                                        1.0,
                                        Color32::from_rgba_unmultiplied(239, 68, 68, 140),
                                    ))
                                    .corner_radius(CornerRadius::same(16))
                                    .min_size(Vec2::new(56.0, 30.0)),
                                )
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text("Putuskan sesi mirroring")
                                .clicked()
                            {
                                self.disconnect_session();
                            }
                        });
                    },
                );
            });
    }
}

impl eframe::App for ScreenXApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0]
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll_backend_events();
        self.handle_shortcuts_and_pointer(&ctx);

        self.audio.set_muted(self.settings.audio_muted);
        self.audio.set_volume(self.settings.audio_volume);

        if self.settings.always_on_top != self.last_always_on_top {
            self.last_always_on_top = self.settings.always_on_top;
            let level = if self.settings.always_on_top {
                egui::WindowLevel::AlwaysOnTop
            } else {
                egui::WindowLevel::Normal
            };
            ctx.send_viewport_cmd(ViewportCommand::WindowLevel(level));
        }

        if !self.effects_applied || self.effects_dirty {
            let first_init = !self.effects_applied;
            window_fx::apply_window_effects(
                frame,
                self.settings.glass_style,
                self.settings.dark_mode,
            );
            self.effects_applied = true;
            self.effects_dirty = false;
            if first_init {
                window_fx::trim_working_set();
            }
        }

        if let Some(os_max) = ctx.input(|i| i.viewport().maximized) {
            if os_max != self.is_maximized {
                self.is_maximized = os_max;
                self.effects_dirty = true;
            }
        }

        let palette = MacPalette::from_settings(&self.settings);
        palette.apply_to_egui(&ctx, self.settings.dark_mode);

        let in_focus_stage = self.connected_name.is_some();
        let outer_corner = if self.is_maximized || self.is_fullscreen {
            CornerRadius::ZERO
        } else {
            CornerRadius::same(14)
        };
        let outer_fill = if in_focus_stage {
            Color32::from_rgb(5, 7, 10)
        } else {
            palette.window_bg
        };
        let outer_frame = Frame::new()
            .fill(outer_fill)
            .stroke(if self.is_maximized || self.is_fullscreen {
                Stroke::NONE
            } else if in_focus_stage {
                Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 26))
            } else {
                Stroke::new(1.0, palette.border)
            })
            .corner_radius(outer_corner)
            .inner_margin(Margin::ZERO);

        egui::CentralPanel::default()
            .frame(outer_frame)
            .show(ui, |ui| {
                let mut run_ocr = false;
                let mut restart_airplay = false;
                let mut close_drawer = false;
                let mut auto_trim_changed: Option<bool> = None;

                if self.drawer != ActiveDrawer::None {
                    let insp_w = tokens::layout::INSPECTOR_W.min(ui.available_width() - 40.0);
                    egui::Panel::right("screenx-inspector")
                        .resizable(false)
                        .exact_size(insp_w)
                        .frame(
                            Frame::new()
                                .fill(palette.surface_bg)
                                .stroke(Stroke::new(1.0, palette.border))
                                .inner_margin(Margin::same(tokens::space::LG as i8)),
                        )
                        .show(ui, |ui| match self.drawer {
                            ActiveDrawer::Ocr => {
                                draw_ocr_drawer(
                                    ui,
                                    &palette,
                                    &self.ocr_result,
                                    self.ocr_busy,
                                    &mut self.ocr_show_overlay,
                                    &mut run_ocr,
                                    true,
                                    &mut close_drawer,
                                    &mut self.toast,
                                );
                            }
                            ActiveDrawer::Display => {
                                draw_display_drawer(
                                    ui,
                                    &palette,
                                    &mut self.settings,
                                    &mut self.airplay_name_draft,
                                    &mut self.effects_dirty,
                                    &mut restart_airplay,
                                    &mut auto_trim_changed,
                                    true,
                                    &mut close_drawer,
                                );
                            }
                            ActiveDrawer::None => {}
                        });
                }

                if in_focus_stage {
                    self.draw_full_phone_focus_stage(ui, &ctx, &palette);
                } else {
                    self.draw_simple_connect_screen(ui, &ctx, &palette);
                }

                self.draw_frameless_resize_grips(ui, &ctx);

                if close_drawer {
                    self.drawer = ActiveDrawer::None;
                }
                if let Some(enabled) = auto_trim_changed {
                    let _ = self
                        .backend
                        .cmd_tx
                        .send(BackendCommand::SetAutoTrimBars(enabled));
                    let msg = if enabled {
                        "Auto-rapikan bingkai hitam aktif"
                    } else {
                        "Menampilkan kanvas HDMI utuh"
                    };
                    self.toast = Some((msg.to_string(), Instant::now()));
                }
                if run_ocr {
                    self.trigger_ocr();
                }
                if restart_airplay {
                    let _ = self.backend.cmd_tx.send(BackendCommand::RestartAirPlay(
                        self.settings.airplay_name.clone(),
                    ));
                    self.toast = Some((
                        format!("Nama AirPlay diubah ke '{}'", self.settings.airplay_name),
                        Instant::now(),
                    ));
                }

                // Floating Toast Notification
                let mut dismiss_toast = false;
                if let Some((msg, when)) = self.toast.clone() {
                    if when.elapsed() < Duration::from_secs(5) {
                        let display_msg = sanitize_toast_message(&msg);
                        let bottom_offset = if in_focus_stage { -68.0 } else { -18.0 };
                        let max_w = (ui.max_rect().width() - 48.0).clamp(240.0, 460.0);
                        egui::Area::new(egui::Id::unique("screenx-toast"))
                            .order(Order::Tooltip)
                            .anchor(egui::Align2::CENTER_BOTTOM, Vec2::new(0.0, bottom_offset))
                            .show(&ctx, |ui| {
                                Frame::new()
                                    .fill(Color32::from_rgba_unmultiplied(15, 20, 30, 236))
                                    .stroke(Stroke::new(
                                        1.0,
                                        Color32::from_rgba_unmultiplied(255, 255, 255, 45),
                                    ))
                                    .shadow(palette.card_shadow())
                                    .corner_radius(CornerRadius::same(14))
                                    .inner_margin(Margin::symmetric(14, 9))
                                    .show(ui, |ui| {
                                        ui.set_max_width(max_w);
                                        ui.horizontal_top(|ui| {
                                            ui.add_sized(
                                                Vec2::new((max_w - 30.0).max(160.0), 0.0),
                                                egui::Label::new(
                                                    RichText::new(&display_msg)
                                                        .size(tokens::text::BODY)
                                                        .color(Color32::from_gray(242)),
                                                )
                                                .wrap(),
                                            );
                                            if ui
                                                .add(
                                                    egui::Button::new(semibold(
                                                        "×",
                                                        14.0,
                                                        Color32::from_gray(180),
                                                    ))
                                                    .frame(false),
                                                )
                                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                                .clicked()
                                            {
                                                dismiss_toast = true;
                                            }
                                        });
                                    });
                            });
                        ctx.request_repaint_after(Duration::from_millis(120));
                    } else {
                        dismiss_toast = true;
                    }
                }
                if dismiss_toast {
                    self.toast = None;
                }
            });

        if self.connected_name.is_none() && self.toast.is_none() {
            ctx.request_repaint_after(Duration::from_secs(2));
        }
    }
}

fn dark_glass_icon_btn(
    ui: &mut Ui,
    icon: UiIcon,
    active: bool,
    active_tint: Color32,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(30.0), Sense::click());
    let fill = if active {
        active_tint
    } else if resp.hovered() {
        Color32::from_rgba_unmultiplied(255, 255, 255, 36)
    } else {
        Color32::from_rgba_unmultiplied(255, 255, 255, 18)
    };
    ui.painter()
        .rect_filled(rect, CornerRadius::same(10), fill);
    paint_icon(
        ui.painter(),
        rect.shrink(7.0),
        icon,
        if active {
            Color32::WHITE
        } else {
            Color32::from_gray(228)
        },
    );
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn sanitize_toast_message(raw: &str) -> String {
    let mut cleaned = raw.trim().to_string();

    let marker = "\"NSLocalizedDescription\": String(\"";
    if let Some(start) = cleaned.find(marker) {
        let rest = &cleaned[start + marker.len()..];
        let mut desc = String::new();
        let mut escaped = false;
        for ch in rest.chars() {
            if escaped {
                desc.push(ch);
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                break;
            } else {
                desc.push(ch);
            }
        }
        if !desc.is_empty() {
            let prefix = cleaned
                .split(':')
                .next()
                .map(str::trim)
                .filter(|p| !p.is_empty() && p.len() <= 40 && !p.contains("Dictionary"));
            cleaned = match prefix {
                Some(p) => format!("{p}: {desc}"),
                None => desc,
            };
        }
    } else if let Some(idx) = cleaned.find("Dictionary({") {
        let prefix = cleaned[..idx].trim().trim_end_matches(':').trim();
        if !prefix.is_empty() {
            cleaned = prefix.to_string();
        }
    }

    let compact: String = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    const MAX_CHARS: usize = 200;
    if compact.chars().count() > MAX_CHARS {
        let mut truncated: String = compact.chars().take(MAX_CHARS - 1).collect();
        truncated.push('…');
        truncated
    } else {
        compact
    }
}

fn draw_rotated_texture(
    painter: &egui::Painter,
    tex_id: egui::TextureId,
    rect: Rect,
    rot: Rotation,
) {
    let [uv_tl, uv_tr, uv_br, uv_bl] = match rot {
        Rotation::Deg0 => [
            Pos2::new(0.0, 0.0),
            Pos2::new(1.0, 0.0),
            Pos2::new(1.0, 1.0),
            Pos2::new(0.0, 1.0),
        ],
        Rotation::Deg90 => [
            Pos2::new(0.0, 1.0),
            Pos2::new(0.0, 0.0),
            Pos2::new(1.0, 0.0),
            Pos2::new(1.0, 1.0),
        ],
        Rotation::Deg180 => [
            Pos2::new(1.0, 1.0),
            Pos2::new(0.0, 1.0),
            Pos2::new(0.0, 0.0),
            Pos2::new(1.0, 0.0),
        ],
        Rotation::Deg270 => [
            Pos2::new(1.0, 0.0),
            Pos2::new(1.0, 1.0),
            Pos2::new(0.0, 1.0),
            Pos2::new(0.0, 0.0),
        ],
    };

    let mut mesh = egui::Mesh::with_texture(tex_id);
    mesh.vertices.push(egui::epaint::Vertex {
        pos: rect.left_top(),
        uv: uv_tl,
        color: Color32::WHITE,
    });
    mesh.vertices.push(egui::epaint::Vertex {
        pos: rect.right_top(),
        uv: uv_tr,
        color: Color32::WHITE,
    });
    mesh.vertices.push(egui::epaint::Vertex {
        pos: rect.right_bottom(),
        uv: uv_br,
        color: Color32::WHITE,
    });
    mesh.vertices.push(egui::epaint::Vertex {
        pos: rect.left_bottom(),
        uv: uv_bl,
        color: Color32::WHITE,
    });
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(0, 2, 3);
    painter.add(egui::Shape::mesh(mesh));
}
