use std::collections::HashMap;
use std::io::Read as _;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket as StdUdpSocket};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, OnceLock};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aes::Aes128;
use anyhow::{Result, anyhow};
use cbc::cipher::{BlockDecryptMut, KeyIvInit as CbcKeyIvInit};
use chacha20poly1305::{
    ChaCha20Poly1305, KeyInit, Nonce,
    aead::{Aead, Payload},
};
use crossbeam_channel::Sender;
use ctr::cipher::StreamCipher;
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use hkdf::Hkdf;
use idevice_srp::{client::SrpClient, groups::G_3072, server::SrpServer};
use mdns_sd::{ServiceDaemon, ServiceInfo};
use parking_lot::Mutex;
use sha2::{Digest, Sha512};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, UdpSocket};
use tracing::{debug, info, warn};
use x25519_dalek::{PublicKey as X25519PublicKey, StaticSecret};

use crate::ap_valeria::{tlv8_encode, tlv8_get};
use crate::audio::AudioPlayer;
use crate::ncm_net::{HOST_IPV4, NcmNetStack, NcmUdpSender};
use crate::state::{BackendEvent, ConnectionTransport, FrameStore, Rotation};
use crate::video::{H264Decoder, HevcPipeDecoder, avcc_to_annex_b, parse_avcc_config_to_annex_b};

type Aes128Ctr = ctr::Ctr128BE<Aes128>;
type Aes128CbcDec = cbc::Decryptor<Aes128>;

pub const AIRPLAY_RTSP_PORT: u16 = 7000;
pub const AIRPLAY_EVENT_PORT: u16 = 7001;
pub const AIRPLAY_MIRROR_PORT: u16 = 7100;
pub const AIRPLAY_AUDIO_PORT: u16 = 7010;
pub const AIRPLAY_AUDIO_CONTROL_PORT: u16 = 7011;
pub const AIRPLAY_TIMING_PORT: u16 = 7012;

/// AirPlay 2 feature bitmask enabling:
/// - Screen Mirroring (`0x80`) + ScreenRotate (`0x100`) + MultiCodec HEVC/H.264 (`bit 42 = 0x400` upper)
/// - Low-latency Realtime Audio (`0x200`) + Redundant Audio (`0x800`) + PCM/ALAC/AAC (`0x3F_8000`) + Unencrypted (`0x40_0000`)
/// - Unified Advertiser Info (`0x4000_0000`)
/// - CoreUtils Pairing & Encryption (`bit 48 = 0x10000` upper) + HKPairing (`bit 46 = 0x4000` upper)
/// - CoreUtils Transient Pairing `"3939"` (`bit 51 = 0x80000` upper) — zero PIN prompt and zero FairPlay/MFi!
pub const AIRPLAY2_FEATURES_LO: u32 = 0x407F_8BA2;
pub const AIRPLAY2_FEATURES_HI: u32 = 0x0009_440E;
pub const AIRPLAY2_FEATURES_U64: u64 =
    ((AIRPLAY2_FEATURES_HI as u64) << 32) | (AIRPLAY2_FEATURES_LO as u64);
pub const AIRPLAY2_FEATURES_TXT: &str = "0x407F8BA2,0x9440E";
pub const AIRPLAY2_FLAGS_U64: u64 = 0x44;
pub const AIRPLAY2_FLAGS_TXT: &str = "0x44";
pub const AIRPLAY2_MODEL: &str = "AppleTV5,3";
pub const AIRPLAY2_SRCVERS: &str = "366.0";
pub const AIRPLAY2_PI_UUID: &str = "b08f5a79-db29-4384-b456-a4784d9e6055";
const AIRPLAY2_DISPLAY_UUID: &str = "e5f7a68d-7b0f-4305-984b-974f677a150b";

const TLV_IDENTIFIER: u8 = 0x01;
const TLV_SALT: u8 = 0x02;
const TLV_PUBLIC_KEY: u8 = 0x03;
const TLV_PROOF: u8 = 0x04;
const TLV_ENCRYPTED_DATA: u8 = 0x05;
const TLV_STATE: u8 = 0x06;
const TLV_ERROR: u8 = 0x07;
const TLV_SIGNATURE: u8 = 0x0A;
const TLV_FLAGS: u8 = 0x13;

/// Active USB Dock Connector device metadata so both USB `en2` DirectLink and multi-homed
/// AirPlay v2 connections negotiate native Retina `ProductType` resolution and USB transport tags.
#[derive(Clone, Debug)]
pub(crate) struct UsbDockAirPlayHint {
    pub(crate) device_name: String,
    pub(crate) max_dim: u32,
}

static USB_DOCK_HINT: OnceLock<Mutex<Option<UsbDockAirPlayHint>>> = OnceLock::new();

fn usb_dock_hint_slot() -> &'static Mutex<Option<UsbDockAirPlayHint>> {
    USB_DOCK_HINT.get_or_init(|| Mutex::new(None))
}

pub(crate) fn set_usb_dock_airplay_hint(hint: Option<UsbDockAirPlayHint>) {
    *usb_dock_hint_slot().lock() = hint;
}

pub(crate) fn current_usb_dock_airplay_hint() -> Option<UsbDockAirPlayHint> {
    usb_dock_hint_slot().lock().clone()
}

/// Maps an Apple `ProductType` identifier (e.g. `"iPhone15,2"` -> `2556`) to its native long-edge
/// Retina pixel dimension so `GET /info` unlocks full 1:1 Retina 60fps mirroring without downscaling.
pub(crate) fn native_retina_max_dim_for_product_type(product_type: &str) -> u32 {
    let pt = product_type.trim();
    match pt {
        // iPhone 16 Pro Max / 17 Pro Max
        "iPhone17,2" | "iPhone18,2" => 2868,
        // iPhone 16 Pro / 17 Pro
        "iPhone17,1" | "iPhone18,1" => 2622,
        // iPhone 15 Pro Max / 15 Plus / 16 Plus
        "iPhone15,3" | "iPhone15,5" | "iPhone16,2" | "iPhone17,4" => 2796,
        // iPhone 14 Pro / 15 / 15 Pro / 16
        "iPhone15,2" | "iPhone15,4" | "iPhone16,1" | "iPhone17,3" => 2556,
        // iPhone 12 Pro Max / 13 Pro Max / 14 Plus
        "iPhone13,4" | "iPhone14,3" | "iPhone14,8" => 2778,
        // iPhone 12 / 12 Pro / 13 / 13 Pro / 14 / 16e
        "iPhone13,2" | "iPhone13,3" | "iPhone14,2" | "iPhone14,5" | "iPhone14,7" | "iPhone17,5" => {
            2532
        }
        // iPhone XS Max / 11 Pro Max
        "iPhone11,4" | "iPhone11,6" | "iPhone12,5" => 2688,
        // iPhone X / XS / 11 Pro / 12 mini / 13 mini
        "iPhone10,3" | "iPhone10,6" | "iPhone11,2" | "iPhone12,3" | "iPhone13,1" | "iPhone14,4" => {
            2436
        }
        // iPad Pro 12.9" / 13"
        s if s.starts_with("iPad") && (s.ends_with(",5") || s.ends_with(",6")) => 2732,
        s if s.starts_with("iPad") => 2388,
        s if s.starts_with("iPhone") => 2556,
        _ => 1920,
    }
}

#[derive(Clone)]
struct AirPlaySessionCrypto {
    srp_shared_key: Option<Vec<u8>>,
    verify_shared_key: Option<[u8; 32]>,
    fp_m3: Option<[u8; 164]>,
    fp_aes_key: Option<[u8; 16]>,
    shk_screen: Option<[u8; 32]>,
    shk_audio: Option<[u8; 32]>,
    aes_key: Option<[u8; 16]>,
    aes_iv: Option<[u8; 16]>,
    stream_connection_id: u64,
    audio_format: u64,
    audio_ct: u64,
    audio_sample_rate: u32,
    audio_spf: u32,
    peer_ip: Option<IpAddr>,
    peer_timing_port: Option<u16>,
    sender_device_name: Option<String>,
}

impl Default for AirPlaySessionCrypto {
    fn default() -> Self {
        Self {
            srp_shared_key: None,
            verify_shared_key: None,
            fp_m3: None,
            fp_aes_key: None,
            shk_screen: None,
            shk_audio: None,
            aes_key: None,
            aes_iv: None,
            stream_connection_id: 0,
            audio_format: 0,
            audio_ct: 8,
            audio_sample_rate: 44_100,
            audio_spf: 480,
            peer_ip: None,
            peer_timing_port: None,
            sender_device_name: None,
        }
    }
}

fn deterministic_ed25519_key(seed: &str) -> SigningKey {
    let mut h = Sha512::new();
    h.update(b"ScreenX-AirPlay2-Ed25519-Identity-");
    h.update(seed.as_bytes());
    let digest = h.finalize();
    let mut secret = [0u8; 32];
    secret.copy_from_slice(&digest[..32]);
    SigningKey::from_bytes(&secret)
}

pub(crate) fn airplay_public_key_bytes(seed: &str) -> [u8; 32] {
    deterministic_ed25519_key(seed).verifying_key().to_bytes()
}

pub(crate) fn airplay_public_key_hex(seed: &str) -> String {
    hex::encode(airplay_public_key_bytes(seed))
}

pub(crate) fn generate_stable_mac(seed: &str) -> String {
    let mut h = Sha512::new();
    h.update(b"ScreenX-AirPlay-MAC-");
    h.update(seed.as_bytes());
    let d = h.finalize();
    format!(
        "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
        (d[0] & 0xFE) | 0x02,
        d[1],
        d[2],
        d[3],
        d[4],
        d[5]
    )
}

fn hkdf_sha512_32(salt: Option<&[u8]>, ikm: &[u8], info: &[u8]) -> [u8; 32] {
    let hk = Hkdf::<Sha512>::new(salt, ikm);
    let mut okm = [0u8; 32];
    hk.expand(info, &mut okm).expect("32-byte HKDF-SHA512");
    okm
}

fn random_bytes_16() -> [u8; 16] {
    *uuid::Uuid::new_v4().as_bytes()
}

