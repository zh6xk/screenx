use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossbeam_channel::{Receiver, Sender};
use idevice::{
    IdeviceService, RsdService,
    provider::{IdeviceProvider, UsbmuxdProvider},
    rsd::RsdHandshake,
    services::{
        amfi::AmfiClient,
        core_device::{
            GENERAL_PASTEBOARD, PasteboardServiceClient,
            display_stream::{
                CallInfoBlob, DisplayServiceClient, HevcDepacketizer, ReportBlock, RtpPacket,
                SenderReport, build_frame_ack, build_keyframe_request, build_liveness, build_rctl,
                build_screen_audio_offer, build_start_audio_parameters,
                build_start_video_parameters, is_rtcp,
                negotiation::{NEGOTIATOR_MODE_COREDEVICE_SCREEN, SCREEN_HEVC_FLS},
            },
            hid::{KeyboardUsage, UniversalHidServiceClient},
        },
        core_device_proxy::CoreDeviceProxy,
        lockdown::LockdownClient,
        mobile_image_mounter::ImageMounter,
        screenshotr::ScreenshotService,
        springboardservices::{InterfaceOrientation, SpringBoardServicesClient},
        wda::WdaClient,
    },
    tcp::handle::AdapterHandle,
    usbmuxd::{Connection, UsbmuxdAddr, UsbmuxdConnection},
};
use tracing::{debug, info, warn};

use crate::audio::AudioPlayer;
use crate::state::{
    BackendEvent, ConnectionTransport, DiscoveredDevice, FrameStore, InputCommand, Rotation,
    SystemKey, VideoFrame,
};
use crate::video::HevcPipeDecoder;

const DDI_BASE_URL: &str = "https://raw.githubusercontent.com/doronz88/DeveloperDiskImage/main/PersonalizedImages/Xcode_iOS_DDI_Personalized";

/// Default Windows `usbmuxd` address (Apple Mobile Device Service).
fn default_usbmuxd_addr() -> UsbmuxdAddr {
    #[cfg(unix)]
    {
        UsbmuxdAddr::UnixSocket(UsbmuxdAddr::SOCKET_FILE.to_string())
    }
    #[cfg(not(unix))]
    {
        UsbmuxdAddr::TcpSocket(SocketAddr::new(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            UsbmuxdAddr::DEFAULT_PORT,
        ))
    }
}

struct DeviceBasicInfo {
    name: String,
    ios_version: String,
    major_ios: u32,
    unique_chip_id: Option<u64>,
}

/// Discover all iPhones and iPads currently connected via USB (`usbmuxd`).
/// Reuses cached metadata for already-seen UDIDs so `lockdownd` TLS handshakes are never
/// opened repeatedly on the iPhone every 2 seconds!
pub async fn discover_usb_devices_cached(
    cache: &mut std::collections::HashMap<String, DiscoveredDevice>,
) -> Vec<DiscoveredDevice> {
    let addr = default_usbmuxd_addr();
    let Ok(mut conn) = addr.connect(1).await else {
        cache.clear();
        return Vec::new();
    };
    let Ok(devices) = conn.get_devices().await else {
        return Vec::new();
    };

    let mut active_udids = std::collections::HashSet::new();
    let mut out = Vec::new();
    for dev in devices {
        if dev.connection_type != Connection::Usb {
            continue;
        }
        active_udids.insert(dev.udid.clone());
        if let Some(existing) = cache.get(&dev.udid) {
            out.push(existing.clone());
            continue;
        }

        let provider = UsbmuxdProvider {
            addr: addr.clone(),
            tag: 1,
            udid: dev.udid.clone(),
            device_id: dev.device_id,
            label: "ScreenX".to_string(),
        };

        let mut name = format!("iOS Device ({})", &dev.udid[..dev.udid.len().min(8)]);
        let mut model = "iPhone / iPad".to_string();
        let mut ios_version = "Unknown".to_string();
        let mut paired = false;

        if let Ok(mut lockdown) = LockdownClient::connect(&provider).await {
            if let Ok(pf) = conn.get_pair_record(&dev.udid).await {
                if lockdown.start_session(&pf).await.is_ok() {
                    paired = true;
                }
            }
            if let Ok(val) = lockdown.get_value(Some("DeviceName"), None).await {
                if let Some(s) = val.as_string() {
                    name = s.to_string();
                }
            }
            if let Ok(val) = lockdown.get_value(Some("ProductType"), None).await {
                if let Some(s) = val.as_string() {
                    model = friendly_model_name(s);
                }
            }
            if let Ok(val) = lockdown.get_value(Some("ProductVersion"), None).await {
                if let Some(s) = val.as_string() {
                    ios_version = s.to_string();
                }
            }
        }

        let major_ios: u32 = ios_version
            .split('.')
            .next()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);

        let entry = DiscoveredDevice {
            id: dev.udid.clone(),
            name,
            model,
            ios_version,
            transport: ConnectionTransport::Usb,
            paired,
            supports_control: major_ios >= 17 || paired,
        };
        cache.insert(dev.udid, entry.clone());
        out.push(entry);
    }
    cache.retain(|k, _| active_udids.contains(k));
    out
}

#[allow(dead_code)]
pub async fn discover_usb_devices() -> Vec<DiscoveredDevice> {
    let mut cache = std::collections::HashMap::new();
    discover_usb_devices_cached(&mut cache).await
}

/// Run an active USB mirroring + remote control session for a given device UDID.
///
/// Strategy:
/// - On iOS 17+: checks Developer Mode, auto-mounts Personalized Developer Disk Image (DDI)
///   if not mounted yet, opens a CoreDevice tunnel (`CoreDeviceProxy` -> `RsdHandshake`),
///   starts audio + video via `DisplayServiceClient::start_media_stream` for 60fps HEVC mirroring,
///   and attaches `UniversalHidServiceClient` + `PasteboardServiceClient`.
/// - On iOS <= 16: falls back to `ScreenshotService` (`com.apple.mobile.screenshotr`) + `WdaClient`.
pub async fn run_coredevice_with_provider(
    provider: &dyn IdeviceProvider,
    udid: &str,
    fallback_name: &str,
    bitrate_mbps: u32,
    enable_remote_control: bool,
    dock_identity: bool,
    frames: Arc<FrameStore>,
    audio: Arc<AudioPlayer>,
    input_rx: Receiver<InputCommand>,
    event_tx: Sender<BackendEvent>,
    stop_flag: Arc<AtomicBool>,
) -> Result<()> {
    let mut info = fetch_device_basic_info(provider, udid).await;
    if (info.name.is_empty() || info.name == udid) && !fallback_name.is_empty() {
        info.name = fallback_name.to_string();
    }
    let mode_label = if dock_identity {
        "USB Dock Connector"
    } else {
        "USB CoreDevice"
    };
    let _ = event_tx.send(BackendEvent::StatusMessage(format!(
        "Menyambungkan {} (iOS {}) via {}...",
        info.name, info.ios_version, mode_label
    )));

    try_coredevice_session(
        provider,
        &info,
        bitrate_mbps,
        enable_remote_control,
        dock_identity,
        frames,
        audio,
        input_rx,
        event_tx,
        stop_flag,
    )
    .await
    .map_err(|e| anyhow::anyhow!("{}", format_concise_usb_error(&e)))
}

pub async fn run_usb_session(
    udid: String,
    frames: Arc<FrameStore>,
    audio: Arc<AudioPlayer>,
    bitrate_mbps: u32,
    enable_remote_control: bool,
    input_rx: Receiver<InputCommand>,
    event_tx: Sender<BackendEvent>,
    stop_flag: Arc<AtomicBool>,
) {
    let addr = default_usbmuxd_addr();
    let mux_dev = match UsbmuxdConnection::default().await {
        Ok(mut c) => c.get_device(&udid).await.map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    };

    let dev = match mux_dev {
        Ok(d) => d,
        Err(usbmux_err) => {
            // If libusb-win32 (`libusb0.sys`) owns `iPhone (Composite Parent)`, Windows's
            // Apple `usbmuxd` cannot see the device — bridge directly over `EmbeddedUsbMuxDaemon`!
            if crate::usb_dock::is_dock_driver_available() {
                info!(
                    "Windows usbmuxd tidak melihat {udid} ({usbmux_err}); memakai EmbeddedUsbMuxDaemon langsung lewat libusb0..."
                );
                let frames_bg = Arc::clone(&frames);
                let audio_bg = Arc::clone(&audio);
                let ev_bg = event_tx.clone();
                let stop_bg = Arc::clone(&stop_flag);
                let res = tokio::task::spawn_blocking(move || {
                    crate::usb_dock::run_coredevice_over_libusb(
                        udid,
                        "iPhone".to_string(),
                        bitrate_mbps,
                        enable_remote_control,
                        false,
                        frames_bg,
                        audio_bg,
                        ev_bg,
                        input_rx,
                        stop_bg,
                    )
                })
                .await;
                if let Ok(Err(e)) = res {
                    if !stop_flag.load(Ordering::Relaxed) {
                        let _ = event_tx.send(BackendEvent::ErrorMessage(format!(
                            "USB CoreDevice: {e}"
                        )));
                    }
                }
                let _ = event_tx.send(BackendEvent::Disconnected);
                return;
            }
            let _ = event_tx.send(BackendEvent::ErrorMessage(format!(
                "Apple Mobile Device Service (usbmuxd) tidak menemukan {udid}: {usbmux_err}"
            )));
            let _ = event_tx.send(BackendEvent::Disconnected);
            return;
        }
    };

    let provider = UsbmuxdProvider {
        addr,
        tag: 2,
        udid: dev.udid.clone(),
        device_id: dev.device_id,
        label: "ScreenX".to_string(),
    };

    let info = fetch_device_basic_info(&provider, &udid).await;
    let _ = event_tx.send(BackendEvent::StatusMessage(format!(
        "Connecting to {} (iOS {}) over USB...",
        info.name, info.ios_version
    )));

    // Modern iOS 17+ path: CoreDevice + auto Personalized DDI + audio-then-video display stream
    if info.major_ios == 0 || info.major_ios >= 17 {
        match try_coredevice_session(
            &provider,
            &info,
            bitrate_mbps,
            enable_remote_control,
            false,
            Arc::clone(&frames),
            Arc::clone(&audio),
            input_rx.clone(),
            event_tx.clone(),
            Arc::clone(&stop_flag),
        )
        .await
        {
            Ok(()) => {
                let _ = event_tx.send(BackendEvent::Disconnected);
                return;
            }
            Err(e) => {
                warn!("CoreDevice USB mirroring failed: {e:#}");
                // On iOS 17+, do NOT mask the real error behind legacy screenshotr
                if info.major_ios >= 17 {
                    let clean_msg = format_concise_usb_error(&e);
                    let _ = event_tx.send(BackendEvent::ErrorMessage(format!(
                        "USB Mirroring (iOS {}): {clean_msg}",
                        info.ios_version
                    )));
                    let _ = event_tx.send(BackendEvent::Disconnected);
                    return;
                }
            }
        }
    }

    if stop_flag.load(Ordering::Relaxed) {
        let _ = event_tx.send(BackendEvent::Disconnected);
        return;
    }

    // Legacy iOS <= 16 fallback: USB Screenshotr + optional WDA control
    if let Err(e) = run_screenshotr_fallback(
        &provider,
        &info.name,
        frames,
        input_rx,
        event_tx.clone(),
        stop_flag,
    )
    .await
    {
        let _ = event_tx.send(BackendEvent::ErrorMessage(format!(
            "USB mirroring failed: {e}. Tip: Use Wi-Fi AirPlay from Control Center for older iOS devices."
        )));
    }
    let _ = event_tx.send(BackendEvent::Disconnected);
}

