//! Modern USB "Dock Connector" (`APValeria`) discovery, pairing, and activation over
//! USB CDC-NCM DirectLink (`en2`, USB Configuration #6).

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use chacha20poly1305::{
    ChaCha20Poly1305, KeyInit, Nonce,
    aead::{Aead, Payload},
};
use ed25519_dalek::{Signature, Signer};
use hkdf::Hkdf;
use idevice::IdeviceService;
use idevice::provider::IdeviceProvider;
use idevice::remote_pairing::{RemotePairingLockdownService, RpPairingFile};
use idevice_srp::{client::SrpClient, groups::G_3072};
use plist::Value;
use sha2::Sha512;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tracing::{debug, info, warn};
use x25519_dalek::{PublicKey as X25519PublicKey, StaticSecret};

use crate::ncm_net::{HOST_IPV4, NcmNetStack};

const TLV_METHOD: u8 = 0x00;
const TLV_IDENTIFIER: u8 = 0x01;
const TLV_SALT: u8 = 0x02;
const TLV_PUBLIC_KEY: u8 = 0x03;
const TLV_PROOF: u8 = 0x04;
const TLV_ENCRYPTED_DATA: u8 = 0x05;
const TLV_STATE: u8 = 0x06;
const TLV_ERROR: u8 = 0x07;
const TLV_SIGNATURE: u8 = 0x0A;
const TLV_FLAGS: u8 = 0x13;

/// Encode a list of `(tag, bytes)` pairs into HomeKit/CoreUtils TLV8 format,
/// splitting payloads larger than 255 bytes across consecutive items with the same tag.
pub(crate) fn tlv8_encode(items: &[(u8, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    for &(tag, data) in items {
        if data.is_empty() {
            out.push(tag);
            out.push(0);
        } else {
            for chunk in data.chunks(255) {
                out.push(tag);
                out.push(chunk.len() as u8);
                out.extend_from_slice(chunk);
            }
        }
    }
    out
}

/// Extract and concatenate all chunks for `want_tag` from a TLV8 buffer.
pub(crate) fn tlv8_get(buf: &[u8], want_tag: u8) -> Option<Vec<u8>> {
    let mut pos = 0usize;
    let mut found = false;
    let mut out = Vec::new();
    while pos + 2 <= buf.len() {
        let tag = buf[pos];
        let len = buf[pos + 1] as usize;
        if pos + 2 + len > buf.len() {
            break;
        }
        if tag == want_tag {
            found = true;
            out.extend_from_slice(&buf[pos + 2..pos + 2 + len]);
        }
        pos += 2 + len;
    }
    if found { Some(out) } else { None }
}

/// Serialize a `plist::Value` into Apple CoreUtils OPACK binary format.
pub(crate) fn plist_to_opack(value: &Value) -> Vec<u8> {
    let mut buf = Vec::new();
    plist_to_opack_inner(value, &mut buf);
    buf
}

fn plist_to_opack_inner(node: &Value, buf: &mut Vec<u8>) {
    match node {
        Value::Dictionary(dict) => {
            let count = dict.len();
            if count < 15 {
                buf.push(0xE0 + count as u8);
            } else {
                buf.push(0xEF);
            }
            for (k, v) in dict {
                plist_to_opack_inner(&Value::String(k.clone()), buf);
                plist_to_opack_inner(v, buf);
            }
            if count >= 15 {
                buf.push(0x03);
            }
        }
        Value::Array(arr) => {
            let count = arr.len();
            if count < 15 {
                buf.push(0xD0 + count as u8);
            } else {
                buf.push(0xDF);
            }
            for v in arr {
                plist_to_opack_inner(v, buf);
            }
            if count >= 15 {
                buf.push(0x03);
            }
        }
        Value::Boolean(b) => {
            buf.push(if *b { 0x01 } else { 0x02 });
        }
        Value::Integer(int) => {
            if let Some(u) = int.as_unsigned() {
                if u <= 39 {
                    buf.push(0x08 + u as u8);
                } else if u <= u8::MAX as u64 {
                    buf.push(0x30);
                    buf.push(u as u8);
                } else if u <= u16::MAX as u64 {
                    buf.push(0x31);
                    buf.extend_from_slice(&(u as u16).to_le_bytes());
                } else if u <= u32::MAX as u64 {
                    buf.push(0x32);
                    buf.extend_from_slice(&(u as u32).to_le_bytes());
                } else {
                    buf.push(0x33);
                    buf.extend_from_slice(&u.to_le_bytes());
                }
            } else if let Some(i) = int.as_signed() {
                buf.push(0x33);
                buf.extend_from_slice(&(i as u64).to_le_bytes());
            } else {
                buf.push(0x08);
            }
        }
        Value::Real(r) => {
            buf.push(0x36);
            buf.extend_from_slice(&r.to_bits().to_le_bytes());
        }
        Value::String(s) => {
            let b = s.as_bytes();
            let n = b.len();
            if n <= 0x20 {
                buf.push(0x40 + n as u8);
            } else if n <= 0xFF {
                buf.push(0x61);
                buf.push(n as u8);
            } else if n <= 0xFFFF {
                buf.push(0x62);
                buf.extend_from_slice(&(n as u16).to_le_bytes());
            } else {
                buf.push(0x63);
                buf.extend_from_slice(&(n as u32).to_le_bytes());
            }
            buf.extend_from_slice(b);
        }
        Value::Data(d) => {
            let n = d.len();
            if n <= 0x20 {
                buf.push(0x70 + n as u8);
            } else if n <= 0xFF {
                buf.push(0x91);
                buf.push(n as u8);
            } else if n <= 0xFFFF {
                buf.push(0x92);
                buf.extend_from_slice(&(n as u16).to_le_bytes());
            } else {
                buf.push(0x93);
                buf.extend_from_slice(&(n as u32).to_le_bytes());
            }
            buf.extend_from_slice(d);
        }
        _ => {
            buf.push(0x04);
        }
    }
}

/// Deserialize Apple CoreUtils OPACK bytes into a `plist::Value`.
pub(crate) fn opack_to_plist(bytes: &[u8]) -> Result<Value> {
    let mut offset = 0usize;
    let mut table = Vec::new();
    opack_decode_node(bytes, &mut offset, &mut table)
}

fn opack_remember(table: &mut Vec<Value>, val: Value) -> Value {
    if !table.contains(&val) {
        table.push(val.clone());
    }
    val
}

fn opack_read_u8(bytes: &[u8], off: &mut usize) -> Result<u8> {
    let b = *bytes
        .get(*off)
        .ok_or_else(|| anyhow!("Unexpected EOF reading OPACK tag"))?;
    *off += 1;
    Ok(b)
}

fn opack_read_slice<'a>(bytes: &'a [u8], off: &mut usize, len: usize) -> Result<&'a [u8]> {
    let end = off.saturating_add(len);
    let s = bytes
        .get(*off..end)
        .ok_or_else(|| anyhow!("Unexpected EOF reading OPACK slice ({len}B)"))?;
    *off = end;
    Ok(s)
}

