# Changelog

## [0.0.29] - 2027-01-01
- **Fix Recurring Mid-Session iOS/iPadOS USB Cable Disconnects (`src/usb_dock.rs`)**:
  - Permanently disarmed `LowBitrateWatchdog` once a healthy `>=11.5 Mbps` stream is confirmed and gated cold-start checks on fresh incoming video frames, eliminating false-triggers on normal VBR dips (menus, lobbies, dark/loading screens) and removing the `WarmRefresh` CFG=5 teardown race that crashed iPadOS USB sessions.
  - Cleared `cvrp_active` on cold-start `HPD0 -> HPD1` refresh and allowed `SYNC_CVRP` rebinding whenever the previous video ref has been silent `>=1.5s`, preventing the 60 Hz `Secondary SYNC cvrp` `0xFFFFCD92` rejection storm.
- **UI Craft & Layout Overhaul (`src/ui/theme.rs`, `src/ui/mod.rs`, `src/ui/panels.rs`, `src/i18n.rs`)**:
  - Kept the signature Midnight Sapphire (dark) & Ice-Blue (light) palette while centralizing all 65 previously hardcoded RGB values into `MacPalette` tokens and removing dark-mode card drop shadows.
  - Standardized all chrome, bars, cards, buttons, inputs, and accordion panels onto a 4px spatial grid (`40px` Home bar, `36px` streaming bar, `28px` uniform row controls, `32px` primary actions) with nested radii (`12 -> 8 -> 6 -> 4`).
  - Loaded native Windows monospace fonts (`CascadiaMono.ttf` / `consola.ttf`) for tabular technical telemetry (FPS, Mbps, recording & live timers, viewer counts, volume/filter percentages, shortcut keycaps) and introduced a consistent 6px studio tally indicator across the top bar, Home devices, Live Stream health, and Live Chat accounts.
  - Replaced the 4-corner gradient `SX` tile with a flat monochrome brand mark, quieted the standby `Chat` toggle and idle toolbar icons, removed decorative icon/dingbat/italic clutter (`★`, `↻`, standalone `Bolt`, dead gradient/wave helpers), and updated all 7 languages to sentence-case headers with Android support and localized Live Chat tooltips.

## [0.0.28] - 2027-01-01
- **Eliminate Recording & Live Stream 35 FPS Freeze-Stutters & 165 ms Video Lag (`src/recorder.rs`, `src/streamer.rs`, `src/state.rs`)**:
  - Raised Windows loopback rawvideo TCP `SO_SNDBUF` to `8 MB` (`configure_loopback_video_socket`) with full-frame non-blocking writes + `WSAPoll`, eliminating 70-per-frame `64 KB` AFD `WouldBlock` stalls (`p95` write time dropped `28×` from `31.4 ms` to `1.1 ms` on `2556×1180`) and removing `BELOW_NORMAL_PRIORITY_CLASS` starvation on the recorder FFmpeg process.
  - Replaced the off-by-one `now > next_due` / `dup_written < 6` duplicate-spam sub-loop (which emitted up to 6 frozen identical frames back-to-back on minor slips without polling fresh frames) with direct fresh-frame CFR catch-up in both recording and live streaming, and added `-bf 0` to `h264_nvenc` recordings for zero B-frame reorder lag and instant timeline scrubbing.
  - Replaced `bounded(2)` `try_send` video taps + redundant double-queued `pending` buffers with a single 2-slot overwrite-oldest `LatestFrameRing` that absorbs 60 Hz USB phase jitter without ever trapping stale frames during encoder init or stalls.
- **Eliminate 50 Hz Mic Chopper & Audio Trim Clicks (`src/recorder.rs`, `src/streamer.rs`)**:
  - Required full-chunk microphone reads in `mix_phone_and_mic_chunk` so 10 ms WASAPI callbacks never leave 10 ms trailing zero-silence gaps inside 20 ms chunks.
  - Tightened `phone_ring`/`mic_ring` ceiling to `110 ms` (trim target `50 ms`) with 64-frame stereo overlap-crossfade (`trim_pcm_ring_smooth`) for tighter lip-sync and click-free recovery.

- **Fix Cold Plug-In & Mid-Session Low iOS USB Dock Bitrate (`src/usb_dock.rs`)**:
  - Preloaded `avcodec` before activating `CFG=5` and pre-warmed `DockVideoSink` before Phase 1 so cold plug-ins never stall `255 ms` on DLL load or `30 ms` on Frame #1 (`ConsumedAtLeast16msLate`).
  - Added `LowBitrateWatchdog` to detect iOS sticky `5–8 Mbps` QoS downgrades at active `>=50 fps` Retina 4:4:4 motion (both on cold plug-in and mid-session) and auto-recover via in-place `HPD0 -> HPD1` display refresh or seamless warm `CFG=5` reset back to `25–30 Mbps` without false triggers on static screens.

