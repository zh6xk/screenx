pub mod panels;
pub mod theme;

use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, unbounded};
use egui::{
    Align, Color32, CornerRadius, Frame, Key, Layout, Margin, Modifiers, Pos2, Rect,
    RichText, Sense, Stroke, TextureHandle, TextureOptions, Vec2, ViewportCommand,
};

use crate::audio::AudioPlayer;
use crate::ocr;
use crate::state::{
    BackendChannels, BackendCommand, BackendEvent, ConnectionTransport, DiscoveredDevice,
    DisplaySettings, FrameStore, InputCommand, OcrResult, Rotation, ScaleMode, SystemKey,
    VideoFrame,
};
use crate::ui::panels::{
    ActiveDrawer, PinHelperState, draw_display_drawer, draw_ocr_drawer, draw_pin_drawer,
};
use crate::ui::theme::MacPalette;
use crate::window_fx;

pub struct ScreenXApp {
    frames: Arc<FrameStore>,
    audio: Arc<AudioPlayer>,
    backend: BackendChannels,
    settings: DisplaySettings,
    airplay_name_draft: String,

    // Connection state
    devices: Vec<DiscoveredDevice>,
    connected_name: Option<String>,
    connected_transport: Option<ConnectionTransport>,
    control_capable: bool,
    airplay_info: Option<(String, String, u16)>,
    status_line: String,

    // Video texture state
    texture: Option<TextureHandle>,
    last_uploaded_seq: u64,

    // UI state
    drawer: ActiveDrawer,
    effects_applied: bool,
    effects_dirty: bool,
    last_always_on_top: bool,
    is_maximized: bool,
    toast: Option<(String, Instant)>,

    // OCR state
    ocr_result: Option<OcrResult>,
    ocr_busy: bool,
    ocr_show_overlay: bool,
    ocr_rx: Receiver<Result<OcrResult, String>>,
    ocr_tx: Sender<Result<OcrResult, String>>,

    // PIN helper state
    pin_state: PinHelperState,
}