fn opack_decode_node(bytes: &[u8], off: &mut usize, table: &mut Vec<Value>) -> Result<Value> {
    let tag = opack_read_u8(bytes, off)?;
    match tag {
        0x01 => Ok(Value::Boolean(true)),
        0x02 => Ok(Value::Boolean(false)),
        0x04 => Ok(Value::String(String::new())),
        0x08..=0x2F => Ok(Value::Integer(((tag - 0x08) as u64).into())),
        0x30 => {
            let v = opack_read_u8(bytes, off)? as i8 as i64;
            let pv = if v >= 0 {
                Value::Integer((v as u64).into())
            } else {
                Value::Integer(v.into())
            };
            Ok(opack_remember(table, pv))
        }
        0x31 => {
            let s = opack_read_slice(bytes, off, 2)?;
            let v = i16::from_le_bytes([s[0], s[1]]) as i64;
            let pv = if v >= 0 {
                Value::Integer((v as u64).into())
            } else {
                Value::Integer(v.into())
            };
            Ok(opack_remember(table, pv))
        }
        0x32 => {
            let s = opack_read_slice(bytes, off, 4)?;
            let v = i32::from_le_bytes([s[0], s[1], s[2], s[3]]) as i64;
            let pv = if v >= 0 {
                Value::Integer((v as u64).into())
            } else {
                Value::Integer(v.into())
            };
            Ok(opack_remember(table, pv))
        }
        0x33 => {
            let s = opack_read_slice(bytes, off, 8)?;
            let mut b = [0u8; 8];
            b.copy_from_slice(s);
            let v = i64::from_le_bytes(b);
            let pv = if v >= 0 {
                Value::Integer((v as u64).into())
            } else {
                Value::Integer(v.into())
            };
            Ok(opack_remember(table, pv))
        }
        0x35 => {
            let s = opack_read_slice(bytes, off, 4)?;
            let f = f32::from_le_bytes([s[0], s[1], s[2], s[3]]) as f64;
            Ok(opack_remember(table, Value::Real(f)))
        }
        0x36 => {
            let s = opack_read_slice(bytes, off, 8)?;
            let mut b = [0u8; 8];
            b.copy_from_slice(s);
            Ok(opack_remember(table, Value::Real(f64::from_le_bytes(b))))
        }
        0x40..=0x60 => {
            let len = (tag - 0x40) as usize;
            let s = String::from_utf8_lossy(opack_read_slice(bytes, off, len)?).into_owned();
            Ok(opack_remember(table, Value::String(s)))
        }
        0x61..=0x64 => {
            let nbytes = 1usize << (tag - 0x61);
            let lb = opack_read_slice(bytes, off, nbytes)?;
            let mut len = 0usize;
            for (i, &b) in lb.iter().enumerate() {
                len |= (b as usize) << (i * 8);
            }
            let s = String::from_utf8_lossy(opack_read_slice(bytes, off, len)?).into_owned();
            Ok(opack_remember(table, Value::String(s)))
        }
        0x70..=0x90 => {
            let len = (tag - 0x70) as usize;
            let d = opack_read_slice(bytes, off, len)?.to_vec();
            Ok(opack_remember(table, Value::Data(d)))
        }
        0x91..=0x94 => {
            let nbytes = 1usize << (tag - 0x91);
            let lb = opack_read_slice(bytes, off, nbytes)?;
            let mut len = 0usize;
            for (i, &b) in lb.iter().enumerate() {
                len |= (b as usize) << (i * 8);
            }
            let d = opack_read_slice(bytes, off, len)?.to_vec();
            Ok(opack_remember(table, Value::Data(d)))
        }
        0xA0..=0xC0 => {
            let idx = (tag - 0xA0) as usize;
            table
                .get(idx)
                .cloned()
                .ok_or_else(|| anyhow!("OPACK back-ref {idx} out of range ({})", table.len()))
        }
        0xC1..=0xC4 => {
            let nbytes = 1usize << (tag - 0xC1);
            let lb = opack_read_slice(bytes, off, nbytes)?;
            let mut idx = 0usize;
            for (i, &b) in lb.iter().enumerate() {
                idx |= (b as usize) << (i * 8);
            }
            table
                .get(idx)
                .cloned()
                .ok_or_else(|| anyhow!("OPACK back-ref {idx} out of range ({})", table.len()))
        }
        0xD0..=0xDE => {
            let cnt = (tag - 0xD0) as usize;
            let mut arr = Vec::with_capacity(cnt);
            for _ in 0..cnt {
                arr.push(opack_decode_node(bytes, off, table)?);
            }
            Ok(Value::Array(arr))
        }
        0xDF => {
            let mut arr = Vec::new();
            while bytes.get(*off).copied() != Some(0x03) {
                arr.push(opack_decode_node(bytes, off, table)?);
            }
            *off += 1;
            Ok(Value::Array(arr))
        }
        0xE0..=0xEE => {
            let cnt = (tag - 0xE0) as usize;
            let mut dict = plist::Dictionary::new();
            for _ in 0..cnt {
                let k = match opack_decode_node(bytes, off, table)? {
                    Value::String(s) => s,
                    other => format!("{other:?}"),
                };
                let v = opack_decode_node(bytes, off, table)?;
                dict.insert(k, v);
            }
            Ok(Value::Dictionary(dict))
        }
        0xEF => {
            let mut dict = plist::Dictionary::new();
            while bytes.get(*off).copied() != Some(0x03) {
                let k = match opack_decode_node(bytes, off, table)? {
                    Value::String(s) => s,
                    other => format!("{other:?}"),
                };
                let v = opack_decode_node(bytes, off, table)?;
                dict.insert(k, v);
            }
            *off += 1;
            Ok(Value::Dictionary(dict))
        }
        other => Err(anyhow!("Unsupported OPACK tag 0x{other:02X} at {off}")),
    }
}

