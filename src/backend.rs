use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Once};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crossbeam_channel::{Receiver, Sender, unbounded};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use tracing::{info, warn};

use crate::audio::AudioPlayer;
use crate::state::{
    BackendChannels, BackendCommand, BackendEvent, ConnectionTransport, DiscoveredDevice,
    FrameStore, InputCommand,
};
use crate::usb_aoa::{discover_aoa_devices, run_android_aoa_session};
use crate::usb_dock::{
    apply_idle_usb_fast_charge, discover_dock_usb_devices_fallback, run_usb_dock_session,
};
use crate::usb_driver::{
    auto_install_android_driver, auto_install_composite_parent_driver, scan_android_usb_devices,
    scan_apple_composite_parents,
};

static PANIC_HOOK_ONCE: Once = Once::new();

/// Resolves the crash log path (`%LOCALAPPDATA%\ScreenX\crash.log`, falling back to temp dir).
pub fn crash_log_path() -> PathBuf {
    directories::BaseDirs::new()
        .map(|b| b.data_local_dir().join("ScreenX").join("crash.log"))
        .unwrap_or_else(|| std::env::temp_dir().join("ScreenX_crash.log"))
}

fn format_panic_report(thread_name: &str, payload: &str, location: Option<(&str, u32, u32)>, bt: &str) -> String {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let loc_str = match location {
        Some((file, line, col)) => format!("{file}:{line}:{col}"),
        None => "<unknown>".to_string(),
    };
    format!(
        "=== ScreenX Crash Report (v{}, unix={ts}) ===\nthread: {thread_name}\nlocation: {loc_str}\nmessage: {payload}\nbacktrace:\n{bt}\n\n",
        env!("CARGO_PKG_VERSION")
    )
}

fn append_crash_report_to_path(path: &Path, report: &str) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    // Cap crash log at 1 MB so repeated crashes never bloat disk
    if let Ok(meta) = std::fs::metadata(path)
        && meta.len() > 1024 * 1024
    {
        let _ = std::fs::remove_file(path);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = f.write_all(report.as_bytes());
        let _ = f.flush();
    }
}

/// Installs an idempotent global panic hook that writes thread, location, message, and backtrace
/// to `%LOCALAPPDATA%\ScreenX\crash.log` BEFORE process abort (`panic = "abort"` in release still
/// runs the panic hook cleanly so crashes are never silent!).
pub fn install_panic_hook() {
    PANIC_HOOK_ONCE.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let thread = std::thread::current();
            let thread_name = thread.name().unwrap_or("<unnamed>");
            let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
                (*s).to_string()
            } else if let Some(s) = info.payload().downcast_ref::<String>() {
                s.clone()
            } else {
                "<non-string panic payload>".to_string()
            };
            let loc = info.location().map(|l| (l.file(), l.line(), l.column()));
            let bt = std::backtrace::Backtrace::force_capture().to_string();
            let report = format_panic_report(thread_name, &payload, loc, &bt);
            append_crash_report_to_path(&crash_log_path(), &report);
            prev(info);
        }));
    });
}

/// Spawns the async background orchestrator for Pure USB Dock Connector mirroring
/// and automatic zero-reboot Apple Composite Parent driver setup (wired USB only).
pub fn start_backend(
    frames: Arc<FrameStore>,
    audio: Arc<AudioPlayer>,
    initial_dock_auto_trim_bars: bool,
    initial_usb_fast_charge: bool,
    pinned_udid: Option<String>,
) -> BackendChannels {
    install_panic_hook();

    let (cmd_tx, cmd_rx) = unbounded_channel::<BackendCommand>();
    let (event_tx, event_rx) = unbounded::<BackendEvent>();

    std::thread::Builder::new()
        .name("screenx-backend".into())
        .stack_size(512 * 1024)
        .spawn(move || {
            // Single-threaded Tokio runtime + pure event-driven cmd_rx.recv().await:
            // 0 idle polling wakeups and 2 fewer OS threads than multi_thread!
            let rt = match tokio::runtime::Builder::new_current_thread()
                .max_blocking_threads(2)
                .thread_stack_size(512 * 1024)
                .enable_all()
                .build()
            {
                Ok(r) => r,
                Err(e) => {
                    warn!("Failed to start Tokio runtime: {e}");
                    let _ = event_tx.send(BackendEvent::ErrorMessage(format!(
                        "Failed to start backend service: {e}"
                    )));
                    return;
                }
            };

            rt.block_on(backend_loop(
                frames,
                audio,
                initial_dock_auto_trim_bars,
                initial_usb_fast_charge,
                pinned_udid,
                cmd_rx,
                event_tx,
            ));
            // Never block exit waiting on a lingering spawn_blocking USB/SetupAPI scan
            rt.shutdown_timeout(Duration::from_millis(150));
        })
        .expect("Failed to spawn backend thread");

    BackendChannels { cmd_tx, event_rx }
}

