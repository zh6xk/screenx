use egui::{Align, Color32, CornerRadius, Frame, Layout, Margin, RichText, Stroke, Ui, Vec2};

use crate::ocr;
use crate::state::{
    DisplaySettings, GlassStyle, InputCommand, OcrResult, ScaleMode,
};
use crate::ui::theme::MacPalette;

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
    show_overlay: &mut bool,
    on_run_ocr: &mut bool,
    on_send_input: &mut Vec<InputCommand>,
    toast: &mut Option<(String, std::time::Instant)>,
) {
    ui.horizontal(|ui| {
        ui.label(
            RichText::new("OCR Copy & Paste")
                .size(15.0)
                .strong()
                .color(palette.text_primary),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let btn = ui.add_enabled(!ocr_busy, egui::Button::new("Scan Screen"));
            if btn.clicked() {
                *on_run_ocr = true;
            }
        });
    });

    ui.add_space(6.0);
    ui.checkbox(show_overlay, "Highlight detected text on screen");
    ui.add_space(6.0);

    // Quick Clipboard Bridge row
    ui.horizontal(|ui| {
        if ui
            .button("Paste PC -> iPhone")
            .on_hover_text("Send Windows clipboard text to iPhone")
            .clicked()
        {
            match ocr::read_from_clipboard() {
                Ok(text) if !text.is_empty() => {
                    on_send_input.push(InputCommand::SetDeviceClipboard(text.clone()));
                    on_send_input.push(InputCommand::TypeText(text));
                    *toast = Some(("Sent PC clipboard to iPhone".into(), std::time::Instant::now()));
                }
                _ => {
                    *toast = Some(("Windows clipboard is empty".into(), std::time::Instant::now()));
                }
            }
        }
        if ui
            .button("Pull iPhone")
            .on_hover_text("Fetch iOS pasteboard to Windows clipboard (CoreDevice)")
            .clicked()
        {
            on_send_input.push(InputCommand::PullDeviceClipboard);
        }
    });

    ui.separator();

    if ocr_busy {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label(RichText::new("Running Windows OCR...").color(palette.text_secondary));
        });
        return;
    }

    let Some(res) = ocr_result else {
        ui.add_space(12.0);
        ui.label(
            RichText::new(
                "Click 'Scan Screen' (or press Ctrl+Shift+O) to extract text from the mirrored iPhone/iPad using Windows native OCR.",
            )
            .size(12.0)
            .color(palette.text_secondary),
        );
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
            .size(11.0)
            .color(palette.text_secondary),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if !res.full_text.is_empty() && ui.small_button("Copy All").clicked() {
                if ocr::copy_to_clipboard(&res.full_text).is_ok() {
                    *toast = Some(("Copied all OCR text".into(), std::time::Instant::now()));
                }
            }
        });
    });

    ui.add_space(6.0);

    if res.lines.is_empty() {
        ui.label(
            RichText::new("No readable text detected on the current frame.")
                .color(palette.text_secondary),
        );
        return;
    }

    egui::ScrollArea::vertical()
        .max_height(340.0)
        .show(ui, |ui| {
            for line in &res.lines {
                Frame::new()
                    .fill(palette.card_bg)
                    .stroke(Stroke::new(1.0, palette.border))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::symmetric(8, 6))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(&line.text)
                                    .size(12.5)
                                    .color(palette.text_primary),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui.small_button("Copy").clicked() {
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
                ui.add_space(4.0);
            }
        });
}

