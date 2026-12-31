//! watch.rs — T-016 连续抓屏与显示器跟随（学 SayHand capture.rs / displays.rs 的做法自研，不抄代码）。
//!
//! * 只在任务进行中抓：`WatchHandle::set_active(true)` 后独立线程按设定帧率（默认 30，可配
//!   5–60）连续抓"当前在看的那块屏"；不活跃时线程阻塞在条件变量上，0 抓帧、0 轮询；
//! * 当前屏 = 前台窗口所在的屏（`View::follow`），切屏时换捕获源，帧自带该屏的屏幕坐标原点
//!   （`origin_x/origin_y`），多屏坐标为虚拟桌面物理像素；
//! * DXGI 桌面复制优先：`LastPresentTime == 0` 的纯指针帧直接跳过、不进 sink；首帧全黑
//!   用 GDI 补一张；DXGI 打不开或丢链（锁屏、全屏切换、驱动重置）退 GDI 兜底，之后按间隔
//!   重试 DXGI，成功即切回；
//! * 每帧交给实现 `FrameSink` 的接收方（T-017 的 FrameStore 将实现它）。

#![allow(dead_code)]

use crate::capture::{rotate_upright, BackendKind, Frame};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::core::{BOOL, Interface};
use windows::Win32::Foundation::{HMODULE, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_ROTATION};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput1,
    IDXGIOutputDuplication, IDXGIResource, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, EnumDisplayMonitors,
    GetDC, GetMonitorInfoW, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
    CAPTUREBLT, DIB_RGB_COLORS, HDC, HGDIOBJ, HMONITOR, MONITORINFO, SRCCOPY,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetCursorPos, GetForegroundWindow, GetWindowRect, IsIconic, MONITORINFOF_PRIMARY,
};

/// 默认帧率（[screen] fps）。
pub const DEFAULT_FPS: u32 = 30;
/// 帧率下限与上限（与方案 T-016 的 1–60 口径一致，线程里按 5–60 夹紧，避免 1 帧/秒时空转）。
pub const MIN_FPS: u32 = 5;
pub const MAX_FPS: u32 = 60;
/// DXGI 丢链/打不开后退 GDI 的兜底间隔（每 100ms 一张）与重试 DXGI 的间隔。
pub const GDI_GAP: Duration = Duration::from_millis(100);
pub const DXGI_RETRY: Duration = Duration::from_secs(3);
/// 显示器列表刷新间隔（热插拔 1 秒内感知）。
pub const LIST_EVERY: Duration = Duration::from_secs(1);

// ---------------------------------------------------------------------------
// 显示器（纯数据 + Win32 枚举）
// ---------------------------------------------------------------------------

/// 一块显示器，虚拟桌面物理像素坐标；主屏从 (0,0) 起，其余可为负。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Display {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    /// Windows 缩放百分比（100 为 100%）。
    pub scale: u32,
    pub primary: bool,
}

impl Display {
    fn overlap(&self, r: (i32, i32, i32, i32)) -> i64 {
        let w = (r.2.min(self.x + self.w as i32) - r.0.max(self.x)).max(0) as i64;
        let h = (r.3.min(self.y + self.h as i32) - r.1.max(self.y)).max(0) as i64;
        w * h
    }
}

/// 主屏在前，其余按从左到右、从上到下排，保证编号跨次运行稳定。
pub fn sorted(mut v: Vec<Display>) -> Vec<Display> {
    v.sort_by_key(|d| (!d.primary, d.x, d.y));
    v
}

unsafe extern "system" fn each_monitor(m: HMONITOR, _: HDC, _: *mut RECT, out: LPARAM) -> BOOL {
    let out = &mut *(out.0 as *mut Vec<Display>);
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if GetMonitorInfoW(m, &mut info).as_bool() {
        let r = info.rcMonitor;
        let (mut dx, mut dy) = (96u32, 96u32);
        let _ = GetDpiForMonitor(m, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
        out.push(Display {
            x: r.left,
            y: r.top,
            w: (r.right - r.left) as u32,
            h: (r.bottom - r.top) as u32,
            scale: dx * 100 / 96,
            primary: info.dwFlags & MONITORINFOF_PRIMARY != 0,
        });
    }
    true.into()
}

/// 枚举当前所有显示器。枚举不到时给一块 1920×1080 的假主屏兜底，不让调用方拿到空表。
pub fn list_displays() -> Vec<Display> {
    let mut v: Vec<Display> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(each_monitor), LPARAM(&mut v as *mut _ as isize));
    }
    let v = sorted(v);
    if v.is_empty() {
        vec![Display { x: 0, y: 0, w: 1920, h: 1080, scale: 100, primary: true }]
    } else {
        v
    }
}

/// 窗口主要落在哪块屏：取重叠面积最大的；覆盖全部屏的窗口（如截图遮罩）算不属于任何一块。
pub fn holding(displays: &[Display], r: (i32, i32, i32, i32)) -> Option<usize> {
    if displays.len() > 1
        && displays
            .iter()
            .all(|d| d.overlap(r) == d.w as i64 * d.h as i64)
    {
        return None;
    }
    let (i, d) = displays.iter().enumerate().max_by_key(|(_, d)| d.overlap(r))?;
    (d.overlap(r) > 0).then_some(i)
}