#[allow(clippy::too_many_arguments)]
fn spawn_usb_dock_worker(
    udid: String,
    device_name: String,
    dock_auto_trim_bars: bool,
    usb_fast_charge: bool,
    frames: Arc<FrameStore>,
    audio: Arc<AudioPlayer>,
    input_rx: Receiver<InputCommand>,
    event_tx: Sender<BackendEvent>,
    stop: Arc<AtomicBool>,
    busy_flag: Arc<AtomicBool>,
) -> Option<std::thread::JoinHandle<()>> {
    busy_flag.store(true, Ordering::SeqCst);
    let worker_busy = Arc::clone(&busy_flag);
    let jh = std::thread::Builder::new()
        .name("usb-dock-session".into())
        .spawn(move || {
            match run_usb_dock_session(
                udid,
                device_name,
                dock_auto_trim_bars,
                usb_fast_charge,
                Arc::clone(&frames),
                Arc::clone(&audio),
                event_tx.clone(),
                input_rx,
                Arc::clone(&stop),
            ) {
                Ok(()) => {
                    let _ = event_tx.send(BackendEvent::Disconnected);
                }
                Err(e) => {
                    if !stop.load(Ordering::Relaxed) {
                        let _ = event_tx.send(BackendEvent::ErrorMessage(format!(
                            "USB Dock Connector: {e}"
                        )));
                    }
                    let _ = event_tx.send(BackendEvent::Disconnected);
                }
            }
            worker_busy.store(false, Ordering::SeqCst);
        })
        .ok();
    if jh.is_none() {
        busy_flag.store(false, Ordering::SeqCst);
    }
    jh
}

#[allow(clippy::too_many_arguments)]
fn spawn_android_aoa_worker(
    target_id: String,
    device_name: String,
    frames: Arc<FrameStore>,
    audio: Arc<AudioPlayer>,
    input_rx: Receiver<InputCommand>,
    event_tx: Sender<BackendEvent>,
    stop: Arc<AtomicBool>,
    busy_flag: Arc<AtomicBool>,
) -> Option<std::thread::JoinHandle<()>> {
    busy_flag.store(true, Ordering::SeqCst);
    let worker_busy = Arc::clone(&busy_flag);
    let jh = std::thread::Builder::new()
        .name("android-aoa-session".into())
        .spawn(move || {
            match run_android_aoa_session(
                target_id,
                device_name,
                Arc::clone(&frames),
                Arc::clone(&audio),
                event_tx.clone(),
                input_rx,
                Arc::clone(&stop),
            ) {
                Ok(()) => {
                    let _ = event_tx.send(BackendEvent::Disconnected);
                }
                Err(e) => {
                    if !stop.load(Ordering::Relaxed) {
                        let _ = event_tx.send(BackendEvent::ErrorMessage(format!(
                            "Android USB (AOA): {e}"
                        )));
                    }
                    let _ = event_tx.send(BackendEvent::Disconnected);
                }
            }
            worker_busy.store(false, Ordering::SeqCst);
        })
        .ok();
    if jh.is_none() {
        busy_flag.store(false, Ordering::SeqCst);
    }
    jh
}