fn format_concise_usb_error(err: &anyhow::Error) -> String {
    let raw = format!("{err:#}");
    if let Some(desc) = extract_plist_string_value(&raw, "NSLocalizedDescription") {
        if raw.contains("code\": Integer(9021)") || desc.contains("iOS 27.0") {
            return format!("{desc} Gunakan Wi-Fi AirPlay untuk iOS/iPadOS di bawah 27.");
        }
        return desc;
    }
    if let Some(idx) = raw.find("Dictionary({") {
        let prefix = raw[..idx].trim().trim_end_matches(':').trim();
        if !prefix.is_empty() {
            return prefix.to_string();
        }
    }
    raw
}

fn extract_plist_string_value(raw: &str, key: &str) -> Option<String> {
    let marker = format!("\"{key}\": String(\"");
    let start = raw.find(&marker)? + marker.len();
    let rest = &raw[start..];
    let mut out = String::new();
    let mut escaped = false;
    for ch in rest.chars() {
        if escaped {
            out.push(ch);
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == '"' {
            return Some(out);
        } else {
            out.push(ch);
        }
    }
    None
}

async fn fetch_device_basic_info(provider: &dyn IdeviceProvider, udid: &str) -> DeviceBasicInfo {
    let mut name = udid.to_string();
    let mut ios_version = "Unknown".to_string();
    let mut unique_chip_id = None;

    if let Ok(mut lockdown) = LockdownClient::connect(provider).await {
        if let Ok(pf) = provider.get_pairing_file().await {
            let _ = lockdown.start_session(&pf).await;
        }
        if let Ok(val) = lockdown.get_value(Some("DeviceName"), None).await {
            if let Some(s) = val.as_string() {
                name = s.to_string();
            }
        }
        if let Ok(val) = lockdown.get_value(Some("ProductVersion"), None).await {
            if let Some(s) = val.as_string() {
                ios_version = s.to_string();
            }
        }
        if let Ok(val) = lockdown.get_value(Some("UniqueChipID"), None).await {
            unique_chip_id = val.as_unsigned_integer();
        }
    }

    let major_ios = ios_version
        .split('.')
        .next()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);

    DeviceBasicInfo {
        name,
        ios_version,
        major_ios,
        unique_chip_id,
    }
}

/// Ensures Personalized Developer Disk Image (DDI) files exist in `%LOCALAPPDATA%\ScreenX\ddi\`.
fn ensure_ddi_files(event_tx: &Sender<BackendEvent>) -> Result<(Vec<u8>, Vec<u8>, Vec<u8>)> {
    let base_dir = directories::BaseDirs::new()
        .map(|d| d.data_local_dir().join("ScreenX").join("ddi"))
        .unwrap_or_else(|| PathBuf::from("ddi"));
    std::fs::create_dir_all(&base_dir).context("Failed to create DDI cache directory")?;

    let files = [
        ("BuildManifest.plist", "BuildManifest.plist"),
        ("Image.dmg.trustcache", "Image.dmg.trustcache"),
        ("Image.dmg", "Image.dmg"),
    ];

    for (remote_name, local_name) in files {
        let dst = base_dir.join(local_name);
        let needs_download = match std::fs::metadata(&dst) {
            Ok(meta) => meta.len() < 100,
            Err(_) => true,
        };
        if needs_download {
            let _ = event_tx.send(BackendEvent::StatusMessage(format!(
                "Downloading Personalized DDI ({local_name})..."
            )));
            let url = format!("{DDI_BASE_URL}/{remote_name}");
            let tmp = base_dir.join(format!("{local_name}.part"));
            let mut cmd = Command::new("curl.exe");
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                cmd.creation_flags(CREATE_NO_WINDOW);
            }
            let status = cmd
                .args(["-fSL", "--retry", "2", "-o"])
                .arg(&tmp)
                .arg(&url)
                .status()
                .context("Failed to run curl.exe to download Personalized DDI")?;
            if !status.success() {
                let _ = std::fs::remove_file(&tmp);
                anyhow::bail!(
                    "Could not download {local_name} (check internet connection). You can also use Wi-Fi AirPlay without DDI."
                );
            }
            std::fs::rename(&tmp, &dst).context("Failed to save downloaded DDI file")?;
        }
    }

    let build_manifest =
        std::fs::read(base_dir.join("BuildManifest.plist")).context("Read BuildManifest.plist")?;
    let trust_cache = std::fs::read(base_dir.join("Image.dmg.trustcache"))
        .context("Read Image.dmg.trustcache")?;
    let image = std::fs::read(base_dir.join("Image.dmg")).context("Read Image.dmg")?;

    Ok((image, trust_cache, build_manifest))
}

async fn ensure_developer_mode_and_ddi(
    provider: &dyn IdeviceProvider,
    info: &DeviceBasicInfo,
    handle: &mut AdapterHandle,
    rsd: &mut RsdHandshake,
    event_tx: &Sender<BackendEvent>,
) -> Result<bool> {
    // 1. Check Developer Mode via AMFI
    if let Ok(mut amfi) = AmfiClient::connect(provider).await {
        if let Ok(enabled) = amfi.get_developer_mode_status().await {
            if !enabled {
                let _ = amfi.reveal_developer_mode_option_in_ui().await;
                anyhow::bail!(
                    "Developer Mode is OFF on your iPhone. Open Settings -> Privacy & Security -> Developer Mode, turn it ON, reboot your iPhone, then click Mirror again."
                );
            }
        }
    }

    // 2. Check if Personalized DDI is already mounted; if not, auto-mount via RSD + Apple TSS
    let mut mounter = match ImageMounter::connect_rsd(handle, rsd).await {
        Ok(m) => m,
        Err(e) => {
            debug!("RSD ImageMounter unavailable ({e}); continuing");
            return Ok(false);
        }
    };

    let already_mounted = mounter
        .copy_devices()
        .await
        .map(|list| !list.is_empty())
        .unwrap_or(false);

    if already_mounted {
        debug!("Developer Disk Image already mounted on device");
        return Ok(false);
    }

    let ecid = info.unique_chip_id.context(
        "Could not read device UniqueChipID (ECID). Unlock your iPhone and tap 'Trust This Computer'.",
    )?;

    let (image, trust_cache, build_manifest) = ensure_ddi_files(event_tx)?;

    let _ = event_tx.send(BackendEvent::StatusMessage(
        "Mounting Personalized Developer Disk Image to iPhone...".into(),
    ));

    mounter
        .mount_personalized_rsd(
            handle,
            rsd,
            image,
            trust_cache,
            &build_manifest,
            None,
            ecid,
        )
        .await
        .context("Failed to mount Personalized DDI (ensure iPhone is unlocked & online for Apple TSS signing)")?;

    info!("Personalized Developer Disk Image mounted successfully!");
    let _ = event_tx.send(BackendEvent::StatusMessage(
        "Developer Disk Image mounted! Starting 60fps stream...".into(),
    ));

    // Give iOS a brief moment to spin up DDI daemons (dtremotedisplayd / dtuhidd)
    tokio::time::sleep(Duration::from_millis(800)).await;
    Ok(true)
}

async fn open_coredevice_tunnel(
    provider: &dyn IdeviceProvider,
) -> Result<(AdapterHandle, RsdHandshake, String, String)> {
    let proxy = CoreDeviceProxy::connect(provider).await.context(
        "CoreDeviceProxy unavailable. Unlock your iPhone, tap 'Trust This Computer', and reconnect USB.",
    )?;

    let tunnel_info = proxy.tunnel_info().clone();
    let rsd_port = tunnel_info.server_rsd_port;
    let client_ip = tunnel_info.client_address.clone();
    let server_ip = tunnel_info.server_address.clone();

    let adapter = proxy
        .create_software_tunnel()
        .context("Failed to create CoreDevice software tunnel")?;
    let mut handle = AdapterHandle::new(adapter);

    let rsd_stream = handle
        .connect(rsd_port)
        .await
        .context("Failed to connect to RSD port over CoreDevice tunnel")?;
    let rsd = RsdHandshake::new(rsd_stream)
        .await
        .context("RSD handshake failed")?;

    Ok((handle, rsd, client_ip, server_ip))
}

