# Phase 3 Security Audit & Hardening Summary

Branch: `sec/phase-3-hardening`

## Findings

1. **Unsafe Surface (`unsafe` blocks)**:
   - Concentrated in Win32/Direct3D 11, USB driver/dock FFI, and FFmpeg dynamic loading (`src/render_engine.rs`, `src/usb_driver.rs`, `src/usb_dock.rs`, `src/avcodec_dec.rs`, `src/d3d11_ui_host.rs`).
   - `src/playfair.rs` has zero `unsafe` blocks outside tests; only two `.expect()` calls in unit tests.
2. **Crypto & Session Key Derivation (`src/airplay.rs`, `src/playfair.rs`)**:
   - Uses `x25519_dalek` (`StaticSecret`), `ed25519-dalek`, `ring`, `aes`, `chacha20poly1305`, and `sha2::Sha512`.
   - Hardened `apply_fairplay_ekey` with an explicit upper-bound check (`MAX_EKEY_LEN = 4096`) and empty-input rejection to guard against oversized/malformed RTSP/bplist `ekey` payloads.
   - Note: `src/playfair.rs` & `src/playfair_tables.rs` remain flagged for provenance/legal review (Phase 1).
3. **Updater & Network Integrity (`src/updater.rs`)**:
   - Enforces `https://` GitHub release URL parsing, asset name filtering (`ScreenX-Setup-*-x64.exe`), `android*` tag exclusion, and streaming SHA-256 verification.
4. **USB & Input Validation (`src/usb_driver.rs`, `src/usb_dock.rs`)**:
   - High density of `.unwrap()`/`.expect()` in `src/usb_dock.rs` (76) and `src/airplay.rs` (20) — recommended follow-up for phased replacement with `Result` propagation on untrusted packet paths.

## Hardening Applied

- `src/airplay.rs`: Added `MAX_EKEY_LEN` bounds check in `apply_fairplay_ekey`.
- `docs/SECURITY_AUDIT.md`: Recorded baseline audit and follow-up priorities.