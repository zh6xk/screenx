use std::time::Instant;

use egui::{Align, Color32, CornerRadius, Frame, Layout, Margin, RichText, Stroke, Ui, Vec2};

use crate::ocr;
use crate::state::{
    DisplaySettings, DockStatusBarMode, GlassStyle, InputCommand, OcrResult, ScaleMode,
    UsbMirrorMode,
};
use crate::ui::theme::{
    MacPalette, drawer_header, ink_pill_button, section_card, segment_button, semibold,
    tactile_pill_slider, tokens,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveDrawer {
    None,
    Ocr,
    Pin,
    Display,
}

pub struct PinHelperState {
    pub digits: String,
    pub alphanumeric: bool,
    pub show_digits: bool,
    pub remember_in_session: bool,
    pub saved_session_pin: Option<String>,
}

impl Default for PinHelperState {
    fn default() -> Self {
        Self {
            digits: String::new(),
            alphanumeric: false,
            show_digits: false,
            remember_in_session: false,
            saved_session_pin: None,
        }
    }
}

/// Renders the Windows WinRT OCR & Clipboard Bridge inspector panel.
#[allow(clippy::too_many_arguments)]
pub fn draw_ocr_drawer(
    ui: &mut Ui,
    palette: &MacPalette,
    ocr_result: &Option<OcrResult>,
    ocr_busy: bool,
    control_capable: bool,
    filter_query: &str,
    show_overlay: &mut bool,
    on_run_ocr: &mut bool,
    show_close: bool,
    on_close: &mut bool,
    on_send_input: &mut Vec<InputCommand>,
    toast: &mut Option<(String, Instant)>,
) {
    drawer_header(
        ui,
        palette,
        "OCR & Clipboard",
        "Extract clickable text from the live frame",
        show_close,
        on_close,
    );

    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            section_card(ui, palette, Some("SCREEN CAPTURE"), |ui| {
                if ocr_busy {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(
                            RichText::new("Scanning frame with Windows OCR...")
                                .size(tokens::text::BODY)
                                .color(palette.text_secondary),
                        );
                    });
                } else if ink_pill_button(
                    ui,
                    "Scan Current Frame (Ctrl+Shift+O)",
                    palette,
                    Vec2::new(ui.available_width(), 34.0),
                )
                .clicked()
                {
                    *on_run_ocr = true;
                }

                ui.add_space(tokens::space::XS);
                ui.checkbox(show_overlay, "Highlight detected text boxes on stage");
            });

            ui.add_space(tokens::space::SM);

            section_card(ui, palette, Some("CLIPBOARD BRIDGE"), |ui| {
                ui.horizontal(|ui| {
                    let half_w = ((ui.available_width() - tokens::space::SM) * 0.5).max(84.0);
                    let paste_btn = ui
                        .add_enabled(
                            control_capable,
                            egui::Button::new(semibold(
                                "PC -> iPhone",
                                tokens::text::BODY,
                                if control_capable {
                                    Color32::WHITE
                                } else {
                                    palette.text_muted
                                },
                            ))
                            .fill(if control_capable {
                                palette.accent
                            } else {
                                palette.control_bg
                            })
                            .stroke(Stroke::NONE)
                            .corner_radius(CornerRadius::same(tokens::radius::MD))
                            .min_size(Vec2::new(half_w, 30.0)),
                        )
                        .on_hover_text("Send Windows clipboard text to iPhone")
                        .on_disabled_hover_text(
                            "Enable Remote Control (HID) in Style to type clipboard text",
                        );

                    if paste_btn.clicked() {
                        match ocr::read_from_clipboard() {
                            Ok(text) if !text.is_empty() => {
                                on_send_input.push(InputCommand::SetDeviceClipboard(text.clone()));
                                on_send_input.push(InputCommand::TypeText(text));
                                *toast =
                                    Some(("Sent PC clipboard to iPhone".into(), Instant::now()));
                            }
                            _ => {
                                *toast =
                                    Some(("Windows clipboard is empty".into(), Instant::now()));
                            }
                        }
                    }

                    if ui
                        .add(
                            egui::Button::new(semibold(
                                "Pull iPhone",
                                tokens::text::BODY,
                                palette.text_primary,
                            ))
                            .fill(palette.control_bg)
                            .stroke(Stroke::new(1.0, palette.border))
                            .corner_radius(CornerRadius::same(tokens::radius::MD))
                            .min_size(Vec2::new(half_w, 30.0)),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text("Fetch iOS pasteboard to Windows clipboard (CoreDevice)")
                        .clicked()
                    {
                        on_send_input.push(InputCommand::PullDeviceClipboard);
                    }
                });
            });

            ui.add_space(tokens::space::MD);

            let Some(res) = ocr_result else {
                section_card(ui, palette, None, |ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(
                                "Start mirroring or launch 60fps Live Preview, then click 'Scan Current Frame' to extract text.",
                            )
                            .size(tokens::text::BODY)
                            .color(palette.text_secondary),
                        )
                        .wrap(),
                    );
                });
                return;
            };

            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!(
                        "{} lines • {} • {} ms",
                        res.lines.len(),
                        res.language,
                        res.duration_ms
                    ))
                    .size(tokens::text::CAPTION)
                    .color(palette.text_secondary),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if !res.full_text.is_empty()
                        && ui
                            .add(
                                egui::Button::new(semibold(
                                    "Copy All",
                                    tokens::text::CAPTION,
                                    palette.accent,
                                ))
                                .fill(palette.accent_soft)
                                .stroke(Stroke::new(1.0, palette.accent))
                                .corner_radius(CornerRadius::same(tokens::radius::PILL))
                                .min_size(Vec2::new(68.0, 24.0)),
                            )
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                    {
                        if ocr::copy_to_clipboard(&res.full_text).is_ok() {
                            *toast = Some(("Copied all OCR text".into(), Instant::now()));
                        }
                    }
                });
            });

            ui.add_space(tokens::space::SM);

            let q = filter_query.trim().to_lowercase();
            let filtered: Vec<_> = res
                .lines
                .iter()
                .filter(|l| q.is_empty() || l.text.to_lowercase().contains(&q))
                .collect();

            if filtered.is_empty() {
                section_card(ui, palette, None, |ui| {
                    ui.label(
                        RichText::new("No matching text lines on the current frame.")
                            .size(tokens::text::BODY)
                            .color(palette.text_secondary),
                    );
                });
                return;
            }

            for line in filtered {
                Frame::new()
                    .fill(palette.card_bg)
                    .stroke(Stroke::new(1.0, palette.border))
                    .shadow(palette.soft_tile_shadow())
                    .corner_radius(CornerRadius::same(tokens::radius::LG))
                    .inner_margin(Margin::symmetric(12, 8))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&line.text)
                                        .size(tokens::text::BODY)
                                        .color(palette.text_primary),
                                )
                                .wrap(),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui
                                    .add(
                                        egui::Button::new(semibold(
                                            "Copy",
                                            tokens::text::MICRO,
                                            palette.text_primary,
                                        ))
                                        .fill(palette.control_bg)
                                        .stroke(Stroke::new(1.0, palette.border))
                                        .corner_radius(CornerRadius::same(tokens::radius::SM))
                                        .min_size(Vec2::new(48.0, 24.0)),
                                    )
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .clicked()
                                {
                                    if ocr::copy_to_clipboard(&line.text).is_ok() {
                                        *toast = Some((
                                            format!("Copied: {}", line.text),
                                            Instant::now(),
                                        ));
                                    }
                                }
                            });
                        });
                    });
                ui.add_space(tokens::space::XS);
            }
        });
}

