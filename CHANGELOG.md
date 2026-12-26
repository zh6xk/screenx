# Changelog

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