fn random_bytes_32() -> [u8; 32] {
    let mut out = [0u8; 32];
    out[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    out[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    out
}

/// Starts the native Rust AirPlay v2 Receiver on Windows host sockets (`0.0.0.0:7000/7001/7100/7010/7011/7012`).
pub async fn run_airplay_receiver(
    service_name: String,
    frames: Arc<FrameStore>,
    audio: Arc<AudioPlayer>,
    event_tx: Sender<BackendEvent>,
    stop_flag: Arc<AtomicBool>,
) {
    let listener = match TcpListener::bind(("0.0.0.0", AIRPLAY_RTSP_PORT)).await {
        Ok(l) => l,
        Err(e) => {
            warn!("Failed to bind AirPlay RTSP port {AIRPLAY_RTSP_PORT}: {e}");
            let _ = event_tx.send(BackendEvent::ErrorMessage(format!(
                "AirPlay port {AIRPLAY_RTSP_PORT} busy: {e}"
            )));
            return;
        }
    };

    let local_ip = detect_local_ipv4().unwrap_or(Ipv4Addr::LOCALHOST);
    let mac_hex = generate_stable_mac(&service_name);

    let mdns = match register_mdns(&service_name, &mac_hex, local_ip) {
        Ok(d) => {
            info!(
                "AirPlay v2 receiver '{service_name}' advertised on {local_ip}:{AIRPLAY_RTSP_PORT}"
            );
            let _ = event_tx.send(BackendEvent::AirPlayReady {
                service_name: service_name.clone(),
                local_ip: local_ip.to_string(),
                port: AIRPLAY_RTSP_PORT,
            });
            Some(d)
        }
        Err(e) => {
            warn!("AirPlay mDNS advertisement failed: {e}");
            let _ = event_tx.send(BackendEvent::ErrorMessage(format!(
                "AirPlay mDNS warning: {e}"
            )));
            None
        }
    };

    let crypto = Arc::new(Mutex::new(AirPlaySessionCrypto::default()));

    // Spawn Event TCP sink (port 7001)
    let event_stop = Arc::clone(&stop_flag);
    let event_task = tokio::spawn(async move {
        if let Ok(ev_listener) = TcpListener::bind(("0.0.0.0", AIRPLAY_EVENT_PORT)).await {
            while !event_stop.load(Ordering::Relaxed) {
                if let Ok(Ok((mut st, _))) =
                    tokio::time::timeout(Duration::from_millis(300), ev_listener.accept()).await
                {
                    let st_stop = Arc::clone(&event_stop);
                    tokio::spawn(async move {
                        let mut sink = [0u8; 512];
                        while !st_stop.load(Ordering::Relaxed) {
                            match tokio::time::timeout(Duration::from_millis(500), st.read(&mut sink))
                                .await
                            {
                                Ok(Ok(0)) | Ok(Err(_)) => break,
                                _ => {}
                            }
                        }
                    });
                }
            }
        }
    });

    // Spawn NTP Timing UDP responder (port 7012)
    let timing_crypto = Arc::clone(&crypto);
    let timing_stop = Arc::clone(&stop_flag);
    let timing_task = tokio::spawn(async move {
        run_host_timing_listener(timing_crypto, timing_stop).await;
    });

    // Spawn Audio Control RTCP UDP drain (port 7011)
    let ctrl_stop = Arc::clone(&stop_flag);
    let audio_ctrl_task = tokio::spawn(async move {
        if let Ok(sock) = UdpSocket::bind(("0.0.0.0", AIRPLAY_AUDIO_CONTROL_PORT)).await {
            let mut buf = [0u8; 1500];
            while !ctrl_stop.load(Ordering::Relaxed) {
                let _ =
                    tokio::time::timeout(Duration::from_millis(400), sock.recv_from(&mut buf)).await;
            }
        }
    });

    // Spawn Mirroring Video TCP listener (port 7100)
    let mirror_frames = Arc::clone(&frames);
    let mirror_crypto = Arc::clone(&crypto);
    let mirror_events = event_tx.clone();
    let mirror_stop = Arc::clone(&stop_flag);
    let mirror_task = tokio::spawn(async move {
        run_host_mirror_listener(mirror_frames, mirror_crypto, mirror_events, mirror_stop).await;
    });

    // Spawn Audio RTP UDP listener (port 7010)
    let audio_player = Arc::clone(&audio);
    let audio_frames = Arc::clone(&frames);
    let audio_crypto = Arc::clone(&crypto);
    let audio_stop = Arc::clone(&stop_flag);
    let audio_task = tokio::spawn(async move {
        run_host_audio_listener(audio_player, audio_frames, audio_crypto, audio_stop).await;
    });

    while !stop_flag.load(Ordering::Relaxed) {
        match tokio::time::timeout(Duration::from_millis(300), listener.accept()).await {
            Ok(Ok((stream, peer))) => {
                info!("AirPlay RTSP control connection from {peer}");
                let c = Arc::clone(&crypto);
                let ev = event_tx.clone();
                let au = Arc::clone(&audio);
                let mac = mac_hex.clone();
                let name = service_name.clone();
                tokio::spawn(async move {
                    if let Err(e) =
                        handle_rtsp_stream(stream, peer, false, None, c, ev, au, &mac, &name).await
                    {
                        debug!("AirPlay RTSP client {peer} closed: {e}");
                    }
                });
            }
            Ok(Err(e)) => {
                warn!("AirPlay accept error: {e}");
            }
            Err(_) => {}
        }
    }

    event_task.abort();
    timing_task.abort();
    audio_ctrl_task.abort();
    mirror_task.abort();
    audio_task.abort();
    if let Some(daemon) = mdns {
        let _ = daemon.shutdown();
    }
    info!("AirPlay receiver stopped");
}

/// Runs the native Rust AirPlay v2 Receiver directly over USB Configuration #6 CDC-NCM DirectLink
/// (`en2`, `192.168.252.1:7000/7001/7100/7010/7011/7012`) with zero host socket conflicts.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_airplay_on_ncm(
    ncm: Arc<NcmNetStack>,
    service_name: String,
    mac_hex: String,
    device_label: String,
    max_dim: u32,
    frames: Arc<FrameStore>,
    audio: Arc<AudioPlayer>,
    event_tx: Sender<BackendEvent>,
    stop_flag: Arc<AtomicBool>,
) -> Result<()> {
    let mut rtsp_rx = ncm.listen_tcp(AIRPLAY_RTSP_PORT)?;
    let mut event_rx = ncm.listen_tcp(AIRPLAY_EVENT_PORT)?;
    let mut mirror_rx = ncm.listen_tcp(AIRPLAY_MIRROR_PORT)?;
    let (audio_rx, _audio_tx) = ncm.bind_udp(AIRPLAY_AUDIO_PORT)?;
    let (mut audio_ctrl_rx, _audio_ctrl_tx) = ncm.bind_udp(AIRPLAY_AUDIO_CONTROL_PORT)?;
    let (timing_rx, timing_tx) = ncm.bind_udp(AIRPLAY_TIMING_PORT)?;

    let crypto = Arc::new(Mutex::new(AirPlaySessionCrypto::default()));

    info!(
        "USB DirectLink (en2) AirPlay v2 Receiver aktif pada {}:{} (native max_dim={}px)",
        HOST_IPV4, AIRPLAY_RTSP_PORT, max_dim
    );

    let ev_stop = Arc::clone(&stop_flag);
    let event_task = tokio::spawn(async move {
        while !ev_stop.load(Ordering::Relaxed) {
            match tokio::time::timeout(Duration::from_millis(300), event_rx.recv()).await {
                Ok(Some((_, mut st))) => {
                    let st_stop = Arc::clone(&ev_stop);
                    tokio::spawn(async move {
                        let mut sink = [0u8; 512];
                        while !st_stop.load(Ordering::Relaxed) {
                            match tokio::time::timeout(Duration::from_millis(500), st.read(&mut sink))
                                .await
                            {
                                Ok(Ok(0)) | Ok(Err(_)) => break,
                                _ => {}
                            }
                        }
                    });
                }
                Ok(None) => break,
                Err(_) => {}
            }
        }
    });

    let ctrl_stop = Arc::clone(&stop_flag);
    let audio_ctrl_task = tokio::spawn(async move {
        while !ctrl_stop.load(Ordering::Relaxed) {
            if let Ok(None) =
                tokio::time::timeout(Duration::from_millis(400), audio_ctrl_rx.recv()).await
            {
                break;
            }
        }
    });

    let timing_crypto = Arc::clone(&crypto);
    let timing_stop = Arc::clone(&stop_flag);
    let timing_task = tokio::spawn(async move {
        run_ncm_timing_listener(timing_rx, timing_tx, timing_crypto, timing_stop).await;
    });

    let mirror_frames = Arc::clone(&frames);
    let mirror_crypto = Arc::clone(&crypto);
    let mirror_events = event_tx.clone();
    let mirror_stop = Arc::clone(&stop_flag);
    let mirror_dev = device_label.clone();
    let mirror_task = tokio::spawn(async move {
        while !mirror_stop.load(Ordering::Relaxed) {
            match tokio::time::timeout(Duration::from_millis(300), mirror_rx.recv()).await {
                Ok(Some((peer, stream))) => {
                    info!("USB Dock Connector (en2) video stream tersambung dari {peer}");
                    handle_mirror_stream(
                        stream,
                        peer,
                        true,
                        Some(mirror_dev.clone()),
                        Arc::clone(&mirror_frames),
                        Arc::clone(&mirror_crypto),
                        mirror_events.clone(),
                        Arc::clone(&mirror_stop),
                    )
                    .await;
                }
                Ok(None) => break,
                Err(_) => {}
            }
        }
    });

    let audio_player = Arc::clone(&audio);
    let audio_frames = Arc::clone(&frames);
    let audio_crypto = Arc::clone(&crypto);
    let audio_stop = Arc::clone(&stop_flag);
    let audio_task = tokio::spawn(async move {
        run_ncm_audio_listener(audio_rx, audio_player, audio_frames, audio_crypto, audio_stop).await;
    });

    while !stop_flag.load(Ordering::Relaxed) {
        match tokio::time::timeout(Duration::from_millis(250), rtsp_rx.recv()).await {
            Ok(Some((peer, stream))) => {
                info!("USB Dock Connector (en2) RTSP control connection dari {peer}");
                let c = Arc::clone(&crypto);
                let ev = event_tx.clone();
                let au = Arc::clone(&audio);
                let mac = mac_hex.clone();
                let name = service_name.clone();
                tokio::spawn(async move {
                    if let Err(e) = handle_rtsp_stream(
                        stream,
                        peer,
                        true,
                        Some(max_dim),
                        c,
                        ev,
                        au,
                        &mac,
                        &name,
                    )
                    .await
                    {
                        debug!("USB Dock AirPlay RTSP client {peer} selesai: {e}");
                    }
                });
            }
            Ok(None) => break,
            Err(_) => {}
        }
    }

    event_task.abort();
    audio_ctrl_task.abort();
    timing_task.abort();
    mirror_task.abort();
    audio_task.abort();
    Ok(())
}

fn register_mdns(service_name: &str, mac: &str, local_ip: Ipv4Addr) -> Result<ServiceDaemon> {
    let daemon = ServiceDaemon::new()?;
    let clean_host: String = service_name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect::<String>()
        .to_lowercase();
    let host_name = format!(
        "{}.local.",
        if clean_host.is_empty() {
            "screenx"
        } else {
            &clean_host
        }
    );
    let pk_hex = airplay_public_key_hex(service_name);

    let airplay_props = HashMap::from([
        ("acl".to_string(), "0".to_string()),
        ("deviceid".to_string(), mac.to_string()),
        ("features".to_string(), AIRPLAY2_FEATURES_TXT.to_string()),
        ("flags".to_string(), AIRPLAY2_FLAGS_TXT.to_string()),
        ("gcgl".to_string(), "0".to_string()),
        ("gid".to_string(), AIRPLAY2_PI_UUID.to_string()),
        ("model".to_string(), AIRPLAY2_MODEL.to_string()),
        ("pi".to_string(), AIRPLAY2_PI_UUID.to_string()),
        ("pk".to_string(), pk_hex.clone()),
        ("protovers".to_string(), "1.1".to_string()),
        ("srcvers".to_string(), AIRPLAY2_SRCVERS.to_string()),
        ("vv".to_string(), "2".to_string()),
    ]);

    let airplay_info = ServiceInfo::new(
        "_airplay._tcp.local.",
        service_name,
        &host_name,
        IpAddr::V4(local_ip),
        AIRPLAY_RTSP_PORT,
        airplay_props,
    )?;
    daemon.register(airplay_info)?;

    let raop_instance = format!("{}@{}", mac.replace(':', ""), service_name);
    let raop_props = HashMap::from([
        ("am".to_string(), AIRPLAY2_MODEL.to_string()),
        ("ch".to_string(), "2".to_string()),
        ("cn".to_string(), "0,1,2,3".to_string()),
        ("da".to_string(), "true".to_string()),
        ("et".to_string(), "0,4".to_string()),
        ("ft".to_string(), AIRPLAY2_FEATURES_TXT.to_string()),
        ("md".to_string(), "0,1,2".to_string()),
        ("pk".to_string(), pk_hex),
        ("sf".to_string(), AIRPLAY2_FLAGS_TXT.to_string()),
        ("sr".to_string(), "44100".to_string()),
        ("ss".to_string(), "16".to_string()),
        ("tp".to_string(), "UDP".to_string()),
        ("vn".to_string(), "65537".to_string()),
        ("vs".to_string(), AIRPLAY2_SRCVERS.to_string()),
        ("vv".to_string(), "2".to_string()),
    ]);

    let raop_info = ServiceInfo::new(
        "_raop._tcp.local.",
        &raop_instance,
        &host_name,
        IpAddr::V4(local_ip),
        AIRPLAY_RTSP_PORT,
        raop_props,
    )?;
    daemon.register(raop_info)?;

    Ok(daemon)
}

// ============================================================================
// CoreUtils SRP-6a ("3939") + Ed25519/X25519 Pairing & Encrypted RTSP Control
// ============================================================================

struct RtspControlCipher {
    // Decrypts requests sent by iPhone (`Control-Write-Encryption-Key`)
    rx_cipher: ChaCha20Poly1305,
    rx_seq: u64,
    // Encrypts responses sent to iPhone (`Control-Read-Encryption-Key`)
    tx_cipher: ChaCha20Poly1305,
    tx_seq: u64,
}

impl RtspControlCipher {
    fn from_shared_secret(shared: &[u8]) -> Self {
        let rx_key = hkdf_sha512_32(
            Some(b"Control-Salt"),
            shared,
            b"Control-Write-Encryption-Key",
        );
        let tx_key = hkdf_sha512_32(
            Some(b"Control-Salt"),
            shared,
            b"Control-Read-Encryption-Key",
        );
        Self {
            rx_cipher: ChaCha20Poly1305::new((&rx_key).into()),
            rx_seq: 0,
            tx_cipher: ChaCha20Poly1305::new((&tx_key).into()),
            tx_seq: 0,
        }
    }

    fn try_decrypt_frames(&mut self, wire_buf: &mut Vec<u8>, plain_out: &mut Vec<u8>) -> Result<()> {
        while wire_buf.len() >= 18 {
            let block_len = u16::from_le_bytes([wire_buf[0], wire_buf[1]]) as usize;
            let total = 2 + block_len + 16;
            if wire_buf.len() < total {
                break;
            }
            let aad = [wire_buf[0], wire_buf[1]];
            let mut nonce = [0u8; 12];
            nonce[4..12].copy_from_slice(&self.rx_seq.to_le_bytes());
            self.rx_seq += 1;
            let ct = &wire_buf[2..total];
            let plain = self
                .rx_cipher
                .decrypt(
                    Nonce::from_slice(&nonce),
                    Payload {
                        msg: ct,
                        aad: &aad,
                    },
                )
                .map_err(|_| anyhow!("AirPlay HAP ChaCha20-Poly1305 control frame decrypt failed"))?;
            plain_out.extend_from_slice(&plain);
            wire_buf.drain(..total);
        }
        Ok(())
    }

    fn encrypt_response(&mut self, plain: &[u8]) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(plain.len() + 32);
        for chunk in plain.chunks(1024) {
            let len_b = (chunk.len() as u16).to_le_bytes();
            let mut nonce = [0u8; 12];
            nonce[4..12].copy_from_slice(&self.tx_seq.to_le_bytes());
            self.tx_seq += 1;
            let ct = self
                .tx_cipher
                .encrypt(
                    Nonce::from_slice(&nonce),
                    Payload {
                        msg: chunk,
                        aad: &len_b,
                    },
                )
                .map_err(|_| anyhow!("AirPlay HAP ChaCha20-Poly1305 control frame encrypt failed"))?;
            out.extend_from_slice(&len_b);
            out.extend_from_slice(&ct);
        }
        Ok(out)
    }
}

struct RtspConnectionPairingState {
    ed_key: SigningKey,
    accessory_id: String,
    // CoreUtils SRP-6a Pair-Setup state
    srp_salt: [u8; 16],
    srp_b_priv: [u8; 32],
    srp_v: Vec<u8>,
    srp_shared_key: Option<Vec<u8>>,
    srp_is_transient: bool,
    // CoreUtils X25519 Pair-Verify state
    cu_pv_secret: Option<StaticSecret>,
    cu_pv_my_pub: [u8; 32],
    cu_pv_peer_pub: [u8; 32],
    cu_pv_shared: [u8; 32],
    // Legacy AirPlay 68-byte Pair-Verify state
    legacy_cipher: Option<Aes128Ctr>,
    legacy_client_x_pk: [u8; 32],
    legacy_client_ed_pk: [u8; 32],
    legacy_my_x_pk: [u8; 32],
}

impl RtspConnectionPairingState {
    fn new(seed: &str, mac: &str) -> Self {
        Self {
            ed_key: deterministic_ed25519_key(seed),
            accessory_id: mac.to_string(),
            srp_salt: [0u8; 16],
            srp_b_priv: [0u8; 32],
            srp_v: Vec::new(),
            srp_shared_key: None,
            srp_is_transient: true,
            cu_pv_secret: None,
            cu_pv_my_pub: [0u8; 32],
            cu_pv_peer_pub: [0u8; 32],
            cu_pv_shared: [0u8; 32],
            legacy_cipher: None,
            legacy_client_x_pk: [0u8; 32],
            legacy_client_ed_pk: [0u8; 32],
            legacy_my_x_pk: [0u8; 32],
        }
    }