fn rp_identity_storage_path(udid: &str) -> Option<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")?;
    let dir = PathBuf::from(base).join("ScreenX").join("lockdown");
    let _ = std::fs::create_dir_all(&dir);
    Some(dir.join(format!("{}.rp.plist", crate::usb_dock::normalize_udid(udid))))
}

fn generate_random_32() -> [u8; 32] {
    let mut out = [0u8; 32];
    let u1 = uuid::Uuid::new_v4();
    let u2 = uuid::Uuid::new_v4();
    out[..16].copy_from_slice(u1.as_bytes());
    out[16..].copy_from_slice(u2.as_bytes());
    out
}

pub(crate) fn hkdf_sha512_key(salt: Option<&[u8]>, ikm: &[u8], info: &[u8]) -> [u8; 32] {
    let hk = Hkdf::<Sha512>::new(salt, ikm);
    let mut okm = [0u8; 32];
    hk.expand(info, &mut okm).expect("32-byte HKDF-SHA512");
    okm
}

/// Build CoreUtils Pair-Verify M1 `(ephemeral_secret, ephem_pub_bytes, tlv_m1)`.
pub(crate) fn build_pair_verify_m1() -> (StaticSecret, [u8; 32], Vec<u8>) {
    let secret = StaticSecret::from(generate_random_32());
    let pub_key = X25519PublicKey::from(&secret);
    let pub_bytes = pub_key.to_bytes();
    let m1 = tlv8_encode(&[(TLV_STATE, &[0x01]), (TLV_PUBLIC_KEY, &pub_bytes)]);
    (secret, pub_bytes, m1)
}

/// Process CoreUtils Pair-Verify M2, returning `(shared_secret, tlv_m3)`.
pub(crate) fn process_pair_verify_m2(
    m2_tlv: &[u8],
    my_x_secret: &StaticSecret,
    my_x_pub: &[u8; 32],
    rp_file: &RpPairingFile,
) -> Result<([u8; 32], Vec<u8>)> {
    if let Some(err) = tlv8_get(m2_tlv, TLV_ERROR) {
        return Err(anyhow!("Pair-Verify M2 returned TLV error: {err:?}"));
    }
    let peer_pk_vec = tlv8_get(m2_tlv, TLV_PUBLIC_KEY)
        .ok_or_else(|| anyhow!("Pair-Verify M2 missing peer X25519 public key"))?;
    let peer_pk_bytes: [u8; 32] = peer_pk_vec
        .as_slice()
        .try_into()
        .map_err(|_| anyhow!("Pair-Verify M2 peer X25519 public key invalid len"))?;
    let peer_pk = X25519PublicKey::from(peer_pk_bytes);
    let shared = my_x_secret.diffie_hellman(&peer_pk).to_bytes();

    let pv_key = hkdf_sha512_key(
        Some(b"Pair-Verify-Encrypt-Salt"),
        &shared,
        b"Pair-Verify-Encrypt-Info",
    );
    let cipher = ChaCha20Poly1305::new((&pv_key).into());

    if let Some(enc_m2) = tlv8_get(m2_tlv, TLV_ENCRYPTED_DATA) {
        let mut nonce_m2 = [0u8; 12];
        nonce_m2[4..].copy_from_slice(b"PV-Msg02");
        let plain_m2 = cipher
            .decrypt(
                Nonce::from_slice(&nonce_m2),
                Payload {
                    msg: &enc_m2,
                    aad: &[],
                },
            )
            .map_err(|_| anyhow!("Pair-Verify M2 ChaCha20 decrypt failed"))?;
        debug!(
            "Pair-Verify M2 decrypted peer ID: {:?}",
            tlv8_get(&plain_m2, TLV_IDENTIFIER)
                .map(|b| String::from_utf8_lossy(&b).into_owned())
        );
    }

    let id_bytes = rp_file.identifier().as_bytes();
    let mut sign_buf = Vec::with_capacity(64 + id_bytes.len());
    sign_buf.extend_from_slice(my_x_pub);
    sign_buf.extend_from_slice(id_bytes);
    sign_buf.extend_from_slice(&peer_pk_bytes);

    let sig: Signature = rp_file.e_private_key.sign(&sign_buf);
    let inner_m3 = tlv8_encode(&[
        (TLV_IDENTIFIER, id_bytes),
        (TLV_SIGNATURE, &sig.to_bytes()),
    ]);
    let mut nonce_m3 = [0u8; 12];
    nonce_m3[4..].copy_from_slice(b"PV-Msg03");
    let enc_m3 = cipher
        .encrypt(
            Nonce::from_slice(&nonce_m3),
            Payload {
                msg: &inner_m3,
                aad: &[],
            },
        )
        .map_err(|_| anyhow!("Pair-Verify M3 ChaCha20 encrypt failed"))?;
    let m3 = tlv8_encode(&[(TLV_STATE, &[0x03]), (TLV_ENCRYPTED_DATA, &enc_m3)]);
    Ok((shared, m3))
}

/// Ensure we have a valid `RpPairingFile` (`System` CoreUtils Ed25519 identity)
/// paired with the attached USB iPhone over `com.apple.dt.remotepairingdeviced.lockdown`.
pub(crate) async fn ensure_usb_rp_identity(
    provider: &dyn IdeviceProvider,
    udid: &str,
    _system_buid: &str,
) -> Result<RpPairingFile> {
    let cache_path = rp_identity_storage_path(udid);
    let mut rp_file = cache_path
        .as_ref()
        .and_then(|p| std::fs::read(p).ok())
        .and_then(|b| RpPairingFile::from_bytes(&b).ok())
        .unwrap_or_else(|| RpPairingFile::generate("ScreenX"));

    let svc = RemotePairingLockdownService::connect(provider)
        .await
        .context("Gagal membuka com.apple.dt.remotepairingdeviced.lockdown")?;
    let mut client = svc
        .into_client("ScreenX")
        .context("Gagal membuat RemotePairingClient")?;

    tokio::time::timeout(
        Duration::from_secs(15),
        client.connect(&mut rp_file, || async { "000000".to_string() }),
    )
    .await
    .context("Timeout menyelesaikan USB RemotePairing handshake")?
    .context("Gagal menyelesaikan USB RemotePairing handshake")?;

    if let Some(p) = &cache_path {
        let _ = std::fs::write(p, rp_file.to_bytes());
    }
    info!(
        "USB RemotePairing identity siap: {}",
        rp_file.identifier()
    );
    Ok(rp_file)
}

