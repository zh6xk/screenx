use std::time::Instant;

use egui::{Align, Color32, CornerRadius, Frame, Layout, Margin, RichText, Stroke, Ui, Vec2};

use crate::ocr;
use crate::state::{
    DisplaySettings, GlassStyle, HwDecoderMode, OcrResult, VSyncMode, VideoColorSpace,
    VideoRenderEngine,
};
use crate::ui::theme::{
    MacPalette, drawer_header, ink_pill_button, section_card, segment_button, semibold,
    tactile_pill_slider, tokens,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveDrawer {
    None,
    Ocr,
    Display,
}

/// Panel WinRT OCR untuk menyalin teks langsung dari layar iPhone / iPad.
#[allow(clippy::too_many_arguments)]
pub fn draw_ocr_drawer(
    ui: &mut Ui,
    palette: &MacPalette,
    ocr_result: &Option<OcrResult>,
    ocr_busy: bool,
    show_overlay: &mut bool,
    on_run_ocr: &mut bool,
    show_close: bool,
    on_close: &mut bool,
    toast: &mut Option<(String, Instant)>,
) {
    drawer_header(
        ui,
        palette,
        "Salin Teks (OCR)",
        "Ambil teks dari layar iPhone / iPad",
        show_close,
        on_close,
    );

    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            section_card(ui, palette, Some("PINDAI LAYAR"), |ui| {
                if ocr_busy {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(
                            RichText::new("Memindai teks di layar...")
                                .size(tokens::text::BODY)
                                .color(palette.text_secondary),
                        );
                    });
                } else if ink_pill_button(
                    ui,
                    "Pindai Layar Sekarang (Ctrl+Shift+O)",
                    palette,
                    Vec2::new(ui.available_width(), 34.0),
                )
                .clicked()
                {
                    *on_run_ocr = true;
                }

                ui.add_space(tokens::space::XS);
                ui.checkbox(show_overlay, "Sorot kotak teks di layar");
            });

            ui.add_space(tokens::space::MD);

            let Some(res) = ocr_result else {
                section_card(ui, palette, None, |ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(
                                "Klik 'Pindai Layar Sekarang' untuk mengambil teks yang tampil di layar perangkat.",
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
                        "{} baris • {} • {} ms",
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
                                    "Salin Semua",
                                    tokens::text::CAPTION,
                                    palette.accent,
                                ))
                                .fill(palette.accent_soft)
                                .stroke(Stroke::new(1.0, palette.accent))
                                .corner_radius(CornerRadius::same(tokens::radius::PILL))
                                .min_size(Vec2::new(82.0, 24.0)),
                            )
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                        && ocr::copy_to_clipboard(&res.full_text).is_ok()
                    {
                        *toast = Some(("Semua teks OCR berhasil disalin".into(), Instant::now()));
                    }
                });
            });

            ui.add_space(tokens::space::SM);

            if res.lines.is_empty() {
                section_card(ui, palette, None, |ui| {
                    ui.label(
                        RichText::new("Tidak ada teks yang terdeteksi pada frame ini.")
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
                                            "Salin",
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
                                    && ocr::copy_to_clipboard(&line.text).is_ok()
                                {
                                    *toast = Some((
                                        format!("Disalin: {}", line.text),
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

/// Panel Pengaturan yang bersih dan ringkas (Tampilan, Layar Dock, Audio & AirPlay).
#[allow(clippy::too_many_arguments)]
pub fn draw_display_drawer(
    ui: &mut Ui,
    palette: &MacPalette,
    settings: &mut DisplaySettings,
    airplay_name_draft: &mut String,
    effects_dirty: &mut bool,
    restart_airplay: &mut bool,
    auto_trim_changed: &mut Option<bool>,
    show_close: bool,
    on_close: &mut bool,
) {
    drawer_header(
        ui,
        palette,
        "Pengaturan",
        "Video Render Engine, Color Space, Tampilan & Audio",
        show_close,
        on_close,
    );

    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            section_card(ui, palette, Some("VIDEO"), |ui| {
                let row_combo_w = (ui.available_width() - 118.0).max(120.0);

                ui.horizontal(|ui| {
                    ui.add_sized(
                        [110.0, 26.0],
                        egui::Label::new(
                            RichText::new("Hardware decoder")
                                .size(tokens::text::CAPTION)
                                .color(palette.text_secondary),
                        ),
                    );
                    egui::ComboBox::from_id_salt("video-hw-decoder")
                        .width(row_combo_w)
                        .selected_text(settings.hw_decoder.label())
                        .show_ui(ui, |ui| {
                            for mode in HwDecoderMode::ALL {
                                ui.selectable_value(&mut settings.hw_decoder, mode, mode.label());
                            }
                        });
                });

                ui.add_space(tokens::space::XS);

                ui.horizontal(|ui| {
                    ui.add_sized(
                        [110.0, 26.0],
                        egui::Label::new(
                            RichText::new("Render Engine")
                                .size(tokens::text::CAPTION)
                                .color(palette.text_secondary),
                        ),
                    );
                    egui::ComboBox::from_id_salt("video-render-engine")
                        .width(row_combo_w)
                        .selected_text(settings.render_engine.label())
                        .show_ui(ui, |ui| {
                            for eng in VideoRenderEngine::ALL {
                                ui.selectable_value(&mut settings.render_engine, eng, eng.label());
                            }
                        });
                });

                ui.add_space(tokens::space::XS);

                ui.horizontal(|ui| {
                    ui.add_sized(
                        [110.0, 26.0],
                        egui::Label::new(
                            RichText::new("Color Space")
                                .size(tokens::text::CAPTION)
                                .color(palette.text_secondary),
                        ),
                    );
                    egui::ComboBox::from_id_salt("video-color-space")
                        .width(row_combo_w)
                        .selected_text(settings.color_space.label())
                        .show_ui(ui, |ui| {
                            for cs in VideoColorSpace::ALL {
                                ui.selectable_value(&mut settings.color_space, cs, cs.label());
                            }
                        });
                });

                ui.add_space(tokens::space::XS);

                ui.horizontal(|ui| {
                    ui.add_sized(
                        [110.0, 26.0],
                        egui::Label::new(
                            RichText::new("VSync")
                                .size(tokens::text::CAPTION)
                                .color(palette.text_secondary),
                        ),
                    );
                    egui::ComboBox::from_id_salt("video-vsync-mode")
                        .width(row_combo_w)
                        .selected_text(settings.vsync_mode.label())
                        .show_ui(ui, |ui| {
                            for vm in VSyncMode::ALL {
                                ui.selectable_value(&mut settings.vsync_mode, vm, vm.label());
                            }
                        });
                });

                ui.add_space(tokens::space::SM);
                ui.label(
                    RichText::new("Anti-Aliasing")
                        .size(tokens::text::CAPTION)
                        .color(palette.text_secondary),
                );
                ui.horizontal(|ui| {
                    let half_w = ((ui.available_width() - tokens::space::SM) * 0.5).max(80.0);
                    if segment_button(ui, "Enable", settings.anti_aliasing, palette, half_w)
                        .clicked()
                    {
                        settings.anti_aliasing = true;
                    }
                    if segment_button(ui, "Disable", !settings.anti_aliasing, palette, half_w)
                        .clicked()
                    {
                        settings.anti_aliasing = false;
                    }
                });
            });

            ui.add_space(tokens::space::SM);

            section_card(ui, palette, Some("TAMPILAN"), |ui| {
                ui.label(
                    RichText::new("Tema")
                        .size(tokens::text::CAPTION)
                        .color(palette.text_secondary),
                );
                ui.horizontal(|ui| {
                    let half_w = ((ui.available_width() - tokens::space::SM) * 0.5).max(80.0);
                    if segment_button(ui, "Terang", !settings.dark_mode, palette, half_w).clicked()
                        && settings.dark_mode
                    {
                        settings.dark_mode = false;
                        *effects_dirty = true;
                    }
                    if segment_button(ui, "Gelap", settings.dark_mode, palette, half_w).clicked()
                        && !settings.dark_mode
                    {
                        settings.dark_mode = true;
                        *effects_dirty = true;
                    }
                });

                ui.add_space(tokens::space::SM);
                ui.label(
                    RichText::new("Efek Jendela")
                        .size(tokens::text::CAPTION)
                        .color(palette.text_secondary),
                );
                ui.horizontal(|ui| {
                    let third_w =
                        ((ui.available_width() - tokens::space::SM * 2.0) / 3.0).max(58.0);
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
                    ui.add_space(tokens::space::SM);
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Transparansi")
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

            section_card(ui, palette, Some("LAYAR DOCK CONNECTOR"), |ui| {
                if ui
                    .checkbox(
                        &mut settings.dock_auto_trim_bars,
                        "Rapikan bingkai hitam otomatis",
                    )
                    .on_hover_text(
                        "Menghapus bingkai hitam kiri/kanan saat Portrait & atas/bawah saat Landscape agar layar penuh.",
                    )
                    .changed()
                {
                    *auto_trim_changed = Some(settings.dock_auto_trim_bars);
                }

                ui.add_space(tokens::space::XS);
                ui.checkbox(&mut settings.always_on_top, "Selalu di atas (Always on Top)");

                ui.add_space(tokens::space::SM);
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "Dock Connector Murni aktif otomatis dengan resolusi asli perangkat, jam & baterai asli, serta audio lossless 48 kHz.",
                        )
                        .size(tokens::text::CAPTION)
                        .color(palette.text_muted),
                    )
                    .wrap(),
                );
            });

            ui.add_space(tokens::space::SM);

            section_card(ui, palette, Some("AUDIO & WI-FI AIRPLAY"), |ui| {
                ui.horizontal(|ui| {
                    ui.checkbox(&mut settings.audio_muted, "Bisukan speaker laptop");
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(semibold(
                            format!("{:.0}%", settings.audio_volume * 100.0),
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

                ui.add_space(tokens::space::MD);
                ui.label(
                    RichText::new("Nama Penerima Wi-Fi AirPlay")
                        .size(tokens::text::CAPTION)
                        .color(palette.text_secondary),
                );
                ui.add_space(tokens::space::XS);
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(airplay_name_draft)
                            .desired_width((ui.available_width() - 78.0).max(110.0)),
                    );
                    if ui
                        .add(
                            egui::Button::new(semibold(
                                "Simpan",
                                tokens::text::CAPTION,
                                Color32::WHITE,
                            ))
                            .fill(palette.accent)
                            .stroke(Stroke::NONE)
                            .corner_radius(CornerRadius::same(tokens::radius::MD))
                            .min_size(Vec2::new(66.0, 26.0)),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    {
                        let trimmed = airplay_name_draft.trim();
                        if !trimmed.is_empty() {
                            settings.airplay_name = trimmed.to_string();
                            *restart_airplay = true;
                        }
                    }
                });
            });
        });
}