    /// Handles `POST /pair-setup` for both Legacy AirPlay (32B pubkey) and CoreUtils SRP-6a (`"3939"`).
    /// Returns `(response_bytes, upgrade_to_encrypted_control_with_key)`.
    fn handle_pair_setup(
        &mut self,
        body: &[u8],
        crypto: &Mutex<AirPlaySessionCrypto>,
    ) -> (Vec<u8>, Option<Vec<u8>>) {
        // Legacy AirPlay 1 `/pair-setup`: raw 32-byte client Ed25519 public key -> 32-byte server Ed25519 public key
        if body.len() == 32 && tlv8_get(body, TLV_STATE).is_none() {
            return (self.ed_key.verifying_key().to_bytes().to_vec(), None);
        }

        let state = tlv8_get(body, TLV_STATE)
            .and_then(|v| v.first().copied())
            .unwrap_or(1);

        match state {
            1 => {
                let flags_val = tlv8_get(body, TLV_FLAGS)
                    .map(|b| {
                        let mut acc = 0u32;
                        for (i, &byte) in b.iter().take(4).enumerate() {
                            acc |= (byte as u32) << (i * 8);
                        }
                        acc
                    })
                    .unwrap_or(0x10);
                self.srp_is_transient = (flags_val & 0x10) != 0;

                let salt = random_bytes_16();
                let client_helper = SrpClient::<Sha512>::new(&G_3072);
                let v = client_helper.compute_verifier(b"Pair-Setup", b"3939", &salt);
                let server = SrpServer::<Sha512>::new(&G_3072);

                // Pick b_priv so b_pub is full 384 bytes (no leading 0x00 ambiguity)
                let (b_priv, b_pub) = loop {
                    let cand = random_bytes_32();
                    let pub_b = server.compute_public_ephemeral(&cand, &v);
                    if pub_b.len() == 384 && pub_b[0] != 0 {
                        break (cand, pub_b);
                    }
                };

                self.srp_salt = salt;
                self.srp_b_priv = b_priv;
                self.srp_v = v;

                let m2 = tlv8_encode(&[
                    (TLV_STATE, &[0x02]),
                    (TLV_SALT, &self.srp_salt),
                    (TLV_PUBLIC_KEY, &b_pub),
                ]);
                (m2, None)
            }
            3 => {
                let Some(a_pub) = tlv8_get(body, TLV_PUBLIC_KEY) else {
                    return (tlv8_encode(&[(TLV_STATE, &[0x04]), (TLV_ERROR, &[0x02])]), None);
                };
                let Some(client_proof) = tlv8_get(body, TLV_PROOF) else {
                    return (tlv8_encode(&[(TLV_STATE, &[0x04]), (TLV_ERROR, &[0x02])]), None);
                };

                let server = SrpServer::<Sha512>::new(&G_3072);
                let a_trimmed = strip_leading_zeros(&a_pub);
                let Ok(ver) = server.process_reply(
                    &self.srp_b_priv,
                    &self.srp_v,
                    a_trimmed,
                    b"Pair-Setup",
                    &self.srp_salt,
                ) else {
                    warn!("AirPlay SRP-6a M3 illegal parameter");
                    return (tlv8_encode(&[(TLV_STATE, &[0x04]), (TLV_ERROR, &[0x02])]), None);
                };

                if ver.verify_client(&client_proof).is_err() {
                    warn!("AirPlay SRP-6a M3 proof mismatch");
                    return (tlv8_encode(&[(TLV_STATE, &[0x04]), (TLV_ERROR, &[0x02])]), None);
                }

                let shared_k = ver.key().to_vec();
                self.srp_shared_key = Some(shared_k.clone());
                crypto.lock().srp_shared_key = Some(shared_k.clone());

                let m4 = tlv8_encode(&[(TLV_STATE, &[0x04]), (TLV_PROOF, ver.proof())]);
                let upgrade = if self.srp_is_transient {
                    info!("AirPlay 2 CoreUtils Transient Pair-Setup ('3939') sukses!");
                    Some(shared_k)
                } else {
                    None
                };
                (m4, upgrade)
            }
            5 => {
                let Some(ref srp_k) = self.srp_shared_key else {
                    return (tlv8_encode(&[(TLV_STATE, &[0x06]), (TLV_ERROR, &[0x02])]), None);
                };
                let Some(enc_m5) = tlv8_get(body, TLV_ENCRYPTED_DATA) else {
                    return (tlv8_encode(&[(TLV_STATE, &[0x06]), (TLV_ERROR, &[0x02])]), None);
                };

                let enc_key = hkdf_sha512_32(
                    Some(b"Pair-Setup-Encrypt-Salt"),
                    srp_k,
                    b"Pair-Setup-Encrypt-Info",
                );
                let cipher = ChaCha20Poly1305::new((&enc_key).into());
                let mut nonce5 = [0u8; 12];
                nonce5[4..].copy_from_slice(b"PS-Msg05");
                if cipher
                    .decrypt(
                        Nonce::from_slice(&nonce5),
                        Payload {
                            msg: &enc_m5,
                            aad: &[],
                        },
                    )
                    .is_err()
                {
                    return (tlv8_encode(&[(TLV_STATE, &[0x06]), (TLV_ERROR, &[0x02])]), None);
                }

                let acc_x = hkdf_sha512_32(
                    Some(b"Pair-Setup-Accessory-Sign-Salt"),
                    srp_k,
                    b"Pair-Setup-Accessory-Sign-Info",
                );
                let id_b = self.accessory_id.as_bytes();
                let pk_b = self.ed_key.verifying_key().to_bytes();
                let mut acc_info = Vec::with_capacity(64 + id_b.len());
                acc_info.extend_from_slice(&acc_x);
                acc_info.extend_from_slice(id_b);
                acc_info.extend_from_slice(&pk_b);
                let sig: Signature = self.ed_key.sign(&acc_info);

                let inner6 = tlv8_encode(&[
                    (TLV_IDENTIFIER, id_b),
                    (TLV_PUBLIC_KEY, &pk_b),
                    (TLV_SIGNATURE, &sig.to_bytes()),
                ]);
                let mut nonce6 = [0u8; 12];
                nonce6[4..].copy_from_slice(b"PS-Msg06");
                let Ok(enc6) = cipher.encrypt(
                    Nonce::from_slice(&nonce6),
                    Payload {
                        msg: &inner6,
                        aad: &[],
                    },
                ) else {
                    return (tlv8_encode(&[(TLV_STATE, &[0x06]), (TLV_ERROR, &[0x02])]), None);
                };

                info!("AirPlay 2 CoreUtils Full Pair-Setup M6 sukses!");
                (
                    tlv8_encode(&[(TLV_STATE, &[0x06]), (TLV_ENCRYPTED_DATA, &enc6)]),
                    None,
                )
            }
            _ => (tlv8_encode(&[(TLV_STATE, &[state.wrapping_add(1)]), (TLV_ERROR, &[0x02])]), None),
        }
    }

    /// Handles `POST /pair-verify` for both Legacy 68-byte AirPlay and CoreUtils TLV8 Pair-Verify.
    fn handle_pair_verify(
        &mut self,
        body: &[u8],
        headers: &HashMap<String, String>,
        crypto: &Mutex<AirPlaySessionCrypto>,
    ) -> (Vec<u8>, Option<Vec<u8>>) {
        // Legacy AirPlay 1 68-byte binary `/pair-verify`:
        // Step 1: [1, 0, 0, 0, client_x25519_pk(32B), client_ed25519_pk(32B)] -> 96-byte [my_x25519_pk(32B), enc_sig(64B)]
        // Step 2: [0, 0, 0, 0, client_enc_sig(64B)] -> empty 200 OK
        if body.len() == 68 && (body[0] == 1 || body[0] == 0) && body[1..4] == [0, 0, 0] {
            if body[0] == 1 {
                self.legacy_client_x_pk.copy_from_slice(&body[4..36]);
                self.legacy_client_ed_pk.copy_from_slice(&body[36..68]);

                let my_x_sec = StaticSecret::from(random_bytes_32());
                let my_x_pub = X25519PublicKey::from(&my_x_sec).to_bytes();
                self.legacy_my_x_pk = my_x_pub;

                let peer_x = X25519PublicKey::from(self.legacy_client_x_pk);
                let shared = my_x_sec.diffie_hellman(&peer_x).to_bytes();
                crypto.lock().verify_shared_key = Some(shared);

                let mut hk = Sha512::new();
                hk.update(b"Pair-Verify-AES-Key");
                hk.update(shared);
                let aes_k = hk.finalize();

                let mut hiv = Sha512::new();
                hiv.update(b"Pair-Verify-AES-IV");
                hiv.update(shared);
                let aes_iv = hiv.finalize();

                let mut k16 = [0u8; 16];
                let mut iv16 = [0u8; 16];
                k16.copy_from_slice(&aes_k[..16]);
                iv16.copy_from_slice(&aes_iv[..16]);

                let mut sign_msg = [0u8; 64];
                sign_msg[..32].copy_from_slice(&my_x_pub);
                sign_msg[32..].copy_from_slice(&self.legacy_client_x_pk);
                let mut sig_bytes = self.ed_key.sign(&sign_msg).to_bytes();

                let mut ctr_cipher = Aes128Ctr::new(&k16.into(), &iv16.into());
                ctr_cipher.apply_keystream(&mut sig_bytes);
                self.legacy_cipher = Some(ctr_cipher);

                let mut out = Vec::with_capacity(96);
                out.extend_from_slice(&my_x_pub);
                out.extend_from_slice(&sig_bytes);
                return (out, None);
            } else {
                if let Some(mut ctr_cipher) = self.legacy_cipher.take() {
                    let mut c_sig = [0u8; 64];
                    c_sig.copy_from_slice(&body[4..68]);
                    ctr_cipher.apply_keystream(&mut c_sig);
                    if let (Ok(vk), Ok(sig)) = (
                        VerifyingKey::from_bytes(&self.legacy_client_ed_pk),
                        Signature::from_slice(&c_sig),
                    ) {
                        let mut msg = [0u8; 64];
                        msg[..32].copy_from_slice(&self.legacy_client_x_pk);
                        msg[32..].copy_from_slice(&self.legacy_my_x_pk);
                        if vk.verify(&msg, &sig).is_err() {
                            debug!("Legacy AirPlay pair-verify signature check warning");
                        }
                    }
                }
                return (Vec::new(), None);
            }
        }

        // CoreUtils TLV8 Pair-Verify (M1 -> M2, M3 -> M4)
        let state = tlv8_get(body, TLV_STATE)
            .and_then(|v| v.first().copied())
            .unwrap_or(1);

        match state {
            1 => {
                let Some(peer_pk_vec) = tlv8_get(body, TLV_PUBLIC_KEY) else {
                    return (tlv8_encode(&[(TLV_STATE, &[0x02]), (TLV_ERROR, &[0x02])]), None);
                };
                let Ok(peer_pk_b): std::result::Result<[u8; 32], _> =
                    peer_pk_vec.as_slice().try_into()
                else {
                    return (tlv8_encode(&[(TLV_STATE, &[0x02]), (TLV_ERROR, &[0x02])]), None);
                };

                let my_sec = StaticSecret::from(random_bytes_32());
                let my_pub = X25519PublicKey::from(&my_sec).to_bytes();
                let shared = my_sec
                    .diffie_hellman(&X25519PublicKey::from(peer_pk_b))
                    .to_bytes();

                self.cu_pv_secret = Some(my_sec);
                self.cu_pv_my_pub = my_pub;
                self.cu_pv_peer_pub = peer_pk_b;
                self.cu_pv_shared = shared;
                crypto.lock().verify_shared_key = Some(shared);

                let id_b = self.accessory_id.as_bytes();
                let mut info_buf = Vec::with_capacity(64 + id_b.len());
                info_buf.extend_from_slice(&my_pub);
                info_buf.extend_from_slice(id_b);
                info_buf.extend_from_slice(&peer_pk_b);
                let sig = self.ed_key.sign(&info_buf);

                let inner = tlv8_encode(&[
                    (TLV_IDENTIFIER, id_b),
                    (TLV_SIGNATURE, &sig.to_bytes()),
                ]);
                let pv_key = hkdf_sha512_32(
                    Some(b"Pair-Verify-Encrypt-Salt"),
                    &shared,
                    b"Pair-Verify-Encrypt-Info",
                );
                let cipher = ChaCha20Poly1305::new((&pv_key).into());
                let mut nonce = [0u8; 12];
                nonce[4..].copy_from_slice(b"PV-Msg02");
                let Ok(enc) = cipher.encrypt(
                    Nonce::from_slice(&nonce),
                    Payload {
                        msg: &inner,
                        aad: &[],
                    },
                ) else {
                    return (tlv8_encode(&[(TLV_STATE, &[0x02]), (TLV_ERROR, &[0x02])]), None);
                };

                let m2 = tlv8_encode(&[
                    (TLV_STATE, &[0x02]),
                    (TLV_PUBLIC_KEY, &my_pub),
                    (TLV_ENCRYPTED_DATA, &enc),
                ]);
                (m2, None)
            }
            3 => {
                let pv_key = hkdf_sha512_32(
                    Some(b"Pair-Verify-Encrypt-Salt"),
                    &self.cu_pv_shared,
                    b"Pair-Verify-Encrypt-Info",
                );
                let cipher = ChaCha20Poly1305::new((&pv_key).into());
                if let Some(enc3) = tlv8_get(body, TLV_ENCRYPTED_DATA) {
                    let mut nonce3 = [0u8; 12];
                    nonce3[4..].copy_from_slice(b"PV-Msg03");
                    if cipher
                        .decrypt(
                            Nonce::from_slice(&nonce3),
                            Payload {
                                msg: &enc3,
                                aad: &[],
                            },
                        )
                        .is_err()
                    {
                        return (tlv8_encode(&[(TLV_STATE, &[0x04]), (TLV_ERROR, &[0x02])]), None);
                    }
                }
                let upgrade = if headers.contains_key("x-apple-hkp") {
                    Some(self.cu_pv_shared.to_vec())
                } else {
                    None
                };
                (tlv8_encode(&[(TLV_STATE, &[0x04])]), upgrade)
            }
            _ => (tlv8_encode(&[(TLV_STATE, &[0x04]), (TLV_ERROR, &[0x02])]), None),
        }
    }
}

