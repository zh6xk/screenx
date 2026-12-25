//! Ultra-lightweight Pure Rust Win32 + Direct3D 11 `egui` window host.
//!
//! Replaces `eframe` + `wgpu` + `winit` + `glutin` + OpenGL with a single-GPU-API
//! Direct3D 11 Flip-Model host (~0% idle CPU, zero OpenGL/DX12/wgpu driver overhead,
//! pre-compiled DXBC shaders with zero runtime `d3dcompiler_47.dll` dependency).

#![cfg(windows)]

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::{size_of, zeroed};
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use anyhow::{Result, anyhow};
use egui::{
    CursorIcon, Event, Key, Modifiers, MouseWheelSource, MouseWheelUnit, OutputCommand,
    PointerButton, Pos2, RawInput, Rect, ResizeDirection, TextureFilter, TextureId,
    TextureOptions, TextureWrapMode, TouchPhase, Vec2, ViewportCommand, ViewportId, ViewportInfo,
    WindowLevel,
};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1,
    D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_INDEX_BUFFER, D3D11_BIND_SHADER_RESOURCE,
    D3D11_BIND_VERTEX_BUFFER, D3D11_BLEND_DESC, D3D11_BLEND_INV_DEST_ALPHA,
    D3D11_BLEND_INV_SRC_ALPHA, D3D11_BLEND_ONE, D3D11_BLEND_OP_ADD, D3D11_BOX, D3D11_BUFFER_DESC,
    D3D11_COLOR_WRITE_ENABLE_ALL, D3D11_CPU_ACCESS_WRITE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CULL_NONE, D3D11_FILL_SOLID, D3D11_FILTER_MIN_MAG_MIP_LINEAR,
    D3D11_FILTER_MIN_MAG_MIP_POINT, D3D11_INPUT_ELEMENT_DESC, D3D11_INPUT_PER_VERTEX_DATA,
    D3D11_MAP_WRITE_DISCARD, D3D11_MAPPED_SUBRESOURCE, D3D11_RASTERIZER_DESC,
    D3D11_RENDER_TARGET_BLEND_DESC, D3D11_SAMPLER_DESC, D3D11_SDK_VERSION,
    D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_TEXTURE_ADDRESS_MIRROR,
    D3D11_TEXTURE_ADDRESS_WRAP, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_DYNAMIC,
    D3D11_VIEWPORT, D3D11CreateDevice, ID3D11BlendState, ID3D11Buffer, ID3D11Device,
    ID3D11DeviceContext, ID3D11InputLayout, ID3D11Multithread, ID3D11PixelShader,
    ID3D11RasterizerState, ID3D11RenderTargetView, ID3D11SamplerState, ID3D11ShaderResourceView,
    ID3D11Texture2D, ID3D11VertexShader,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM,
    DXGI_FORMAT_R32_UINT, DXGI_FORMAT_R32G32_FLOAT, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_MWA_NO_ALT_ENTER, DXGI_PRESENT, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
    DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
    DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIAdapter, IDXGIDevice1, IDXGIFactory2, IDXGISwapChain1,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, ClientToScreen, EndPaint, GetMonitorInfoW, HBRUSH, MONITOR_DEFAULTTONEAREST,
    MONITORINFO, MonitorFromWindow, PAINTSTRUCT, ValidateRect,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
    VK_BACK, VK_CONTROL, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_F1, VK_F24, VK_HOME, VK_INSERT,
    VK_LEFT, VK_LWIN, VK_MENU, VK_NEXT, VK_OEM_1, VK_OEM_2, VK_OEM_3, VK_OEM_4, VK_OEM_5, VK_OEM_6,
    VK_OEM_7, VK_OEM_COMMA, VK_OEM_MINUS, VK_OEM_PERIOD, VK_OEM_PLUS, VK_PRIOR, VK_RETURN,
    VK_RIGHT, VK_RWIN, VK_SHIFT, VK_SPACE, VK_TAB, VK_UP,
};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CS_DBLCLKS, CS_HREDRAW, CS_VREDRAW, CreatePopupMenu, CreateWindowExW,
    DefWindowProcW, DestroyMenu, DestroyWindow, DispatchMessageW, GWL_STYLE, GetClientRect,
    GetCursorPos, GetMessageW, GetWindowLongPtrW, GetWindowPlacement, GetWindowRect, HICON,
    HTCAPTION, HTCLIENT, HWND_NOTOPMOST, HWND_TOP, HWND_TOPMOST, IDC_ARROW, IDC_CROSS, IDC_HAND,
    IDC_IBEAM, IDC_NO, IDC_SIZEALL, IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE, IDC_WAIT,
    IDI_APPLICATION, IMAGE_ICON, IsIconic, IsWindowVisible, IsZoomed, KillTimer, LR_DEFAULTSIZE,
    LR_LOADFROMFILE, LoadCursorW, LoadIconW, LoadImageW, MF_CHECKED, MF_SEPARATOR, MF_STRING,
    MF_UNCHECKED, MINMAXINFO, MSG, NCCALCSIZE_PARAMS, PM_REMOVE, PeekMessageW, PostMessageW,
    PostQuitMessage, RegisterClassExW, RegisterWindowMessageW, SC_MINIMIZE, SC_SIZE, SW_HIDE,
    SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE, SW_SHOW, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SetCursor, SetForegroundWindow,
    SetTimer, SetWindowLongPtrW, SetWindowPos, ShowWindow, TPM_BOTTOMALIGN, TPM_NONOTIFY,
    TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage, WINDOW_EX_STYLE,
    WINDOW_STYLE, WINDOWPLACEMENT, WM_APP, WM_CHAR, WM_CLOSE, WM_DESTROY, WM_DPICHANGED,
    WM_ENTERSIZEMOVE, WM_ERASEBKGND, WM_EXITSIZEMOVE, WM_GETMINMAXINFO, WM_KEYDOWN, WM_KEYUP,
    WM_KILLFOCUS, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP,
    WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCCALCSIZE, WM_NCLBUTTONDOWN, WM_NULL,
    WM_PAINT, WM_QUERYENDSESSION, WM_ENDSESSION, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETCURSOR, WM_SETFOCUS, WM_SIZE, WM_SYSCOMMAND,
    WM_SYSKEYDOWN, WM_SYSKEYUP, WM_TIMER, WM_XBUTTONDOWN, WM_XBUTTONUP, WNDCLASSEXW,
    WS_CLIPCHILDREN, WS_MAXIMIZEBOX, WS_MINIMIZEBOX, WS_POPUP, WS_SYSMENU, WS_THICKFRAME,
};
use windows::core::{BOOL, Interface, PCSTR, PCWSTR};

const WM_MOUSELEAVE: u32 = 0x02A3;

const WM_APP_REPAINT: u32 = WM_APP + 1;
const WM_APP_TRAY: u32 = WM_APP + 2;
const TRAY_ICON_ID: u32 = 1;
const TRAY_CMD_TOGGLE_SHOW: u32 = 1001;
const TRAY_CMD_FAST_CHARGE: u32 = 1002;
const TRAY_CMD_QUIT: u32 = 1003;
const REPAINT_TIMER_ID: usize = 0x5358;
const SIZEMOVE_TIMER_ID: usize = 0x5359;
const WINDOW_CLASS_NAME: &str = "ScreenXNativeD3D11Window";

/// Pre-compiled DXBC shaders from `src/shaders/egui_d3d11.hlsl` (vs_4_0 / ps_4_0).
/// Zero runtime `d3dcompiler_47.dll` loading!
const EGUI_VS_DXBC: &[u8] = include_bytes!("shaders/egui_vs.dxbc");
const EGUI_PS_DXBC: &[u8] = include_bytes!("shaders/egui_ps.dxbc");

const BASE_FRAMELESS_STYLE: u32 = WS_POPUP.0
    | WS_THICKFRAME.0
    | WS_MINIMIZEBOX.0
    | WS_MAXIMIZEBOX.0
    | WS_SYSMENU.0
    | WS_CLIPCHILDREN.0;

pub struct HostConfig {
    pub title: String,
    pub initial_size: Vec2,
    pub min_size: Vec2,
    pub enable_tray: bool,
}

