#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod airplay;
mod audio;
mod backend;
mod ocr;
mod state;
mod ui;
mod usb;
mod video;
mod window_fx;

use std::sync::Arc;

use egui::ViewportBuilder;
use tracing_subscriber::EnvFilter;

use crate::audio::AudioPlayer;
use crate::state::{DisplaySettings, FrameStore};
use crate::ui::ScreenXApp;

fn main() -> eframe::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("screenx=info")),
        )
        .init();

    let settings = DisplaySettings::default();
    let frames = FrameStore::new();
    let audio = Arc::new(AudioPlayer::new());

    let backend = backend::start_backend(
        Arc::clone(&frames),
        Arc::clone(&audio),
        settings.airplay_name.clone(),
        settings.airplay_enabled,
        settings.video_bitrate_mbps,
        settings.remote_control_enabled,
    );

    let native_options = eframe::NativeOptions {
        wgpu_options: eframe::egui_wgpu::WgpuConfiguration {
            surface: eframe::egui_wgpu::SurfaceConfig {
                present_mode: eframe::wgpu::PresentMode::AutoNoVsync,
                desired_maximum_frame_latency: Some(1),
            },
            ..Default::default()
        },
        viewport: ViewportBuilder::default()
            .with_title("ScreenX")
            .with_inner_size([460.0, 860.0])
            .with_min_inner_size([360.0, 560.0])
            .with_decorations(false)
            .with_transparent(true),
        ..Default::default()
    };

    eframe::run_native(
        "ScreenX",
        native_options,
        Box::new(move |cc| {
            Ok(Box::new(ScreenXApp::new(
                cc, frames, audio, backend, settings,
            )))
        }),
    )
}