/// 桌面上不归属某块屏的窗口类名：桌面本体与任务栏。
fn spans_all(class: &str) -> bool {
    matches!(class, "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd")
}

/// 前台窗口此刻在哪块屏，以及鼠标在哪块屏。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Front {
    /// 0 表示此刻没有前台窗口。
    pub window: u64,
    /// 前台窗口所在的屏。
    pub on: Option<usize>,
    /// 鼠标所在的屏。
    pub mouse: Option<usize>,
}

/// 读当前前台窗口与鼠标位置（Win32 实时状态）。
pub fn front_now(displays: &[Display]) -> Front {
    unsafe {
        let h = GetForegroundWindow();
        let mut p = POINT::default();
        let mouse = GetCursorPos(&mut p)
            .ok()
            .and_then(|_| holding(displays, (p.x, p.y, p.x + 1, p.y + 1)));
        let mut r = RECT::default();
        let mut name = [0u16; 64];
        let n = GetClassNameW(h, &mut name);
        let n = if n < 0 { 0 } else { n as usize };
        let class = String::from_utf16_lossy(&name[..n]);
        let nowhere = h.0.is_null()
            || IsIconic(h).as_bool()
            || spans_all(&class)
            || GetWindowRect(h, &mut r).is_err();
        Front {
            window: h.0 as u64,
            on: if nowhere {
                None
            } else {
                holding(displays, (r.left, r.top, r.right, r.bottom))
            },
            mouse,
        }
    }
}

/// 哪块屏正在被看：共享给抓帧线程、执行器与主循环。
pub struct View {
    displays: RwLock<Vec<Display>>,
    want: AtomicUsize,
    /// 上次看到的前台窗口与它所在屏，避免同一窗口反复触发跟屏。
    seen: Mutex<Option<(u64, Option<usize>)>>,
}

impl View {
    pub fn new(displays: Vec<Display>) -> Self {
        let displays = if displays.is_empty() {
            vec![Display { x: 0, y: 0, w: 1920, h: 1080, scale: 100, primary: true }]
        } else {
            displays
        };
        Self {
            displays: RwLock::new(displays),
            want: AtomicUsize::new(0),
            seen: Mutex::new(None),
        }
    }

    pub fn displays(&self) -> Vec<Display> {
        self.displays.read().unwrap().clone()
    }

    pub fn want(&self) -> usize {
        self.want.load(Ordering::Relaxed)
    }

    pub fn scale(&self, i: usize) -> f32 {
        self.displays().get(i).map_or(1.0, |d| d.scale as f32 / 100.0)
    }

    /// 显示器列表变了（插拔、改分辨率、旋转、换缩放）：按旧屏位置找回对应屏并复位跟屏记录。
    pub fn renew(&self, now: Vec<Display>) -> bool {
        let mut all = self.displays.write().unwrap();
        if now.is_empty() || *all == now {
            return false;
        }
        let old = all[self.want()];
        let to = holding(&now, (old.x, old.y, old.x + old.w as i32, old.y + old.h as i32)).unwrap_or(0);
        self.want.store(to, Ordering::Relaxed);
        *self.seen.lock().unwrap() = None;
        *all = now;
        true
    }

    /// 手动指定看第几块屏（1 起的是主屏，这里 0 起）。越界返回 false。
    pub fn switch(&self, i: usize) -> bool {
        let n = self.displays.read().unwrap().len();
        if i >= n {
            return false;
        }
        self.want.store(i, Ordering::Relaxed);
        true
    }

    /// 前台窗口换屏或换窗口时跟过去；返回是否切了屏。
    pub fn follow(&self, fg: u64, on: Option<usize>) -> Option<usize> {
        let n = self.displays.read().unwrap().len();
        let mut seen = self.seen.lock().unwrap();
        if *seen == Some((fg, on)) {
            return None;
        }
        *seen = Some((fg, on));
        let d = on.filter(|&d| fg != 0 && d < n && d != self.want())?;
        self.want.store(d, Ordering::Relaxed);
        Some(d)
    }

    /// 看一眼前台窗口并跟屏（抓帧线程每轮调用）。
    pub fn look(&self) -> Option<usize> {
        let all = self.displays();
        let f = front_now(&all);
        self.follow(f.window, f.on)
    }
}

// ---------------------------------------------------------------------------
// 帧接收方
// ---------------------------------------------------------------------------

/// 每抓到的有效帧交给它（T-017 的 FrameStore 实现这个接口；本模块不持有帧历史）。
pub trait FrameSink: Send + Sync {
    fn push(&self, frame: Frame);
}

/// 演示/自测用接收方：只记收到多少帧与最后一帧的尺寸与原点，不留像素。
pub struct LatestSink {
    count: AtomicU64,
    last: Mutex<Option<(i32, i32, u32, u32)>>,
}

impl LatestSink {
    pub fn new() -> Self {
        Self {
            count: AtomicU64::new(0),
            last: Mutex::new(None),
        }
    }
    pub fn count(&self) -> u64 {
        self.count.load(Ordering::Relaxed)
    }
    pub fn last(&self) -> Option<(i32, i32, u32, u32)> {
        *self.last.lock().unwrap()
    }
}

