# Rancangan Fitur Live Streaming (YouTube & TikTok RTMP/RTMPS)

Status: **Draft / MVP di branch `live-streaming`** (terpisah dari `main`)

## 1. Tujuan
Menambahkan kemampuan siaran langsung (live streaming) langsung dari ScreenX ke **YouTube Live**, **TikTok Live**, dan **Custom RTMP/RTMPS** tanpa mengganggu fitur mirroring USB maupun perekaman MP4 lokal.

## 2. Arsitektur Ringkas
- **Modul baru `src/streamer.rs`**: Menangani sesi FFmpeg (`bin/ffmpeg.exe`) dengan output **FLV (`-f flv`)** ke endpoint `rtmp://` atau `rtmps://`.
- **Zero-copy tap terpisah**:
  - `FrameStore::streamer_yuv_tap` di `src/state.rs` (klon `Arc<YuvVideoFrame>` O(1) setelah frame dikirim ke D3D11).
  - `AudioPlayer::streamer_tap` di `src/audio.rs` (PCM 48 kHz stereo pre-mute).
  - Dengan tap terpisah, **Rekam MP4** dan **Live Streaming** dapat berjalan independen maupun bersamaan.
- **Berbagi helper FFmpeg & encoder**: Memanfaatkan `resolve_ffmpeg_exe`, `ResolvedEncoder`, dan `resolve_encoder` dari `src/recorder.rs` (hardware encoder lebih dulu dengan fallback otomatis ke CPU `libx264`).

## 3. Preset Platform
| Platform | Server URL Default | Catatan |
| --- | --- | --- |
| **YouTube Live** | `rtmps://a.rtmp.youtube.com/live2` | Paling mudah; setiap akun aktif bisa ambil Stream Key dari YouTube Studio. |
| **TikTok Live** | Diisi pengguna (`rtmps://push-...`) | Tidak semua akun TikTok punya Stream Key langsung; alternatif resmi tetap melalui **Virtual Camera** ScreenX ke TikTok LIVE Studio. |
| **Custom RTMP** | Bebas (`rtmp://` / `rtmps://`) | Cocok untuk Twitch, Kick, server lokal, atau relay lain. |

*Catatan keamanan*: ScreenX **tidak** mengintegrasikan login/cookies TikTok tidak resmi. Pengguna cukup menempelkan Server URL dan Stream Key milik sendiri.

## 4. Keamanan & Validasi
- Validasi skema URL hanya `rtmp://` atau `rtmps://` (menolak skema file/http/lainnya).
- **Masking Stream Key** (`redact_stream_key` & `target_url_masked`) sehingga key tidak pernah muncul di log, pesan error, atau diagnostic dump.
- Rencana tahap lanjut: penyimpanan Stream Key terenkripsi menggunakan Windows DPAPI.

## 5. Ketahanan Koneksi
- Parameter encoding live: CBR stabil (`-b:v`, `-maxrate`, `-bufsize`), GOP/keyframe tiap 2 detik (`fps * 2`), audio AAC 48 kHz stereo.
- Status sesi: `Offline` → `Connecting` → `Live` → `Reconnecting` → `Error`.
- Penutupan bersih saat **Stop Live** tanpa memutus sesi mirroring USB.

## 6. Live Chat Ringan (Tanpa WebView/Chromium)
Agar penggunaan RAM tetap sangat rendah:
- **Jangan tanam browser/WebView** di dalam ScreenX (bisa memakan 150–400 MB RAM).
- **Ring buffer pesan terbatas**: Simpan maksimal **50 pesan terakhir** saja di memori (`VecDeque`).
- **YouTube Live Chat**: Bisa diambil lewat HTTP ringan ke YouTube Data API v3 (`liveChatMessages.list`) dengan polling hemat.
- **TikTok Live Chat**: TikTok tidak punya API publik resmi; gunakan **bridge WebSocket lokal** opsional atau tombol buka popup chat di browser agar inti aplikasi Rust tetap super ringan.

## 7. Referensi Eksternal
- **RayrenSX/iPhoneMirror (Mirract)**: Referensi arsitektur mirroring Windows dengan D3D11 + output streaming RTMP/SRT/WHIP & Virtual Camera.
