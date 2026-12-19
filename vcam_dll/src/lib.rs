#![allow(
    non_snake_case,
    non_camel_case_types,
    non_upper_case_globals,
    unsafe_op_in_unsafe_fn,
    clippy::missing_safety_doc
)]

use std::ffi::c_void;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering, fence};
use std::time::{Duration, Instant};

// ============================================================================
// CLSIDs & DirectShow / COM GUIDs
// ============================================================================

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct GUID {
    pub data1: u32,
    pub data2: u16,
    pub data3: u16,
    pub data4: [u8; 8],
}

impl GUID {
    pub const fn new(d1: u32, d2: u16, d3: u16, d4: [u8; 8]) -> Self {
        Self {
            data1: d1,
            data2: d2,
            data3: d3,
            data4: d4,
        }
    }
}

// ScreenX Virtual Camera: {8E94A4D0-6D43-4F2C-9C8A-53585643414D}
pub const CLSID_SCREENX_VCAM: GUID = GUID::new(
    0x8E94A4D0,
    0x6D43,
    0x4F2C,
    [0x9C, 0x8A, 0x53, 0x58, 0x56, 0x43, 0x41, 0x4D],
);

// ScreenX Virtual Audio: {8E94A4D1-6D43-4F2C-9C8A-535856415544}
pub const CLSID_SCREENX_VAUDIO: GUID = GUID::new(
    0x8E94A4D1,
    0x6D43,
    0x4F2C,
    [0x9C, 0x8A, 0x53, 0x58, 0x56, 0x41, 0x55, 0x44],
);

const IID_IUnknown: GUID = GUID::new(0x00000000, 0x0000, 0x0000, [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46]);
const IID_IClassFactory: GUID = GUID::new(0x00000001, 0x0000, 0x0000, [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46]);
const IID_IPersist: GUID = GUID::new(0x0000010c, 0x0000, 0x0000, [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46]);
const IID_IMediaFilter: GUID = GUID::new(0x56a86899, 0x0ad4, 0x11ce, [0xb0, 0x3a, 0x00, 0x20, 0xaf, 0x0b, 0xa7, 0x70]);
const IID_IBaseFilter: GUID = GUID::new(0x56a86895, 0x0ad4, 0x11ce, [0xb0, 0x3a, 0x00, 0x20, 0xaf, 0x0b, 0xa7, 0x70]);
const IID_IPin: GUID = GUID::new(0x56a86891, 0x0ad4, 0x11ce, [0xb0, 0x3a, 0x00, 0x20, 0xaf, 0x0b, 0xa7, 0x70]);
const IID_IMemInputPin: GUID = GUID::new(0x56a8689d, 0x0ad4, 0x11ce, [0xb0, 0x3a, 0x00, 0x20, 0xaf, 0x0b, 0xa7, 0x70]);
const IID_IMemAllocator: GUID = GUID::new(0x56a8689c, 0x0ad4, 0x11ce, [0xb0, 0x3a, 0x00, 0x20, 0xaf, 0x0b, 0xa7, 0x70]);
const CLSID_MemoryAllocator: GUID = GUID::new(0x1e651cc0, 0xb199, 0x11d0, [0x82, 0x12, 0x00, 0xc0, 0x4f, 0xc3, 0x2c, 0x45]);
#[allow(dead_code)]
const IID_IMediaSample: GUID = GUID::new(0x56a8689a, 0x0ad4, 0x11ce, [0xb0, 0x3a, 0x00, 0x20, 0xaf, 0x0b, 0xa7, 0x70]);
const IID_IEnumPins: GUID = GUID::new(0x56a86892, 0x0ad4, 0x11ce, [0xb0, 0x3a, 0x00, 0x20, 0xaf, 0x0b, 0xa7, 0x70]);
const IID_IEnumMediaTypes: GUID = GUID::new(0x89c31040, 0x846b, 0x11ce, [0x97, 0xd3, 0x00, 0xaa, 0x00, 0x55, 0x59, 0x5a]);
const IID_IAMStreamConfig: GUID = GUID::new(0xC6E13340, 0x30AC, 0x11d0, [0xA1, 0x8C, 0x00, 0xA0, 0xC9, 0x11, 0x89, 0x56]);
const IID_IKsPropertySet: GUID = GUID::new(0x31EFAC30, 0x515C, 0x11d0, [0xA9, 0xAA, 0x00, 0xAA, 0x00, 0x61, 0xBE, 0x93]);
const IID_IAMFilterMiscFlags: GUID = GUID::new(0x2dd74950, 0xa890, 0x11d1, [0xab, 0xe8, 0x00, 0xa0, 0xc9, 0x05, 0xf3, 0x75]);

const AMPROPSETID_Pin: GUID = GUID::new(0x9b00f101, 0x1567, 0x11d1, [0xb3, 0xf1, 0x00, 0xaa, 0x00, 0x37, 0x61, 0xc5]);
const PIN_CATEGORY_CAPTURE: GUID = GUID::new(0xfb6c4281, 0x0353, 0x11d1, [0x90, 0x5f, 0x00, 0x00, 0xc0, 0xcc, 0x16, 0xba]);

const MEDIATYPE_Video: GUID = GUID::new(0x73646976, 0x0000, 0x0010, [0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71]);
const MEDIATYPE_Audio: GUID = GUID::new(0x73647561, 0x0000, 0x0010, [0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71]);
const MEDIASUBTYPE_RGB24: GUID = GUID::new(0xe436eb7d, 0x524f, 0x11ce, [0x9f, 0x53, 0x00, 0x20, 0xaf, 0x0b, 0xa7, 0x70]);
const MEDIASUBTYPE_RGB32: GUID = GUID::new(0xe436eb7e, 0x524f, 0x11ce, [0x9f, 0x53, 0x00, 0x20, 0xaf, 0x0b, 0xa7, 0x70]);
const MEDIASUBTYPE_PCM: GUID = GUID::new(0x00000001, 0x0000, 0x0010, [0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71]);
const FORMAT_VideoInfo: GUID = GUID::new(0x05589f80, 0xc356, 0x11ce, [0xbf, 0x01, 0x00, 0xaa, 0x00, 0x55, 0x59, 0x5a]);
const FORMAT_WaveFormatEx: GUID = GUID::new(0x05589f81, 0xc356, 0x11ce, [0xbf, 0x01, 0x00, 0xaa, 0x00, 0x55, 0x59, 0x5a]);
const GUID_NULL: GUID = GUID::new(0, 0, 0, [0; 8]);

type HRESULT = i32;
const S_OK: HRESULT = 0;
const S_FALSE: HRESULT = 1;
const E_POINTER: HRESULT = -0x7FFFBFFD; // 0x80004003
const E_NOINTERFACE: HRESULT = -0x7FFFBFFE; // 0x80004002
const E_OUTOFMEMORY: HRESULT = -0x7FF8FFF2; // 0x8007000E
const E_INVALIDARG: HRESULT = -0x7FF8FFA9; // 0x80070057
const E_NOTIMPL: HRESULT = -0x7FFFBFFF; // 0x80004001
const E_PROP_ID_UNSUPPORTED: HRESULT = -0x7FF8FB40; // 0x80070490
const CLASS_E_NOAGGREGATION: HRESULT = -0x7FFBFEEF; // 0x80040110
const CLASS_E_CLASSNOTAVAILABLE: HRESULT = -0x7FFBFEEF + 1; // 0x80040111
const VFW_E_NOT_CONNECTED: HRESULT = -0x7FFBFDF7; // 0x80040209
const VFW_E_ALREADY_CONNECTED: HRESULT = -0x7FFBFDFC; // 0x80040204
const VFW_E_TYPE_NOT_ACCEPTED: HRESULT = -0x7FFBFDF6; // 0x8004020A
const VFW_E_INVALID_DIRECTION: HRESULT = -0x7FFBFDF8; // 0x80040208
const VFW_E_NOT_FOUND: HRESULT = -0x7FFBFDEA; // 0x80040216

const STATE_STOPPED: i32 = 0;
const STATE_PAUSED: i32 = 1;
const STATE_RUNNING: i32 = 2;
const PINDIR_OUTPUT: i32 = 1;
const KSPROPERTY_SUPPORT_GET: u32 = 1;

static DLL_LOCKS: AtomicU32 = AtomicU32::new(0);

#[link(name = "ole32")]
unsafe extern "system" {
    fn CoTaskMemAlloc(cb: usize) -> *mut c_void;
    fn CoTaskMemFree(pv: *mut c_void);
    fn CoCreateInstance(
        rclsid: *const GUID,
        pUnkOuter: *mut c_void,
        dwClsContext: u32,
        riid: *const GUID,
        ppv: *mut *mut c_void,
    ) -> HRESULT;
    fn CoInitializeEx(pvReserved: *mut c_void, dwCoInit: u32) -> HRESULT;
    fn CoUninitialize();
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn OpenFileMappingW(dwDesiredAccess: u32, bInheritHandle: i32, lpName: *const u16) -> *mut c_void;
    fn MapViewOfFile(
        hFileMappingObject: *mut c_void,
        dwDesiredAccess: u32,
        dwFileOffsetHigh: u32,
        dwFileOffsetLow: u32,
        dwNumberOfBytesToMap: usize,
    ) -> *mut u8;
    fn UnmapViewOfFile(lpBaseAddress: *const c_void) -> i32;
    fn OpenEventW(dwDesiredAccess: u32, bInheritHandle: i32, lpName: *const u16) -> *mut c_void;
    fn WaitForSingleObject(hHandle: *mut c_void, dwMilliseconds: u32) -> u32;
    fn CloseHandle(hObject: *mut c_void) -> i32;
}

#[link(name = "winmm")]
unsafe extern "system" {
    fn timeBeginPeriod(uPeriod: u32) -> u32;
    fn timeEndPeriod(uPeriod: u32) -> u32;
}

const FILE_MAP_READ: u32 = 0x0004;
const SYNCHRONIZE: u32 = 0x0010_0000;

struct HiResTimerGuard(bool);

impl HiResTimerGuard {
    unsafe fn enter() -> Self {
        Self(timeBeginPeriod(1) == 0)
    }
}

impl Drop for HiResTimerGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe {
                let _ = timeEndPeriod(1);
            }
        }
    }
}

struct OpenedEvent {
    handle: *mut c_void,
}

unsafe impl Send for OpenedEvent {}

impl OpenedEvent {
    unsafe fn open(name: &str) -> Option<Self> {
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        let h = OpenEventW(SYNCHRONIZE, 0, wide.as_ptr());
        if h.is_null() {
            None
        } else {
            Some(Self { handle: h })
        }
    }

    unsafe fn wait_ms(&self, ms: u32) -> bool {
        WaitForSingleObject(self.handle, ms) == 0
    }
}

impl Drop for OpenedEvent {
    fn drop(&mut self) {
        unsafe {
            if !self.handle.is_null() {
                CloseHandle(self.handle);
            }
        }
    }
}

// ============================================================================
// DirectShow Data Structures
// ============================================================================

