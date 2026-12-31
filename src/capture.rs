//! Visual channel: on-demand single-frame capture, memory only, no disk writes.
//! GDI is the default backend; DXGI desktop duplication is created lazily only when GDI fails
//! or yields an all-black frame, and its GPU objects are released as soon as the grab returns.

#![allow(dead_code)] // parts are consumed by T-007 / T-008

use std::ffi::c_void;
use std::time::Instant;

use windows::core::Interface;
use windows::Win32::Foundation::{HMODULE, HWND};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_ROTATION, DXGI_MODE_ROTATION_IDENTITY,
    DXGI_MODE_ROTATION_ROTATE180, DXGI_MODE_ROTATION_ROTATE270, DXGI_MODE_ROTATION_ROTATE90,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput1, IDXGIResource,
    DXGI_OUTDUPL_FRAME_INFO,
};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, GetMonitorInfoW,
    MonitorFromWindow, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CAPTUREBLT,
    DIB_RGB_COLORS, HGDIOBJ, HMONITOR, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    MONITOR_DEFAULTTOPRIMARY, SRCCOPY,
};
use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScreenArea {
    pub left: i32,
    pub top: i32,
    pub width: i32,
    pub height: i32,
}

impl ScreenArea {
    pub fn right(&self) -> i32 {
        self.left + self.width
    }
    pub fn bottom(&self) -> i32 {
        self.top + self.height
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackendKind {
    Gdi,
    Dxgi,
    Fake,
}

impl BackendKind {
    pub fn name(self) -> &'static str {
        match self {
            BackendKind::Gdi => "gdi",
            BackendKind::Dxgi => "dxgi",
            BackendKind::Fake => "fake",
        }
    }
}

/// A single frame kept only in memory. Top-down BGRA rows, screen coordinates via origin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub origin_x: i32,
    pub origin_y: i32,
    pub bgra: Vec<u8>,
    pub hwnd: isize,
    pub backend: BackendKind,
    pub capture_us: u64,
}

impl Frame {
    pub fn new(width: u32, height: u32, origin_x: i32, origin_y: i32, bgra: Vec<u8>, hwnd: isize, backend: BackendKind) -> Self {
        Self {
            width,
            height,
            origin_x,
            origin_y,
            bgra,
            hwnd,
            backend,
            capture_us: 0,
        }
    }

    /// All pixels have RGB zero. Used to decide whether DXGI fallback is worth trying.
    pub fn is_black(&self) -> bool {
        self.bgra
            .chunks_exact(4)
            .all(|p| p[0] == 0 && p[1] == 0 && p[2] == 0)
    }

    pub fn pixel(&self, x: i32, y: i32) -> Option<[u8; 4]> {
        if x < 0 || y < 0 || x as u32 >= self.width || y as u32 >= self.height {
            return None;
        }
        let idx = ((y as usize) * (self.width as usize) + (x as usize)) * 4;
        self.bgra.get(idx..idx + 4).map(|p| [p[0], p[1], p[2], p[3]])
    }

    /// Maps a screen-coordinate rect into clipped frame-local pixels: (x, y, w, h).
    pub fn local_rect(&self, screen_rect: [i32; 4]) -> Option<[u32; 4]> {
        let [l, t, r, b] = screen_rect;
        if r <= l || b <= t {
            return None;
        }
        let lx = (l - self.origin_x).clamp(0, self.width as i32);
        let ly = (t - self.origin_y).clamp(0, self.height as i32);
        let rx = (r - self.origin_x).clamp(0, self.width as i32);
        let ry = (b - self.origin_y).clamp(0, self.height as i32);
        if rx <= lx || ry <= ly {
            return None;
        }
        Some([lx as u32, ly as u32, (rx - lx) as u32, (ry - ly) as u32])
    }

    pub fn bytes(&self) -> usize {
        self.bgra.len()
    }
}

pub fn monitor_area_for(hwnd: isize) -> ScreenArea {
    unsafe {
        let h = if hwnd == 0 {
            HWND::default()
        } else {
            HWND(hwnd as *mut c_void)
        };
        let hm: HMONITOR = MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST);
        let hm = if hm.0.is_null() {
            MonitorFromWindow(HWND::default(), MONITOR_DEFAULTTOPRIMARY)
        } else {
            hm
        };
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(hm, &mut mi).as_bool() {
            let r = mi.rcMonitor;
            let area = ScreenArea {
                left: r.left,
                top: r.top,
                width: r.right - r.left,
                height: r.bottom - r.top,
            };
            if area.width > 0 && area.height > 0 {
                return area;
            }
        }
        let w = GetSystemMetrics(SM_CXSCREEN);
        let h = GetSystemMetrics(SM_CYSCREEN);
        ScreenArea {
            left: 0,
            top: 0,
            width: if w > 0 { w } else { 1920 },
            height: if h > 0 { h } else { 1080 },
        }
    }
}