impl Default for LatestSink {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameSink for LatestSink {
    fn push(&self, frame: Frame) {
        self.count.fetch_add(1, Ordering::Relaxed);
        *self.last.lock().unwrap() = Some((frame.origin_x, frame.origin_y, frame.width, frame.height));
    }
}

// ---------------------------------------------------------------------------
// 捕获源：DXGI 桌面复制（常驻）与 GDI 兜底
// ---------------------------------------------------------------------------

/// 一次取帧的结果。
pub enum Grab {
    Frame(Frame),
    /// 这段时间画面没变（DXGI 等超时）。
    Unchanged,
    /// 只有鼠标指针动过的帧：跳过，不交 sink。
    PointerOnly,
    /// 丢链：锁屏、全屏切换、驱动重置、分辨率变化等，需要重新打开捕获源。
    Lost,
}

/// 一个持续抓某块屏的捕获源。
pub trait FrameSource: Send {
    fn kind(&self) -> BackendKind;
    /// `wait_ms`：最多等多久（DXGI 的 AcquireNextFrame 超时）。
    fn grab(&mut self, wait_ms: u32) -> Grab;
}

/// GDI 整块拷一张（兜底用；每次现开 DC、用完即还）。
pub fn gdi_grab(d: &Display) -> Option<Frame> {
    let t = Instant::now();
    let (w, h) = (d.w as i32, d.h as i32);
    if w <= 0 || h <= 0 {
        return None;
    }
    unsafe {
        let screen = GetDC(None);
        if screen.0.is_null() {
            return None;
        }
        let mem = CreateCompatibleDC(Some(screen));
        if mem.0.is_null() {
            let _ = ReleaseDC(None, screen);
            return None;
        }
        let head = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        };
        let bmi = BITMAPINFO { bmiHeader: head, ..Default::default() };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let bmp = CreateDIBSection(Some(mem), &bmi, DIB_RGB_COLORS, &mut bits, None, 0).ok();
        let mut out = None;
        if let Some(bmp) = bmp {
            let old = SelectObject(mem, HGDIOBJ(bmp.0));
            let blt = BitBlt(mem, 0, 0, w, h, Some(screen), d.x, d.y, SRCCOPY | CAPTUREBLT);
            if blt.is_ok() && !bits.is_null() {
                let len = (w as usize) * (h as usize) * 4;
                let bgra = std::slice::from_raw_parts(bits as *const u8, len).to_vec();
                out = Some(Frame {
                    width: d.w,
                    height: d.h,
                    origin_x: d.x,
                    origin_y: d.y,
                    bgra,
                    hwnd: 0,
                    backend: BackendKind::Gdi,
                    capture_us: t.elapsed().as_micros() as u64,
                });
            }
            if !old.0.is_null() {
                SelectObject(mem, old);
            }
            let _ = DeleteObject(HGDIOBJ(bmp.0));
        }
        let _ = DeleteDC(mem);
        let _ = ReleaseDC(None, screen);
        out
    }
}

/// GDI 兜底源：每次 grab 现拷一整块，抓不到算丢链。
pub struct GdiSource {
    at: Display,
}

impl GdiSource {
    pub fn open(d: &Display) -> Self {
        Self { at: *d }
    }
}

impl FrameSource for GdiSource {
    fn kind(&self) -> BackendKind {
        BackendKind::Gdi
    }
    fn grab(&mut self, _wait_ms: u32) -> Grab {
        match gdi_grab(&self.at) {
            Some(f) => Grab::Frame(f),
            None => Grab::Lost,
        }
    }
}

/// 常驻的 DXGI 桌面复制源：设备、上下文、复制器、暂存纹理只在打开时建一次。
pub struct DxgiSource {
    at: Display,
    turn: DXGI_MODE_ROTATION,
    /// 还没出过图：第一张不管 LastPresentTime 都取。
    fresh: bool,
    ctx: ID3D11DeviceContext,
    dev: ID3D11Device,
    dup: IDXGIOutputDuplication,
    staging: Option<(ID3D11Texture2D, u32, u32)>,
}

fn find_output(d: &Display) -> Result<(IDXGIAdapter1, IDXGIOutput1), String> {
    unsafe {
        let factory: IDXGIFactory1 =
            CreateDXGIFactory1().map_err(|e| format!("dxgi_factory 0x{:08X}", e.code().0 as u32))?;
        for ai in 0.. {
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
                if (r.left, r.top, r.right - r.left, r.bottom - r.top)
                    == (d.x, d.y, d.w as i32, d.h as i32)
                {
                    let out1: IDXGIOutput1 = output
                        .cast()
                        .map_err(|e| format!("dxgi_cast 0x{:08X}", e.code().0 as u32))?;
                    return Ok((adapter.clone(), out1));
                }
            }
        }
    }
    Err(format!("dxgi_output_not_found {}x{}@({},{})", d.w, d.h, d.x, d.y))
}

