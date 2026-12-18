use crate::state::GlassStyle;

/// Apply Windows 10/11 frosted glass (Acrylic / Mica), DWM rounded corners,
/// and DWM dark mode titlebar hints directly via Win32 DWM APIs (zero external crates).
#[cfg(windows)]
pub fn apply_window_effects(
    hwnd_raw: isize,
    style: GlassStyle,
    dark_mode: bool,
    maximized_or_fullscreen: bool,
) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Dwm::{
        DWM_SYSTEMBACKDROP_TYPE, DWMWA_SYSTEMBACKDROP_TYPE, DWMWA_USE_IMMERSIVE_DARK_MODE,
        DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND, DWMWCP_ROUND, DwmSetWindowAttribute,
    };

    if hwnd_raw == 0 {
        return;
    }

    let hwnd = HWND(hwnd_raw as *mut std::ffi::c_void);
    unsafe {
        // 1. DWM rounded corners (windowed only; square corners when maximized/fullscreen
        //    so Windows 11 DWM never shifts the frameless client rect by +1px vertically!)
        let corner = if maximized_or_fullscreen {
            DWMWCP_DONOTROUND
        } else {
            DWMWCP_ROUND
        };
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &corner as *const _ as *const _,
            std::mem::size_of_val(&corner) as u32,
        );

        // 2. DWM immersive dark mode
        let dark: i32 = if dark_mode { 1 } else { 0 };
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark as *const _ as *const _,
            std::mem::size_of_val(&dark) as u32,
        );

        // 3. Windows 11 native backdrop (DWMSBT_NONE=1, DWMSBT_MAINWINDOW=2 Mica, DWMSBT_TRANSIENTWINDOW=3 Acrylic)
        let backdrop = match style {
            GlassStyle::Solid => DWM_SYSTEMBACKDROP_TYPE(1),
            GlassStyle::FrostedMica => DWM_SYSTEMBACKDROP_TYPE(2),
            GlassStyle::FrostedAcrylic => DWM_SYSTEMBACKDROP_TYPE(3),
        };
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE,
            &backdrop as *const _ as *const _,
            std::mem::size_of_val(&backdrop) as u32,
        );
    }
}

#[cfg(not(windows))]
pub fn apply_window_effects(
    _hwnd_raw: isize,
    _style: GlassStyle,
    _dark_mode: bool,
    _maximized_or_fullscreen: bool,
) {
}

/// Gently asks the Windows kernel memory manager to reclaim transient working-set pages
/// (such as one-time font parsing or freed video buffers) without hurting active hot pages.
#[cfg(windows)]
pub fn trim_working_set() {
    use windows::Win32::System::Threading::{GetCurrentProcess, SetProcessWorkingSetSize};
    unsafe {
        let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}

#[cfg(not(windows))]
pub fn trim_working_set() {}