#[repr(C)]
#[derive(Clone, Copy)]
pub struct AM_MEDIA_TYPE {
    pub majortype: GUID,
    pub subtype: GUID,
    pub bFixedSizeSamples: i32,
    pub bTemporalCompression: i32,
    pub lSampleSize: u32,
    pub formattype: GUID,
    pub pUnk: *mut c_void,
    pub cbFormat: u32,
    pub pbFormat: *mut u8,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct RECT {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct SIZE {
    pub cx: i32,
    pub cy: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct BITMAPINFOHEADER {
    pub biSize: u32,
    pub biWidth: i32,
    pub biHeight: i32,
    pub biPlanes: u16,
    pub biBitCount: u16,
    pub biCompression: u32,
    pub biSizeImage: u32,
    pub biXPelsPerMeter: i32,
    pub biYPelsPerMeter: i32,
    pub biClrUsed: u32,
    pub biClrImportant: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VIDEOINFOHEADER {
    pub rcSource: RECT,
    pub rcTarget: RECT,
    pub dwBitRate: u32,
    pub dwBitErrorRate: u32,
    pub AvgTimePerFrame: i64,
    pub bmiHeader: BITMAPINFOHEADER,
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct WAVEFORMATEX {
    pub wFormatTag: u16,
    pub nChannels: u16,
    pub nSamplesPerSec: u32,
    pub nAvgBytesPerSec: u32,
    pub nBlockAlign: u16,
    pub wBitsPerSample: u16,
    pub cbSize: u16,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VIDEO_STREAM_CONFIG_CAPS {
    pub guid: GUID,
    pub VideoStandard: u32,
    pub InputSize: SIZE,
    pub MinCroppingSize: SIZE,
    pub MaxCroppingSize: SIZE,
    pub CropGranularityX: i32,
    pub CropGranularityY: i32,
    pub CropAlignX: i32,
    pub CropAlignY: i32,
    pub MinOutputSize: SIZE,
    pub MaxOutputSize: SIZE,
    pub OutputGranularityX: i32,
    pub OutputGranularityY: i32,
    pub StretchTapsX: i32,
    pub StretchTapsY: i32,
    pub ShrinkTapsX: i32,
    pub ShrinkTapsY: i32,
    pub MinFrameInterval: i64,
    pub MaxFrameInterval: i64,
    pub MinBitsPerSecond: i32,
    pub MaxBitsPerSecond: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct AUDIO_STREAM_CONFIG_CAPS {
    pub guid: GUID,
    pub MinimumChannels: u32,
    pub MaximumChannels: u32,
    pub ChannelsGranularity: u32,
    pub MinimumBitsPerSample: u32,
    pub MaximumBitsPerSample: u32,
    pub BitsPerSampleGranularity: u32,
    pub MinimumSampleFrequency: u32,
    pub MaximumSampleFrequency: u32,
    pub SampleFrequencyGranularity: u32,
}

#[repr(C)]
pub struct FILTER_INFO {
    pub achName: [u16; 128],
    pub pGraph: *mut c_void,
}

#[repr(C)]
pub struct PIN_INFO {
    pub pFilter: *mut c_void,
    pub dir: i32,
    pub achName: [u16; 128],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct ALLOCATOR_PROPERTIES {
    pub cBuffers: i32,
    pub cbBuffer: i32,
    pub cbAlign: i32,
    pub cbPrefix: i32,
}

// ============================================================================
// Downstream COM Interface Vtables (IUnknown, IMemInputPin, IMemAllocator, IMediaSample)
// ============================================================================

#[repr(C)]
struct IUnknownVtbl {
    QueryInterface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    AddRef: unsafe extern "system" fn(*mut c_void) -> u32,
    Release: unsafe extern "system" fn(*mut c_void) -> u32,
}

#[repr(C)]
struct IPinDownstreamVtbl {
    base: IUnknownVtbl,
    Connect: *const c_void,
    ReceiveConnection: unsafe extern "system" fn(*mut c_void, *mut c_void, *const AM_MEDIA_TYPE) -> HRESULT,
    Disconnect: unsafe extern "system" fn(*mut c_void) -> HRESULT,
}

#[repr(C)]
struct IMemInputPinVtbl {
    base: IUnknownVtbl,
    GetAllocator: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT,
    NotifyAllocator: unsafe extern "system" fn(*mut c_void, *mut c_void, i32) -> HRESULT,
    GetAllocatorRequirements: unsafe extern "system" fn(*mut c_void, *mut ALLOCATOR_PROPERTIES) -> HRESULT,
    Receive: unsafe extern "system" fn(*mut c_void, *mut c_void) -> HRESULT,
}

#[repr(C)]
struct IMemAllocatorVtbl {
    base: IUnknownVtbl,
    SetProperties: unsafe extern "system" fn(*mut c_void, *mut ALLOCATOR_PROPERTIES, *mut ALLOCATOR_PROPERTIES) -> HRESULT,
    GetProperties: unsafe extern "system" fn(*mut c_void, *mut ALLOCATOR_PROPERTIES) -> HRESULT,
    Commit: unsafe extern "system" fn(*mut c_void) -> HRESULT,
    Decommit: unsafe extern "system" fn(*mut c_void) -> HRESULT,
    GetBuffer: unsafe extern "system" fn(*mut c_void, *mut *mut c_void, *mut i64, *mut i64, u32) -> HRESULT,
    ReleaseBuffer: unsafe extern "system" fn(*mut c_void, *mut c_void) -> HRESULT,
}

#[repr(C)]
struct IMediaSampleVtbl {
    base: IUnknownVtbl,
    GetPointer: unsafe extern "system" fn(*mut c_void, *mut *mut u8) -> HRESULT,
    GetSize: unsafe extern "system" fn(*mut c_void) -> i32,
    GetTime: *const c_void,
    SetTime: unsafe extern "system" fn(*mut c_void, *const i64, *const i64) -> HRESULT,
    IsSyncPoint: *const c_void,
    SetSyncPoint: unsafe extern "system" fn(*mut c_void, i32) -> HRESULT,
    IsPreroll: *const c_void,
    SetPreroll: *const c_void,
    GetActualDataLength: *const c_void,
    SetActualDataLength: unsafe extern "system" fn(*mut c_void, i32) -> HRESULT,
}

unsafe fn com_add_ref(p: *mut c_void) {
    if !p.is_null() {
        let vtbl = *(p as *mut *const IUnknownVtbl);
        ((*vtbl).AddRef)(p);
    }
}

unsafe fn com_release(p: *mut c_void) {
    if !p.is_null() {
        let vtbl = *(p as *mut *const IUnknownVtbl);
        ((*vtbl).Release)(p);
    }
}

unsafe fn com_qi(p: *mut c_void, iid: &GUID) -> Option<*mut c_void> {
    if p.is_null() {
        return None;
    }
    let vtbl = *(p as *mut *const IUnknownVtbl);
    let mut out = ptr::null_mut();
    if ((*vtbl).QueryInterface)(p, iid, &mut out) >= 0 && !out.is_null() {
        Some(out)
    } else {
        None
    }
}

// ============================================================================
// Media Type Helpers
// ============================================================================

#[derive(Clone, Copy, PartialEq, Eq)]
enum SourceKind {
    Video,
    Audio,
}

#[derive(Clone, Copy)]
struct VideoCap {
    width: i32,
    height: i32,
    fps: i64,
    bits: u16, // 24 = BGR24, 32 = BGRA32
}

const VIDEO_CAPS: [VideoCap; 6] = [
    VideoCap { width: 1920, height: 1080, fps: 60, bits: 24 },
    VideoCap { width: 1920, height: 1080, fps: 30, bits: 24 },
    VideoCap { width: 1280, height: 720, fps: 60, bits: 24 },
    VideoCap { width: 1280, height: 720, fps: 30, bits: 24 },
    VideoCap { width: 1920, height: 1080, fps: 60, bits: 32 },
    VideoCap { width: 1280, height: 720, fps: 60, bits: 32 },
];

unsafe fn build_video_mt(cap: VideoCap) -> AM_MEDIA_TYPE {
    let bytes_per_px = (cap.bits as u32) / 8;
    let image_size = (cap.width as u32) * (cap.height as u32) * bytes_per_px;
    let avg_time = 10_000_000i64 / cap.fps.max(1);
    let vih = VIDEOINFOHEADER {
        rcSource: RECT { left: 0, top: 0, right: cap.width, bottom: cap.height },
        rcTarget: RECT { left: 0, top: 0, right: cap.width, bottom: cap.height },
        dwBitRate: image_size * 8 * (cap.fps as u32),
        dwBitErrorRate: 0,
        AvgTimePerFrame: avg_time,
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: cap.width,
            biHeight: cap.height, // bottom-up DIB (standard DirectShow RGB24/RGB32)
            biPlanes: 1,
            biBitCount: cap.bits,
            biCompression: 0, // BI_RGB
            biSizeImage: image_size,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        },
    };
    let cb = std::mem::size_of::<VIDEOINFOHEADER>();
    let pb = CoTaskMemAlloc(cb) as *mut u8;
    if !pb.is_null() {
        ptr::write(pb as *mut VIDEOINFOHEADER, vih);
    }
    AM_MEDIA_TYPE {
        majortype: MEDIATYPE_Video,
        subtype: if cap.bits == 32 { MEDIASUBTYPE_RGB32 } else { MEDIASUBTYPE_RGB24 },
        bFixedSizeSamples: 1,
        bTemporalCompression: 0,
        lSampleSize: image_size,
        formattype: FORMAT_VideoInfo,
        pUnk: ptr::null_mut(),
        cbFormat: cb as u32,
        pbFormat: pb,
    }
}

unsafe fn build_audio_mt() -> AM_MEDIA_TYPE {
    let wfx = WAVEFORMATEX {
        wFormatTag: 1, // WAVE_FORMAT_PCM
        nChannels: 2,
        nSamplesPerSec: 48_000,
        nAvgBytesPerSec: 48_000 * 4,
        nBlockAlign: 4,
        wBitsPerSample: 16,
        cbSize: 0,
    };
    let cb = std::mem::size_of::<WAVEFORMATEX>(); // 18 bytes
    let pb = CoTaskMemAlloc(cb) as *mut u8;
    if !pb.is_null() {
        ptr::write_unaligned(pb as *mut WAVEFORMATEX, wfx);
    }
    AM_MEDIA_TYPE {
        majortype: MEDIATYPE_Audio,
        subtype: MEDIASUBTYPE_PCM,
        bFixedSizeSamples: 1,
        bTemporalCompression: 0,
        lSampleSize: 4,
        formattype: FORMAT_WaveFormatEx,
        pUnk: ptr::null_mut(),
        cbFormat: cb as u32,
        pbFormat: pb,
    }
}

unsafe fn clone_mt_into(dst: *mut AM_MEDIA_TYPE, src: &AM_MEDIA_TYPE) -> HRESULT {
    if dst.is_null() {
        return E_POINTER;
    }
    let mut copy = *src;
    if src.cbFormat > 0 && !src.pbFormat.is_null() {
        let buf = CoTaskMemAlloc(src.cbFormat as usize) as *mut u8;
        if buf.is_null() {
            return E_OUTOFMEMORY;
        }
        ptr::copy_nonoverlapping(src.pbFormat, buf, src.cbFormat as usize);
        copy.pbFormat = buf;
    } else {
        copy.pbFormat = ptr::null_mut();
        copy.cbFormat = 0;
    }
    if !copy.pUnk.is_null() {
        com_add_ref(copy.pUnk);
    }
    *dst = copy;
    S_OK
}

unsafe fn alloc_cloned_mt(src: &AM_MEDIA_TYPE) -> *mut AM_MEDIA_TYPE {
    let p = CoTaskMemAlloc(std::mem::size_of::<AM_MEDIA_TYPE>()) as *mut AM_MEDIA_TYPE;
    if p.is_null() {
        return ptr::null_mut();
    }
    if clone_mt_into(p, src) < 0 {
        CoTaskMemFree(p as *mut c_void);
        return ptr::null_mut();
    }
    p
}

unsafe fn free_mt_inner(mt: &mut AM_MEDIA_TYPE) {
    if !mt.pbFormat.is_null() {
        CoTaskMemFree(mt.pbFormat as *mut c_void);
        mt.pbFormat = ptr::null_mut();
        mt.cbFormat = 0;
    }
    if !mt.pUnk.is_null() {
        com_release(mt.pUnk);
        mt.pUnk = ptr::null_mut();
    }
}

fn write_wide_fixed(dst: &mut [u16], s: &str) {
    dst.fill(0);
    for (i, c) in s.encode_utf16().take(dst.len().saturating_sub(1)).enumerate() {
        dst[i] = c;
    }
}

unsafe fn alloc_wide_cotask(s: &str) -> *mut u16 {
    let units: Vec<u16> = s.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes = units.len() * 2;
    let p = CoTaskMemAlloc(bytes) as *mut u16;
    if !p.is_null() {
        ptr::copy_nonoverlapping(units.as_ptr(), p, units.len());
    }
    p
}

// ============================================================================
// Shared Memory Readers (`Local\ScreenX_VCam_Video_v2` & `Local\ScreenX_VCam_Audio_v1`)
// ============================================================================

const SHM_VIDEO_NAME: &str = "Local\\ScreenX_VCam_Video_v2";
const SHM_VIDEO_EVENT_NAME: &str = "Local\\ScreenX_VCam_FrameReady_v2";
const SHM_AUDIO_NAME: &str = "Local\\ScreenX_VCam_Audio_v1";

const SHM_VIDEO_MAGIC: u32 = 0x5358_5632; // "SXV2" (triple-buffered seqlock SHM)
const SHM_AUDIO_MAGIC: u32 = 0x5358_5641; // "SXVA"
const SHM_MAX_W: usize = 1920;
const SHM_MAX_H: usize = 1080;
const SHM_SLOT_COUNT: usize = 3;
const SHM_SLOT_BYTES: usize = SHM_MAX_W * SHM_MAX_H * 3; // BGR24 bottom-up
const SHM_VIDEO_TOTAL: usize = 64 + SHM_SLOT_BYTES * SHM_SLOT_COUNT;

const AUDIO_RING_FRAMES: usize = 48_000; // 1.0s stereo 48kHz ring
const SHM_AUDIO_TOTAL: usize = 64 + AUDIO_RING_FRAMES * 4;

#[repr(C)]
struct VideoShmHeader {
    magic: AtomicU32,
    active_slot: AtomicU32,
    width: AtomicU32,
    height: AtomicU32,
    active: AtomicU32,
    seq: AtomicU32,
    last_tick_ms: AtomicU64,
    slot_seq: [AtomicU32; 3],
    _reserved: [u32; 5],
}

const _: () = assert!(std::mem::size_of::<VideoShmHeader>() == 64);

#[repr(C)]
struct AudioShmHeader {
    magic: AtomicU32,
    write_frame: AtomicU32,
    active: AtomicU32,
    _pad: u32,
    last_tick_ms: AtomicU64,
}

struct MappedShm {
    handle: *mut c_void,
    ptr: *mut u8,
}

unsafe impl Send for MappedShm {}

impl MappedShm {
    unsafe fn open(name: &str, size: usize) -> Option<Self> {
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        let h = OpenFileMappingW(FILE_MAP_READ, 0, wide.as_ptr());
        if h.is_null() {
            return None;
        }
        let p = MapViewOfFile(h, FILE_MAP_READ, 0, 0, size);
        if p.is_null() {
            CloseHandle(h);
            return None;
        }
        Some(Self { handle: h, ptr: p })
    }
}

impl Drop for MappedShm {
    fn drop(&mut self) {
        unsafe {
            if !self.ptr.is_null() {
                UnmapViewOfFile(self.ptr as *const c_void);
            }
            if !self.handle.is_null() {
                CloseHandle(self.handle);
            }
        }
    }
}

// ============================================================================
// Shared Filter + Pin State
// ============================================================================

struct ConnectionState {
    connected_pin: *mut c_void,
    mem_input_pin: *mut c_void,
    allocator: *mut c_void,
    media_type: AM_MEDIA_TYPE,
    worker_stop: Option<Arc<AtomicBool>>,
    worker_handle: Option<std::thread::JoinHandle<()>>,
}

unsafe impl Send for ConnectionState {}

struct SharedSourceCore {
    kind: SourceKind,
    state: AtomicI32,
    graph: std::sync::Mutex<*mut c_void>,
    clock: std::sync::Mutex<*mut c_void>,
    filter_name: std::sync::Mutex<String>,
    selected_cap: std::sync::Mutex<VideoCap>,
    conn: std::sync::Mutex<ConnectionState>,
}

unsafe impl Send for SharedSourceCore {}
unsafe impl Sync for SharedSourceCore {}

impl SharedSourceCore {
    fn new(kind: SourceKind) -> Arc<Self> {
        let default_mt = unsafe {
            match kind {
                SourceKind::Video => build_video_mt(VIDEO_CAPS[0]),
                SourceKind::Audio => build_audio_mt(),
            }
        };
        Arc::new(Self {
            kind,
            state: AtomicI32::new(STATE_STOPPED),
            graph: std::sync::Mutex::new(ptr::null_mut()),
            clock: std::sync::Mutex::new(ptr::null_mut()),
            filter_name: std::sync::Mutex::new(match kind {
                SourceKind::Video => "ScreenX Virtual Camera".into(),
                SourceKind::Audio => "ScreenX Virtual Audio".into(),
            }),
            selected_cap: std::sync::Mutex::new(VIDEO_CAPS[0]),
            conn: std::sync::Mutex::new(ConnectionState {
                connected_pin: ptr::null_mut(),
                mem_input_pin: ptr::null_mut(),
                allocator: ptr::null_mut(),
                media_type: default_mt,
                worker_stop: None,
                worker_handle: None,
            }),
        })
    }

    fn start_streaming(&self) {
        let mut conn = self.conn.lock().unwrap();
        if conn.mem_input_pin.is_null() || conn.allocator.is_null() || conn.worker_handle.is_some() {
            return;
        }
        unsafe {
            let alloc_vtbl = *(conn.allocator as *mut *const IMemAllocatorVtbl);
            let _ = ((*alloc_vtbl).Commit)(conn.allocator);
            com_add_ref(conn.mem_input_pin);
            com_add_ref(conn.allocator);
        }

        let mem_pin_addr = conn.mem_input_pin as usize;
        let alloc_addr = conn.allocator as usize;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);
        let kind = self.kind;
        let cap = *self.selected_cap.lock().unwrap();

        let handle = std::thread::Builder::new()
            .name(match kind {
                SourceKind::Video => "screenx-vcam-push".into(),
                SourceKind::Audio => "screenx-vaud-push".into(),
            })
            .spawn(move || unsafe {
                let _ = CoInitializeEx(ptr::null_mut(), 0);
                let mem_pin = mem_pin_addr as *mut c_void;
                let allocator = alloc_addr as *mut c_void;
                match kind {
                    SourceKind::Video => run_video_push(mem_pin, allocator, cap, stop_clone),
                    SourceKind::Audio => run_audio_push(mem_pin, allocator, stop_clone),
                }
                com_release(mem_pin);
                com_release(allocator);
                CoUninitialize();
            })
            .ok();

        conn.worker_stop = Some(stop);
        conn.worker_handle = handle;
    }

    fn stop_streaming(&self) {
        let (stop, handle, alloc) = {
            let mut conn = self.conn.lock().unwrap();
            let s = conn.worker_stop.take();
            let h = conn.worker_handle.take();
            let a = conn.allocator;
            if !a.is_null() {
                unsafe {
                    let alloc_vtbl = *(a as *mut *const IMemAllocatorVtbl);
                    // Decommit unblocks any blocked GetBuffer() inside the worker immediately!
                    let _ = ((*alloc_vtbl).Decommit)(a);
                }
            }
            (s, h, a)
        };
        if let Some(flag) = stop {
            flag.store(true, Ordering::Relaxed);
        }
        if let Some(jh) = handle {
            let _ = jh.join();
        }
        let _ = alloc;
    }
}

impl Drop for SharedSourceCore {
    fn drop(&mut self) {
        self.stop_streaming();
        unsafe {
            let mut c = self.conn.lock().unwrap();
            free_mt_inner(&mut c.media_type);
            if !c.connected_pin.is_null() {
                com_release(c.connected_pin);
            }
            if !c.mem_input_pin.is_null() {
                com_release(c.mem_input_pin);
            }
            if !c.allocator.is_null() {
                com_release(c.allocator);
            }
            let mut clk = self.clock.lock().unwrap();
            if !clk.is_null() {
                com_release(*clk);
                *clk = ptr::null_mut();
            }
        }
    }
}

unsafe fn copy_bgr24_slot_to_dst(
    src_base: *const u8,
    dst_ptr: *mut u8,
    out_w: usize,
    out_h: usize,
    bpp: usize,
    frame_bytes: usize,
    x_lut: &[usize],
) {
    if out_w == SHM_MAX_W && out_h == SHM_MAX_H && bpp == 3 {
        ptr::copy_nonoverlapping(src_base, dst_ptr, frame_bytes);
    } else if out_w == SHM_MAX_W && out_h == SHM_MAX_H && bpp == 4 {
        let total = out_w * out_h;
        let dst32 = dst_ptr as *mut u32;
        for i in 0..total {
            let sp = src_base.add(i * 3);
            let px = (*sp as u32)
                | ((*sp.add(1) as u32) << 8)
                | ((*sp.add(2) as u32) << 16)
                | 0xFF00_0000;
            *dst32.add(i) = px;
        }
    } else {
        // Fast LUT downsample (e.g. 1920x1080 -> 1280x720)
        for y in 0..out_h {
            let sy = (y * SHM_MAX_H) / out_h;
            let src_row = src_base.add(sy * SHM_MAX_W * 3);
            let dst_row = dst_ptr.add(y * out_w * bpp);
            if bpp == 4 {
                let dst32 = dst_row as *mut u32;
                for x in 0..out_w {
                    let sp = src_row.add(x_lut[x]);
                    *dst32.add(x) = (*sp as u32)
                        | ((*sp.add(1) as u32) << 8)
                        | ((*sp.add(2) as u32) << 16)
                        | 0xFF00_0000;
                }
            } else {
                for x in 0..out_w {
                    let sp = src_row.add(x_lut[x]);
                    let dp = dst_row.add(x * 3);
                    *dp = *sp;
                    *dp.add(1) = *sp.add(1);
                    *dp.add(2) = *sp.add(2);
                }
            }
        }
    }
}

unsafe fn run_video_push(
    mem_pin: *mut c_void,
    allocator: *mut c_void,
    cap: VideoCap,
    stop: Arc<AtomicBool>,
) {
    let _timer_guard = HiResTimerGuard::enter();

    let out_w = cap.width.max(1) as usize;
    let out_h = cap.height.max(1) as usize;
    let bpp = (cap.bits as usize) / 8;
    let frame_bytes = out_w * out_h * bpp;
    let fps = cap.fps.max(1) as u64;
    let frame_dt_100ns = 10_000_000i64 / (fps as i64);
    let frame_dur = Duration::from_nanos(1_000_000_000u64 / fps);
    // Minimum inter-frame floor (~60% of nominal period) prevents burst floods while delivering
    // brand-new ScreenX frames with < 1 ms event-driven wakeup latency!
    let min_push_gap = Duration::from_nanos((1_000_000_000u64 * 6) / (fps * 10));

    let mut x_lut = vec![0usize; out_w];
    for x in 0..out_w {
        x_lut[x] = ((x * SHM_MAX_W) / out_w) * 3;
    }

    let mut shm: Option<MappedShm> = None;
    let mut evt: Option<OpenedEvent> = None;
    let mut last_shm_try = Instant::now() - Duration::from_secs(2);
    let start_clock = Instant::now();
    let mut last_pushed_seq: u32 = 0;
    let mut last_push_at = Instant::now() - frame_dur;
    let mut prev_t_end: i64 = 0;

    let alloc_vtbl = *(allocator as *mut *const IMemAllocatorVtbl);
    let pin_vtbl = *(mem_pin as *mut *const IMemInputPinVtbl);

    while !stop.load(Ordering::Acquire) {
        if shm.is_none() && last_shm_try.elapsed() >= Duration::from_millis(250) {
            shm = MappedShm::open(SHM_VIDEO_NAME, SHM_VIDEO_TOTAL);
            if shm.is_some() {
                evt = OpenedEvent::open(SHM_VIDEO_EVENT_NAME);
                last_pushed_seq = 0;
            }
            last_shm_try = Instant::now();
        }

        // Event-driven low-latency pacing: wake IMMEDIATELY (<0.2 ms) when ScreenX publishes a new
        // frame, or push a steady heartbeat frame at `frame_dur` when the phone screen is static.
        let since_last = last_push_at.elapsed();
        if since_last < frame_dur {
            let has_new_frame = shm.as_ref().is_some_and(|m| {
                let hdr = &*(m.ptr as *const VideoShmHeader);
                hdr.magic.load(Ordering::Acquire) == SHM_VIDEO_MAGIC
                    && hdr.active.load(Ordering::Acquire) == 1
                    && hdr.seq.load(Ordering::Acquire) != last_pushed_seq
            });
            if !(has_new_frame && since_last >= min_push_gap) {
                let wait_rem = frame_dur.saturating_sub(since_last);
                let wait_ms = (wait_rem.as_millis() as u32).clamp(1, 20);
                if let Some(ref e) = evt {
                    let _ = e.wait_ms(wait_ms);
                } else {
                    std::thread::sleep(Duration::from_millis(wait_ms.min(4) as u64));
                }
                if stop.load(Ordering::Acquire) {
                    break;
                }
                // Re-check minimum gap after event wake to keep cadence smooth
                if last_push_at.elapsed() < min_push_gap {
                    let rem = min_push_gap.saturating_sub(last_push_at.elapsed());
                    if rem >= Duration::from_millis(1) {
                        std::thread::sleep(rem);
                    }
                }
            }
        }

        let mut sample: *mut c_void = ptr::null_mut();
        let hr = ((*alloc_vtbl).GetBuffer)(allocator, &mut sample, ptr::null_mut(), ptr::null_mut(), 0);
        if hr < 0 || sample.is_null() {
            break;
        }

        let sample_vtbl = *(sample as *mut *const IMediaSampleVtbl);
        let mut dst_ptr: *mut u8 = ptr::null_mut();
        let cap_len = ((*sample_vtbl).GetSize)(sample) as usize;

        if ((*sample_vtbl).GetPointer)(sample, &mut dst_ptr) >= 0
            && !dst_ptr.is_null()
            && cap_len >= frame_bytes
        {
            let mut copied = false;
            let mut disconnected = false;
            if let Some(ref m) = shm {
                let hdr = &*(m.ptr as *const VideoShmHeader);
                let magic = hdr.magic.load(Ordering::Acquire);
                let active = hdr.active.load(Ordering::Acquire);
                if magic == SHM_VIDEO_MAGIC && active == 1 {
                    let src_w = hdr.width.load(Ordering::Acquire) as usize;
                    let src_h = hdr.height.load(Ordering::Acquire) as usize;
                    if src_w == SHM_MAX_W && src_h == SHM_MAX_H {
                        // Lock-free triple-buffer + seqlock read: guarantees 100% tear-free,
                        // glitch-free frames even under heavy OBS/Discord load!
                        for _attempt in 0..4 {
                            let slot = (hdr.active_slot.load(Ordering::Acquire) as usize)
                                % SHM_SLOT_COUNT;
                            let seq_before = hdr.slot_seq[slot].load(Ordering::Acquire);
                            if (seq_before & 1) != 0 {
                                std::hint::spin_loop();
                                continue;
                            }
                            let cur_global_seq = hdr.seq.load(Ordering::Acquire);
                            fence(Ordering::Acquire);

                            let src_base = m.ptr.add(64 + slot * SHM_SLOT_BYTES);
                            copy_bgr24_slot_to_dst(
                                src_base,
                                dst_ptr,
                                out_w,
                                out_h,
                                bpp,
                                frame_bytes,
                                &x_lut,
                            );

                            fence(Ordering::Acquire);
                            let seq_after = hdr.slot_seq[slot].load(Ordering::Acquire);
                            if seq_before == seq_after {
                                last_pushed_seq = cur_global_seq;
                                copied = true;
                                break;
                            }
                        }
                    }
                } else if active == 0 {
                    disconnected = true;
                }
            }
            if disconnected {
                shm = None;
                evt = None;
                last_pushed_seq = 0;
            }

            if !copied {
                // Clean dark slate standby canvas when ScreenX stream is idle
                ptr::write_bytes(dst_ptr, 16, frame_bytes);
            }

            // Monotonic wall-clock timestamps keep OBS/Discord locked to live time with 0 drift lag
            let now_100ns = (start_clock.elapsed().as_nanos() / 100) as i64;
            let t_start = now_100ns.max(prev_t_end);
            let t_end = t_start + frame_dt_100ns;
            prev_t_end = t_end;
            last_push_at = Instant::now();

            let _ = ((*sample_vtbl).SetActualDataLength)(sample, frame_bytes as i32);
            let _ = ((*sample_vtbl).SetTime)(sample, &t_start, &t_end);
            let _ = ((*sample_vtbl).SetSyncPoint)(sample, 1);
            let recv_hr = ((*pin_vtbl).Receive)(mem_pin, sample);
            com_release(sample);
            if recv_hr < 0 {
                break;
            }
        } else {
            com_release(sample);
        }
    }
}

unsafe fn run_audio_push(mem_pin: *mut c_void, allocator: *mut c_void, stop: Arc<AtomicBool>) {
    let _timer_guard = HiResTimerGuard::enter();

    // 10ms chunk = 480 stereo frames * 4 bytes = 1920 bytes @ 48 kHz
    const CHUNK_FRAMES: usize = 480;
    const CHUNK_BYTES: usize = CHUNK_FRAMES * 4;
    const CHUNK_100NS: i64 = 100_000; // 10.0 ms

    let mut shm: Option<MappedShm> = None;
    let mut last_shm_try = Instant::now() - Duration::from_secs(2);
    let mut read_frame: Option<u32> = None;
    let start_clock = Instant::now();
    let mut chunk_idx: u64 = 0;

    let alloc_vtbl = *(allocator as *mut *const IMemAllocatorVtbl);
    let pin_vtbl = *(mem_pin as *mut *const IMemInputPinVtbl);

    while !stop.load(Ordering::Acquire) {
        if shm.is_none() && last_shm_try.elapsed() >= Duration::from_millis(250) {
            shm = MappedShm::open(SHM_AUDIO_NAME, SHM_AUDIO_TOTAL);
            read_frame = None;
            last_shm_try = Instant::now();
        }

        let mut sample: *mut c_void = ptr::null_mut();
        let hr = ((*alloc_vtbl).GetBuffer)(allocator, &mut sample, ptr::null_mut(), ptr::null_mut(), 0);
        if hr < 0 || sample.is_null() {
            break;
        }

        let sample_vtbl = *(sample as *mut *const IMediaSampleVtbl);
        let mut dst_ptr: *mut u8 = ptr::null_mut();
        let cap_len = ((*sample_vtbl).GetSize)(sample) as usize;

        if ((*sample_vtbl).GetPointer)(sample, &mut dst_ptr) >= 0
            && !dst_ptr.is_null()
            && cap_len >= CHUNK_BYTES
        {
            let mut filled = false;
            let mut disconnected = false;
            if let Some(ref m) = shm {
                let hdr = &*(m.ptr as *const AudioShmHeader);
                let magic = hdr.magic.load(Ordering::Acquire);
                let active = hdr.active.load(Ordering::Acquire);
                if magic == SHM_AUDIO_MAGIC && active == 1 {
                    let w_pos = hdr.write_frame.load(Ordering::Acquire);
                    let mut r_pos = read_frame.unwrap_or_else(|| w_pos.wrapping_sub(1024));
                    let avail = w_pos.wrapping_sub(r_pos);

                    // iPhone USB LPCM delivers discrete 1024-frame (21.33 ms) packets:
                    // keep headroom up to 50 ms (2400 frames) before catching up to 21.33 ms so
                    // steady-state USB audio NEVER chops or drops half-packets!
                    if avail > 2400 && avail < 0x8000_0000 {
                        r_pos = w_pos.wrapping_sub(1024);
                    }

                    if w_pos.wrapping_sub(r_pos) >= CHUNK_FRAMES as u32
                        && w_pos.wrapping_sub(r_pos) < 0x8000_0000
                    {
                        let ring_base = m.ptr.add(64) as *const u32; // 1 stereo i16 pair = 4 bytes = u32
                        let dst_pairs = dst_ptr as *mut u32;
                        for i in 0..CHUNK_FRAMES {
                            let idx = (r_pos.wrapping_add(i as u32) as usize) % AUDIO_RING_FRAMES;
                            *dst_pairs.add(i) = *ring_base.add(idx);
                        }
                        read_frame = Some(r_pos.wrapping_add(CHUNK_FRAMES as u32));
                        filled = true;
                    }
                } else if active == 0 {
                    disconnected = true;
                }
            }
            if disconnected {
                shm = None;
                read_frame = None;
            }

            if !filled {
                ptr::write_bytes(dst_ptr, 0, CHUNK_BYTES);
            }

            let t_start = (chunk_idx as i64) * CHUNK_100NS;
            let t_end = t_start + CHUNK_100NS;
            let _ = ((*sample_vtbl).SetActualDataLength)(sample, CHUNK_BYTES as i32);
            let _ = ((*sample_vtbl).SetTime)(sample, &t_start, &t_end);
            let _ = ((*sample_vtbl).SetSyncPoint)(sample, 1);
            let recv_hr = ((*pin_vtbl).Receive)(mem_pin, sample);
            com_release(sample);
            if recv_hr < 0 {
                break;
            }
        } else {
            com_release(sample);
        }

        chunk_idx += 1;
        let next_due = start_clock + Duration::from_millis(10 * chunk_idx);
        let now = Instant::now();
        if next_due > now {
            std::thread::sleep(next_due - now);
        }
    }
}

// ============================================================================
// COM Object: SourceFilter (IBaseFilter + IMediaFilter + IPersist + IAMFilterMiscFlags)
// ============================================================================

#[repr(C)]
struct IBaseFilterVtbl {
    base: IUnknownVtbl,
    GetClassID: unsafe extern "system" fn(*mut c_void, *mut GUID) -> HRESULT,
    Stop: unsafe extern "system" fn(*mut c_void) -> HRESULT,
    Pause: unsafe extern "system" fn(*mut c_void) -> HRESULT,
    Run: unsafe extern "system" fn(*mut c_void, i64) -> HRESULT,
    GetState: unsafe extern "system" fn(*mut c_void, u32, *mut i32) -> HRESULT,
    SetSyncSource: unsafe extern "system" fn(*mut c_void, *mut c_void) -> HRESULT,
    GetSyncSource: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT,
    EnumPins: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT,
    FindPin: unsafe extern "system" fn(*mut c_void, *const u16, *mut *mut c_void) -> HRESULT,
    QueryFilterInfo: unsafe extern "system" fn(*mut c_void, *mut FILTER_INFO) -> HRESULT,
    JoinFilterGraph: unsafe extern "system" fn(*mut c_void, *mut c_void, *const u16) -> HRESULT,
    QueryVendorInfo: unsafe extern "system" fn(*mut c_void, *mut *mut u16) -> HRESULT,
}

#[repr(C)]
struct IAMFilterMiscFlagsVtbl {
    base: IUnknownVtbl,
    GetMiscFlags: unsafe extern "system" fn(*mut c_void) -> u32,
}

#[repr(C)]
struct SourceFilter {
    vtbl_filter: *const IBaseFilterVtbl,
    vtbl_misc: *const IAMFilterMiscFlagsVtbl,
    ref_count: AtomicU32,
    core: Arc<SharedSourceCore>,
    pin: *mut SourcePin,
}

impl SourceFilter {
    unsafe fn create(kind: SourceKind) -> *mut c_void {
        DLL_LOCKS.fetch_add(1, Ordering::Relaxed);
        let core = SharedSourceCore::new(kind);
        let filter = Box::into_raw(Box::new(Self {
            vtbl_filter: &FILTER_VTBL,
            vtbl_misc: &MISC_VTBL,
            ref_count: AtomicU32::new(1),
            core: Arc::clone(&core),
            pin: ptr::null_mut(),
        }));
        let pin = SourcePin::create(core, filter);
        (*filter).pin = pin;
        filter as *mut c_void
    }

    #[inline]
    unsafe fn from_misc(this: *mut c_void) -> *mut Self {
        (this as *mut u8).sub(std::mem::size_of::<*const c_void>()) as *mut Self
    }
}

static FILTER_VTBL: IBaseFilterVtbl = IBaseFilterVtbl {
    base: IUnknownVtbl {
        QueryInterface: filter_qi,
        AddRef: filter_add_ref,
        Release: filter_release,
    },
    GetClassID: filter_get_class_id,
    Stop: filter_stop,
    Pause: filter_pause,
    Run: filter_run,
    GetState: filter_get_state,
    SetSyncSource: filter_set_sync_source,
    GetSyncSource: filter_get_sync_source,
    EnumPins: filter_enum_pins,
    FindPin: filter_find_pin,
    QueryFilterInfo: filter_query_info,
    JoinFilterGraph: filter_join_graph,
    QueryVendorInfo: filter_query_vendor,
};

static MISC_VTBL: IAMFilterMiscFlagsVtbl = IAMFilterMiscFlagsVtbl {
    base: IUnknownVtbl {
        QueryInterface: misc_qi,
        AddRef: misc_add_ref,
        Release: misc_release,
    },
    GetMiscFlags: misc_get_flags,
};

unsafe extern "system" fn filter_qi(this: *mut c_void, riid: *const GUID, ppv: *mut *mut c_void) -> HRESULT {
    if ppv.is_null() || riid.is_null() {
        return E_POINTER;
    }
    *ppv = ptr::null_mut();
    let f = this as *mut SourceFilter;
    let id = *riid;
    if id == IID_IUnknown || id == IID_IPersist || id == IID_IMediaFilter || id == IID_IBaseFilter {
        *ppv = f as *mut c_void;
        filter_add_ref(this);
        S_OK
    } else if id == IID_IAMFilterMiscFlags {
        *ppv = (&mut (*f).vtbl_misc as *mut *const IAMFilterMiscFlagsVtbl) as *mut c_void;
        filter_add_ref(this);
        S_OK
    } else {
        E_NOINTERFACE
    }
}

unsafe extern "system" fn filter_add_ref(this: *mut c_void) -> u32 {
    let f = &*(this as *mut SourceFilter);
    f.ref_count.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn filter_release(this: *mut c_void) -> u32 {
    let f = this as *mut SourceFilter;
    let prev = (*f).ref_count.fetch_sub(1, Ordering::AcqRel);
    if prev == 1 {
        (*f).core.stop_streaming();
        if !(*f).pin.is_null() {
            let pin = (*f).pin;
            (*pin).owner_filter.store(ptr::null_mut(), Ordering::Release);
            pin_release(pin as *mut c_void);
        }
        drop(Box::from_raw(f));
        DLL_LOCKS.fetch_sub(1, Ordering::Relaxed);
        0
    } else {
        prev - 1
    }
}

unsafe extern "system" fn misc_qi(this: *mut c_void, riid: *const GUID, ppv: *mut *mut c_void) -> HRESULT {
    filter_qi(SourceFilter::from_misc(this) as *mut c_void, riid, ppv)
}
unsafe extern "system" fn misc_add_ref(this: *mut c_void) -> u32 {
    filter_add_ref(SourceFilter::from_misc(this) as *mut c_void)
}
unsafe extern "system" fn misc_release(this: *mut c_void) -> u32 {
    filter_release(SourceFilter::from_misc(this) as *mut c_void)
}
unsafe extern "system" fn misc_get_flags(_this: *mut c_void) -> u32 {
    2 // AM_FILTER_MISC_FLAGS_IS_SOURCE
}

unsafe extern "system" fn filter_get_class_id(this: *mut c_void, pclsid: *mut GUID) -> HRESULT {
    if pclsid.is_null() {
        return E_POINTER;
    }
    let f = &*(this as *mut SourceFilter);
    *pclsid = match f.core.kind {
        SourceKind::Video => CLSID_SCREENX_VCAM,
        SourceKind::Audio => CLSID_SCREENX_VAUDIO,
    };
    S_OK
}

unsafe extern "system" fn filter_stop(this: *mut c_void) -> HRESULT {
    let f = &*(this as *mut SourceFilter);
    f.core.state.store(STATE_STOPPED, Ordering::Release);
    f.core.stop_streaming();
    S_OK
}

unsafe extern "system" fn filter_pause(this: *mut c_void) -> HRESULT {
    let f = &*(this as *mut SourceFilter);
    let prev = f.core.state.swap(STATE_PAUSED, Ordering::AcqRel);
    if prev == STATE_STOPPED {
        f.core.start_streaming();
    }
    S_OK
}

unsafe extern "system" fn filter_run(this: *mut c_void, _t_start: i64) -> HRESULT {
    let f = &*(this as *mut SourceFilter);
    f.core.state.store(STATE_RUNNING, Ordering::Release);
    f.core.start_streaming();
    S_OK
}

unsafe extern "system" fn filter_get_state(this: *mut c_void, _timeout: u32, pstate: *mut i32) -> HRESULT {
    if pstate.is_null() {
        return E_POINTER;
    }
    let f = &*(this as *mut SourceFilter);
    *pstate = f.core.state.load(Ordering::Acquire);
    S_OK
}

unsafe extern "system" fn filter_set_sync_source(this: *mut c_void, pclock: *mut c_void) -> HRESULT {
    let f = &*(this as *mut SourceFilter);
    let mut clk = f.core.clock.lock().unwrap();
    if !pclock.is_null() {
        com_add_ref(pclock);
    }
    if !(*clk).is_null() {
        com_release(*clk);
    }
    *clk = pclock;
    S_OK
}

unsafe extern "system" fn filter_get_sync_source(this: *mut c_void, ppclock: *mut *mut c_void) -> HRESULT {
    if ppclock.is_null() {
        return E_POINTER;
    }
    let f = &*(this as *mut SourceFilter);
    let clk = *f.core.clock.lock().unwrap();
    if !clk.is_null() {
        com_add_ref(clk);
    }
    *ppclock = clk;
    S_OK
}

unsafe extern "system" fn filter_enum_pins(this: *mut c_void, ppenum: *mut *mut c_void) -> HRESULT {
    if ppenum.is_null() {
        return E_POINTER;
    }
    let f = &*(this as *mut SourceFilter);
    *ppenum = PinEnumerator::create(f.pin as *mut c_void, 0);
    S_OK
}

unsafe extern "system" fn filter_find_pin(this: *mut c_void, _id: *const u16, pppin: *mut *mut c_void) -> HRESULT {
    if pppin.is_null() {
        return E_POINTER;
    }
    let f = &*(this as *mut SourceFilter);
    pin_add_ref(f.pin as *mut c_void);
    *pppin = f.pin as *mut c_void;
    S_OK
}

unsafe extern "system" fn filter_query_info(this: *mut c_void, pinfo: *mut FILTER_INFO) -> HRESULT {
    if pinfo.is_null() {
        return E_POINTER;
    }
    let f = &*(this as *mut SourceFilter);
    let name = f.core.filter_name.lock().unwrap().clone();
    write_wide_fixed(&mut (*pinfo).achName, &name);
    let g = *f.core.graph.lock().unwrap();
    if !g.is_null() {
        com_add_ref(g);
    }
    (*pinfo).pGraph = g;
    S_OK
}

unsafe extern "system" fn filter_join_graph(this: *mut c_void, pgraph: *mut c_void, pname: *const u16) -> HRESULT {
    let f = &*(this as *mut SourceFilter);
    // Do NOT AddRef pGraph (DirectShow rule to avoid circular reference with FilterGraph!)
    *f.core.graph.lock().unwrap() = pgraph;
    if !pname.is_null() {
        let mut len = 0usize;
        while *pname.add(len) != 0 && len < 127 {
            len += 1;
        }
        let s = String::from_utf16_lossy(std::slice::from_raw_parts(pname, len));
        if !s.is_empty() {
            *f.core.filter_name.lock().unwrap() = s;
        }
    }
    S_OK
}

unsafe extern "system" fn filter_query_vendor(_this: *mut c_void, pvendor: *mut *mut u16) -> HRESULT {
    if pvendor.is_null() {
        return E_POINTER;
    }
    *pvendor = alloc_wide_cotask("ScreenX");
    S_OK
}

// ============================================================================
// COM Object: SourcePin (IPin + IAMStreamConfig + IKsPropertySet)
// ============================================================================

#[repr(C)]
struct IPinVtbl {
    base: IUnknownVtbl,
    Connect: unsafe extern "system" fn(*mut c_void, *mut c_void, *const AM_MEDIA_TYPE) -> HRESULT,
    ReceiveConnection: unsafe extern "system" fn(*mut c_void, *mut c_void, *const AM_MEDIA_TYPE) -> HRESULT,
    Disconnect: unsafe extern "system" fn(*mut c_void) -> HRESULT,
    ConnectedTo: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT,
    ConnectionMediaType: unsafe extern "system" fn(*mut c_void, *mut AM_MEDIA_TYPE) -> HRESULT,
    QueryPinInfo: unsafe extern "system" fn(*mut c_void, *mut PIN_INFO) -> HRESULT,
    QueryDirection: unsafe extern "system" fn(*mut c_void, *mut i32) -> HRESULT,
    QueryId: unsafe extern "system" fn(*mut c_void, *mut *mut u16) -> HRESULT,
    QueryAccept: unsafe extern "system" fn(*mut c_void, *const AM_MEDIA_TYPE) -> HRESULT,
    EnumMediaTypes: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT,
    QueryInternalConnections: unsafe extern "system" fn(*mut c_void, *mut *mut c_void, *mut u32) -> HRESULT,
    EndOfStream: unsafe extern "system" fn(*mut c_void) -> HRESULT,
    BeginFlush: unsafe extern "system" fn(*mut c_void) -> HRESULT,
    EndFlush: unsafe extern "system" fn(*mut c_void) -> HRESULT,
    NewSegment: unsafe extern "system" fn(*mut c_void, i64, i64, f64) -> HRESULT,
}

#[repr(C)]
struct IAMStreamConfigVtbl {
    base: IUnknownVtbl,
    SetFormat: unsafe extern "system" fn(*mut c_void, *const AM_MEDIA_TYPE) -> HRESULT,
    GetFormat: unsafe extern "system" fn(*mut c_void, *mut *mut AM_MEDIA_TYPE) -> HRESULT,
    GetNumberOfCapabilities: unsafe extern "system" fn(*mut c_void, *mut i32, *mut i32) -> HRESULT,
    GetStreamCaps: unsafe extern "system" fn(*mut c_void, i32, *mut *mut AM_MEDIA_TYPE, *mut u8) -> HRESULT,
}

#[repr(C)]
struct IKsPropertySetVtbl {
    base: IUnknownVtbl,
    Set: unsafe extern "system" fn(*mut c_void, *const GUID, u32, *mut c_void, u32, *mut c_void, u32) -> HRESULT,
    Get: unsafe extern "system" fn(*mut c_void, *const GUID, u32, *mut c_void, u32, *mut c_void, u32, *mut u32) -> HRESULT,
    QuerySupported: unsafe extern "system" fn(*mut c_void, *const GUID, u32, *mut u32) -> HRESULT,
}

#[repr(C)]
struct SourcePin {
    vtbl_pin: *const IPinVtbl,
    vtbl_cfg: *const IAMStreamConfigVtbl,
    vtbl_ks: *const IKsPropertySetVtbl,
    ref_count: AtomicU32,
    core: Arc<SharedSourceCore>,
    owner_filter: std::sync::atomic::AtomicPtr<SourceFilter>,
}

impl SourcePin {
    unsafe fn create(core: Arc<SharedSourceCore>, owner: *mut SourceFilter) -> *mut Self {
        Box::into_raw(Box::new(Self {
            vtbl_pin: &PIN_VTBL,
            vtbl_cfg: &CFG_VTBL,
            vtbl_ks: &KS_VTBL,
            ref_count: AtomicU32::new(1),
            core,
            owner_filter: std::sync::atomic::AtomicPtr::new(owner),
        }))
    }

    #[inline]
    unsafe fn from_cfg(this: *mut c_void) -> *mut Self {
        (this as *mut u8).sub(std::mem::size_of::<*const c_void>()) as *mut Self
    }

    #[inline]
    unsafe fn from_ks(this: *mut c_void) -> *mut Self {
        (this as *mut u8).sub(2 * std::mem::size_of::<*const c_void>()) as *mut Self
    }

    unsafe fn match_media_type(&self, pmt: *const AM_MEDIA_TYPE) -> Option<(AM_MEDIA_TYPE, Option<VideoCap>)> {
        if pmt.is_null() {
            return match self.core.kind {
                SourceKind::Video => {
                    let cap = *self.core.selected_cap.lock().unwrap();
                    Some((build_video_mt(cap), Some(cap)))
                }
                SourceKind::Audio => Some((build_audio_mt(), None)),
            };
        }
        let mt = &*pmt;
        match self.core.kind {
            SourceKind::Video => {
                if mt.majortype != GUID_NULL && mt.majortype != MEDIATYPE_Video {
                    return None;
                }
                let mut chosen = *self.core.selected_cap.lock().unwrap();
                if mt.subtype == MEDIASUBTYPE_RGB32 {
                    chosen.bits = 32;
                } else if mt.subtype == MEDIASUBTYPE_RGB24 {
                    chosen.bits = 24;
                } else if mt.subtype != GUID_NULL {
                    return None;
                }
                if mt.formattype == FORMAT_VideoInfo
                    && !mt.pbFormat.is_null()
                    && (mt.cbFormat as usize) >= std::mem::size_of::<VIDEOINFOHEADER>()
                {
                    let vih = &*(mt.pbFormat as *const VIDEOINFOHEADER);
                    let w = vih.bmiHeader.biWidth;
                    let h = vih.bmiHeader.biHeight.abs();
                    if (w == 1920 && h == 1080) || (w == 1280 && h == 720) {
                        chosen.width = w;
                        chosen.height = h;
                    } else if w != 0 && h != 0 {
                        return None;
                    }
                    if vih.AvgTimePerFrame > 0 {
                        let fps = (10_000_000i64 / vih.AvgTimePerFrame).clamp(15, 60);
                        chosen.fps = fps;
                    }
                }
                Some((build_video_mt(chosen), Some(chosen)))
            }
            SourceKind::Audio => {
                if mt.majortype != GUID_NULL && mt.majortype != MEDIATYPE_Audio {
                    return None;
                }
                if mt.subtype != GUID_NULL && mt.subtype != MEDIASUBTYPE_PCM {
                    return None;
                }
                if mt.formattype == FORMAT_WaveFormatEx
                    && !mt.pbFormat.is_null()
                    && (mt.cbFormat as usize) >= std::mem::size_of::<WAVEFORMATEX>()
                {
                    let wfx = ptr::read_unaligned(mt.pbFormat as *const WAVEFORMATEX);
                    if wfx.wFormatTag != 1 || wfx.nChannels != 2 || wfx.nSamplesPerSec != 48_000 || wfx.wBitsPerSample != 16 {
                        return None;
                    }
                }
                Some((build_audio_mt(), None))
            }
        }
    }
}

static PIN_VTBL: IPinVtbl = IPinVtbl {
    base: IUnknownVtbl {
        QueryInterface: pin_qi,
        AddRef: pin_add_ref,
        Release: pin_release,
    },
    Connect: pin_connect,
    ReceiveConnection: pin_receive_connection,
    Disconnect: pin_disconnect,
    ConnectedTo: pin_connected_to,
    ConnectionMediaType: pin_connection_mt,
    QueryPinInfo: pin_query_info,
    QueryDirection: pin_query_dir,
    QueryId: pin_query_id,
    QueryAccept: pin_query_accept,
    EnumMediaTypes: pin_enum_mt,
    QueryInternalConnections: pin_query_internal,
    EndOfStream: pin_noop_ok,
    BeginFlush: pin_noop_ok,
    EndFlush: pin_noop_ok,
    NewSegment: pin_new_segment,
};

static CFG_VTBL: IAMStreamConfigVtbl = IAMStreamConfigVtbl {
    base: IUnknownVtbl {
        QueryInterface: cfg_qi,
        AddRef: cfg_add_ref,
        Release: cfg_release,
    },
    SetFormat: cfg_set_format,
    GetFormat: cfg_get_format,
    GetNumberOfCapabilities: cfg_get_num_caps,
    GetStreamCaps: cfg_get_stream_caps,
};

static KS_VTBL: IKsPropertySetVtbl = IKsPropertySetVtbl {
    base: IUnknownVtbl {
        QueryInterface: ks_qi,
        AddRef: ks_add_ref,
        Release: ks_release,
    },
    Set: ks_set,
    Get: ks_get,
    QuerySupported: ks_query_supported,
};

unsafe extern "system" fn pin_qi(this: *mut c_void, riid: *const GUID, ppv: *mut *mut c_void) -> HRESULT {
    if ppv.is_null() || riid.is_null() {
        return E_POINTER;
    }
    *ppv = ptr::null_mut();
    let p = this as *mut SourcePin;
    let id = *riid;
    if id == IID_IUnknown || id == IID_IPin {
        *ppv = p as *mut c_void;
        pin_add_ref(this);
        S_OK
    } else if id == IID_IAMStreamConfig {
        *ppv = (&mut (*p).vtbl_cfg as *mut *const IAMStreamConfigVtbl) as *mut c_void;
        pin_add_ref(this);
        S_OK
    } else if id == IID_IKsPropertySet {
        *ppv = (&mut (*p).vtbl_ks as *mut *const IKsPropertySetVtbl) as *mut c_void;
        pin_add_ref(this);
        S_OK
    } else {
        E_NOINTERFACE
    }
}

unsafe extern "system" fn pin_add_ref(this: *mut c_void) -> u32 {
    let p = &*(this as *mut SourcePin);
    p.ref_count.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn pin_release(this: *mut c_void) -> u32 {
    let p = this as *mut SourcePin;
    let prev = (*p).ref_count.fetch_sub(1, Ordering::AcqRel);
    if prev == 1 {
        drop(Box::from_raw(p));
        0
    } else {
        prev - 1
    }
}

unsafe extern "system" fn cfg_qi(this: *mut c_void, riid: *const GUID, ppv: *mut *mut c_void) -> HRESULT {
    pin_qi(SourcePin::from_cfg(this) as *mut c_void, riid, ppv)
}
unsafe extern "system" fn cfg_add_ref(this: *mut c_void) -> u32 {
    pin_add_ref(SourcePin::from_cfg(this) as *mut c_void)
}
unsafe extern "system" fn cfg_release(this: *mut c_void) -> u32 {
    pin_release(SourcePin::from_cfg(this) as *mut c_void)
}

unsafe extern "system" fn ks_qi(this: *mut c_void, riid: *const GUID, ppv: *mut *mut c_void) -> HRESULT {
    pin_qi(SourcePin::from_ks(this) as *mut c_void, riid, ppv)
}
unsafe extern "system" fn ks_add_ref(this: *mut c_void) -> u32 {
    pin_add_ref(SourcePin::from_ks(this) as *mut c_void)
}
unsafe extern "system" fn ks_release(this: *mut c_void) -> u32 {
    pin_release(SourcePin::from_ks(this) as *mut c_void)
}

unsafe extern "system" fn pin_connect(
    this: *mut c_void,
    p_receive_pin: *mut c_void,
    pmt: *const AM_MEDIA_TYPE,
) -> HRESULT {
    if p_receive_pin.is_null() {
        return E_POINTER;
    }
    let pin = &*(this as *mut SourcePin);
    {
        let c = pin.core.conn.lock().unwrap();
        if !c.connected_pin.is_null() {
            return VFW_E_ALREADY_CONNECTED;
        }
    }

    let Some(mem_pin) = com_qi(p_receive_pin, &IID_IMemInputPin) else {
        return VFW_E_TYPE_NOT_ACCEPTED;
    };

    // Build candidate media types to try with downstream pin
    let mut candidates: Vec<(AM_MEDIA_TYPE, Option<VideoCap>)> = Vec::new();
    if !pmt.is_null() {
        if let Some(m) = pin.match_media_type(pmt) {
            candidates.push(m);
        } else {
            com_release(mem_pin);
            return VFW_E_TYPE_NOT_ACCEPTED;
        }
    } else {
        match pin.core.kind {
            SourceKind::Video => {
                let preferred = *pin.core.selected_cap.lock().unwrap();
                candidates.push((build_video_mt(preferred), Some(preferred)));
                for cap in VIDEO_CAPS {
                    candidates.push((build_video_mt(cap), Some(cap)));
                }
            }
            SourceKind::Audio => {
                candidates.push((build_audio_mt(), None));
            }
        }
    }

    let recv_vtbl = *(p_receive_pin as *mut *const IPinDownstreamVtbl);
    let mut accepted: Option<(AM_MEDIA_TYPE, Option<VideoCap>)> = None;
    for (mut cand_mt, cap_opt) in candidates {
        if accepted.is_none() && ((*recv_vtbl).ReceiveConnection)(p_receive_pin, this, &cand_mt) >= 0 {
            accepted = Some((cand_mt, cap_opt));
        } else {
            free_mt_inner(&mut cand_mt);
        }
    }

    let Some((mut chosen_mt, chosen_cap)) = accepted else {
        com_release(mem_pin);
        return VFW_E_TYPE_NOT_ACCEPTED;
    };

    // Negotiate IMemAllocator
    let mem_vtbl = *(mem_pin as *mut *const IMemInputPinVtbl);
    let mut allocator: *mut c_void = ptr::null_mut();
    if ((*mem_vtbl).GetAllocator)(mem_pin, &mut allocator) < 0 || allocator.is_null() {
        let _ = CoCreateInstance(
            &CLSID_MemoryAllocator,
            ptr::null_mut(),
            1, // CLSCTX_INPROC_SERVER
            &IID_IMemAllocator,
            &mut allocator,
        );
    }
    if allocator.is_null() {
        let _ = ((*recv_vtbl).Disconnect)(p_receive_pin);
        free_mt_inner(&mut chosen_mt);
        com_release(mem_pin);
        return E_OUTOFMEMORY;
    }

    let buf_size = match pin.core.kind {
        SourceKind::Video => chosen_mt.lSampleSize.max(1920 * 1080 * 3) as i32,
        SourceKind::Audio => 480 * 4 * 2, // >= 1920 bytes
    };
    let mut req = ALLOCATOR_PROPERTIES {
        cBuffers: if pin.core.kind == SourceKind::Video { 2 } else { 4 },
        cbBuffer: buf_size,
        cbAlign: 1,
        cbPrefix: 0,
    };
    let mut actual = ALLOCATOR_PROPERTIES::default();
    let alloc_vtbl = *(allocator as *mut *const IMemAllocatorVtbl);
    if ((*alloc_vtbl).SetProperties)(allocator, &mut req, &mut actual) < 0
        || ((*mem_vtbl).NotifyAllocator)(mem_pin, allocator, 0) < 0
    {
        let _ = ((*recv_vtbl).Disconnect)(p_receive_pin);
        com_release(allocator);
        com_release(mem_pin);
        free_mt_inner(&mut chosen_mt);
        return E_OUTOFMEMORY;
    }

    if let Some(cap) = chosen_cap {
        *pin.core.selected_cap.lock().unwrap() = cap;
    }

    com_add_ref(p_receive_pin);
    let mut c = pin.core.conn.lock().unwrap();
    free_mt_inner(&mut c.media_type);
    c.media_type = chosen_mt;
    c.connected_pin = p_receive_pin;
    c.mem_input_pin = mem_pin;
    c.allocator = allocator;
    S_OK
}

unsafe extern "system" fn pin_receive_connection(
    _this: *mut c_void,
    _connector: *mut c_void,
    _pmt: *const AM_MEDIA_TYPE,
) -> HRESULT {
    VFW_E_INVALID_DIRECTION
}

unsafe extern "system" fn pin_disconnect(this: *mut c_void) -> HRESULT {
    let pin = &*(this as *mut SourcePin);
    pin.core.stop_streaming();
    let mut c = pin.core.conn.lock().unwrap();
    if c.connected_pin.is_null() {
        return S_FALSE;
    }
    com_release(c.connected_pin);
    c.connected_pin = ptr::null_mut();
    if !c.mem_input_pin.is_null() {
        com_release(c.mem_input_pin);
        c.mem_input_pin = ptr::null_mut();
    }
    if !c.allocator.is_null() {
        com_release(c.allocator);
        c.allocator = ptr::null_mut();
    }
    S_OK
}

unsafe extern "system" fn pin_connected_to(this: *mut c_void, ppin: *mut *mut c_void) -> HRESULT {
    if ppin.is_null() {
        return E_POINTER;
    }
    let pin = &*(this as *mut SourcePin);
    let c = pin.core.conn.lock().unwrap();
    if c.connected_pin.is_null() {
        *ppin = ptr::null_mut();
        VFW_E_NOT_CONNECTED
    } else {
        com_add_ref(c.connected_pin);
        *ppin = c.connected_pin;
        S_OK
    }
}

unsafe extern "system" fn pin_connection_mt(this: *mut c_void, pmt: *mut AM_MEDIA_TYPE) -> HRESULT {
    if pmt.is_null() {
        return E_POINTER;
    }
    let pin = &*(this as *mut SourcePin);
    let c = pin.core.conn.lock().unwrap();
    if c.connected_pin.is_null() {
        VFW_E_NOT_CONNECTED
    } else {
        clone_mt_into(pmt, &c.media_type)
    }
}

unsafe extern "system" fn pin_query_info(this: *mut c_void, pinfo: *mut PIN_INFO) -> HRESULT {
    if pinfo.is_null() {
        return E_POINTER;
    }
    let pin = &*(this as *mut SourcePin);
    let owner = pin.owner_filter.load(Ordering::Acquire);
    if !owner.is_null() {
        filter_add_ref(owner as *mut c_void);
    }
    (*pinfo).pFilter = owner as *mut c_void;
    (*pinfo).dir = PINDIR_OUTPUT;
    write_wide_fixed(
        &mut (*pinfo).achName,
        match pin.core.kind {
            SourceKind::Video => "Capture",
            SourceKind::Audio => "Audio Capture",
        },
    );
    S_OK
}

unsafe extern "system" fn pin_query_dir(_this: *mut c_void, pdir: *mut i32) -> HRESULT {
    if pdir.is_null() {
        return E_POINTER;
    }
    *pdir = PINDIR_OUTPUT;
    S_OK
}

unsafe extern "system" fn pin_query_id(_this: *mut c_void, pid: *mut *mut u16) -> HRESULT {
    if pid.is_null() {
        return E_POINTER;
    }
    *pid = alloc_wide_cotask("Out");
    S_OK
}

unsafe extern "system" fn pin_query_accept(this: *mut c_void, pmt: *const AM_MEDIA_TYPE) -> HRESULT {
    let pin = &*(this as *mut SourcePin);
    if let Some((mut mt, _)) = pin.match_media_type(pmt) {
        free_mt_inner(&mut mt);
        S_OK
    } else {
        S_FALSE
    }
}

unsafe extern "system" fn pin_enum_mt(this: *mut c_void, ppenum: *mut *mut c_void) -> HRESULT {
    if ppenum.is_null() {
        return E_POINTER;
    }
    let pin = &*(this as *mut SourcePin);
    *ppenum = MediaTypeEnumerator::create(pin.core.kind, 0);
    S_OK
}

unsafe extern "system" fn pin_query_internal(_this: *mut c_void, _appin: *mut *mut c_void, _npin: *mut u32) -> HRESULT {
    E_NOTIMPL
}
unsafe extern "system" fn pin_noop_ok(_this: *mut c_void) -> HRESULT {
    S_OK
}
unsafe extern "system" fn pin_new_segment(_this: *mut c_void, _s: i64, _e: i64, _r: f64) -> HRESULT {
    S_OK
}

// IAMStreamConfig
unsafe extern "system" fn cfg_set_format(this: *mut c_void, pmt: *const AM_MEDIA_TYPE) -> HRESULT {
    if pmt.is_null() {
        return E_POINTER;
    }
    let pin = &*SourcePin::from_cfg(this);
    let Some((new_mt, cap_opt)) = pin.match_media_type(pmt) else {
        return VFW_E_TYPE_NOT_ACCEPTED;
    };
    if let Some(cap) = cap_opt {
        *pin.core.selected_cap.lock().unwrap() = cap;
    }
    let mut c = pin.core.conn.lock().unwrap();
    free_mt_inner(&mut c.media_type);
    c.media_type = new_mt;
    S_OK
}

unsafe extern "system" fn cfg_get_format(this: *mut c_void, ppmt: *mut *mut AM_MEDIA_TYPE) -> HRESULT {
    if ppmt.is_null() {
        return E_POINTER;
    }
    let pin = &*SourcePin::from_cfg(this);
    let c = pin.core.conn.lock().unwrap();
    let p = alloc_cloned_mt(&c.media_type);
    if p.is_null() {
        E_OUTOFMEMORY
    } else {
        *ppmt = p;
        S_OK
    }
}

unsafe extern "system" fn cfg_get_num_caps(this: *mut c_void, picount: *mut i32, pisize: *mut i32) -> HRESULT {
    if picount.is_null() || pisize.is_null() {
        return E_POINTER;
    }
    let pin = &*SourcePin::from_cfg(this);
    match pin.core.kind {
        SourceKind::Video => {
            *picount = VIDEO_CAPS.len() as i32;
            *pisize = std::mem::size_of::<VIDEO_STREAM_CONFIG_CAPS>() as i32;
        }
        SourceKind::Audio => {
            *picount = 1;
            *pisize = std::mem::size_of::<AUDIO_STREAM_CONFIG_CAPS>() as i32;
        }
    }
    S_OK
}

unsafe extern "system" fn cfg_get_stream_caps(
    this: *mut c_void,
    i_index: i32,
    ppmt: *mut *mut AM_MEDIA_TYPE,
    pscc: *mut u8,
) -> HRESULT {
    if ppmt.is_null() || pscc.is_null() {
        return E_POINTER;
    }
    if i_index < 0 {
        return E_INVALIDARG;
    }
    let pin = &*SourcePin::from_cfg(this);
    match pin.core.kind {
        SourceKind::Video => {
            let idx = i_index as usize;
            if idx >= VIDEO_CAPS.len() {
                return S_FALSE;
            }
            let cap = VIDEO_CAPS[idx];
            let mut mt = build_video_mt(cap);
            let out_mt = alloc_cloned_mt(&mt);
            free_mt_inner(&mut mt);
            if out_mt.is_null() {
                return E_OUTOFMEMORY;
            }
            let sz = SIZE { cx: cap.width, cy: cap.height };
            let interval = 10_000_000i64 / cap.fps.max(1);
            let scc = VIDEO_STREAM_CONFIG_CAPS {
                guid: FORMAT_VideoInfo,
                VideoStandard: 0,
                InputSize: sz,
                MinCroppingSize: sz,
                MaxCroppingSize: sz,
                CropGranularityX: 1,
                CropGranularityY: 1,
                CropAlignX: 1,
                CropAlignY: 1,
                MinOutputSize: sz,
                MaxOutputSize: sz,
                OutputGranularityX: 1,
                OutputGranularityY: 1,
                StretchTapsX: 0,
                StretchTapsY: 0,
                ShrinkTapsX: 0,
                ShrinkTapsY: 0,
                MinFrameInterval: 166_666, // 60 fps
                MaxFrameInterval: 666_666, // 15 fps
                MinBitsPerSecond: cap.width * cap.height * (cap.bits as i32) * 15,
                MaxBitsPerSecond: cap.width * cap.height * (cap.bits as i32) * 60,
            };
            let _ = interval;
            ptr::write(pscc as *mut VIDEO_STREAM_CONFIG_CAPS, scc);
            *ppmt = out_mt;
            S_OK
        }
        SourceKind::Audio => {
            if i_index != 0 {
                return S_FALSE;
            }
            let mut mt = build_audio_mt();
            let out_mt = alloc_cloned_mt(&mt);
            free_mt_inner(&mut mt);
            if out_mt.is_null() {
                return E_OUTOFMEMORY;
            }
            let scc = AUDIO_STREAM_CONFIG_CAPS {
                guid: MEDIATYPE_Audio,
                MinimumChannels: 2,
                MaximumChannels: 2,
                ChannelsGranularity: 1,
                MinimumBitsPerSample: 16,
                MaximumBitsPerSample: 16,
                BitsPerSampleGranularity: 1,
                MinimumSampleFrequency: 48_000,
                MaximumSampleFrequency: 48_000,
                SampleFrequencyGranularity: 1,
            };
            ptr::write(pscc as *mut AUDIO_STREAM_CONFIG_CAPS, scc);
            *ppmt = out_mt;
            S_OK
        }
    }
}

// IKsPropertySet
unsafe extern "system" fn ks_set(
    _this: *mut c_void,
    _set: *const GUID,
    _id: u32,
    _inst: *mut c_void,
    _cb_inst: u32,
    _data: *mut c_void,
    _cb_data: u32,
) -> HRESULT {
    E_NOTIMPL
}

unsafe extern "system" fn ks_get(
    _this: *mut c_void,
    guid_set: *const GUID,
    prop_id: u32,
    _inst: *mut c_void,
    _cb_inst: u32,
    prop_data: *mut c_void,
    cb_data: u32,
    pcb_returned: *mut u32,
) -> HRESULT {
    if guid_set.is_null() {
        return E_POINTER;
    }
    if *guid_set != AMPROPSETID_Pin || prop_id != 0 {
        return E_PROP_ID_UNSUPPORTED;
    }
    if !pcb_returned.is_null() {
        *pcb_returned = std::mem::size_of::<GUID>() as u32;
    }
    if prop_data.is_null() && !pcb_returned.is_null() {
        return S_OK;
    }
    if prop_data.is_null() {
        return E_POINTER;
    }
    if (cb_data as usize) < std::mem::size_of::<GUID>() {
        return E_INVALIDARG;
    }
    *(prop_data as *mut GUID) = PIN_CATEGORY_CAPTURE;
    S_OK
}

unsafe extern "system" fn ks_query_supported(
    _this: *mut c_void,
    guid_set: *const GUID,
    prop_id: u32,
    psupport: *mut u32,
) -> HRESULT {
    if guid_set.is_null() || psupport.is_null() {
        return E_POINTER;
    }
    if *guid_set == AMPROPSETID_Pin && prop_id == 0 {
        *psupport = KSPROPERTY_SUPPORT_GET;
        S_OK
    } else {
        E_PROP_ID_UNSUPPORTED
    }
}

// ============================================================================
// IEnumPins & IEnumMediaTypes
// ============================================================================

#[repr(C)]
struct IEnumPinsVtbl {
    base: IUnknownVtbl,
    Next: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void, *mut u32) -> HRESULT,
    Skip: unsafe extern "system" fn(*mut c_void, u32) -> HRESULT,
    Reset: unsafe extern "system" fn(*mut c_void) -> HRESULT,
    Clone: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT,
}

#[repr(C)]
struct PinEnumerator {
    vtbl: *const IEnumPinsVtbl,
    ref_count: AtomicU32,
    pin: *mut c_void,
    index: AtomicU32,
}

impl PinEnumerator {
    unsafe fn create(pin: *mut c_void, index: u32) -> *mut c_void {
        pin_add_ref(pin);
        Box::into_raw(Box::new(Self {
            vtbl: &ENUM_PINS_VTBL,
            ref_count: AtomicU32::new(1),
            pin,
            index: AtomicU32::new(index),
        })) as *mut c_void
    }
}

static ENUM_PINS_VTBL: IEnumPinsVtbl = IEnumPinsVtbl {
    base: IUnknownVtbl {
        QueryInterface: ep_qi,
        AddRef: ep_add_ref,
        Release: ep_release,
    },
    Next: ep_next,
    Skip: ep_skip,
    Reset: ep_reset,
    Clone: ep_clone,
};

unsafe extern "system" fn ep_qi(this: *mut c_void, riid: *const GUID, ppv: *mut *mut c_void) -> HRESULT {
    if ppv.is_null() || riid.is_null() {
        return E_POINTER;
    }
    if *riid == IID_IUnknown || *riid == IID_IEnumPins {
        *ppv = this;
        ep_add_ref(this);
        S_OK
    } else {
        *ppv = ptr::null_mut();
        E_NOINTERFACE
    }
}
unsafe extern "system" fn ep_add_ref(this: *mut c_void) -> u32 {
    (&*(this as *mut PinEnumerator)).ref_count.fetch_add(1, Ordering::Relaxed) + 1
}
unsafe extern "system" fn ep_release(this: *mut c_void) -> u32 {
    let e = this as *mut PinEnumerator;
    let prev = (*e).ref_count.fetch_sub(1, Ordering::AcqRel);
    if prev == 1 {
        pin_release((*e).pin);
        drop(Box::from_raw(e));
        0
    } else {
        prev - 1
    }
}
unsafe extern "system" fn ep_next(this: *mut c_void, c_pins: u32, pp_pins: *mut *mut c_void, pc_fetched: *mut u32) -> HRESULT {
    if pp_pins.is_null() || (c_pins > 1 && pc_fetched.is_null()) {
        return E_POINTER;
    }
    let e = &*(this as *mut PinEnumerator);
    let mut fetched = 0u32;
    if c_pins > 0 && e.index.load(Ordering::Acquire) == 0 {
        pin_add_ref(e.pin);
        *pp_pins = e.pin;
        e.index.store(1, Ordering::Release);
        fetched = 1;
    }
    if !pc_fetched.is_null() {
        *pc_fetched = fetched;
    }
    if fetched == c_pins { S_OK } else { S_FALSE }
}
unsafe extern "system" fn ep_skip(this: *mut c_void, c_pins: u32) -> HRESULT {
    let e = &*(this as *mut PinEnumerator);
    let next = e.index.fetch_add(c_pins, Ordering::AcqRel) + c_pins;
    if next <= 1 { S_OK } else { S_FALSE }
}
unsafe extern "system" fn ep_reset(this: *mut c_void) -> HRESULT {
    (&*(this as *mut PinEnumerator)).index.store(0, Ordering::Release);
    S_OK
}
unsafe extern "system" fn ep_clone(this: *mut c_void, ppenum: *mut *mut c_void) -> HRESULT {
    if ppenum.is_null() {
        return E_POINTER;
    }
    let e = &*(this as *mut PinEnumerator);
    *ppenum = PinEnumerator::create(e.pin, e.index.load(Ordering::Acquire));
    S_OK
}

#[repr(C)]
struct IEnumMediaTypesVtbl {
    base: IUnknownVtbl,
    Next: unsafe extern "system" fn(*mut c_void, u32, *mut *mut AM_MEDIA_TYPE, *mut u32) -> HRESULT,
    Skip: unsafe extern "system" fn(*mut c_void, u32) -> HRESULT,
    Reset: unsafe extern "system" fn(*mut c_void) -> HRESULT,
    Clone: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT,
}

#[repr(C)]
struct MediaTypeEnumerator {
    vtbl: *const IEnumMediaTypesVtbl,
    ref_count: AtomicU32,
    kind: SourceKind,
    index: AtomicU32,
}

impl MediaTypeEnumerator {
    unsafe fn create(kind: SourceKind, index: u32) -> *mut c_void {
        Box::into_raw(Box::new(Self {
            vtbl: &ENUM_MT_VTBL,
            ref_count: AtomicU32::new(1),
            kind,
            index: AtomicU32::new(index),
        })) as *mut c_void
    }
}

static ENUM_MT_VTBL: IEnumMediaTypesVtbl = IEnumMediaTypesVtbl {
    base: IUnknownVtbl {
        QueryInterface: emt_qi,
        AddRef: emt_add_ref,
        Release: emt_release,
    },
    Next: emt_next,
    Skip: emt_skip,
    Reset: emt_reset,
    Clone: emt_clone,
};

unsafe extern "system" fn emt_qi(this: *mut c_void, riid: *const GUID, ppv: *mut *mut c_void) -> HRESULT {
    if ppv.is_null() || riid.is_null() {
        return E_POINTER;
    }
    if *riid == IID_IUnknown || *riid == IID_IEnumMediaTypes {
        *ppv = this;
        emt_add_ref(this);
        S_OK
    } else {
        *ppv = ptr::null_mut();
        E_NOINTERFACE
    }
}
unsafe extern "system" fn emt_add_ref(this: *mut c_void) -> u32 {
    (&*(this as *mut MediaTypeEnumerator)).ref_count.fetch_add(1, Ordering::Relaxed) + 1
}
unsafe extern "system" fn emt_release(this: *mut c_void) -> u32 {
    let e = this as *mut MediaTypeEnumerator;
    let prev = (*e).ref_count.fetch_sub(1, Ordering::AcqRel);
    if prev == 1 {
        drop(Box::from_raw(e));
        0
    } else {
        prev - 1
    }
}
unsafe extern "system" fn emt_next(
    this: *mut c_void,
    c_mt: u32,
    pp_mt: *mut *mut AM_MEDIA_TYPE,
    pc_fetched: *mut u32,
) -> HRESULT {
    if pp_mt.is_null() || (c_mt > 1 && pc_fetched.is_null()) {
        return E_POINTER;
    }
    let e = &*(this as *mut MediaTypeEnumerator);
    let total = match e.kind {
        SourceKind::Video => VIDEO_CAPS.len() as u32,
        SourceKind::Audio => 1,
    };
    let mut fetched = 0u32;
    let mut idx = e.index.load(Ordering::Acquire);
    while fetched < c_mt && idx < total {
        let mut tmp = match e.kind {
            SourceKind::Video => build_video_mt(VIDEO_CAPS[idx as usize]),
            SourceKind::Audio => build_audio_mt(),
        };
        let p = alloc_cloned_mt(&tmp);
        free_mt_inner(&mut tmp);
        if p.is_null() {
            return E_OUTOFMEMORY;
        }
        *pp_mt.add(fetched as usize) = p;
        fetched += 1;
        idx += 1;
    }
    e.index.store(idx, Ordering::Release);
    if !pc_fetched.is_null() {
        *pc_fetched = fetched;
    }
    if fetched == c_mt { S_OK } else { S_FALSE }
}
unsafe extern "system" fn emt_skip(this: *mut c_void, c_mt: u32) -> HRESULT {
    let e = &*(this as *mut MediaTypeEnumerator);
    let total = match e.kind {
        SourceKind::Video => VIDEO_CAPS.len() as u32,
        SourceKind::Audio => 1,
    };
    let next = e.index.fetch_add(c_mt, Ordering::AcqRel) + c_mt;
    if next <= total { S_OK } else { S_FALSE }
}
unsafe extern "system" fn emt_reset(this: *mut c_void) -> HRESULT {
    (&*(this as *mut MediaTypeEnumerator)).index.store(0, Ordering::Release);
    S_OK
}
unsafe extern "system" fn emt_clone(this: *mut c_void, ppenum: *mut *mut c_void) -> HRESULT {
    if ppenum.is_null() {
        return E_POINTER;
    }
    let e = &*(this as *mut MediaTypeEnumerator);
    *ppenum = MediaTypeEnumerator::create(e.kind, e.index.load(Ordering::Acquire));
    S_OK
}

// ============================================================================
// IClassFactory & DLL Exports
// ============================================================================

#[repr(C)]
struct IClassFactoryVtbl {
    base: IUnknownVtbl,
    CreateInstance: unsafe extern "system" fn(*mut c_void, *mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    LockServer: unsafe extern "system" fn(*mut c_void, i32) -> HRESULT,
}

#[repr(C)]
struct ClassFactory {
    vtbl: *const IClassFactoryVtbl,
    ref_count: AtomicU32,
    kind: SourceKind,
}

static CF_VTBL: IClassFactoryVtbl = IClassFactoryVtbl {
    base: IUnknownVtbl {
        QueryInterface: cf_qi,
        AddRef: cf_add_ref,
        Release: cf_release,
    },
    CreateInstance: cf_create_instance,
    LockServer: cf_lock_server,
};

unsafe extern "system" fn cf_qi(this: *mut c_void, riid: *const GUID, ppv: *mut *mut c_void) -> HRESULT {
    if ppv.is_null() || riid.is_null() {
        return E_POINTER;
    }
    if *riid == IID_IUnknown || *riid == IID_IClassFactory {
        *ppv = this;
        cf_add_ref(this);
        S_OK
    } else {
        *ppv = ptr::null_mut();
        E_NOINTERFACE
    }
}
unsafe extern "system" fn cf_add_ref(this: *mut c_void) -> u32 {
    (&*(this as *mut ClassFactory)).ref_count.fetch_add(1, Ordering::Relaxed) + 1
}
unsafe extern "system" fn cf_release(this: *mut c_void) -> u32 {
    let cf = this as *mut ClassFactory;
    let prev = (*cf).ref_count.fetch_sub(1, Ordering::AcqRel);
    if prev == 1 {
        drop(Box::from_raw(cf));
        0
    } else {
        prev - 1
    }
}
unsafe extern "system" fn cf_create_instance(
    this: *mut c_void,
    punk_outer: *mut c_void,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if ppv.is_null() || riid.is_null() {
        return E_POINTER;
    }
    *ppv = ptr::null_mut();
    if !punk_outer.is_null() {
        return CLASS_E_NOAGGREGATION;
    }
    let cf = &*(this as *mut ClassFactory);
    let filter = SourceFilter::create(cf.kind);
    let hr = filter_qi(filter, riid, ppv);
    filter_release(filter);
    hr
}
unsafe extern "system" fn cf_lock_server(_this: *mut c_void, flock: i32) -> HRESULT {
    if flock != 0 {
        DLL_LOCKS.fetch_add(1, Ordering::Relaxed);
    } else {
        DLL_LOCKS.fetch_sub(1, Ordering::Relaxed);
    }
    S_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllGetClassObject(
    rclsid: *const GUID,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    let _ = VFW_E_NOT_FOUND;
    if rclsid.is_null() || riid.is_null() || ppv.is_null() {
        return E_POINTER;
    }
    *ppv = ptr::null_mut();
    let kind = if *rclsid == CLSID_SCREENX_VCAM {
        SourceKind::Video
    } else if *rclsid == CLSID_SCREENX_VAUDIO {
        SourceKind::Audio
    } else {
        return CLASS_E_CLASSNOTAVAILABLE;
    };
    let cf = Box::into_raw(Box::new(ClassFactory {
        vtbl: &CF_VTBL,
        ref_count: AtomicU32::new(1),
        kind,
    })) as *mut c_void;
    let hr = cf_qi(cf, riid, ppv);
    cf_release(cf);
    hr
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllCanUnloadNow() -> HRESULT {
    if DLL_LOCKS.load(Ordering::Relaxed) == 0 {
        S_OK
    } else {
        S_FALSE
    }
}

