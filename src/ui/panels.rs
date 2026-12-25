use std::time::Instant;

use egui::{Align, Color32, CornerRadius, Frame, Layout, Margin, RichText, Stroke, Ui, Vec2};

use crate::i18n::AppLanguage;
use crate::ocr;
use crate::state::{
    DiscoveredDevice, DisplaySettings, HwDecoderMode, OcrResult, RecordEncoderMode, RecordMicMode,
    RecordQualityPreset, VSyncMode, VideoColorSpace, VideoRenderEngine,
};
use crate::ui::theme::{
    MacPalette, UiIcon, accordion_section_card, drawer_header, ink_pill_button, paint_icon,
    section_card, segment_button, semibold, tactile_pill_slider, tokens,
};
use crate::updater::{ReleaseInfo, UpdateInstallState};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsSection {
    Devices,
    Video,
    AudioRecording,
    Appearance,
    System,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettingsAccordionState {
    pub open: Option<SettingsSection>,
    pub show_all: bool,
}

impl Default for SettingsAccordionState {
    fn default() -> Self {
        Self {
            open: Some(SettingsSection::Video),
            show_all: false,
        }
    }
}

impl SettingsAccordionState {
    pub fn is_open(&self, sec: SettingsSection) -> bool {
        self.show_all || self.open == Some(sec)
    }

    pub fn toggle(&mut self, sec: SettingsSection) {
        if self.show_all {
            self.show_all = false;
            self.open = Some(sec);
        } else if self.open == Some(sec) {
            self.open = None;
        } else {
            self.open = Some(sec);
        }
    }

    pub fn toggle_show_all(&mut self) {
        self.show_all = !self.show_all;
        if !self.show_all && self.open.is_none() {
            self.open = Some(SettingsSection::Video);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveDrawer {
    None,
    Ocr,
    Display,
}

#[derive(Default)]
pub struct SettingsActions {
    pub effects_dirty: bool,
    pub auto_trim_changed: Option<bool>,
    pub hevc_444_changed: Option<bool>,
    pub fast_charge_changed: Option<bool>,
    pub audio_device_changed: Option<String>,
    pub refresh_audio_devices: bool,
    pub replay_toggled: Option<bool>,
    pub replay_duration_changed: Option<u16>,
    pub save_replay_now: bool,
    pub check_updates_now: bool,
    pub start_update_install: Option<ReleaseInfo>,
    pub switch_usb_device: Option<(String, String)>,
    pub open_device_window: Option<String>,
    pub open_recordings: bool,
    pub pick_recording_dir: bool,
    pub reset_recording_dir: bool,
    pub toggle_vcam: bool,
    pub run_ocr: bool,
    pub close: bool,
}

pub struct DisplayDrawerContext<'a> {
    pub active_recordings_dir: &'a std::path::Path,
    pub audio_devices: &'a [String],
    pub devices: &'a [DiscoveredDevice],
    pub active_udid: Option<&'a str>,
    pub vcam_active: bool,
    pub has_video: bool,
    pub replay_buffered_secs: f32,
    pub replay_saving: bool,
    pub update_checking: bool,
    pub available_update: Option<&'a ReleaseInfo>,
    pub update_state: &'a UpdateInstallState,
    pub show_close: bool,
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
            ui.set_max_width(width);
            ui.add(
                egui::Label::new(RichText::new(text).size(tokens::text::CAPTION).color(color))
                    .truncate(),
            );
        },
    );
}

fn constrained_combo(
    ui: &mut Ui,
    slot_w: f32,
    id_salt: &str,
    selected_text: &str,
    add_contents: impl FnOnce(&mut Ui),
) {
    let w = slot_w.max(48.0);
    ui.allocate_ui_with_layout(
        Vec2::new(w, 22.0),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.set_min_width(w);
            ui.set_max_width(w);
            egui::ComboBox::from_id_salt(id_salt)
                .width(w)
                .truncate()
                .selected_text(selected_text)
                .show_ui(ui, add_contents);
        },
    );
}