#[allow(clippy::too_many_arguments)]
async fn try_coredevice_session(
    provider: &dyn IdeviceProvider,
    info: &DeviceBasicInfo,
    bitrate_mbps: u32,
    enable_remote_control: bool,
    dock_identity: bool,
    frames: Arc<FrameStore>,
    audio: Arc<AudioPlayer>,
    input_rx: Receiver<InputCommand>,
    event_tx: Sender<BackendEvent>,
    stop_flag: Arc<AtomicBool>,
) -> Result<()> {
    let (mut handle, mut rsd, mut client_ip, mut server_ip) =
        open_coredevice_tunnel(provider).await?;

    // Check Developer Mode and auto-mount Personalized DDI if needed
    let just_mounted =
        ensure_developer_mode_and_ddi(provider, info, &mut handle, &mut rsd, &event_tx).await?;

    // Only reopen the tunnel if we JUST mounted DDI (so remoted advertises the new DDI services).
    // When DDI is already mounted, reuse the existing RSD handshake directly!
    if just_mounted {
        drop(rsd);
        drop(handle);
        let (h2, r2, cip, sip) = open_coredevice_tunnel(provider).await?;
        handle = h2;
        rsd = r2;
        client_ip = cip;
        server_ip = sip;
    }

    // Connect DisplayServiceClient
    let mut display = DisplayServiceClient::<Box<dyn idevice::ReadWrite + 'static>>::connect_rsd(
        &mut handle,
        &mut rsd,
    )
    .await
    .context("com.apple.coredevice.displayservice unavailable (make sure Developer Mode is ON and iPhone is unlocked)")?;

    // Bind UDP sockets on the software tunnel for audio + video RTP
    let audio_udp = handle
        .bind_udp(0)
        .await
        .context("Failed to bind CoreDevice audio UDP socket")?;
    let audio_port = audio_udp.local_port();

    let video_udp = handle
        .bind_udp(0)
        .await
        .context("Failed to bind CoreDevice video UDP socket")?;
    let video_port = video_udp.local_port();

    const CLIENT_SUPPORTED_FEATURES: u64 = 140;

    let client_session_id = uuid::Uuid::new_v4();
    let call_info = if dock_identity {
        CallInfoBlob {
            call_id: 0,
            client_version: 1,
            device_type: "Mac17,7".into(),
            framework_version: "2205.3.1".into(),
            os_version: "25F71".into(),
            device_name: Some("Dock Connector".into()),
            audio_device_uid: Some("Valeria".into()),
        }
    } else {
        CallInfoBlob {
            call_id: 0,
            client_version: 1,
            device_type: "Mac17,7".into(),
            framework_version: "2205.3.1".into(),
            os_version: "25F71".into(),
            device_name: None,
            audio_device_uid: None,
        }
    };

    let clamped_mbps = bitrate_mbps.clamp(6, 60);
    let target_bps: u64 = (clamped_mbps as u64) * 1_000_000;
    let preferred_mode = if clamped_mbps <= 10 {
        NEGOTIATOR_MODE_COREDEVICE_SCREEN
    } else {
        NEGOTIATOR_MODE_COREDEVICE_SCREEN_HIGH_BITRATE
    };

    // 1. Start AUDIO stream FIRST with its own distinct call_id & sender_port 50000
    // (shares `client_session_id` with video so both run concurrently without colliding!)
    let audio_call_id = uuid::Uuid::new_v4().to_string().to_uppercase();
    let audio_offer = build_screen_audio_offer(&audio_call_id, &call_info)
        .context("Failed to build CoreDevice audio offer")?;
    let audio_params = build_start_audio_parameters(
        &client_ip,
        audio_port,
        &server_ip,
        50000,
        audio_offer,
        CLIENT_SUPPORTED_FEATURES,
        client_session_id,
    );
    match display.start_media_stream(audio_params).await {
        Ok(resp) => info!("CoreDevice system audio stream started ({client_session_id}): {resp:?}"),
        Err(e) => warn!("CoreDevice audio stream init warning: {e}"),
    }

    // 2. Start VIDEO stream:
    // - Mode 5 for Eco (<=10 Mbps, 0.3–6 Mbps)
    // - Mode 7 for High Bitrate (25 / 40 / 60 Mbps; iOS enforces TXMaxBitrate = target_bps cleanly),
    //   with automatic fallback to mode 5 if rejected.
    let our_ssrc: u32 = 0x1234_5678;
    let video_call_id = uuid::Uuid::new_v4().to_string().to_uppercase();
    let video_offer = build_high_bitrate_video_offer(
        &video_call_id,
        &call_info,
        our_ssrc,
        target_bps,
        preferred_mode,
    )
    .context("Failed to build CoreDevice video offer")?;
    let video_params = build_start_video_parameters(
        &client_ip,
        video_port,
        &server_ip,
        50001,
        video_offer,
        CLIENT_SUPPORTED_FEATURES,
        1,
        client_session_id,
    );

    let answer_plist = match display.start_media_stream(video_params).await {
        Ok(ans) => ans,
        Err(e) if preferred_mode != NEGOTIATOR_MODE_COREDEVICE_SCREEN => {
            warn!("CoreDevice mode 7 high-bitrate start failed ({e}); falling back to mode 5");
            let fallback_call_id = uuid::Uuid::new_v4().to_string().to_uppercase();
            let fallback_offer = build_high_bitrate_video_offer(
                &fallback_call_id,
                &call_info,
                our_ssrc,
                target_bps,
                NEGOTIATOR_MODE_COREDEVICE_SCREEN,
            )
            .context("Failed to build CoreDevice fallback video offer")?;
            let fallback_params = build_start_video_parameters(
                &client_ip,
                video_port,
                &server_ip,
                50001,
                fallback_offer,
                CLIENT_SUPPORTED_FEATURES,
                1,
                client_session_id,
            );
            display
                .start_media_stream(fallback_params)
                .await
                .context("Failed to start CoreDevice 60fps media stream")?
        }
        Err(e) => return Err(e).context("Failed to start CoreDevice 60fps media stream"),
    };

    if let Some(sc) = answer_plist
        .as_dictionary()
        .and_then(|d| d.get("connection"))
        .and_then(|v| v.as_dictionary())
        .and_then(|d| d.get("streamConfig"))
        .and_then(|v| v.as_dictionary())
    {
        let tx_min = sc.get("TXMinBitrate").and_then(|v| v.as_unsigned_integer()).unwrap_or(0);
        let tx_max = sc.get("TXMaxBitrate").and_then(|v| v.as_unsigned_integer()).unwrap_or(0);
        let cw = sc.get("CustomWidth").and_then(|v| v.as_unsigned_integer()).unwrap_or(0);
        let ch = sc.get("CustomHeight").and_then(|v| v.as_unsigned_integer()).unwrap_or(0);
        let fps = sc.get("Framerate").and_then(|v| v.as_unsigned_integer()).unwrap_or(0);
        info!(
            "CoreDevice video negotiated: {cw}x{ch} @ {fps}fps, TXBitrate={}..{} Mbps",
            tx_min / 1_000_000,
            tx_max / 1_000_000
        );
    }
    debug!("DisplayService video start_media_stream response: {answer_plist:?}");

    // Optional: connect Universal HID service for native mouse/keyboard/touch control.
    // Disabled by default so iOS doesn't attach a virtual HID pointer (which turns AssistiveTouch into a ring+dot cursor).
    let mut hid_client = if enable_remote_control {
        match UniversalHidServiceClient::<Box<dyn idevice::ReadWrite + 'static>>::connect_rsd(
            &mut handle,
            &mut rsd,
        )
        .await
        {
            Ok(c) => {
                info!("CoreDevice Universal HID connected!");
                Some(c)
            }
            Err(e) => {
                debug!("CoreDevice HID unavailable: {e}");
                None
            }
        }
    } else {
        info!("CoreDevice Universal HID skipped (View Only — keeps iOS AssistiveTouch normal)");
        None
    };

    // Optional: connect PasteboardServiceClient for native clipboard sync
    let mut pasteboard =
        PasteboardServiceClient::<Box<dyn idevice::ReadWrite + 'static>>::connect_rsd(
            &mut handle,
            &mut rsd,
        )
        .await
        .ok();

    let control_capable = hid_client.is_some();
    frames.set_control_status(
        control_capable,
        if dock_identity {
            "Dock Connector (View + Audio)"
        } else if control_capable {
            "CoreDevice HID"
        } else {
            "View Only"
        },
    );

    let _ = event_tx.send(BackendEvent::Connected {
        device_name: info.name.clone(),
        transport: ConnectionTransport::Usb,
        control_capable,
    });

    let transport_label = if dock_identity {
        "USB Dock Connector 60fps".to_string()
    } else {
        "USB CoreDevice Native".to_string()
    };
    let mut decoder = HevcPipeDecoder::spawn(Arc::clone(&frames), transport_label)
        .context("Install FFmpeg in PATH (`winget install Gyan.FFmpeg`) to decode iOS 17+ CoreDevice HEVC stream")?;

    // Spawn dedicated CoreDevice RTP audio receiver -> FFmpeg AAC-ELD/LPCM -> Windows WASAPI
    let audio_stop = Arc::clone(&stop_flag);
    let audio_frames = Arc::clone(&frames);
    let audio_player = Arc::clone(&audio);
    let audio_task = tokio::spawn(async move {
        run_coredevice_audio_loop(audio_udp, audio_player, audio_frames, audio_stop).await;
    });

    // Open ONE persistent SpringBoardServices connection (zero repeated TLS handshakes!)
    // to track native iOS UIInterfaceOrientation automatically (Portrait <-> Landscape PUBG).
    let orient_task = match SpringBoardServicesClient::connect(provider).await {
        Ok(mut sb) => {
            let orient_stop = Arc::clone(&stop_flag);
            let orient_frames = Arc::clone(&frames);
            Some(tokio::spawn(async move {
                let mut last_rot: Option<Rotation> = None;
                while !orient_stop.load(Ordering::Relaxed) {
                    let resp = tokio::time::timeout(
                        Duration::from_millis(600),
                        sb.get_interface_orientation(),
                    )
                    .await;
                    let Ok(Ok(orient)) = resp else {
                        break;
                    };
                    let mapped = match orient {
                        InterfaceOrientation::Portrait => Some(Rotation::Deg0),
                        InterfaceOrientation::PortraitUpsideDown => Some(Rotation::Deg180),
                        InterfaceOrientation::LandscapeRight => Some(Rotation::Deg270),
                        InterfaceOrientation::LandscapeLeft => Some(Rotation::Deg90),
                        InterfaceOrientation::Unknown => None,
                    };
                    if let Some(rot) = mapped {
                        if last_rot != Some(rot) {
                            last_rot = Some(rot);
                            info!("iOS Auto-Rotation detected: {:?} ({orient:?})", rot);
                            orient_frames.report_cvo_rotation(rot);
                            orient_frames.request_repaint();
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(350)).await;
                }
            }))
        }
        Err(e) => {
            debug!("SpringBoard orientation service unavailable (using visual auto-rotate): {e}");
            None
        }
    };

    let mut depacketizer = HevcDepacketizer::new();

    let our_ssrc: u32 = 0x1234_5678;
    let mut media_ssrc: u32 = 0;
    let mut peer_video_port: Option<u16> = None;
    let mut fir_seq: u8 = 1;
    let mut rtp_pkts: u64 = 0;
    let mut frames_seen: u16 = 0;
    let mut base_seq: Option<u16> = None;
    let mut highest_seq: u16 = 0;
    let mut last_lsr: u32 = 0;
    let stream_start = Instant::now();
    let mut last_rctl = Instant::now();
    let mut last_liveness = Instant::now();
    let mut last_keyframe_req = Instant::now() - Duration::from_secs(5);
    let mut last_status_update = Instant::now();

    let mut last_pos = (0.5f32, 0.5f32);
    let mut pointer_down = false;
    let mut frame_bytes_acc: usize = 0;

    while !stop_flag.load(Ordering::Relaxed) {
        let mut do_housekeeping = false;

        // Receive RTP/RTCP packet with a short timeout so we stay responsive to input & stop_flag
        match tokio::time::timeout(Duration::from_millis(8), video_udp.recv()).await {
            Ok(Ok(dg)) => {
                if peer_video_port.is_none() {
                    peer_video_port = Some(dg.source_port);
                    info!("CoreDevice video peer UDP port detected: {}", dg.source_port);
                }
                let pkt = dg.data;
                if pkt.len() < 12 {
                    continue;
                }
                if is_rtcp(&pkt) {
                    if let Some(sr) = SenderReport::parse_first(&pkt) {
                        media_ssrc = sr.ssrc;
                        last_lsr = sr.ntp_middle;
                    }
                    continue;
                }
                if let Some(rtp) = RtpPacket::parse(&pkt) {
                    rtp_pkts += 1;
                    frame_bytes_acc += rtp.payload.len();
                    if media_ssrc == 0 {
                        media_ssrc = rtp.ssrc;
                    }
                    if base_seq.is_none() {
                        base_seq = Some(rtp.sequence_number);
                        highest_seq = rtp.sequence_number;
                    } else if rtp.sequence_number.wrapping_sub(highest_seq) < 0x8000 {
                        highest_seq = rtp.sequence_number;
                    }

                    depacketizer.push(rtp.sequence_number, rtp.timestamp, rtp.payload);
                    if rtp.marker {
                        // ACK completed frame back to iPhone FIRST so iOS ProMotion 120Hz never stalls on USB backpressure!
                        if let Some(pport) = peer_video_port {
                            let ack = build_frame_ack(our_ssrc, rtp.timestamp);
                            let _ = video_udp.send_to(pport, ack).await;
                        }
                        let annex_b = depacketizer.take_output();
                        if !annex_b.is_empty() {
                            if let Err(e) = decoder.push_nal(annex_b) {
                                debug!("HEVC pipe write error: {e}");
                            }
                        }
                        frames.record_received_bytes(frame_bytes_acc);
                        frame_bytes_acc = 0;
                        frames_seen = frames_seen.wrapping_add(1);
                        do_housekeeping = true;
                    }
                }
            }
            Ok(Err(e)) => {
                warn!("CoreDevice UDP channel error: {e}");
                break;
            }
            Err(_) => {
                do_housekeeping = true;
            }
        }

        if !do_housekeeping {
            continue;
        }

        // Drain pending UI input commands (runs once per frame / idle tick instead of 5000x/sec)
        while let Ok(cmd) = input_rx.try_recv() {
            handle_coredevice_input(
                cmd,
                &mut hid_client,
                &mut pasteboard,
                &event_tx,
                &mut last_pos,
                &mut pointer_down,
            )
            .await;
        }

        // Send periodic RTCP feedback once we know the iPhone's video UDP source port
        if let Some(pport) = peer_video_port {
            let need_kf = !depacketizer.has_parameter_sets()
                && media_ssrc != 0
                && last_keyframe_req.elapsed() >= Duration::from_millis(1500);
            let need_live = last_liveness.elapsed() >= Duration::from_secs(1);

            if need_kf || need_live {
                let blocks = if media_ssrc != 0 {
                    vec![ReportBlock {
                        source_ssrc: media_ssrc,
                        highest_seq: highest_seq as u32,
                        lsr: last_lsr,
                        ..Default::default()
                    }]
                } else {
                    Vec::new()
                };

                if need_kf {
                    let kf = build_keyframe_request(our_ssrc, "screenx", media_ssrc, &blocks, fir_seq);
                    fir_seq = fir_seq.wrapping_add(1);
                    let _ = video_udp.send_to(pport, kf).await;
                    last_keyframe_req = Instant::now();
                }

                if need_live {
                    let live = build_liveness(our_ssrc, "screenx", &blocks);
                    let _ = video_udp.send_to(pport, live).await;
                    last_liveness = Instant::now();
                }
            }

            // Periodic RCTL (~50ms) so AVConference keeps the encoder rate/reference loop healthy
            if last_rctl.elapsed() >= Duration::from_millis(50) {
                let clock_ms = (stream_start.elapsed().as_millis() & 0xFFFF) as u16;
                let rel_seq = highest_seq.wrapping_sub(base_seq.unwrap_or(highest_seq));
                let rctl = build_rctl(our_ssrc, clock_ms, frames_seen, rel_seq);
                let _ = video_udp.send_to(pport, rctl).await;
                last_rctl = Instant::now();
            }
        }

        if frames.stats().frames_received == 0
            && last_status_update.elapsed() >= Duration::from_millis(500)
        {
            let _ = event_tx.send(BackendEvent::StatusMessage(format!(
                "Receiving stream ({rtp_pkts} RTP pkts, params={})...",
                depacketizer.has_parameter_sets()
            )));
            last_status_update = Instant::now();
        }
    }

    if let Some(ot) = orient_task {
        ot.abort();
    }
    audio_task.abort();
    audio.flush();
    let _ = display.stop_media_stream().await;
    Ok(())
}

