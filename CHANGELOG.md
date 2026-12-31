# Changelog

## [0.0.22] - 2026-12-31
- **Eliminate Mirroring Delay & Slow-Motion (`src/avcodec_dec.rs`, `src/state.rs`)**: Defaulted iOS USB mirroring to Native Retina **H.264 4:4:4** (`prefer_hevc_444: false`) with multi-core `FF_THREAD_FRAME` (`3` workers for H.264 4:4:4 ~298 fps, `4` for HEVC 4:4:4 ~201 fps, keeping `Zero-Delay Slice` for 4:2:0 CPU fallback) so real 28 Mbps single-slice gaming never stalls into slow-motion or 64-frame queue purges.
- **Smooth Cellular / iPhone Tethering Live Streaming (`src/streamer.rs`, `src/ui/panels.rs`)**: Added async per-target FFmpeg `fifo` (`drop_pkts_on_overflow=1`, `restart_with_keyframe=1`, `attempt_recovery=1`) for both single-target FLV and multi-target `tee`, fixed `v_thread`/`a_thread` stall burst resync, enabled loopback `TCP_NODELAY`, lowered streamer feeder threads to `THREAD_PRIORITY_BELOW_NORMAL` so live scaling never starves mirroring, surfaced live upload congestion warnings, and added `2500`/`3500 kbps` bitrate presets for mobile tethering.
- **Stop TikTok Chat Bridge Reconnect Storm (`scripts/live-chat-bridge.py`)**: Switched `TikTokLiveClient.start()` -> `client.connect()` so TikTok live chat holds a single WebSocket instead of leaking & reconnecting every 10 seconds during a broadcast.

