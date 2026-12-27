# Changelog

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