fn strip_leading_zeros(bytes: &[u8]) -> &[u8] {
    let first_nz = bytes.iter().position(|&b| b != 0).unwrap_or(bytes.len());
    if first_nz == bytes.len() {
        &bytes[bytes.len().saturating_sub(1)..]
    } else {
        &bytes[first_nz..]
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_rtsp_stream<S>(
    mut stream: S,
    peer: SocketAddr,
    is_usb_direct_link: bool,
    forced_max_dim: Option<u32>,
    crypto: Arc<Mutex<AirPlaySessionCrypto>>,
    event_tx: Sender<BackendEvent>,
    audio: Arc<AudioPlayer>,
    mac: &str,
    service_name: &str,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    crypto.lock().peer_ip = Some(peer.ip());
    let mut pairing = RtspConnectionPairingState::new(service_name, mac);
    let mut playfair = crate::playfair::PlayFairSession::new();
    let mut hap_cipher: Option<RtspControlCipher> = None;
    let mut pending_hap_key: Option<Vec<u8>> = None;

    let mut wire_buf = Vec::with_capacity(8192);
    let mut plain_buf = Vec::with_capacity(8192);
    let mut tmp = [0u8; 4096];

    loop {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            break;
        }

        if let Some(ref mut hc) = hap_cipher {
            wire_buf.extend_from_slice(&tmp[..n]);
            hc.try_decrypt_frames(&mut wire_buf, &mut plain_buf)?;
        } else if let Some(ref candidate_key) = pending_hap_key {
            wire_buf.extend_from_slice(&tmp[..n]);
            // Auto-detect whether peer upgraded to HAP ChaCha20-Poly1305 or sent a plain HTTP follow-up (e.g. M5)
            if wire_buf.len() >= 4 {
                let starts_like_ascii_rtsp = matches!(
                    &wire_buf[..4],
                    b"POST" | b"GET " | b"SETU" | b"OPTI" | b"RECO" | b"TEAR" | b"FLUS" | b"SET_" | b"GET_" | b"ANNO"
                );
                if starts_like_ascii_rtsp {
                    plain_buf.extend_from_slice(&wire_buf);
                    wire_buf.clear();
                    pending_hap_key = None;
                } else if wire_buf.len() >= 18 {
                    let mut hc = RtspControlCipher::from_shared_secret(candidate_key);
                    hc.try_decrypt_frames(&mut wire_buf, &mut plain_buf)?;
                    hap_cipher = Some(hc);
                    pending_hap_key = None;
                }
            }
        } else {
            plain_buf.extend_from_slice(&tmp[..n]);
        }

        while let Some(header_end) = find_subsequence(&plain_buf, b"\r\n\r\n") {
            let header_bytes = plain_buf[..header_end].to_vec();
            let header_str = String::from_utf8_lossy(&header_bytes);
            let mut lines = header_str.lines();
            let request_line = lines.next().unwrap_or("");
            let mut parts = request_line.split_whitespace();
            let method = parts.next().unwrap_or("");
            let uri = parts.next().unwrap_or("");
            let proto = parts.next().unwrap_or("RTSP/1.0");

            let mut headers: HashMap<String, String> = HashMap::new();
            for line in lines {
                if let Some((k, v)) = line.split_once(':') {
                    headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                }
            }

            let content_len: usize = headers
                .get("content-length")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            let total_len = header_end + 4 + content_len;
            if plain_buf.len() < total_len {
                break;
            }

            let body = plain_buf[header_end + 4..total_len].to_vec();
            plain_buf.drain(..total_len);

            let cseq = headers.get("cseq").cloned().unwrap_or_else(|| "1".into());
            debug!(
                "AirPlay {} {} (CSeq={}, body={}B, usb_en2={})",
                method,
                uri,
                cseq,
                body.len(),
                is_usb_direct_link
            );

            let uri_path = uri.split('?').next().unwrap_or(uri);
            let mut upgrade_after_reply: Option<Vec<u8>> = None;

            let (status, content_type, resp_body) = match (method, uri_path) {
                ("GET", "/info") => {
                    let hint = current_usb_dock_airplay_hint();
                    let max_dim = forced_max_dim
                        .or_else(|| hint.as_ref().map(|h| h.max_dim))
                        .unwrap_or(1920);
                    let info_plist = build_airplay_info_plist(mac, service_name, max_dim);
                    ("200 OK", Some("application/x-apple-binary-plist"), info_plist)
                }
                ("OPTIONS", _) => ("200 OK", None, Vec::new()),
                ("POST", "/pair-pin-start") | ("POST", "/ensure-pair-pin") => {
                    ("200 OK", None, Vec::new())
                }
                ("POST", "/pair-setup") | ("POST", "/pair-setup-pin") => {
                    let (out, upg) = pairing.handle_pair_setup(&body, &crypto);
                    upgrade_after_reply = upg;
                    ("200 OK", Some("application/octet-stream"), out)
                }
                ("POST", "/pair-verify") => {
                    let (out, upg) = pairing.handle_pair_verify(&body, &headers, &crypto);
                    upgrade_after_reply = upg;
                    ("200 OK", Some("application/octet-stream"), out)
                }
                ("POST", "/fp-setup") | ("POST", "/fp-setup2") => {
                    let resp = if let Some(out) = playfair.handle_fp_setup(&body) {
                        if let Some(m3) = playfair.m3 {
                            crypto.lock().fp_m3 = Some(m3);
                        }
                        out
                    } else {
                        Vec::new()
                    };
                    ("200 OK", Some("application/octet-stream"), resp)
                }
                ("SETUP", _) => {
                    let out = process_setup_request(
                        &body,
                        peer,
                        is_usb_direct_link,
                        &crypto,
                        &event_tx,
                    );
                    ("200 OK", Some("application/x-apple-binary-plist"), out)
                }
                ("GET_PARAMETER", _) => {
                    let body_txt = b"volume: 0.000000\r\n".to_vec();
                    ("200 OK", Some("text/parameters"), body_txt)
                }
                ("POST", "/command") => {
                    let mut empty = Vec::new();
                    let _ = plist::to_writer_binary(
                        &mut empty,
                        &plist::Value::Dictionary(plist::Dictionary::new()),
                    );
                    ("200 OK", Some("application/x-apple-binary-plist"), empty)
                }
                ("RECORD", _) | ("ANNOUNCE", _) | ("SET_PARAMETER", _) | ("POST", "/feedback") => {
                    ("200 OK", None, Vec::new())
                }
                ("FLUSH", _) | ("FLUSHBUFFERED", _) => {
                    audio.flush();
                    ("200 OK", None, Vec::new())
                }
                ("TEARDOWN", _) => {
                    let is_full_teardown = if let Ok(plist::Value::Dictionary(d)) =
                        plist::from_bytes::<plist::Value>(&body)
                    {
                        !d.contains_key("streams")
                    } else {
                        true
                    };
                    if is_full_teardown {
                        audio.flush();
                        if !is_usb_direct_link && current_usb_dock_airplay_hint().is_none() {
                            let _ = event_tx.send(BackendEvent::Disconnected);
                        }
                    }
                    ("200 OK", None, Vec::new())
                }
                _ => ("200 OK", None, Vec::new()),
            };

            let mut resp = format!(
                "{proto} {status}\r\nCSeq: {cseq}\r\nServer: AirTunes/{AIRPLAY2_SRCVERS}\r\n"
            );
            if method == "OPTIONS" {
                resp.push_str(
                    "Public: ANNOUNCE, SETUP, RECORD, PAUSE, FLUSH, FLUSHBUFFERED, TEARDOWN, OPTIONS, GET_PARAMETER, SET_PARAMETER, POST, GET\r\n",
                );
            }
            if method == "RECORD" {
                resp.push_str("Audio-Latency: 11025\r\n");
            }
            if let Some(ct) = content_type {
                resp.push_str(&format!("Content-Type: {ct}\r\n"));
            }
            resp.push_str(&format!("Content-Length: {}\r\n\r\n", resp_body.len()));

            let mut full_plain_resp = resp.into_bytes();
            full_plain_resp.extend_from_slice(&resp_body);

            if let Some(ref mut hc) = hap_cipher {
                let enc_out = hc.encrypt_response(&full_plain_resp)?;
                stream.write_all(&enc_out).await?;
            } else {
                stream.write_all(&full_plain_resp).await?;
            }
            stream.flush().await?;

            if let Some(k) = upgrade_after_reply {
                pending_hap_key = Some(k);
            }
        }
    }

    Ok(())
}

fn process_setup_request(
    body: &[u8],
    peer: SocketAddr,
    is_usb_direct_link: bool,
    crypto: &Mutex<AirPlaySessionCrypto>,
    event_tx: &Sender<BackendEvent>,
) -> Vec<u8> {
    let mut resp_dict = plist::Dictionary::new();
    let parsed = plist::from_bytes::<plist::Value>(body).ok();

    if let Some(plist::Value::Dictionary(ref req)) = parsed {
        let mut guard = crypto.lock();
        guard.peer_ip = Some(peer.ip());

        if let Some(name) = req.get("name").and_then(|v| v.as_string())
            && !name.trim().is_empty()
        {
            guard.sender_device_name = Some(name.trim().to_string());
        }
        if let Some(tp) = req.get("timingPort").and_then(|v| v.as_unsigned_integer())
            && tp > 0
            && tp <= 65535
        {
            guard.peer_timing_port = Some(tp as u16);
        }
        if let Some(eiv) = req.get("eiv").and_then(|v| v.as_data())
            && eiv.len() == 16
        {
            let mut iv = [0u8; 16];
            iv.copy_from_slice(eiv);
            guard.aes_iv = Some(iv);
        }
        if let Some(ekey) = req.get("ekey").and_then(|v| v.as_data()) {
            apply_fairplay_ekey(ekey, &mut guard);
        }
        if let Some(shk) = req.get("shk").and_then(|v| v.as_data())
            && shk.len() == 32
        {
            let mut k = [0u8; 32];
            k.copy_from_slice(shk);
            guard.shk_screen = Some(k);
            guard.shk_audio = Some(k);
        }

        if let Some(plist::Value::Array(req_streams)) = req.get("streams") {
            let mut out_streams = Vec::with_capacity(req_streams.len());
            for s in req_streams {
                let Some(sd) = s.as_dictionary() else {
                    continue;
                };
                let stype = sd
                    .get("type")
                    .and_then(|v| v.as_unsigned_integer())
                    .unwrap_or(0);

                if let Some(eiv) = sd.get("eiv").and_then(|v| v.as_data())
                    && eiv.len() == 16
                {
                    let mut iv = [0u8; 16];
                    iv.copy_from_slice(eiv);
                    guard.aes_iv = Some(iv);
                }
                if let Some(ekey) = sd.get("ekey").and_then(|v| v.as_data()) {
                    apply_fairplay_ekey(ekey, &mut guard);
                }
                if let Some(shk) = sd.get("shk").and_then(|v| v.as_data())
                    && shk.len() == 32
                {
                    let mut k = [0u8; 32];
                    k.copy_from_slice(shk);
                    if stype == 110 {
                        guard.shk_screen = Some(k);
                    } else {
                        guard.shk_audio = Some(k);
                    }
                }

                match stype {
                    110 => {
                        if let Some(id) = sd
                            .get("streamConnectionID")
                            .and_then(|v| v.as_unsigned_integer())
                        {
                            guard.stream_connection_id = id;
                        }
                        let mut vs = plist::Dictionary::new();
                        vs.insert("type".into(), plist::Value::Integer(110.into()));
                        vs.insert(
                            "dataPort".into(),
                            plist::Value::Integer(AIRPLAY_MIRROR_PORT.into()),
                        );
                        out_streams.push(plist::Value::Dictionary(vs));
                    }
                    96 | 100 | 103 => {
                        if let Some(af) = sd.get("audioFormat").and_then(|v| v.as_unsigned_integer())
                        {
                            guard.audio_format = af;
                        }
                        if let Some(ct) = sd.get("ct").and_then(|v| v.as_unsigned_integer()) {
                            guard.audio_ct = ct;
                        }
                        if let Some(sr) = sd.get("sr").and_then(|v| v.as_unsigned_integer())
                            && (8_000..=192_000).contains(&sr)
                        {
                            guard.audio_sample_rate = sr as u32;
                        }
                        if let Some(spf) = sd.get("spf").and_then(|v| v.as_unsigned_integer())
                            && (64..=8192).contains(&spf)
                        {
                            guard.audio_spf = spf as u32;
                        }
                        let mut aus = plist::Dictionary::new();
                        aus.insert("type".into(), plist::Value::Integer(stype.into()));
                        aus.insert(
                            "dataPort".into(),
                            plist::Value::Integer(AIRPLAY_AUDIO_PORT.into()),
                        );
                        aus.insert(
                            "controlPort".into(),
                            plist::Value::Integer(AIRPLAY_AUDIO_CONTROL_PORT.into()),
                        );
                        aus.insert(
                            "audioBufferSize".into(),
                            plist::Value::Integer(8_388_608u64.into()),
                        );
                        out_streams.push(plist::Value::Dictionary(aus));
                    }
                    _ => {}
                }
            }
            resp_dict.insert("streams".into(), plist::Value::Array(out_streams));
        } else {
            // Phase 1 session SETUP: return dedicated eventPort and timingPort
            resp_dict.insert(
                "eventPort".into(),
                plist::Value::Integer(AIRPLAY_EVENT_PORT.into()),
            );
            resp_dict.insert(
                "timingPort".into(),
                plist::Value::Integer(AIRPLAY_TIMING_PORT.into()),
            );
        }
    } else {
        resp_dict.insert(
            "eventPort".into(),
            plist::Value::Integer(AIRPLAY_EVENT_PORT.into()),
        );
        resp_dict.insert(
            "timingPort".into(),
            plist::Value::Integer(AIRPLAY_TIMING_PORT.into()),
        );
    }

    let hint = current_usb_dock_airplay_hint();
    let is_usb = is_usb_direct_link || hint.is_some();
    let dev_name = hint
        .map(|h| h.device_name)
        .or_else(|| crypto.lock().sender_device_name.clone())
        .unwrap_or_else(|| format!("AirPlay ({})", peer.ip()));
    let _ = event_tx.send(BackendEvent::Connected {
        device_name: dev_name,
        transport: if is_usb {
            ConnectionTransport::Usb
        } else {
            ConnectionTransport::AirPlay
        },
    });

    let mut out = Vec::new();
    let _ = plist::to_writer_binary(&mut out, &plist::Value::Dictionary(resp_dict));
    out
}

// ============================================================================
// NTP Timing Responder & Prober (UDP Port 7012)
// ============================================================================

fn current_ntp_timestamp_be() -> [u8; 8] {
    const NTP_UNIX_OFFSET: u64 = 2_208_988_800;
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = (dur.as_secs().wrapping_add(NTP_UNIX_OFFSET)) as u32;
    let frac = (((dur.subsec_nanos() as u64) << 32) / 1_000_000_000) as u32;
    let mut out = [0u8; 8];
    out[..4].copy_from_slice(&secs.to_be_bytes());
    out[4..].copy_from_slice(&frac.to_be_bytes());
    out
}

fn build_ntp_sync_request(seq: u16) -> [u8; 32] {
    let mut pkt = [0u8; 32];
    pkt[0] = 0x80;
    pkt[1] = 0xD2; // PT=210 | M
    pkt[2..4].copy_from_slice(&7u16.to_be_bytes());
    let now = current_ntp_timestamp_be();
    pkt[24..32].copy_from_slice(&now);
    // Embed sequence in bytes 6..8 when probing
    let _ = seq;
    pkt
}

fn handle_ntp_timing_packet(pkt: &[u8]) -> Option<[u8; 32]> {
    if pkt.len() < 32 {
        return None;
    }
    let pt = pkt[1] & 0x7F;
    // PT 82 (0x52 / 0xD2) = Timing Request -> reply with PT 83 (0xD3)
    if pt == 0x52 {
        let recv_ts = current_ntp_timestamp_be();
        let mut resp = [0u8; 32];
        resp[0] = 0x80;
        resp[1] = 0xD3;
        resp[2] = pkt[2];
        resp[3] = pkt[3];
        resp[8..16].copy_from_slice(&pkt[24..32]); // Reference = sender transmit timestamp
        resp[16..24].copy_from_slice(&recv_ts); // Receive timestamp
        resp[24..32].copy_from_slice(&current_ntp_timestamp_be()); // Transmit timestamp
        return Some(resp);
    }
    None
}

async fn run_host_timing_listener(
    crypto: Arc<Mutex<AirPlaySessionCrypto>>,
    stop_flag: Arc<AtomicBool>,
) {
    let Ok(sock) = UdpSocket::bind(("0.0.0.0", AIRPLAY_TIMING_PORT)).await else {
        return;
    };
    let mut buf = [0u8; 128];
    let mut seq = 1u16;
    let mut ticks = 0u32;
    while !stop_flag.load(Ordering::Relaxed) {
        match tokio::time::timeout(Duration::from_millis(250), sock.recv_from(&mut buf)).await {
            Ok(Ok((len, src))) => {
                if let Some(reply) = handle_ntp_timing_packet(&buf[..len]) {
                    let _ = sock.send_to(&reply, src).await;
                }
            }
            _ => {
                ticks = ticks.wrapping_add(1);
                if ticks % 6 == 1 {
                    let target = {
                        let g = crypto.lock();
                        g.peer_ip.zip(g.peer_timing_port)
                    };
                    if let Some((ip, p)) = target {
                        seq = seq.wrapping_add(1);
                        let req = build_ntp_sync_request(seq);
                        let _ = sock.send_to(&req, SocketAddr::new(ip, p)).await;
                    }
                }
            }
        }
    }
}

async fn run_ncm_timing_listener(
    mut rx: tokio::sync::mpsc::UnboundedReceiver<(SocketAddr, Vec<u8>)>,
    tx: NcmUdpSender,
    crypto: Arc<Mutex<AirPlaySessionCrypto>>,
    stop_flag: Arc<AtomicBool>,
) {
    let mut seq = 1u16;
    let mut ticks = 0u32;
    while !stop_flag.load(Ordering::Relaxed) {
        match tokio::time::timeout(Duration::from_millis(250), rx.recv()).await {
            Ok(Some((src, pkt))) => {
                if let Some(reply) = handle_ntp_timing_packet(&pkt) {
                    let _ = tx.send_to(src, reply.to_vec());
                }
            }
            Ok(None) => break,
            Err(_) => {
                ticks = ticks.wrapping_add(1);
                if ticks % 6 == 1 {
                    let target = {
                        let g = crypto.lock();
                        g.peer_ip.zip(g.peer_timing_port)
                    };
                    if let Some((ip, p)) = target {
                        seq = seq.wrapping_add(1);
                        let req = build_ntp_sync_request(seq);
                        let _ = tx.send_to(SocketAddr::new(ip, p), req.to_vec());
                    }
                }
            }
        }
    }
}

// ============================================================================
// Multi-Codec Mirroring Video (TCP 7100: HEVC `hvcC` + H.264 `avcC` + Cipher Lock)
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MirrorVideoCodec {
    Hevc,
    H264,
}

/// Parses an AirPlay Mirroring `payload_type == 1` codec configuration buffer into
/// `(codec, nal_length_size, annex_b_parameter_sets)`.
pub(crate) fn parse_mirror_video_config(payload: &[u8]) -> Option<(MirrorVideoCodec, usize, Vec<u8>)> {
    if payload.len() < 7 {
        return None;
    }

    // 1. Check for embedded QuickTime / ISO BMFF `hvcC` or `avcC` atom tags
    if let Some(pos) = find_subsequence(payload, b"hvcC")
        && pos + 4 + 23 <= payload.len()
        && let Some((len_sz, annex_b)) = parse_hvcc_record(&payload[pos + 4..])
    {
        return Some((MirrorVideoCodec::Hevc, len_sz, annex_b));
    }
    if let Some(pos) = find_subsequence(payload, b"avcC")
        && pos + 4 + 7 <= payload.len()
    {
        let slice = &payload[pos + 4..];
        let len_sz = ((slice[4] & 0x03) as usize) + 1;
        let annex_b = parse_avcc_config_to_annex_b(slice);
        if !annex_b.is_empty() {
            return Some((MirrorVideoCodec::H264, len_sz, annex_b));
        }
    }

    // 2. Distinguish raw `AVCDecoderConfigurationRecord` vs raw `HEVCDecoderConfigurationRecord`
    // In AVCDecoderConfigurationRecord: byte[0]==1, byte[4] top 6 bits == 0b111111 (0xFC),
    // byte[5] top 3 bits == 0b111 (0xE0), and SPS NAL type (byte[8] & 0x1F) == 7.
    let looks_like_avcc = payload[0] == 1
        && payload.len() >= 9
        && (payload[4] & 0xFC) == 0xFC
        && (payload[5] & 0xE0) == 0xE0
        && (payload[5] & 0x1F) >= 1
        && (payload[8] & 0x1F) == 7;

    if looks_like_avcc {
        let len_sz = ((payload[4] & 0x03) as usize) + 1;
        let annex_b = parse_avcc_config_to_annex_b(payload);
        if !annex_b.is_empty() {
            return Some((MirrorVideoCodec::H264, len_sz, annex_b));
        }
    }

    if let Some((len_sz, annex_b)) = parse_hvcc_record(payload) {
        return Some((MirrorVideoCodec::Hevc, len_sz, annex_b));
    }

    let annex_b = parse_avcc_config_to_annex_b(payload);
    if !annex_b.is_empty() {
        let len_sz = ((payload[4] & 0x03) as usize) + 1;
        return Some((MirrorVideoCodec::H264, len_sz, annex_b));
    }

    None
}

fn parse_hvcc_record(data: &[u8]) -> Option<(usize, Vec<u8>)> {
    if data.len() < 23 || data[0] != 1 {
        return None;
    }
    let nal_len_size = ((data[21] & 0x03) as usize) + 1;
    let num_arrays = data[22] as usize;
    if num_arrays == 0 || num_arrays > 16 {
        return None;
    }
    let mut pos = 23usize;
    let mut out = Vec::with_capacity(128);
    for _ in 0..num_arrays {
        if pos + 3 > data.len() {
            return None;
        }
        let nal_type = data[pos] & 0x3F;
        if !matches!(nal_type, 32..=35 | 39 | 40) {
            return None;
        }
        let num_nalus = u16::from_be_bytes([data[pos + 1], data[pos + 2]]) as usize;
        pos += 3;
        for _ in 0..num_nalus {
            if pos + 2 > data.len() {
                return None;
            }
            let nlen = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
            pos += 2;
            if nlen == 0 || pos + nlen > data.len() {
                return None;
            }
            out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
            out.extend_from_slice(&data[pos..pos + nlen]);
            pos += nlen;
        }
    }
    if out.is_empty() {
        None
    } else {
        Some((nal_len_size, out))
    }
}

fn is_valid_length_prefixed_nals(buf: &[u8], nal_len_size: usize) -> bool {
    if buf.len() <= nal_len_size {
        return false;
    }
    let mut pos = 0usize;
    let mut count = 0usize;
    while pos + nal_len_size <= buf.len() {
        let nlen = match nal_len_size {
            4 => u32::from_be_bytes([buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]]) as usize,
            2 => u16::from_be_bytes([buf[pos], buf[pos + 1]]) as usize,
            1 => buf[pos] as usize,
            _ => return false,
        };
        pos += nal_len_size;
        if nlen == 0 || pos + nlen > buf.len() {
            return false;
        }
        // ISO/IEC 14496-10 & 23008-2: forbidden_zero_bit (bit 7 of first NAL header byte) MUST be 0
        if (buf[pos] & 0x80) != 0 {
            return false;
        }
        pos += nlen;
        count += 1;
    }
    count >= 1 && pos == buf.len()
}

