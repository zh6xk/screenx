#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod airplay;
mod ap_valeria;
mod audio;
mod avcodec_dec;
mod backend;
mod ncm_net;
mod ocr;
mod playfair;
mod playfair_tables;
mod recorder;
mod render_engine;
mod state;
mod ui;
mod usb_dock;
mod usb_driver;
mod vcam;
mod video;
mod window_fx;

use std::sync::Arc;

use egui::ViewportBuilder;
use tracing_subscriber::EnvFilter;

use crate::audio::AudioPlayer;
use crate::state::{DisplaySettings, FrameStore};
use crate::ui::ScreenXApp;

fn init_session_logging() {
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("screenx=info"));

    let log_path = std::env::var_os("LOCALAPPDATA")
        .map(|p| std::path::PathBuf::from(p).join("ScreenX").join("session.log"))
        .or_else(|| {
            directories::BaseDirs::new()
                .map(|b| b.data_local_dir().join("ScreenX").join("session.log"))
        });

    if let Some(path) = log_path {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        // Keep diagnostic log compact (rotate/truncate on startup if > 512 KB)
        if let Ok(meta) = std::fs::metadata(&path)
            && meta.len() > 512 * 1024
        {
            let _ = std::fs::remove_file(&path);
        }
        if let Ok(file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            let writer = std::sync::Mutex::new(file);
            let _ = tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_ansi(false)
                .with_writer(writer)
                .try_init();
            return;
        }
    }

    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .try_init();
}

fn main() -> eframe::Result<()> {
    // Handle elevated zero-reboot USB Composite Parent driver installer CLI mode before starting GUI
    if let Some(exit_code) = usb_driver::maybe_run_elevated_driver_cli() {
        std::process::exit(exit_code);
    }

    init_session_logging();

    // Auto-register ScreenX Virtual Camera & ScreenX Virtual Audio in HKCU (no Admin required)
    let _ = vcam::ensure_vcam_registered();

    let settings = DisplaySettings::load_or_default();
    let frames = FrameStore::new();
    frames.set_hw_decoder_mode(settings.hw_decoder);
    frames.set_color_space(settings.color_space);
    let audio = Arc::new(AudioPlayer::new());

    let backend = backend::start_backend(
        Arc::clone(&frames),
        Arc::clone(&audio),
        settings.airplay_name.clone(),
        settings.airplay_enabled,
        settings.dock_auto_trim_bars,
    );

    let default_setup = match eframe::egui_wgpu::WgpuSetup::without_display_handle() {
        eframe::egui_wgpu::WgpuSetup::CreateNew(mut create_new) => {
            // Live video renders on our dedicated native Direct3D 11 child HWND (primary iGPU).
            // Using GL (with LowPower + MemoryUsage fallback) for the tiny 40px egui chrome avoids
            // DX12 probing/loading the discrete NVIDIA RTX driver (~200 MB mapped DLLs + ~140 MB Commit RAM)!
            create_new.instance_descriptor.backends = eframe::wgpu::Backends::GL;
            create_new.power_preference = eframe::wgpu::PowerPreference::LowPower;
            let base_desc_fn = create_new.device_descriptor;
            create_new.device_descriptor = Arc::new(move |adapter| {
                let mut desc = (base_desc_fn)(adapter);
                desc.memory_hints = eframe::wgpu::MemoryHints::MemoryUsage;
                desc
            });
            eframe::egui_wgpu::WgpuSetup::CreateNew(create_new)
        }
        other => other,
    };

    let native_options = eframe::NativeOptions {
        wgpu_options: eframe::egui_wgpu::WgpuConfiguration {
            wgpu_setup: default_setup,
            surface: eframe::egui_wgpu::SurfaceConfig {
                present_mode: eframe::wgpu::PresentMode::Fifo,
                desired_maximum_frame_latency: Some(1),
            },
            ..Default::default()
        },
        viewport: ViewportBuilder::default()
            .with_title("ScreenX")
            .with_inner_size([780.0, 560.0])
            .with_min_inner_size([220.0, 260.0])
            .with_decorations(false)
            .with_transparent(false),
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