/// A capture backend: GDI or DXGI. Kept behind a trait so fallback logic can be unit tested.
pub trait CaptureBackend: Send {
    fn kind(&self) -> BackendKind;
    fn grab(&mut self, hwnd: isize, area: ScreenArea) -> Result<Frame, String>;
}

pub struct GdiBackend;

impl GdiBackend {
    fn grab_inner(&mut self, hwnd: isize, area: ScreenArea) -> Result<Frame, String> {
        let t = Instant::now();
        if area.width <= 0 || area.height <= 0 {
            return Err("bad_area".to_string());
        }
        unsafe {
            let screen = GetDC(None);
            if screen.0.is_null() {
                return Err("get_dc_failed".to_string());
            }
            let mem = CreateCompatibleDC(Some(screen));
            if mem.0.is_null() {
                let _ = ReleaseDC(None, screen);
                return Err("create_mem_dc_failed".to_string());
            }
            let head = BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: area.width,
                biHeight: -area.height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            };
            let bmi = BITMAPINFO {
                bmiHeader: head,
                ..Default::default()
            };
            let mut bits: *mut c_void = std::ptr::null_mut();
            let bmp = match CreateDIBSection(Some(mem), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
                Ok(b) => b,
                Err(e) => {
                    let _ = DeleteDC(mem);
                    let _ = ReleaseDC(None, screen);
                    return Err(format!("dib_failed 0x{:08X}", e.code().0 as u32));
                }
            };
            let old = SelectObject(mem, HGDIOBJ(bmp.0));
            let blt = BitBlt(
                mem,
                0,
                0,
                area.width,
                area.height,
                Some(screen),
                area.left,
                area.top,
                SRCCOPY | CAPTUREBLT,
            );
            let outcome = if blt.is_ok() && !bits.is_null() {
                let len = (area.width as usize) * (area.height as usize) * 4;
                Ok(std::slice::from_raw_parts(bits as *const u8, len).to_vec())
            } else {
                Err(format!(
                    "bitblt 0x{:08X}",
                    blt.as_ref().err().map(|e| e.code().0 as u32).unwrap_or(0)
                ))
            };
            // Always release every GDI object, in reverse order of acquisition.
            if !old.0.is_null() {
                SelectObject(mem, old);
            }
            let _ = DeleteObject(HGDIOBJ(bmp.0));
            let _ = DeleteDC(mem);
            let _ = ReleaseDC(None, screen);
            let bgra = outcome?;
            Ok(Frame {
                width: area.width as u32,
                height: area.height as u32,
                origin_x: area.left,
                origin_y: area.top,
                bgra,
                hwnd,
                backend: BackendKind::Gdi,
                capture_us: t.elapsed().as_micros() as u64,
            })
        }
    }
}

impl CaptureBackend for GdiBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Gdi
    }

    fn grab(&mut self, hwnd: isize, area: ScreenArea) -> Result<Frame, String> {
        self.grab_inner(hwnd, area)
    }
}

/// DXGI desktop duplication, used lazily as fallback. Everything is created inside `grab` and
/// dropped before it returns, so no GPU device stays resident while idle.
pub struct DxgiBackend;

pub(crate) fn rotate_upright(raw: Vec<u8>, w: u32, h: u32, rotation: DXGI_MODE_ROTATION) -> (Vec<u8>, u32, u32) {
    if rotation == DXGI_MODE_ROTATION_IDENTITY
        || (rotation != DXGI_MODE_ROTATION_ROTATE90
            && rotation != DXGI_MODE_ROTATION_ROTATE180
            && rotation != DXGI_MODE_ROTATION_ROTATE270)
    {
        return (raw, w, h);
    }
    let (sw, sh) = (w as usize, h as usize);
    let (dw, dh) = if rotation == DXGI_MODE_ROTATION_ROTATE180 {
        (sw, sh)
    } else {
        (sh, sw)
    };
    let mut out = vec![0u8; raw.len()];
    for y in 0..dh {
        for x in 0..dw {
            let (sx, sy) = match rotation {
                DXGI_MODE_ROTATION_ROTATE90 => (y, sh - 1 - x),
                DXGI_MODE_ROTATION_ROTATE180 => (sw - 1 - x, sh - 1 - y),
                DXGI_MODE_ROTATION_ROTATE270 => (sw - 1 - y, x),
                _ => (x, y),
            };
            let si = (sy * sw + sx) * 4;
            let di = (y * dw + x) * 4;
            out[di..di + 4].copy_from_slice(&raw[si..si + 4]);
        }
    }
    (out, dw as u32, dh as u32)
}