fn length_prefixed_nals_to_annex_b(data: &[u8], nal_len_size: usize) -> Vec<u8> {
    if nal_len_size == 4 {
        return avcc_to_annex_b(data);
    }
    let mut out = Vec::with_capacity(data.len() + 32);
    let mut pos = 0usize;
    while pos + nal_len_size <= data.len() {
        let len = match nal_len_size {
            2 => u16::from_be_bytes([data[pos], data[pos + 1]]) as usize,
            1 => data[pos] as usize,
            _ => break,
        };
        pos += nal_len_size;
        if len == 0 || pos + len > data.len() {
            break;
        }
        out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
        out.extend_from_slice(&data[pos..pos + len]);
        pos += len;
    }
    out
}

#[allow(clippy::large_enum_variant)]
enum LockedScreenCipher {
    Plain,
    AesCtr {
        cipher: Aes128Ctr,
        block_pad_16: Option<bool>,
        prev_rem_16: usize,
    },
    ChaCha {
        cipher: ChaCha20Poly1305,
        seq: u64,
        header_nonce: bool,
    },
}

impl LockedScreenCipher {
    fn autodetect_and_decrypt(
        state: &AirPlaySessionCrypto,
        header: &[u8; 128],
        payload: &mut Vec<u8>,
        nal_len_size: usize,
    ) -> Option<Self> {
        if is_valid_length_prefixed_nals(payload, nal_len_size) {
            return Some(Self::Plain);
        }

        let sid = state.stream_connection_id;
        let mut aes_candidates: Vec<([u8; 16], [u8; 16])> = Vec::new();

        // 1. FairPlay v3 / Legacy / Shared-key derived AirPlayStreamKey + AirPlayStreamIV
        // Note: In AirPlay Mirroring (FairPlay v3), BOTH AirPlayStreamKey and AirPlayStreamIV
        // hash the 16-byte eaes_key (`(&k, &k)`), NOT `eiv`!
        if let Some(k) = state.aes_key {
            aes_candidates.push(derive_airplay_mirror_key(&k, &k, sid));
            if let Some(iv) = state.aes_iv {
                aes_candidates.push(derive_airplay_mirror_key(&k, &iv, sid));
                aes_candidates.push((k, iv));
            }
        }
        if let Some(fp_k) = state.fp_aes_key {
            if let Some(vk) = state.verify_shared_key {
                let eaes = derive_fairplay_eaes_key(&fp_k, &vk);
                aes_candidates.push(derive_airplay_mirror_key(&eaes, &eaes, sid));
                if let Some(iv) = state.aes_iv {
                    aes_candidates.push(derive_airplay_mirror_key(&eaes, &iv, sid));
                }
            }
            aes_candidates.push(derive_airplay_mirror_key(&fp_k, &fp_k, sid));
            if let Some(iv) = state.aes_iv {
                aes_candidates.push(derive_airplay_mirror_key(&fp_k, &iv, sid));
                aes_candidates.push((fp_k, iv));
            }
        }
        if let Some(shk) = state.shk_screen {
            let mut k16 = [0u8; 16];
            let mut iv16 = [0u8; 16];
            k16.copy_from_slice(&shk[..16]);
            iv16.copy_from_slice(&shk[16..32]);
            aes_candidates.push(derive_airplay_mirror_key_bytes(&shk, &shk, sid));
            aes_candidates.push(derive_airplay_mirror_key(&k16, &iv16, sid));
            aes_candidates.push((k16, state.aes_iv.unwrap_or(iv16)));
        }

        // 2. CoreUtils APKeyHolderCoreUtils derivations from SRP / Pair-Verify shared secret
        let mut shared_secrets: Vec<Vec<u8>> = Vec::new();
        if let Some(ref sk) = state.srp_shared_key {
            shared_secrets.push(sk.clone());
        }
        if let Some(vk) = state.verify_shared_key {
            shared_secrets.push(vk.to_vec());
        }

        for secret in &shared_secrets {
            // Standard AirPlay 2 CoreUtils eaes derivation: SHA-512("AirPlayStreamKey{sid}" || eaes)
            let eaes = hkdf_sha512_32(
                Some(b"DataStream-Salt"),
                secret,
                format!("DataStream-Output-Encryption-Key{sid}").as_bytes(),
            );
            aes_candidates.push(derive_airplay_mirror_key_bytes(&eaes, &eaes, sid));
            let mut ek16 = [0u8; 16];
            let mut eiv16 = [0u8; 16];
            ek16.copy_from_slice(&eaes[..16]);
            eiv16.copy_from_slice(&eaes[16..32]);
            aes_candidates.push((ek16, eiv16));

            let eaes2 = hkdf_sha512_32(
                Some(format!("DataStream-Salt{sid}").as_bytes()),
                secret,
                b"DataStream-Output-Encryption-Key",
            );
            let mut ek2 = [0u8; 16];
            let mut eiv2 = [0u8; 16];
            ek2.copy_from_slice(&eaes2[..16]);
            eiv2.copy_from_slice(&eaes2[16..32]);
            aes_candidates.push((ek2, eiv2));
            aes_candidates.push(derive_airplay_mirror_key_bytes(&eaes2, &eaes2, sid));

            aes_candidates.push(derive_airplay_mirror_key_bytes(secret, secret, sid));
            if secret.len() >= 16 {
                let mut sk16 = [0u8; 16];
                sk16.copy_from_slice(&secret[..16]);
                aes_candidates.push(derive_airplay_mirror_key(&sk16, &sk16, sid));
            }
        }

        for (dk, div) in aes_candidates {
            let mut c = Aes128Ctr::new(&dk.into(), &div.into());
            let mut trial = payload.clone();
            c.apply_keystream(&mut trial);
            if is_valid_length_prefixed_nals(&trial, nal_len_size) {
                let rem = trial.len() % 16;
                *payload = trial;
                return Some(Self::AesCtr {
                    cipher: c,
                    block_pad_16: None,
                    prev_rem_16: rem,
                });
            }
        }

        // 3. ChaCha20-Poly1305 screen stream (`aprscreen_SetSecurityInfoChaCha` with 16-byte tag)
        if payload.len() > 16 + nal_len_size {
            let mut chacha_keys: Vec<[u8; 32]> = Vec::new();
            if let Some(shk) = state.shk_screen {
                chacha_keys.push(shk);
            }
            for secret in &shared_secrets {
                chacha_keys.push(hkdf_sha512_32(
                    Some(b"DataStream-Salt"),
                    secret,
                    format!("DataStream-Output-Encryption-Key{sid}").as_bytes(),
                ));
                chacha_keys.push(hkdf_sha512_32(
                    Some(b"DataStream-Salt"),
                    secret,
                    b"DataStream-Output-Encryption-Key",
                ));
            }
            for ck in chacha_keys {
                let chacha = ChaCha20Poly1305::new((&ck).into());
                for (header_nonce, nonce) in [
                    (false, [0u8; 12]),
                    (true, {
                        let mut n = [0u8; 12];
                        n[4..12].copy_from_slice(&header[8..16]);
                        n
                    }),
                ] {
                    if let Ok(plain) = chacha.decrypt(
                        Nonce::from_slice(&nonce),
                        Payload {
                            msg: payload.as_slice(),
                            aad: &[],
                        },
                    ) && is_valid_length_prefixed_nals(&plain, nal_len_size)
                    {
                        *payload = plain;
                        return Some(Self::ChaCha {
                            cipher: chacha,
                            seq: 1,
                            header_nonce,
                        });
                    }
                }
            }
        }

        None
    }