async fn write_rp_frame<S: AsyncWrite + Unpin>(
    stream: &mut S,
    frame_type: u8,
    body: &[u8],
) -> Result<()> {
    let len = body.len();
    let mut pkt = Vec::with_capacity(4 + len);
    pkt.push(frame_type);
    pkt.push(((len >> 16) & 0xFF) as u8);
    pkt.push(((len >> 8) & 0xFF) as u8);
    pkt.push((len & 0xFF) as u8);
    pkt.extend_from_slice(body);
    stream.write_all(&pkt).await?;
    stream.flush().await?;
    Ok(())
}

async fn read_rp_frame<S: AsyncRead + Unpin>(stream: &mut S) -> Result<(u8, Vec<u8>)> {
    let mut hdr = [0u8; 4];
    stream.read_exact(&mut hdr).await?;
    let ftype = hdr[0];
    let len = ((hdr[1] as usize) << 16) | ((hdr[2] as usize) << 8) | (hdr[3] as usize);
    if len > 4 * 1024 * 1024 {
        return Err(anyhow!("Rapport frame terlalu besar: {len}"));
    }
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body).await?;
    Ok((ftype, body))
}

/// Query `rapportd` (`_rdlink._tcp`) over `NcmNetStack` (`en2`) for
/// `com.apple.airplay.discovery.getinfo`, returning `airplayd`'s dynamic UGL port.
pub(crate) async fn discover_ugl_port_via_rapport(
    ncm: &NcmNetStack,
    peer_ip: IpAddr,
    rdlink_port: u16,
    rp_file: &RpPairingFile,
) -> Result<(u16, Value)> {
    let addr = SocketAddr::new(peer_ip, rdlink_port);
    let mut last_err = anyhow!("Belum mencoba Rapport PV_Start");

    // Try RPPairing/System (4), PSAuth (3), HKOwner (1), HKShared (2), AdHocPaired (5)
    let mut authed = None;
    for auth_ty in [4u64, 3, 1, 2, 5] {
        let mut stream = ncm
            .connect_tcp(addr)
            .await
            .with_context(|| format!("Gagal TCP connect ke rapportd {addr}"))?;

        let (x_sec, x_pub, m1) = build_pair_verify_m1();
        let mut pv1_dict = plist::Dictionary::new();
        pv1_dict.insert("_pd".into(), Value::Data(m1));
        pv1_dict.insert("_auTy".into(), Value::Integer(auth_ty.into()));
        if let Err(e) =
            write_rp_frame(&mut stream, 0x05, &plist_to_opack(&Value::Dictionary(pv1_dict))).await
        {
            last_err = e;
            continue;
        }

        let Ok(Ok((ft2, body2))) =
            tokio::time::timeout(Duration::from_secs(2), read_rp_frame(&mut stream)).await
        else {
            last_err = anyhow!("Timeout Rapport PV M2 (_auTy={auth_ty})");
            continue;
        };
        let d2 = opack_to_plist(&body2)?;
        info!("Rapport PV M2 (_auTy={auth_ty}, type=0x{ft2:02X}): ok");

        let Some(m2_tlv) = d2
            .as_dictionary()
            .and_then(|d| d.get("_pd"))
            .and_then(|v| v.as_data())
        else {
            last_err = anyhow!("Rapport PV M2 tanpa _pd (_auTy={auth_ty}): {d2:?}");
            continue;
        };

        let (shared, m3) = match process_pair_verify_m2(m2_tlv, &x_sec, &x_pub, rp_file) {
            Ok(v) => v,
            Err(e) => {
                last_err = e;
                continue;
            }
        };
        let mut pv3_dict = plist::Dictionary::new();
        pv3_dict.insert("_pd".into(), Value::Data(m3));
        write_rp_frame(&mut stream, 0x06, &plist_to_opack(&Value::Dictionary(pv3_dict))).await?;

        let Ok(Ok((ft4, body4))) =
            tokio::time::timeout(Duration::from_secs(2), read_rp_frame(&mut stream)).await
        else {
            last_err = anyhow!("Timeout Rapport PV M4 (_auTy={auth_ty})");
            continue;
        };
        let d4 = opack_to_plist(&body4)?;
        info!("Rapport PV M4 (_auTy={auth_ty}, type=0x{ft4:02X}): {d4:?}");
        if let Some(m4_tlv) = d4
            .as_dictionary()
            .and_then(|d| d.get("_pd"))
            .and_then(|v| v.as_data())
            && let Some(err) = tlv8_get(m4_tlv, TLV_ERROR)
        {
            last_err = anyhow!("Rapport PV M4 ditolak (_auTy={auth_ty}): {err:?}");
            continue;
        }
        if d4.as_dictionary().and_then(|d| d.get("_ec")).is_some() {
            last_err = anyhow!("Rapport PV M4 error (_auTy={auth_ty}): {d4:?}");
            continue;
        }

        info!("Rapport Pair-Verify SUKSES dengan _auTy={auth_ty}!");
        authed = Some((stream, shared));
        break;
    }

    let (mut stream, shared) = authed.ok_or(last_err)?;

    let c_key = hkdf_sha512_key(None, &shared, b"ClientEncrypt-main");
    let s_key = hkdf_sha512_key(None, &shared, b"ServerEncrypt-main");
    let c_cipher = ChaCha20Poly1305::new((&c_key).into());
    let s_cipher = ChaCha20Poly1305::new((&s_key).into());
    let mut tx_seq = 0u64;
    let mut rx_seq = 0u64;

    let send_enc = async |st: &mut tokio::io::DuplexStream,
                          ftype: u8,
                          payload_val: &Value,
                          seq: &mut u64|
           -> Result<()> {
        let plain = plist_to_opack(payload_val);
        let total_len = plain.len() + 16;
        let hdr = [
            ftype,
            ((total_len >> 16) & 0xFF) as u8,
            ((total_len >> 8) & 0xFF) as u8,
            (total_len & 0xFF) as u8,
        ];
        let mut nonce = [0u8; 12];
        nonce[..8].copy_from_slice(&seq.to_le_bytes());
        *seq += 1;
        let ct = c_cipher
            .encrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: &plain,
                    aad: &hdr,
                },
            )
            .map_err(|_| anyhow!("Rapport ChaCha20 encrypt gagal"))?;
        st.write_all(&hdr).await?;
        st.write_all(&ct).await?;
        st.flush().await?;
        Ok(())
    };

    let recv_enc = async |st: &mut tokio::io::DuplexStream, seq: &mut u64| -> Result<(u8, Value)> {
        let (ftype, ct) = read_rp_frame(st).await?;
        let hdr = [
            ftype,
            ((ct.len() >> 16) & 0xFF) as u8,
            ((ct.len() >> 8) & 0xFF) as u8,
            (ct.len() & 0xFF) as u8,
        ];
        let mut nonce = [0u8; 12];
        nonce[..8].copy_from_slice(&seq.to_le_bytes());
        *seq += 1;
        let plain = match s_cipher.decrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: &ct,
                aad: &hdr,
            },
        ) {
            Ok(p) => p,
            Err(_) => s_cipher
                .decrypt(
                    Nonce::from_slice(&nonce),
                    Payload {
                        msg: &ct,
                        aad: &[],
                    },
                )
                .map_err(|_| anyhow!("Rapport ChaCha20 decrypt gagal (type=0x{ftype:02X})"))?,
        };
        Ok((ftype, opack_to_plist(&plain)?))
    };

    let mut req_dict = plist::Dictionary::new();
    req_dict.insert("_t".into(), Value::Integer(2u64.into()));
    req_dict.insert("_x".into(), Value::Integer(1u64.into()));
    req_dict.insert(
        "_i".into(),
        Value::String("com.apple.airplay.discovery.getinfo".into()),
    );
    req_dict.insert("_c".into(), Value::Dictionary(plist::Dictionary::new()));
    send_enc(&mut stream, 0x08, &Value::Dictionary(req_dict), &mut tx_seq).await?;

    for _ in 0..4 {
        let (rft, rval) =
            tokio::time::timeout(Duration::from_secs(3), recv_enc(&mut stream, &mut rx_seq))
                .await
                .context("Timeout menunggu respons com.apple.airplay.discovery.getinfo")??;
        info!("Rapport encrypted frame (0x{rft:02X}): {rval:?}");
        if let Some(port) = find_ugl_port_in_value(&rval) {
            return Ok((port, rval));
        }
    }

    Err(anyhow!(
        "Respons com.apple.airplay.discovery.getinfo tidak memuat UGL port"
    ))
}