## [0.0.27] - 2027-01-01
- **Eliminate Recording & Live Stream Audio Dropouts / Stutter (`src/recorder.rs`, `src/streamer.rs`)**:
  - Restored smooth real-time wall-clock pacing (`10 ms` / `20 ms`) paired with a `45 ms` USB/WASAPI preroll cushion and `150 ms` ring cap on `a_thread` under the master-slave lockstep ceiling, stopping `v_thread` frame ticks and catch-up bursts from draining `phone_ring`/`mic_ring` dry into `10–60 ms` dead-silence holes.
  - Stopped resetting `prerolled = false` on transient empty reads and allowed partial-tail mic reads (`>= half chunk`) so 1–2 ms WASAPI jitter never mutes whole mic chunks.
- **Eliminate Visual Frame-Freeze Stutters & Mid-Frame Stop Crashes (`src/recorder.rs`, `src/streamer.rs`)**:
  - Upgraded `blit_u8_plane` so **all** `Deg90` and `Deg270` blits (including I444→I420 chroma planes and scaled 1080p/1440p live streams) use `32×32` cache-blocked tiling (5×–10× faster).
  - Removed `THREAD_PRIORITY_BELOW_NORMAL` starvation from recording/live feeder threads, polled fresher frames during CFR catch-up (capped at 3 frames), added bounded VBR `-maxrate` caps (`12M`/`22M`/`36M`) + removed slow multi-GB `-movflags +faststart` second-pass rewrites (with `30s` finalize budget) so long recordings never stall SSD SLC cache or time out on save.
  - Finished any in-progress rawvideo frame before closing TCP on live stream stop (`write_all_interruptible`), eliminating `Packet corrupt / Invalid buffer size` FFmpeg errors.

