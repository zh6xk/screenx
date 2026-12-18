use std::time::Instant;

use egui::{Align, Color32, CornerRadius, Frame, Layout, Margin, RichText, Stroke, Ui, Vec2};

use crate::i18n::AppLanguage;
use crate::ocr;
use crate::state::{
    DisplaySettings, HwDecoderMode, OcrResult, RecordMicMode, VSyncMode, VideoColorSpace,
    VideoRenderEngine,
};
use crate::ui::theme::{
    MacPalette, UiIcon, drawer_header, ink_pill_button, paint_icon, section_card, segment_button,
    semibold, tactile_pill_slider, tokens,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveDrawer {
    None,
    Ocr,
    Display,
}

#[derive(Default)]
pub struct SettingsActions {
    pub effects_dirty: bool,
    pub restart_airplay: bool,
    pub auto_trim_changed: Option<bool>,
    pub fast_charge_changed: Option<bool>,
    pub open_recordings: bool,
    pub pick_recording_dir: bool,
    pub reset_recording_dir: bool,
    pub toggle_vcam: bool,
    pub run_ocr: bool,
    pub close: bool,
}

/// WinRT OCR panel for copying text directly from the mirrored iPhone / iPad screen.
#[allow(clippy::too_many_arguments)]
pub fn draw_ocr_drawer(
    ui: &mut Ui,
    palette: &MacPalette,
    lang: AppLanguage,
    ocr_result: &Option<OcrResult>,
    ocr_busy: bool,
    show_overlay: &mut bool,
    on_run_ocr: &mut bool,
    show_close: bool,
    on_close: &mut bool,
    toast: &mut Option<(String, Instant)>,
) {
    let t = lang.strings();
    drawer_header(ui, palette, t.ocr_title, "", show_close, on_close);

    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            section_card(ui, palette, None, |ui| {
                if ocr_busy {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(
                            RichText::new(t.ocr_scanning)
                                .size(tokens::text::BODY)
                                .color(palette.text_secondary),
                        );
                    });
                } else if ink_pill_button(
                    ui,
                    t.ocr_scan_btn,
                    palette,
                    Vec2::new(ui.available_width(), 32.0),
                )
                .clicked()
                {
                    *on_run_ocr = true;
                }

                ui.add_space(tokens::space::XS);
                ui.checkbox(show_overlay, t.ocr_highlight);
            });

            ui.add_space(tokens::space::SM);

            let Some(res) = ocr_result else {
                ui.label(
                    RichText::new(t.ocr_empty_hint)
                        .size(tokens::text::CAPTION)
                        .color(palette.text_muted),
                );
                return;
            };

            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!(
                        "{} {} • {} • {} ms",
                        res.lines.len(),
                        t.ocr_lines_unit,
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
                                    t.ocr_copy_all,
                                    tokens::text::CAPTION,
                                    palette.accent,
                                ))
                                .fill(palette.accent_soft)
                                .stroke(Stroke::new(1.0, palette.accent))
                                .corner_radius(CornerRadius::same(tokens::radius::MD))
                                .min_size(Vec2::new(78.0, 24.0)),
                            )
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                        && ocr::copy_to_clipboard(&res.full_text).is_ok()
                    {
                        *toast = Some((t.ocr_copied_all.into(), Instant::now()));
                    }
                });
            });

            ui.add_space(tokens::space::SM);

            if res.lines.is_empty() {
                ui.label(
                    RichText::new(t.ocr_no_text)
                        .size(tokens::text::CAPTION)
                        .color(palette.text_muted),
                );
                return;
            }

            for line in &res.lines {
                Frame::new()
                    .fill(palette.card_bg)
                    .stroke(Stroke::new(1.0, palette.border))
                    .corner_radius(CornerRadius::same(tokens::radius::LG))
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
                                        egui::Button::new(semibold(
                                            t.ocr_copy,
                                            tokens::text::MICRO,
                                            palette.text_primary,
                                        ))
                                        .fill(palette.control_bg)
                                        .stroke(Stroke::new(1.0, palette.border))
                                        .corner_radius(CornerRadius::same(tokens::radius::SM))
                                        .min_size(Vec2::new(44.0, 22.0)),
                                    )
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .clicked()
                                    && ocr::copy_to_clipboard(&line.text).is_ok()
                                {
                                    *toast = Some((
                                        format!("{} {}", t.ocr_copied_prefix, line.text),
                                        Instant::now(),
                                    ));
                                }
                            });
                        });
                    });
                ui.add_space(tokens::space::XS);
            }
        });
}