fn find_ugl_port_in_value(val: &Value) -> Option<u16> {
    match val {
        Value::Dictionary(d) => {
            for key in ["Port", "port", "NetworkPort", "uglPort"] {
                if let Some(p) = d.get(key).and_then(|v| v.as_unsigned_integer())
                    && (1..=65535).contains(&p)
                {
                    return Some(p as u16);
                }
            }
            for (k, v) in d {
                if k != "_x"
                    && k != "_t"
                    && let Some(p) = find_ugl_port_in_value(v)
                {
                    return Some(p);
                }
            }
            None
        }
        Value::Array(arr) => arr.iter().find_map(find_ugl_port_in_value),
        _ => None,
    }
}

async fn read_plain_http_response<S: AsyncRead + Unpin>(
    stream: &mut S,
) -> Result<(u16, String, Vec<u8>)> {
    let mut buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 512];
    let hdr_end = loop {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Err(anyhow!("EOF membaca HTTP header airplayd"));
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > 32768 {
            return Err(anyhow!("HTTP header airplayd terlalu panjang"));
        }
    };
    let hdr_str = String::from_utf8_lossy(&buf[..hdr_end]).into_owned();
    let status = hdr_str
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    let mut content_len = 0usize;
    for line in hdr_str.lines() {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("Content-Length")
        {
            content_len = v.trim().parse::<usize>().unwrap_or(0);
        }
    }
    while buf.len() < hdr_end + content_len {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let body = buf[hdr_end..(hdr_end + content_len).min(buf.len())].to_vec();
    Ok((status, hdr_str, body))
}

async fn send_encrypted_activate_over_stream<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    peer_ip: IpAddr,
    ugl_port: u16,
    host_airplay_port: u16,
    shared_secret: &[u8],
) -> Result<()> {
    let write_key = hkdf_sha512_key(
        Some(b"Control-Salt"),
        shared_secret,
        b"Control-Write-Encryption-Key",
    );
    let read_key = hkdf_sha512_key(
        Some(b"Control-Salt"),
        shared_secret,
        b"Control-Read-Encryption-Key",
    );
    let w_cipher = ChaCha20Poly1305::new((&write_key).into());
    let r_cipher = ChaCha20Poly1305::new((&read_key).into());

    let mut cmd_dict = plist::Dictionary::new();
    cmd_dict.insert(
        "type".into(),
        Value::String("activateEndpointForAddress".into()),
    );
    cmd_dict.insert(
        "NetworkAddress".into(),
        Value::String(HOST_IPV4.to_string()),
    );
    cmd_dict.insert(
        "NetworkPort".into(),
        Value::Integer((host_airplay_port as u64).into()),
    );
    cmd_dict.insert("IsValeria".into(), Value::Boolean(true));
    cmd_dict.insert("IsP2P".into(), Value::Boolean(false));

    let mut bplist = Vec::new();
    Value::Dictionary(cmd_dict)
        .to_writer_binary(&mut bplist)
        .context("Gagal membuat binary plist activateEndpointForAddress")?;

    let http_cmd = format!(
        "POST /command HTTP/1.1\r\n\
         Host: {peer_ip}:{ugl_port}\r\n\
         User-Agent: AirPlay/775.3.1\r\n\
         Content-Type: application/x-apple-binary-plist\r\n\
         Content-Length: {}\r\n\r\n",
        bplist.len()
    );
    let mut plain_http = http_cmd.into_bytes();
    plain_http.extend_from_slice(&bplist);

    let mut tx_cnt = 0u64;
    for chunk in plain_http.chunks(1024) {
        let len_bytes = (chunk.len() as u16).to_le_bytes();
        let mut nonce = [0u8; 12];
        nonce[4..12].copy_from_slice(&tx_cnt.to_le_bytes());
        tx_cnt += 1;
        let ct = w_cipher
            .encrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: chunk,
                    aad: &len_bytes,
                },
            )
            .map_err(|_| anyhow!("Encrypt HTTP /command gagal"))?;
        stream.write_all(&len_bytes).await?;
        stream.write_all(&ct).await?;
    }
    stream.flush().await?;

    let mut rlen_b = [0u8; 2];
    tokio::time::timeout(Duration::from_secs(4), stream.read_exact(&mut rlen_b))
        .await
        .context("Timeout membaca respons /command dari airplayd")??;
    let rlen = u16::from_le_bytes(rlen_b) as usize;
    let mut rct = vec![0u8; rlen + 16];
    stream.read_exact(&mut rct).await?;
    let mut rnonce = [0u8; 12];
    rnonce[4..12].copy_from_slice(&0u64.to_le_bytes());
    let rplain = r_cipher
        .decrypt(
            Nonce::from_slice(&rnonce),
            Payload {
                msg: &rct,
                aad: &rlen_b,
            },
        )
        .map_err(|_| anyhow!("Decrypt respons /command dari airplayd gagal"))?;

    let resp_preview = String::from_utf8_lossy(&rplain[..rplain.len().min(200)]);
    info!(
        "APValeria /command activateEndpointForAddress response ({}B): {}",
        rplain.len(),
        resp_preview.lines().next().unwrap_or("")
    );
    Ok(())
}