/// Runs automatic zero-reboot Composite Parent driver installation for `pid` in a blocking task.
async fn run_driver_install_flow(
    pid: u16,
    device_name: String,
    driver_busy: Arc<AtomicBool>,
    event_tx: Sender<BackendEvent>,
    frames: Arc<FrameStore>,
) {
    if driver_busy.swap(true, Ordering::SeqCst) {
        return;
    }

    let _ = event_tx.send(BackendEvent::DriverInstalling {
        device_name: device_name.clone(),
    });
    let _ = event_tx.send(BackendEvent::StatusMessage(format!(
        "Installing USB driver automatically ({device_name})..."
    )));
    frames.request_repaint();

    let dev_name_clone = device_name.clone();
    let install_res = tokio::task::spawn_blocking(move || {
        auto_install_composite_parent_driver(pid, &dev_name_clone)
    })
    .await;

    driver_busy.store(false, Ordering::SeqCst);

    match install_res {
        Ok(Ok(())) => {
            info!("Auto-install driver USB berhasil untuk {device_name} (PID=0x{pid:04X})");
            let _ = event_tx.send(BackendEvent::DriverInstallFinished {
                ok: true,
                message: format!("{device_name} driver installed automatically! Connecting..."),
            });
        }
        Ok(Err(e)) => {
            warn!("Auto-install driver USB gagal untuk {device_name}: {e:#}");
            let _ = event_tx.send(BackendEvent::DriverInstallFinished {
                ok: false,
                message: format!("{e}"),
            });
        }
        Err(e) => {
            let _ = event_tx.send(BackendEvent::DriverInstallFinished {
                ok: false,
                message: format!("Driver installation interrupted: {e}"),
            });
        }
    }
    frames.request_repaint();
}

/// Runs automatic zero-reboot `libusb-win32` driver installation for an Android USB device.
async fn run_android_driver_install_flow(
    vid: u16,
    pid: u16,
    device_name: String,
    driver_busy: Arc<AtomicBool>,
    event_tx: Sender<BackendEvent>,
    frames: Arc<FrameStore>,
) {
    if driver_busy.swap(true, Ordering::SeqCst) {
        return;
    }

    let _ = event_tx.send(BackendEvent::DriverInstalling {
        device_name: device_name.clone(),
    });
    let _ = event_tx.send(BackendEvent::StatusMessage(format!(
        "Installing Android USB driver automatically ({device_name}, {vid:04X}:{pid:04X})..."
    )));
    frames.request_repaint();

    let dev_name_clone = device_name.clone();
    let install_res = tokio::task::spawn_blocking(move || {
        auto_install_android_driver(vid, pid, &dev_name_clone)
    })
    .await;

    driver_busy.store(false, Ordering::SeqCst);

    match install_res {
        Ok(Ok(())) => {
            info!("Auto-install driver Android USB berhasil untuk {device_name} ({vid:04X}:{pid:04X})");
            let _ = event_tx.send(BackendEvent::DriverInstallFinished {
                ok: true,
                message: format!("{device_name} Android USB driver installed! Connecting..."),
            });
        }
        Ok(Err(e)) => {
            warn!("Auto-install driver Android USB gagal untuk {device_name}: {e:#}");
            let _ = event_tx.send(BackendEvent::DriverInstallFinished {
                ok: false,
                message: format!("{e}"),
            });
        }
        Err(e) => {
            let _ = event_tx.send(BackendEvent::DriverInstallFinished {
                ok: false,
                message: format!("Driver installation interrupted: {e}"),
            });
        }
    }
    frames.request_repaint();
}