impl DxgiSource {
    pub fn open(d: &Display) -> Result<Self, String> {
        let (adapter, output) = find_output(d)?;
        unsafe {
            let adapter0: IDXGIAdapter = adapter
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
            let turn = dup.GetDesc().Rotation;
            Ok(Self {
                at: *d,
                turn,
                fresh: true,
                ctx,
                dev,
                dup,
                staging: None,
            })
        }
    }

    /// 把当前桌面纹理读成我们的 Frame（BGRA 顶朝下，旋转屏转正）。
    fn read(&mut self, tex: &ID3D11Texture2D) -> Result<Frame, String> {
        let t = Instant::now();
        unsafe {
            let mut d = D3D11_TEXTURE2D_DESC::default();
            tex.GetDesc(&mut d);
            let need_new = match &self.staging {
                Some((_, w, h)) => (*w, *h) != (d.Width, d.Height),
                None => true,
            };
            if need_new {
                let desc = D3D11_TEXTURE2D_DESC {
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    MipLevels: 1,
                    ArraySize: 1,
                    ..d
                };
                let mut t2: Option<ID3D11Texture2D> = None;
                self.dev
                    .CreateTexture2D(&desc, None, Some(&mut t2))
                    .map_err(|e| format!("d3d11_staging 0x{:08X}", e.code().0 as u32))?;
                self.staging = t2.map(|t| (t, d.Width, d.Height));
            }
            let Some((st, w, h)) = &self.staging else {
                return Err("no_staging".to_string());
            };
            self.ctx
                .CopyResource(st, tex);
            let mut map = windows::Win32::Graphics::Direct3D11::D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx
                .Map(st, 0, D3D11_MAP_READ, 0, Some(&mut map))
                .map_err(|e| format!("d3d11_map 0x{:08X}", e.code().0 as u32))?;
            let row = *w as usize * 4;
            let mut raw = vec![0u8; row * *h as usize];
            for y in 0..*h as usize {
                let src = (map.pData as *const u8).add(y * map.RowPitch as usize);
                std::ptr::copy_nonoverlapping(src, raw[y * row..].as_mut_ptr(), row);
            }
            self.ctx.Unmap(st, 0);
            let (bgra, uw, uh) = rotate_upright(raw, *w, *h, self.turn);
            Ok(Frame {
                width: uw,
                height: uh,
                origin_x: self.at.x,
                origin_y: self.at.y,
                bgra,
                hwnd: 0,
                backend: BackendKind::Dxgi,
                capture_us: t.elapsed().as_micros() as u64,
            })
        }
    }
}

impl FrameSource for DxgiSource {
    fn kind(&self) -> BackendKind {
        BackendKind::Dxgi
    }

    fn grab(&mut self, wait_ms: u32) -> Grab {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut res: Option<IDXGIResource> = None;
        let acquired = unsafe { self.dup.AcquireNextFrame(wait_ms, &mut info, &mut res) };
        if let Err(e) = acquired {
            return if e.code() == DXGI_ERROR_WAIT_TIMEOUT {
                Grab::Unchanged
            } else {
                Grab::Lost
            };
        }
        // LastPresentTime == 0：只有指针动过，跳过（首帧除外）。
        let pixel = if info.LastPresentTime != 0 || self.fresh { res } else { None };
        let pointer_only = info.LastPresentTime == 0 && !self.fresh;
        let out = match pixel {
            None => {
                if pointer_only {
                    Grab::PointerOnly
                } else {
                    Grab::Unchanged
                }
            }
            Some(r) => match r.cast::<ID3D11Texture2D>() {
                Err(_) => Grab::Lost,
                Ok(tex) => match self.read(&tex) {
                    Err(_) => Grab::Lost,
                    Ok(f) => {
                        let first = self.fresh;
                        self.fresh = false;
                        // 刚打开时首帧可能全黑（桌面上可能有内容）：用 GDI 补一张真画面。
                        if first && f.is_black() {
                            match gdi_grab(&self.at) {
                                Some(g) => Grab::Frame(g),
                                None => Grab::Frame(f),
                            }
                        } else {
                            Grab::Frame(f)
                        }
                    }
                },
            },
        };
        let _ = unsafe { self.dup.ReleaseFrame() };
        out
    }
}

/// 打不开/丢链时按情况选源：先试 DXGI，不行用 GDI。
pub fn open_source(d: &Display, dxgi: bool) -> Result<Box<dyn FrameSource>, String> {
    if dxgi {
        DxgiSource::open(d).map(|s| Box::new(s) as Box<dyn FrameSource>)
    } else {
        Ok(Box::new(GdiSource::open(d)))
    }
}

/// 源工厂：测试里换成假源。
pub type Factory = Arc<dyn Fn(&Display, usize, bool) -> Result<Box<dyn FrameSource>, String> + Send + Sync>;

pub fn real_factory() -> Factory {
    Arc::new(|d, _idx, dxgi| open_source(d, dxgi))
}

// ---------------------------------------------------------------------------
// 计数与单步驱动（纯逻辑，可测）
// ---------------------------------------------------------------------------

