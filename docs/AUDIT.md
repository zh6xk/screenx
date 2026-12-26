# ScreenX Audit & Baseline (Fase 0)

Tanggal: 2026-12-27  
Branch / Commit: `main` @ `d95f0e4` (setelah rilis `v0.0.18` / `c1dc9ab`)  
Catatan: Audit dilakukan **tanpa mengubah kode** dan **tanpa membuat branch baru** sesuai instruksi eksekusi Fase 0.

## 1. Peta Arsitektur & Alur Data

### iOS / iPadOS (Wired USB)
- **USB Dock Connector (`src/usb_dock.rs`, `src/ap_valeria.rs`, `src/ncm_net.rs`)**:
  - Enumerasi perangkat Apple via `libusb0.dll` (`src/usb_driver.rs`), deteksi mode Valeria/QuickTime (`0x2A`) dan fallback DirectLink/NCM.
  - Sesi Lockdown & pairing melalui crate `idevice` (`usbmuxd`, `pair`, `heartbeat`, `syslog_relay`).
  - Dekripsi/handshake kontrol: `src/ap_valeria.rs` (SRP/Ed25519/X25519/ChaCha20-Poly1305) dan `src/airplay.rs` (loopback-only `127.0.0.1` RTSP/mirroring/audio/timing).
  - Video/Audio: H.264/HEVC Annex-B (`src/video.rs`) -> in-process `avcodec` (`src/avcodec_dec.rs`, `avcodec-61.dll` / `avutil-59.dll` / `swresample-5.dll`) -> `FrameStore` (`src/state.rs`).
- **Render & Output**: `src/render_engine.rs` (Win32 + Direct3D 11 Flip Model, shader HLSL/DXBC, fallback D3D9/OpenGL) + `src/d3d11_ui_host.rs` + `src/ui/` (`egui`), `src/audio.rs` (WASAPI via `cpal`), `src/recorder.rs` (MP4/replay via loopback TCP `127.0.0.1` ke `ffmpeg`), `src/vcam.rs` + `vcam_dll/` (Virtual Camera & Audio).

### Android (Wired USB AOA 2.0)
- **Companion APK (`android/`)**: `MainActivity.kt` & `MirrorService.kt` (`MediaProjection` + `AudioRecord` + hardware encoder) -> `AoaProtocol.kt`.
- **Host Windows (`src/usb_aoa.rs`, `src/backend.rs`)**: AOA 2.0 handshake (`18D1:2D00/2D01/2D04/2D05`), auto-install `libusb-win32` (`src/usb_driver.rs`), framing `SXAM` -> decoder video & audio 48 kHz stereo PCM -> `FrameStore` -> `render_engine.rs` / `audio.rs`.

## 2. Hasil Baseline Build & Uji (Apa Adanya)

| Perintah | Hasil | Catatan |
|---|---|---|
| `cargo fmt --check` | **FAIL** (exit 1) | Diff formatting pada `src/usb_dock.rs`, `src/usb_driver.rs`, `src/vcam.rs`, `src/video.rs`, dll. |
| `cargo clippy --all-targets -- -D warnings` | **PASS** (exit 0) | 0 warning |
| `cargo test` | **PASS** (exit 0) | 53 passed, 0 failed, 2 ignored (live USB probes) |
| `cargo build --release` | **RUNNING** (`job_20261227_044436_3fc457`) | Masih berjalan saat batas tool call tercapai; `vcam_dll` & `gradle assembleDebug` belum sempat tereksekusi penuh |
| `cargo audit` | **NOT INSTALLED** | Subcommand tidak tersedia di mesin ini |
| `cargo deny check` | **NOT INSTALLED** | Subcommand tidak tersedia di mesin ini |

## 3. Scan Secret & Kebersihan Repo
- **Working tree & git history**: Tidak ditemukan secret/token/keystore/private-key yang ter-commit. Referensi `e_private_key` di `src/ap_valeria.rs:453` adalah variabel penandatanganan runtime, dan `src/usb_driver.rs:1801` adalah komentar pencegahan kebocoran `CERT_KEY_PROV_INFO`.
- **Catatan proses**: Sebelumnya ditemukan proses `screenx.exe` lama yang mengunci `target\release\screenx.exe` saat build installer `v0.0.18`.

## 4. Temuan Berperingkat

### Kritis
1. **Lisensi FairPlay v3 vs MIT (`src/playfair.rs:8-11`, `src/playfair_tables.rs`, `LICENSE:1-21`)**: Implementasi FairPlay v3 (`playfair`) berada di repo berlisensi MIT dengan asal/legalitas belum terverifikasi.
2. **Instalasi sertifikat self-signed ke `LocalMachine\Root` & `TrustedPublisher` (`src/usb_driver.rs:1754-1966`)**: Membuat sertifikat self-signed dan memasukkannya ke trust store mesin untuk menandatangani driver/katalog.

### Tinggi
1. **Rilis APK Android memakai `assembleDebug` (`.github/workflows/build-android-apk.yml:44-57`)**: Belum memakai `assembleRelease` + signing terkelola.
2. **Updater tidak fail-closed pada SHA-256 (`src/updater.rs:383-407`)**: Verifikasi SHA-256 hanya berjalan jika `sha256_url` ada (`if let Some(sha_url) = &rel.sha256_url`).
3. **Ketidakcocokan versi/lisensi FFmpeg (`README.md:69,157` vs `third_party/ffmpeg-lgpl/FFMPEG-LICENSE.txt:1-3`)**: Dokumentasi menyebut LGPL-2.1, sedangkan teks lisensi yang disertakan adalah LGPL v3.

### Sedang
1. **Tidak ada CI Windows & Release draft workflow (`.github/workflows/`)**: Hanya ada `build-android-apk.yml`; belum ada `ci.yml` dan `release.yml`.
2. **File besar & kompleksitas tinggi**: `src/usb_dock.rs` (7794 baris), `src/playfair_tables.rs` (6184), `src/render_engine.rs` (5002), `src/ui/mod.rs` (3861), `src/recorder.rs` (3504).
3. **`unsafe` & `unwrap`/`expect` padat**: Ditemukan kemunculan `\bunsafe\b` dan `.(unwrap|expect)(` di `src/` (termasuk test); profil release memakai `panic = "abort"`.
4. **Pemuatan DLL dinamis (`src/avcodec_dec.rs`, `src/usb_driver.rs`, `src/updater.rs`, `src/video.rs`)**: Perlu audit ketat parameter `LoadLibraryExW` / search path agar tahan terhadap DLL hijacking.

### Rendah
1. **Dokumentasi & tampilan repo**: `README.md` belum punya screenshot/folder `docs/images/`, serta beberapa teks log/error masih berbahasa Indonesia (`src/usb_dock.rs`, `src/usb_driver.rs`, `src/recorder.rs`, `src/vcam.rs`).
2. **Tooling audit tidak terpasang**: `cargo-audit` dan `cargo-deny` belum terpasang di environment lokal.