/// Minimalist fresh-blue Settings inspector with single-open collapsible accordions
/// plus a "Show All" / "Single" toggle so users can view all sections at once when desired.
pub fn draw_display_drawer(
    ui: &mut Ui,
    palette: &MacPalette,
    settings: &mut DisplaySettings,
    accordion: &mut SettingsAccordionState,
    dctx: &DisplayDrawerContext<'_>,
) -> SettingsActions {
    let mut actions = SettingsActions::default();
    let lang = settings.language;
    let t = lang.strings();

    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
    let content_w = ui.available_width().max(120.0);
    ui.set_max_width(content_w);

    drawer_header(
        ui,
        palette,
        t.settings_title,
        "",
        dctx.show_close,
        &mut actions.close,
    );

    // Compact blue pill toggle to switch between single-open accordion and "Show All"
    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let (lbl, fill, stroke, fg) = if accordion.show_all {
                (
                    t.single_section,
                    palette.accent,
                    Stroke::NONE,
                    Color32::WHITE,
                )
            } else {
                (
                    t.show_all_sections,
                    palette.accent_soft,
                    Stroke::new(1.0, palette.accent),
                    palette.accent,
                )
            };
            if ui
                .add(
                    egui::Button::new(semibold(lbl, tokens::text::MICRO, fg))
                        .fill(fill)
                        .stroke(stroke)
                        .corner_radius(CornerRadius::same(tokens::radius::PILL))
                        .min_size(Vec2::new(68.0, 21.0)),
                )
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
            {
                accordion.toggle_show_all();
            }
        });
    });
    ui.add_space(4.0);

    egui::ScrollArea::vertical()
        .id_salt("screenx-settings-scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            let scroll_inner_w = (content_w - 14.0).max(120.0);
            ui.set_max_width(scroll_inner_w);
            ui.set_width(scroll_inner_w);
            // 0. MULTI-DEVICE SWITCHER (shown whenever 2+ USB devices are connected, or while streaming with any device)
            let ready_devices: Vec<&DiscoveredDevice> = dctx
                .devices
                .iter()
                .filter(|d| !d.needs_driver_install)
                .collect();
            if ready_devices.len() >= 2 || (dctx.has_video && !ready_devices.is_empty()) {
                let mut toggle_devices = false;
                accordion_section_card(
                    ui,
                    palette,
                    "settings-sec-devices",
                    t.section_devices,
                    accordion.is_open(SettingsSection::Devices),
                    || toggle_devices = true,
                    |ui| {
                    ui.spacing_mut().item_spacing.y = 5.0;
                    for dev in &ready_devices {
                        let is_active = dctx
                            .active_udid
                            .is_some_and(|a| crate::usb_dock::udids_match(a, &dev.id));
                        ui.horizontal(|ui| {
                            let row_w = ui.available_width();
                            let name_w = (row_w - 116.0).max(48.0);
                            ui.allocate_ui_with_layout(
                                Vec2::new(name_w, 22.0),
                                Layout::left_to_right(Align::Center),
                                |ui| {
                                    ui.set_max_width(name_w);
                                    ui.add(
                                        egui::Label::new(semibold(
                                            &dev.name,
                                            tokens::text::CAPTION,
                                            palette.text_primary,
                                        ))
                                        .truncate(),
                                    );
                                },
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.spacing_mut().item_spacing.x = 4.0;
                                if ui
                                    .add_sized(
                                        Vec2::new(50.0, 21.0),
                                        egui::Button::new(semibold(
                                            t.new_window_btn,
                                            tokens::text::MICRO,
                                            palette.text_primary,
                                        ))
                                        .fill(palette.control_bg)
                                        .stroke(Stroke::new(1.0, palette.border))
                                        .corner_radius(CornerRadius::same(tokens::radius::SM))
                                        .truncate(),
                                    )
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_text(t.open_new_window_tip)
                                    .clicked()
                                {
                                    actions.open_device_window = Some(dev.id.clone());
                                }
                                if is_active {
                                    Frame::new()
                                        .fill(palette.success_soft)
                                        .corner_radius(CornerRadius::same(tokens::radius::SM))
                                        .inner_margin(Margin::symmetric(6, 2))
                                        .show(ui, |ui| {
                                            ui.label(semibold(
                                                t.device_active,
                                                tokens::text::MICRO,
                                                palette.success,
                                            ));
                                        });
                                } else if ui
                                    .add_sized(
                                        Vec2::new(48.0, 21.0),
                                        egui::Button::new(semibold(
                                            t.switch_device_btn,
                                            tokens::text::MICRO,
                                            Color32::WHITE,
                                        ))
                                        .fill(palette.accent)
                                        .stroke(Stroke::NONE)
                                        .corner_radius(CornerRadius::same(tokens::radius::SM))
                                        .truncate(),
                                    )
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .clicked()
                                {
                                    actions.switch_usb_device =
                                        Some((dev.id.clone(), dev.name.clone()));
                                }
                            });
                        });
                    }
                    },
                );
                if toggle_devices {
                    accordion.toggle(SettingsSection::Devices);
                }
                ui.add_space(6.0);
            }

            // 1. VIDEO & GPU FILTERS
            let mut toggle_video = false;
            accordion_section_card(
                ui,
                palette,
                "settings-sec-video",
                t.section_video,
                accordion.is_open(SettingsSection::Video),
                || toggle_video = true,
                |ui| {
                ui.spacing_mut().item_spacing.y = 5.0;
                let row_gap = ui.spacing().item_spacing.x;
                let label_w = 88.0;
                let combo_w = (ui.available_width() - label_w - row_gap).max(80.0);

                ui.horizontal(|ui| {
                    left_field_label(ui, label_w, 22.0, t.render_engine, palette.text_secondary);
                    constrained_combo(
                        ui,
                        combo_w,
                        "video-render-engine",
                        settings.render_engine.label(),
                        |ui| {
                            for eng in VideoRenderEngine::ALL {
                                ui.selectable_value(&mut settings.render_engine, eng, eng.label());
                            }
                        },
                    );
                });

                ui.horizontal(|ui| {
                    left_field_label(ui, label_w, 22.0, t.vsync, palette.text_secondary);
                    constrained_combo(
                        ui,
                        combo_w,
                        "video-vsync-mode",
                        settings.vsync_mode.label(),
                        |ui| {
                            for vm in VSyncMode::ALL {
                                ui.selectable_value(&mut settings.vsync_mode, vm, vm.label());
                            }
                        },
                    );
                });

                ui.horizontal(|ui| {
                    left_field_label(ui, label_w, 22.0, t.decoder, palette.text_secondary);
                    constrained_combo(
                        ui,
                        combo_w,
                        "video-hw-decoder",
                        settings.hw_decoder.label(),
                        |ui| {
                            for mode in HwDecoderMode::ALL {
                                ui.selectable_value(&mut settings.hw_decoder, mode, mode.label());
                            }
                        },
                    );
                });

                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    left_field_label(ui, label_w, 24.0, t.color_space, palette.text_secondary);
                    let half_w = ((ui.available_width() - 6.0) * 0.5).max(40.0);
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
                    .checkbox(&mut settings.prefer_hevc_444, t.prefer_hevc_444)
                    .on_hover_text(t.prefer_hevc_444_tip)
                    .changed()
                {
                    actions.hevc_444_changed = Some(settings.prefer_hevc_444);
                }
                if ui
                    .checkbox(&mut settings.dock_auto_trim_bars, t.auto_trim_bars)
                    .changed()
                {
                    actions.auto_trim_changed = Some(settings.dock_auto_trim_bars);
                }
                ui.horizontal(|ui| {
                    let row_w = ui.available_width();
                    let bolt_reserve = 18.0;
                    let gap = ui.spacing().item_spacing.x;
                    let chk_w = (row_w - bolt_reserve - gap).max(60.0);
                    ui.allocate_ui_with_layout(
                        Vec2::new(chk_w, 0.0),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            ui.set_max_width(chk_w);
                            let fc_resp = ui
                                .checkbox(&mut settings.usb_fast_charge, t.usb_fast_charge)
                                .on_hover_text(t.usb_fast_charge_tip);
                            if fc_resp.changed() {
                                actions.fast_charge_changed = Some(settings.usb_fast_charge);
                            }
                        },
                    );
                    let (bolt_r, _) =
                        ui.allocate_exact_size(Vec2::splat(13.0), egui::Sense::hover());
                    let bolt_col = if settings.usb_fast_charge {
                        palette.amber_highlight
                    } else {
                        palette.text_muted
                    };
                    paint_icon(ui.painter(), bolt_r, UiIcon::Bolt, bolt_col);
                });

                // Lightweight D3D11 GPU Pixel Shader Image Filters (0% CPU, 0 MB RAM)
                let filters_modified = settings.filter_sharpness.abs() > 0.005
                    || settings.filter_brightness.abs() > 0.005
                    || settings.filter_vibrance.abs() > 0.005;
                ui.add_space(2.0);
                egui::CollapsingHeader::new(
                    RichText::new(t.gpu_filters)
                        .size(tokens::text::CAPTION)
                        .color(if filters_modified {
                            palette.accent
                        } else {
                            palette.text_secondary
                        }),
                )
                .id_salt("gpu-image-filters")
                .default_open(filters_modified)
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 3.0;
                    if filters_modified {
                        ui.horizontal(|ui| {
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
                                    .clicked()
                                {
                                    settings.filter_sharpness = 0.0;
                                    settings.filter_brightness = 0.0;
                                    settings.filter_vibrance = 0.0;
                                }
                            });
                        });
                    }

                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(t.filter_sharpness)
                                .size(tokens::text::MICRO)
                                .color(palette.text_secondary),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(semibold(
                                format!("{:.0}%", settings.filter_sharpness * 100.0),
                                tokens::text::MICRO,
                                palette.text_muted,
                            ));
                        });
                    });
                    tactile_pill_slider(ui, &mut settings.filter_sharpness, 0.0..=1.0, true, palette);

                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(t.filter_brightness)
                                .size(tokens::text::MICRO)
                                .color(palette.text_secondary),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(semibold(
                                format!("{:+.0}%", settings.filter_brightness * 100.0),
                                tokens::text::MICRO,
                                palette.text_muted,
                            ));
                        });
                    });
                    tactile_pill_slider(
                        ui,
                        &mut settings.filter_brightness,
                        -0.25..=0.25,
                        true,
                        palette,
                    );

                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(t.filter_vibrance)
                                .size(tokens::text::MICRO)
                                .color(palette.text_secondary),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(semibold(
                                format!("{:+.0}%", settings.filter_vibrance * 100.0),
                                tokens::text::MICRO,
                                palette.text_muted,
                            ));
                        });
                    });
                    tactile_pill_slider(
                        ui,
                        &mut settings.filter_vibrance,
                        -0.50..=0.50,
                        true,
                        palette,
                    );
                });
                },
            );
            if toggle_video {
                accordion.toggle(SettingsSection::Video);
            }

            ui.add_space(6.0);

            // 2. AUDIO, RECORDING & INSTANT REPLAY
            let mut toggle_audio = false;
            accordion_section_card(
                ui,
                palette,
                "settings-sec-audio",
                t.section_audio_recording,
                accordion.is_open(SettingsSection::AudioRecording),
                || toggle_audio = true,
                |ui| {
                ui.spacing_mut().item_spacing.y = 6.0;
                let label_w = 64.0;

                // WASAPI Audio Output Device Selector (live hot-swap!)
                ui.horizontal(|ui| {
                    let gap = ui.spacing().item_spacing.x;
                    let refresh_w = 24.0;
                    let combo_w =
                        (ui.available_width() - label_w - refresh_w - gap * 2.0).max(60.0);
                    left_field_label(ui, label_w, 22.0, t.audio_output, palette.text_secondary);
                    let current_audio_label = if settings.audio_output_device.trim().is_empty() {
                        t.audio_default.to_string()
                    } else {
                        settings.audio_output_device.clone()
                    };
                    constrained_combo(
                        ui,
                        combo_w,
                        "audio-output-device",
                        &current_audio_label,
                        |ui| {
                            let mut sel = settings.audio_output_device.clone();
                            if ui
                                .selectable_value(&mut sel, String::new(), t.audio_default)
                                .clicked()
                                && sel != settings.audio_output_device
                            {
                                settings.audio_output_device = sel.clone();
                                actions.audio_device_changed = Some(sel);
                            }
                            for dev_name in dctx.audio_devices {
                                let mut s2 = settings.audio_output_device.clone();
                                if ui
                                    .selectable_value(&mut s2, dev_name.clone(), dev_name)
                                    .clicked()
                                    && s2 != settings.audio_output_device
                                {
                                    settings.audio_output_device = s2.clone();
                                    actions.audio_device_changed = Some(s2);
                                }
                            }
                        },
                    );
                    if ui
                        .add_sized(
                            Vec2::new(refresh_w, 22.0),
                            egui::Button::new(semibold("↻", 12.0, palette.text_secondary))
                                .fill(palette.control_bg)
                                .stroke(Stroke::new(1.0, palette.border))
                                .corner_radius(CornerRadius::same(tokens::radius::SM)),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    {
                        actions.refresh_audio_devices = true;
                    }
                });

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
                    ui.spacing_mut().item_spacing.x = 5.0;
                    let third_w = ((ui.available_width() - 10.0) / 3.0).max(40.0);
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

                // Recording Quality Preset (Balanced / High / Ultra)
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    left_field_label(ui, label_w, 24.0, t.record_quality, palette.text_secondary);
                    let seg_w = ((ui.available_width() - 8.0) / 3.0).max(36.0);
                    for preset in RecordQualityPreset::ALL {
                        if segment_button(
                            ui,
                            preset.label(),
                            settings.record_quality == preset,
                            palette,
                            seg_w,
                        )
                        .clicked()
                        {
                            settings.record_quality = preset;
                        }
                    }
                });

                // Hardware Encoder Selector (Auto / NVENC / QSV / AMF / CPU)
                ui.horizontal(|ui| {
                    let gap = ui.spacing().item_spacing.x;
                    let combo_w = (ui.available_width() - label_w - gap).max(70.0);
                    left_field_label(ui, label_w, 22.0, t.record_encoder, palette.text_secondary);
                    constrained_combo(
                        ui,
                        combo_w,
                        "record-encoder-mode",
                        settings.record_encoder.label(),
                        |ui| {
                            for enc in RecordEncoderMode::ALL {
                                ui.selectable_value(&mut settings.record_encoder, enc, enc.label());
                            }
                        },
                    );
                });

                // Instant Replay Buffer (15s / 30s / 60s + 1-click Save Clip)
                ui.separator();
                ui.horizontal(|ui| {
                    if ui
                        .checkbox(&mut settings.replay_enabled, t.instant_replay)
                        .on_hover_text(t.instant_replay_tip)
                        .changed()
                    {
                        actions.replay_toggled = Some(settings.replay_enabled);
                    }
                    if settings.replay_enabled && dctx.replay_buffered_secs >= 1.0 {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(
                                RichText::new(format!("{:.0}s", dctx.replay_buffered_secs))
                                    .size(tokens::text::MICRO)
                                    .color(palette.success),
                            );
                        });
                    }
                });
                if settings.replay_enabled {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        let dur_w = 38.0;
                        for secs in [15u16, 30, 60] {
                            let lbl = format!("{secs}s");
                            if segment_button(
                                ui,
                                &lbl,
                                settings.replay_duration_secs == secs,
                                palette,
                                dur_w,
                            )
                            .clicked()
                            {
                                settings.replay_duration_secs = secs;
                                actions.replay_duration_changed = Some(secs);
                            }
                        }
                        let save_w = ui.available_width().max(56.0);
                        let can_save =
                            dctx.has_video && !dctx.replay_saving && dctx.replay_buffered_secs >= 0.5;
                        let btn_lbl = if dctx.replay_saving {
                            t.replay_saving
                        } else {
                            t.save_replay_btn
                        };
                        if ui
                            .add_enabled(
                                can_save,
                                egui::Button::new(semibold(
                                    btn_lbl,
                                    tokens::text::CAPTION,
                                    if can_save {
                                        Color32::WHITE
                                    } else {
                                        palette.text_muted
                                    },
                                ))
                                .fill(if can_save {
                                    palette.accent
                                } else {
                                    palette.control_bg
                                })
                                .stroke(Stroke::NONE)
                                .corner_radius(CornerRadius::same(tokens::radius::MD))
                                .min_size(Vec2::new(save_w, 24.0))
                                .truncate(),
                            )
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text(t.replay_save_tip)
                            .clicked()
                        {
                            actions.save_replay_now = true;
                        }
                    });
                }

                // Recording output folder selector + open folder
                ui.separator();
                let full_dir_str = dctx.active_recordings_dir.display().to_string();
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
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let half_w = ((ui.available_width() - 6.0) * 0.5).max(56.0);
                    if ui
                        .add_sized(
                            Vec2::new(half_w, 26.0),
                            egui::Button::new(semibold(
                                t.choose_folder,
                                tokens::text::CAPTION,
                                palette.text_primary,
                            ))
                            .fill(palette.control_bg)
                            .stroke(Stroke::new(1.0, palette.border))
                            .corner_radius(CornerRadius::same(tokens::radius::MD))
                            .truncate(),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text(t.choose_folder_tip)
                        .clicked()
                    {
                        actions.pick_recording_dir = true;
                    }
                    if ui
                        .add_sized(
                            Vec2::new(half_w, 26.0),
                            egui::Button::new(semibold(
                                t.open_folder,
                                tokens::text::CAPTION,
                                palette.text_primary,
                            ))
                            .fill(palette.control_bg)
                            .stroke(Stroke::new(1.0, palette.border))
                            .corner_radius(CornerRadius::same(tokens::radius::MD))
                            .truncate(),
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
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let half_w = ((ui.available_width() - 6.0) * 0.5).max(56.0);

                    let (vcam_fill, vcam_stroke, vcam_fg, vcam_lbl) = if dctx.vcam_active {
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
                        .add_sized(
                            Vec2::new(half_w, 26.0),
                            egui::Button::new(semibold(vcam_lbl, tokens::text::CAPTION, vcam_fg))
                                .fill(vcam_fill)
                                .stroke(vcam_stroke)
                                .corner_radius(CornerRadius::same(tokens::radius::MD))
                                .truncate(),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text(t.vcam_tip)
                        .clicked()
                    {
                        actions.toggle_vcam = true;
                    }

                    let ocr_btn = ui
                        .add_enabled_ui(dctx.has_video, |ui| {
                            ui.add_sized(
                                Vec2::new(half_w, 26.0),
                                egui::Button::new(semibold(
                                    t.copy_text_ocr,
                                    tokens::text::CAPTION,
                                    if dctx.has_video {
                                        palette.text_primary
                                    } else {
                                        palette.text_muted
                                    },
                                ))
                                .fill(palette.control_bg)
                                .stroke(Stroke::new(1.0, palette.border))
                                .corner_radius(CornerRadius::same(tokens::radius::MD))
                                .truncate(),
                            )
                        })
                        .inner
                        .on_hover_text(t.ocr_tip);
                    if ocr_btn.clicked() {
                        actions.run_ocr = true;
                    }
                });
                },
            );
            if toggle_audio {
                accordion.toggle(SettingsSection::AudioRecording);
            }

            ui.add_space(6.0);

            // 3. APPEARANCE & SYSTEM (Theme, Language, Tray, Auto-Popup, Auto-Updates)
            let mut toggle_appearance = false;
            accordion_section_card(
                ui,
                palette,
                "settings-sec-appearance",
                t.section_appearance,
                accordion.is_open(SettingsSection::Appearance),
                || toggle_appearance = true,
                |ui| {
                ui.spacing_mut().item_spacing.y = 6.0;

                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let half_w = ((ui.available_width() - 6.0) * 0.5).max(56.0);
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
                ui.horizontal(|ui| {
                    let gap = ui.spacing().item_spacing.x;
                    let combo_w = (ui.available_width() - label_w - gap).max(70.0);
                    left_field_label(ui, label_w, 22.0, t.language, palette.text_secondary);
                    constrained_combo(
                        ui,
                        combo_w,
                        "app-language-select",
                        settings.language.native_name(),
                        |ui| {
                            for option in AppLanguage::ALL {
                                ui.selectable_value(
                                    &mut settings.language,
                                    option,
                                    option.native_name(),
                                );
                            }
                        },
                    );
                });

                ui.checkbox(&mut settings.show_stream_info, t.show_stream_info);
                ui.checkbox(&mut settings.always_on_top, t.always_on_top);
                },
            );
            if toggle_appearance {
                accordion.toggle(SettingsSection::Appearance);
            }

            ui.add_space(6.0);

            // 4. SYSTEM TRAY, AUTO-POPUP & AUTO-UPDATES
            let mut toggle_system = false;
            accordion_section_card(
                ui,
                palette,
                "settings-sec-system",
                t.section_system,
                accordion.is_open(SettingsSection::System),
                || toggle_system = true,
                |ui| {
                ui.spacing_mut().item_spacing.y = 5.0;
                ui.checkbox(&mut settings.minimize_to_tray, t.minimize_to_tray);
                ui.checkbox(&mut settings.auto_popup_on_usb, t.auto_popup_usb);
                ui.checkbox(&mut settings.auto_check_updates, t.auto_check_updates);

                ui.add_space(2.0);
                match dctx.update_state {
                    UpdateInstallState::Downloading {
                        version,
                        downloaded,
                        total,
                    } => {
                        let frac = if *total > 0 {
                            (*downloaded as f32 / *total as f32).clamp(0.0, 1.0)
                        } else {
                            0.0
                        };
                        let label = if *total > 0 {
                            format!(
                                "{} v{} • {:.0}% ({:.1}/{:.1} MB)",
                                t.update_downloading_prefix,
                                version,
                                frac * 100.0,
                                *downloaded as f64 / 1_048_576.0,
                                *total as f64 / 1_048_576.0
                            )
                        } else {
                            format!(
                                "{} v{} • {:.1} MB",
                                t.update_downloading_prefix,
                                version,
                                *downloaded as f64 / 1_048_576.0
                            )
                        };
                        ui.add(
                            egui::Label::new(semibold(label, tokens::text::MICRO, palette.accent))
                                .truncate(),
                        );
                        ui.add(
                            egui::ProgressBar::new(frac)
                                .desired_height(6.0)
                                .fill(palette.accent),
                        );
                    }
                    UpdateInstallState::Verifying { version } => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(semibold(
                                format!("{} v{}", t.update_verifying, version),
                                tokens::text::CAPTION,
                                palette.accent,
                            ));
                        });
                    }
                    UpdateInstallState::Installing { version } => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(semibold(
                                format!("{} v{}", t.update_restarting, version),
                                tokens::text::CAPTION,
                                palette.accent,
                            ));
                        });
                    }
                    UpdateInstallState::Idle => {
                        if let Some(rel) = dctx.available_update {
                            ui.horizontal(|ui| {
                                let row_w = ui.available_width();
                                let txt_w = (row_w - 92.0).max(56.0);
                                ui.allocate_ui_with_layout(
                                    Vec2::new(txt_w, 24.0),
                                    Layout::left_to_right(Align::Center),
                                    |ui| {
                                        ui.set_max_width(txt_w);
                                        ui.add(
                                            egui::Label::new(semibold(
                                                format!(
                                                    "{} v{}",
                                                    t.update_available_prefix, rel.version
                                                ),
                                                tokens::text::CAPTION,
                                                palette.accent,
                                            ))
                                            .truncate(),
                                        );
                                    },
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if ui
                                        .add_sized(
                                            Vec2::new(82.0, 24.0),
                                            egui::Button::new(semibold(
                                                t.download_update_btn,
                                                tokens::text::CAPTION,
                                                Color32::WHITE,
                                            ))
                                            .fill(palette.accent)
                                            .stroke(Stroke::NONE)
                                            .corner_radius(CornerRadius::same(tokens::radius::MD))
                                            .truncate(),
                                        )
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .clicked()
                                    {
                                        actions.start_update_install = Some(rel.clone());
                                    }
                                });
                            });
                        } else {
                            ui.horizontal(|ui| {
                                let row_w = ui.available_width();
                                let txt_w = (row_w - 108.0).max(56.0);
                                ui.allocate_ui_with_layout(
                                    Vec2::new(txt_w, 24.0),
                                    Layout::left_to_right(Align::Center),
                                    |ui| {
                                        ui.set_max_width(txt_w);
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(concat!(
                                                    "ScreenX v",
                                                    env!("CARGO_PKG_VERSION")
                                                ))
                                                .size(tokens::text::MICRO)
                                                .color(palette.text_muted),
                                            )
                                            .truncate(),
                                        );
                                    },
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    let lbl = if dctx.update_checking {
                                        t.checking_updates
                                    } else {
                                        t.check_updates_btn
                                    };
                                    if ui
                                        .add_enabled(
                                            !dctx.update_checking,
                                            egui::Button::new(semibold(
                                                lbl,
                                                tokens::text::CAPTION,
                                                palette.text_primary,
                                            ))
                                            .fill(palette.control_bg)
                                            .stroke(Stroke::new(1.0, palette.border))
                                            .corner_radius(CornerRadius::same(tokens::radius::MD))
                                            .min_size(Vec2::new(98.0, 24.0))
                                            .truncate(),
                                        )
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .clicked()
                                    {
                                        actions.check_updates_now = true;
                                    }
                                });
                            });
                        }
                    }
                }
                },
            );
            if toggle_system {
                accordion.toggle(SettingsSection::System);
            }
        });

    actions
}