    fn decrypt_next(
        &mut self,
        header: &[u8; 128],
        payload: &mut Vec<u8>,
        nal_len_size: usize,
    ) -> bool {
        match self {
            Self::Plain => true,
            Self::AesCtr {
                cipher,
                block_pad_16,
                prev_rem_16,
            } => {
                let pad_needed = (16 - (*prev_rem_16 % 16)) % 16;
                match *block_pad_16 {
                    Some(true) => {
                        if pad_needed > 0 {
                            let mut dummy = [0u8; 16];
                            cipher.apply_keystream(&mut dummy[..pad_needed]);
                        }
                        cipher.apply_keystream(payload);
                    }
                    Some(false) => {
                        cipher.apply_keystream(payload);
                    }
                    None if pad_needed == 0 => {
                        cipher.apply_keystream(payload);
                    }
                    None => {
                        // First frame after a non-16-byte-multiple payload: auto-lock continuous vs 16B-padded CTR!
                        let mut c_cont = cipher.clone();
                        let mut trial_cont = payload.clone();
                        c_cont.apply_keystream(&mut trial_cont);
                        if is_valid_length_prefixed_nals(&trial_cont, nal_len_size) {
                            *cipher = c_cont;
                            *block_pad_16 = Some(false);
                            *payload = trial_cont;
                        } else {
                            let mut dummy = [0u8; 16];
                            cipher.apply_keystream(&mut dummy[..pad_needed]);
                            cipher.apply_keystream(payload);
                            *block_pad_16 = Some(true);
                        }
                    }
                }
                *prev_rem_16 = payload.len() % 16;
                true
            }
            Self::ChaCha {
                cipher,
                seq,
                header_nonce,
            } => {
                let mut nonce = [0u8; 12];
                if *header_nonce {
                    nonce[4..12].copy_from_slice(&header[8..16]);
                } else {
                    nonce[4..12].copy_from_slice(&seq.to_le_bytes());
                }
                *seq += 1;
                if let Ok(plain) = cipher.decrypt(
                    Nonce::from_slice(&nonce),
                    Payload {
                        msg: payload.as_slice(),
                        aad: &[],
                    },
                ) {
                    *payload = plain;
                    true
                } else {
                    false
                }
            }
        }
    }
}

enum ActiveMirrorDecoder {
    InProc(crate::avcodec_dec::InProcessVideoDecoder),
    Pipe(HevcPipeDecoder),
    OpenH264(H264Decoder),
}

impl ActiveMirrorDecoder {
    fn spawn(codec: MirrorVideoCodec, frames: &Arc<FrameStore>, transport_label: &str) -> Result<Self> {
        let is_h264 = codec == MirrorVideoCodec::H264;
        if let Ok(dec) = crate::avcodec_dec::InProcessVideoDecoder::spawn(
            Arc::clone(frames),
            transport_label.to_string(),
            is_h264,
            false,
            None,
        ) {
            return Ok(Self::InProc(dec));
        }

        match codec {
            MirrorVideoCodec::Hevc => {
                let dec = HevcPipeDecoder::spawn(Arc::clone(frames), transport_label.to_string())?;
                Ok(Self::Pipe(dec))
            }
            MirrorVideoCodec::H264 => {
                if let Ok(dec) =
                    HevcPipeDecoder::spawn_h264(Arc::clone(frames), transport_label.to_string(), false)
                {
                    Ok(Self::Pipe(dec))
                } else {
                    Ok(Self::OpenH264(H264Decoder::new()?))
                }
            }
        }
    }

    fn push_annex_b(
        &mut self,
        annex_b: Vec<u8>,
        frames: &Arc<FrameStore>,
        transport_label: &str,
    ) -> Result<()> {
        match self {
            Self::InProc(dec) => dec.push_nal_reliable(annex_b),
            Self::Pipe(pipe) => pipe.push_nal_reliable(annex_b),
            Self::OpenH264(dec) => {
                if let Some(frame) = dec.decode_annex_b(&annex_b) {
                    frames.push_frame(frame, "H.264", transport_label);
                }
                Ok(())
            }
        }
    }
}

async fn run_host_mirror_listener(
    frames: Arc<FrameStore>,
    crypto: Arc<Mutex<AirPlaySessionCrypto>>,
    event_tx: Sender<BackendEvent>,
    stop_flag: Arc<AtomicBool>,
) {
    let listener = match TcpListener::bind(("0.0.0.0", AIRPLAY_MIRROR_PORT)).await {
        Ok(l) => l,
        Err(e) => {
            warn!("Failed to bind AirPlay mirror port {AIRPLAY_MIRROR_PORT}: {e}");
            return;
        }
    };

    while !stop_flag.load(Ordering::Relaxed) {
        if let Ok(Ok((stream, peer))) =
            tokio::time::timeout(Duration::from_millis(300), listener.accept()).await
        {
            handle_mirror_stream(
                stream,
                peer,
                false,
                None,
                Arc::clone(&frames),
                Arc::clone(&crypto),
                event_tx.clone(),
                Arc::clone(&stop_flag),
            )
            .await;
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_mirror_stream<S>(
    mut stream: S,
    peer: SocketAddr,
    is_usb_direct_link: bool,
    explicit_device_name: Option<String>,
    frames: Arc<FrameStore>,
    crypto: Arc<Mutex<AirPlaySessionCrypto>>,
    event_tx: Sender<BackendEvent>,
    stop_flag: Arc<AtomicBool>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    let hint = current_usb_dock_airplay_hint();
    let is_usb = is_usb_direct_link || hint.is_some();
    let transport_label = if is_usb {
        "USB Dock Connector 60fps"
    } else {
        "Wi-Fi AirPlay"
    };
    let status_badge = if is_usb {
        "Dock Connector (View + Audio)"
    } else {
        "AirPlay View-Only"
    };
    let dev_name = explicit_device_name
        .or_else(|| hint.map(|h| h.device_name))
        .or_else(|| crypto.lock().sender_device_name.clone())
        .unwrap_or_else(|| format!("AirPlay ({})", peer.ip()));

    info!("AirPlay mirroring stream connected from {peer} ({transport_label})");
    frames.set_control_status(false, status_badge);
    frames.report_cvo_rotation(Rotation::Deg0);
    let _ = event_tx.send(BackendEvent::Connected {
        device_name: dev_name,
        transport: if is_usb {
            ConnectionTransport::Usb
        } else {
            ConnectionTransport::AirPlay
        },
    });

    let mut codec = MirrorVideoCodec::H264;
    let mut nal_len_size = 4usize;
    let mut cached_params = Vec::new();
    let mut prepend_params_next = false;
    let mut decoder: Option<ActiveMirrorDecoder> = None;
    let mut screen_cipher: Option<LockedScreenCipher> = None;

    let mut header = [0u8; 128];
    while !stop_flag.load(Ordering::Relaxed) {
        if stream.read_exact(&mut header).await.is_err() {
            break;
        }
        let payload_size =
            u32::from_le_bytes([header[0], header[1], header[2], header[3]]) as usize;
        let payload_type = u16::from_le_bytes([header[4], header[5]]) & 0xFF;

        if payload_size == 0 {
            continue;
        }
        if payload_size > 16 * 1024 * 1024 {
            warn!("Invalid AirPlay mirror payload size {payload_size}B; closing stream");
            break;
        }

        let mut payload = vec![0u8; payload_size];
        if stream.read_exact(&mut payload).await.is_err() {
            break;
        }
        frames.record_received_bytes(128 + payload_size);

        match payload_type {
            // Codec configuration (`hvcC` HEVC or `avcC` H.264)
            1 => {
                if let Some((new_codec, len_sz, annex_b_params)) =
                    parse_mirror_video_config(&payload)
                {
                    let codec_changed = decoder.is_none()
                        || new_codec != codec
                        || annex_b_params != cached_params;
                    codec = new_codec;
                    nal_len_size = len_sz.clamp(1, 4);
                    cached_params = annex_b_params;
                    prepend_params_next = true;

                    if codec_changed {
                        frames.report_cvo_rotation(Rotation::Deg0);
                        match ActiveMirrorDecoder::spawn(codec, &frames, transport_label) {
                            Ok(d) => {
                                info!(
                                    "AirPlay mirror video decoder ready: {:?} (nal_len={})",
                                    codec, nal_len_size
                                );
                                decoder = Some(d);
                            }
                            Err(e) => {
                                warn!("Failed to initialize {:?} mirror decoder: {e}", codec);
                            }
                        }
                    }
                }
            }
            // Video frame (AVCC / HVCC length-prefixed NAL units)
            0 => {
                if screen_cipher.is_none() {
                    let snap = crypto.lock().clone();
                    screen_cipher = LockedScreenCipher::autodetect_and_decrypt(
                        &snap,
                        &header,
                        &mut payload,
                        nal_len_size,
                    );
                    if screen_cipher.is_none() {
                        warn!("Unable to match AirPlay screen stream key on initial frame");
                        continue;
                    }
                } else if let Some(ref mut sc) = screen_cipher
                    && !sc.decrypt_next(&header, &mut payload, nal_len_size)
                {
                    continue;
                }

                if decoder.is_none() {
                    decoder = ActiveMirrorDecoder::spawn(codec, &frames, transport_label).ok();
                }

                let frame_nals = length_prefixed_nals_to_annex_b(&payload, nal_len_size);
                if frame_nals.is_empty() {
                    continue;
                }

                let annex_b = if prepend_params_next && !cached_params.is_empty() {
                    prepend_params_next = false;
                    let mut combined =
                        Vec::with_capacity(cached_params.len() + frame_nals.len() + 8);
                    combined.extend_from_slice(&cached_params);
                    combined.extend_from_slice(&frame_nals);
                    combined
                } else {
                    frame_nals
                };

                let is_hevc = matches!(codec, MirrorVideoCodec::Hevc);
                let is_kf = annex_b_has_idr(&annex_b, is_hevc);
                frames
                    .replay_buffer()
                    .push_video_au(&annex_b, is_kf, is_hevc, &cached_params);

                if let Some(ref mut dec) = decoder
                    && dec.push_annex_b(annex_b, &frames, transport_label).is_err()
                {
                    decoder = ActiveMirrorDecoder::spawn(codec, &frames, transport_label).ok();
                    prepend_params_next = true;
                }
            }
            _ => {}
        }
    }

    info!("AirPlay mirroring stream from {peer} ended");
    if !is_usb_direct_link && current_usb_dock_airplay_hint().is_none() {
        let _ = event_tx.send(BackendEvent::Disconnected);
    }
}

fn annex_b_has_idr(data: &[u8], is_hevc: bool) -> bool {
    let mut i = 0usize;
    while i + 4 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            let nal_pos = if data[i + 2] == 1 {
                Some(i + 3)
            } else if data[i + 2] == 0 && data[i + 3] == 1 {
                Some(i + 4)
            } else {
                None
            };
            if let Some(p) = nal_pos
                && p < data.len()
            {
                let b = data[p];
                let idr = if is_hevc {
                    let t = (b >> 1) & 0x3F;
                    (16..=21).contains(&t)
                } else {
                    (b & 0x1F) == 5
                };
                if idr {
                    return true;
                }
                i = p + 1;
                continue;
            }
        }
        i += 1;
    }
    false
}

// ============================================================================
// Multi-Codec Audio (UDP 7010: ChaCha20-Poly1305 / AES-CBC / Plain + PCM / AAC-ELD)
// ============================================================================

struct AirPlayAacPipe {
    sock: StdUdpSocket,
    port: u16,
    child: Child,
    sdp_path: PathBuf,
    sample_rate: u32,
}

impl AirPlayAacPipe {
    fn spawn(
        sample_rate: u32,
        audio: Arc<AudioPlayer>,
        frames: Arc<FrameStore>,
        stop_flag: Arc<AtomicBool>,
    ) -> Option<Self> {
        let probe = StdUdpSocket::bind("127.0.0.1:0").ok()?;
        let rtp_port = probe.local_addr().ok()?.port();
        drop(probe);

        // ISO/IEC 14496-3 AudioSpecificConfig for ER AAC-ELD (AOT 39), stereo, 480-sample frame:
        // 48000 Hz (sfi=3) -> F8E65000; 44100 Hz (sfi=4) -> F8E85000
        let (eff_sr, asc_hex) = if sample_rate == 48_000 {
            (48_000u32, "F8E65000")
        } else {
            (44_100u32, "F8E85000")
        };

        let sdp = format!(
            "v=0\r\n\
             o=- 0 0 IN IP4 127.0.0.1\r\n\
             s=ScreenX AirPlay Audio\r\n\
             c=IN IP4 127.0.0.1\r\n\
             t=0 0\r\n\
             m=audio {rtp_port} RTP/AVP 96\r\n\
             a=rtpmap:96 mpeg4-generic/{eff_sr}/2\r\n\
             a=fmtp:96 streamtype=5; profile-level-id=1; mode=AAC-hbr; sizelength=13; indexlength=3; indexdeltalength=3; config={asc_hex}\r\n"
        );
        let sdp_path = std::env::temp_dir().join(format!("screenx_ap_audio_{rtp_port}.sdp"));
        std::fs::write(&sdp_path, sdp).ok()?;

        let mut cmd = Command::new("ffmpeg");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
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
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;

        let mut stdout = child.stdout.take()?;
        std::thread::Builder::new()
            .name("airplay-audio-pcm".into())
            .spawn(move || {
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
                                for f4 in raw_buf[..aligned].as_chunks::<4>().0 {
                                    pcm.push(i16::from_le_bytes([f4[0], f4[1]]));
                                    pcm.push(i16::from_le_bytes([f4[2], f4[3]]));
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

        let sock = StdUdpSocket::bind("127.0.0.1:0").ok()?;
        Some(Self {
            sock,
            port: rtp_port,
            child,
            sdp_path,
            sample_rate: eff_sr,
        })
    }

    fn forward_aac_au(&self, rtp_hdr_12: &[u8], au: &[u8]) {
        if au.is_empty() || au.len() >= 8192 || rtp_hdr_12.len() < 12 {
            return;
        }
        let mut rfc3640 = Vec::with_capacity(16 + au.len());
        rfc3640.push(0x80);
        rfc3640.push(96 | (rtp_hdr_12[1] & 0x80));
        rfc3640.extend_from_slice(&rtp_hdr_12[2..12]);
        let au_hdr: u16 = ((au.len() as u16) << 3) & 0xFFF8;
        rfc3640.extend_from_slice(&16u16.to_be_bytes());
        rfc3640.extend_from_slice(&au_hdr.to_be_bytes());
        rfc3640.extend_from_slice(au);
        let _ = self.sock.send_to(&rfc3640, ("127.0.0.1", self.port));
    }
}

impl Drop for AirPlayAacPipe {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.sdp_path);
    }
}

fn decrypt_airplay_audio_rtp(pkt: &[u8], state: &AirPlaySessionCrypto) -> Option<Vec<u8>> {
    if pkt.len() <= 12 {
        return None;
    }
    let rtp_hdr = &pkt[..12];
    let body = &pkt[12..];

    // 1. AirPlay 2 ChaCha20-Poly1305 RTP packet (`shk` 32B: [12B RTP][ciphertext][16B tag][8B nonce])
    if let Some(shk) = state.shk_audio
        && body.len() > 24
    {
        let cipher = ChaCha20Poly1305::new((&shk).into());
        let ct_and_tag = &body[..body.len() - 8];
        let mut nonce = [0u8; 12];
        nonce[4..12].copy_from_slice(&body[body.len() - 8..]);

        for aad in [&rtp_hdr[4..12], rtp_hdr, &[][..]] {
            if let Ok(plain) = cipher.decrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: ct_and_tag,
                    aad,
                },
            ) {
                return Some(plain);
            }
        }
    }

    // 2. FairPlay / Legacy AES-128-CBC RTP audio (blocks of 16 bytes, trailing <16 remainder unencrypted)
    let cbc_key = state
        .fp_aes_key
        .map(|fp_k| {
            if let Some(vk) = state.verify_shared_key {
                derive_fairplay_eaes_key(&fp_k, &vk)
            } else {
                fp_k
            }
        })
        .or(state.aes_key);
    if let (Some(k), Some(iv)) = (cbc_key, state.aes_iv) {
        let mut out = body.to_vec();
        let aligned = (out.len() / 16) * 16;
        if aligned >= 16 {
            let mut dec = Aes128CbcDec::new(&k.into(), &iv.into());
            for blk in out[..aligned].as_chunks_mut::<16>().0 {
                let arr: &mut aes::cipher::generic_array::GenericArray<u8, _> = blk.as_mut_slice().into();
                dec.decrypt_block_mut(arr);
            }
        }
        return Some(out);
    }

    // 3. Unencrypted RTP payload
    Some(body.to_vec())
}

