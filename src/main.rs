#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod airplay;
mod ap_valeria;
mod audio;
mod avcodec_dec;
mod backend;
#[cfg(windows)]
mod d3d11_ui_host;
mod i18n;
mod ncm_net;
mod ocr;
mod playfair;
mod playfair_tables;
mod recorder;
mod render_engine;
mod state;
mod ui;
mod updater;
mod usb_dock;
mod usb_driver;
mod vcam;
mod video;
mod window_fx;

use std::sync::Arc;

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

fn parse_pinned_device_cli() -> Option<String> {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--device" {
            if let Some(val) = args.next() {
                let t = val.trim();
                if !t.is_empty() {
                    return Some(t.to_string());
                }
            }
        } else if let Some(val) = arg.strip_prefix("--device=") {
            let t = val.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
    }
    None
}

fn main() -> anyhow::Result<()> {
    // Handle elevated zero-reboot USB Composite Parent driver installer CLI mode before starting GUI
    if let Some(exit_code) = usb_driver::maybe_run_elevated_driver_cli() {
        std::process::exit(exit_code);
    }
    if std::env::args().skip(1).any(|a| a == "--unregister-vcam") {
        vcam::unregister_vcam();
        return Ok(());
    }

    init_session_logging();

    let pinned_udid = parse_pinned_device_cli();
    let is_secondary = pinned_udid.is_some();

    // Note: Virtual Camera & Virtual Audio COM registration is strictly on-demand inside
    // `VirtualCamBridge::start()` so Discord/browsers never preload & lock `screenx_vcam.dll`
    // unless the user explicitly activates Virtual Camera (zero-restart uninstalls!).

    let settings = DisplaySettings::load_or_default();
    let frames = FrameStore::new();
    frames.set_hw_decoder_mode(settings.hw_decoder);
    frames.set_color_space(settings.color_space);
    frames
        .replay_buffer()
        .set_duration_secs(settings.replay_duration_secs);
    frames
        .replay_buffer()
        .set_enabled(settings.replay_enabled);

    let audio = Arc::new(AudioPlayer::new_with_device(&settings.audio_output_device));
    audio.set_replay_buffer(Some(Arc::clone(frames.replay_buffer())));

    let backend = backend::start_backend(
        Arc::clone(&frames),
        Arc::clone(&audio),
        settings.airplay_name.clone(),
        settings.airplay_enabled && !is_secondary,
        settings.dock_auto_trim_bars,
        settings.usb_fast_charge,
        settings.prefer_low_latency_420,
        pinned_udid.clone(),
    );

    #[cfg(windows)]
    {
        let title = if is_secondary {
            "ScreenX • Multi-Device".to_string()
        } else {
            "ScreenX".to_string()
        };
        d3d11_ui_host::run_native_d3d11(
            d3d11_ui_host::HostConfig {
                title,
                initial_size: egui::Vec2::new(780.0, 560.0),
                min_size: egui::Vec2::new(160.0, 140.0),
                enable_tray: !is_secondary,
            },
            move |egui_ctx, _hwnd| {
                ScreenXApp::new(&egui_ctx, frames, audio, backend, settings, pinned_udid)
            },
        )
    }
    #[cfg(not(windows))]
    {
        let _ = (frames, audio, backend, settings, pinned_udid);
        anyhow::bail!("ScreenX native Direct3D 11 host requires Windows 10/11");
    }
}