pub trait NativeEguiApp {
    fn ui(&mut self, ui: &mut egui::Ui, hwnd: isize);
    fn on_close(&mut self) {}
    fn minimize_to_tray_enabled(&self) -> bool {
        false
    }
    fn fast_charge_enabled(&self) -> bool {
        true
    }
    fn toggle_fast_charge_from_tray(&mut self) {}
    fn tray_menu_labels(&self) -> (&'static str, &'static str, &'static str, &'static str) {
        ("Show ScreenX", "Hide to Tray", "USB Fast Charge", "Quit ScreenX")
    }
    /// Called on background `WM_APP_REPAINT` ticks while hidden/minimized; returns `true` to restore & pop up the window.
    fn on_background_tick(&mut self) -> bool {
        false
    }
    /// Checked after each UI frame; returns `true` if the app requests popping the window to the foreground.
    fn take_popup_request(&mut self) -> bool {
        false
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct EguiLocalsCb {
    screen_size: [f32; 2],
    _pad: [f32; 2],
}

struct EguiTextureGpu {
    tex: ID3D11Texture2D,
    srv: ID3D11ShaderResourceView,
    width: u32,
    height: u32,
    options: TextureOptions,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct SamplerKey {
    nearest: bool,
    wrap: u8, // 0=clamp, 1=repeat, 2=mirror
}

impl SamplerKey {
    fn from_options(opts: TextureOptions) -> Self {
        let nearest = matches!(opts.magnification, TextureFilter::Nearest)
            && matches!(opts.minification, TextureFilter::Nearest);
        let wrap = match opts.wrap_mode {
            TextureWrapMode::ClampToEdge => 0,
            TextureWrapMode::Repeat => 1,
            TextureWrapMode::MirroredRepeat => 2,
        };
        Self { nearest, wrap }
    }
}

struct SharedD3d11 {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    ctx_lock: Arc<Mutex<()>>,
}

unsafe impl Send for SharedD3d11 {}
unsafe impl Sync for SharedD3d11 {}

static SHARED_D3D11: Mutex<Option<SharedD3d11>> = Mutex::new(None);

/// Returns the process-wide Direct3D 11 device, immediate context, and serialization lock
/// created by the native UI host so the Direct3D 11 video stage shares ONE GPU driver
/// instance instead of allocating a second ~25-30 MB D3D11 runtime heap.
pub fn shared_d3d11_device() -> Option<(ID3D11Device, ID3D11DeviceContext, Arc<Mutex<()>>)> {
    let guard = SHARED_D3D11.lock();
    guard
        .as_ref()
        .map(|s| (s.device.clone(), s.context.clone(), Arc::clone(&s.ctx_lock)))
}

struct D3d11EguiRenderer {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    ctx_lock: Arc<Mutex<()>>,
    swap_chain: IDXGISwapChain1,
    rtv: Option<ID3D11RenderTargetView>,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    input_layout: ID3D11InputLayout,
    cb: ID3D11Buffer,
    blend_state: ID3D11BlendState,
    rast_state: ID3D11RasterizerState,
    samplers: HashMap<SamplerKey, ID3D11SamplerState>,
    textures: HashMap<TextureId, EguiTextureGpu>,
    vb: Option<ID3D11Buffer>,
    vb_cap_verts: usize,
    ib: Option<ID3D11Buffer>,
    ib_cap_indices: usize,
    scratch_verts: Vec<egui::epaint::Vertex>,
    scratch_indices: Vec<u32>,
    bb_w: u32,
    bb_h: u32,
}

impl D3d11EguiRenderer {
    fn new(hwnd: HWND, width: u32, height: u32) -> Result<Self> {
        let bw = width.max(1);
        let bh = height.max(1);
        unsafe {
            let feature_levels = [
                D3D_FEATURE_LEVEL_11_1,
                D3D_FEATURE_LEVEL_11_0,
                D3D_FEATURE_LEVEL_10_1,
                D3D_FEATURE_LEVEL_10_0,
            ];
            let mut device_opt: Option<ID3D11Device> = None;
            let mut context_opt: Option<ID3D11DeviceContext> = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                windows::Win32::Foundation::HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut device_opt),
                None,
                Some(&mut context_opt),
            )
            .map_err(|e| anyhow!("D3D11CreateDevice (UI) failed: {e}"))?;

            let device = device_opt.ok_or_else(|| anyhow!("UI D3D11 device null"))?;
            let context = context_opt.ok_or_else(|| anyhow!("UI D3D11 context null"))?;
            // Guard shared immediate context across UI thread & video stage thread (`Present` runs unlocked).
            if let Ok(mt) = context.cast::<ID3D11Multithread>() {
                let _ = mt.SetMultithreadProtected(true);
            }

            let dxgi_dev: IDXGIDevice1 = device
                .cast()
                .map_err(|e| anyhow!("UI Query IDXGIDevice1 failed: {e}"))?;
            let _ = dxgi_dev.SetMaximumFrameLatency(1);
            let adapter: IDXGIAdapter = dxgi_dev
                .GetAdapter()
                .map_err(|e| anyhow!("UI GetAdapter failed: {e}"))?;
            let factory: IDXGIFactory2 = adapter
                .GetParent()
                .map_err(|e| anyhow!("UI GetParent(IDXGIFactory2) failed: {e}"))?;

            let try_effects = [
                DXGI_SWAP_EFFECT_FLIP_DISCARD,
                DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
            ];
            let mut sc_opt = None;
            let mut last_err = String::new();
            for effect in try_effects {
                let desc = DXGI_SWAP_CHAIN_DESC1 {
                    Width: bw,
                    Height: bh,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    Stereo: BOOL(0),
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                    BufferCount: 2,
                    Scaling: DXGI_SCALING_STRETCH,
                    SwapEffect: effect,
                    AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                    Flags: 0,
                };
                match factory.CreateSwapChainForHwnd(&device, hwnd, &desc, None, None) {
                    Ok(sc) => {
                        sc_opt = Some(sc);
                        break;
                    }
                    Err(e) => last_err = format!("{e}"),
                }
            }
            let swap_chain =
                sc_opt.ok_or_else(|| anyhow!("UI CreateSwapChainForHwnd failed: {last_err}"))?;
            let _ = factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER);

            let mut vs_opt = None;
            device
                .CreateVertexShader(EGUI_VS_DXBC, None, Some(&mut vs_opt))
                .map_err(|e| anyhow!("UI CreateVertexShader failed: {e}"))?;
            let vs = vs_opt.ok_or_else(|| anyhow!("UI VS null"))?;

            let mut ps_opt = None;
            device
                .CreatePixelShader(EGUI_PS_DXBC, None, Some(&mut ps_opt))
                .map_err(|e| anyhow!("UI CreatePixelShader failed: {e}"))?;
            let ps = ps_opt.ok_or_else(|| anyhow!("UI PS null"))?;

            const _: () = assert!(size_of::<egui::epaint::Vertex>() == 20);
            let input_elems = [
                D3D11_INPUT_ELEMENT_DESC {
                    SemanticName: PCSTR(c"POSITION".as_ptr().cast()),
                    SemanticIndex: 0,
                    Format: DXGI_FORMAT_R32G32_FLOAT,
                    InputSlot: 0,
                    AlignedByteOffset: 0,
                    InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                    InstanceDataStepRate: 0,
                },
                D3D11_INPUT_ELEMENT_DESC {
                    SemanticName: PCSTR(c"TEXCOORD".as_ptr().cast()),
                    SemanticIndex: 0,
                    Format: DXGI_FORMAT_R32G32_FLOAT,
                    InputSlot: 0,
                    AlignedByteOffset: 8,
                    InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                    InstanceDataStepRate: 0,
                },
                D3D11_INPUT_ELEMENT_DESC {
                    SemanticName: PCSTR(c"COLOR".as_ptr().cast()),
                    SemanticIndex: 0,
                    Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                    InputSlot: 0,
                    AlignedByteOffset: 16,
                    InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                    InstanceDataStepRate: 0,
                },
            ];
            let mut il_opt = None;
            device
                .CreateInputLayout(&input_elems, EGUI_VS_DXBC, Some(&mut il_opt))
                .map_err(|e| anyhow!("UI CreateInputLayout failed: {e}"))?;
            let input_layout = il_opt.ok_or_else(|| anyhow!("UI InputLayout null"))?;

            let cb_desc = D3D11_BUFFER_DESC {
                ByteWidth: size_of::<EguiLocalsCb>() as u32,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                MiscFlags: 0,
                StructureByteStride: 0,
            };
            let mut cb_opt = None;
            device
                .CreateBuffer(&cb_desc, None, Some(&mut cb_opt))
                .map_err(|e| anyhow!("UI CreateBuffer(CB) failed: {e}"))?;
            let cb = cb_opt.ok_or_else(|| anyhow!("UI CB null"))?;

            // Premultiplied sRGBA blend matching `egui-wgpu` 0.38
            let mut blend_desc: D3D11_BLEND_DESC = zeroed();
            blend_desc.AlphaToCoverageEnable = BOOL(0);
            blend_desc.IndependentBlendEnable = BOOL(0);
            blend_desc.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: BOOL(1),
                SrcBlend: D3D11_BLEND_ONE,
                DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOp: D3D11_BLEND_OP_ADD,
                SrcBlendAlpha: D3D11_BLEND_INV_DEST_ALPHA,
                DestBlendAlpha: D3D11_BLEND_ONE,
                BlendOpAlpha: D3D11_BLEND_OP_ADD,
                RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
            };
            let mut blend_opt = None;
            device
                .CreateBlendState(&blend_desc, Some(&mut blend_opt))
                .map_err(|e| anyhow!("UI CreateBlendState failed: {e}"))?;
            let blend_state = blend_opt.ok_or_else(|| anyhow!("UI BlendState null"))?;

            let rast_desc = D3D11_RASTERIZER_DESC {
                FillMode: D3D11_FILL_SOLID,
                CullMode: D3D11_CULL_NONE,
                FrontCounterClockwise: BOOL(0),
                DepthBias: 0,
                DepthBiasClamp: 0.0,
                SlopeScaledDepthBias: 0.0,
                DepthClipEnable: BOOL(0),
                ScissorEnable: BOOL(1),
                MultisampleEnable: BOOL(0),
                AntialiasedLineEnable: BOOL(0),
            };
            let mut rast_opt = None;
            device
                .CreateRasterizerState(&rast_desc, Some(&mut rast_opt))
                .map_err(|e| anyhow!("UI CreateRasterizerState failed: {e}"))?;
            let rast_state = rast_opt.ok_or_else(|| anyhow!("UI RasterizerState null"))?;

            let ctx_lock = Arc::new(Mutex::new(()));
            *SHARED_D3D11.lock() = Some(SharedD3d11 {
                device: device.clone(),
                context: context.clone(),
                ctx_lock: Arc::clone(&ctx_lock),
            });

            let mut r = Self {
                device,
                context,
                ctx_lock,
                swap_chain,
                rtv: None,
                vs,
                ps,
                input_layout,
                cb,
                blend_state,
                rast_state,
                samplers: HashMap::new(),
                textures: HashMap::new(),
                vb: None,
                vb_cap_verts: 0,
                ib: None,
                ib_cap_indices: 0,
                scratch_verts: Vec::with_capacity(4096),
                scratch_indices: Vec::with_capacity(8192),
                bb_w: bw,
                bb_h: bh,
            };
            r.rebuild_rtv()?;
            Ok(r)
        }
    }

    fn rebuild_rtv(&mut self) -> Result<()> {
        unsafe {
            self.rtv = None;
            let bb: ID3D11Texture2D = self
                .swap_chain
                .GetBuffer(0)
                .map_err(|e| anyhow!("UI GetBuffer(0) failed: {e}"))?;
            let mut rtv_opt = None;
            self.device
                .CreateRenderTargetView(&bb, None, Some(&mut rtv_opt))
                .map_err(|e| anyhow!("UI CreateRenderTargetView failed: {e}"))?;
            self.rtv = rtv_opt;
            Ok(())
        }
    }

    fn resize(&mut self, w: u32, h: u32) -> Result<()> {
        let bw = w.max(1);
        let bh = h.max(1);
        if bw == self.bb_w && bh == self.bb_h && self.rtv.is_some() {
            return Ok(());
        }
        let lock = Arc::clone(&self.ctx_lock);
        let _ctx_guard = lock.lock();
        unsafe {
            self.context.OMSetRenderTargets(None, None);
            self.rtv = None;
            self.swap_chain
                .ResizeBuffers(0, bw, bh, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SWAP_CHAIN_FLAG(0))
                .map_err(|e| anyhow!("UI ResizeBuffers({bw}x{bh}) failed: {e}"))?;
            self.bb_w = bw;
            self.bb_h = bh;
            self.rebuild_rtv()
        }
    }

    fn get_or_create_sampler(&mut self, opts: TextureOptions) -> Option<ID3D11SamplerState> {
        let key = SamplerKey::from_options(opts);
        if let Some(s) = self.samplers.get(&key) {
            return Some(s.clone());
        }
        let filter = if key.nearest {
            D3D11_FILTER_MIN_MAG_MIP_POINT
        } else {
            D3D11_FILTER_MIN_MAG_MIP_LINEAR
        };
        let addr = match key.wrap {
            1 => D3D11_TEXTURE_ADDRESS_WRAP,
            2 => D3D11_TEXTURE_ADDRESS_MIRROR,
            _ => D3D11_TEXTURE_ADDRESS_CLAMP,
        };
        let desc = D3D11_SAMPLER_DESC {
            Filter: filter,
            AddressU: addr,
            AddressV: addr,
            AddressW: addr,
            MipLODBias: 0.0,
            MaxAnisotropy: 1,
            ComparisonFunc: windows::Win32::Graphics::Direct3D11::D3D11_COMPARISON_NEVER,
            BorderColor: [0.0; 4],
            MinLOD: 0.0,
            MaxLOD: f32::MAX,
        };
        let mut samp_opt = None;
        unsafe {
            if self.device.CreateSamplerState(&desc, Some(&mut samp_opt)).is_ok()
                && let Some(s) = samp_opt
            {
                self.samplers.insert(key, s.clone());
                return Some(s);
            }
        }
        None
    }

    fn apply_textures_set(&mut self, delta: &mut egui::TexturesDelta) {
        if delta.set.is_empty() {
            return;
        }
        let lock = Arc::clone(&self.ctx_lock);
        let _ctx_guard = lock.lock();
        for (id, deltas) in delta.set.drain() {
            for delta in deltas {
                let egui::ImageData::Color(image) = &delta.image;
                let [w, h] = image.resolution();
                if w == 0 || h == 0 {
                    continue;
                }
                const _: () = assert!(size_of::<egui::Color32>() == 4);
                let pixels = image.pixels();
                let bytes: &[u8] = unsafe {
                    std::slice::from_raw_parts(
                        pixels.as_ptr().cast::<u8>(),
                        pixels.len() * 4,
                    )
                };
                let row_pitch = (w * 4) as u32;

                if let Some([px, py]) = delta.pos
                    && let Some(existing) = self.textures.get_mut(&id)
                    && (px as u32) + (w as u32) <= existing.width
                    && (py as u32) + (h as u32) <= existing.height
                {
                    let dst_box = D3D11_BOX {
                        left: px as u32,
                        top: py as u32,
                        front: 0,
                        right: (px + w) as u32,
                        bottom: (py + h) as u32,
                        back: 1,
                    };
                    unsafe {
                        self.context.UpdateSubresource(
                            &existing.tex,
                            0,
                            Some(&dst_box),
                            bytes.as_ptr().cast(),
                            row_pitch,
                            0,
                        );
                    }
                    existing.options = delta.options;
                    continue;
                }

                // Full texture allocation
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: w as u32,
                    Height: h as u32,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let init_data = D3D11_SUBRESOURCE_DATA {
                    pSysMem: bytes.as_ptr().cast(),
                    SysMemPitch: row_pitch,
                    SysMemSlicePitch: 0,
                };
                unsafe {
                    let mut tex_opt = None;
                    if self
                        .device
                        .CreateTexture2D(&desc, Some(&init_data), Some(&mut tex_opt))
                        .is_ok()
                        && let Some(tex) = tex_opt
                    {
                        let mut srv_opt = None;
                        if self
                            .device
                            .CreateShaderResourceView(&tex, None, Some(&mut srv_opt))
                            .is_ok()
                            && let Some(srv) = srv_opt
                        {
                            self.textures.insert(
                                id,
                                EguiTextureGpu {
                                    tex,
                                    srv,
                                    width: w as u32,
                                    height: h as u32,
                                    options: delta.options,
                                },
                            );
                        }
                    }
                }
            }
        }
    }

    fn apply_textures_free(&mut self, delta: &mut egui::TexturesDelta) {
        for id in delta.free.drain() {
            self.textures.remove(&id);
        }
    }

    fn ensure_vertex_buffer(&mut self, needed_verts: usize) -> Result<()> {
        if needed_verts <= self.vb_cap_verts && self.vb.is_some() {
            return Ok(());
        }
        let cap = needed_verts.max(4096).next_power_of_two();
        let desc = D3D11_BUFFER_DESC {
            ByteWidth: (cap * size_of::<egui::epaint::Vertex>()) as u32,
            Usage: D3D11_USAGE_DYNAMIC,
            BindFlags: D3D11_BIND_VERTEX_BUFFER.0 as u32,
            CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
            MiscFlags: 0,
            StructureByteStride: 0,
        };
        let mut vb_opt = None;
        unsafe {
            self.device
                .CreateBuffer(&desc, None, Some(&mut vb_opt))
                .map_err(|e| anyhow!("UI CreateBuffer(VB) failed: {e}"))?;
        }
        self.vb = vb_opt;
        self.vb_cap_verts = cap;
        Ok(())
    }

    fn ensure_index_buffer(&mut self, needed_indices: usize) -> Result<()> {
        if needed_indices <= self.ib_cap_indices && self.ib.is_some() {
            return Ok(());
        }
        let cap = needed_indices.max(8192).next_power_of_two();
        let desc = D3D11_BUFFER_DESC {
            ByteWidth: (cap * size_of::<u32>()) as u32,
            Usage: D3D11_USAGE_DYNAMIC,
            BindFlags: D3D11_BIND_INDEX_BUFFER.0 as u32,
            CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
            MiscFlags: 0,
            StructureByteStride: 0,
        };
        let mut ib_opt = None;
        unsafe {
            self.device
                .CreateBuffer(&desc, None, Some(&mut ib_opt))
                .map_err(|e| anyhow!("UI CreateBuffer(IB) failed: {e}"))?;
        }
        self.ib = ib_opt;
        self.ib_cap_indices = cap;
        Ok(())
    }

    fn paint(
        &mut self,
        primitives: &[egui::ClippedPrimitive],
        ppp: f32,
        clear_color: [f32; 4],
    ) -> Result<()> {
        let Some(rtv) = self.rtv.clone() else {
            return Ok(());
        };
        let fb_w = self.bb_w.max(1);
        let fb_h = self.bb_h.max(1);
        let screen_pts = [fb_w as f32 / ppp, fb_h as f32 / ppp];

        // Pack all mesh vertices and indices in a single contiguous pass (1 Map/Unmap per frame!)
        self.scratch_verts.clear();
        self.scratch_indices.clear();
        struct DrawCmd {
            clip: RECT,
            tex_id: TextureId,
            index_start: u32,
            index_count: u32,
            base_vertex: i32,
        }
        let mut cmds: Vec<DrawCmd> = Vec::with_capacity(primitives.len());

        for prim in primitives {
            let egui::epaint::Primitive::Mesh(mesh) = &prim.primitive else {
                continue;
            };
            if mesh.vertices.is_empty() || mesh.indices.is_empty() {
                continue;
            }
            let min_x = (prim.clip_rect.min.x * ppp).round().clamp(0.0, fb_w as f32) as i32;
            let min_y = (prim.clip_rect.min.y * ppp).round().clamp(0.0, fb_h as f32) as i32;
            let max_x = (prim.clip_rect.max.x * ppp).round().clamp(0.0, fb_w as f32) as i32;
            let max_y = (prim.clip_rect.max.y * ppp).round().clamp(0.0, fb_h as f32) as i32;
            if max_x <= min_x || max_y <= min_y {
                continue;
            }

            let base_vertex = self.scratch_verts.len() as i32;
            let index_start = self.scratch_indices.len() as u32;
            self.scratch_verts.extend_from_slice(&mesh.vertices);
            self.scratch_indices.extend_from_slice(&mesh.indices);
            cmds.push(DrawCmd {
                clip: RECT {
                    left: min_x,
                    top: min_y,
                    right: max_x,
                    bottom: max_y,
                },
                tex_id: mesh.texture_id,
                index_start,
                index_count: mesh.indices.len() as u32,
                base_vertex,
            });
        }

        let lock = Arc::clone(&self.ctx_lock);
        unsafe {
            {
                let _ctx_guard = lock.lock();
                self.context.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
                self.context.ClearRenderTargetView(&rtv, &clear_color);

                if !cmds.is_empty() {
                    self.ensure_vertex_buffer(self.scratch_verts.len())?;
                    self.ensure_index_buffer(self.scratch_indices.len())?;

                    // Upload constant buffer
                    let mut cb_mapped = D3D11_MAPPED_SUBRESOURCE::default();
                    if self
                        .context
                        .Map(&self.cb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut cb_mapped))
                        .is_ok()
                    {
                        let locals = EguiLocalsCb {
                            screen_size: screen_pts,
                            _pad: [0.0; 2],
                        };
                        ptr::write(cb_mapped.pData.cast::<EguiLocalsCb>(), locals);
                        self.context.Unmap(&self.cb, 0);
                    }

                    // Upload vertex buffer
                    if let Some(ref vb) = self.vb {
                        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                        if self
                            .context
                            .Map(vb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))
                            .is_ok()
                        {
                            ptr::copy_nonoverlapping(
                                self.scratch_verts.as_ptr(),
                                mapped.pData.cast::<egui::epaint::Vertex>(),
                                self.scratch_verts.len(),
                            );
                            self.context.Unmap(vb, 0);
                        }
                    }

                    // Upload index buffer
                    if let Some(ref ib) = self.ib {
                        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                        if self
                            .context
                            .Map(ib, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))
                            .is_ok()
                        {
                            ptr::copy_nonoverlapping(
                                self.scratch_indices.as_ptr(),
                                mapped.pData.cast::<u32>(),
                                self.scratch_indices.len(),
                            );
                            self.context.Unmap(ib, 0);
                        }
                    }

                    let vp = D3D11_VIEWPORT {
                        TopLeftX: 0.0,
                        TopLeftY: 0.0,
                        Width: fb_w as f32,
                        Height: fb_h as f32,
                        MinDepth: 0.0,
                        MaxDepth: 1.0,
                    };
                    self.context.RSSetViewports(Some(&[vp]));
                    self.context.RSSetState(&self.rast_state);
                    self.context
                        .OMSetBlendState(&self.blend_state, Some(&[0.0; 4]), 0xFFFF_FFFF);
                    self.context.IASetInputLayout(&self.input_layout);
                    self.context
                        .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                    let stride = size_of::<egui::epaint::Vertex>() as u32;
                    let offset = 0u32;
                    self.context
                        .IASetVertexBuffers(0, 1, Some(&self.vb), Some(&stride), Some(&offset));
                    if let Some(ref ib) = self.ib {
                        self.context.IASetIndexBuffer(ib, DXGI_FORMAT_R32_UINT, 0);
                    }
                    self.context.VSSetShader(&self.vs, None);
                    self.context
                        .VSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
                    self.context.PSSetShader(&self.ps, None);

                    let mut bound_tex: Option<TextureId> = None;
                    for cmd in cmds {
                        self.context.RSSetScissorRects(Some(&[cmd.clip]));
                        if bound_tex != Some(cmd.tex_id) {
                            if let Some(tex) = self.textures.get(&cmd.tex_id) {
                                let opts = tex.options;
                                let srv = tex.srv.clone();
                                self.context.PSSetShaderResources(0, Some(&[Some(srv)]));
                                if let Some(samp) = self.get_or_create_sampler(opts) {
                                    self.context.PSSetSamplers(0, Some(&[Some(samp)]));
                                }
                                bound_tex = Some(cmd.tex_id);
                            } else {
                                continue;
                            }
                        }
                        self.context
                            .DrawIndexed(cmd.index_count, cmd.index_start, cmd.base_vertex);
                    }
                }
            }

            // Release `ctx_lock` BEFORE Present so UI repaints never stall the video stage thread!
            let _ = self.swap_chain.Present(0, DXGI_PRESENT(0));
        }
        Ok(())
    }
}