impl ScreenXApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        frames: Arc<FrameStore>,
        audio: Arc<AudioPlayer>,
        backend: BackendChannels,
        settings: DisplaySettings,
    ) -> Self {
        let egui_ctx = cc.egui_ctx.clone();
        frames.set_repaint_callback(move || {
            egui_ctx.request_repaint();
        });

        let (ocr_tx, ocr_rx) = unbounded();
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
            control_capable: false,
            airplay_info: None,
            status_line: "Ready — plug in via USB or mirror over Wi-Fi AirPlay".to_string(),
            texture: None,
            last_uploaded_seq: 0,
            drawer: ActiveDrawer::None,
            effects_applied: false,
            effects_dirty: true,
            last_always_on_top,
            is_maximized: false,
            toast: None,
            ocr_result: None,
            ocr_busy: false,
            ocr_show_overlay: true,
            ocr_rx,
            ocr_tx,
            pin_state: PinHelperState::default(),
        }
    }

    fn poll_backend_events(&mut self) {
        while let Ok(ev) = self.backend.event_rx.try_recv() {
            match ev {
                BackendEvent::DevicesUpdated(devs) => {
                    self.devices = devs;
                }
                BackendEvent::StatusMessage(msg) => {
                    self.status_line = msg;
                }
                BackendEvent::ErrorMessage(err) => {
                    self.status_line = err.clone();
                    self.toast = Some((err, Instant::now()));
                }
                BackendEvent::Connected {
                    device_name,
                    transport,
                    control_capable,
                } => {
                    self.connected_name = Some(device_name.clone());
                    self.connected_transport = Some(transport);
                    self.control_capable = control_capable;
                    self.status_line = format!("Mirroring {device_name}");
                }
                BackendEvent::Disconnected => {
                    self.connected_name = None;
                    self.connected_transport = None;
                    self.control_capable = false;
                    self.texture = None;
                    self.last_uploaded_seq = 0;
                    self.ocr_result = None;
                    self.status_line = "Disconnected — ready for USB or AirPlay".to_string();
                }
                BackendEvent::AirPlayReady {
                    service_name,
                    local_ip,
                    port,
                } => {
                    self.airplay_info = Some((service_name, local_ip, port));
                }
                BackendEvent::DeviceClipboardReceived(text) => {
                    if ocr::copy_to_clipboard(&text).is_ok() {
                        self.toast = Some((
                            "Pulled iPhone clipboard to PC".to_string(),
                            Instant::now(),
                        ));
                    }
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
                    self.toast = Some((
                        format!("OCR found {count} text lines"),
                        Instant::now(),
                    ));
                }
                Err(e) => {
                    self.toast = Some((format!("OCR error: {e}"), Instant::now()));
                }
            }
        }
    }

    fn trigger_ocr(&mut self) {
        if self.ocr_busy {
            return;
        }
        let Some(frame) = self.frames.latest() else {
            self.toast = Some((
                "No mirrored frame to scan yet".to_string(),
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
        // Disable mipmaps so GPU doesn't regenerate mip chains 60x/sec for a 12MB live frame.
        const LOW_LATENCY_TEX_OPTS: TextureOptions = TextureOptions {
            magnification: egui::TextureFilter::Linear,
            minification: egui::TextureFilter::Linear,
            wrap_mode: egui::TextureWrapMode::ClampToEdge,
            mipmap_mode: None,
        };

        let frame = self.frames.latest()?;
        if frame.seq != self.last_uploaded_seq || self.texture.is_none() {
            // Zero-copy upload: hand the shared Arc<ColorImage> directly to wgpu (0ms CPU copy!)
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

    fn handle_global_shortcuts(&mut self, ctx: &egui::Context) {
        // Ctrl+Shift+O -> Instant OCR
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::O)) {
            self.trigger_ocr();
        }
        // Ctrl+Shift+P -> PIN Helper
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::P)) {
            self.drawer = if self.drawer == ActiveDrawer::Pin {
                ActiveDrawer::None
            } else {
                ActiveDrawer::Pin
            };
        }
        // Ctrl+H -> Home button
        if self.connected_name.is_some()
            && ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::H))
        {
            let _ = self
                .backend
                .cmd_tx
                .send(BackendCommand::Input(InputCommand::KeyPress(
                    SystemKey::Home,
                )));
        }
        // Ctrl+L -> Lock button
        if self.connected_name.is_some()
            && ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::L))
        {
            let _ = self
                .backend
                .cmd_tx
                .send(BackendCommand::Input(InputCommand::KeyPress(
                    SystemKey::Lock,
                )));
        }
        // Forward typed text when drawer is closed and connected
        if self.connected_name.is_some()
            && self.control_capable
            && self.drawer == ActiveDrawer::None
        {
            let events = ctx.input(|i| i.events.clone());
            for ev in events {
                match ev {
                    egui::Event::Text(text) if !text.is_empty() => {
                        let _ = self
                            .backend
                            .cmd_tx
                            .send(BackendCommand::Input(InputCommand::TypeText(text)));
                    }
                    egui::Event::Paste(text) if !text.is_empty() => {
                        let _ = self.backend.cmd_tx.send(BackendCommand::Input(
                            InputCommand::SetDeviceClipboard(text.clone()),
                        ));
                        let _ = self
                            .backend
                            .cmd_tx
                            .send(BackendCommand::Input(InputCommand::TypeText(text)));
                    }
                    egui::Event::Key {
                        key,
                        pressed: true,
                        modifiers,
                        ..
                    } if !modifiers.command => {
                        let sys = match key {
                            Key::Enter => Some(SystemKey::Enter),
                            Key::Backspace => Some(SystemKey::Backspace),
                            Key::Escape => Some(SystemKey::Escape),
                            Key::Tab => Some(SystemKey::Tab),
                            Key::ArrowUp => Some(SystemKey::ArrowUp),
                            Key::ArrowDown => Some(SystemKey::ArrowDown),
                            Key::ArrowLeft => Some(SystemKey::ArrowLeft),
                            Key::ArrowRight => Some(SystemKey::ArrowRight),
                            _ => None,
                        };
                        if let Some(k) = sys {
                            let _ = self
                                .backend
                                .cmd_tx
                                .send(BackendCommand::Input(InputCommand::KeyPress(k)));
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    fn draw_macos_titlebar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, palette: &MacPalette) {
        let bar_height = 40.0;
        let (bar_rect, bar_resp) = ui.allocate_exact_size(
            Vec2::new(ui.available_width(), bar_height),
            Sense::click_and_drag(),
        );

        // Drag window from titlebar
        if bar_resp.drag_started_by(egui::PointerButton::Primary) {
            ctx.send_viewport_cmd(ViewportCommand::StartDrag);
        }
        if bar_resp.double_clicked() {
            self.is_maximized = !self.is_maximized;
            self.effects_dirty = true;
            ctx.send_viewport_cmd(ViewportCommand::Maximized(self.is_maximized));
        }

        // Subtle bottom hairline
        ui.painter().line_segment(
            [bar_rect.left_bottom(), bar_rect.right_bottom()],
            Stroke::new(1.0, palette.border),
        );

        // Left: Authentic macOS traffic light buttons
        let lights_rect = Rect::from_min_size(
            Pos2::new(bar_rect.left() + 14.0, bar_rect.center().y - 7.0),
            Vec2::new(56.0, 14.0),
        );
        let lights_hovered = ui.rect_contains_pointer(lights_rect.expand(4.0));

        let buttons = [
            (Color32::from_rgb(255, 95, 86), "×", 0),
            (Color32::from_rgb(255, 189, 46), "−", 1),
            (Color32::from_rgb(39, 201, 63), "+", 2),
        ];
        for (idx, (color, glyph, action)) in buttons.iter().enumerate() {
            let center = Pos2::new(
                bar_rect.left() + 20.0 + idx as f32 * 20.0,
                bar_rect.center().y,
            );
            let r = Rect::from_center_size(center, Vec2::splat(13.0));
            let resp = ui.interact(r, ui.scope_id().with(("traffic", idx)), Sense::click());
            ui.painter().circle_filled(center, 6.2, *color);
            ui.painter()
                .circle_stroke(center, 6.2, Stroke::new(0.6, Color32::from_black_alpha(45)));
            if lights_hovered {
                ui.painter().text(
                    center,
                    egui::Align2::CENTER_CENTER,
                    *glyph,
                    egui::FontId::proportional(10.5),
                    Color32::from_rgba_unmultiplied(40, 15, 15, 200),
                );
            }
            if resp.clicked() {
                match action {
                    0 => ctx.send_viewport_cmd(ViewportCommand::Close),
                    1 => ctx.send_viewport_cmd(ViewportCommand::Minimized(true)),
                    2 => {
                        self.is_maximized = !self.is_maximized;
                        self.effects_dirty = true;
                        ctx.send_viewport_cmd(ViewportCommand::Maximized(self.is_maximized));
                    }
                    _ => {}
                }
            }
        }

        // Center: Device title & connection badge
        let title_text = self
            .connected_name
            .as_deref()
            .unwrap_or("ScreenX");
        ui.painter().text(
            bar_rect.center(),
            egui::Align2::CENTER_CENTER,
            title_text,
            egui::FontId::proportional(13.5),
            palette.text_primary,
        );

        // Right: Compact macOS toolbar pills
        let right_rect = Rect::from_min_max(
            Pos2::new(bar_rect.right() - 220.0, bar_rect.top() + 5.0),
            Pos2::new(bar_rect.right() - 10.0, bar_rect.bottom() - 5.0),
        );
        ui.scope_builder(egui::UiBuilder::new().max_rect(right_rect), |ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let disp_active = self.drawer == ActiveDrawer::Display;
                if pill_button(ui, "Style", disp_active, palette)
                    .on_hover_text("Theme, Frosted Glass & Display")
                    .clicked()
                {
                    self.drawer = if disp_active {
                        ActiveDrawer::None
                    } else {
                        ActiveDrawer::Display
                    };
                }

                let pin_active = self.drawer == ActiveDrawer::Pin;
                if pill_button(ui, "PIN", pin_active, palette)
                    .on_hover_text("PIN Unlock Helper (Ctrl+Shift+P)")
                    .clicked()
                {
                    self.drawer = if pin_active {
                        ActiveDrawer::None
                    } else {
                        ActiveDrawer::Pin
                    };
                }

                let ocr_active = self.drawer == ActiveDrawer::Ocr;
                if pill_button(ui, "OCR", ocr_active, palette)
                    .on_hover_text("Copy & Paste from OCR (Ctrl+Shift+O)")
                    .clicked()
                {
                    if ocr_active {
                        self.drawer = ActiveDrawer::None;
                    } else {
                        self.drawer = ActiveDrawer::Ocr;
                        if self.connected_name.is_some() && self.ocr_result.is_none() {
                            self.trigger_ocr();
                        }
                    }
                }
            });
        });
    }

    fn draw_idle_home(&mut self, ui: &mut egui::Ui, palette: &MacPalette) {
        let avail = ui.available_rect_before_wrap();
        let col_w = 380.0_f32.min((avail.width() - 32.0).max(280.0));
        let est_content_h = 430.0_f32;
        let top_pad = ((avail.height() - est_content_h) * 0.42).max(24.0);
        let col_left = avail.center().x - col_w * 0.5;
        let col_rect = Rect::from_min_max(
            Pos2::new(col_left, avail.top() + top_pad),
            Pos2::new(col_left + col_w, avail.bottom() - 16.0),
        );

        ui.scope_builder(egui::UiBuilder::new().max_rect(col_rect), |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.set_width(col_w);

                    // Compact centered App Mark pill (never stretches full-width)
                    ui.vertical_centered(|ui| {
                        ui.horizontal(|ui| {
                            let badge_w = 126.0;
                            let pad = ((col_w - badge_w) * 0.5).max(0.0);
                            ui.add_space(pad);
                            Frame::new()
                                .fill(palette.accent_soft)
                                .stroke(Stroke::new(1.0, palette.accent))
                                .corner_radius(CornerRadius::same(16))
                                .inner_margin(Margin::symmetric(20, 8))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new("ScreenX")
                                            .size(22.0)
                                            .strong()
                                            .color(palette.accent),
                                    );
                                });
                        });

                        ui.add_space(12.0);
                        ui.label(
                            RichText::new("iPhone & iPad Mirroring for Windows")
                                .size(16.0)
                                .strong()
                                .color(palette.text_primary),
                        );
                        ui.add_space(4.0);
                        ui.add(
                            egui::Label::new(
                                RichText::new(
                                    "Connect over USB for 60fps + remote control, or mirror over Wi-Fi AirPlay.",
                                )
                                .size(12.5)
                                .color(palette.text_secondary),
                            )
                            .wrap(),
                        );
                    });

                    ui.add_space(20.0);

                    // USB Devices card
                    Frame::new()
                        .fill(palette.card_bg)
                        .stroke(Stroke::new(1.0, palette.border))
                        .corner_radius(CornerRadius::same(14))
                        .inner_margin(Margin::same(14))
                        .show(ui, |ui| {
                            ui.set_width(col_w - 28.0);
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("USB Devices")
                                        .size(13.5)
                                        .strong()
                                        .color(palette.text_primary),
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    ui.label(
                                        RichText::new(format!("{} detected", self.devices.len()))
                                            .size(11.5)
                                            .color(palette.text_secondary),
                                    );
                                });
                            });
                            ui.add_space(8.0);

                            if self.devices.is_empty() {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(
                                            "Plug in your iPhone or iPad via USB and tap 'Trust This Computer'.",
                                        )
                                        .size(12.0)
                                        .color(palette.text_secondary),
                                    )
                                    .wrap(),
                                );
                            } else {
                                let devs = self.devices.clone();
                                for dev in devs {
                                    ui.horizontal(|ui| {
                                        ui.vertical(|ui| {
                                            ui.label(
                                                RichText::new(&dev.name)
                                                    .strong()
                                                    .color(palette.text_primary),
                                            );
                                            ui.label(
                                                RichText::new(format!(
                                                    "{} • iOS {}",
                                                    dev.model, dev.ios_version
                                                ))
                                                .size(11.0)
                                                .color(palette.text_secondary),
                                            );
                                        });
                                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                            if ui
                                                .add(
                                                    egui::Button::new(
                                                        RichText::new("Mirror")
                                                            .color(Color32::WHITE),
                                                    )
                                                    .fill(palette.accent)
                                                    .corner_radius(CornerRadius::same(8)),
                                                )
                                                .clicked()
                                            {
                                                let _ = self
                                                    .backend
                                                    .cmd_tx
                                                    .send(BackendCommand::ConnectUsb(dev.id.clone()));
                                            }
                                        });
                                    });
                                    ui.add_space(4.0);
                                }
                            }
                        });

                    ui.add_space(12.0);

                    // Wi-Fi AirPlay Receiver card
                    Frame::new()
                        .fill(palette.card_bg)
                        .stroke(Stroke::new(1.0, palette.border))
                        .corner_radius(CornerRadius::same(14))
                        .inner_margin(Margin::same(14))
                        .show(ui, |ui| {
                            ui.set_width(col_w - 28.0);
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("Wi-Fi AirPlay Receiver")
                                        .size(13.5)
                                        .strong()
                                        .color(palette.text_primary),
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    let (dot_col, lbl) = if self.airplay_info.is_some() {
                                        (palette.success, "Listening")
                                    } else {
                                        (palette.warning, "Starting...")
                                    };
                                    ui.label(RichText::new(lbl).size(11.5).color(dot_col));
                                });
                            });
                            ui.add_space(6.0);
                            if let Some((ref name, ref ip, port)) = self.airplay_info {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(format!(
                                            "On iPhone/iPad: Control Center -> Screen Mirroring -> \"{name}\""
                                        ))
                                        .size(12.0)
                                        .color(palette.text_primary),
                                    )
                                    .wrap(),
                                );
                                ui.add_space(2.0);
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(format!(
                                            "Supports older & newer iOS (video + PC audio) • {ip}:{port}"
                                        ))
                                        .size(11.0)
                                        .color(palette.text_secondary),
                                    )
                                    .wrap(),
                                );
                            } else {
                                ui.label(
                                    RichText::new("Advertising _airplay._tcp on local Wi-Fi...")
                                        .size(12.0)
                                        .color(palette.text_secondary),
                                );
                            }
                        });

                    ui.add_space(16.0);

                    // One-click 60fps Live Preview button
                    ui.vertical_centered(|ui| {
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new("Launch 60fps Live Preview")
                                        .size(13.0)
                                        .strong()
                                        .color(palette.text_primary),
                                )
                                .fill(palette.pill_bg)
                                .stroke(Stroke::new(1.0, palette.border))
                                .min_size(Vec2::new(220.0, 36.0))
                                .corner_radius(CornerRadius::same(10)),
                            )
                            .clicked()
                        {
                            let _ = self.backend.cmd_tx.send(BackendCommand::StartDemo);
                        }
                    });
                });
        });
    }

    fn draw_mirror_stage(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        palette: &MacPalette,
    ) {
        let Some((tex_size, _frame)) = self.upload_latest_frame(ctx) else {
            ui.centered_and_justified(|ui| {
                ui.vertical_centered(|ui| {
                    ui.add_space(120.0);
                    ui.spinner();
                    ui.add_space(10.0);
                    ui.label(
                        RichText::new(&self.status_line).color(palette.text_secondary),
                    );
                    ui.add_space(14.0);
                    if ui
                        .add(
                            egui::Button::new(RichText::new("Disconnect").color(palette.danger))
                                .fill(palette.pill_bg)
                                .corner_radius(CornerRadius::same(8)),
                        )
                        .clicked()
                    {
                        let _ = self.backend.cmd_tx.send(BackendCommand::Disconnect);
                    }
                });
            });
            return;
        };

        let avail = ui.available_rect_before_wrap();
        let bottom_bar_space = 56.0;
        let stage_rect = Rect::from_min_max(
            avail.min + Vec2::new(12.0, 10.0),
            Pos2::new(avail.max.x - 12.0, (avail.max.y - bottom_bar_space).max(avail.min.y + 80.0)),
        );

        let bezel_pad = if self.settings.show_bezel { 10.0 } else { 0.0 };
        let inner_avail = stage_rect.shrink(bezel_pad);
        let aspect = (tex_size.x / tex_size.y.max(1.0)).max(0.1);

        let draw_size = match self.settings.scale_mode {
            ScaleMode::Fit => {
                let w = inner_avail.width().min(inner_avail.height() * aspect);
                Vec2::new(w, w / aspect)
            }
            ScaleMode::Fill => {
                let w = inner_avail.width().max(inner_avail.height() * aspect);
                Vec2::new(w.min(inner_avail.width()), (w / aspect).min(inner_avail.height()))
            }
            ScaleMode::ActualSize => Vec2::new(
                tex_size.x.min(inner_avail.width()),
                tex_size.y.min(inner_avail.height()),
            ),
        };

        let screen_rect = Rect::from_center_size(stage_rect.center(), draw_size);

        // Optional sleek iPhone/iPad bezel
        if self.settings.show_bezel {
            let bezel_rect = screen_rect.expand(bezel_pad);
            ui.painter().rect_filled(
                bezel_rect,
                CornerRadius::same(34),
                Color32::from_rgb(16, 17, 20),
            );
            ui.painter().rect_stroke(
                bezel_rect,
                CornerRadius::same(34),
                Stroke::new(1.5, Color32::from_rgba_unmultiplied(255, 255, 255, 42)),
                egui::StrokeKind::Inside,
            );
        }

        // Render mirrored video texture via zero-copy GPU UV quad (instant 0ms rotation!)
        if let Some(tex) = &self.texture {
            let corner = if self.settings.show_bezel {
                CornerRadius::same(26)
            } else {
                CornerRadius::same(10)
            };
            draw_rotated_texture(ui.painter(), tex.id(), screen_rect, self.settings.rotation);
            // Subtle glass rim around screen
            ui.painter().rect_stroke(
                screen_rect,
                corner,
                Stroke::new(1.0, Color32::from_black_alpha(60)),
                egui::StrokeKind::Inside,
            );
        }

        // Interactive OCR clickable bounding boxes over mirrored screen
        let mut clicked_ocr = false;
        if self.ocr_show_overlay {
            if let Some(res) = &self.ocr_result {
                for (idx, line) in res.lines.iter().enumerate() {
                    let r = Rect::from_min_size(
                        Pos2::new(
                            screen_rect.left() + line.bounds.x * screen_rect.width(),
                            screen_rect.top() + line.bounds.y * screen_rect.height(),
                        ),
                        Vec2::new(
                            (line.bounds.w * screen_rect.width()).max(18.0),
                            (line.bounds.h * screen_rect.height()).max(14.0),
                        ),
                    );
                    let resp = ui.interact(r, ui.scope_id().with(("ocr_box", idx)), Sense::click());
                    let fill = if resp.hovered() {
                        Color32::from_rgba_unmultiplied(10, 132, 255, 85)
                    } else {
                        Color32::from_rgba_unmultiplied(10, 132, 255, 34)
                    };
                    ui.painter().rect_filled(r, CornerRadius::same(4), fill);
                    ui.painter().rect_stroke(
                        r,
                        CornerRadius::same(4),
                        Stroke::new(1.0, palette.accent),
                        egui::StrokeKind::Inside,
                    );
                    if resp.clicked() {
                        clicked_ocr = true;
                        if ocr::copy_to_clipboard(&line.text).is_ok() {
                            self.toast = Some((
                                format!("Copied: {}", line.text),
                                Instant::now(),
                            ));
                        }
                    }
                    resp.on_hover_text(format!("Click to copy: \"{}\"", line.text));
                }
            }
        }

        // Pointer & Scroll capture for interactive mouse/trackpad control
        if !clicked_ocr && self.control_capable {
            let resp = ui.interact(
                screen_rect,
                ui.scope_id().with("mirror-input-surface"),
                Sense::click_and_drag(),
            );
            if let Some(pos) = resp.interact_pointer_pos() {
                let rx = ((pos.x - screen_rect.left()) / screen_rect.width()).clamp(0.0, 1.0);
                let ry = ((pos.y - screen_rect.top()) / screen_rect.height()).clamp(0.0, 1.0);
                let (nx, ny) = unrotate_coords(rx, ry, self.settings.rotation);

                if resp.clicked() || resp.drag_started() {
                    let _ = self.backend.cmd_tx.send(BackendCommand::Input(
                        InputCommand::PointerDown { x: nx, y: ny },
                    ));
                } else if resp.dragged() {
                    let _ = self.backend.cmd_tx.send(BackendCommand::Input(
                        InputCommand::PointerMove { x: nx, y: ny },
                    ));
                }
                if resp.drag_stopped() {
                    let _ = self.backend.cmd_tx.send(BackendCommand::Input(
                        InputCommand::PointerUp { x: nx, y: ny },
                    ));
                }
            }
            if resp.hovered() {
                let scroll = ctx.input(|i| i.smooth_scroll_delta);
                if scroll.length_sq() > 1.0 {
                    let _ = self.backend.cmd_tx.send(BackendCommand::Input(
                        InputCommand::Scroll {
                            dx: scroll.x,
                            dy: scroll.y,
                        },
                    ));
                }
            }
        }

        // Optional FPS / Bitrate / Codec HUD badge
        if self.settings.show_stats_hud {
            let stats = self.frames.stats();
            let (disp_w, disp_h) = match self.settings.rotation {
                Rotation::Deg0 | Rotation::Deg180 => (stats.width, stats.height),
                Rotation::Deg90 | Rotation::Deg270 => (stats.height, stats.width),
            };
            let mbps_tag = if stats.bitrate_mbps > 0.05 {
                format!(" • {:.1} Mbps", stats.bitrate_mbps)
            } else {
                String::new()
            };
            let audio_tag = if stats.audio_active { " • Audio ON" } else { "" };
            let hud_text = format!(
                "{:.0} fps • {}x{}{}{} • {}",
                stats.fps, disp_w, disp_h, mbps_tag, audio_tag, stats.codec
            );
            let hud_pos = screen_rect.left_top() + Vec2::new(10.0, 10.0);
            let hud_w = (hud_text.len() as f32 * 6.3 + 22.0).max(210.0);
            let hud_rect = Rect::from_min_size(hud_pos, Vec2::new(hud_w, 24.0));
            ui.painter().rect_filled(
                hud_rect,
                CornerRadius::same(7),
                Color32::from_rgba_unmultiplied(12, 14, 18, 190),
            );
            ui.painter().text(
                hud_rect.center(),
                egui::Align2::CENTER_CENTER,
                hud_text,
                egui::FontId::proportional(10.5),
                Color32::from_rgb(225, 240, 255),
            );
        }

        // Floating macOS bottom pill toolbar
        let pill_w = 370.0_f32.min(avail.width() - 24.0);
        let pill_rect = Rect::from_center_size(
            Pos2::new(avail.center().x, avail.bottom() - 26.0),
            Vec2::new(pill_w, 36.0),
        );
        ui.painter().rect_filled(
            pill_rect,
            CornerRadius::same(18),
            palette.surface_bg,
        );
        ui.painter().rect_stroke(
            pill_rect,
            CornerRadius::same(18),
            Stroke::new(1.0, palette.border),
            egui::StrokeKind::Inside,
        );

        ui.scope_builder(egui::UiBuilder::new().max_rect(pill_rect.shrink2(Vec2::new(10.0, 4.0))), |ui| {
            ui.horizontal_centered(|ui| {
                if ui.small_button("Home").on_hover_text("Home (Ctrl+H)").clicked() {
                    let _ = self.backend.cmd_tx.send(BackendCommand::Input(
                        InputCommand::KeyPress(SystemKey::Home),
                    ));
                }
                if ui.small_button("Lock").on_hover_text("Lock Screen (Ctrl+L)").clicked() {
                    let _ = self.backend.cmd_tx.send(BackendCommand::Input(
                        InputCommand::KeyPress(SystemKey::Lock),
                    ));
                }
                if ui
                    .small_button(format!("{}°", self.settings.rotation.degrees()))
                    .on_hover_text("Rotate 90°")
                    .clicked()
                {
                    self.settings.rotation = self.settings.rotation.next();
                    self.last_uploaded_seq = 0;
                }
                if ui.small_button("OCR").on_hover_text("Scan text (Ctrl+Shift+O)").clicked() {
                    self.trigger_ocr();
                }
                let mute_lbl = if self.settings.audio_muted { "Muted" } else { "Audio" };
                if ui.small_button(mute_lbl).clicked() {
                    self.settings.audio_muted = !self.settings.audio_muted;
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui
                        .add(
                            egui::Button::new(RichText::new("Stop").color(palette.danger).size(11.5))
                                .corner_radius(CornerRadius::same(8)),
                        )
                        .clicked()
                    {
                        let _ = self.backend.cmd_tx.send(BackendCommand::Disconnect);
                    }
                });
            });
        });
    }
}