async fn backend_loop(
    frames: Arc<FrameStore>,
    audio: Arc<AudioPlayer>,
    initial_dock_auto_trim_bars: bool,
    initial_usb_fast_charge: bool,
    pinned_udid: Option<String>,
    mut cmd_rx: UnboundedReceiver<BackendCommand>,
    event_tx: Sender<BackendEvent>,
) {
    let usb_session_busy = Arc::new(AtomicBool::new(false));
    let driver_install_busy = Arc::new(AtomicBool::new(false));
    let driver_rescan_boost = Arc::new(AtomicBool::new(false));
    let backend_exiting = Arc::new(AtomicBool::new(false));
    let usb_fast_charge_flag = Arc::new(AtomicBool::new(initial_usb_fast_charge));
    let known_names: Arc<parking_lot::Mutex<HashMap<String, String>>> =
        Arc::new(parking_lot::Mutex::new(HashMap::new()));

    // 1. Background USB Dock & Automatic Zero-Reboot Driver Scanner
    //    Paused completely during active USB mirroring so streams stay 100% glitch-free!
    let poll_events = event_tx.clone();
    let poll_frames = Arc::clone(&frames);
    let poll_busy = Arc::clone(&usb_session_busy);
    let poll_drv_busy = Arc::clone(&driver_install_busy);
    let poll_rescan_boost = Arc::clone(&driver_rescan_boost);
    let poll_exit = Arc::clone(&backend_exiting);
    let poll_fast_charge = Arc::clone(&usb_fast_charge_flag);
    let poll_names = Arc::clone(&known_names);
    let poll_pinned = pinned_udid.clone();
    let scanner_task = tokio::spawn(async move {
        let mut attempted_driver_pids: HashSet<u16> = HashSet::new();
        let mut attempted_android_ids: HashSet<(u16, u16)> = HashSet::new();
        let mut seen_ready_ids: HashSet<String> = HashSet::new();
        let mut idle_fast_charged_ids: HashSet<String> = HashSet::new();
        let mut last_sig: Vec<(String, bool)> = Vec::new();
        let mut first_scan = true;
        let mut busy_tick: u32 = 0;
        let mut fast_rescan_until: Option<tokio::time::Instant> = None;

        while !poll_exit.load(Ordering::Acquire) {
            if poll_rescan_boost.swap(false, Ordering::AcqRel) {
                last_sig.clear();
                fast_rescan_until = Some(tokio::time::Instant::now() + Duration::from_secs(12));
            }
            if !poll_busy.load(Ordering::Relaxed) && !poll_drv_busy.load(Ordering::Relaxed) {
                busy_tick = 0;
                let parents = tokio::task::spawn_blocking(scan_apple_composite_parents)
                    .await
                    .unwrap_or_default();

                // Reset retry guard for any device that was unplugged
                let present_pids: HashSet<u16> = parents.iter().map(|p| p.pid).collect();
                attempted_driver_pids.retain(|pid| present_pids.contains(pid));

                // Automatically install exact libusb-win32 Composite Parent driver for ANY new
                // Apple device (e.g. iPad or new iPhone) without reboot or unplug/replug!
                // Secondary `--device` multi-device windows skip auto-install to avoid UAC races.
                if poll_pinned.is_none()
                    && let Some(pending) = parents
                        .iter()
                        .find(|p| p.needs_driver_install() && !attempted_driver_pids.contains(&p.pid))
                {
                    attempted_driver_pids.insert(pending.pid);
                    info!(
                        "Perangkat Apple baru terdeteksi pada driver '{}' ({}, instance={}, PID=0x{:04X}) -> memulai auto-install driver Composite Parent...",
                        pending.current_service,
                        pending.composite_name,
                        pending.instance_id,
                        pending.pid
                    );
                    run_driver_install_flow(
                        pending.pid,
                        pending.composite_name.clone(),
                        Arc::clone(&poll_drv_busy),
                        poll_events.clone(),
                        Arc::clone(&poll_frames),
                    )
                    .await;
                    // Force immediate rapid rescan so newly enumerated libusb0 device connects live
                    last_sig.clear();
                    fast_rescan_until = Some(tokio::time::Instant::now() + Duration::from_secs(12));
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    continue;
                }

                // Discover ready libusb0 Dock Connector devices (iOS) + Android AOA devices (no USB debugging)
                let mut devices = tokio::task::spawn_blocking(discover_dock_usb_devices_fallback)
                    .await
                    .unwrap_or_default();
                let aoa_ready = tokio::task::spawn_blocking(discover_aoa_devices)
                    .await
                    .unwrap_or_default();
                for ad in aoa_ready {
                    if !devices.iter().any(|d| d.id == ad.id) {
                        devices.push(ad);
                    }
                }
                let android_usb = tokio::task::spawn_blocking(scan_android_usb_devices)
                    .await
                    .unwrap_or_default();
                let present_android: HashSet<(u16, u16)> =
                    android_usb.iter().map(|a| (a.vid, a.pid)).collect();
                attempted_android_ids.retain(|vp| present_android.contains(vp));

                if poll_pinned.is_none()
                    && let Some(pending_a) = android_usb
                        .iter()
                        .find(|a| a.needs_driver_install() && !attempted_android_ids.contains(&(a.vid, a.pid)))
                {
                    attempted_android_ids.insert((pending_a.vid, pending_a.pid));
                    info!(
                        "Perangkat Android terdeteksi pada driver '{}' ({}, {:04X}:{:04X}, aoa={}) -> auto-install driver libusb-win32...",
                        pending_a.current_service,
                        pending_a.description,
                        pending_a.vid,
                        pending_a.pid,
                        pending_a.is_aoa_mode
                    );
                    run_android_driver_install_flow(
                        pending_a.vid,
                        pending_a.pid,
                        pending_a.description.clone(),
                        Arc::clone(&poll_drv_busy),
                        poll_events.clone(),
                        Arc::clone(&poll_frames),
                    )
                    .await;
                    last_sig.clear();
                    fast_rescan_until = Some(tokio::time::Instant::now() + Duration::from_secs(12));
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    continue;
                }

                for a in &android_usb {
                    let dev_id = if !a.serial.is_empty() {
                        format!("AOA-{}", a.serial)
                    } else {
                        format!("AOA-{:04X}-{:04X}", a.vid, a.pid)
                    };
                    if !devices.iter().any(|d| d.id == dev_id) {
                        devices.push(DiscoveredDevice {
                            id: dev_id,
                            name: a.description.clone(),
                            model: if a.is_aoa_mode {
                                "Android AOA • Driver Belum Aktif".to_string()
                            } else {
                                "Android USB • No Debugging (AOA 2.0)".to_string()
                            },
                            ios_version: if a.is_libusb0 {
                                "AOA 2.0".to_string()
                            } else {
                                "Driver Needed".to_string()
                            },
                            transport: ConnectionTransport::AndroidUsb,
                            paired: a.is_aoa_mode && a.is_libusb0,
                            needs_driver_install: a.needs_driver_install(),
                            usb_pid: Some(a.pid),
                            usb_vid: Some(a.vid),
                        });
                    }
                }
                let has_ready_usb = devices.iter().any(|d| !d.needs_driver_install);
                if has_ready_usb {
                    fast_rescan_until = None;
                }

                // Append any Apple devices still waiting for driver install (e.g. if user canceled UAC)
                for p in &parents {
                    if p.needs_driver_install() {
                        let clean_name = p
                            .composite_name
                            .strip_suffix(" (Composite Parent)")
                            .unwrap_or(&p.composite_name)
                            .to_string();
                        let dev_id = if !p.serial.is_empty() {
                            p.serial.clone()
                        } else {
                            format!("USB-05AC-{:04X}", p.pid)
                        };
                        if !devices.iter().any(|d| d.id == dev_id) {
                            devices.push(DiscoveredDevice {
                                id: dev_id,
                                name: clean_name,
                                model: format!("{} • Perlu Driver USB Dock", p.composite_name),
                                ios_version: "Driver Belum Aktif".to_string(),
                                transport: ConnectionTransport::Usb,
                                paired: false,
                                needs_driver_install: true,
                                usb_pid: Some(p.pid),
                                usb_vid: Some(crate::usb_driver::APPLE_VID),
                            });
                        }
                    }
                }

                {
                    let mut nm = poll_names.lock();
                    for d in &devices {
                        nm.insert(d.id.clone(), d.name.clone());
                    }
                }

                let ready_ids: HashSet<String> = devices
                    .iter()
                    .filter(|d| !d.needs_driver_install)
                    .map(|d| d.id.clone())
                    .collect();
                seen_ready_ids.retain(|id| ready_ids.contains(id));
                idle_fast_charged_ids.retain(|id| ready_ids.contains(id));

                // If a device stays idle on the Home screen (e.g. Auto-connect is OFF) and Fast Charge is ON,
                // unlock Apple USB Extra Current automatically on the second idle scan tick.
                if poll_pinned.is_none()
                    && poll_fast_charge.load(Ordering::Relaxed)
                    && !poll_busy.load(Ordering::Relaxed)
                    && ready_ids
                        .iter()
                        .any(|id| seen_ready_ids.contains(id) && !idle_fast_charged_ids.contains(id))
                {
                    let applied =
                        tokio::task::spawn_blocking(|| apply_idle_usb_fast_charge(true))
                            .await
                            .unwrap_or(0);
                    if applied > 0 {
                        idle_fast_charged_ids.extend(ready_ids.iter().cloned());
                    }
                } else if !poll_fast_charge.load(Ordering::Relaxed) {
                    idle_fast_charged_ids.clear();
                }
                seen_ready_ids.extend(ready_ids);

                let sig: Vec<(String, bool)> = devices
                    .iter()
                    .map(|d| (d.id.clone(), d.needs_driver_install))
                    .collect();
                if first_scan || sig != last_sig {
                    first_scan = false;
                    last_sig = sig;
                    let _ = poll_events.send(BackendEvent::DevicesUpdated(devices));
                    poll_frames.request_repaint();
                }
            } else if poll_busy.load(Ordering::Relaxed) && !poll_drv_busy.load(Ordering::Relaxed) {
                // Multi-Device live discovery while streaming: pure read-only Win32 SetupAPI registry scan
                // every 3s NEVER opens any libusb0 handle (0.0% interference with the live 60fps stream!).
                busy_tick = busy_tick.wrapping_add(1);
                if busy_tick % 2 == 1 {
                    let parents = tokio::task::spawn_blocking(scan_apple_composite_parents)
                        .await
                        .unwrap_or_default();
                    let devices: Vec<DiscoveredDevice> = parents
                        .iter()
                        .map(|p| {
                            let clean_name = p
                                .composite_name
                                .strip_suffix(" (Composite Parent)")
                                .unwrap_or(&p.composite_name)
                                .to_string();
                            let dev_id = if !p.serial.is_empty() {
                                p.serial.clone()
                            } else {
                                format!("USB-05AC-{:04X}", p.pid)
                            };
                            let known_friendly = poll_names
                                .lock()
                                .iter()
                                .find(|(k, _)| crate::usb_dock::udids_match(k, &dev_id))
                                .map(|(_, v)| v.clone());
                            DiscoveredDevice {
                                id: dev_id,
                                name: known_friendly.unwrap_or(clean_name),
                                model: p.composite_name.clone(),
                                ios_version: if p.needs_driver_install() {
                                    "Driver Pending".to_string()
                                } else {
                                    "USB Dock".to_string()
                                },
                                transport: ConnectionTransport::Usb,
                                paired: !p.needs_driver_install(),
                                needs_driver_install: p.needs_driver_install(),
                                usb_pid: Some(p.pid),
                                usb_vid: Some(crate::usb_driver::APPLE_VID),
                            }
                        })
                        .collect();
                    let sig: Vec<(String, bool)> = devices
                        .iter()
                        .map(|d| (d.id.clone(), d.needs_driver_install))
                        .collect();
                    if sig != last_sig {
                        last_sig = sig;
                        let _ = poll_events.send(BackendEvent::DevicesUpdated(devices));
                        poll_frames.request_repaint();
                    }
                }
            }
            let poll_delay = if fast_rescan_until
                .is_some_and(|until| tokio::time::Instant::now() < until)
            {
                Duration::from_millis(300)
            } else {
                fast_rescan_until = None;
                Duration::from_millis(1500)
            };
            tokio::time::sleep(poll_delay).await;
        }
    });

    let mut active_stop: Option<Arc<AtomicBool>> = None;
    let mut active_input_tx: Option<Sender<InputCommand>> = None;
    let mut active_usb_join: Option<std::thread::JoinHandle<()>> = None;
    let mut dock_auto_trim_bars: bool = initial_dock_auto_trim_bars;

    while let Some(cmd) = cmd_rx.recv().await {
        match cmd {
            BackendCommand::ConnectUsb(udid) => {
                stop_active(
                    &mut active_stop,
                    &mut active_input_tx,
                    &mut active_usb_join,
                    &usb_session_busy,
                    &frames,
                )
                .await;
                let dev_name = known_names
                    .lock()
                    .get(&udid)
                    .cloned()
                    .unwrap_or_else(|| "iPhone".to_string());
                let stop = Arc::new(AtomicBool::new(false));
                let (in_tx, in_rx) = unbounded::<InputCommand>();
                active_stop = Some(Arc::clone(&stop));
                active_input_tx = Some(in_tx);

                active_usb_join = spawn_usb_dock_worker(
                    udid,
                    dev_name,
                    dock_auto_trim_bars,
                    usb_fast_charge_flag.load(Ordering::Relaxed),
                    Arc::clone(&frames),
                    Arc::clone(&audio),
                    in_rx,
                    event_tx.clone(),
                    stop,
                    Arc::clone(&usb_session_busy),
                );
            }
            BackendCommand::ConnectAndroidUsb(target_id) => {
                stop_active(
                    &mut active_stop,
                    &mut active_input_tx,
                    &mut active_usb_join,
                    &usb_session_busy,
                    &frames,
                )
                .await;
                let dev_name = known_names
                    .lock()
                    .get(&target_id)
                    .cloned()
                    .unwrap_or_else(|| "Android".to_string());
                let stop = Arc::new(AtomicBool::new(false));
                let (in_tx, in_rx) = unbounded::<InputCommand>();
                active_stop = Some(Arc::clone(&stop));
                active_input_tx = Some(in_tx);

                active_usb_join = spawn_android_aoa_worker(
                    target_id,
                    dev_name,
                    Arc::clone(&frames),
                    Arc::clone(&audio),
                    in_rx,
                    event_tx.clone(),
                    stop,
                    Arc::clone(&usb_session_busy),
                );
            }
            BackendCommand::ReconnectUsb(udid) => {
                stop_active(
                    &mut active_stop,
                    &mut active_input_tx,
                    &mut active_usb_join,
                    &usb_session_busy,
                    &frames,
                )
                .await;
                audio.flush();
                tokio::time::sleep(Duration::from_millis(180)).await;
                let dev_name = known_names
                    .lock()
                    .get(&udid)
                    .cloned()
                    .unwrap_or_else(|| "iPhone".to_string());
                let stop = Arc::new(AtomicBool::new(false));
                let (in_tx, in_rx) = unbounded::<InputCommand>();
                active_stop = Some(Arc::clone(&stop));
                active_input_tx = Some(in_tx);

                active_usb_join = spawn_usb_dock_worker(
                    udid,
                    dev_name,
                    dock_auto_trim_bars,
                    usb_fast_charge_flag.load(Ordering::Relaxed),
                    Arc::clone(&frames),
                    Arc::clone(&audio),
                    in_rx,
                    event_tx.clone(),
                    stop,
                    Arc::clone(&usb_session_busy),
                );
            }
            BackendCommand::ReconnectAndroidUsb(target_id) => {
                stop_active(
                    &mut active_stop,
                    &mut active_input_tx,
                    &mut active_usb_join,
                    &usb_session_busy,
                    &frames,
                )
                .await;
                audio.flush();
                tokio::time::sleep(Duration::from_millis(180)).await;
                let dev_name = known_names
                    .lock()
                    .get(&target_id)
                    .cloned()
                    .unwrap_or_else(|| "Android".to_string());
                let stop = Arc::new(AtomicBool::new(false));
                let (in_tx, in_rx) = unbounded::<InputCommand>();
                active_stop = Some(Arc::clone(&stop));
                active_input_tx = Some(in_tx);

                active_usb_join = spawn_android_aoa_worker(
                    target_id,
                    dev_name,
                    Arc::clone(&frames),
                    Arc::clone(&audio),
                    in_rx,
                    event_tx.clone(),
                    stop,
                    Arc::clone(&usb_session_busy),
                );
            }
            BackendCommand::InstallAndroidDriver {
                vid,
                pid,
                device_name,
            } => {
                let drv_busy = Arc::clone(&driver_install_busy);
                let boost = Arc::clone(&driver_rescan_boost);
                let ev_tx = event_tx.clone();
                let fr = Arc::clone(&frames);
                tokio::spawn(async move {
                    run_android_driver_install_flow(vid, pid, device_name, drv_busy, ev_tx, fr)
                        .await;
                    boost.store(true, Ordering::Release);
                });
            }
            BackendCommand::InstallUsbDriver { pid, device_name } => {
                let drv_busy = Arc::clone(&driver_install_busy);
                let boost = Arc::clone(&driver_rescan_boost);
                let ev_tx = event_tx.clone();
                let fr = Arc::clone(&frames);
                tokio::spawn(async move {
                    run_driver_install_flow(pid, device_name, drv_busy, ev_tx, fr).await;
                    boost.store(true, Ordering::Release);
                });
            }
            BackendCommand::SetAutoTrimBars(enabled) => {
                dock_auto_trim_bars = enabled;
                if let Some(tx) = &active_input_tx {
                    let _ = tx.send(InputCommand::SetAutoTrimBars(enabled));
                }
            }
            BackendCommand::SetFastCharge(enabled) => {
                usb_fast_charge_flag.store(enabled, Ordering::Relaxed);
                if let Some(tx) = &active_input_tx {
                    let _ = tx.send(InputCommand::SetFastCharge(enabled));
                } else if !usb_session_busy.load(Ordering::Relaxed)
                    && !driver_install_busy.load(Ordering::Relaxed)
                {
                    tokio::spawn(async move {
                        let _ = tokio::task::spawn_blocking(move || {
                            apply_idle_usb_fast_charge(enabled)
                        })
                        .await;
                    });
                }
            }
            BackendCommand::Disconnect => {
                stop_active(
                    &mut active_stop,
                    &mut active_input_tx,
                    &mut active_usb_join,
                    &usb_session_busy,
                    &frames,
                )
                .await;
                audio.flush();
                let _ = event_tx.send(BackendEvent::Disconnected);
                frames.request_repaint();
            }
        }
    }

    // Channel closed (app is exiting): signal all background tasks to stop cleanly under a tight bound!
    backend_exiting.store(true, Ordering::Release);
    scanner_task.abort();
    stop_active_bounded(
        &mut active_stop,
        &mut active_input_tx,
        &mut active_usb_join,
        &usb_session_busy,
        &frames,
        Duration::from_millis(500),
    )
    .await;
    audio.flush();
}