struct HostState<A: NativeEguiApp> {
    hwnd: HWND,
    ctx: egui::Context,
    app: A,
    renderer: D3d11EguiRenderer,
    start_time: Instant,
    ppp: f32,
    min_size: Vec2,
    pending_events: Vec<Event>,
    focused: bool,
    tracking_mouse_leave: bool,
    mouse_buttons_down: u8,
    high_surrogate: Option<u16>,
    cursor_icon: CursorIcon,
    is_fullscreen: bool,
    pre_fs_rect: Option<RECT>,
    pre_fs_maximized: bool,
    repaint_queued: Arc<AtomicBool>,
    in_size_move: bool,
    closing: bool,
    reentrant_paint: bool,
    tray_enabled: bool,
    tray_added: bool,
    tray_icon: HICON,
    tray_tooltip: String,
    taskbar_created_msg: u32,
    force_quit_msg: u32,
    force_quit: bool,
}

thread_local! {
    static ACTIVE_HOST_PTR: RefCell<*mut c_void> = const { RefCell::new(ptr::null_mut()) };
}

impl<A: NativeEguiApp> HostState<A> {
    fn current_modifiers() -> Modifiers {
        unsafe {
            let ctrl = (GetKeyState(VK_CONTROL.0 as i32) as u16 & 0x8000) != 0;
            let shift = (GetKeyState(VK_SHIFT.0 as i32) as u16 & 0x8000) != 0;
            let alt = (GetKeyState(VK_MENU.0 as i32) as u16 & 0x8000) != 0;
            Modifiers {
                alt,
                ctrl,
                shift,
                mac_cmd: false,
                command: ctrl,
            }
        }
    }