## [0.0.26] - 2027-01-01
- **Fix iPad (`2360x1640` Source) & `1440p` Live Stream Freeze/Deadlock (`src/streamer.rs`, `src/recorder.rs`)**:
  - Raised the master-slave audio lockstep stall ceiling from `10 ms`/`5 ms` to `120 ms` (above FFmpeg's `16,000 B` = `83.33 ms` `s16le` demuxer read block) paired with real-time chunk pacing whenever audio leads video, eliminating the circular AB-BA deadlock where FFmpeg stalled waiting for an incomplete `s16le` packet while `v_thread` blocked on a `5.5–5.8 MB` high-resolution rawvideo frame.
  - Switched loopback video/audio TCP writers to non-blocking `64 KB` chunked writes instead of Windows blocking `SO_SNDTIMEO = 250 ms`, eliminating Winsock `WSAETIMEDOUT` rawvideo byte duplication and endless timeout stalls on high-resolution frames.
- **Boost PC Microphone Gain Range & Soft-Knee Limiter (`src/state.rs`, `src/recorder.rs`, `src/ui/panels.rs`)**:
  - Expanded PC Mic gain ceiling from `200%` (`+6 dB`) to **`600%`** (`+15.6 dB`) so quiet built-in laptop microphones (e.g. Intel Smart Sound Microphone Arrays) stay clearly audible over loud mobile game audio.
  - Added a transparent `-2.5 dBFS` soft-knee `tanh` limiter (`soft_limit_i16`) on boosted mic and mixed output to prevent harsh digital clipping at high boost levels.

## [0.0.25] - 2026-12-31
- **Eliminate Live Stream & MP4 Recording A/V Sync Delay / Drift (`src/streamer.rs`, `src/recorder.rs`)**:
  - Replaced independent wall-clock audio pacing with **Master-Slave A/V Timeline Lockstep** (`audio_should_wait_for_video`), locking sample-counted audio chunks 1:1 to `video_frames_sent` / `video_frames_written`.
  - Prevents `a_thread` from preloading `500–900 ms` of stale audio into the loopback TCP buffer while FFmpeg connects TLS/RTMP or initializes NVENC, and keeps `phone_ring` + `mic_ring` trimmed fresh (`25–65 ms`) across any upload/encoder stall so YouTube & TikTok live streams and replays stay lip-synced within `<= 20 ms` indefinitely.
  - Removed redundant `-af aresample=async=1000` filter latency from `streamer.rs` and replaced mismatched `-use_wallclock_as_timestamps 1` + 4-frame FIFO in `recorder.rs` with exact CFR `-r 60` + 2-slot FIFO locked to the same master-slave A/V clock.

## [0.0.24] - 2026-12-31
- **Android AOA 2.0 Low-Latency & Smoothness Overhaul (`src/usb_aoa.rs`, `src/avcodec_dec.rs`, `android/app/.../MirrorService.kt`, `MainActivity.kt`, `AoaProtocol.kt` -> Android `v0.3.1`)**:
  - Upgraded PC `usb_aoa.rs` from synchronous single-URB `usb_bulk_read` to an **8-slot Async USB Bulk Ring (`8 × 16 KB`)** with 0 ms burst-reaping, boosted session thread priority to `THREAD_PRIORITY_ABOVE_NORMAL` so live streaming never starves Android USB reads, removed the blocking 2-second `KIND_PING` stall on the active read loop, switched `WireFrameParser` to an O(1) read cursor, and auto-requested fresh IDR keyframes on decoder overflow recovery (`avcodec_dec.rs`).
  - Upgraded Android companion `MirrorService.kt` (`v0.3.1`) with 3-tier low-latency `MediaCodec` configuration (`KEY_MAX_B_FRAMES=0`, `KEY_LATENCY=1`, `KEY_LOW_LATENCY=1`, `KEY_PRIORITY=0`, `KEY_OPERATING_RATE`, VBR preferred over frame-skipping CBR, 2s IDR interval, 33 ms repeat cadence), released `MediaCodec` output buffers **before** blocking USB writes so hardware encoding runs in parallel with USB transfer, boosted Android video/audio threads to `THREAD_PRIORITY_URGENT_DISPLAY` / `URGENT_AUDIO`, and tuned default H.264 4:2:0 bitrate to `16 Mbps` for headroom over USB 2.0 AOA.

## [0.0.23] - 2026-12-31
- **RAM & Binary Footprint Reduction (`Cargo.toml`, `src/main.rs`, `src/usb_dock.rs`, `src/render_engine.rs`, `src/ui/mod.rs`)**: Removed legacy AirPlay/NCM modules (`airplay.rs`, `ap_valeria.rs`, `ncm_net.rs`, `playfair.rs`, `playfair_tables.rs`) and 10 unused crypto/compression crates, switched Tokio to `current_thread`, trimmed D3D11 SwapChain to 2 buffers in `LowLatency`/`Off` VSync modes (`3` kept for `NativeSmooth`), and added an optional `Auto-start Live Chat` toggle (`auto_live_chat`) so disabling auto-chat saves `~70-250 MB` RAM while live.
- **Audio Mixer & PC Mic Noise Gate (`src/state.rs`, `src/recorder.rs`, `src/streamer.rs`, `src/ui/panels.rs`)**: Added lock-free real-time `AudioMixerParams` with independent Phone Audio and PC Mic (`0–200%`) volume sliders, quick mute toggles, and a lightweight peak dBFS Noise Gate (`Off` by default, `-60 dB` to `-24 dB` with hysteresis & `220 ms` hold) active in both MP4 recording and Live Streaming.
- **Real-Time Live Stream Health & Per-Platform Indicators (`src/streamer.rs`, `src/ui/panels.rs`, `src/ui/mod.rs`)**: Parsed FFmpeg `-progress pipe:2` telemetry (`kbps`, `fps`, dropped frames) and FIFO/tee status into live green/amber/red per-platform health indicators (`YT`, `TT`, `RTMP`).
- **Rich Unified Live Chat Panel (`src/streamer.rs`, `src/youtube_oauth.rs`, `scripts/live-chat-bridge.py`, `src/ui/panels.rs`)**: Added live viewer counts (YouTube InnerTube + TikTok `RoomUserSeq`), join notices (`JoinEvent` / `WebcastMemberMessage`), YouTube memberships, and highlighted Gift / SuperChat / SuperSticker cards (`GiftEvent` / `WebcastGiftMessage` / `liveChatPaidMessageRenderer`) normalized into one feed, plus clickable `Chat ON/OFF` toggle.
- **1-Click Clean Reconnect USB & Apply TikTok LIVE Button (`src/backend.rs`, `src/ui/mod.rs`, `src/ui/panels.rs`, `src/ui/theme.rs`, `src/i18n.rs`)**: Added a top-bar Clean Reconnect USB button (graceful teardown + reconnect without unplugging) and direct `Apply TikTok LIVE` + `Status` buttons in Live Stream settings when a verified TikTok account does not yet have LIVE access, localized across all 7 languages.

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