/// Renders the tactile Soft-UI PIN Unlock keypad inspector.
pub fn draw_pin_drawer(
    ui: &mut Ui,
    palette: &MacPalette,
    pin: &mut PinHelperState,
    control_capable: bool,
    show_close: bool,
    on_close: &mut bool,
    on_send_input: &mut Vec<InputCommand>,
    toast: &mut Option<(String, Instant)>,
) {
    drawer_header(
        ui,
        palette,
        "PIN Unlock Helper",
        "Send iOS lock-screen passcode over USB HID",
        show_close,
        on_close,
    );

    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            if !control_capable {
                Frame::new()
                    .fill(palette.warning_soft)
                    .stroke(Stroke::new(1.0, palette.warning))
                    .corner_radius(CornerRadius::same(tokens::radius::LG))
                    .inner_margin(Margin::same(12))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.label(semibold(
                            "Remote Input Disabled",
                            tokens::text::BODY,
                            palette.warning,
                        ));
                        ui.add_space(2.0);
                        ui.add(
                            egui::Label::new(
                                RichText::new(
                                    "Enable 'Remote control (PC mouse/keyboard)' in Style over USB to send passcodes. AirPlay sessions are view-only.",
                                )
                                .size(tokens::text::CAPTION)
                                .color(palette.text_primary),
                            )
                            .wrap(),
                        );
                    });
                ui.add_space(tokens::space::SM);
            }

            section_card(ui, palette, Some("PASSCODE PAD"), |ui| {
                Frame::new()
                    .fill(palette.control_bg)
                    .stroke(Stroke::new(1.0, palette.border))
                    .corner_radius(CornerRadius::same(tokens::radius::LG))
                    .inner_margin(Margin::symmetric(12, 10))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        if pin.alphanumeric {
                            ui.add(
                                egui::TextEdit::singleline(&mut pin.digits)
                                    .password(!pin.show_digits)
                                    .hint_text("Enter alphanumeric passcode...")
                                    .desired_width(f32::INFINITY),
                            );
                        } else {
                            let display = if pin.digits.is_empty() {
                                "•  •  •  •  •  •".to_string()
                            } else if pin.show_digits {
                                pin.digits.clone()
                            } else {
                                "●  ".repeat(pin.digits.len()).trim().to_string()
                            };
                            ui.centered_and_justified(|ui| {
                                ui.label(semibold(
                                    display,
                                    20.0,
                                    if pin.digits.is_empty() {
                                        palette.text_muted
                                    } else {
                                        palette.text_primary
                                    },
                                ));
                            });
                        }
                    });

                if !pin.alphanumeric {
                    ui.add_space(tokens::space::MD);
                    let rows = [
                        ["1", "2", "3"],
                        ["4", "5", "6"],
                        ["7", "8", "9"],
                        ["Clr", "0", "⌫"],
                    ];
                    for row in rows {
                        ui.horizontal(|ui| {
                            let btn_w = (ui.available_width() - tokens::space::SM * 2.0) / 3.0;
                            for label in row {
                                if ui
                                    .add_sized(
                                        Vec2::new(btn_w, 38.0),
                                        egui::Button::new(semibold(
                                            label,
                                            tokens::text::SECTION,
                                            palette.text_primary,
                                        ))
                                        .fill(palette.subcard_bg)
                                        .stroke(Stroke::new(1.0, palette.border_strong))
                                        .corner_radius(CornerRadius::same(tokens::radius::LG)),
                                    )
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .clicked()
                                {
                                    match label {
                                        "Clr" => pin.digits.clear(),
                                        "⌫" => {
                                            pin.digits.pop();
                                        }
                                        d => {
                                            if pin.digits.len() < 12 {
                                                pin.digits.push_str(d);
                                            }
                                        }
                                    }
                                }
                            }
                        });
                        ui.add_space(tokens::space::XS);
                    }
                }

                ui.add_space(tokens::space::SM);

                let can_send = control_capable && !pin.digits.is_empty();
                let unlock_btn = ui
                    .add_enabled(
                        can_send,
                        egui::Button::new(semibold(
                            "Unlock Device",
                            tokens::text::LABEL,
                            if can_send {
                                Color32::WHITE
                            } else {
                                palette.text_muted
                            },
                        ))
                        .fill(if can_send {
                            palette.accent
                        } else {
                            palette.control_bg
                        })
                        .stroke(Stroke::NONE)
                        .min_size(Vec2::new(ui.available_width(), 36.0))
                        .corner_radius(CornerRadius::same(tokens::radius::PILL)),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_disabled_hover_text(if !control_capable {
                        "Requires Remote Control (HID) over USB"
                    } else {
                        "Enter a passcode first"
                    });

                if unlock_btn.clicked() {
                    let code = pin.digits.clone();
                    if pin.remember_in_session {
                        pin.saved_session_pin = Some(code.clone());
                    }
                    on_send_input.push(InputCommand::UnlockPin(code));
                    *toast = Some(("Sent PIN unlock sequence".into(), Instant::now()));
                    if !pin.remember_in_session {
                        pin.digits.clear();
                    }
                }

                if let Some(saved) = pin.saved_session_pin.clone() {
                    ui.add_space(tokens::space::XS);
                    if ui
                        .add_enabled(
                            control_capable,
                            egui::Button::new(semibold(
                                "Quick Unlock (Session PIN)",
                                tokens::text::BODY,
                                palette.ink_fg,
                            ))
                            .fill(palette.ink_bg)
                            .corner_radius(CornerRadius::same(tokens::radius::PILL))
                            .min_size(Vec2::new(ui.available_width(), 32.0)),
                        )
                        .clicked()
                    {
                        on_send_input.push(InputCommand::UnlockPin(saved));
                        *toast = Some(("Sent saved session PIN".into(), Instant::now()));
                    }
                }
            });

            ui.add_space(tokens::space::SM);

            section_card(ui, palette, Some("SECURITY OPTIONS"), |ui| {
                ui.checkbox(&mut pin.alphanumeric, "Alphanumeric passcode");
                ui.checkbox(&mut pin.show_digits, "Show typed characters");
                ui.checkbox(
                    &mut pin.remember_in_session,
                    "Remember in RAM (this session only)",
                );
            });
        });
}