## [0.0.21] - 2026-12-31
- **Lower Mirroring Latency & 144 Hz Pacer Stability (`src/avcodec_dec.rs`, `src/render_engine.rs`, `src/state.rs`)**: Switched H.264 & 4:2:0 CPU fallback decoding to `AV_CODEC_FLAG_LOW_DELAY` + `FF_THREAD_SLICE` (0-frame decoder buffering), reduced HEVC 4:4:4 CPU frame depth (`3 -> 2` workers), capped `yuv_pacing_queue` at 2 slots, tightened VBlank cushion and wake lead (`3.5 ms`), and fixed the `NativeVSyncPacer` drop-gap feedback loop that could lock presentation near `59.1 fps` after `40 -> 60 fps` ramps.
- **RTMP / RTMPS Live Stream Reliability (Issue #1) (`src/streamer.rs`, `src/ui/mod.rs`)**: Caught fatal RTMP/RTMPS/TLS FFmpeg stderr errors and early process exits immediately, delayed `Connecting -> Live` until frames drain, auto-cleaned failed `LiveStreamer` handles on UI poll, normalized YouTube `rtmps://a.rtmp.youtube.com` -> `a.rtmps.youtube.com` and bare Kick `*.live-video.net` URLs (`+/app`), added explicit H.264 High profile & BT.709 color tags, and standardized English live-stream error messages.
- **Zero-Quota YouTube Live Chat & Caching (`src/youtube_oauth.rs`, `src/ui/mod.rs`, `scripts/live-chat-bridge.py`)**: Prioritized InnerTube / bridge live-chat capture to avoid exhausting daily YouTube Data API v3 quota, cached RTMP URL/key locally, added opt-in `Auto-stop (API)` toggle, stopped polling cleanly on `403 quotaExceeded`, and relaxed fallback polling intervals.
- **Live Streaming RAM & Bitrate Tuning (`src/avcodec_dec.rs`, `src/main.rs`, `src/streamer.rs`, `src/ui/panels.rs`)**: Reduced live streaming working set by ~81 MB (private bytes ~235 MB) via tighter FFmpeg buffers/threads and conditional replay-buffer wiring, defaulted livestream bitrate to `9000 kbps`, and added `8000 kbps` option.
- **Full 7-Language UI Localization & Layout Polish (`src/i18n.rs`, `src/ui/panels.rs`, `src/ui/mod.rs`)**: Translated all Live Stream and Live Chat UI strings across all 7 languages, compacted Settings/Live Chat headers, and added status dot indicators.
- **Elevated Silent Self-Updater & Docs (`src/updater.rs`, `README.md`)**: Added UAC elevation fallback (`ShellExecuteW("runas")`) with quoted `/DIR=` paths when updating Program Files installs, and documented the official TikTok × Streamlabs LIVE access application steps in `README.md`.

## [0.0.20] - 2026-12-30
- Added multi-RTMP live streaming (YouTube Live, TikTok Live via Streamlabs, Twitch, Kick, Facebook, Custom), unified live chat bridge, responsive portrait layout, smooth Settings scroll, and system-wide Program Files installer default.

## [0.0.19] - 2026-12-27
- **Static CRT Linking (`.cargo/config.toml`, `vcam_dll/.cargo/config.toml`)**: Built `screenx.exe` and `screenx_vcam.dll` with `-C target-feature=+crt-static` on `x86_64-pc-windows-msvc` to remove runtime dependency on `VCRUNTIME140.dll` / VC++ Redistributable on clean Windows 10/11 systems.
- **Standalone Bundled FFmpeg 9.1 Essentials CLI (`scripts/build-installer.ps1`, `installer/ScreenX.iss`, `scripts/install.ps1`)**: Staged verified Gyan.dev `ffmpeg-9.1-essentials_build.zip` (GPLv3, SHA-256 checked) in `third_party/ffmpeg-cli/` and installed it to `{app}\bin\ffmpeg.exe` (with `FFMPEG-CLI-LICENSE.txt` and `FFMPEG-CLI-README.txt`) for out-of-the-box MP4 recording & Instant Replay, isolated from the LGPL v3 mirroring decoder DLLs in `{app}\`. Added `-FfmpegCliSha256` and `-SkipFfmpegCliDownload` options, `.gitignore` entry, and `THIRD_PARTY_NOTICES.md` disclosure.
- **Installer & Uninstall Hygiene (`installer/ScreenX.iss`, `scripts/install.ps1`)**: Added `{app}\bin\ffmpeg.exe` locked-file evacuation and empty `{app}\bin` directory cleanup on uninstall, updated `LGPL v3` and `iOS, iPadOS & Android` metadata, and updated `install.ps1` to copy runtime DLLs and bundled FFmpeg CLI when present.
- **Audio Lock Contention Fix (`src/audio.rs`)**: Resampled incoming PCM before acquiring the ring-buffer lock and replaced the heap allocation in the 64-frame stereo overlap-blend trim path with a fixed stack buffer to avoid stalling the WASAPI callback.
- **Updater Fail-Closed Checksum (`src/updater.rs`)**: Rejected release downloads missing a `.sha256` checksum asset instead of skipping verification.
- **Android AOA 2.0 Parser & Re-Enumeration Hardening (`src/usb_aoa.rs`)**: Capped `WireFrameParser` buffer growth at `WIRE_MAX_PAYLOAD * 2` and preferred matching `target_id` during the first 3 seconds of accessory re-enumeration.
- **USB Driver Helper Hardening (`src/usb_driver.rs`)**: Stripped control characters and trailing path chars in `sanitize_driver_name`, passed the sanitized name to elevated driver helper invocations, separated `Apple_USB` / `Android_USB` fallback prefixes, and removed unused wrapper functions.

## [0.0.18] - 2026-12-27
- Updated release metadata and README for iOS & Android USB mirroring.
- Kept `android-v*` releases non-latest and filtered PC setup assets in updater/CI.
- Added `THIRD_PARTY_NOTICES.md`, LGPL v3 alignment, `-SkipFfmpegDownload` / `-FfmpegSha256`, and `apply_fairplay_ekey` bounds guard.

## [0.0.17] - 2026-12-25
- Fixed render/decoder/recorder frame pacing and drop issues.

## [0.0.16] - 2026-12-25
- Enabled Native Retina HEVC 4:4:4 (`hvc1`) by default with Video toggle.

## [0.0.15] - 2026-12-25
- Added in-app self-updater, pre-allocated USB ring, and bitrate telemetry.

## [0.0.14] - 2026-12-25
- Fixed warm-plug bitrate stall, boosted USB ingest priority, and trimmed RGBA cache.
