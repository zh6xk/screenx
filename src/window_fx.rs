use crate::state::GlassStyle;

/// Apply Windows 10/11 frosted glass (Acrylic / Mica), DWM rounded corners,
/// and DWM dark mode titlebar hints to the native `eframe` window.
#[cfg(windows)]
pub fn apply_window_effects(frame: &eframe::Frame, style: GlassStyle, dark_mode: bool) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Dwm::{
        DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
        DwmSetWindowAttribute,
    };
    use window_vibrancy::{apply_acrylic, apply_mica, clear_acrylic, clear_mica};

    // 1. Apply DWM rounded corners & dark mode preference
    if let Ok(handle) = raw_window_handle::HasWindowHandle::window_handle(frame) {
        if let raw_window_handle::RawWindowHandle::Win32(win32) = handle.as_raw() {
            let hwnd = HWND(win32.hwnd.get() as *mut std::ffi::c_void);
            unsafe {
                let corner = DWMWCP_ROUND;
                let _ = DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_WINDOW_CORNER_PREFERENCE,
                    &corner as *const _ as *const _,
                    std::mem::size_of_val(&corner) as u32,
                );

                let dark: i32 = if dark_mode { 1 } else { 0 };
                let _ = DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_USE_IMMERSIVE_DARK_MODE,
                    &dark as *const _ as *const _,
                    std::mem::size_of_val(&dark) as u32,
                );
            }
        }
    }

    // 2. Apply frosted glass backdrop via window-vibrancy
    let _ = clear_acrylic(frame);
    let _ = clear_mica(frame);

    match style {
        GlassStyle::FrostedAcrylic => {
            let tint = if dark_mode {
                Some((18, 20, 26, 155))
            } else {
                Some((244, 246, 250, 175))
            };
            let _ = apply_acrylic(frame, tint);
        }
        GlassStyle::FrostedMica => {
            if apply_mica(frame, Some(dark_mode)).is_err() {
                // Windows 10 fallback when Mica is unavailable: use Acrylic
                let tint = if dark_mode {
                    Some((18, 20, 26, 155))
                } else {
                    Some((244, 246, 250, 175))
                };
                let _ = apply_acrylic(frame, tint);
            }
        }
        GlassStyle::Solid => {}
    }
}

#[cfg(not(windows))]
pub fn apply_window_effects(_frame: &eframe::Frame, _style: GlassStyle, _dark_mode: bool) {}