/// Renders the macOS-style PIN Unlock Helper drawer.
pub fn draw_pin_drawer(
    ui: &mut Ui,
    palette: &MacPalette,
    pin: &mut PinHelperState,
    control_capable: bool,
    on_send_input: &mut Vec<InputCommand>,
    toast: &mut Option<(String, std::time::Instant)>,
) {
    ui.label(
        RichText::new("PIN Unlock Helper")
            .size(15.0)
            .strong()
            .color(palette.text_primary),
    );
    ui.add_space(4.0);

    if !control_capable {
        Frame::new()
            .fill(Color32::from_rgba_unmultiplied(255, 159, 10, 28))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::same(8))
            .show(ui, |ui| {
                ui.label(
                    RichText::new(
                        "Remote input requires an interactive USB connection (CoreDevice HID or WDA). AirPlay-only sessions are view-only.",
                    )
                    .size(11.5)
                    .color(palette.text_primary),
                );
            });
        ui.add_space(8.0);
    }

    // Passcode preview box
    Frame::new()
        .fill(palette.card_bg)
        .stroke(Stroke::new(1.0, palette.border))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(10, 8))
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
                                palette.text_secondary
                            } else {
                                palette.text_primary
                            }),
                    );
                });
            }
        });

    ui.add_space(8.0);

    // Numeric keypad grid
    if !pin.alphanumeric {
        let rows = [
            ["1", "2", "3"],
            ["4", "5", "6"],
            ["7", "8", "9"],
            ["Clr", "0", "⌫"],
        ];
        for row in rows {
            ui.horizontal(|ui| {
                let btn_w = (ui.available_width() - 12.0) / 3.0;
                for label in row {
                    if ui
                        .add_sized(
                            Vec2::new(btn_w, 36.0),
                            egui::Button::new(RichText::new(label).size(15.0).strong())
                                .corner_radius(CornerRadius::same(10)),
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
            ui.add_space(4.0);
        }
    }

    ui.add_space(6.0);

    // Unlock action button
    let can_send = !pin.digits.is_empty();
    let unlock_btn = ui.add_enabled(
        can_send,
        egui::Button::new(
            RichText::new("Unlock Device")
                .size(13.5)
                .strong()
                .color(Color32::WHITE),
        )
        .fill(palette.accent)
        .min_size(Vec2::new(ui.available_width(), 34.0))
        .corner_radius(CornerRadius::same(9)),
    );
    if unlock_btn.clicked() {
        let code = pin.digits.clone();
        if pin.remember_in_session {
            pin.saved_session_pin = Some(code.clone());
        }
        on_send_input.push(InputCommand::UnlockPin(code));
        *toast = Some(("Sent PIN unlock sequence".into(), std::time::Instant::now()));
        if !pin.remember_in_session {
            pin.digits.clear();
        }
    }

    if let Some(saved) = pin.saved_session_pin.clone() {
        ui.add_space(4.0);
        if ui
            .add(
                egui::Button::new("Quick Unlock (Saved Session PIN)")
                    .min_size(Vec2::new(ui.available_width(), 28.0)),
            )
            .clicked()
        {
            on_send_input.push(InputCommand::UnlockPin(saved));
            *toast = Some(("Sent saved session PIN".into(), std::time::Instant::now()));
        }
    }

    ui.add_space(8.0);
    ui.checkbox(&mut pin.alphanumeric, "Alphanumeric passcode");
    ui.checkbox(&mut pin.show_digits, "Show characters");
    ui.checkbox(
        &mut pin.remember_in_session,
        "Remember in memory (this session only)",
    );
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
) {
    ui.label(
        RichText::new("Display & Appearance")
            .size(15.0)
            .strong()
            .color(palette.text_primary),
    );
    ui.add_space(8.0);

    // Theme mode
    ui.label(RichText::new("Theme").size(12.0).color(palette.text_secondary));
    ui.horizontal(|ui| {
        if ui.selectable_label(settings.dark_mode, "Dark").clicked() {
            settings.dark_mode = true;
            *effects_dirty = true;
        }
        if ui.selectable_label(!settings.dark_mode, "Light").clicked() {
            settings.dark_mode = false;
            *effects_dirty = true;
        }
    });

    ui.add_space(8.0);
    ui.label(
        RichText::new("Window Material (Win 10/11)")
            .size(12.0)
            .color(palette.text_secondary),
    );
    ui.horizontal(|ui| {
        if ui
            .selectable_label(
                settings.glass_style == GlassStyle::FrostedAcrylic,
                "Frosted",
            )
            .clicked()
        {
            settings.glass_style = GlassStyle::FrostedAcrylic;
            *effects_dirty = true;
        }
        if ui
            .selectable_label(settings.glass_style == GlassStyle::FrostedMica, "Mica")
            .clicked()
        {
            settings.glass_style = GlassStyle::FrostedMica;
            *effects_dirty = true;
        }
        if ui
            .selectable_label(settings.glass_style == GlassStyle::Solid, "Solid")
            .clicked()
        {
            settings.glass_style = GlassStyle::Solid;
            *effects_dirty = true;
        }
    });

    if settings.glass_style != GlassStyle::Solid {
        ui.add_space(4.0);
        ui.add(
            egui::Slider::new(&mut settings.glass_opacity, 0.30..=0.95)
                .text("Tint")
                .show_value(false),
        );
    }

    ui.separator();

    // USB CoreDevice Video Bitrate (accurately matched to iOS hardware caps: 6M / 25M / 40M / 60M)
    ui.label(
        RichText::new("USB Video Bitrate (HEVC)")
            .size(12.0)
            .color(palette.text_secondary),
    );
    ui.horizontal(|ui| {
        for (mbps, label, tip) in [
            (6u32, "6M", "Hemat daya & paling adem (maks 6 Mbps)"),
            (25, "25M", "Gaming seimbang — tajam & ringan untuk HP (20–25 Mbps)"),
            (40, "40M", "Kualitas tinggi (20–40 Mbps)"),
            (60, "60M", "Kualitas maksimal iPhone (20–60 Mbps)"),
        ] {
            if ui
                .selectable_label(settings.video_bitrate_mbps == mbps, label)
                .on_hover_text(tip)
                .clicked()
                && settings.video_bitrate_mbps != mbps
            {
                settings.video_bitrate_mbps = mbps;
                *bitrate_changed = Some(mbps);
            }
        }
    });

    ui.add_space(6.0);
    if ui
        .checkbox(
            &mut settings.remote_control_enabled,
            "Remote control (PC mouse/keyboard HID)",
        )
        .on_hover_text(
            "Matikan (default) agar AssistiveTouch iPhone tetap normal dan tidak muncul kursor lingkaran bertitik.",
        )
        .changed()
    {
        *remote_control_changed = Some(settings.remote_control_enabled);
    }

    ui.separator();

    // Screen presentation
    ui.label(
        RichText::new("Screen Scaling")
            .size(12.0)
            .color(palette.text_secondary),
    );
    ui.horizontal(|ui| {
        ui.selectable_value(&mut settings.scale_mode, ScaleMode::Fit, "Fit");
        ui.selectable_value(&mut settings.scale_mode, ScaleMode::Fill, "Fill");
        ui.selectable_value(&mut settings.scale_mode, ScaleMode::ActualSize, "1:1");
    });

    ui.add_space(6.0);
    ui.checkbox(&mut settings.show_bezel, "Show iPhone / iPad bezel");
    ui.checkbox(&mut settings.always_on_top, "Always on top");
    ui.checkbox(&mut settings.show_stats_hud, "Show 60fps & codec HUD");

    ui.separator();

    // Audio
    ui.label(RichText::new("Audio").size(12.0).color(palette.text_secondary));
    ui.horizontal(|ui| {
        ui.checkbox(&mut settings.audio_muted, "Mute");
        ui.add_enabled(
            !settings.audio_muted,
            egui::Slider::new(&mut settings.audio_volume, 0.0..=1.0).show_value(false),
        );
    });

    ui.separator();

    // AirPlay receiver name
    ui.label(
        RichText::new("AirPlay Receiver Name")
            .size(12.0)
            .color(palette.text_secondary),
    );
    ui.horizontal(|ui| {
        ui.add(egui::TextEdit::singleline(airplay_name_draft).desired_width(140.0));
        if ui.button("Apply").clicked() {
            settings.airplay_name = airplay_name_draft.trim().to_string();
            *restart_airplay = true;
        }
    });
}