async fn stop_active(
    active_stop: &mut Option<Arc<AtomicBool>>,
    active_input_tx: &mut Option<Sender<InputCommand>>,
    active_usb_join: &mut Option<std::thread::JoinHandle<()>>,
    usb_session_busy: &Arc<AtomicBool>,
    frames: &Arc<FrameStore>,
) {
    stop_active_bounded(
        active_stop,
        active_input_tx,
        active_usb_join,
        usb_session_busy,
        frames,
        Duration::from_millis(2500),
    )
    .await;
}

async fn stop_active_bounded(
    active_stop: &mut Option<Arc<AtomicBool>>,
    active_input_tx: &mut Option<Sender<InputCommand>>,
    active_usb_join: &mut Option<std::thread::JoinHandle<()>>,
    usb_session_busy: &Arc<AtomicBool>,
    frames: &Arc<FrameStore>,
    join_budget: Duration,
) {
    if let Some(flag) = active_stop.take() {
        flag.store(true, Ordering::SeqCst);
    }
    *active_input_tx = None;
    if let Some(jh) = active_usb_join.take() {
        let join_res = tokio::time::timeout(
            join_budget,
            tokio::task::spawn_blocking(move || {
                let _ = jh.join();
            }),
        )
        .await;
        if join_res.is_err() {
            warn!(
                "USB session teardown exceeded {}ms budget; continuing cleanly without blocking",
                join_budget.as_millis()
            );
        }
    }
    usb_session_busy.store(false, Ordering::SeqCst);
    frames.clear();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_panic_report_formatting_and_crash_log_append() {
        let report = format_panic_report(
            "test-worker",
            "synthetic panic test",
            Some(("src/backend.rs", 42, 7)),
            "frame 0: test_fn",
        );
        assert!(report.contains("thread: test-worker"));
        assert!(report.contains("location: src/backend.rs:42:7"));
        assert!(report.contains("message: synthetic panic test"));
        assert!(report.contains("frame 0: test_fn"));

        let tmp = std::env::temp_dir().join(format!(
            "screenx_crash_log_test_{}.log",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&tmp);
        append_crash_report_to_path(&tmp, &report);
        let written = std::fs::read_to_string(&tmp).expect("read written crash log");
        assert!(written.contains("synthetic panic test"));
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn test_backend_loop_exits_fast_when_cmd_channel_drops() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let frames = FrameStore::new();
        let audio = Arc::new(AudioPlayer::new());
        let (cmd_tx, cmd_rx) = unbounded_channel::<BackendCommand>();
        let (event_tx, _event_rx) = unbounded::<BackendEvent>();

        drop(cmd_tx);
        let t0 = std::time::Instant::now();
        rt.block_on(backend_loop(
            frames,
            audio,
            true,
            true,
            None,
            cmd_rx,
            event_tx,
        ));
        let elapsed_ms = t0.elapsed().as_millis();
        assert!(
            elapsed_ms < 400,
            "backend_loop must exit quickly on channel close, took {elapsed_ms} ms"
        );
        rt.shutdown_timeout(Duration::from_millis(100));
    }
}