impl DxgiBackend {
    fn grab_inner(&mut self, hwnd: isize, area: ScreenArea) -> Result<Frame, String> {
        let t = Instant::now();
        unsafe {
            let factory: IDXGIFactory1 =
                CreateDXGIFactory1().map_err(|e| format!("dxgi_factory 0x{:08X}", e.code().0 as u32))?;
            let mut hit: Option<(IDXGIAdapter1, IDXGIOutput1)> = None;
            'find: for ai in 0.. {
                let Ok(adapter) = factory.EnumAdapters1(ai) else {
                    break;
                };
                for oi in 0.. {
                    let Ok(output) = adapter.EnumOutputs(oi) else {
                        break;
                    };
                    let Ok(desc) = output.GetDesc() else {
                        continue;
                    };
                    let r = desc.DesktopCoordinates;
                    if r.left == area.left
                        && r.top == area.top
                        && (r.right - r.left) == area.width
                        && (r.bottom - r.top) == area.height
                    {
                        let out1: IDXGIOutput1 = output
                            .cast()
                            .map_err(|e| format!("dxgi_cast 0x{:08X}", e.code().0 as u32))?;
                        hit = Some((adapter.clone(), out1));
                        break 'find;
                    }
                }
            }
            let (adapter, output) = hit.ok_or_else(|| "dxgi_output_not_found".to_string())?;
            let adapter0: windows::Win32::Graphics::Dxgi::IDXGIAdapter = adapter
                .cast()
                .map_err(|e| format!("dxgi_adapter_cast 0x{:08X}", e.code().0 as u32))?;
            let mut dev: Option<ID3D11Device> = None;
            let mut ctx: Option<ID3D11DeviceContext> = None;
            D3D11CreateDevice(
                Some(&adapter0),
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut dev),
                None,
                Some(&mut ctx),
            )
            .map_err(|e| format!("d3d11_device 0x{:08X}", e.code().0 as u32))?;
            let dev = dev.ok_or_else(|| "no_d3d_device".to_string())?;
            let ctx = ctx.ok_or_else(|| "no_d3d_context".to_string())?;
            let dup = output
                .DuplicateOutput(&dev)
                .map_err(|e| format!("dxgi_duplicate 0x{:08X}", e.code().0 as u32))?;

            // Wait for a frame that actually carries desktop content. A pointer-only update
            // (LastPresentTime == 0) leaves the texture black on a static desktop, so it is
            // discarded and we keep trying briefly before giving up.
            let mut res: Option<IDXGIResource> = None;
            let mut got_frame = false;
            let mut saw_pointer_only = false;
            let mut last_err = String::new();
            for _ in 0..6 {
                res = None;
                let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
                match dup.AcquireNextFrame(50, &mut info, &mut res) {
                    Ok(()) => {
                        if info.LastPresentTime != 0 || info.AccumulatedFrames > 0 {
                            got_frame = true;
                            break;
                        }
                        saw_pointer_only = true;
                        res = None;
                        let _ = dup.ReleaseFrame();
                    }
                    Err(e) => {
                        last_err = format!("dxgi_acquire 0x{:08X}", e.code().0 as u32);
                        if e.code().0 != windows::Win32::Graphics::Dxgi::DXGI_ERROR_WAIT_TIMEOUT.0 {
                            break;
                        }
                    }
                }
            }
            if !got_frame {
                return Err(if saw_pointer_only {
                    "dxgi_no_present_frame".to_string()
                } else if last_err.is_empty() {
                    "dxgi_acquire_timeout".to_string()
                } else {
                    last_err
                });
            }
            let outcome = (|| -> Result<Frame, String> {
                let res = res.ok_or_else(|| "dxgi_no_resource".to_string())?;
                let tex: ID3D11Texture2D = res
                    .cast()
                    .map_err(|e| format!("dxgi_tex_cast 0x{:08X}", e.code().0 as u32))?;
                let mut td = D3D11_TEXTURE2D_DESC::default();
                tex.GetDesc(&mut td);
                let sdesc = D3D11_TEXTURE2D_DESC {
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    MipLevels: 1,
                    ArraySize: 1,
                    ..td
                };
                let mut staging: Option<ID3D11Texture2D> = None;
                dev.CreateTexture2D(&sdesc, None, Some(&mut staging))
                    .map_err(|e| format!("d3d11_staging 0x{:08X}", e.code().0 as u32))?;
                let staging = staging.ok_or_else(|| "no_staging_texture".to_string())?;
                ctx.CopyResource(&staging, &tex);
                let mut map = windows::Win32::Graphics::Direct3D11::D3D11_MAPPED_SUBRESOURCE::default();
                ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut map))
                    .map_err(|e| format!("d3d11_map 0x{:08X}", e.code().0 as u32))?;
                let w = td.Width;
                let h = td.Height;
                let row = w as usize * 4;
                let mut raw = vec![0u8; row * h as usize];
                for y in 0..h as usize {
                    let src = (map.pData as *const u8).add(y * map.RowPitch as usize);
                    std::ptr::copy_nonoverlapping(src, raw[y * row..].as_mut_ptr(), row);
                }
                ctx.Unmap(&staging, 0);
                let rot = dup.GetDesc().Rotation;
                let (bgra, uw, uh) = rotate_upright(raw, w, h, rot);
                Ok(Frame {
                    width: uw,
                    height: uh,
                    origin_x: area.left,
                    origin_y: area.top,
                    bgra,
                    hwnd,
                    backend: BackendKind::Dxgi,
                    capture_us: t.elapsed().as_micros() as u64,
                })
            })();
            let _ = dup.ReleaseFrame();
            outcome
        }
    }
}