/// Connect to `airplayd`'s dynamic UGL port on `en2`, authenticate, and trigger automatic
/// "Dock Connector" (`IsValeria: true`) screen + audio mirroring back to `HOST_IPV4:host_airplay_port`!
pub(crate) async fn send_valeria_activate_command(
    ncm: &NcmNetStack,
    peer_ip: IpAddr,
    ugl_port: u16,
    host_airplay_port: u16,
    rp_file: Option<&RpPairingFile>,
) -> Result<()> {
    let addr = SocketAddr::new(peer_ip, ugl_port);

    // Path 1: Transient CoreUtils Pair-Setup (`POST /pair-setup`, `X-Apple-HKP: 4`, fixed PIN "3939")
    if let Ok(mut st) = ncm.connect_tcp(addr).await {
        let m1_tr = tlv8_encode(&[
            (TLV_METHOD, &[0x00]),
            (TLV_STATE, &[0x01]),
            (TLV_FLAGS, &[0x10]), // kPairingFlag_Transient
        ]);
        let req1 = format!(
            "POST /pair-setup HTTP/1.1\r\n\
             Host: {peer_ip}:{ugl_port}\r\n\
             User-Agent: AirPlay/775.3.1\r\n\
             X-Apple-HKP: 4\r\n\
             Content-Type: application/octet-stream\r\n\
             Content-Length: {}\r\n\r\n",
            m1_tr.len()
        );
        if st.write_all(req1.as_bytes()).await.is_ok()
            && st.write_all(&m1_tr).await.is_ok()
            && st.flush().await.is_ok()
            && let Ok(Ok((st2, hdr2, m2_body))) =
                tokio::time::timeout(Duration::from_secs(2), read_plain_http_response(&mut st))
                    .await
        {
            info!(
                "airplayd transient /pair-setup M2: status={st2}, err={:?}, hdr={}",
                tlv8_get(&m2_body, TLV_ERROR),
                hdr2.lines().next().unwrap_or("")
            );
            if st2 == 200
                && tlv8_get(&m2_body, TLV_ERROR).is_none()
                && let (Some(salt), Some(server_b)) = (
                    tlv8_get(&m2_body, TLV_SALT),
                    tlv8_get(&m2_body, TLV_PUBLIC_KEY),
                )
            {
                let srp = SrpClient::<Sha512>::new(&G_3072);
                let a_priv = generate_random_32();
                let a_pub = srp.compute_public_ephemeral(&a_priv);
                if let Ok(ver) =
                    srp.process_reply(&a_priv, b"Pair-Setup", b"3939", &salt, &server_b, false)
                {
                    let m3_tr = tlv8_encode(&[
                        (TLV_STATE, &[0x03]),
                        (TLV_PUBLIC_KEY, &a_pub),
                        (TLV_PROOF, ver.proof()),
                    ]);
                    let req3 = format!(
                        "POST /pair-setup HTTP/1.1\r\n\
                         Host: {peer_ip}:{ugl_port}\r\n\
                         User-Agent: AirPlay/775.3.1\r\n\
                         X-Apple-HKP: 4\r\n\
                         Content-Type: application/octet-stream\r\n\
                         Content-Length: {}\r\n\r\n",
                        m3_tr.len()
                    );
                    if st.write_all(req3.as_bytes()).await.is_ok()
                        && st.write_all(&m3_tr).await.is_ok()
                        && st.flush().await.is_ok()
                        && let Ok(Ok((st4, _, m4_body))) = tokio::time::timeout(
                            Duration::from_secs(2),
                            read_plain_http_response(&mut st),
                        )
                        .await
                    {
                        info!(
                            "airplayd transient /pair-setup M4: status={st4}, err={:?}",
                            tlv8_get(&m4_body, TLV_ERROR)
                        );
                        if st4 == 200
                            && tlv8_get(&m4_body, TLV_ERROR).is_none()
                            && let Some(sp) = tlv8_get(&m4_body, TLV_PROOF)
                            && ver.verify_server(&sp).is_ok()
                        {
                            info!("airplayd transient SRP-6a (3939) SUKSES! Mengirim /command...");
                            return send_encrypted_activate_over_stream(
                                &mut st,
                                peer_ip,
                                ugl_port,
                                host_airplay_port,
                                ver.key(),
                            )
                            .await;
                        }
                    }
                }
            }
        }
    }

    // Path 2: CoreUtils Pair-Verify (`POST /pair-verify` with `X-Apple-HKP` / `X-Apple-PD`)
    if let Some(rp) = rp_file {
        for hkp in ["3", "4", "2", "0"] {
            let Ok(mut stream) = ncm.connect_tcp(addr).await else {
                continue;
            };
            let (x_sec, x_pub, m1) = build_pair_verify_m1();
            let req1 = format!(
                "POST /pair-verify HTTP/1.1\r\n\
                 Host: {peer_ip}:{ugl_port}\r\n\
                 User-Agent: AirPlay/775.3.1\r\n\
                 X-Apple-PD: 1\r\n\
                 X-Apple-HKP: {hkp}\r\n\
                 Content-Type: application/octet-stream\r\n\
                 Content-Length: {}\r\n\r\n",
                m1.len()
            );
            if stream.write_all(req1.as_bytes()).await.is_err()
                || stream.write_all(&m1).await.is_err()
                || stream.flush().await.is_err()
            {
                continue;
            }
            let Ok(Ok((st2, _, m2_body))) =
                tokio::time::timeout(Duration::from_secs(2), read_plain_http_response(&mut stream))
                    .await
            else {
                continue;
            };
            info!(
                "airplayd /pair-verify M2 (HKP={hkp}): status={st2}, err={:?}",
                tlv8_get(&m2_body, TLV_ERROR)
            );
            if st2 != 200 {
                continue;
            }
            let Ok((shared, m3)) = process_pair_verify_m2(&m2_body, &x_sec, &x_pub, rp) else {
                continue;
            };
            let req3 = format!(
                "POST /pair-verify HTTP/1.1\r\n\
                 Host: {peer_ip}:{ugl_port}\r\n\
                 User-Agent: AirPlay/775.3.1\r\n\
                 X-Apple-PD: 1\r\n\
                 X-Apple-HKP: {hkp}\r\n\
                 Content-Type: application/octet-stream\r\n\
                 Content-Length: {}\r\n\r\n",
                m3.len()
            );
            let _ = stream.write_all(req3.as_bytes()).await;
            let _ = stream.write_all(&m3).await;
            let _ = stream.flush().await;
            let Ok(Ok((st4, _, m4_body))) =
                tokio::time::timeout(Duration::from_secs(2), read_plain_http_response(&mut stream))
                    .await
            else {
                continue;
            };
            info!(
                "airplayd /pair-verify M4 (HKP={hkp}): status={st4}, err={:?}",
                tlv8_get(&m4_body, TLV_ERROR)
            );
            if st4 == 200 && tlv8_get(&m4_body, TLV_ERROR).is_none() {
                return send_encrypted_activate_over_stream(
                    &mut stream,
                    peer_ip,
                    ugl_port,
                    host_airplay_port,
                    &shared,
                )
                .await;
            } else {
                warn!(
                    "airplayd /pair-verify HKP={hkp} ditolak: st={st4}, err={:?}",
                    tlv8_get(&m4_body, TLV_ERROR)
                );
            }
        }
    }

    Err(anyhow!(
        "Gagal mengautentikasi sesi APValeria /command pada airplayd:{ugl_port}"
    ))
}