/// Renders the Ceramic / Frosted Glass, HEVC Bitrate, HID & Audio settings panel.
#[allow(clippy::too_many_arguments)]
pub fn draw_display_drawer(
    ui: &mut Ui,
    palette: &MacPalette,
    settings: &mut DisplaySettings,
    airplay_name_draft: &mut String,
    effects_dirty: &mut bool,
    restart_airplay: &mut bool,
    usb_mode_changed: &mut Option<UsbMirrorMode>,
    dock_options_changed: &mut Option<(DockStatusBarMode, bool)>,
    bitrate_changed: &mut Option<u32>,
    remote_control_changed: &mut Option<bool>,
    show_close: bool,
    on_close: &mut bool,
) {
    drawer_header(
        ui,
        palette,
        "Style & Stream",
        "Ceramic surfaces, frosted glass & HEVC pipeline",
        show_close,
        on_close,
    );

    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            section_card(ui, palette, Some("APPEARANCE & MATERIAL"), |ui| {
                ui.label(
                    RichText::new("Color Mode")
                        .size(tokens::text::CAPTION)
                        .color(palette.text_secondary),
                );
                ui.horizontal(|ui| {
                    let half_w = ((ui.available_width() - tokens::space::SM) * 0.5).max(80.0);
                    if segment_button(ui, "Ceramic Light", !settings.dark_mode, palette, half_w)
                        .clicked()
                        && settings.dark_mode
                    {
                        settings.dark_mode = false;
                        *effects_dirty = true;
                    }
                    if segment_button(ui, "Obsidian Dark", settings.dark_mode, palette, half_w)
                        .clicked()
                        && !settings.dark_mode
                    {
                        settings.dark_mode = true;
                        *effects_dirty = true;
                    }
                });

                ui.add_space(tokens::space::SM);
                ui.label(
                    RichText::new("Window Backdrop (Win 10/11 DWM)")
                        .size(tokens::text::CAPTION)
                        .color(palette.text_secondary),
                );
                ui.horizontal(|ui| {
                    let third_w =
                        ((ui.available_width() - tokens::space::SM * 2.0) / 3.0).max(58.0);
                    for (style, label) in [
                        (GlassStyle::FrostedAcrylic, "Frosted"),
                        (GlassStyle::FrostedMica, "Mica"),
                        (GlassStyle::Solid, "Ceramic"),
                    ] {
                        if segment_button(
                            ui,
                            label,
                            settings.glass_style == style,
                            palette,
                            third_w,
                        )
                        .clicked()
                            && settings.glass_style != style
                        {
                            settings.glass_style = style;
                            *effects_dirty = true;
                        }
                    }
                });

                if settings.glass_style != GlassStyle::Solid {
                    ui.add_space(tokens::space::SM);
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Frosted Tint")
                                .size(tokens::text::CAPTION)
                                .color(palette.text_secondary),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(semibold(
                                format!("{:.0}%", settings.glass_opacity * 100.0),
                                tokens::text::CAPTION,
                                palette.text_primary,
                            ));
                        });
                    });
                    tactile_pill_slider(
                        ui,
                        &mut settings.glass_opacity,
                        0.35..=0.98,
                        true,
                        palette,
                    );
                }
            });

            ui.add_space(tokens::space::SM);

            section_card(ui, palette, Some("USB MIRRORING ENGINE"), |ui| {
                ui.label(
                    RichText::new("Protokol Koneksi USB iPhone")
                        .size(tokens::text::CAPTION)
                        .color(palette.text_secondary),
                );
                ui.horizontal(|ui| {
                    let half_w = ((ui.available_width() - tokens::space::SM) * 0.5).max(80.0);
                    for (mode, tip) in [
                        (
                            UsbMirrorMode::DockConnector,
                            "Mode DouWan: iPhone tampil sebagai 'Dock Connector', Audio LPCM Lossless zero-delay, tanpa Developer Mode / DDI.",
                        ),
                        (
                            UsbMirrorMode::CoreDevice,
                            "Mode CoreDevice iOS 17+: iPhone tampil sebagai 'Paired Computer', mendukung kontrol Mouse & Keyboard HID.",
                        ),
                    ] {
                        if segment_button(
                            ui,
                            mode.short_label(),
                            settings.usb_mirror_mode == mode,
                            palette,
                            half_w,
                        )
                        .on_hover_text(tip)
                        .clicked()
                            && settings.usb_mirror_mode != mode
                        {
                            settings.usb_mirror_mode = mode;
                            *usb_mode_changed = Some(mode);
                        }
                    }
                });

                if settings.usb_mirror_mode == UsbMirrorMode::CoreDevice {
                    ui.add_space(tokens::space::SM);
                    ui.label(
                        RichText::new("Hardware HEVC Bitrate Cap")
                            .size(tokens::text::CAPTION)
                            .color(palette.text_secondary),
                    );
                    ui.horizontal(|ui| {
                        let qtr_w =
                            ((ui.available_width() - tokens::space::SM * 3.0) / 4.0).max(46.0);
                        for (mbps, label, tip) in [
                            (12u32, "12M", "Ultra-cool battery saver (12 Mbps)"),
                            (20, "20M ★", "PUBG 120Hz Sweet Spot — tajam & dingin (20 Mbps)"),
                            (30, "30M", "High clarity studio quality (30 Mbps)"),
                            (45, "45M", "Maximum USB bitrate (45 Mbps)"),
                        ] {
                            if segment_button(
                                ui,
                                label,
                                settings.video_bitrate_mbps == mbps,
                                palette,
                                qtr_w,
                            )
                            .on_hover_text(tip)
                            .clicked()
                                && settings.video_bitrate_mbps != mbps
                            {
                                settings.video_bitrate_mbps = mbps;
                                *bitrate_changed = Some(mbps);
                            }
                        }
                    });

                    ui.add_space(tokens::space::SM);
                    if ui
                        .checkbox(
                            &mut settings.remote_control_enabled,
                            "Remote control (PC mouse & keyboard HID)",
                        )
                        .on_hover_text(
                            "Off by default so iPhone AssistiveTouch stays normal without showing a dotted pointer.",
                        )
                        .changed()
                    {
                        *remote_control_changed = Some(settings.remote_control_enabled);
                    }
                    ui.add(
                        egui::Label::new(
                            RichText::new(if settings.remote_control_enabled {
                                "HID Active: click, drag, type & PIN unlock enabled."
                            } else {
                                "View Only: iPhone AssistiveTouch remains native."
                            })
                            .size(tokens::text::CAPTION)
                            .color(palette.text_muted),
                        )
                        .wrap(),
                    );
                } else {
                    ui.add_space(tokens::space::SM);
                    ui.label(
                        RichText::new("Status Bar Dock (Jam & Baterai)")
                            .size(tokens::text::CAPTION)
                            .color(palette.text_secondary),
                    );
                    ui.horizontal(|ui| {
                        let half_w = ((ui.available_width() - tokens::space::SM) * 0.5).max(80.0);
                        for (sb_mode, tip) in [
                            (
                                DockStatusBarMode::PureNative,
                                "Dock Connector Murni (Valeria=false, 1920x1200): jam asli & baterai asli iPhone tanpa override 9:41.",
                            ),
                            (
                                DockStatusBarMode::Presentation941,
                                "Mode Presentasi Apple/DouWan (Valeria=true): jam 9:41 & indikator baterai penuh.",
                            ),
                        ] {
                            if segment_button(
                                ui,
                                sb_mode.short_label(),
                                settings.dock_status_bar_mode == sb_mode,
                                palette,
                                half_w,
                            )
                            .on_hover_text(tip)
                            .clicked()
                                && settings.dock_status_bar_mode != sb_mode
                            {
                                settings.dock_status_bar_mode = sb_mode;
                                *dock_options_changed =
                                    Some((settings.dock_status_bar_mode, settings.dock_auto_trim_bars));
                            }
                        }
                    });

                    if settings.dock_status_bar_mode == DockStatusBarMode::PureNative {
                        ui.add_space(tokens::space::XS);
                        if ui
                            .checkbox(
                                &mut settings.dock_auto_trim_bars,
                                "Auto-rapikan bingkai hitam (Portrait & Landscape penuh)",
                            )
                            .on_hover_text(
                                "Otomatis menghapus bingkai hitam kanan/kiri HDMI saat Portrait & atas/bawah saat game Landscape.",
                            )
                            .changed()
                        {
                            *dock_options_changed =
                                Some((settings.dock_status_bar_mode, settings.dock_auto_trim_bars));
                        }
                    }

                    ui.add_space(tokens::space::XS);
                    ui.add(
                        egui::Label::new(
                            RichText::new(match settings.dock_status_bar_mode {
                                DockStatusBarMode::PureNative => {
                                    "Dock Connector Murni aktif: jam & persentase baterai asli iPhone tetap tampil dengan audio LPCM 48 kHz lossless."
                                }
                                DockStatusBarMode::Presentation941 => {
                                    "Mode Presentasi 9:41 aktif: output iPhone 'Dock Connector' dengan status bar bersih 9:41 & audio LPCM 48 kHz."
                                }
                            })
                            .size(tokens::text::CAPTION)
                            .color(palette.text_muted),
                        )
                        .wrap(),
                    );
                }
            });

            ui.add_space(tokens::space::SM);

            section_card(ui, palette, Some("STAGE PRESENTATION"), |ui| {
                settings.scale_mode = ScaleMode::Fit;
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Viewport Scaling")
                            .size(tokens::text::CAPTION)
                            .color(palette.text_secondary),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(semibold(
                            "Auto-Fit (Terkunci Proporsional)",
                            tokens::text::CAPTION,
                            palette.accent,
                        ));
                    });
                });

                ui.add_space(tokens::space::SM);
                ui.checkbox(&mut settings.always_on_top, "Pin window always on top");
                ui.checkbox(&mut settings.show_stats_hud, "Show live FPS & bitrate pill");
            });

            ui.add_space(tokens::space::SM);

            section_card(ui, palette, Some("AUDIO & AIRPLAY NODE"), |ui| {
                ui.horizontal(|ui| {
                    ui.checkbox(&mut settings.audio_muted, "Mute PC Audio");
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(semibold(
                            if settings.audio_muted {
                                "Muted".to_string()
                            } else {
                                format!("{:.0}%", settings.audio_volume * 100.0)
                            },
                            tokens::text::CAPTION,
                            palette.text_primary,
                        ));
                    });
                });
                tactile_pill_slider(
                    ui,
                    &mut settings.audio_volume,
                    0.0..=1.0,
                    !settings.audio_muted,
                    palette,
                );

                ui.add_space(tokens::space::SM);
                ui.label(
                    RichText::new("AirPlay Receiver Name")
                        .size(tokens::text::CAPTION)
                        .color(palette.text_secondary),
                );
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(airplay_name_draft)
                            .desired_width((ui.available_width() - 74.0).max(100.0)),
                    );
                    if ink_pill_button(ui, "Apply", palette, Vec2::new(62.0, 28.0)).clicked() {
                        settings.airplay_name = airplay_name_draft.trim().to_string();
                        *restart_airplay = true;
                    }
                });
            });
        });
}