fn handle_incoming_audio_packet(
    pkt: &[u8],
    crypto: &Mutex<AirPlaySessionCrypto>,
    aac_pipe: &mut Option<AirPlayAacPipe>,
    audio: &Arc<AudioPlayer>,
    frames: &Arc<FrameStore>,
    stop_flag: &Arc<AtomicBool>,
) {
    if pkt.len() <= 12 {
        return;
    }
    let pt = pkt[1] & 0x7F;
    // Skip RTCP packets (SR/RR/sync: 200..215 -> masked 72..87)
    if (72..=95).contains(&pt) && pt != 96 {
        return;
    }

    let snap = crypto.lock().clone();
    let Some(plain) = decrypt_airplay_audio_rtp(pkt, &snap) else {
        return;
    };
    if plain.is_empty() {
        return;
    }

    let is_pcm = pt == 10 || pt == 11 || snap.audio_ct == 1;
    if is_pcm {
        if plain.len() >= 4 && plain.len().is_multiple_of(2) {
            let mut pcm = Vec::with_capacity(plain.len() / 2);
            for pair in plain.as_chunks::<2>().0 {
                pcm.push(i16::from_be_bytes(*pair));
            }
            audio.push_pcm_i16_stereo_at_rate(&pcm, snap.audio_sample_rate.max(44_100));
            frames.set_audio_active(true);
        }
        return;
    }

    // AAC-ELD / AAC-LC (`ct == 8` or `ct == 4`, standard AirPlay Mirroring audio)
    let want_sr = snap.audio_sample_rate.max(44_100);
    let need_respawn = aac_pipe
        .as_ref()
        .map(|p| p.sample_rate != want_sr)
        .unwrap_or(true);
    if need_respawn {
        *aac_pipe = AirPlayAacPipe::spawn(
            want_sr,
            Arc::clone(audio),
            Arc::clone(frames),
            Arc::clone(stop_flag),
        );
    }
    if let Some(pipe) = aac_pipe.as_ref() {
        pipe.forward_aac_au(&pkt[..12], &plain);
    }
}

async fn run_host_audio_listener(
    audio: Arc<AudioPlayer>,
    frames: Arc<FrameStore>,
    crypto: Arc<Mutex<AirPlaySessionCrypto>>,
    stop_flag: Arc<AtomicBool>,
) {
    let Ok(socket) = UdpSocket::bind(("0.0.0.0", AIRPLAY_AUDIO_PORT)).await else {
        warn!("Failed to bind AirPlay audio port {AIRPLAY_AUDIO_PORT}");
        return;
    };

    let mut aac_pipe: Option<AirPlayAacPipe> = None;
    let mut pkt = vec![0u8; 4096];
    while !stop_flag.load(Ordering::Relaxed) {
        match tokio::time::timeout(Duration::from_millis(300), socket.recv_from(&mut pkt)).await {
            Ok(Ok((len, _))) if len > 12 => {
                handle_incoming_audio_packet(
                    &pkt[..len],
                    &crypto,
                    &mut aac_pipe,
                    &audio,
                    &frames,
                    &stop_flag,
                );
            }
            _ => {}
        }
    }
}

async fn run_ncm_audio_listener(
    mut rx: tokio::sync::mpsc::UnboundedReceiver<(SocketAddr, Vec<u8>)>,
    audio: Arc<AudioPlayer>,
    frames: Arc<FrameStore>,
    crypto: Arc<Mutex<AirPlaySessionCrypto>>,
    stop_flag: Arc<AtomicBool>,
) {
    let mut aac_pipe: Option<AirPlayAacPipe> = None;
    while !stop_flag.load(Ordering::Relaxed) {
        match tokio::time::timeout(Duration::from_millis(300), rx.recv()).await {
            Ok(Some((_, pkt))) if pkt.len() > 12 => {
                handle_incoming_audio_packet(
                    &pkt,
                    &crypto,
                    &mut aac_pipe,
                    &audio,
                    &frames,
                    &stop_flag,
                );
            }
            Ok(None) => break,
            _ => {}
        }
    }
}

// ============================================================================
// AirPlay 2 `/info` Binary Plist & Crypto Key Derivation Helpers
// ============================================================================

pub(crate) fn build_airplay_info_plist(mac: &str, name: &str, max_dim: u32) -> Vec<u8> {
    let dim = max_dim.clamp(1080, 3840) as u64;
    let pk_bytes = airplay_public_key_bytes(name).to_vec();

    let mut dict = plist::Dictionary::new();
    dict.insert("deviceID".into(), plist::Value::String(mac.to_string()));
    dict.insert("macAddress".into(), plist::Value::String(mac.to_string()));
    dict.insert("name".into(), plist::Value::String(name.to_string()));
    dict.insert("model".into(), plist::Value::String(AIRPLAY2_MODEL.into()));
    dict.insert(
        "sourceVersion".into(),
        plist::Value::String(AIRPLAY2_SRCVERS.into()),
    );
    dict.insert("protocolVersion".into(), plist::Value::String("1.1".into()));
    dict.insert(
        "features".into(),
        plist::Value::Integer(AIRPLAY2_FEATURES_U64.into()),
    );
    dict.insert(
        "statusFlags".into(),
        plist::Value::Integer(AIRPLAY2_FLAGS_U64.into()),
    );
    dict.insert("vv".into(), plist::Value::Integer(2.into()));
    dict.insert(
        "pi".into(),
        plist::Value::String(AIRPLAY2_PI_UUID.into()),
    );
    dict.insert(
        "psi".into(),
        plist::Value::String(AIRPLAY2_PI_UUID.into()),
    );
    dict.insert("pk".into(), plist::Value::Data(pk_bytes));
    dict.insert("keepAliveLowPower".into(), plist::Value::Integer(1.into()));
    dict.insert(
        "keepAliveSendStatsAsBody".into(),
        plist::Value::Integer(1.into()),
    );

    // Supported audio formats (PCM + ALAC + AAC-LC + AAC-ELD 44.1/48 kHz)
    let mut af100 = plist::Dictionary::new();
    af100.insert("type".into(), plist::Value::Integer(100.into()));
    af100.insert(
        "audioInputFormats".into(),
        plist::Value::Integer(0x03FF_FFFCu64.into()),
    );
    af100.insert(
        "audioOutputFormats".into(),
        plist::Value::Integer(0x03FF_FFFCu64.into()),
    );
    let mut af101 = plist::Dictionary::new();
    af101.insert("type".into(), plist::Value::Integer(101.into()));
    af101.insert(
        "audioInputFormats".into(),
        plist::Value::Integer(0x03FF_FFFCu64.into()),
    );
    af101.insert(
        "audioOutputFormats".into(),
        plist::Value::Integer(0x03FF_FFFCu64.into()),
    );
    dict.insert(
        "audioFormats".into(),
        plist::Value::Array(vec![
            plist::Value::Dictionary(af100),
            plist::Value::Dictionary(af101),
        ]),
    );

    let mut lat100 = plist::Dictionary::new();
    lat100.insert("type".into(), plist::Value::Integer(100.into()));
    lat100.insert("audioType".into(), plist::Value::String("default".into()));
    lat100.insert("inputLatencyMicros".into(), plist::Value::Integer(0.into()));
    lat100.insert("outputLatencyMicros".into(), plist::Value::Integer(0.into()));
    let mut lat101 = lat100.clone();
    lat101.insert("type".into(), plist::Value::Integer(101.into()));
    dict.insert(
        "audioLatencies".into(),
        plist::Value::Array(vec![
            plist::Value::Dictionary(lat100),
            plist::Value::Dictionary(lat101),
        ]),
    );

    // Square max_dim x max_dim bounding box with rotation=true lets iOS stream native Retina
    // in both Portrait (e.g. 1180x2556) and Landscape (e.g. 2556x1180) at 60fps!
    let mut display = plist::Dictionary::new();
    display.insert("uuid".into(), plist::Value::String(AIRPLAY2_DISPLAY_UUID.into()));
    display.insert("width".into(), plist::Value::Integer(dim.into()));
    display.insert("height".into(), plist::Value::Integer(dim.into()));
    display.insert("widthPixels".into(), plist::Value::Integer(dim.into()));
    display.insert("heightPixels".into(), plist::Value::Integer(dim.into()));
    display.insert("widthPhysical".into(), plist::Value::Boolean(false));
    display.insert("heightPhysical".into(), plist::Value::Boolean(false));
    display.insert("refreshRate".into(), plist::Value::Integer(60.into()));
    display.insert("maxFPS".into(), plist::Value::Integer(60.into()));
    display.insert("features".into(), plist::Value::Integer(14.into()));
    display.insert("overscanned".into(), plist::Value::Boolean(false));
    display.insert("rotation".into(), plist::Value::Boolean(true));
    dict.insert(
        "displays".into(),
        plist::Value::Array(vec![plist::Value::Dictionary(display)]),
    );

    let mut out = Vec::new();
    let _ = plist::to_writer_binary(&mut out, &plist::Value::Dictionary(dict));
    out
}

fn derive_fairplay_eaes_key(fp_aes_key: &[u8; 16], verify_shared_key: &[u8; 32]) -> [u8; 16] {
    let mut h = Sha512::new();
    h.update(fp_aes_key);
    h.update(verify_shared_key);
    let digest = h.finalize();
    let mut eaes = [0u8; 16];
    eaes.copy_from_slice(&digest[..16]);
    eaes
}

fn apply_fairplay_ekey(ekey: &[u8], guard: &mut AirPlaySessionCrypto) {
    if ekey.len() >= 72
        && let Some(m3) = guard.fp_m3
    {
        let mut ct = [0u8; 72];
        ct.copy_from_slice(&ekey[..72]);
        let fp_key = crate::playfair::playfair_decrypt(&m3, &ct);
        guard.fp_aes_key = Some(fp_key);
        if let Some(vk) = guard.verify_shared_key {
            guard.aes_key = Some(derive_fairplay_eaes_key(&fp_key, &vk));
        } else {
            guard.aes_key = Some(fp_key);
        }
    } else if ekey.len() == 16 {
        let mut k = [0u8; 16];
        k.copy_from_slice(ekey);
        guard.aes_key = Some(k);
    }
}

fn derive_airplay_mirror_key(
    aes_key: &[u8; 16],
    aes_iv: &[u8; 16],
    stream_id: u64,
) -> ([u8; 16], [u8; 16]) {
    derive_airplay_mirror_key_bytes(aes_key, aes_iv, stream_id)
}