fn push_dns_name(out: &mut Vec<u8>, fqdn: &str) {
    for label in fqdn.trim_end_matches('.').split('.') {
        if label.is_empty() {
            continue;
        }
        let b = label.as_bytes();
        let n = b.len().min(63);
        out.push(n as u8);
        out.extend_from_slice(&b[..n]);
    }
    out.push(0);
}

fn push_dns_rr(out: &mut Vec<u8>, owner: &str, rtype: u16, cache_flush: bool, ttl: u32, rdata: &[u8]) {
    push_dns_name(out, owner);
    out.extend_from_slice(&rtype.to_be_bytes());
    let rclass: u16 = if cache_flush { 0x8001 } else { 0x0001 };
    out.extend_from_slice(&rclass.to_be_bytes());
    out.extend_from_slice(&ttl.to_be_bytes());
    out.extend_from_slice(&(rdata.len() as u16).to_be_bytes());
    out.extend_from_slice(rdata);
}

fn encode_dns_txt(kvs: &[(&str, &str)]) -> Vec<u8> {
    let mut out = Vec::new();
    for &(k, v) in kvs {
        let s = format!("{k}={v}");
        let b = s.as_bytes();
        let n = b.len().min(255);
        out.push(n as u8);
        out.extend_from_slice(&b[..n]);
    }
    out
}

/// Build an unsolicited / responder mDNS DNS-SD packet advertising `_airplay._tcp.local.`
/// and `_raop._tcp.local.` on USB DirectLink (`en2`, `192.168.252.1` + `fe80::53:43ff:fe52:4e58`).
pub(crate) fn build_en2_airplay_mdns_packet(
    service_name: &str,
    mac_colon: &str,
    ipv4: std::net::Ipv4Addr,
    ipv6: std::net::Ipv6Addr,
    port: u16,
) -> Vec<u8> {
    let host_fqdn = "screenx-usb.local.";
    let airplay_inst = format!("{service_name}._airplay._tcp.local.");
    let mac_compact: String = mac_colon.chars().filter(|c| *c != ':').collect();
    let raop_inst = format!("{mac_compact}@{service_name}._raop._tcp.local.");
    let pk_hex = crate::airplay::airplay_public_key_hex(service_name);

    let mut pkt = Vec::with_capacity(896);
    // DNS Header: ID=0, Flags=0x8400 (QR=1, AA=1), QD=0, AN=10, NS=0, AR=0
    pkt.extend_from_slice(&0u16.to_be_bytes());
    pkt.extend_from_slice(&0x8400u16.to_be_bytes());
    pkt.extend_from_slice(&0u16.to_be_bytes());
    pkt.extend_from_slice(&10u16.to_be_bytes());
    pkt.extend_from_slice(&0u16.to_be_bytes());
    pkt.extend_from_slice(&0u16.to_be_bytes());

    let mut ptr_ap = Vec::new();
    push_dns_name(&mut ptr_ap, "_airplay._tcp.local.");
    push_dns_rr(&mut pkt, "_services._dns-sd._udp.local.", 12, false, 4500, &ptr_ap);

    let mut ptr_raop = Vec::new();
    push_dns_name(&mut ptr_raop, "_raop._tcp.local.");
    push_dns_rr(&mut pkt, "_services._dns-sd._udp.local.", 12, false, 4500, &ptr_raop);

    let mut ptr_ap_inst = Vec::new();
    push_dns_name(&mut ptr_ap_inst, &airplay_inst);
    push_dns_rr(&mut pkt, "_airplay._tcp.local.", 12, false, 4500, &ptr_ap_inst);

    let mut srv_rdata = Vec::new();
    srv_rdata.extend_from_slice(&0u16.to_be_bytes()); // priority
    srv_rdata.extend_from_slice(&0u16.to_be_bytes()); // weight
    srv_rdata.extend_from_slice(&port.to_be_bytes());
    push_dns_name(&mut srv_rdata, host_fqdn);
    push_dns_rr(&mut pkt, &airplay_inst, 33, true, 120, &srv_rdata);

    let ap_txt = encode_dns_txt(&[
        ("acl", "0"),
        ("deviceid", mac_colon),
        ("features", crate::airplay::AIRPLAY2_FEATURES_TXT),
        ("flags", crate::airplay::AIRPLAY2_FLAGS_TXT),
        ("gcgl", "0"),
        ("gid", crate::airplay::AIRPLAY2_PI_UUID),
        ("model", crate::airplay::AIRPLAY2_MODEL),
        ("pi", crate::airplay::AIRPLAY2_PI_UUID),
        ("pk", &pk_hex),
        ("protovers", "1.1"),
        ("srcvers", crate::airplay::AIRPLAY2_SRCVERS),
        ("vv", "2"),
    ]);
    push_dns_rr(&mut pkt, &airplay_inst, 16, true, 4500, &ap_txt);

    let mut ptr_raop_inst = Vec::new();
    push_dns_name(&mut ptr_raop_inst, &raop_inst);
    push_dns_rr(&mut pkt, "_raop._tcp.local.", 12, false, 4500, &ptr_raop_inst);

    push_dns_rr(&mut pkt, &raop_inst, 33, true, 120, &srv_rdata);

    let raop_txt = encode_dns_txt(&[
        ("am", crate::airplay::AIRPLAY2_MODEL),
        ("ch", "2"),
        ("cn", "0,1,2,3"),
        ("da", "true"),
        ("et", "0,4"),
        ("ft", crate::airplay::AIRPLAY2_FEATURES_TXT),
        ("md", "0,1,2"),
        ("pk", &pk_hex),
        ("sf", crate::airplay::AIRPLAY2_FLAGS_TXT),
        ("sr", "44100"),
        ("ss", "16"),
        ("tp", "UDP"),
        ("vn", "65537"),
        ("vs", crate::airplay::AIRPLAY2_SRCVERS),
        ("vv", "2"),
    ]);
    push_dns_rr(&mut pkt, &raop_inst, 16, true, 4500, &raop_txt);

    push_dns_rr(&mut pkt, host_fqdn, 1, true, 120, &ipv4.octets());
    push_dns_rr(&mut pkt, host_fqdn, 28, true, 120, &ipv6.octets());

    pkt
}