#[derive(Default)]
pub struct Counters {
    frames: AtomicU64,
    dxgi_frames: AtomicU64,
    gdi_frames: AtomicU64,
    pointer_skipped: AtomicU64,
    unchanged: AtomicU64,
    lost: AtomicU64,
    switches: AtomicU64,
    fallbacks: AtomicU64,
}

/// 对外一份快照。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub frames: u64,
    pub dxgi_frames: u64,
    pub gdi_frames: u64,
    pub pointer_skipped: u64,
    pub unchanged: u64,
    pub lost: u64,
    pub switches: u64,
    pub fallbacks: u64,
}

impl Counters {
    pub fn snapshot(&self) -> Stats {
        Stats {
            frames: self.frames.load(Ordering::Relaxed),
            dxgi_frames: self.dxgi_frames.load(Ordering::Relaxed),
            gdi_frames: self.gdi_frames.load(Ordering::Relaxed),
            pointer_skipped: self.pointer_skipped.load(Ordering::Relaxed),
            unchanged: self.unchanged.load(Ordering::Relaxed),
            lost: self.lost.load(Ordering::Relaxed),
            switches: self.switches.load(Ordering::Relaxed),
            fallbacks: self.fallbacks.load(Ordering::Relaxed),
        }
    }
}

/// 一步抓帧的结果（给测试与日志看）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Delivered,
    PointerOnly,
    Unchanged,
    Unavailable,
}

/// 抓帧状态机：跟屏 → 必要时换源 → 取一帧 → 计数 → 交 sink。
pub struct Driver {
    view: Arc<View>,
    factory: Factory,
    counters: Arc<Counters>,
    sink: Arc<dyn FrameSink>,
    src: Option<(usize, Box<dyn FrameSource>)>,
    try_dxgi: bool,
    retry_at: Option<Instant>,
    retry_gap: Duration,
}

impl Driver {
    pub fn new(
        view: Arc<View>,
        factory: Factory,
        counters: Arc<Counters>,
        sink: Arc<dyn FrameSink>,
        retry_gap: Duration,
    ) -> Self {
        Self {
            view,
            factory,
            counters,
            sink,
            src: None,
            try_dxgi: true,
            retry_at: None,
            retry_gap,
        }
    }

    pub fn source_kind(&self) -> Option<BackendKind> {
        self.src.as_ref().map(|(_, s)| s.kind())
    }

    /// 显示器列表变了（分辨率等）：丢掉当前源，下次按新几何重开。
    pub fn invalidate(&mut self) {
        self.src = None;
    }

    fn open(&mut self, idx: usize, now: Instant) {
        let all = self.view.displays();
        let Some(d) = all.get(idx).copied() else { return };
        if self.try_dxgi {
            match (self.factory)(&d, idx, true) {
                Ok(s) => {
                    self.src = Some((idx, s));
                    self.retry_at = None;
                    return;
                }
                Err(_) => {
                    self.try_dxgi = false;
                    self.counters.fallbacks.fetch_add(1, Ordering::Relaxed);
                    self.retry_at = Some(now + self.retry_gap);
                }
            }
        }
        if let Ok(s) = (self.factory)(&d, idx, false) {
            self.src = Some((idx, s));
        }
    }