impl CaptureBackend for DxgiBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Dxgi
    }

    fn grab(&mut self, hwnd: isize, area: ScreenArea) -> Result<Frame, String> {
        self.grab_inner(hwnd, area)
    }
}

pub trait FrameSource: Send {
    fn capture(&mut self, hwnd: isize) -> Result<Frame, String>;
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CaptureStats {
    pub gdi_calls: u64,
    pub dxgi_calls: u64,
    pub dxgi_fallbacks: u64,
}

/// Orchestrates GDI (default) and lazily-invoked DXGI fallback.
pub struct Capturer {
    gdi: Box<dyn CaptureBackend>,
    dxgi: Option<Box<dyn CaptureBackend>>,
    pub stats: CaptureStats,
}

impl Capturer {
    pub fn new() -> Self {
        Self {
            gdi: Box::new(GdiBackend),
            dxgi: Some(Box::new(DxgiBackend)),
            stats: CaptureStats::default(),
        }
    }

    pub fn with_backends(gdi: Box<dyn CaptureBackend>, dxgi: Option<Box<dyn CaptureBackend>>) -> Self {
        Self {
            gdi,
            dxgi,
            stats: CaptureStats::default(),
        }
    }

    pub fn capture_with_area(&mut self, hwnd: isize, area: ScreenArea) -> Result<Frame, String> {
        let gdi_result = self.gdi.grab(hwnd, area);
        match gdi_result {
            Ok(gdi_frame) => {
                self.stats.gdi_calls += 1;
                if !gdi_frame.is_black() {
                    return Ok(gdi_frame);
                }
                if let Some(dxgi) = self.dxgi.as_mut() {
                    self.stats.dxgi_fallbacks += 1;
                    if let Ok(dx_frame) = dxgi.grab(hwnd, area) {
                        self.stats.dxgi_calls += 1;
                        if !dx_frame.is_black() {
                            return Ok(dx_frame);
                        }
                    }
                }
                Ok(gdi_frame)
            }
            Err(gdi_err) => {
                if let Some(dxgi) = self.dxgi.as_mut() {
                    self.stats.dxgi_fallbacks += 1;
                    if let Ok(dx_frame) = dxgi.grab(hwnd, area) {
                        self.stats.dxgi_calls += 1;
                        return Ok(dx_frame);
                    }
                }
                Err(gdi_err)
            }
        }
    }
}

impl Default for Capturer {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameSource for Capturer {
    fn capture(&mut self, hwnd: isize) -> Result<Frame, String> {
        let area = monitor_area_for(hwnd);
        self.capture_with_area(hwnd, area)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Threading::{GetCurrentProcess, GetGuiResources, GR_GDIOBJECTS};

    fn frame(w: u32, h: u32, pixel: [u8; 4], hwnd: isize, backend: BackendKind) -> Frame {
        let mut f = Frame::new(w, h, 0, 0, vec![0u8; (w * h * 4) as usize], hwnd, backend);
        for p in f.bgra.chunks_exact_mut(4) {
            p.copy_from_slice(&pixel);
        }
        f
    }

    struct MockBackend {
        kind: BackendKind,
        result: Result<Frame, String>,
        calls: usize,
    }

    impl CaptureBackend for MockBackend {
        fn kind(&self) -> BackendKind {
            self.kind
        }
        fn grab(&mut self, _hwnd: isize, _area: ScreenArea) -> Result<Frame, String> {
            self.calls += 1;
            self.result.clone()
        }
    }

    #[test]
    fn black_detection_and_pixel_mapping() {
        let black = frame(2, 2, [0, 0, 0, 255], 7, BackendKind::Fake);
        assert!(black.is_black());
        let colored = frame(2, 2, [1, 2, 3, 255], 7, BackendKind::Fake);
        assert!(!colored.is_black());
        // frame origin at (100, 50), 2x2 pixels
        let mut f = Frame::new(2, 2, 100, 50, vec![0u8; 16], 7, BackendKind::Fake);
        f.bgra[0..4].copy_from_slice(&[9, 8, 7, 255]);
        assert_eq!(f.pixel(0, 0), Some([9, 8, 7, 255]));
        assert_eq!(f.pixel(2, 0), None);
        // screen rect [101, 50, 105, 55] -> local x=1,y=0, clipped to 1x2
        assert_eq!(f.local_rect([101, 50, 105, 55]), Some([1, 0, 1, 2]));
        // completely outside
        assert_eq!(f.local_rect([0, 0, 10, 10]), None);
        assert_eq!(f.local_rect([10, 10, 5, 5]), None);
    }

    #[test]
    fn dxgi_only_starts_when_needed() {
        let good = frame(4, 4, [10, 20, 30, 255], 11, BackendKind::Gdi);
        let mut c = Capturer::with_backends(
            Box::new(MockBackend {
                kind: BackendKind::Gdi,
                result: Ok(good.clone()),
                calls: 0,
            }),
            Some(Box::new(MockBackend {
                kind: BackendKind::Dxgi,
                result: Ok(frame(4, 4, [1, 1, 1, 255], 11, BackendKind::Dxgi)),
                calls: 0,
            })),
        );
        let area = ScreenArea { left: 0, top: 0, width: 4, height: 4 };
        let f = c.capture_with_area(11, area).unwrap();
        assert_eq!(f.backend, BackendKind::Gdi);
        assert_eq!(c.stats.gdi_calls, 1);
        assert_eq!(c.stats.dxgi_calls, 0, "dxgi must stay off when GDI frame is fine");
        assert_eq!(c.stats.dxgi_fallbacks, 0);

        // GDI all black -> DXGI starts once and its frame is used
        let black = frame(4, 4, [0, 0, 0, 255], 11, BackendKind::Gdi);
        let dx = frame(4, 4, [5, 5, 5, 255], 11, BackendKind::Dxgi);
        let mut c2 = Capturer::with_backends(
            Box::new(MockBackend {
                kind: BackendKind::Gdi,
                result: Ok(black.clone()),
                calls: 0,
            }),
            Some(Box::new(MockBackend {
                kind: BackendKind::Dxgi,
                result: Ok(dx.clone()),
                calls: 0,
            })),
        );
        let f2 = c2.capture_with_area(11, area).unwrap();
        assert_eq!(f2.backend, BackendKind::Dxgi);
        assert_eq!(c2.stats.dxgi_fallbacks, 1);
        assert_eq!(c2.stats.dxgi_calls, 1);

        // GDI fails -> DXGI attempted too
        let mut c3 = Capturer::with_backends(
            Box::new(MockBackend {
                kind: BackendKind::Gdi,
                result: Err("gdi_down".to_string()),
                calls: 0,
            }),
            Some(Box::new(MockBackend {
                kind: BackendKind::Dxgi,
                result: Ok(dx),
                calls: 0,
            })),
        );
        let f3 = c3.capture_with_area(11, area).unwrap();
        assert_eq!(f3.backend, BackendKind::Dxgi);
        assert_eq!(c3.stats.dxgi_calls, 1);
    }

    #[test]
    fn rotation_maps_back_to_upright() {
        // 2 wide x 3 high, each pixel distinct: index (x,y) stored as value
        let (w, h) = (2u32, 3u32);
        let mut raw = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                raw[i] = (y * w + x) as u8;
            }
        }
        // identity keeps shape
        let (o, ow, oh) = rotate_upright(raw.clone(), w, h, DXGI_MODE_ROTATION_IDENTITY);
        assert_eq!((ow, oh), (2, 3));
        assert_eq!(o[0], 0);
        // 180: first output pixel comes from last source pixel
        let (o180, ow180, oh180) = rotate_upright(raw.clone(), w, h, DXGI_MODE_ROTATION_ROTATE180);
        assert_eq!((ow180, oh180), (2, 3));
        assert_eq!(o180[0], 5);
        // 90 / 270 swap dimensions
        let (o90, ow90, oh90) = rotate_upright(raw.clone(), w, h, DXGI_MODE_ROTATION_ROTATE90);
        assert_eq!((ow90, oh90), (3, 2));
        assert_eq!(o90.len(), raw.len());
        let (_, ow270, oh270) = rotate_upright(raw, w, h, DXGI_MODE_ROTATION_ROTATE270);
        assert_eq!((ow270, oh270), (3, 2));
    }