fn left_field_label(ui: &mut Ui, width: f32, height: f32, text: &str, color: Color32) {
    ui.allocate_ui_with_layout(
        Vec2::new(width, height),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.set_min_size(Vec2::new(width, height));
            ui.label(RichText::new(text).size(tokens::text::CAPTION).color(color));
        },
    );
}

/// Minimalist macOS-style Settings inspector (Video, Appearance & Language, Audio & Recording).
#[allow(clippy::too_many_arguments)]
pub fn draw_display_drawer(
    ui: &mut Ui,
    palette: &MacPalette,
    settings: &mut DisplaySettings,
    airplay_name_draft: &mut String,
    active_recordings_dir: &std::path::Path,
    vcam_active: bool,
    has_video: bool,
    show_close: bool,
) -> SettingsActions {
    let mut actions = SettingsActions::default();
    let lang = settings.language;
    let t = lang.strings();

    drawer_header(
        ui,
        palette,
        t.settings_title,
        "",
        show_close,
        &mut actions.close,
    );

    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            // 1. VIDEO
            section_card(ui, palette, Some(t.section_video), |ui| {
                ui.spacing_mut().item_spacing.y = 5.0;
                let label_w = 88.0;
                let combo_w = (ui.available_width() - label_w - 8.0).max(115.0);

                ui.horizontal(|ui| {
                    left_field_label(ui, label_w, 22.0, t.render_engine, palette.text_secondary);
                    egui::ComboBox::from_id_salt("video-render-engine")
                        .width(combo_w)
                        .selected_text(settings.render_engine.label())
                        .show_ui(ui, |ui| {
                            for eng in VideoRenderEngine::ALL {
                                ui.selectable_value(&mut settings.render_engine, eng, eng.label());
                            }
                        });
                });

                ui.horizontal(|ui| {
                    left_field_label(ui, label_w, 22.0, t.vsync, palette.text_secondary);
                    egui::ComboBox::from_id_salt("video-vsync-mode")
                        .width(combo_w)
                        .selected_text(settings.vsync_mode.label())
                        .show_ui(ui, |ui| {
                            for vm in VSyncMode::ALL {
                                ui.selectable_value(&mut settings.vsync_mode, vm, vm.label());
                            }
                        });
                });

                ui.horizontal(|ui| {
                    left_field_label(ui, label_w, 22.0, t.decoder, palette.text_secondary);
                    egui::ComboBox::from_id_salt("video-hw-decoder")
                        .width(combo_w)
                        .selected_text(settings.hw_decoder.label())
                        .show_ui(ui, |ui| {
                            for mode in HwDecoderMode::ALL {
                                ui.selectable_value(&mut settings.hw_decoder, mode, mode.label());
                            }
                        });
                });

                ui.horizontal(|ui| {
                    left_field_label(ui, label_w, 24.0, t.color_space, palette.text_secondary);
                    let half_w = ((ui.available_width() - 6.0) * 0.5).max(56.0);
                    ui.spacing_mut().item_spacing.x = 6.0;
                    for cs in VideoColorSpace::ALL {
                        if segment_button(ui, cs.label(), settings.color_space == cs, palette, half_w)
                            .clicked()
                        {
                            settings.color_space = cs;
                        }
                    }
                });

                ui.add_space(1.0);
                ui.checkbox(&mut settings.anti_aliasing, t.anti_aliasing);
                if ui
                    .checkbox(&mut settings.dock_auto_trim_bars, t.auto_trim_bars)
                    .changed()
                {
                    actions.auto_trim_changed = Some(settings.dock_auto_trim_bars);
                }
                ui.horizontal(|ui| {
                    let fc_resp = ui
                        .checkbox(&mut settings.usb_fast_charge, t.usb_fast_charge)
                        .on_hover_text(t.usb_fast_charge_tip);
                    if fc_resp.changed() {
                        actions.fast_charge_changed = Some(settings.usb_fast_charge);
                    }
                    let (bolt_r, _) =
                        ui.allocate_exact_size(Vec2::splat(13.0), egui::Sense::hover());
                    let bolt_col = if settings.usb_fast_charge {
                        palette.amber_highlight
                    } else {
                        palette.text_muted
                    };
                    paint_icon(ui.painter(), bolt_r, UiIcon::Bolt, bolt_col);
                });
            });

            ui.add_space(6.0);

            // 2. APPEARANCE & LANGUAGE
            section_card(ui, palette, Some(t.section_appearance), |ui| {
                ui.spacing_mut().item_spacing.y = 6.0;

                ui.horizontal(|ui| {
                    let half_w = ((ui.available_width() - 6.0) * 0.5).max(80.0);
                    ui.spacing_mut().item_spacing.x = 6.0;
                    if segment_button(ui, t.theme_dark, settings.dark_mode, palette, half_w)
                        .clicked()
                        && !settings.dark_mode
                    {
                        settings.dark_mode = true;
                        actions.effects_dirty = true;
                    }
                    if segment_button(ui, t.theme_light, !settings.dark_mode, palette, half_w)
                        .clicked()
                        && settings.dark_mode
                    {
                        settings.dark_mode = false;
                        actions.effects_dirty = true;
                    }
                });

                let label_w = 88.0;
                let combo_w = (ui.available_width() - label_w - 8.0).max(115.0);
                ui.horizontal(|ui| {
                    left_field_label(ui, label_w, 22.0, t.language, palette.text_secondary);
                    egui::ComboBox::from_id_salt("app-language-select")
                        .width(combo_w)
                        .selected_text(settings.language.native_name())
                        .show_ui(ui, |ui| {
                            for option in AppLanguage::ALL {
                                ui.selectable_value(
                                    &mut settings.language,
                                    option,
                                    option.native_name(),
                                );
                            }
                        });
                });

                ui.checkbox(&mut settings.show_stream_info, t.show_stream_info);
                ui.checkbox(&mut settings.always_on_top, t.always_on_top);
            });

            ui.add_space(6.0);

            // 3. AUDIO & RECORDING
            section_card(ui, palette, Some(t.section_audio_recording), |ui| {
                ui.spacing_mut().item_spacing.y = 6.0;

                ui.horizontal(|ui| {
                    ui.checkbox(&mut settings.audio_muted, t.mute_audio);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(semibold(
                            format!("{:.0}%", settings.audio_volume * 100.0),
                            tokens::text::CAPTION,
                            palette.text_secondary,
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

                ui.horizontal(|ui| {
                    let third_w = ((ui.available_width() - 10.0) / 3.0).max(60.0);
                    ui.spacing_mut().item_spacing.x = 5.0;
                    for mode in [
                        RecordMicMode::PhoneOnly,
                        RecordMicMode::LaptopMic,
                        RecordMicMode::PhoneMic,
                    ] {
                        if segment_button(
                            ui,
                            lang.mic_short_label(mode),
                            settings.record_mic_mode == mode,
                            palette,
                            third_w,
                        )
                        .on_hover_text(lang.mic_label(mode))
                        .clicked()
                        {
                            settings.record_mic_mode = mode;
                        }
                    }
                });

                // Recording output folder selector + open folder
                let full_dir_str = active_recordings_dir.display().to_string();
                let short_dir_str = if full_dir_str.chars().count() > 34 {
                    let tail: String = full_dir_str
                        .chars()
                        .rev()
                        .take(31)
                        .collect::<String>()
                        .chars()
                        .rev()
                        .collect();
                    format!("...{tail}")
                } else {
                    full_dir_str.clone()
                };
                let has_custom_dir = !settings.record_output_dir.trim().is_empty();

                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(t.recording_folder)
                            .size(tokens::text::MICRO)
                            .color(palette.text_muted),
                    );
                    if has_custom_dir {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new(t.reset)
                                            .size(tokens::text::MICRO)
                                            .color(palette.accent),
                                    )
                                    .frame(false),
                                )
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text(t.reset_folder_tip)
                                .clicked()
                            {
                                actions.reset_recording_dir = true;
                            }
                        });
                    }
                });
                ui.add(
                    egui::Label::new(
                        RichText::new(&short_dir_str)
                            .size(tokens::text::MICRO)
                            .color(palette.text_secondary),
                    )
                    .truncate(),
                )
                .on_hover_text(&full_dir_str);

                ui.horizontal(|ui| {
                    let half_w = ((ui.available_width() - 6.0) * 0.5).max(80.0);
                    ui.spacing_mut().item_spacing.x = 6.0;
                    if ui
                        .add(
                            egui::Button::new(semibold(
                                t.choose_folder,
                                tokens::text::CAPTION,
                                palette.text_primary,
                            ))
                            .fill(palette.control_bg)
                            .stroke(Stroke::new(1.0, palette.border))
                            .corner_radius(CornerRadius::same(tokens::radius::MD))
                            .min_size(Vec2::new(half_w, 26.0)),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text(t.choose_folder_tip)
                        .clicked()
                    {
                        actions.pick_recording_dir = true;
                    }
                    if ui
                        .add(
                            egui::Button::new(semibold(
                                t.open_folder,
                                tokens::text::CAPTION,
                                palette.text_primary,
                            ))
                            .fill(palette.control_bg)
                            .stroke(Stroke::new(1.0, palette.border))
                            .corner_radius(CornerRadius::same(tokens::radius::MD))
                            .min_size(Vec2::new(half_w, 26.0)),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text(&full_dir_str)
                        .clicked()
                    {
                        actions.open_recordings = true;
                    }
                });

                // Quick actions: Virtual Camera & OCR
                ui.horizontal(|ui| {
                    let half_w = ((ui.available_width() - 6.0) * 0.5).max(80.0);
                    ui.spacing_mut().item_spacing.x = 6.0;

                    let (vcam_fill, vcam_stroke, vcam_fg, vcam_lbl) = if vcam_active {
                        (
                            palette.success,
                            Stroke::new(1.0, palette.success),
                            Color32::WHITE,
                            t.vcam_on,
                        )
                    } else {
                        (
                            palette.control_bg,
                            Stroke::new(1.0, palette.border),
                            palette.text_primary,
                            t.vcam_off,
                        )
                    };
                    if ui
                        .add(
                            egui::Button::new(semibold(vcam_lbl, tokens::text::CAPTION, vcam_fg))
                                .fill(vcam_fill)
                                .stroke(vcam_stroke)
                                .corner_radius(CornerRadius::same(tokens::radius::MD))
                                .min_size(Vec2::new(half_w, 26.0)),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text(t.vcam_tip)
                        .clicked()
                    {
                        actions.toggle_vcam = true;
                    }

                    let ocr_btn = ui
                        .add_enabled(
                            has_video,
                            egui::Button::new(semibold(
                                t.copy_text_ocr,
                                tokens::text::CAPTION,
                                if has_video {
                                    palette.text_primary
                                } else {
                                    palette.text_muted
                                },
                            ))
                            .fill(palette.control_bg)
                            .stroke(Stroke::new(1.0, palette.border))
                            .corner_radius(CornerRadius::same(tokens::radius::MD))
                            .min_size(Vec2::new(half_w, 26.0)),
                        )
                        .on_hover_text(t.ocr_tip);
                    if ocr_btn.clicked() {
                        actions.run_ocr = true;
                    }
                });
            });

            ui.add_space(4.0);

            // Compact collapsible AirPlay receiver name (unobtrusive)
            egui::CollapsingHeader::new(
                RichText::new(t.wifi_airplay)
                    .size(tokens::text::CAPTION)
                    .color(palette.text_muted),
            )
            .default_open(false)
            .show(ui, |ui| {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(airplay_name_draft)
                            .desired_width((ui.available_width() - 68.0).max(100.0)),
                    );
                    if ui
                        .add(
                            egui::Button::new(semibold(
                                t.save,
                                tokens::text::CAPTION,
                                Color32::WHITE,
                            ))
                            .fill(palette.accent)
                            .stroke(Stroke::NONE)
                            .corner_radius(CornerRadius::same(tokens::radius::MD))
                            .min_size(Vec2::new(60.0, 24.0)),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    {
                        let trimmed = airplay_name_draft.trim();
                        if !trimmed.is_empty() {
                            settings.airplay_name = trimmed.to_string();
                            actions.restart_airplay = true;
                        }
                    }
                });
            });
        });

    actions
}