impl eframe::App for ScreenXApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        // Transparent clear color so Windows Acrylic/Mica frosted glass shows through!
        [0.0, 0.0, 0.0, 0.0]
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll_backend_events();
        self.handle_global_shortcuts(&ctx);

        // Sync audio settings
        self.audio.set_muted(self.settings.audio_muted);
        self.audio.set_volume(self.settings.audio_volume);

        // Sync Always-on-Top
        if self.settings.always_on_top != self.last_always_on_top {
            self.last_always_on_top = self.settings.always_on_top;
            let level = if self.settings.always_on_top {
                egui::WindowLevel::AlwaysOnTop
            } else {
                egui::WindowLevel::Normal
            };
            ctx.send_viewport_cmd(ViewportCommand::WindowLevel(level));
        }

        // Apply Windows 10/11 Acrylic / Mica / DWM rounded corners & dark mode
        if !self.effects_applied || self.effects_dirty {
            window_fx::apply_window_effects(
                frame,
                self.settings.glass_style,
                self.settings.dark_mode,
            );
            self.effects_applied = true;
            self.effects_dirty = false;
        }

        // Sync maximized state with OS viewport (handles Win+Up / snap too)
        if let Some(os_max) = ctx.input(|i| i.viewport().maximized) {
            if os_max != self.is_maximized {
                self.is_maximized = os_max;
                self.effects_dirty = true;
            }
        }

        let palette = MacPalette::from_settings(&self.settings);
        palette.apply_to_egui(&ctx, self.settings.dark_mode);

        // Main outer macOS-styled frosted container (flush corners when maximized)
        let outer_corner = if self.is_maximized {
            CornerRadius::ZERO
        } else {
            CornerRadius::same(12)
        };
        let outer_frame = Frame::new()
            .fill(palette.window_bg)
            .stroke(if self.is_maximized {
                Stroke::NONE
            } else {
                Stroke::new(1.0, palette.border)
            })
            .corner_radius(outer_corner)
            .inner_margin(Margin::ZERO);

        egui::CentralPanel::default()
            .frame(outer_frame)
            .show(ui, |ui| {
                // Top macOS titlebar
                self.draw_macos_titlebar(ui, &ctx, &palette);

                // Optional right slide-over drawer (OCR / PIN / Display)
                let mut run_ocr = false;
                let mut restart_airplay = false;
                let mut bitrate_changed: Option<u32> = None;
                let mut remote_control_changed: Option<bool> = None;
                let mut pending_inputs = Vec::new();

                if self.drawer != ActiveDrawer::None {
                    egui::Panel::right("screenx-drawer")
                        .resizable(false)
                        .exact_size(275.0)
                        .frame(
                            Frame::new()
                                .fill(palette.surface_bg)
                                .stroke(Stroke::new(1.0, palette.border))
                                .inner_margin(Margin::same(14)),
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
                                    &mut pending_inputs,
                                    &mut self.toast,
                                );
                            }
                            ActiveDrawer::Pin => {
                                draw_pin_drawer(
                                    ui,
                                    &palette,
                                    &mut self.pin_state,
                                    self.control_capable,
                                    &mut pending_inputs,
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
                                    &mut bitrate_changed,
                                    &mut remote_control_changed,
                                );
                            }
                            ActiveDrawer::None => {}
                        });
                }

                if let Some(mbps) = bitrate_changed {
                    let _ = self
                        .backend
                        .cmd_tx
                        .send(BackendCommand::SetBitrateMbps(mbps));
                    self.toast = Some((
                        format!("USB video bitrate set to {mbps} Mbps"),
                        Instant::now(),
                    ));
                }

                if let Some(enabled) = remote_control_changed {
                    let _ = self
                        .backend
                        .cmd_tx
                        .send(BackendCommand::SetRemoteControl(enabled));
                    let msg = if enabled {
                        "Remote control HID diaktifkan (mouse & keyboard PC aktif)"
                    } else {
                        "Remote control HID dimatikan (AssistiveTouch iPhone kembali normal)"
                    };
                    self.toast = Some((msg.to_string(), Instant::now()));
                }

                for cmd in pending_inputs {
                    let _ = self.backend.cmd_tx.send(BackendCommand::Input(cmd));
                }
                if run_ocr {
                    self.trigger_ocr();
                }
                if restart_airplay {
                    let _ = self.backend.cmd_tx.send(BackendCommand::RestartAirPlay(
                        self.settings.airplay_name.clone(),
                    ));
                    self.toast = Some((
                        format!("AirPlay renamed to '{}'", self.settings.airplay_name),
                        Instant::now(),
                    ));
                }

                // Main stage: Mirrored iPhone/iPad screen or Idle device picker
                if self.connected_name.is_some() {
                    self.draw_mirror_stage(ui, &ctx, &palette);
                } else {
                    self.draw_idle_home(ui, &palette);
                }

                // Floating bottom-anchored toast notification with clean wrapping & dismiss
                let mut dismiss_toast = false;
                if let Some((msg, when)) = self.toast.clone() {
                    if when.elapsed() < Duration::from_secs(5) {
                        let bottom_offset = if self.connected_name.is_some() {
                            -68.0
                        } else {
                            -22.0
                        };
                        let max_w = (ui.max_rect().width() - 48.0).clamp(240.0, 520.0);
                        egui::Area::new(egui::Id::unique("screenx-toast"))
                            .order(egui::Order::Foreground)
                            .anchor(egui::Align2::CENTER_BOTTOM, Vec2::new(0.0, bottom_offset))
                            .show(&ctx, |ui| {
                                Frame::new()
                                    .fill(Color32::from_rgba_unmultiplied(22, 24, 30, 242))
                                    .stroke(Stroke::new(
                                        1.0,
                                        Color32::from_rgba_unmultiplied(255, 255, 255, 36),
                                    ))
                                    .corner_radius(CornerRadius::same(12))
                                    .inner_margin(Margin::symmetric(14, 9))
                                    .show(ui, |ui| {
                                        ui.set_max_width(max_w);
                                        ui.horizontal(|ui| {
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(&msg)
                                                        .size(12.0)
                                                        .color(Color32::from_rgb(240, 244, 252)),
                                                )
                                                .wrap(),
                                            );
                                            ui.add_space(6.0);
                                            if ui
                                                .add(
                                                    egui::Button::new(
                                                        RichText::new("×")
                                                            .size(13.0)
                                                            .color(palette.text_secondary),
                                                    )
                                                    .frame(false),
                                                )
                                                .clicked()
                                            {
                                                dismiss_toast = true;
                                            }
                                        });
                                    });
                            });
                        ctx.request_repaint_after(Duration::from_millis(100));
                    } else {
                        dismiss_toast = true;
                    }
                }
                if dismiss_toast {
                    self.toast = None;
                }
            });

        // Keep device polling UI responsive even when idle
        if self.connected_name.is_none() {
            ctx.request_repaint_after(Duration::from_millis(500));
        }
    }
}

fn pill_button(
    ui: &mut egui::Ui,
    label: &str,
    active: bool,
    palette: &MacPalette,
) -> egui::Response {
    let fill = if active {
        palette.accent
    } else {
        palette.pill_bg
    };
    let text_col = if active {
        Color32::WHITE
    } else {
        palette.text_primary
    };
    ui.add(
        egui::Button::new(RichText::new(label).size(11.5).strong().color(text_col))
            .fill(fill)
            .corner_radius(CornerRadius::same(8))
            .min_size(Vec2::new(42.0, 24.0)),
    )
}

fn unrotate_coords(rx: f32, ry: f32, rot: Rotation) -> (f32, f32) {
    match rot {
        Rotation::Deg0 => (rx, ry),
        Rotation::Deg90 => (ry, 1.0 - rx),
        Rotation::Deg180 => (1.0 - rx, 1.0 - ry),
        Rotation::Deg270 => (1.0 - ry, rx),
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
