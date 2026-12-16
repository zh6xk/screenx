use egui::{Align, Color32, CornerRadius, Frame, Layout, Margin, RichText, Stroke, Ui, Vec2};

use crate::ocr;
use crate::state::{DisplaySettings, GlassStyle, InputCommand, OcrResult, ScaleMode};
use crate::ui::theme::{MacPalette, drawer_header, section_card, segment_button, tokens};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveDrawer {
    None,
    Ocr,
    Pin,
    Display,
}

#[derive(Default)]
pub struct PinHelperState {
    pub digits: String,
    pub alphanumeric: bool,
    pub remember_in_session: bool,
    pub saved_session_pin: Option<String>,
    pub show_digits: bool,
}

/// Renders the OCR Copy & Paste side drawer.
pub fn draw_ocr_drawer(
    ui: &mut Ui,
    palette: &MacPalette,
    ocr_result: &Option<OcrResult>,
    ocr_busy: bool,
    control_capable: bool,
    show_overlay: &mut bool,
    on_run_ocr: &mut bool,
    on_close: &mut bool,
    on_send_input: &mut Vec<InputCommand>,
    toast: &mut Option<(String, std::time::Instant)>,
) {
    drawer_header(ui, palette, "OCR Copy & Paste", on_close);

    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            section_card(ui, palette, Some("SCREEN CAPTURE"), |ui| {
                let scan_btn = ui.add_enabled(
                    !ocr_busy,
                    egui::Button::new(
                        RichText::new(if ocr_busy {
                            "Scanning..."
                        } else {
                            "Scan Screen (Ctrl+Shift+O)"
                        })
                        .size(tokens::text::LABEL)
                        .strong()
                        .color(Color32::WHITE),
                    )
                    .fill(if ocr_busy {
                        palette.control_bg
                    } else {
                        palette.accent
                    })
                    .stroke(Stroke::NONE)
                    .corner_radius(CornerRadius::same(tokens::radius::MD))
                    .min_size(Vec2::new(ui.available_width(), 32.0)),
                );
                if scan_btn.clicked() {
                    *on_run_ocr = true;
                }

                ui.add_space(tokens::space::XS);
                ui.checkbox(show_overlay, "Highlight detected text on screen");
            });

            ui.add_space(tokens::space::SM);

            section_card(ui, palette, Some("CLIPBOARD BRIDGE"), |ui| {
                ui.horizontal(|ui| {
                    let half_w = ((ui.available_width() - tokens::space::SM) * 0.5).max(80.0);
                    let paste_btn = ui
                        .add_enabled(
                            control_capable,
                            egui::Button::new(
                                RichText::new("PC -> iPhone").size(tokens::text::BODY),
                            )
                            .min_size(Vec2::new(half_w, 28.0)),
                        )
                        .on_hover_text(if control_capable {
                            "Send Windows clipboard text to iPhone"
                        } else {
                            "Enable Remote Control (HID) in Style to type clipboard text"
                        });
                    if paste_btn.clicked() {
                        match ocr::read_from_clipboard() {
                            Ok(text) if !text.is_empty() => {
                                on_send_input.push(InputCommand::SetDeviceClipboard(text.clone()));
                                on_send_input.push(InputCommand::TypeText(text));
                                *toast = Some((
                                    "Sent PC clipboard to iPhone".into(),
                                    std::time::Instant::now(),
                                ));
                            }
                            _ => {
                                *toast = Some((
                                    "Windows clipboard is empty".into(),
                                    std::time::Instant::now(),
                                ));
                            }
                        }
                    }

                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new("Pull iPhone").size(tokens::text::BODY),
                            )
                            .min_size(Vec2::new(half_w, 28.0)),
                        )
                        .on_hover_text("Fetch iOS pasteboard to Windows clipboard (CoreDevice)")
                        .clicked()
                    {
                        on_send_input.push(InputCommand::PullDeviceClipboard);
                    }
                });
            });

            ui.add_space(tokens::space::MD);

            if ocr_busy {
                section_card(ui, palette, None, |ui| {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(
                            RichText::new("Running Windows native OCR...")
                                .size(tokens::text::BODY)
                                .color(palette.text_secondary),
                        );
                    });
                });
                return;
            }

            let Some(res) = ocr_result else {
                section_card(ui, palette, None, |ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(
                                "Click 'Scan Screen' or press Ctrl+Shift+O to extract clickable text directly from the mirrored iPhone frame.",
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
                                egui::Button::new(
                                    RichText::new("Copy All")
                                        .size(tokens::text::CAPTION)
                                        .strong(),
                                )
                                .corner_radius(CornerRadius::same(tokens::radius::SM))
                                .min_size(Vec2::new(62.0, 22.0)),
                            )
                            .clicked()
                    {
                        if ocr::copy_to_clipboard(&res.full_text).is_ok() {
                            *toast = Some(("Copied all OCR text".into(), std::time::Instant::now()));
                        }
                    }
                });
            });

            ui.add_space(tokens::space::SM);

            if res.lines.is_empty() {
                section_card(ui, palette, None, |ui| {
                    ui.label(
                        RichText::new("No readable text detected on the current frame.")
                            .size(tokens::text::BODY)
                            .color(palette.text_secondary),
                    );
                });
                return;
            }

            for line in &res.lines {
                Frame::new()
                    .fill(palette.card_bg)
                    .stroke(Stroke::new(1.0, palette.border))
                    .corner_radius(CornerRadius::same(tokens::radius::MD))
                    .inner_margin(Margin::symmetric(10, 7))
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
                                        egui::Button::new(
                                            RichText::new("Copy").size(tokens::text::CAPTION),
                                        )
                                        .corner_radius(CornerRadius::same(tokens::radius::SM))
                                        .min_size(Vec2::new(44.0, 22.0)),
                                    )
                                    .clicked()
                                {
                                    if ocr::copy_to_clipboard(&line.text).is_ok() {
                                        *toast = Some((
                                            format!("Copied: {}", line.text),
                                            std::time::Instant::now(),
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

/// Renders the macOS-style PIN Unlock Helper drawer.
pub fn draw_pin_drawer(
    ui: &mut Ui,
    palette: &MacPalette,
    pin: &mut PinHelperState,
    control_capable: bool,
    on_close: &mut bool,
    on_send_input: &mut Vec<InputCommand>,
    toast: &mut Option<(String, std::time::Instant)>,
) {
    drawer_header(ui, palette, "PIN Unlock Helper", on_close);

    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            if !control_capable {
                Frame::new()
                    .fill(palette.warning_soft)
                    .stroke(Stroke::new(1.0, palette.warning))
                    .corner_radius(CornerRadius::same(tokens::radius::MD))
                    .inner_margin(Margin::same(10))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.label(
                            RichText::new("Remote Input Disabled")
                                .size(tokens::text::BODY)
                                .strong()
                                .color(palette.warning),
                        );
                        ui.add_space(2.0);
                        ui.add(
                            egui::Label::new(
                                RichText::new(
                                    "Enable 'Remote control (PC mouse/keyboard HID)' in Style over USB to send passcodes. AirPlay sessions are view-only.",
                                )
                                .size(tokens::text::CAPTION)
                                .color(palette.text_primary),
                            )
                            .wrap(),
                        );
                    });
                ui.add_space(tokens::space::SM);
            }

            // Passcode preview box
            section_card(ui, palette, Some("PASSCODE"), |ui| {
                if pin.alphanumeric {
                    ui.add(
                        egui::TextEdit::singleline(&mut pin.digits)
                            .password(!pin.show_digits)
                            .hint_text("Enter alphanumeric passcode...")
                            .desired_width(f32::INFINITY),
                    );
                } else {
                    let display = if pin.digits.is_empty() {
                        "• • • • • •".to_string()
                    } else if pin.show_digits {
                        pin.digits.clone()
                    } else {
                        "● ".repeat(pin.digits.len()).trim().to_string()
                    };
                    ui.centered_and_justified(|ui| {
                        ui.label(
                            RichText::new(display)
                                .size(20.0)
                                .strong()
                                .color(if pin.digits.is_empty() {
                                    palette.text_muted
                                } else {
                                    palette.text_primary
                                }),
                        );
                    });
                }

                if !pin.alphanumeric {
                    ui.add_space(tokens::space::SM);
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
                                        Vec2::new(btn_w, 36.0),
                                        egui::Button::new(
                                            RichText::new(label).size(14.5).strong(),
                                        )
                                        .corner_radius(CornerRadius::same(tokens::radius::MD)),
                                    )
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
                        egui::Button::new(
                            RichText::new("Unlock Device")
                                .size(tokens::text::LABEL)
                                .strong()
                                .color(if can_send {
                                    Color32::WHITE
                                } else {
                                    palette.text_muted
                                }),
                        )
                        .fill(if can_send {
                            palette.accent
                        } else {
                            palette.control_bg
                        })
                        .stroke(Stroke::NONE)
                        .min_size(Vec2::new(ui.available_width(), 34.0))
                        .corner_radius(CornerRadius::same(tokens::radius::MD)),
                    )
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
                    *toast = Some((
                        "Sent PIN unlock sequence".into(),
                        std::time::Instant::now(),
                    ));
                    if !pin.remember_in_session {
                        pin.digits.clear();
                    }
                }

                if let Some(saved) = pin.saved_session_pin.clone() {
                    ui.add_space(tokens::space::XS);
                    if ui
                        .add_enabled(
                            control_capable,
                            egui::Button::new("Quick Unlock (Saved Session PIN)")
                                .min_size(Vec2::new(ui.available_width(), 28.0)),
                        )
                        .clicked()
                    {
                        on_send_input.push(InputCommand::UnlockPin(saved));
                        *toast = Some(("Sent saved session PIN".into(), std::time::Instant::now()));
                    }
                }
            });

            ui.add_space(tokens::space::SM);

            section_card(ui, palette, Some("OPTIONS"), |ui| {
                ui.checkbox(&mut pin.alphanumeric, "Alphanumeric passcode");
                ui.checkbox(&mut pin.show_digits, "Show characters");
                ui.checkbox(
                    &mut pin.remember_in_session,
                    "Remember in memory (this session only)",
                );
            });
        });
}