    #[test]
    #[ignore = "manual smoke test for the lazy DXGI backend on this machine's display"]
    fn real_dxgi_backend_smoke() {
        let _desktop = crate::TEST_DESKTOP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let hwnd = 0isize;
        let area = monitor_area_for(hwnd);
        let mut dx = DxgiBackend;
        match dx.grab(hwnd, area) {
            Ok(f) => {
                println!(
                    "DXGI_OK {}x{} origin=({},{}) backend={} bytes={} black={} capture_us={}",
                    f.width, f.height, f.origin_x, f.origin_y, f.backend.name(), f.bytes(), f.is_black(), f.capture_us
                );
                assert_eq!(f.backend, BackendKind::Dxgi);
                assert_eq!(f.bgra.len(), (f.width as usize) * (f.height as usize) * 4);
            }
            Err(e) => println!("DXGI_ERR {}", e),
        }
    }

    #[test]
    fn real_gdi_capture_has_no_handle_leak_and_writes_no_files() {
        // Real on-demand GDI capture of the primary monitor. No window or desktop content is asserted,
        // only resource discipline, geometry and disk silence.
        let _desktop = crate::TEST_DESKTOP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let hwnd = 0isize;
        let area = monitor_area_for(hwnd);
        assert!(area.width > 0 && area.height > 0);

        let before_files: Vec<String> = std::fs::read_dir(".")
            .map(|rd| {
                let mut v: Vec<String> = rd
                    .flatten()
                    .map(|e| e.file_name().to_string_lossy().to_string())
                    .collect();
                v.sort();
                v
            })
            .unwrap_or_default();

        let mut gdi = GdiBackend;
        // warm-up (some drivers allocate lazy GDI objects on first call)
        let first = gdi.grab(hwnd, area).expect("gdi grab");
        assert_eq!(first.width as i32, area.width);
        assert_eq!(first.height as i32, area.height);
        assert_eq!(first.bgra.len(), (area.width as usize) * (area.height as usize) * 4);
        assert_eq!(first.backend, BackendKind::Gdi);

        let proc = unsafe { GetCurrentProcess() };
        let grab25 = |g: &mut GdiBackend| {
            for _ in 0..25 {
                let f = g.grab(hwnd, area).expect("gdi grab");
                assert_eq!(f.bytes(), first.bytes());
            }
        };
        let before = unsafe { GetGuiResources(proc, GR_GDIOBJECTS) };
        grab25(&mut gdi);
        // Windows 上先前窗口/分层窗口的 GDI 对象可能延迟归还，给系统一点时间再读基线
        std::thread::sleep(std::time::Duration::from_millis(120));
        let after = unsafe { GetGuiResources(proc, GR_GDIOBJECTS) };
        // 关键是不持续增长：再来 25 次，若还涨就是 grab 真泄漏
        grab25(&mut gdi);
        std::thread::sleep(std::time::Duration::from_millis(120));
        let after2 = unsafe { GetGuiResources(proc, GR_GDIOBJECTS) };
        assert!(
            after <= before + 8 && after2 <= after,
            "GDI objects leak: before={} after={} after2={}",
            before,
            after,
            after2
        );

        let after_files: Vec<String> = std::fs::read_dir(".")
            .map(|rd| {
                let mut v: Vec<String> = rd
                    .flatten()
                    .map(|e| e.file_name().to_string_lossy().to_string())
                    .collect();
                v.sort();
                v
            })
            .unwrap_or_default();
        assert_eq!(before_files, after_files, "capture must not write any file");
    }
}