/// Receives CoreDevice RTP audio packets from the iPhone over USB and plays them on Windows WASAPI.
/// Handles both uncompressed LPCM (PT 10/11) and AAC-ELD/AAC-LC (RFC 3640 via local FFmpeg RTP/SDP).
async fn run_coredevice_audio_loop(
    audio_udp: idevice::tcp::handle::UdpSocketHandle,
    audio: Arc<AudioPlayer>,
    frames: Arc<FrameStore>,
    stop_flag: Arc<AtomicBool>,
) {
    let mut peer_audio_port: Option<u16> = None;
    let mut last_liveness = Instant::now();
    let our_ssrc: u32 = 0x5678_1234;
    let mut rtp_forwarder: Option<(std::net::UdpSocket, u16, std::process::Child, PathBuf)> = None;

    while !stop_flag.load(Ordering::Relaxed) {
        if let Some(pport) = peer_audio_port {
            if last_liveness.elapsed() >= Duration::from_secs(1) {
                let live = build_liveness(our_ssrc, "screenx-audio", &[]);
                let _ = audio_udp.send_to(pport, live).await;
                last_liveness = Instant::now();
            }
        }

        match tokio::time::timeout(Duration::from_millis(20), audio_udp.recv()).await {
            Ok(Ok(dg)) => {
                if peer_audio_port.is_none() {
                    peer_audio_port = Some(dg.source_port);
                    info!("CoreDevice audio peer UDP port detected: {}", dg.source_port);
                }
                let pkt = dg.data;
                if pkt.len() < 12 || is_rtcp(&pkt) {
                    continue;
                }
                let Some(rtp) = RtpPacket::parse(&pkt) else {
                    continue;
                };

                // Uncompressed L16 stereo PCM (PT 10/11)
                if rtp.payload_type == 10 || rtp.payload_type == 11 {
                    if rtp.payload.len() >= 4 && rtp.payload.len() % 2 == 0 {
                        let mut pcm = Vec::with_capacity(rtp.payload.len() / 2);
                        for pair in rtp.payload.chunks_exact(2) {
                            pcm.push(i16::from_be_bytes([pair[0], pair[1]]));
                        }
                        audio.push_pcm_i16_stereo_at_rate(&pcm, 48_000);
                        frames.set_audio_active(true);
                    }
                    continue;
                }

                // Dynamic RTP audio: Apple CoreDevice sends 1 raw 48kHz Stereo 480-sample AAC-ELD
                // access unit per RTP packet (PT=101, no RFC 3640 AU-header on the wire).
                if rtp_forwarder.is_none() {
                    if let Some(fwd) = spawn_rtp_audio_decoder(
                        rtp.payload_type,
                        Arc::clone(&audio),
                        Arc::clone(&frames),
                        Arc::clone(&stop_flag),
                    ) {
                        info!(
                            "Started ultra-low-latency CoreDevice 48kHz Stereo AAC-ELD decoder (PT={}, WASAPI={} Hz)",
                            rtp.payload_type, audio.sample_rate
                        );
                        rtp_forwarder = Some(fwd);
                    }
                }

                if let Some((ref sock, port, _, _)) = rtp_forwarder {
                    let au = rtp.payload;
                    if !au.is_empty() && au.len() < 8192 {
                        // Build clean 12-byte RTP header + 4-byte RFC 3640 AU-header + raw AAC-ELD AU
                        let mut rfc3640_pkt = Vec::with_capacity(16 + au.len());
                        rfc3640_pkt.push(0x80); // V=2
                        rfc3640_pkt.push(rtp.payload_type | if rtp.marker { 0x80 } else { 0x00 });
                        rfc3640_pkt.extend_from_slice(&rtp.sequence_number.to_be_bytes());
                        rfc3640_pkt.extend_from_slice(&rtp.timestamp.to_be_bytes());
                        rfc3640_pkt.extend_from_slice(&rtp.ssrc.to_be_bytes());
                        // RFC 3640 AU-headers-length = 16 bits (0x0010), followed by 13-bit AU-size | 3-bit AU-index(0)
                        let au_header: u16 = ((au.len() as u16) << 3) & 0xFFF8;
                        rfc3640_pkt.extend_from_slice(&16u16.to_be_bytes());
                        rfc3640_pkt.extend_from_slice(&au_header.to_be_bytes());
                        rfc3640_pkt.extend_from_slice(au);
                        let _ = sock.send_to(&rfc3640_pkt, ("127.0.0.1", port));
                    }
                }
            }
            Ok(Err(_)) => break,
            Err(_) => {}
        }
    }

    if let Some((_, _, mut child, sdp_path)) = rtp_forwarder {
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_file(sdp_path);
    }
}