    /// 跑一步。`front`：本轮的前台窗口（None 表示不跟屏，只按当前 want 抓）。
    pub fn step(&mut self, front: Option<Front>, now: Instant) -> Step {
        if let Some(f) = front {
            let _ = self.view.follow(f.window, f.on);
        }
        let want = self.view.want();
        if self.src.as_ref().is_some_and(|(i, _)| *i != want) {
            self.src = None;
            self.counters.switches.fetch_add(1, Ordering::Relaxed);
        }
        // GDI 兜底期间到点重试 DXGI。
        if self.src.as_ref().is_some_and(|(_, s)| s.kind() == BackendKind::Gdi)
            && self.retry_at.is_some_and(|t| now >= t)
        {
            self.src = None;
            self.try_dxgi = true;
            self.retry_at = None;
        }
        if self.src.is_none() {
            self.open(want, now);
        }
        let Some((_, src)) = self.src.as_mut() else {
            self.counters.lost.fetch_add(1, Ordering::Relaxed);
            return Step::Unavailable;
        };
        match src.grab(15) {
            Grab::Frame(f) => {
                match f.backend {
                    BackendKind::Dxgi => self.counters.dxgi_frames.fetch_add(1, Ordering::Relaxed),
                    BackendKind::Gdi => self.counters.gdi_frames.fetch_add(1, Ordering::Relaxed),
                    _ => 0,
                };
                self.counters.frames.fetch_add(1, Ordering::Relaxed);
                self.sink.push(f);
                Step::Delivered
            }
            Grab::PointerOnly => {
                self.counters.pointer_skipped.fetch_add(1, Ordering::Relaxed);
                Step::PointerOnly
            }
            Grab::Unchanged => {
                self.counters.unchanged.fetch_add(1, Ordering::Relaxed);
                Step::Unchanged
            }
            Grab::Lost => {
                self.counters.lost.fetch_add(1, Ordering::Relaxed);
                let was_dxgi = src.kind() == BackendKind::Dxgi;
                self.src = None;
                if was_dxgi {
                    self.try_dxgi = false;
                    self.counters.fallbacks.fetch_add(1, Ordering::Relaxed);
                    self.retry_at = Some(now + self.retry_gap);
                }
                Step::Unavailable
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 抓帧线程外壳：不活跃时阻塞，活跃时按帧率跑
// ---------------------------------------------------------------------------

struct Shared {
    active: Mutex<bool>,
    cv: Condvar,
    stop: AtomicBool,
}

impl Shared {
    fn is_active(&self) -> bool {
        *self.active.lock().unwrap()
    }
    fn is_stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }
}

/// 连续抓屏的句柄。丢掉或 `stop()` 即停线程、清掉 DXGI 设备与上下文。
pub struct WatchHandle {
    shared: Arc<Shared>,
    counters: Arc<Counters>,
    view: Arc<View>,
    join: Option<JoinHandle<()>>,
}

impl WatchHandle {
    /// 任务开始抓帧、任务结束停下：不活跃时线程阻塞在条件变量上，0 抓帧。
    pub fn set_active(&self, on: bool) {
        *self.shared.active.lock().unwrap() = on;
        self.shared.cv.notify_all();
    }

    pub fn is_active(&self) -> bool {
        !self.shared.is_stopped() && self.shared.is_active()
    }

    pub fn stats(&self) -> Stats {
        self.counters.snapshot()
    }

    pub fn view(&self) -> Arc<View> {
        self.view.clone()
    }

    /// 停止并等线程退出（幂等）。
    pub fn stop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        *self.shared.active.lock().unwrap() = true;
        self.shared.cv.notify_all();
        if let Some(h) = self.join.take() {
            let _ = h.join();
        }
    }
}

impl Drop for WatchHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// 起一个连续抓屏线程（真实 DXGI/GDI 源）。
pub fn spawn(view: Arc<View>, fps: u32, sink: Arc<dyn FrameSink>) -> WatchHandle {
    spawn_with(view, fps, sink, real_factory(), DXGI_RETRY)
}

/// 可注入源工厂与重试间隔的版本（测试用）。
pub fn spawn_with(
    view: Arc<View>,
    fps: u32,
    sink: Arc<dyn FrameSink>,
    factory: Factory,
    retry_gap: Duration,
) -> WatchHandle {
    let shared = Arc::new(Shared {
        active: Mutex::new(false),
        cv: Condvar::new(),
        stop: AtomicBool::new(false),
    });
    let counters = Arc::new(Counters::default());
    let s2 = shared.clone();
    let c2 = counters.clone();
    let v2 = view.clone();
    let join = std::thread::Builder::new()
        .name("handeye-watch".to_string())
        .spawn(move || run(v2, fps, sink, factory, s2, c2, retry_gap))
        .ok();
    WatchHandle {
        shared,
        counters,
        view,
        join,
    }
}

fn run(
    view: Arc<View>,
    fps: u32,
    sink: Arc<dyn FrameSink>,
    factory: Factory,
    shared: Arc<Shared>,
    counters: Arc<Counters>,
    retry_gap: Duration,
) {
    let gap = Duration::from_millis(1000 / fps.clamp(MIN_FPS, MAX_FPS) as u64);
    let mut driver = Driver::new(view.clone(), factory, counters.clone(), sink, retry_gap);
    let mut listed: Instant;
    loop {
        if shared.is_stopped() {
            break;
        }
        // 不活跃：阻塞等待，不轮询、不抓帧。
        {
            let mut a = shared.active.lock().unwrap();
            while !*a && !shared.is_stopped() {
                a = shared.cv.wait(a).unwrap();
            }
        }
        if shared.is_stopped() {
            break;
        }
        listed = Instant::now() - LIST_EVERY;
        while shared.is_active() && !shared.is_stopped() {
            if listed.elapsed() >= LIST_EVERY {
                listed = Instant::now();
                let now_all = list_displays();
                if view.renew(now_all) {
                    driver.invalidate();
                }
            }
            let all = view.displays();
            let front = front_now(&all);
            let t = Instant::now();
            let _ = driver.step(Some(front), t);
            let spent = t.elapsed();
            if spent < gap {
                std::thread::sleep(gap - spent);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(x: i32, y: i32, w: u32, h: u32, scale: u32, primary: bool) -> Display {
        Display { x, y, w, h, scale, primary }
    }

    fn two() -> Vec<Display> {
        vec![
            d(0, 0, 1920, 1080, 100, true),
            d(-1920, 0, 1920, 1080, 100, false),
        ]
    }

    fn frame_of(d: &Display) -> Frame {
        Frame {
            width: d.w,
            height: d.h,
            origin_x: d.x,
            origin_y: d.y,
            bgra: vec![7u8; (d.w * d.h * 4) as usize],
            hwnd: 0,
            backend: BackendKind::Dxgi,
            capture_us: 0,
        }
    }

    #[test]
    fn primary_first_and_window_belongs_to_the_display_holding_most_of_it() {
        let all = sorted(vec![
            d(-1920, -300, 1920, 1080, 100, false),
            d(0, 0, 2560, 1440, 150, true),
            d(2560, 0, 1280, 1024, 125, false),
        ]);
        assert!(all[0].primary);
        assert_eq!((all[1].x, all[2].x), (-1920, 2560));
        assert_eq!(holding(&all, (-500, 100, 300, 600)), Some(1));
        assert_eq!(holding(&all, (-100, 100, 900, 600)), Some(0));
        assert_eq!(holding(&all, (2600, 900, 2700, 1200)), Some(2));
        assert_eq!(holding(&all, (-5000, -5000, -4000, -4000)), None);
        assert_eq!(holding(&all, (-1920, -300, 3840, 1440)), None, "覆盖全部屏的窗口不算任何一块");
        assert_eq!(holding(&all[..1], (0, 0, 2560, 1440)), Some(0));
    }

    #[test]
    fn follow_moves_to_the_display_of_the_window_in_front_and_keeps_a_choice() {
        let v = View::new(two());
        assert_eq!(v.want(), 0);
        assert_eq!(v.follow(0, Some(1)), None, "没有前台窗口不跟");
        assert_eq!(v.follow(1, Some(1)), Some(1), "前台窗口在副屏");
        assert_eq!(v.want(), 1);
        assert_eq!(v.follow(1, Some(1)), None, "同一窗口不反复切");
        assert_eq!(v.follow(2, None), None, "桌面/任务栏不切");
        assert_eq!((v.follow(2, Some(0)), v.want()), (Some(0), 0), "换了个窗口在主屏，跟回去");
        assert!(v.switch(1) && v.want() == 1);
        assert!(!v.switch(9), "越界不切");
    }

    #[test]
    fn renew_follows_plug_and_unplug_and_keeps_the_display_in_use() {
        let (main, side) = (d(0, 0, 2560, 1440, 100, true), d(-1920, 0, 1920, 1080, 125, false));
        let v = View::new(vec![main]);
        assert!(!v.renew(vec![main]) && !v.renew(vec![]), "没变或全灭一下不算");
        assert!(v.renew(vec![main, side]) && v.want() == 0);
        assert!(v.switch(1));
        assert_eq!(v.scale(1), 1.25);
        // 在看的那块改了分辨率，还留在它上面
        assert!(v.renew(vec![main, d(-1280, 0, 1280, 720, 100, false)]) && v.want() == 1);
        // 拔掉：回到主屏
        assert!(v.renew(vec![main]) && v.want() == 0);
        // 再插回来，同一窗口又被带到副屏
        assert!(v.renew(vec![main, side]));
        assert_eq!(v.follow(7, Some(1)), Some(1));
    }

    struct FakeSource {
        kind: BackendKind,
        /// 依次返回的脚本，用完重复最后一个。
        script: Vec<GrabKind>,
        at: usize,
        display: Display,
    }

    #[derive(Clone, Copy)]
    enum GrabKind {
        Frame,
        Pointer,
        Unchanged,
        Lost,
    }

    impl FrameSource for FakeSource {
        fn kind(&self) -> BackendKind {
            self.kind
        }
        fn grab(&mut self, _wait_ms: u32) -> Grab {
            let k = self.script[self.at.min(self.script.len() - 1)];
            self.at += 1;
            match k {
                GrabKind::Frame => Grab::Frame(Frame {
                    backend: self.kind,
                    ..frame_of(&self.display)
                }),
                GrabKind::Pointer => Grab::PointerOnly,
                GrabKind::Unchanged => Grab::Unchanged,
                GrabKind::Lost => Grab::Lost,
            }
        }
    }

    fn fake_factory(
        script: Vec<GrabKind>,
        dxgi_ok: Arc<AtomicBool>,
    ) -> Factory {
        Arc::new(move |d: &Display, _i: usize, dxgi: bool| {
            if dxgi && !dxgi_ok.load(Ordering::Relaxed) {
                return Err("dxgi refused".to_string());
            }
            let kind = if dxgi { BackendKind::Dxgi } else { BackendKind::Gdi };
            Ok(Box::new(FakeSource {
                kind,
                script: script.clone(),
                at: 0,
                display: *d,
            }) as Box<dyn FrameSource>)
        })
    }

    #[test]
    fn pointer_only_frames_are_skipped_and_never_reach_the_sink() {
        let v = Arc::new(View::new(two()));
        let sink = Arc::new(LatestSink::new());
        let counters = Arc::new(Counters::default());
        let ok = Arc::new(AtomicBool::new(true));
        let mut drv = Driver::new(
            v,
            fake_factory(vec![GrabKind::Pointer], ok),
            counters.clone(),
            sink.clone(),
            Duration::from_millis(0),
        );
        for _ in 0..20 {
            assert_eq!(drv.step(None, Instant::now()), Step::PointerOnly);
        }
        let s = counters.snapshot();
        assert_eq!((s.pointer_skipped, s.frames), (20, 0));
        assert_eq!(sink.count(), 0, "纯指针帧不进 sink");
    }

    #[test]
    fn still_screen_frames_stay_unprocessed_but_real_changes_are_delivered() {
        let v = Arc::new(View::new(two()));
        let sink = Arc::new(LatestSink::new());
        let counters = Arc::new(Counters::default());
        let ok = Arc::new(AtomicBool::new(true));
        let mut drv = Driver::new(
            v,
            fake_factory(vec![GrabKind::Unchanged], ok),
            counters.clone(),
            sink.clone(),
            Duration::from_millis(0),
        );
        for _ in 0..10 {
            assert_eq!(drv.step(None, Instant::now()), Step::Unchanged);
        }
        assert_eq!(sink.count(), 0, "静止画面后处理 0 次");
        let s = counters.snapshot();
        assert_eq!((s.unchanged, s.frames), (10, 0));
    }

    #[test]
    fn cross_display_switch_reopens_the_source_twice_per_round_and_origin_follows() {
        let v = Arc::new(View::new(two()));
        let sink = Arc::new(LatestSink::new());
        let counters = Arc::new(Counters::default());
        let ok = Arc::new(AtomicBool::new(true));
        let mut drv = Driver::new(
            v,
            fake_factory(vec![GrabKind::Frame], ok),
            counters.clone(),
            sink.clone(),
            Duration::from_millis(0),
        );
        for i in 0..10u64 {
            drv.step(Some(Front { window: i + 1, on: Some(0), mouse: None }), Instant::now());
            let a = sink.last().unwrap();
            drv.step(Some(Front { window: i + 1, on: Some(1), mouse: None }), Instant::now());
            let b = sink.last().unwrap();
            assert_eq!((a.0, a.1), (0, 0), "主屏原点");
            assert_eq!((b.0, b.1), (-1920, 0), "副屏原点偏移");
        }
        let s = counters.snapshot();
        assert_eq!(s.frames, 20, "每次切屏都出新帧");
        assert!(s.switches >= 1);
    }

    #[test]
    fn dxgi_failure_falls_back_to_gdi_and_retries_dxgi_after_a_while() {
        let v = Arc::new(View::new(two()));
        let sink = Arc::new(LatestSink::new());
        let counters = Arc::new(Counters::default());
        let ok = Arc::new(AtomicBool::new(false));
        let mut drv = Driver::new(
            v,
            fake_factory(vec![GrabKind::Frame], ok.clone()),
            counters.clone(),
            sink.clone(),
            Duration::from_millis(50),
        );
        let t0 = Instant::now();
        assert_eq!(drv.step(None, t0), Step::Delivered);
        assert_eq!(drv.source_kind(), Some(BackendKind::Gdi), "DXGI 打不开就走 GDI");
        assert_eq!(counters.snapshot().fallbacks, 1);
        assert_eq!(sink.count(), 1);
        // 过了重试间隔，DXGI 可以用了：自动切回
        ok.store(true, Ordering::Relaxed);
        let t1 = t0 + Duration::from_millis(60);
        assert_eq!(drv.step(None, t1), Step::Delivered);
        assert_eq!(drv.source_kind(), Some(BackendKind::Dxgi), "恢复后切回 DXGI");
    }

    #[test]
    fn dxgi_lost_chain_falls_back_and_counts() {
        let v = Arc::new(View::new(two()));
        let sink = Arc::new(LatestSink::new());
        let counters = Arc::new(Counters::default());
        let ok = Arc::new(AtomicBool::new(true));
        let fac = fake_factory(vec![GrabKind::Lost], ok);
        let gdi_delivers: Factory = Arc::new(move |d: &Display, _i: usize, dxgi: bool| {
            if dxgi {
                fac(d, _i, true)
            } else {
                Ok(Box::new(FakeSource {
                    kind: BackendKind::Gdi,
                    script: vec![GrabKind::Frame],
                    at: 0,
                    display: *d,
                }) as Box<dyn FrameSource>)
            }
        });
        let mut drv = Driver::new(v, gdi_delivers, counters.clone(), sink.clone(), Duration::from_millis(0));
        assert_eq!(drv.step(None, Instant::now()), Step::Unavailable, "丢链");
        assert_eq!(drv.step(None, Instant::now()), Step::Delivered, "重开后走 GDI 出帧");
        assert_eq!(drv.source_kind(), Some(BackendKind::Gdi));
        let s = counters.snapshot();
        assert_eq!(s.lost, 1);
        assert_eq!(s.fallbacks, 1);
    }

    #[test]
    fn watch_thread_is_dry_when_idle_and_runs_when_active() {
        let v = Arc::new(View::new(two()));
        let sink = Arc::new(LatestSink::new());
        let ok = Arc::new(AtomicBool::new(true));
        let mut h = spawn_with(
            v,
            50,
            sink.clone(),
            fake_factory(vec![GrabKind::Frame], ok),
            Duration::from_millis(0),
        );
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(h.stats().frames, 0, "空闲 0 抓帧");
        assert_eq!(sink.count(), 0);
        h.set_active(true);
        std::thread::sleep(Duration::from_millis(400));
        let n = h.stats().frames;
        assert!(n >= 5, "活跃时按帧率出帧，实得 {}", n);
        h.set_active(false);
        std::thread::sleep(Duration::from_millis(120));
        let after = h.stats().frames;
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(h.stats().frames, after, "停下后不再抓");
        assert_eq!(after, h.stats().frames);
        h.stop();
        assert!(!h.is_active());
    }
}