/// Spawns an unsolicited + query-driven mDNS responder on USB DirectLink (`en2:5353`)
/// advertising `_airplay._tcp.local.` and `_raop._tcp.local.` directly over USB CDC-NCM.
pub(crate) fn spawn_en2_airplay_mdns_responder(
    ncm: &NcmNetStack,
    service_name: &str,
    mac_colon: &str,
    port: u16,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    let Ok((mut mdns_rx, mdns_tx)) = ncm.bind_udp(5353) else {
        return;
    };
    let announce_pkt = build_en2_airplay_mdns_packet(
        service_name,
        mac_colon,
        crate::ncm_net::HOST_IPV4,
        crate::ncm_net::HOST_IPV6,
        port,
    );

    let tx_periodic = mdns_tx.clone();
    let pkt_periodic = announce_pkt.clone();
    let stop_periodic = std::sync::Arc::clone(&stop);
    tokio::spawn(async move {
        let v4_mcast = SocketAddr::new(IpAddr::V4(std::net::Ipv4Addr::new(224, 0, 0, 251)), 5353);
        let v6_mcast = SocketAddr::new(
            IpAddr::V6(std::net::Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 0x00fb)),
            5353,
        );
        let mut tick = 0u32;
        while !stop_periodic.load(std::sync::atomic::Ordering::Relaxed) {
            let _ = tx_periodic.send_to(v4_mcast, pkt_periodic.clone());
            let _ = tx_periodic.send_to(v6_mcast, pkt_periodic.clone());
            let delay_ms = if tick < 6 { 500 } else { 2500 };
            tick = tick.saturating_add(1);
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }
    });

    tokio::spawn(async move {
        let v4_mcast = SocketAddr::new(IpAddr::V4(std::net::Ipv4Addr::new(224, 0, 0, 251)), 5353);
        let v6_mcast = SocketAddr::new(
            IpAddr::V6(std::net::Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 0x00fb)),
            5353,
        );
        while !stop.load(std::sync::atomic::Ordering::Relaxed) {
            match tokio::time::timeout(Duration::from_millis(400), mdns_rx.recv()).await {
                Ok(Some((src, pkt))) => {
                    if pkt.len() >= 12 {
                        let flags = u16::from_be_bytes([pkt[2], pkt[3]]);
                        let qd = u16::from_be_bytes([pkt[4], pkt[5]]);
                        if (flags & 0x8000) == 0 && qd > 0 {
                            let _ = mdns_tx.send_to(v4_mcast, announce_pkt.clone());
                            let _ = mdns_tx.send_to(v6_mcast, announce_pkt.clone());
                            let _ = mdns_tx.send_to(src, announce_pkt.clone());
                        }
                    }
                }
                Ok(None) => break,
                Err(_) => {}
            }
        }
    });
}

/// Best-effort automatic `APValeria` (`IsValeria: true`) endpoint activation over USB DirectLink (`en2`).
/// Succeeds automatically whenever the device has an active System PerDevice / Rapport pairing identity.
pub(crate) async fn try_apvaleria_auto_activate(
    provider: &dyn IdeviceProvider,
    ncm: &NcmNetStack,
    udid: &str,
    system_buid: &str,
    host_airplay_port: u16,
) -> Result<()> {
    let peer = ncm.wait_for_peer(Duration::from_secs(4)).await?;
    let rp_res = ensure_usb_rp_identity(provider, udid, system_buid).await;

    for _ in 0..2 {
        ncm.query_mdns(&["_rdlink._tcp.local.", "_services._dns-sd._udp.local."]);
        tokio::time::sleep(Duration::from_millis(250)).await;
    }

    let _ = ncm.mdns_records();
    let rdlink_port = ncm
        .find_mdns_service_port("_rdlink._tcp")
        .map(|r| r.port)
        .ok_or_else(|| anyhow!("Layanan _rdlink._tcp belum ditemukan di en2"))?;

    let peer_now = ncm.peer_info().unwrap_or(peer);
    let peer_ip = peer_now
        .peer_ipv4
        .map(IpAddr::V4)
        .or_else(|| peer_now.peer_ipv6.map(IpAddr::V6))
        .ok_or_else(|| anyhow!("Alamat IP USB DirectLink iPhone belum siap"))?;

    let rp = rp_res?;
    let (ugl_port, _) = discover_ugl_port_via_rapport(ncm, peer_ip, rdlink_port, &rp).await?;
    send_valeria_activate_command(ncm, peer_ip, ugl_port, host_airplay_port, Some(&rp)).await
}