/// Renders the Display & Appearance settings drawer.
pub fn draw_display_drawer(
    ui: &mut Ui,
    palette: &MacPalette,
    settings: &mut DisplaySettings,
    airplay_name_draft: &mut String,
    effects_dirty: &mut bool,
    restart_airplay: &mut bool,
    bitrate_changed: &mut Option<u32>,
    remote_control_changed: &mut Option<bool>,
    on_close: &mut bool,
) {
    drawer_header(ui, palette, "Style & Settings", on_close);

    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            // 1. Appearance & Window Material
            section_card(ui, palette, Some("APPEARANCE"), |ui| {
                ui.label(
                    RichText::new("Theme")
                        .size(tokens::text::CAPTION)
                        .color(palette.text_secondary),
                );
                ui.horizontal(|ui| {
                    let half_w = ((ui.available_width() - tokens::space::SM) * 0.5).max(80.0);
                    if segment_button(ui, "Dark", settings.dark_mode, palette, half_w).clicked()
                        && !settings.dark_mode
                    {
                        settings.dark_mode = true;
                        *effects_dirty = true;
                    }
                    if segment_button(ui, "Light", !settings.dark_mode, palette, half_w).clicked()
                        && settings.dark_mode
                    {
                        settings.dark_mode = false;
                        *effects_dirty = true;
                    }
                });

                ui.add_space(tokens::space::SM);
                ui.label(
                    RichText::new("Window Material (Win 10/11)")
                        .size(tokens::text::CAPTION)
                        .color(palette.text_secondary),
                );
                ui.horizontal(|ui| {
                    let third_w = ((ui.available_width() - tokens::space::SM * 2.0) / 3.0).max(58.0);
                    for (style, label) in [
                        (GlassStyle::FrostedAcrylic, "Frosted"),
                        (GlassStyle::FrostedMica, "Mica"),
                        (GlassStyle::Solid, "Solid"),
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
                    ui.add_space(tokens::space::XS);
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Glass Tint")
                                .size(tokens::text::CAPTION)
                                .color(palette.text_secondary),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(
                                RichText::new(format!(
                                    "{:.0}%",
                                    settings.glass_opacity * 100.0
                                ))
                                .size(tokens::text::CAPTION)
                                .color(palette.text_secondary),
                            );
                        });
                    });
                    ui.add(
                        egui::Slider::new(&mut settings.glass_opacity, 0.30..=0.95)
                            .show_value(false),
                    );
                }
            });

            ui.add_space(tokens::space::SM);

            // 2. USB Performance & Remote Control
            section_card(ui, palette, Some("USB STREAM & CONTROL"), |ui| {
                ui.label(
                    RichText::new("Video Bitrate (HEVC)")
                        .size(tokens::text::CAPTION)
                        .color(palette.text_secondary),
                );
                ui.horizontal(|ui| {
                    let qtr_w = ((ui.available_width() - tokens::space::SM * 3.0) / 4.0).max(46.0);
                    for (mbps, label, tip) in [
                        (6u32, "6M", "Hemat daya & paling adem (maks 6 Mbps)"),
                        (25, "25M", "Gaming seimbang — tajam & ringan untuk HP (20–25 Mbps)"),
                        (40, "40M", "Kualitas tinggi (20–40 Mbps)"),
                        (60, "60M", "Kualitas maksimal iPhone (20–60 Mbps)"),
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
                        "Remote control (PC mouse/keyboard)",
                    )
                    .on_hover_text(
                        "Matikan (default) agar AssistiveTouch iPhone tetap normal dan tidak berubah jadi kursor lingkaran bertitik.",
                    )
                    .changed()
                {
                    *remote_control_changed = Some(settings.remote_control_enabled);
                }
                ui.add(
                    egui::Label::new(
                        RichText::new(if settings.remote_control_enabled {
                            "HID aktif: klik, ketik & PIN dari PC tersedia."
                        } else {
                            "View Only: AssistiveTouch iPhone tetap normal."
                        })
                        .size(tokens::text::CAPTION)
                        .color(palette.text_muted),
                    )
                    .wrap(),
                );
            });

            ui.add_space(tokens::space::SM);

            // 3. Stage Presentation
            section_card(ui, palette, Some("STAGE & WINDOW"), |ui| {
                ui.label(
                    RichText::new("Screen Scaling")
                        .size(tokens::text::CAPTION)
                        .color(palette.text_secondary),
                );
                ui.horizontal(|ui| {
                    let third_w = ((ui.available_width() - tokens::space::SM * 2.0) / 3.0).max(58.0);
                    for (mode, label) in [
                        (ScaleMode::Fit, "Fit"),
                        (ScaleMode::Fill, "Fill"),
                        (ScaleMode::ActualSize, "1:1"),
                    ] {
                        if segment_button(
                            ui,
                            label,
                            settings.scale_mode == mode,
                            palette,
                            third_w,
                        )
                        .clicked()
                        {
                            settings.scale_mode = mode;
                        }
                    }
                });

                ui.add_space(tokens::space::SM);
                ui.checkbox(&mut settings.show_bezel, "Show iPhone / iPad bezel");
                ui.checkbox(&mut settings.always_on_top, "Always on top");
                ui.checkbox(&mut settings.show_stats_hud, "Show 60fps & codec HUD");
            });

            ui.add_space(tokens::space::SM);

            // 4. Audio & AirPlay
            section_card(ui, palette, Some("AUDIO & AIRPLAY"), |ui| {
                ui.horizontal(|ui| {
                    ui.checkbox(&mut settings.audio_muted, "Mute");
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(if settings.audio_muted {
                                "Muted".to_string()
                            } else {
                                format!("{:.0}%", settings.audio_volume * 100.0)
                            })
                            .size(tokens::text::CAPTION)
                            .color(palette.text_secondary),
                        );
                    });
                });
                ui.add_enabled(
                    !settings.audio_muted,
                    egui::Slider::new(&mut settings.audio_volume, 0.0..=1.0).show_value(false),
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
                            .desired_width((ui.available_width() - 68.0).max(100.0)),
                    );
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new("Apply").size(tokens::text::BODY).strong(),
                            )
                            .min_size(Vec2::new(56.0, 26.0)),
                        )
                        .clicked()
                    {
                        settings.airplay_name = airplay_name_draft.trim().to_string();
                        *restart_airplay = true;
                    }
                });
            });
        });
}