fn spawn_rtp_audio_decoder(
    payload_type: u8,
    audio: Arc<AudioPlayer>,
    frames: Arc<FrameStore>,
    stop_flag: Arc<AtomicBool>,
) -> Option<(std::net::UdpSocket, u16, std::process::Child, PathBuf)> {
    use std::io::Read;

    // Pick a free ephemeral localhost UDP port for FFmpeg's RTP listener
    let probe = std::net::UdpSocket::bind("127.0.0.1:0").ok()?;
    let rtp_port = probe.local_addr().ok()?.port();
    drop(probe);

    // Verified Apple CoreDevice system audio format:
    // AOT=39 (ER AAC-ELD), 48000 Hz (sfi=3), 2 channels (CPE), 480-sample frameLengthFlag=1 => ASC = F8E65000
    let sdp = format!(
        "v=0\r\n\
         o=- 0 0 IN IP4 127.0.0.1\r\n\
         s=ScreenX CoreDevice Audio\r\n\
         c=IN IP4 127.0.0.1\r\n\
         t=0 0\r\n\
         m=audio {rtp_port} RTP/AVP {payload_type}\r\n\
         a=rtpmap:{payload_type} mpeg4-generic/48000/2\r\n\
         a=fmtp:{payload_type} streamtype=5; profile-level-id=1; mode=AAC-hbr; sizelength=13; indexlength=3; indexdeltalength=3; config=F8E65000\r\n"
    );

    let sdp_path = std::env::temp_dir().join(format!("screenx_audio_{rtp_port}.sdp"));
    std::fs::write(&sdp_path, sdp).ok()?;

    let mut cmd = Command::new("ffmpeg");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    // Low-latency RTP demuxing with proper SDP probe headroom & 4-byte stereo alignment
    let mut child = cmd
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-threads",
            "1",
            "-fflags",
            "+nobuffer",
            "-flags",
            "+low_delay",
            "-max_delay",
            "0",
            "-reorder_queue_size",
            "16",
            "-listen_timeout",
            "86400",
            "-protocol_whitelist",
            "file,udp,rtp",
            "-probesize",
            "4096",
            "-analyzeduration",
            "0",
            "-avioflags",
            "direct",
            "-i",
        ])
        .arg(&sdp_path)
        .args([
            "-ac",
            "2",
            "-ar",
            "48000",
            "-flush_packets",
            "1",
            "-f",
            "s16le",
            "pipe:1",
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;

    let mut stdout = child.stdout.take()?;
    std::thread::Builder::new()
        .name("coredevice-audio-pcm".into())
        .spawn(move || {
            // Strict 4-byte (L i16 + R i16) remainder carry buffer so partial Win32 pipe reads
            // NEVER drop an odd byte (which would swap i16 endianness into white-noise crash!)
            // and NEVER abort on 1..=3 byte chunks.
            let mut raw_buf = [0u8; 4096];
            let mut carry = [0u8; 4];
            let mut carry_len = 0usize;

            while !stop_flag.load(Ordering::Relaxed) {
                match stdout.read(&mut raw_buf[carry_len..]) {
                    Ok(0) => break,
                    Ok(n) => {
                        raw_buf[..carry_len].copy_from_slice(&carry[..carry_len]);
                        let total = carry_len + n;
                        let aligned = total & !3;
                        carry_len = total - aligned;
                        carry[..carry_len].copy_from_slice(&raw_buf[aligned..total]);

                        if aligned >= 4 {
                            let mut pcm = Vec::with_capacity(aligned / 2);
                            for frame4 in raw_buf[..aligned].chunks_exact(4) {
                                pcm.push(i16::from_le_bytes([frame4[0], frame4[1]]));
                                pcm.push(i16::from_le_bytes([frame4[2], frame4[3]]));
                            }
                            audio.push_pcm_i16_stereo_at_rate(&pcm, 48_000);
                            frames.set_audio_active(true);
                        }
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        })
        .ok()?;

    let sender = std::net::UdpSocket::bind("127.0.0.1:0").ok()?;
    Some((sender, rtp_port, child, sdp_path))
}

async fn handle_coredevice_input<R: idevice::ReadWrite>(
    cmd: InputCommand,
    hid: &mut Option<UniversalHidServiceClient<R>>,
    pasteboard: &mut Option<PasteboardServiceClient<R>>,
    event_tx: &Sender<BackendEvent>,
    last_pos: &mut (f32, f32),
    pointer_down: &mut bool,
) {
    match cmd {
        InputCommand::SetDeviceClipboard(text) => {
            if let Some(pb) = pasteboard.as_mut() {
                if let Err(e) = pb.set_text(GENERAL_PASTEBOARD, &text).await {
                    let _ = event_tx.send(BackendEvent::ErrorMessage(format!(
                        "Clipboard push failed: {e}"
                    )));
                } else {
                    let _ = event_tx.send(BackendEvent::StatusMessage(
                        "Pasted text to iPhone clipboard".into(),
                    ));
                }
            }
        }
        InputCommand::PullDeviceClipboard => {
            if let Some(pb) = pasteboard.as_mut() {
                if let Ok(snap) = pb.get(GENERAL_PASTEBOARD).await {
                    if let Some(text) = snap.text() {
                        let _ = event_tx.send(BackendEvent::DeviceClipboardReceived(text));
                    }
                }
            }
        }
        InputCommand::PointerDown { x, y } => {
            *last_pos = (x, y);
            *pointer_down = true;
            if let Some(h) = hid.as_mut() {
                let tx = (x.clamp(0.0, 1.0) * 65535.0) as u16;
                let ty = (y.clamp(0.0, 1.0) * 65535.0) as u16;
                let _ = h.tap(tx, ty).await;
            }
        }
        InputCommand::PointerMove { x, y } => {
            if *pointer_down {
                if let Some(h) = hid.as_mut() {
                    let (sx, sy) = *last_pos;
                    if (x - sx).hypot(y - sy) > 0.03 {
                        let x1 = (sx.clamp(0.0, 1.0) * 65535.0) as u16;
                        let y1 = (sy.clamp(0.0, 1.0) * 65535.0) as u16;
                        let x2 = (x.clamp(0.0, 1.0) * 65535.0) as u16;
                        let y2 = (y.clamp(0.0, 1.0) * 65535.0) as u16;
                        let _ = h.drag(x1, y1, x2, y2, 6, 12).await;
                        *last_pos = (x, y);
                    }
                }
            }
        }
        InputCommand::PointerUp => {
            *pointer_down = false;
        }
        InputCommand::Scroll { dx, dy } => {
            if let Some(h) = hid.as_mut() {
                let sx = 0.5f32;
                let sy = 0.5f32;
                let ex = (sx + dx * 0.002).clamp(0.1, 0.9);
                let ey = (sy + dy * 0.002).clamp(0.1, 0.9);
                let _ = h
                    .drag(
                        (sx * 65535.0) as u16,
                        (sy * 65535.0) as u16,
                        (ex * 65535.0) as u16,
                        (ey * 65535.0) as u16,
                        8,
                        14,
                    )
                    .await;
            }
        }
        InputCommand::TypeText(text) | InputCommand::UnlockPin(text) => {
            if let Some(h) = hid.as_mut() {
                if let Ok(mut kb) = h.create_main_keyboard().await {
                    for ch in text.chars() {
                        if let Some((usage, shift)) = char_to_hid_usage(ch) {
                            if shift {
                                if let Ok(s) = KeyboardUsage::new(0xE1) {
                                    let _ = h.main_keyboard_key_down(&mut kb, s).await;
                                }
                            }
                            if let Ok(u) = KeyboardUsage::new(usage) {
                                let _ = h.main_keyboard_key_down(&mut kb, u).await;
                                tokio::time::sleep(Duration::from_millis(25)).await;
                                let _ = h.main_keyboard_key_up(&mut kb, u).await;
                            }
                            if shift {
                                if let Ok(s) = KeyboardUsage::new(0xE1) {
                                    let _ = h.main_keyboard_key_up(&mut kb, s).await;
                                }
                            }
                            tokio::time::sleep(Duration::from_millis(25)).await;
                        }
                    }
                    let _ = h.reset_main_keyboard(&mut kb).await;
                }
            }
        }
        InputCommand::KeyPress(key) => {
            if let Some(h) = hid.as_mut() {
                if let Some(usage) = system_key_to_hid(key) {
                    if let Ok(mut kb) = h.create_main_keyboard().await {
                        if let Ok(u) = KeyboardUsage::new(usage) {
                            let _ = h.main_keyboard_key_down(&mut kb, u).await;
                            tokio::time::sleep(Duration::from_millis(30)).await;
                            let _ = h.main_keyboard_key_up(&mut kb, u).await;
                        }
                    }
                }
            }
        }
        InputCommand::SetDockOptions { .. } => {}
    }
}

async fn run_screenshotr_fallback(
    provider: &UsbmuxdProvider,
    device_name: &str,
    frames: Arc<FrameStore>,
    input_rx: Receiver<InputCommand>,
    event_tx: Sender<BackendEvent>,
    stop_flag: Arc<AtomicBool>,
) -> Result<()> {
    let mut svc = ScreenshotService::connect(provider)
        .await
        .context("com.apple.mobile.screenshotr unavailable (Developer Disk Image may be required)")?;

    // Check if WebDriverAgent is running on the device for interactive control
    let mut wda = WdaClient::new(provider);
    let wda_ready = wda.status().await.is_ok() && wda.start_session(None).await.is_ok();

    frames.set_control_status(
        wda_ready,
        if wda_ready {
            "WebDriverAgent"
        } else {
            "View Only"
        },
    );

    let _ = event_tx.send(BackendEvent::Connected {
        device_name: device_name.to_string(),
        transport: ConnectionTransport::Usb,
        control_capable: wda_ready,
    });

    let mut seq = 0u64;
    while !stop_flag.load(Ordering::Relaxed) {
        while let Ok(cmd) = input_rx.try_recv() {
            if wda_ready {
                handle_wda_input(cmd, &wda).await;
            }
        }

        match svc.take_screenshot().await {
            Ok(bytes) => {
                if let Ok(img) = image::load_from_memory(&bytes) {
                    let rgba = img.to_rgba8();
                    let (w, h) = rgba.dimensions();
                    seq += 1;
                    frames.push_frame(
                        VideoFrame::from_rgba(w as usize, h as usize, &rgba.into_raw(), seq),
                        "PNG/TIFF",
                        "USB Screenshotr",
                    );
                }
            }
            Err(e) => {
                warn!("Screenshotr error: {e}");
                break;
            }
        }
    }
    Ok(())
}

async fn handle_wda_input(cmd: InputCommand, wda: &WdaClient<'_>) {
    match cmd {
        InputCommand::TypeText(text) | InputCommand::UnlockPin(text) => {
            let _ = wda.send_keys(&text, None).await;
        }
        InputCommand::KeyPress(SystemKey::Home) => {
            let _ = wda.press_button("home", None).await;
        }
        _ => {}
    }
}

fn char_to_hid_usage(c: char) -> Option<(u16, bool)> {
    match c {
        'a'..='z' => Some((0x04 + (c as u16 - 'a' as u16), false)),
        'A'..='Z' => Some((0x04 + (c as u16 - 'A' as u16), true)),
        '1'..='9' => Some((0x1E + (c as u16 - '1' as u16), false)),
        '0' => Some((0x27, false)),
        '\n' | '\r' => Some((0x28, false)),
        '\t' => Some((0x2B, false)),
        ' ' => Some((0x2C, false)),
        '-' => Some((0x2D, false)),
        '=' => Some((0x2E, false)),
        '.' => Some((0x37, false)),
        ',' => Some((0x36, false)),
        '/' => Some((0x38, false)),
        '!' => Some((0x1E, true)),
        '@' => Some((0x1F, true)),
        '#' => Some((0x20, true)),
        '$' => Some((0x21, true)),
        '%' => Some((0x22, true)),
        '^' => Some((0x23, true)),
        '&' => Some((0x24, true)),
        '*' => Some((0x25, true)),
        '(' => Some((0x26, true)),
        ')' => Some((0x27, true)),
        _ => None,
    }
}

fn system_key_to_hid(key: SystemKey) -> Option<u16> {
    match key {
        SystemKey::Enter => Some(0x28),
        SystemKey::Escape => Some(0x29),
        SystemKey::Backspace => Some(0x2A),
        SystemKey::Tab => Some(0x2B),
        SystemKey::ArrowRight => Some(0x4F),
        SystemKey::ArrowLeft => Some(0x50),
        SystemKey::ArrowDown => Some(0x51),
        SystemKey::ArrowUp => Some(0x52),
        _ => None,
    }
}

fn friendly_model_name(product_type: &str) -> String {
    if product_type.starts_with("iPhone17") {
        "iPhone 16 Series".into()
    } else if product_type.starts_with("iPhone16") {
        "iPhone 15 Pro Series".into()
    } else if product_type.starts_with("iPhone15") {
        "iPhone 14 Pro / 15 Series".into()
    } else if product_type.starts_with("iPhone14") {
        "iPhone 13 / 14 Series".into()
    } else if product_type.starts_with("iPad") {
        format!("iPad ({product_type})")
    } else {
        product_type.to_string()
    }
}

// ============================================================================
// High-Bitrate CoreDevice Media Negotiation Offer Builder
// Replaces idevice's default 6 Mbps Wi-Fi tier (`0x20000 -> 6_000_000`) with
// `target_bps` (e.g. 100_000_000 = 100 Mbps) across every network tier!
// ============================================================================

#[derive(Default)]
struct PbEncoder {
    buf: Vec<u8>,
}

impl PbEncoder {
    fn write_varint(&mut self, mut v: u64) {
        loop {
            let mut b = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            self.buf.push(b);
            if v == 0 {
                break;
            }
        }
    }

    fn uint_field(&mut self, field: u32, v: u64) {
        self.write_varint(((field << 3) | 0) as u64);
        self.write_varint(v);
    }

    fn bytes_field(&mut self, field: u32, v: &[u8]) {
        self.write_varint(((field << 3) | 2) as u64);
        self.write_varint(v.len() as u64);
        self.buf.extend_from_slice(v);
    }

    fn string_field(&mut self, field: u32, v: &str) {
        self.bytes_field(field, v.as_bytes());
    }

    fn message_field(&mut self, field: u32, f: impl FnOnce(&mut PbEncoder)) {
        let mut sub = PbEncoder::default();
        f(&mut sub);
        self.bytes_field(field, &sub.buf);
    }
}

fn current_ntp_timestamp() -> u64 {
    const UNIX_TO_NTP: u64 = 2_208_988_800;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs() + UNIX_TO_NTP;
    let frac = ((now.subsec_nanos() as u64) << 32) / 1_000_000_000;
    (secs << 32) | frac
}

fn write_high_bitrate_tail(e: &mut PbEncoder, ntp_time: u64, target_bps: u64) {
    fn param(e: &mut PbEncoder, id: u64, value: u64, flags: Option<u64>) {
        e.message_field(9, |m| {
            m.uint_field(1, id);
            m.uint_field(2, value);
            if let Some(f) = flags {
                m.uint_field(3, f);
            }
        });
    }
    // `id = 4` (Wi-Fi / AccessNetworkType=1) and `id = 16` (LTE) take kilobits per second (kbps)!
    // Previously `id = 4` was hardcoded to `6500` (6.5 Mbps -> ~5.1 Mbps average).
    let target_kbps = (target_bps / 1000).max(2_000);
    e.string_field(6, "Viceroy 1.7.0");
    e.uint_field(8, 0);
    param(e, 0, target_bps, Some(0x18000));
    param(e, 4074, 0, Some(0x4000));
    param(e, 0, target_bps, Some(0x40000));
    param(e, 0, target_bps, Some(0x3000));
    param(e, 16, target_kbps, None);
    param(e, 0, target_bps, Some(0x20000));
    param(e, 4, target_kbps, None);
    param(e, 0, target_bps, Some(0x100000));
    param(e, 1, 299, None);
    param(e, 0, target_bps, Some(0x80000));
    e.uint_field(13, ntp_time);
    e.uint_field(14, 2);
    e.uint_field(16, 0);
    e.uint_field(18, 1);
}

fn wrap_offer_plist(
    call_id: &str,
    call_info: &CallInfoBlob,
    media_blob_raw: &[u8],
    negotiator_mode: i64,
) -> Result<Vec<u8>> {
    use std::io::Write;
    let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    z.write_all(media_blob_raw)?;
    let media_blob = z.finish()?;

    let mut dict = plist::Dictionary::new();
    dict.insert(
        "avcMediaStreamOptionCallID".into(),
        plist::Value::String(call_id.into()),
    );
    dict.insert(
        "avcMediaStreamNegotiatorMediaBlob".into(),
        plist::Value::Data(media_blob),
    );
    dict.insert(
        "avcMediaStreamNegotiatorMode".into(),
        plist::Value::Integer(negotiator_mode.into()),
    );
    dict.insert(
        "avcMediaStreamOptionRemoteEndpointInfo".into(),
        plist::Value::Data(call_info.encode()),
    );

    let mut out = Vec::new();
    plist::to_writer_binary(&mut out, &plist::Value::Dictionary(dict))?;
    Ok(out)
}

/// Apple AVCMediaStreamNegotiator mode 7 selects the high-bitrate wired/screen HEVC profile
/// (`TXMinBitrate = 20 Mbps`, `TXMaxBitrate = 60 Mbps`, pixel-exact native Retina resolution),
/// whereas `NEGOTIATOR_MODE_COREDEVICE_SCREEN` (5) caps `TXMaxBitrate` at 6 Mbps.
const NEGOTIATOR_MODE_COREDEVICE_SCREEN_HIGH_BITRATE: i64 = 7;

fn build_high_bitrate_video_offer(
    call_id: &str,
    call_info: &CallInfoBlob,
    ssrc: u32,
    target_bps: u64,
    negotiator_mode: i64,
) -> Result<Vec<u8>> {
    fn format_desc(e: &mut PbEncoder, variant: u64) {
        e.message_field(2, |m| {
            m.uint_field(1, 1);
            m.uint_field(2, variant);
            m.uint_field(3, 0xc3c3);
            m.uint_field(4, 0);
        });
    }

    let mut e = PbEncoder::default();
    e.uint_field(1, 1);
    e.uint_field(2, 1);
    e.message_field(5, |m| {
        m.uint_field(1, ssrc as u64);
        m.uint_field(2, 0);
        // H.264 fallback descriptor
        m.message_field(3, |c| {
            c.uint_field(1, 123);
            format_desc(c, 1);
            format_desc(c, 2);
            format_desc(c, 1);
            format_desc(c, 2);
            c.string_field(3, "FLS;SW:1;");
            c.uint_field(4, 1);
        });
        // HEVC primary descriptor
        m.message_field(3, |c| {
            c.uint_field(1, 100);
            format_desc(c, 1);
            format_desc(c, 2);
            c.string_field(3, SCREEN_HEVC_FLS);
            c.uint_field(4, 14);
        });
        m.uint_field(7, 1);
        m.uint_field(8, 63);
        m.uint_field(12, 1);
    });
    write_high_bitrate_tail(&mut e, current_ntp_timestamp(), target_bps);
    wrap_offer_plist(call_id, call_info, &e.buf, negotiator_mode)
}

#[allow(dead_code)]
fn build_high_bitrate_audio_offer(
    call_id: &str,
    call_info: &CallInfoBlob,
    _target_bps: u64,
) -> Result<Vec<u8>> {
    Ok(build_screen_audio_offer(call_id, call_info)?)
}

#[cfg(test)]
mod bitrate_probe {
    use super::*;

    #[tokio::test]
    #[ignore]
    async fn inspect_stream_config_and_bitrate() {
        let devs = discover_usb_devices().await;
        let Some(dev) = devs.first() else {
            println!("No USB device attached");
            return;
        };
        let mut conn = UsbmuxdConnection::default().await.unwrap();
        let udev = conn.get_device(&dev.id).await.unwrap();
        let provider = UsbmuxdProvider {
            addr: default_usbmuxd_addr(),
            tag: 101,
            udid: udev.udid.clone(),
            device_id: udev.device_id,
            label: "ScreenX-BitrateProbe".into(),
        };
        let (mut handle, mut rsd, client_ip, server_ip) =
            open_coredevice_tunnel(&provider).await.unwrap();
        let mut display =
            DisplayServiceClient::<Box<dyn idevice::ReadWrite + 'static>>::connect_rsd(
                &mut handle,
                &mut rsd,
            )
            .await
            .unwrap();

        let audio_udp = handle.bind_udp(0).await.unwrap();
        let video_udp = handle.bind_udp(0).await.unwrap();

        let call_info = CallInfoBlob {
            call_id: 0,
            client_version: 1,
            device_type: "Mac17,7".into(),
            framework_version: "2205.3.1".into(),
            os_version: "25F71".into(),
            device_name: None,
            audio_device_uid: None,
        };
        let session_id = uuid::Uuid::new_v4();
        let audio_call_id = uuid::Uuid::new_v4().to_string().to_uppercase();
        let audio_offer =
            build_high_bitrate_audio_offer(&audio_call_id, &call_info, 150_000_000).unwrap();
        let audio_params = build_start_audio_parameters(
            &client_ip,
            audio_udp.local_port(),
            &server_ip,
            50000,
            audio_offer,
            140,
            session_id,
        );
        let _ = display.start_media_stream(audio_params).await.unwrap();

        let video_call_id = uuid::Uuid::new_v4().to_string().to_uppercase();
        let offer7 = build_high_bitrate_video_offer(
            &video_call_id,
            &call_info,
            0x12345678,
            100_000_000,
            NEGOTIATOR_MODE_COREDEVICE_SCREEN_HIGH_BITRATE,
        )
        .unwrap();
        let params7 = build_start_video_parameters(
            &client_ip,
            video_udp.local_port(),
            &server_ip,
            50001,
            offer7,
            140,
            1,
            session_id,
        );
        let ans7 = display.start_media_stream(params7).await.unwrap();
        let sc7 = ans7
            .as_dictionary()
            .and_then(|d| d.get("connection"))
            .and_then(|v| v.as_dictionary())
            .and_then(|d| d.get("streamConfig"));
        println!("=== MODE 7 streamConfig ===\n{sc7:#?}");

        // Receive 2.5s of RTP packets to verify real video streaming & live bitrate!
        let start = Instant::now();
        let mut total_bytes = 0usize;
        let mut total_pkts = 0u64;
        let mut total_frames = 0u64;
        let mut peer_port: Option<u16> = None;
        let mut media_ssrc = 0u32;
        let mut highest_seq = 0u16;
        let mut base_seq: Option<u16> = None;
        let mut last_lsr = 0u32;
        let mut last_rctl = Instant::now();
        let mut last_kf = Instant::now() - Duration::from_secs(5);
        let mut depkt = HevcDepacketizer::new();

        while start.elapsed() < Duration::from_millis(2500) {
            if let Some(pp) = peer_port {
                let blocks = if media_ssrc != 0 {
                    vec![ReportBlock {
                        source_ssrc: media_ssrc,
                        highest_seq: highest_seq as u32,
                        lsr: last_lsr,
                        ..Default::default()
                    }]
                } else {
                    Vec::new()
                };
                if !depkt.has_parameter_sets() && media_ssrc != 0 && last_kf.elapsed() >= Duration::from_millis(500) {
                    let kf = build_keyframe_request(0x12345678, "screenx", media_ssrc, &blocks, 1);
                    let _ = video_udp.send_to(pp, kf).await;
                    last_kf = Instant::now();
                }
                if last_rctl.elapsed() >= Duration::from_millis(50) {
                    let clock_ms = (start.elapsed().as_millis() & 0xFFFF) as u16;
                    let rel_seq = highest_seq.wrapping_sub(base_seq.unwrap_or(highest_seq));
                    let rctl = build_rctl(0x12345678, clock_ms, total_frames as u16, rel_seq);
                    let _ = video_udp.send_to(pp, rctl).await;
                    last_rctl = Instant::now();
                }
            }
            if let Ok(Ok(dg)) = tokio::time::timeout(Duration::from_millis(10), video_udp.recv()).await {
                if peer_port.is_none() {
                    peer_port = Some(dg.source_port);
                }
                let pkt = dg.data;
                if pkt.len() < 12 {
                    continue;
                }
                if is_rtcp(&pkt) {
                    if let Some(sr) = SenderReport::parse_first(&pkt) {
                        media_ssrc = sr.ssrc;
                        last_lsr = sr.ntp_middle;
                    }
                    continue;
                }
                if let Some(rtp) = RtpPacket::parse(&pkt) {
                    total_pkts += 1;
                    total_bytes += rtp.payload.len();
                    if media_ssrc == 0 {
                        media_ssrc = rtp.ssrc;
                    }
                    if base_seq.is_none() {
                        base_seq = Some(rtp.sequence_number);
                        highest_seq = rtp.sequence_number;
                    } else if rtp.sequence_number.wrapping_sub(highest_seq) < 0x8000 {
                        highest_seq = rtp.sequence_number;
                    }
                    depkt.push(rtp.sequence_number, rtp.timestamp, rtp.payload);
                    if rtp.marker {
                        let _ = depkt.take_output();
                        total_frames += 1;
                        if let Some(pp) = peer_port {
                            let ack = build_frame_ack(0x12345678, rtp.timestamp);
                            let _ = video_udp.send_to(pp, ack).await;
                        }
                    }
                }
            }
        }
        let secs = start.elapsed().as_secs_f64();
        let mbps = (total_bytes as f64 * 8.0) / (secs * 1_000_000.0);
        println!(
            "=== MODE 7 LIVE RESULT ({secs:.2}s) === pkts={total_pkts}, frames={total_frames}, has_params={}, avg={mbps:.2} Mbps",
            depkt.has_parameter_sets()
        );
        let _ = display.stop_media_stream().await;
    }

    #[tokio::test]
    #[ignore]
    async fn benchmark_decode_latency() {
        let devs = discover_usb_devices().await;
        let Some(dev) = devs.first() else {
            println!("No USB device attached");
            return;
        };
        let mut conn = UsbmuxdConnection::default().await.unwrap();
        let udev = conn.get_device(&dev.id).await.unwrap();
        let provider = UsbmuxdProvider {
            addr: default_usbmuxd_addr(),
            tag: 102,
            udid: udev.udid.clone(),
            device_id: udev.device_id,
            label: "ScreenX-LatencyBench".into(),
        };
        let (mut handle, mut rsd, client_ip, server_ip) =
            open_coredevice_tunnel(&provider).await.unwrap();
        let mut display =
            DisplayServiceClient::<Box<dyn idevice::ReadWrite + 'static>>::connect_rsd(
                &mut handle,
                &mut rsd,
            )
            .await
            .unwrap();

        let video_udp = handle.bind_udp(0).await.unwrap();
        let call_info = CallInfoBlob {
            call_id: 0,
            client_version: 1,
            device_type: "Mac17,7".into(),
            framework_version: "2205.3.1".into(),
            os_version: "25F71".into(),
            device_name: None,
            audio_device_uid: None,
        };
        let session_id = uuid::Uuid::new_v4();
        let video_call_id = uuid::Uuid::new_v4().to_string().to_uppercase();
        let offer = build_high_bitrate_video_offer(
            &video_call_id,
            &call_info,
            0x12345678,
            100_000_000,
            NEGOTIATOR_MODE_COREDEVICE_SCREEN_HIGH_BITRATE,
        )
        .unwrap();
        let params = build_start_video_parameters(
            &client_ip,
            video_udp.local_port(),
            &server_ip,
            50001,
            offer,
            140,
            1,
            session_id,
        );
        let _ = display.start_media_stream(params).await.unwrap();

        // Capture 120 real HEVC Annex-B frames from iPhone
        let mut captured: Vec<Vec<u8>> = Vec::new();
        let mut depkt = HevcDepacketizer::new();
        let mut peer_port = None;
        let mut media_ssrc = 0u32;
        let mut highest_seq = 0u16;
        let mut base_seq = None;
        let mut last_lsr = 0u32;
        let mut last_rctl = Instant::now();
        let mut last_kf = Instant::now() - Duration::from_secs(5);
        let start = Instant::now();

        while captured.len() < 35 && start.elapsed() < Duration::from_secs(4) {
            if let Some(pp) = peer_port {
                let blocks = if media_ssrc != 0 {
                    vec![ReportBlock {
                        source_ssrc: media_ssrc,
                        highest_seq: highest_seq as u32,
                        lsr: last_lsr,
                        ..Default::default()
                    }]
                } else {
                    Vec::new()
                };
                if !depkt.has_parameter_sets() && media_ssrc != 0 && last_kf.elapsed() >= Duration::from_millis(400) {
                    let kf = build_keyframe_request(0x12345678, "screenx", media_ssrc, &blocks, 1);
                    let _ = video_udp.send_to(pp, kf).await;
                    last_kf = Instant::now();
                }
                if last_rctl.elapsed() >= Duration::from_millis(50) {
                    let clock_ms = (start.elapsed().as_millis() & 0xFFFF) as u16;
                    let rel_seq = highest_seq.wrapping_sub(base_seq.unwrap_or(highest_seq));
                    let rctl = build_rctl(0x12345678, clock_ms, captured.len() as u16, rel_seq);
                    let _ = video_udp.send_to(pp, rctl).await;
                    last_rctl = Instant::now();
                }
            }
            if let Ok(Ok(dg)) = tokio::time::timeout(Duration::from_millis(10), video_udp.recv()).await {
                if peer_port.is_none() {
                    peer_port = Some(dg.source_port);
                }
                let pkt = dg.data;
                if pkt.len() < 12 {
                    continue;
                }
                if is_rtcp(&pkt) {
                    if let Some(sr) = SenderReport::parse_first(&pkt) {
                        media_ssrc = sr.ssrc;
                        last_lsr = sr.ntp_middle;
                    }
                    continue;
                }
                if let Some(rtp) = RtpPacket::parse(&pkt) {
                    if media_ssrc == 0 {
                        media_ssrc = rtp.ssrc;
                    }
                    if base_seq.is_none() {
                        base_seq = Some(rtp.sequence_number);
                        highest_seq = rtp.sequence_number;
                    } else if rtp.sequence_number.wrapping_sub(highest_seq) < 0x8000 {
                        highest_seq = rtp.sequence_number;
                    }
                    depkt.push(rtp.sequence_number, rtp.timestamp, rtp.payload);
                    if rtp.marker {
                        let nal = depkt.take_output();
                        if !nal.is_empty() {
                            captured.push(nal);
                        }
                        if let Some(pp) = peer_port {
                            let ack = build_frame_ack(0x12345678, rtp.timestamp);
                            let _ = video_udp.send_to(pp, ack).await;
                        }
                    }
                }
            }
        }
        let _ = display.stop_media_stream().await;
        println!("Captured {} real HEVC frames from iPhone", captured.len());

        // Measure true synchronous single-frame decode+pipe latency (push frame N -> wait for frame N)
        let modes: &[(&str, &[&str])] = &[
            (
                "D3D11VA (-threads 1, fast_bilinear)",
                &[
                    "-hide_banner", "-loglevel", "error", "-fflags", "+nobuffer",
                    "-hwaccel", "d3d11va", "-threads", "1", "-flags", "+low_delay",
                    "-probesize", "4096", "-analyzeduration", "0", "-avioflags", "direct",
                    "-f", "hevc", "-i", "pipe:0", "-sws_flags", "fast_bilinear",
                    "-pix_fmt", "rgba", "-fps_mode", "passthrough", "-flush_packets", "1",
                    "-f", "image2pipe", "-vcodec", "pam", "pipe:1",
                ],
            ),
            (
                "CUDA (-threads 1, fast_bilinear)",
                &[
                    "-hide_banner", "-loglevel", "error", "-fflags", "+nobuffer",
                    "-hwaccel", "cuda", "-threads", "1", "-flags", "+low_delay",
                    "-probesize", "4096", "-analyzeduration", "0", "-avioflags", "direct",
                    "-f", "hevc", "-i", "pipe:0", "-sws_flags", "fast_bilinear",
                    "-pix_fmt", "rgba", "-fps_mode", "passthrough", "-flush_packets", "1",
                    "-f", "image2pipe", "-vcodec", "pam", "pipe:1",
                ],
            ),
            (
                "CPU 8-slice (fast_bilinear)",
                &[
                    "-hide_banner", "-loglevel", "error", "-fflags", "+nobuffer",
                    "-threads", "8", "-thread_type", "slice", "-flags", "+low_delay",
                    "-flags2", "+fast", "-probesize", "4096", "-analyzeduration", "0",
                    "-avioflags", "direct", "-f", "hevc", "-i", "pipe:0",
                    "-sws_flags", "fast_bilinear", "-pix_fmt", "rgba",
                    "-fps_mode", "passthrough", "-flush_packets", "1",
                    "-f", "image2pipe", "-vcodec", "pam", "pipe:1",
                ],
            ),
            (
                "D3D11VA (-threads 1, neighbor, raw yuv420p size check)",
                &[
                    "-hide_banner", "-loglevel", "error", "-fflags", "+nobuffer",
                    "-hwaccel", "d3d11va", "-threads", "1", "-flags", "+low_delay",
                    "-probesize", "4096", "-analyzeduration", "0", "-avioflags", "direct",
                    "-f", "hevc", "-i", "pipe:0", "-sws_flags", "neighbor",
                    "-pix_fmt", "rgba", "-fps_mode", "passthrough", "-flush_packets", "1",
                    "-f", "image2pipe", "-vcodec", "pam", "pipe:1",
                ],
            ),
        ];

        for (name, args) in modes {
            let frames_store = FrameStore::new();
            let (done_tx, done_rx) = crossbeam_channel::unbounded::<Instant>();
            frames_store.set_repaint_callback(move || {
                let _ = done_tx.send(Instant::now());
            });
            let mut dec =
                HevcPipeDecoder::spawn_with_args(Arc::clone(&frames_store), "Bench".into(), args)
                    .unwrap();
            let mut latencies_ms = Vec::new();
            for (idx, nal) in captured.iter().enumerate() {
                let sent = Instant::now();
                dec.push_nal(nal.clone()).unwrap();
                if let Ok(recv) = done_rx.recv_timeout(Duration::from_millis(500)) {
                    if idx >= 5 {
                        latencies_ms
                            .push(recv.saturating_duration_since(sent).as_secs_f64() * 1000.0);
                    }
                }
                while done_rx.try_recv().is_ok() {}
            }
            let avg = latencies_ms.iter().sum::<f64>() / latencies_ms.len().max(1) as f64;
            let min = latencies_ms.iter().cloned().fold(f64::INFINITY, f64::min);
            let max = latencies_ms.iter().cloned().fold(0.0, f64::max);
            println!(
                "{name} => decoded={}, avg={avg:.2}ms (min={min:.2}ms, max={max:.2}ms)",
                frames_store.stats().frames_received
            );
        }
    }

    #[tokio::test]
    #[ignore]
    async fn probe_bitrate_presets() {
        let devs = discover_usb_devices().await;
        let Some(dev) = devs.first() else {
            println!("No USB device attached");
            return;
        };
        let mut conn = UsbmuxdConnection::default().await.unwrap();
        let udev = conn.get_device(&dev.id).await.unwrap();
        let provider = UsbmuxdProvider {
            addr: default_usbmuxd_addr(),
            tag: 103,
            udid: udev.udid.clone(),
            device_id: udev.device_id,
            label: "ScreenX-BitratePresets".into(),
        };
        let (mut handle, mut rsd, client_ip, server_ip) =
            open_coredevice_tunnel(&provider).await.unwrap();
        let mut display =
            DisplayServiceClient::<Box<dyn idevice::ReadWrite + 'static>>::connect_rsd(
                &mut handle,
                &mut rsd,
            )
            .await
            .unwrap();

        let video_udp = handle.bind_udp(0).await.unwrap();
        let call_info = CallInfoBlob {
            call_id: 0,
            client_version: 1,
            device_type: "Mac17,7".into(),
            framework_version: "2205.3.1".into(),
            os_version: "25F71".into(),
            device_name: None,
            audio_device_uid: None,
        };
        let session_id = uuid::Uuid::new_v4();

        for mode in [7i64, 2, 5] {
            for mbps in [6u64, 15, 25, 40, 60] {
                let call_id = uuid::Uuid::new_v4().to_string().to_uppercase();
                let offer = build_high_bitrate_video_offer(
                    &call_id,
                    &call_info,
                    0x12345678,
                    mbps * 1_000_000,
                    mode,
                )
                .unwrap();
                let params = build_start_video_parameters(
                    &client_ip,
                    video_udp.local_port(),
                    &server_ip,
                    50001,
                    offer,
                    140,
                    1,
                    session_id,
                );
                match display.start_media_stream(params).await {
                    Ok(ans) => {
                        let sc = ans
                            .as_dictionary()
                            .and_then(|d| d.get("connection"))
                            .and_then(|v| v.as_dictionary())
                            .and_then(|d| d.get("streamConfig"))
                            .and_then(|v| v.as_dictionary());
                        let tx_min = sc.and_then(|d| d.get("TXMinBitrate")).and_then(|v| v.as_unsigned_integer());
                        let tx_max = sc.and_then(|d| d.get("TXMaxBitrate")).and_then(|v| v.as_unsigned_integer());
                        let w = sc.and_then(|d| d.get("CustomWidth")).and_then(|v| v.as_unsigned_integer());
                        let h = sc.and_then(|d| d.get("CustomHeight")).and_then(|v| v.as_unsigned_integer());
                        println!("mode={mode} req={mbps}M => TXMin={tx_min:?}, TXMax={tx_max:?}, res={w:?}x{h:?}");
                        let _ = display.stop_media_stream().await;
                    }
                    Err(err) => println!("mode={mode} req={mbps}M => ERR: {err}"),
                }
            }
        }
    }

    #[tokio::test]
    #[ignore]
    async fn probe_live_audio_orientation_and_mask() {
        let devs = discover_usb_devices().await;
        let Some(dev) = devs.first() else {
            println!("No USB device attached");
            return;
        };
        let mut conn = UsbmuxdConnection::default().await.unwrap();
        let udev = conn.get_device(&dev.id).await.unwrap();
        let provider = UsbmuxdProvider {
            addr: default_usbmuxd_addr(),
            tag: 109,
            udid: udev.udid.clone(),
            device_id: udev.device_id,
            label: "ScreenX-Diag".into(),
        };
        let (mut handle, mut rsd, client_ip, server_ip) =
            open_coredevice_tunnel(&provider).await.unwrap();

        println!("=== RSD SERVICES ===");
        for (k, v) in rsd.services.iter() {
            if k.contains("display") || k.contains("screen") || k.contains("audio") || k.contains("orient") || k.contains("hid") {
                println!("  {k} => port={} features={:?}", v.port, v.features);
            }
        }

        let mut display =
            DisplayServiceClient::<Box<dyn idevice::ReadWrite + 'static>>::connect_rsd(
                &mut handle,
                &mut rsd,
            )
            .await
            .unwrap();

        if let Ok(support) = display.get_media_support_info().await {
            println!("=== MEDIA SUPPORT INFO ===\n{support:#?}");
        }
        if let Ok(status) = display.get_media_stream_server_status().await {
            println!("=== ACTIVE SERVER STATUS ===\n{status:#?}");
        }

        let _ = display.stop_media_stream().await;

        let audio_udp = handle.bind_udp(0).await.unwrap();
        let video_udp = handle.bind_udp(0).await.unwrap();
        let call_info = CallInfoBlob {
            call_id: 0,
            client_version: 1,
            device_type: "Mac17,7".into(),
            framework_version: "2205.3.1".into(),
            os_version: "25F71".into(),
            device_name: None,
            audio_device_uid: None,
        };
        let session_id = uuid::Uuid::new_v4();
        let audio_call_id = uuid::Uuid::new_v4().to_string().to_uppercase();
        let audio_offer =
            build_high_bitrate_audio_offer(&audio_call_id, &call_info, 20_000_000).unwrap();
        let audio_params = build_start_audio_parameters(
            &client_ip,
            audio_udp.local_port(),
            &server_ip,
            50000,
            audio_offer,
            140,
            session_id,
        );
        let audio_ans = display.start_media_stream(audio_params).await.unwrap();
        println!("=== AUDIO START RESPONSE ===\n{audio_ans:#?}");
        if let Some(ans_bytes) = audio_ans
            .as_dictionary()
            .and_then(|d| d.get("negotiatorAnswer"))
            .and_then(|v| v.as_data())
        {
            if let Ok(blob) = idevice::services::core_device::display_stream::parse_answer_media_blob(ans_bytes) {
                println!("=== PARSED AUDIO ANSWER BLOB ===\n{blob:#?}");
            }
        }

        let video_call_id = uuid::Uuid::new_v4().to_string().to_uppercase();
        let video_offer = build_high_bitrate_video_offer(
            &video_call_id,
            &call_info,
            0x12345678,
            20_000_000,
            NEGOTIATOR_MODE_COREDEVICE_SCREEN_HIGH_BITRATE,
        )
        .unwrap();
        let video_params = build_start_video_parameters(
            &client_ip,
            video_udp.local_port(),
            &server_ip,
            50001,
            video_offer,
            140,
            1,
            session_id,
        );
        let video_ans = display.start_media_stream(video_params).await.unwrap();
        println!("=== VIDEO START RESPONSE ===\n{video_ans:#?}");
        if let Some(ans_bytes) = video_ans
            .as_dictionary()
            .and_then(|d| d.get("negotiatorAnswer"))
            .and_then(|v| v.as_data())
        {
            if let Ok(blob) = idevice::services::core_device::display_stream::parse_answer_media_blob(ans_bytes) {
                println!("=== PARSED VIDEO ANSWER BLOB ===\n{blob:#?}");
            }
        }

        // Capture 10 video RTP packets & 10 audio RTP packets
        let t0 = Instant::now();
        let mut v_logged = 0;
        let mut a_logged = 0;
        while t0.elapsed() < Duration::from_millis(1500) && (v_logged < 8 || a_logged < 8) {
            if v_logged < 8 {
                if let Ok(Ok(dg)) = tokio::time::timeout(Duration::from_millis(10), video_udp.recv()).await {
                    if !is_rtcp(&dg.data) {
                        if let Some(rtp) = RtpPacket::parse(&dg.data) {
                            println!(
                                "VIDEO RTP #{v_logged}: pt={} seq={} ts={} marker={} ext_prof=0x{:04X} ext={:02X?} len={}",
                                rtp.payload_type, rtp.sequence_number, rtp.timestamp, rtp.marker,
                                rtp.ext_profile, rtp.ext_data, rtp.payload.len()
                            );
                            v_logged += 1;
                        }
                    } else {
                        println!("VIDEO RTCP: len={} first16={:02X?}", dg.data.len(), &dg.data[..dg.data.len().min(16)]);
                    }
                }
            }
            if a_logged < 8 {
                if let Ok(Ok(dg)) = tokio::time::timeout(Duration::from_millis(10), audio_udp.recv()).await {
                    if !is_rtcp(&dg.data) {
                        if let Some(rtp) = RtpPacket::parse(&dg.data) {
                            println!(
                                "AUDIO RTP #{a_logged}: pt={} seq={} ts={} marker={} ext_prof=0x{:04X} ext={:02X?} len={} head={:02X?}",
                                rtp.payload_type, rtp.sequence_number, rtp.timestamp, rtp.marker,
                                rtp.ext_profile, rtp.ext_data, rtp.payload.len(),
                                &rtp.payload[..rtp.payload.len().min(16)]
                            );
                            a_logged += 1;
                        }
                    }
                }
            }
        }
        let _ = display.stop_media_stream().await;
    }
}