fn derive_airplay_mirror_key_bytes(
    key_material: &[u8],
    iv_material: &[u8],
    stream_id: u64,
) -> ([u8; 16], [u8; 16]) {
    let mut h_key = Sha512::new();
    h_key.update(format!("AirPlayStreamKey{stream_id}").as_bytes());
    h_key.update(key_material);
    let dk_hash = h_key.finalize();

    let mut h_iv = Sha512::new();
    h_iv.update(format!("AirPlayStreamIV{stream_id}").as_bytes());
    h_iv.update(iv_material);
    let div_hash = h_iv.finalize();

    let mut dk = [0u8; 16];
    let mut div = [0u8; 16];
    dk.copy_from_slice(&dk_hash[..16]);
    div.copy_from_slice(&div_hash[..16]);
    (dk, div)
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn detect_local_ipv4() -> Option<Ipv4Addr> {
    let socket = StdUdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("8.8.8.8:80").ok()?;
    match socket.local_addr().ok()?.ip() {
        IpAddr::V4(v4) => Some(v4),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const TLV_METHOD: u8 = 0x00;

    #[test]
    fn test_product_type_native_retina_lookup() {
        assert_eq!(native_retina_max_dim_for_product_type("iPhone15,2"), 2556);
        assert_eq!(native_retina_max_dim_for_product_type("iPhone15,3"), 2796);
        assert_eq!(native_retina_max_dim_for_product_type("iPhone17,2"), 2868);
        assert_eq!(native_retina_max_dim_for_product_type("iPhone14,5"), 2532);
    }

    #[test]
    fn test_transient_srp_pair_setup_and_hap_control_cipher() {
        let crypto = Mutex::new(AirPlaySessionCrypto::default());
        let mut server_ps = RtspConnectionPairingState::new("ScreenX", "02:11:22:33:44:55");

        // M1 (Transient flag 0x10)
        let m1 = tlv8_encode(&[
            (TLV_METHOD, &[0x00]),
            (TLV_STATE, &[0x01]),
            (TLV_FLAGS, &[0x10]),
        ]);
        let (m2, upg1) = server_ps.handle_pair_setup(&m1, &crypto);
        assert!(upg1.is_none());
        let salt = tlv8_get(&m2, TLV_SALT).expect("M2 salt");
        let b_pub = tlv8_get(&m2, TLV_PUBLIC_KEY).expect("M2 B pub");
        assert_eq!(b_pub.len(), 384);

        // Client computes M3 with PIN "3939"
        let srp_client = SrpClient::<Sha512>::new(&G_3072);
        let a_priv = [0x42u8; 32];
        let a_pub = srp_client.compute_public_ephemeral(&a_priv);
        let client_ver = srp_client
            .process_reply(&a_priv, b"Pair-Setup", b"3939", &salt, &b_pub, false)
            .expect("client SRP process_reply");

        let m3 = tlv8_encode(&[
            (TLV_STATE, &[0x03]),
            (TLV_PUBLIC_KEY, &a_pub),
            (TLV_PROOF, client_ver.proof()),
        ]);
        let (m4, upg2) = server_ps.handle_pair_setup(&m3, &crypto);
        let server_proof = tlv8_get(&m4, TLV_PROOF).expect("M4 proof");
        client_ver
            .verify_server(&server_proof)
            .expect("client verifies server M4 proof");
        let shared = upg2.expect("transient upgrade key");
        assert_eq!(shared.as_slice(), client_ver.key());

        // Verify HAP control channel decrypts iPhone request properly
        let mut server_ctl = RtspControlCipher::from_shared_secret(&shared);
        let client_write_key = hkdf_sha512_32(
            Some(b"Control-Salt"),
            client_ver.key(),
            b"Control-Write-Encryption-Key",
        );
        let client_cipher = ChaCha20Poly1305::new((&client_write_key).into());
        let sample_rtsp = b"GET /info RTSP/1.0\r\nCSeq: 2\r\nContent-Length: 0\r\n\r\n";
        let len_le = (sample_rtsp.len() as u16).to_le_bytes();
        let mut nonce0 = [0u8; 12];
        nonce0[4..12].copy_from_slice(&0u64.to_le_bytes());
        let ct = client_cipher
            .encrypt(
                Nonce::from_slice(&nonce0),
                Payload {
                    msg: sample_rtsp,
                    aad: &len_le,
                },
            )
            .unwrap();
        let mut wire = Vec::new();
        wire.extend_from_slice(&len_le);
        wire.extend_from_slice(&ct);
        let mut plain = Vec::new();
        server_ctl
            .try_decrypt_frames(&mut wire, &mut plain)
            .expect("decrypt RTSP frame");
        assert_eq!(plain, sample_rtsp);
    }

    #[test]
    fn test_hvcc_and_avcc_mirror_config_and_cipher_autodetect() {
        // 1. Test H.264 avcC detection
        let avcc = [
            0x01, 0x64, 0x00, 0x28, 0xFF, 0xE1, 0x00, 0x04, 0x67, 0x64, 0x00, 0x28, 0x01, 0x00,
            0x02, 0x68, 0xEE,
        ];
        let (c1, l1, ab1) = parse_mirror_video_config(&avcc).expect("parse avcC");
        assert_eq!(c1, MirrorVideoCodec::H264);
        assert_eq!(l1, 4);
        assert!(ab1.starts_with(&[0, 0, 0, 1, 0x67]));

        // 2. Test HEVC hvcC detection (VPS=32, SPS=33, PPS=34)
        let mut hvcc = vec![0u8; 23];
        hvcc[0] = 1;
        hvcc[21] = 0xFF; // lengthSizeMinusOne = 3 -> 4 bytes
        hvcc[22] = 3; // 3 arrays
        // VPS (32)
        hvcc.extend_from_slice(&[32, 0, 1, 0, 4, 0x40, 0x01, 0x0C, 0x01]);
        // SPS (33)
        hvcc.extend_from_slice(&[33, 0, 1, 0, 4, 0x42, 0x01, 0x01, 0x01]);
        // PPS (34)
        hvcc.extend_from_slice(&[34, 0, 1, 0, 3, 0x44, 0x01, 0xC0]);
        let (c2, l2, ab2) = parse_mirror_video_config(&hvcc).expect("parse hvcC");
        assert_eq!(c2, MirrorVideoCodec::Hevc);
        assert_eq!(l2, 4);
        assert_eq!(ab2.len(), (4 + 4) + (4 + 4) + (4 + 3));

        // 3. Test ScreenStreamCipher auto-detection across non-16B-aligned frames
        let st = AirPlaySessionCrypto {
            stream_connection_id: 0xCAFE_BABE_1234_5678,
            srp_shared_key: Some(vec![0x77; 64]),
            ..Default::default()
        };

        let eaes = hkdf_sha512_32(
            Some(b"DataStream-Salt"),
            st.srp_shared_key.as_ref().unwrap(),
            format!("DataStream-Output-Encryption-Key{}", st.stream_connection_id).as_bytes(),
        );
        let (dk, div) = derive_airplay_mirror_key_bytes(&eaes, &eaes, st.stream_connection_id);
        let mut enc = Aes128Ctr::new(&dk.into(), &div.into());

        // Frame 1: 19 bytes (non-multiple of 16!) = [len=15][HEVC IDR NAL header 0x26, 0x01, + 13B]
        let mut f1_plain = vec![0, 0, 0, 15, 0x26, 0x01];
        f1_plain.extend_from_slice(&[0xAA; 13]);
        let mut f1_enc = f1_plain.clone();
        enc.apply_keystream(&mut f1_enc);

        // Consume 16 - (19 % 16) = 13 padding bytes to simulate block-aligned sender
        let mut pad = [0u8; 13];
        enc.apply_keystream(&mut pad);

        // Frame 2: 12 bytes = [len=8][HEVC Trail_R 0x02, 0x01, + 6B]
        let f2_plain = vec![0, 0, 0, 8, 0x02, 0x01, 1, 2, 3, 4, 5, 6];
        let mut f2_enc = f2_plain.clone();
        enc.apply_keystream(&mut f2_enc);

        let hdr = [0u8; 128];
        let mut locked =
            LockedScreenCipher::autodetect_and_decrypt(&st, &hdr, &mut f1_enc, 4).expect("lock f1");
        assert_eq!(f1_enc, f1_plain);
        assert!(locked.decrypt_next(&hdr, &mut f2_enc, 4));
        assert_eq!(f2_enc, f2_plain);
    }

    #[test]
    fn test_fairplay_v3_end_to_end_setup_video_and_cbc_audio() {
        use cbc::cipher::{BlockEncryptMut, KeyIvInit as CbcEncKeyIvInit};
        type Aes128CbcEnc = cbc::Encryptor<Aes128>;

        let crypto = Mutex::new(AirPlaySessionCrypto::default());
        let (ev_tx, _ev_rx) = crossbeam_channel::unbounded();
        let mut pf_sess = crate::playfair::PlayFairSession::new();

        // 1. FairPlay /fp-setup M1 (mode 3) -> 142B M2
        let mut m1 = [0u8; 16];
        m1[0..4].copy_from_slice(b"FPLY");
        m1[4..8].copy_from_slice(&[0x03, 0x01, 0x01, 0x00]);
        m1[14] = 3;
        let m2 = pf_sess.handle_fp_setup(&m1).expect("M2");
        assert_eq!(m2.len(), 142);

        // 2. FairPlay /fp-setup M3 (164B) -> 32B M4, saved into AirPlaySessionCrypto
        let mut m3 = [0u8; 164];
        m3[0..12].copy_from_slice(b"FPLY\x03\x01\x03\x00\x00\x00\x00\x94");
        m3[12] = 3;
        for (i, b) in m3[13..].iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(29).wrapping_add(11);
        }
        let m4 = pf_sess.handle_fp_setup(&m3).expect("M4");
        assert_eq!(m4.len(), 32);
        assert_eq!(&m4[12..32], &m3[144..164]);
        crypto.lock().fp_m3 = pf_sess.m3;

        // Simulate prior /pair-verify ECDH shared secret (32 bytes)
        let verify_vk = [0x5Au8; 32];
        crypto.lock().verify_shared_key = Some(verify_vk);

        // 3. Phase 1 SETUP with 72B FairPlay `ekey` + 16B `eiv`
        let mut ekey = [0u8; 72];
        for (i, b) in ekey.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(13).wrapping_add(7);
        }
        let eiv = [0x3Cu8; 16];

        let expected_fp_key = crate::playfair::playfair_decrypt(&m3, &ekey);
        let expected_eaes = derive_fairplay_eaes_key(&expected_fp_key, &verify_vk);

        let mut setup1 = plist::Dictionary::new();
        setup1.insert("ekey".into(), plist::Value::Data(ekey.to_vec()));
        setup1.insert("eiv".into(), plist::Value::Data(eiv.to_vec()));
        setup1.insert("timingPort".into(), plist::Value::Integer(51234u64.into()));
        let mut setup1_bytes = Vec::new();
        plist::to_writer_binary(&mut setup1_bytes, &plist::Value::Dictionary(setup1)).unwrap();

        let peer: SocketAddr = "192.168.252.2:55100".parse().unwrap();
        let _ = process_setup_request(&setup1_bytes, peer, true, &crypto, &ev_tx);

        // 4. Phase 2 SETUP for video stream (type=110) and audio stream (type=96)
        let sid = 0x1122_3344_5566_7788u64;
        let mut s_vid = plist::Dictionary::new();
        s_vid.insert("type".into(), plist::Value::Integer(110u64.into()));
        s_vid.insert("streamConnectionID".into(), plist::Value::Integer(sid.into()));
        let mut s_aud = plist::Dictionary::new();
        s_aud.insert("type".into(), plist::Value::Integer(96u64.into()));
        s_aud.insert("ct".into(), plist::Value::Integer(1u64.into()));
        s_aud.insert("sr".into(), plist::Value::Integer(48_000u64.into()));

        let mut setup2 = plist::Dictionary::new();
        setup2.insert(
            "streams".into(),
            plist::Value::Array(vec![
                plist::Value::Dictionary(s_vid),
                plist::Value::Dictionary(s_aud),
            ]),
        );
        let mut setup2_bytes = Vec::new();
        plist::to_writer_binary(&mut setup2_bytes, &plist::Value::Dictionary(setup2)).unwrap();
        let _ = process_setup_request(&setup2_bytes, peer, true, &crypto, &ev_tx);

        let snap = crypto.lock().clone();
        assert_eq!(snap.fp_aes_key, Some(expected_fp_key));
        assert_eq!(snap.aes_key, Some(expected_eaes));
        assert_eq!(snap.aes_iv, Some(eiv));
        assert_eq!(snap.stream_connection_id, sid);

        // 5. Verify FairPlay v3 video decryption (:7100) where BOTH AirPlayStreamKey and AirPlayStreamIV hash `eaes`!
        let (v_key, v_iv) = derive_airplay_mirror_key(&expected_eaes, &expected_eaes, sid);
        let mut v_enc = Aes128Ctr::new(&v_key.into(), &v_iv.into());
        let mut vf1_plain = vec![0, 0, 0, 17, 0x65, 0x88]; // H.264 IDR NAL (type 5)
        vf1_plain.extend_from_slice(&[0x42; 15]);
        let mut vf1_ct = vf1_plain.clone();
        v_enc.apply_keystream(&mut vf1_ct);

        let vf2_plain = vec![0, 0, 0, 9, 0x41, 0x9A, 1, 2, 3, 4, 5, 6, 7]; // H.264 non-IDR (type 1), unpadded stream
        let mut vf2_ct = vf2_plain.clone();
        v_enc.apply_keystream(&mut vf2_ct);

        let hdr = [0u8; 128];
        let mut v_cipher =
            LockedScreenCipher::autodetect_and_decrypt(&snap, &hdr, &mut vf1_ct, 4)
                .expect("FairPlay v3 video cipher lock");
        assert_eq!(vf1_ct, vf1_plain);
        assert!(v_cipher.decrypt_next(&hdr, &mut vf2_ct, 4));
        assert_eq!(vf2_ct, vf2_plain);

        // 6. Verify multi-block chained AES-128-CBC RTP audio decryption (:7010) + unencrypted trailing remainder
        let mut audio_plain = Vec::with_capacity(53);
        for i in 0..53u8 {
            audio_plain.push(i.wrapping_mul(19).wrapping_add(3));
        }
        let mut audio_ct = audio_plain.clone();
        let mut cbc_enc = Aes128CbcEnc::new(&expected_eaes.into(), &eiv.into());
        for blk in audio_ct[..48].as_chunks_mut::<16>().0 {
            let arr: &mut aes::cipher::generic_array::GenericArray<u8, _> = blk.as_mut_slice().into();
            cbc_enc.encrypt_block_mut(arr);
        }
        assert_ne!(&audio_ct[..48], &audio_plain[..48]);
        assert_eq!(&audio_ct[48..], &audio_plain[48..]);

        let mut rtp_pkt = vec![0x80, 0x60, 0x00, 0x01, 0, 0, 0, 160, 0x12, 0x34, 0x56, 0x78];
        rtp_pkt.extend_from_slice(&audio_ct);

        let dec_audio =
            decrypt_airplay_audio_rtp(&rtp_pkt, &snap).expect("decrypt FairPlay CBC audio");
        assert_eq!(
            dec_audio, audio_plain,
            "Multi-block AES-128-CBC chaining must recover all 3 blocks + 5-byte tail!"
        );
    }
}