    fn client_size_px(&self) -> (u32, u32) {
        unsafe {
            let mut rc = RECT::default();
            let _ = GetClientRect(self.hwnd, &mut rc);
            (
                (rc.right - rc.left).max(0) as u32,
                (rc.bottom - rc.top).max(0) as u32,
            )
        }
    }

    fn build_viewport_info(&self, cw: u32, ch: u32) -> ViewportInfo {
        let ppp = self.ppp.max(0.5);
        unsafe {
            let mut tl = POINT { x: 0, y: 0 };
            let _ = ClientToScreen(self.hwnd, &mut tl);
            let inner_rect = Rect::from_min_size(
                Pos2::new(tl.x as f32 / ppp, tl.y as f32 / ppp),
                Vec2::new(cw as f32 / ppp, ch as f32 / ppp),
            );

            let mut wrc = RECT::default();
            let _ = GetWindowRect(self.hwnd, &mut wrc);
            let outer_rect = Rect::from_min_max(
                Pos2::new(wrc.left as f32 / ppp, wrc.top as f32 / ppp),
                Pos2::new(wrc.right as f32 / ppp, wrc.bottom as f32 / ppp),
            );

            let mut monitor_size = None;
            let hmon = MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST);
            if !hmon.is_invalid() {
                let mut mi: MONITORINFO = zeroed();
                mi.cbSize = size_of::<MONITORINFO>() as u32;
                if GetMonitorInfoW(hmon, &mut mi).as_bool() {
                    let mw = (mi.rcMonitor.right - mi.rcMonitor.left).max(1) as f32 / ppp;
                    let mh = (mi.rcMonitor.bottom - mi.rcMonitor.top).max(1) as f32 / ppp;
                    monitor_size = Some(Vec2::new(mw, mh));
                }
            }

            let maximized = IsZoomed(self.hwnd).as_bool();
            let minimized = IsIconic(self.hwnd).as_bool();

            ViewportInfo {
                parent: None,
                title: Some("ScreenX".to_string()),
                events: Vec::new(),
                native_pixels_per_point: Some(ppp),
                monitor_size,
                monitor_refresh_rate: None,
                inner_rect: Some(inner_rect),
                outer_rect: Some(outer_rect),
                minimized: Some(minimized),
                maximized: Some(maximized),
                fullscreen: Some(self.is_fullscreen),
                focused: Some(self.focused),
                occluded: Some(minimized),
            }
        }
    }

    fn apply_cursor(&self) {
        let idc = match self.cursor_icon {
            CursorIcon::Default | CursorIcon::None => IDC_ARROW,
            CursorIcon::PointingHand => IDC_HAND,
            CursorIcon::Text | CursorIcon::VerticalText => IDC_IBEAM,
            CursorIcon::ResizeHorizontal | CursorIcon::ResizeColumn | CursorIcon::ResizeEast | CursorIcon::ResizeWest => IDC_SIZEWE,
            CursorIcon::ResizeVertical | CursorIcon::ResizeRow | CursorIcon::ResizeNorth | CursorIcon::ResizeSouth => IDC_SIZENS,
            CursorIcon::ResizeNwSe | CursorIcon::ResizeNorthWest | CursorIcon::ResizeSouthEast => IDC_SIZENWSE,
            CursorIcon::ResizeNeSw | CursorIcon::ResizeNorthEast | CursorIcon::ResizeSouthWest => IDC_SIZENESW,
            CursorIcon::Move | CursorIcon::AllScroll | CursorIcon::Grab | CursorIcon::Grabbing => IDC_SIZEALL,
            CursorIcon::Crosshair => IDC_CROSS,
            CursorIcon::Wait | CursorIcon::Progress => IDC_WAIT,
            CursorIcon::NotAllowed | CursorIcon::NoDrop => IDC_NO,
            _ => IDC_ARROW,
        };
        unsafe {
            if let Ok(hcur) = LoadCursorW(None, idc) {
                let _ = SetCursor(Some(hcur));
            }
        }
    }

    fn apply_viewport_command(&mut self, cmd: ViewportCommand) {
        let ppp = self.ppp.max(0.5);
        unsafe {
            match cmd {
                ViewportCommand::Close => {
                    if !self.tray_enabled || !self.app.minimize_to_tray_enabled() {
                        self.closing = true;
                    }
                    let _ = PostMessageW(Some(self.hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                }
                ViewportCommand::Minimized(true) => {
                    if self.tray_enabled && self.app.minimize_to_tray_enabled() {
                        self.hide_to_tray();
                    } else {
                        let _ = ShowWindow(self.hwnd, SW_MINIMIZE);
                    }
                }
                ViewportCommand::Minimized(false) => {
                    let _ = ShowWindow(self.hwnd, SW_RESTORE);
                }
                ViewportCommand::Maximized(max) => {
                    let _ = ShowWindow(self.hwnd, if max { SW_MAXIMIZE } else { SW_RESTORE });
                }
                ViewportCommand::Fullscreen(fs) => {
                    if fs == self.is_fullscreen {
                        return;
                    }
                    self.is_fullscreen = fs;
                    if fs {
                        self.pre_fs_maximized = IsZoomed(self.hwnd).as_bool();
                        let mut wp: WINDOWPLACEMENT = zeroed();
                        wp.length = size_of::<WINDOWPLACEMENT>() as u32;
                        if GetWindowPlacement(self.hwnd, &mut wp).is_ok() {
                            self.pre_fs_rect = Some(wp.rcNormalPosition);
                        } else {
                            let mut rc = RECT::default();
                            if GetWindowRect(self.hwnd, &mut rc).is_ok() {
                                self.pre_fs_rect = Some(rc);
                            }
                        }
                        if self.pre_fs_maximized {
                            let _ = ShowWindow(self.hwnd, SW_RESTORE);
                        }
                        let hmon = MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST);
                        let mut mi: MONITORINFO = zeroed();
                        mi.cbSize = size_of::<MONITORINFO>() as u32;
                        if GetMonitorInfoW(hmon, &mut mi).as_bool() {
                            let style = GetWindowLongPtrW(self.hwnd, GWL_STYLE) as u32;
                            let _ = SetWindowLongPtrW(
                                self.hwnd,
                                GWL_STYLE,
                                (style & !WS_THICKFRAME.0) as isize,
                            );
                            let _ = SetWindowPos(
                                self.hwnd,
                                Some(HWND_TOP),
                                mi.rcMonitor.left,
                                mi.rcMonitor.top,
                                mi.rcMonitor.right - mi.rcMonitor.left,
                                mi.rcMonitor.bottom - mi.rcMonitor.top,
                                SWP_FRAMECHANGED | SWP_SHOWWINDOW,
                            );
                        }
                    } else {
                        let _ = SetWindowLongPtrW(
                            self.hwnd,
                            GWL_STYLE,
                            BASE_FRAMELESS_STYLE as isize,
                        );
                        if let Some(rc) = self.pre_fs_rect.take() {
                            let _ = SetWindowPos(
                                self.hwnd,
                                None,
                                rc.left,
                                rc.top,
                                (rc.right - rc.left).max(200),
                                (rc.bottom - rc.top).max(200),
                                SWP_NOZORDER | SWP_FRAMECHANGED | SWP_SHOWWINDOW,
                            );
                        }
                        if self.pre_fs_maximized {
                            let _ = ShowWindow(self.hwnd, SW_MAXIMIZE);
                        }
                    }
                }
                ViewportCommand::InnerSize(size) => {
                    if !self.is_fullscreen && !IsZoomed(self.hwnd).as_bool() {
                        let w_px = (size.x * ppp).round().max(self.min_size.x * ppp) as i32;
                        let h_px = (size.y * ppp).round().max(self.min_size.y * ppp) as i32;
                        let _ = SetWindowPos(
                            self.hwnd,
                            None,
                            0,
                            0,
                            w_px,
                            h_px,
                            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
                        );
                    }
                }
                ViewportCommand::OuterPosition(pos) => {
                    if !self.is_fullscreen && !IsZoomed(self.hwnd).as_bool() {
                        let x_px = (pos.x * ppp).round() as i32;
                        let y_px = (pos.y * ppp).round() as i32;
                        let _ = SetWindowPos(
                            self.hwnd,
                            None,
                            x_px,
                            y_px,
                            0,
                            0,
                            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                        );
                    }
                }
                ViewportCommand::WindowLevel(level) => {
                    let insert_after = match level {
                        WindowLevel::AlwaysOnTop => HWND_TOPMOST,
                        WindowLevel::Normal | WindowLevel::AlwaysOnBottom => HWND_NOTOPMOST,
                    };
                    let _ = SetWindowPos(
                        self.hwnd,
                        Some(insert_after),
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                    );
                }
                ViewportCommand::StartDrag => {
                    if !self.is_fullscreen {
                        let _ = ReleaseCapture();
                        self.mouse_buttons_down = 0;
                        let mut pt = POINT { x: 0, y: 0 };
                        let _ = GetCursorPos(&mut pt);
                        let packed = (((pt.y as i16 as u16) as u32) << 16)
                            | ((pt.x as i16 as u16) as u32);
                        self.pending_events.push(Event::PointerGone);
                        let _ = PostMessageW(
                            Some(self.hwnd),
                            WM_NCLBUTTONDOWN,
                            WPARAM(HTCAPTION as usize),
                            LPARAM(packed as isize),
                        );
                    }
                }
                ViewportCommand::BeginResize(dir) => {
                    let wmsz = match dir {
                        ResizeDirection::West => 1usize,
                        ResizeDirection::East => 2,
                        ResizeDirection::North => 3,
                        ResizeDirection::NorthWest => 4,
                        ResizeDirection::NorthEast => 5,
                        ResizeDirection::South => 6,
                        ResizeDirection::SouthWest => 7,
                        ResizeDirection::SouthEast => 8,
                    };
                    if !self.is_fullscreen && !IsZoomed(self.hwnd).as_bool() {
                        let _ = ReleaseCapture();
                        self.mouse_buttons_down = 0;
                        let mut pt = POINT { x: 0, y: 0 };
                        let _ = GetCursorPos(&mut pt);
                        let packed = (((pt.y as i16 as u16) as u32) << 16)
                            | ((pt.x as i16 as u16) as u32);
                        self.pending_events.push(Event::PointerGone);
                        let _ = PostMessageW(
                            Some(self.hwnd),
                            WM_SYSCOMMAND,
                            WPARAM((SC_SIZE as usize) + wmsz),
                            LPARAM(packed as isize),
                        );
                    }
                }
                _ => {}
            }
        }
    }

    fn render_frame(&mut self) {
        if self.closing || self.reentrant_paint {
            return;
        }
        self.reentrant_paint = true;
        self.repaint_queued.store(false, Ordering::Release);

        let hidden_or_iconic =
            unsafe { !IsWindowVisible(self.hwnd).as_bool() || IsIconic(self.hwnd).as_bool() };
        if hidden_or_iconic {
            let should_popup = self.app.on_background_tick();
            self.reentrant_paint = false;
            if should_popup {
                self.restore_from_tray();
            }
            return;
        }

        let (cw, ch) = self.client_size_px();
        if cw == 0 || ch == 0 {
            self.reentrant_paint = false;
            return;
        }

        let _ = self.renderer.resize(cw, ch);

        let ppp = self.ppp.max(0.5);
        let vp_info = self.build_viewport_info(cw, ch);
        let screen_rect = Rect::from_min_size(
            Pos2::ZERO,
            Vec2::new(cw as f32 / ppp, ch as f32 / ppp),
        );
        let mut raw_input = RawInput {
            viewport_id: ViewportId::ROOT,
            viewports: std::iter::once((ViewportId::ROOT, vp_info)).collect(),
            screen_rect: Some(screen_rect),
            max_texture_side: Some(8192),
            time: Some(self.start_time.elapsed().as_secs_f64()),
            predicted_dt: 1.0 / 60.0,
            events: std::mem::take(&mut self.pending_events),
            focused: self.focused,
            ..Default::default()
        };
        // Ensure zoom/DPI matches monitor scale
        let _ = &mut raw_input;
        let hwnd_raw = self.hwnd.0 as isize;

        let mut full_output = self.ctx.run_ui(raw_input, |ui| {
            self.app.ui(ui, hwnd_raw);
        });

        // Platform outputs (cursor, clipboard)
        if full_output.platform_output.cursor_icon != self.cursor_icon {
            self.cursor_icon = full_output.platform_output.cursor_icon;
            self.apply_cursor();
        }
        for cmd in &full_output.platform_output.commands {
            if let OutputCommand::CopyText(text) = cmd
                && let Ok(mut cb) = arboard::Clipboard::new()
            {
                let _ = cb.set_text(text.clone());
            }
        }

        // Upload texture deltas, tessellate, paint via D3D11, then free released textures
        self.renderer
            .apply_textures_set(&mut full_output.textures_delta);
        let primitives = self
            .ctx
            .tessellate(full_output.shapes, full_output.pixels_per_point);
        let _ = self.renderer.paint(
            &primitives,
            full_output.pixels_per_point,
            [5.0 / 255.0, 7.0 / 255.0, 10.0 / 255.0, 1.0],
        );
        self.renderer
            .apply_textures_free(&mut full_output.textures_delta);

        // Execute viewport commands & schedule next repaint timer
        let mut min_delay = Duration::MAX;
        let mut vp_cmds = Vec::new();
        for (_id, vo) in full_output.viewport_output {
            min_delay = min_delay.min(vo.repaint_delay);
            vp_cmds.extend(vo.commands);
        }

        self.reentrant_paint = false;

        for cmd in vp_cmds {
            self.apply_viewport_command(cmd);
        }

        if self.app.take_popup_request() {
            self.restore_from_tray();
        }

        if !self.closing {
            unsafe {
                let _ = KillTimer(Some(self.hwnd), REPAINT_TIMER_ID);
                if min_delay == Duration::ZERO {
                    // Pace continuous UI animations (e.g. spinners) cleanly at ~60 Hz without burning CPU
                    let _ = SetTimer(Some(self.hwnd), REPAINT_TIMER_ID, 16, None);
                } else if min_delay < Duration::from_secs(3600) {
                    let ms = (min_delay.as_millis() as u32).clamp(16, 60_000);
                    let _ = SetTimer(Some(self.hwnd), REPAINT_TIMER_ID, ms, None);
                }
            }
        }
    }

    fn request_repaint_async(&self) {
        if !self.repaint_queued.swap(true, Ordering::AcqRel) {
            unsafe {
                let _ = PostMessageW(Some(self.hwnd), WM_APP_REPAINT, WPARAM(0), LPARAM(0));
            }
        }
    }

    fn add_tray_icon(&mut self) {
        if !self.tray_enabled {
            return;
        }
        unsafe {
            let mut nid: NOTIFYICONDATAW = zeroed();
            nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = self.hwnd;
            nid.uID = TRAY_ICON_ID;
            nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
            nid.uCallbackMessage = WM_APP_TRAY;
            nid.hIcon = self.tray_icon;
            for (dst, ch) in nid
                .szTip
                .iter_mut()
                .zip(self.tray_tooltip.encode_utf16().take(127))
            {
                *dst = ch;
            }
            if Shell_NotifyIconW(NIM_ADD, &nid).as_bool() {
                self.tray_added = true;
            }
        }
    }

    fn remove_tray_icon(&mut self) {
        if !self.tray_added {
            return;
        }
        unsafe {
            let mut nid: NOTIFYICONDATAW = zeroed();
            nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = self.hwnd;
            nid.uID = TRAY_ICON_ID;
            let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
        }
        self.tray_added = false;
    }

    fn hide_to_tray(&mut self) {
        if !self.tray_added {
            self.add_tray_icon();
        }
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
    }

    fn restore_from_tray(&mut self) {
        unsafe {
            if IsIconic(self.hwnd).as_bool() {
                let _ = ShowWindow(self.hwnd, SW_RESTORE);
            } else {
                let _ = ShowWindow(self.hwnd, SW_SHOW);
            }
            let _ = SetForegroundWindow(self.hwnd);
        }
        self.request_repaint_async();
    }

    fn show_tray_context_menu(&mut self) {
        unsafe {
            let Ok(hmenu) = CreatePopupMenu() else {
                return;
            };
            let visible = IsWindowVisible(self.hwnd).as_bool() && !IsIconic(self.hwnd).as_bool();
            let (lbl_show, lbl_hide, lbl_fc, lbl_quit) = self.app.tray_menu_labels();
            let toggle_w: Vec<u16> = (if visible { lbl_hide } else { lbl_show })
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let fc_w: Vec<u16> = lbl_fc.encode_utf16().chain(std::iter::once(0)).collect();
            let quit_w: Vec<u16> = lbl_quit.encode_utf16().chain(std::iter::once(0)).collect();

            let _ = AppendMenuW(
                hmenu,
                MF_STRING,
                TRAY_CMD_TOGGLE_SHOW as usize,
                PCWSTR(toggle_w.as_ptr()),
            );
            let fc_flag = if self.app.fast_charge_enabled() {
                MF_STRING | MF_CHECKED
            } else {
                MF_STRING | MF_UNCHECKED
            };
            let _ = AppendMenuW(
                hmenu,
                fc_flag,
                TRAY_CMD_FAST_CHARGE as usize,
                PCWSTR(fc_w.as_ptr()),
            );
            let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());
            let _ = AppendMenuW(
                hmenu,
                MF_STRING,
                TRAY_CMD_QUIT as usize,
                PCWSTR(quit_w.as_ptr()),
            );

            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let _ = SetForegroundWindow(self.hwnd);
            let cmd = TrackPopupMenu(
                hmenu,
                TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN,
                pt.x,
                pt.y,
                Some(0),
                self.hwnd,
                None,
            );
            let _ = DestroyMenu(hmenu);
            let _ = PostMessageW(Some(self.hwnd), WM_NULL, WPARAM(0), LPARAM(0));

            match cmd.0 as u32 {
                TRAY_CMD_TOGGLE_SHOW => {
                    if visible {
                        self.hide_to_tray();
                    } else {
                        self.restore_from_tray();
                    }
                }
                TRAY_CMD_FAST_CHARGE => {
                    self.app.toggle_fast_charge_from_tray();
                    self.request_repaint_async();
                }
                TRAY_CMD_QUIT => {
                    self.force_quit = true;
                    let _ = PostMessageW(Some(self.hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                }
                _ => {}
            }
        }
    }

    fn handle_message(&mut self, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
        if self.taskbar_created_msg != 0 && msg == self.taskbar_created_msg {
            self.tray_added = false;
            self.add_tray_icon();
            return Some(LRESULT(0));
        }
        if self.force_quit_msg != 0 && msg == self.force_quit_msg {
            self.force_quit = true;
            unsafe {
                let _ = PostMessageW(Some(self.hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
            return Some(LRESULT(0));
        }
        match msg {
            WM_QUERYENDSESSION => {
                // Allow Windows Restart Manager, Inno Setup, Revo Uninstaller, and OS shutdown
                // to close ScreenX cleanly without being trapped by System Tray minimization.
                self.force_quit = true;
                Some(LRESULT(1))
            }
            WM_ENDSESSION => {
                if wparam.0 != 0 {
                    self.force_quit = true;
                    if !self.closing {
                        self.closing = true;
                        self.remove_tray_icon();
                        self.app.on_close();
                    }
                    unsafe {
                        let _ = DestroyWindow(self.hwnd);
                    }
                }
                Some(LRESULT(0))
            }
            WM_APP_TRAY => {
                let mouse_msg = (lparam.0 & 0xFFFF) as u32;
                match mouse_msg {
                    WM_LBUTTONUP | WM_LBUTTONDBLCLK => {
                        let visible = unsafe {
                            IsWindowVisible(self.hwnd).as_bool() && !IsIconic(self.hwnd).as_bool()
                        };
                        if visible && mouse_msg == WM_LBUTTONUP {
                            unsafe {
                                let _ = SetForegroundWindow(self.hwnd);
                            }
                        } else {
                            self.restore_from_tray();
                        }
                    }
                    WM_RBUTTONUP => {
                        self.show_tray_context_menu();
                    }
                    _ => {}
                }
                Some(LRESULT(0))
            }
            WM_SYSCOMMAND => {
                if (wparam.0 & 0xFFF0) == SC_MINIMIZE as usize
                    && self.tray_enabled
                    && self.app.minimize_to_tray_enabled()
                {
                    self.hide_to_tray();
                    return Some(LRESULT(0));
                }
                None
            }
            WM_ERASEBKGND => Some(LRESULT(1)),
            WM_NCCALCSIZE => {
                if wparam.0 != 0 && !self.is_fullscreen {
                    unsafe {
                        if IsZoomed(self.hwnd).as_bool() {
                            let params = &mut *(lparam.0 as *mut NCCALCSIZE_PARAMS);
                            let hmon = MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST);
                            let mut mi: MONITORINFO = zeroed();
                            mi.cbSize = size_of::<MONITORINFO>() as u32;
                            if GetMonitorInfoW(hmon, &mut mi).as_bool() {
                                params.rgrc[0] = mi.rcWork;
                            }
                        }
                    }
                    return Some(LRESULT(0));
                }
                None
            }
            WM_GETMINMAXINFO => {
                unsafe {
                    let mmi = &mut *(lparam.0 as *mut MINMAXINFO);
                    let ppp = self.ppp.max(0.5);
                    mmi.ptMinTrackSize.x = (self.min_size.x * ppp).round() as i32;
                    mmi.ptMinTrackSize.y = (self.min_size.y * ppp).round() as i32;
                }
                Some(LRESULT(0))
            }
            WM_DPICHANGED => {
                let new_dpi = (wparam.0 & 0xFFFF) as u32;
                if new_dpi > 0 {
                    self.ppp = (new_dpi as f32 / 96.0).max(0.5);
                }
                unsafe {
                    let suggested = &*(lparam.0 as *const RECT);
                    let _ = SetWindowPos(
                        self.hwnd,
                        None,
                        suggested.left,
                        suggested.top,
                        suggested.right - suggested.left,
                        suggested.bottom - suggested.top,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
                self.request_repaint_async();
                Some(LRESULT(0))
            }
            WM_SIZE => {
                self.render_frame();
                Some(LRESULT(0))
            }
            WM_ENTERSIZEMOVE => {
                self.in_size_move = true;
                unsafe {
                    let _ = SetTimer(Some(self.hwnd), SIZEMOVE_TIMER_ID, 16, None);
                }
                None
            }
            WM_EXITSIZEMOVE => {
                self.in_size_move = false;
                unsafe {
                    let _ = KillTimer(Some(self.hwnd), SIZEMOVE_TIMER_ID);
                }
                self.request_repaint_async();
                None
            }
            WM_PAINT => {
                unsafe {
                    let mut ps: PAINTSTRUCT = zeroed();
                    let _ = BeginPaint(self.hwnd, &mut ps);
                    let _ = EndPaint(self.hwnd, &ps);
                }
                self.render_frame();
                Some(LRESULT(0))
            }
            WM_APP_REPAINT => {
                self.render_frame();
                Some(LRESULT(0))
            }
            WM_TIMER => {
                if wparam.0 == REPAINT_TIMER_ID {
                    unsafe {
                        let _ = KillTimer(Some(self.hwnd), REPAINT_TIMER_ID);
                    }
                    self.render_frame();
                    return Some(LRESULT(0));
                }
                if wparam.0 == SIZEMOVE_TIMER_ID && self.in_size_move {
                    self.render_frame();
                    return Some(LRESULT(0));
                }
                None
            }
            WM_SETCURSOR => {
                let hit = (lparam.0 & 0xFFFF) as u32;
                if hit == HTCLIENT {
                    self.apply_cursor();
                    return Some(LRESULT(1));
                }
                None
            }
            WM_SETFOCUS => {
                self.focused = true;
                self.pending_events.push(Event::WindowFocused(true));
                self.request_repaint_async();
                Some(LRESULT(0))
            }
            WM_KILLFOCUS => {
                self.focused = false;
                self.mouse_buttons_down = 0;
                self.pending_events.push(Event::WindowFocused(false));
                self.request_repaint_async();
                Some(LRESULT(0))
            }
            WM_MOUSEMOVE => {
                if !self.tracking_mouse_leave {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: self.hwnd,
                        dwHoverTime: 0,
                    };
                    unsafe {
                        let _ = TrackMouseEvent(&mut tme);
                    }
                    self.tracking_mouse_leave = true;
                }
                let pos = lparam_pos_pts(lparam, self.ppp);
                self.pending_events.push(Event::PointerMoved(pos));
                self.request_repaint_async();
                Some(LRESULT(0))
            }
            WM_MOUSELEAVE => {
                self.tracking_mouse_leave = false;
                if self.mouse_buttons_down == 0 {
                    self.pending_events.push(Event::PointerGone);
                    self.request_repaint_async();
                }
                Some(LRESULT(0))
            }
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
                self.push_mouse_button(lparam, PointerButton::Primary, true, 0);
                Some(LRESULT(0))
            }
            WM_LBUTTONUP => {
                self.push_mouse_button(lparam, PointerButton::Primary, false, 0);
                Some(LRESULT(0))
            }
            WM_RBUTTONDOWN => {
                self.push_mouse_button(lparam, PointerButton::Secondary, true, 1);
                Some(LRESULT(0))
            }
            WM_RBUTTONUP => {
                self.push_mouse_button(lparam, PointerButton::Secondary, false, 1);
                Some(LRESULT(0))
            }
            WM_MBUTTONDOWN => {
                self.push_mouse_button(lparam, PointerButton::Middle, true, 2);
                Some(LRESULT(0))
            }
            WM_MBUTTONUP => {
                self.push_mouse_button(lparam, PointerButton::Middle, false, 2);
                Some(LRESULT(0))
            }
            WM_XBUTTONDOWN | WM_XBUTTONUP => {
                let xbtn = ((wparam.0 >> 16) & 0xFFFF) as u16;
                let (btn, bit) = if xbtn == 1 {
                    (PointerButton::Extra1, 3)
                } else {
                    (PointerButton::Extra2, 4)
                };
                self.push_mouse_button(lparam, btn, msg == WM_XBUTTONDOWN, bit);
                Some(LRESULT(1))
            }
            WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
                let delta_raw = ((wparam.0 >> 16) & 0xFFFF) as i16 as f32 / 120.0;
                let delta = if msg == WM_MOUSEWHEEL {
                    Vec2::new(0.0, delta_raw * 3.0)
                } else {
                    Vec2::new(-delta_raw * 3.0, 0.0)
                };
                self.pending_events.push(Event::MouseWheel {
                    unit: MouseWheelUnit::Line,
                    delta,
                    phase: TouchPhase::Move,
                    source: MouseWheelSource::Wheel,
                    modifiers: Self::current_modifiers(),
                });
                self.request_repaint_async();
                Some(LRESULT(0))
            }
            WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP => {
                let pressed = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
                let repeat = pressed && ((lparam.0 & (1 << 30)) != 0);
                let vk = (wparam.0 & 0xFFFF) as u16;
                let mods = Self::current_modifiers();
                if let Some(key) = vk_to_egui_key(vk) {
                    if pressed && mods.ctrl && !mods.alt {
                        match key {
                            Key::C => self.pending_events.push(Event::Copy),
                            Key::X => self.pending_events.push(Event::Cut),
                            Key::V => {
                                if let Ok(mut cb) = arboard::Clipboard::new()
                                    && let Ok(text) = cb.get_text()
                                {
                                    self.pending_events.push(Event::Paste(text));
                                }
                            }
                            _ => {}
                        }
                    }
                    self.pending_events.push(Event::Key {
                        key,
                        physical_key: Some(key),
                        pressed,
                        repeat,
                        modifiers: mods,
                    });
                    self.request_repaint_async();
                } else if vk == VK_CONTROL.0
                    || vk == VK_SHIFT.0
                    || vk == VK_MENU.0
                    || vk == VK_LWIN.0
                    || vk == VK_RWIN.0
                {
                    self.pending_events.push(Event::ModifiersChanged(mods));
                    self.request_repaint_async();
                }
                // Let Alt+F4 pass to DefWindowProc so standard Windows close works
                if msg == WM_SYSKEYDOWN && vk == 0x73 /* VK_F4 */ {
                    return None;
                }
                Some(LRESULT(0))
            }
            WM_CHAR => {
                let code = (wparam.0 & 0xFFFF) as u16;
                if (0xD800..=0xDBFF).contains(&code) {
                    self.high_surrogate = Some(code);
                } else if (0xDC00..=0xDFFF).contains(&code) {
                    if let Some(hi) = self.high_surrogate.take() {
                        let cp = 0x10000
                            + (((hi as u32 - 0xD800) << 10) | (code as u32 - 0xDC00));
                        if let Some(ch) = char::from_u32(cp) {
                            self.pending_events.push(Event::Text(ch.to_string()));
                            self.request_repaint_async();
                        }
                    }
                } else {
                    self.high_surrogate = None;
                    if code >= 0x20 && code != 0x7F
                        && let Some(ch) = char::from_u32(code as u32)
                    {
                        self.pending_events.push(Event::Text(ch.to_string()));
                        self.request_repaint_async();
                    }
                }
                Some(LRESULT(0))
            }
            WM_CLOSE => {
                if !self.force_quit && self.tray_enabled && self.app.minimize_to_tray_enabled() {
                    self.hide_to_tray();
                    return Some(LRESULT(0));
                }
                self.closing = true;
                self.remove_tray_icon();
                self.app.on_close();
                unsafe {
                    let _ = DestroyWindow(self.hwnd);
                }
                Some(LRESULT(0))
            }
            WM_DESTROY => {
                self.remove_tray_icon();
                unsafe {
                    PostQuitMessage(0);
                }
                Some(LRESULT(0))
            }
            _ => None,
        }
    }

    fn push_mouse_button(
        &mut self,
        lparam: LPARAM,
        button: PointerButton,
        pressed: bool,
        bit: u8,
    ) {
        let pos = lparam_pos_pts(lparam, self.ppp);
        if pressed {
            if self.mouse_buttons_down == 0 {
                unsafe {
                    SetCapture(self.hwnd);
                }
            }
            self.mouse_buttons_down |= 1 << bit;
        } else {
            self.mouse_buttons_down &= !(1 << bit);
            if self.mouse_buttons_down == 0 {
                unsafe {
                    let _ = ReleaseCapture();
                }
            }
        }
        self.pending_events.push(Event::PointerButton {
            pos,
            button,
            pressed,
            modifiers: Self::current_modifiers(),
        });
        self.request_repaint_async();
    }
}

fn lparam_pos_pts(lparam: LPARAM, ppp: f32) -> Pos2 {
    let x = (lparam.0 & 0xFFFF) as i16 as f32;
    let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
    let s = ppp.max(0.5);
    Pos2::new(x / s, y / s)
}

fn vk_to_egui_key(vk: u16) -> Option<Key> {
    match vk {
        0x41 => Some(Key::A),
        0x42 => Some(Key::B),
        0x43 => Some(Key::C),
        0x44 => Some(Key::D),
        0x45 => Some(Key::E),
        0x46 => Some(Key::F),
        0x47 => Some(Key::G),
        0x48 => Some(Key::H),
        0x49 => Some(Key::I),
        0x4A => Some(Key::J),
        0x4B => Some(Key::K),
        0x4C => Some(Key::L),
        0x4D => Some(Key::M),
        0x4E => Some(Key::N),
        0x4F => Some(Key::O),
        0x50 => Some(Key::P),
        0x51 => Some(Key::Q),
        0x52 => Some(Key::R),
        0x53 => Some(Key::S),
        0x54 => Some(Key::T),
        0x55 => Some(Key::U),
        0x56 => Some(Key::V),
        0x57 => Some(Key::W),
        0x58 => Some(Key::X),
        0x59 => Some(Key::Y),
        0x5A => Some(Key::Z),
        0x30 => Some(Key::Num0),
        0x31 => Some(Key::Num1),
        0x32 => Some(Key::Num2),
        0x33 => Some(Key::Num3),
        0x34 => Some(Key::Num4),
        0x35 => Some(Key::Num5),
        0x36 => Some(Key::Num6),
        0x37 => Some(Key::Num7),
        0x38 => Some(Key::Num8),
        0x39 => Some(Key::Num9),
        k if k == VK_DOWN.0 => Some(Key::ArrowDown),
        k if k == VK_LEFT.0 => Some(Key::ArrowLeft),
        k if k == VK_RIGHT.0 => Some(Key::ArrowRight),
        k if k == VK_UP.0 => Some(Key::ArrowUp),
        k if k == VK_ESCAPE.0 => Some(Key::Escape),
        k if k == VK_TAB.0 => Some(Key::Tab),
        k if k == VK_BACK.0 => Some(Key::Backspace),
        k if k == VK_RETURN.0 => Some(Key::Enter),
        k if k == VK_SPACE.0 => Some(Key::Space),
        k if k == VK_INSERT.0 => Some(Key::Insert),
        k if k == VK_DELETE.0 => Some(Key::Delete),
        k if k == VK_HOME.0 => Some(Key::Home),
        k if k == VK_END.0 => Some(Key::End),
        k if k == VK_PRIOR.0 => Some(Key::PageUp),
        k if k == VK_NEXT.0 => Some(Key::PageDown),
        k if k == VK_OEM_MINUS.0 => Some(Key::Minus),
        k if k == VK_OEM_PLUS.0 => Some(Key::Plus),
        k if k == VK_OEM_COMMA.0 => Some(Key::Comma),
        k if k == VK_OEM_PERIOD.0 => Some(Key::Period),
        k if k == VK_OEM_1.0 => Some(Key::Semicolon),
        k if k == VK_OEM_2.0 => Some(Key::Slash),
        k if k == VK_OEM_3.0 => Some(Key::Backtick),
        k if k == VK_OEM_4.0 => Some(Key::OpenBracket),
        k if k == VK_OEM_5.0 => Some(Key::Backslash),
        k if k == VK_OEM_6.0 => Some(Key::CloseBracket),
        k if k == VK_OEM_7.0 => Some(Key::Quote),
        k if (VK_F1.0..=VK_F24.0).contains(&k) => {
            const FKEYS: [Key; 24] = [
                Key::F1, Key::F2, Key::F3, Key::F4, Key::F5, Key::F6, Key::F7, Key::F8,
                Key::F9, Key::F10, Key::F11, Key::F12, Key::F13, Key::F14, Key::F15, Key::F16,
                Key::F17, Key::F18, Key::F19, Key::F20, Key::F21, Key::F22, Key::F23, Key::F24,
            ];
            FKEYS.get((k - VK_F1.0) as usize).copied()
        }
        _ => None,
    }
}

fn load_app_icon() -> HICON {
    unsafe {
        if let Ok(exe) = std::env::current_exe()
            && let Some(dir) = exe.parent()
        {
            for candidate in [
                dir.join("screenx.ico"),
                dir.join("..\\..\\assets\\screenx.ico"),
            ] {
                if candidate.exists() {
                    let wide: Vec<u16> = candidate
                        .to_string_lossy()
                        .encode_utf16()
                        .chain(std::iter::once(0))
                        .collect();
                    if let Ok(h) = LoadImageW(
                        None,
                        PCWSTR(wide.as_ptr()),
                        IMAGE_ICON,
                        0,
                        0,
                        LR_LOADFROMFILE | LR_DEFAULTSIZE,
                    ) {
                        return HICON(h.0);
                    }
                }
            }
        }
        LoadIconW(None, IDI_APPLICATION).unwrap_or_default()
    }
}

unsafe extern "system" fn wnd_proc<A: NativeEguiApp>(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let handled = ACTIVE_HOST_PTR.with(|cell| {
        let ptr = *cell.borrow();
        if ptr.is_null() {
            return None;
        }
        let state = unsafe { &mut *(ptr as *mut HostState<A>) };
        if state.hwnd != hwnd {
            return None;
        }
        state.handle_message(msg, wparam, lparam)
    });

    if let Some(res) = handled {
        res
    } else {
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }
}

pub fn run_native_d3d11<A: NativeEguiApp>(
    config: HostConfig,
    make_app: impl FnOnce(egui::Context, isize) -> A,
) -> Result<()> {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);

        let hinstance = GetModuleHandleW(None)?;
        let class_w: Vec<u16> = WINDOW_CLASS_NAME
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let title_w: Vec<u16> = config
            .title
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let icon = load_app_icon();
        let cursor = LoadCursorW(None, IDC_ARROW).unwrap_or_default();

        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW | CS_DBLCLKS,
            lpfnWndProc: Some(wnd_proc::<A>),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance.into(),
            hIcon: icon,
            hCursor: cursor,
            hbrBackground: HBRUSH::default(),
            lpszMenuName: PCWSTR::null(),
            lpszClassName: PCWSTR(class_w.as_ptr()),
            hIconSm: icon,
        };
        let _ = RegisterClassExW(&wc);

        // Compute centered initial rect on primary monitor
        let init_w_guess = config.initial_size.x.round() as i32;
        let init_h_guess = config.initial_size.y.round() as i32;

        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class_w.as_ptr()),
            PCWSTR(title_w.as_ptr()),
            WINDOW_STYLE(BASE_FRAMELESS_STYLE),
            160,
            100,
            init_w_guess,
            init_h_guess,
            None,
            None,
            Some(hinstance.into()),
            None,
        )
        .map_err(|e| anyhow!("CreateWindowExW failed: {e}"))?;

        let dpi = GetDpiForWindow(hwnd);
        let ppp = if dpi > 0 {
            (dpi as f32 / 96.0).max(0.5)
        } else {
            1.0
        };

        let init_w = (config.initial_size.x * ppp).round() as i32;
        let init_h = (config.initial_size.y * ppp).round() as i32;
        let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut mi: MONITORINFO = zeroed();
        mi.cbSize = size_of::<MONITORINFO>() as u32;
        let (win_x, win_y) = if GetMonitorInfoW(hmon, &mut mi).as_bool() {
            let work_w = mi.rcWork.right - mi.rcWork.left;
            let work_h = mi.rcWork.bottom - mi.rcWork.top;
            (
                mi.rcWork.left + ((work_w - init_w) / 2).max(0),
                mi.rcWork.top + ((work_h - init_h) / 2).max(0),
            )
        } else {
            (160, 100)
        };

        let renderer = D3d11EguiRenderer::new(hwnd, init_w.max(1) as u32, init_h.max(1) as u32)?;

        let ctx = egui::Context::default();
        let repaint_queued = Arc::new(AtomicBool::new(false));
        {
            let rq = Arc::clone(&repaint_queued);
            let hwnd_num = hwnd.0 as isize;
            ctx.set_request_repaint_callback(move |info| {
                if info.delay.is_zero() && !rq.swap(true, Ordering::AcqRel) {
                    let _ = PostMessageW(
                        Some(HWND(hwnd_num as *mut c_void)),
                        WM_APP_REPAINT,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
            });
        }

        let app = make_app(ctx.clone(), hwnd.0 as isize);

        let taskbar_msg_w: Vec<u16> = "TaskbarCreated\0".encode_utf16().collect();
        let taskbar_created_msg = RegisterWindowMessageW(PCWSTR(taskbar_msg_w.as_ptr()));
        let force_quit_w: Vec<u16> = "ScreenX_ForceQuit\0".encode_utf16().collect();
        let force_quit_msg = RegisterWindowMessageW(PCWSTR(force_quit_w.as_ptr()));

        let mut host = Box::new(HostState {
            hwnd,
            ctx,
            app,
            renderer,
            start_time: Instant::now(),
            ppp,
            min_size: config.min_size,
            pending_events: Vec::with_capacity(32),
            focused: true,
            tracking_mouse_leave: false,
            mouse_buttons_down: 0,
            high_surrogate: None,
            cursor_icon: CursorIcon::Default,
            is_fullscreen: false,
            pre_fs_rect: None,
            pre_fs_maximized: false,
            repaint_queued,
            in_size_move: false,
            closing: false,
            reentrant_paint: false,
            tray_enabled: config.enable_tray,
            tray_added: false,
            tray_icon: icon,
            tray_tooltip: config.title.clone(),
            taskbar_created_msg,
            force_quit_msg,
            force_quit: false,
        });

        let host_ptr: *mut c_void = (&mut *host as *mut HostState<A>).cast();
        ACTIVE_HOST_PTR.with(|cell| {
            *cell.borrow_mut() = host_ptr;
        });

        host.add_tray_icon();

        // Apply exact centered frameless geometry AFTER host_ptr is bound so WM_NCCALCSIZE removes non-client borders cleanly
        let _ = SetWindowPos(
            hwnd,
            None,
            win_x,
            win_y,
            init_w,
            init_h,
            SWP_NOZORDER | SWP_FRAMECHANGED,
        );

        // Paint the very first frame BEFORE ShowWindow so the window opens cleanly with zero blank flash!
        host.render_frame();
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = ValidateRect(Some(hwnd), None);

        // Standard Win32 event loop (0.0% idle CPU when waiting for input/timers/backend repaints)
        let mut msg: MSG = zeroed();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);

            // Coalesce burst mouse-move / repaint messages before returning to GetMessageW
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == windows::Win32::UI::WindowsAndMessaging::WM_QUIT {
                    break;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            if msg.message == windows::Win32::UI::WindowsAndMessaging::WM_QUIT {
                break;
            }
        }

        ACTIVE_HOST_PTR.with(|cell| {
            *cell.borrow_mut() = ptr::null_mut();
        });
        drop(host);
        *SHARED_D3D11.lock() = None;
    }

    Ok(())
}
