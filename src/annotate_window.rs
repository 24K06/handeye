//! annotate_window.rs — T-021 标注层窗口（学 SayHand annotate_window.rs 的做法自研，不抄代码）。
//!
//! * 一整块屏幕大小的分层窗口：WS_EX_LAYERED | WS_EX_TRANSPARENT（点击穿透）| WS_EX_TOPMOST |
//!   WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW（不抢焦点、不进任务栏）。
//! * 背景用颜色键抠掉（黑透明），只画标注；**不设** WDA_EXCLUDEFROMCAPTURE —— 默认会被截屏截到，
//!   模型看得见自己画的。
//! * 画：圈/框/箭头/线 走 GDI 折线（几何来自 annotate::Shape::strokes），文字走 GDI DrawTextW。

#![allow(dead_code)]

use crate::annotate::{text_box, Rgb, Scene, Shape};
use std::sync::atomic::{AtomicIsize, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;
use windows::core::w;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreatePen, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint, FillRect,
    InvalidateRect, LineTo, MoveToEx, SelectObject, SetBkMode, SetTextColor, DT_LEFT,
    DT_SINGLELINE, DT_TOP, HDC, HGDIOBJ, PAINTSTRUCT, PS_SOLID, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, GetMessageW,
    GetSystemMetrics, PostMessageW, PostQuitMessage, RegisterClassExW,
    SetLayeredWindowAttributes, SetWindowDisplayAffinity, SetWindowPos, ShowWindow,
    TranslateMessage, CS_HREDRAW, CS_VREDRAW, HWND_TOPMOST, LWA_COLORKEY, MSG, SM_CXSCREEN,
    SM_CYSCREEN, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SW_SHOWNOACTIVATE,
    WDA_EXCLUDEFROMCAPTURE, WM_APP,
    WM_DESTROY, WM_ERASEBKGND, WM_PAINT, WNDCLASSEXW, WNDCLASS_STYLES, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP, WS_VISIBLE,
};

/// 透明色键（近黑）。
const BG_KEY: COLORREF = COLORREF(0x0003_0201);
const WM_UPDATE: u32 = WM_APP + 11;

struct Shared {
    scene: Arc<Mutex<Scene>>,
    hwnd: AtomicIsize,
}

static ACTIVE: Mutex<Option<Arc<Shared>>> = Mutex::new(None);

/// 标注层窗口的句柄；关掉就销毁。
pub struct Canvas {
    shared: Arc<Shared>,
}

impl Canvas {
    /// 开一块整屏的标注层（后台线程建窗口 + 消息循环）。
    pub fn open(scene: Arc<Mutex<Scene>>) -> Result<Self, String> {
        let shared = Arc::new(Shared {
            scene,
            hwnd: AtomicIsize::new(0),
        });
        {
            let mut a = ACTIVE.lock().unwrap();
            *a = Some(shared.clone());
        }
        let sh = shared.clone();
        std::thread::Builder::new()
            .name("handeye-annotate".into())
            .spawn(move || unsafe { thread_main(sh) })
            .map_err(|e| format!("spawn annotate: {e}"))?;
        // 等窗口建好
        for _ in 0..200 {
            if shared.hwnd.load(Ordering::SeqCst) != 0 {
                return Ok(Self { shared });
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        Err("标注层窗口没建起来".to_string())
    }

    /// 场景变了：重画。
    pub fn refresh(&self) {
        let h = self.shared.hwnd.load(Ordering::SeqCst);
        if h != 0 {
            unsafe {
                let _ = PostMessageW(Some(HWND(h as *mut _)), WM_UPDATE, WPARAM(0), LPARAM(0));
            }
        }
    }

    /// 关掉窗口（销毁，不留句柄）。
    pub fn close(&self) {
        let h = self.shared.hwnd.load(Ordering::SeqCst);
        if h != 0 {
            unsafe {
                let _ = PostMessageW(Some(HWND(h as *mut _)), WM_DESTROY, WPARAM(0), LPARAM(0));
            }
        }
    }

    pub fn hwnd(&self) -> isize {
        self.shared.hwnd.load(Ordering::SeqCst)
    }
}

fn color_ref(c: Rgb) -> COLORREF {
    COLORREF(c.0 as u32 | ((c.1 as u32) << 8) | ((c.2 as u32) << 16))
}

unsafe fn paint(hwnd: HWND, shared: Option<&Arc<Shared>>) {
    let mut ps = PAINTSTRUCT::default();
    let hdc: HDC = BeginPaint(hwnd, &mut ps);
    let mut rc = RECT::default();
    let _ = GetClientRect(hwnd, &mut rc);
    let key = CreateSolidBrush(BG_KEY);
    FillRect(hdc, &rc, key);
    let _ = DeleteObject(HGDIOBJ(key.0));
    SetBkMode(hdc, TRANSPARENT);

    let Some(sh) = shared else {
        let _ = EndPaint(hwnd, &ps);
        return;
    };
    let scene = sh.scene.lock().unwrap().clone();
    for m in &scene.marks {
        match &m.shape {
            Shape::Text(at) => {
                let [x0, y0, x1, y1] = text_box(*at, &m.text);
                let mut r = RECT {
                    left: x0 as i32,
                    top: y0 as i32,
                    right: x1 as i32,
                    bottom: y1 as i32,
                };
                SetTextColor(hdc, color_ref(m.color));
                let mut t: Vec<u16> = m.text.encode_utf16().chain(std::iter::once(0)).collect();
                let _ = DrawTextW(hdc, &mut t, &mut r, DT_LEFT | DT_TOP | DT_SINGLELINE);
            }
            _ => {
                let pen = CreatePen(PS_SOLID, m.width.max(1.0) as i32, color_ref(m.color));
                let old = SelectObject(hdc, HGDIOBJ(pen.0));
                for line in m.shape.strokes() {
                    if line.is_empty() {
                        continue;
                    }
                    let _ = MoveToEx(hdc, line[0].0 as i32, line[0].1 as i32, None);
                    for p in &line[1..] {
                        let _ = LineTo(hdc, p.0 as i32, p.1 as i32);
                    }
                }
                let _ = SelectObject(hdc, old);
                let _ = DeleteObject(HGDIOBJ(pen.0));
            }
        }
    }
    let _ = EndPaint(hwnd, &ps);
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let shared = { ACTIVE.lock().unwrap().clone() };
    match msg {
        WM_PAINT => {
            paint(hwnd, shared.as_ref());
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_UPDATE => {
            let _ = InvalidateRect(Some(hwnd), None, false);
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn thread_main(shared: Arc<Shared>) {
    let hinst = GetModuleHandleW(None).unwrap_or_default();
    let class_name = w!("HandEyeAnnotate");
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: WNDCLASS_STYLES(CS_HREDRAW.0 | CS_VREDRAW.0),
        lpfnWndProc: Some(wndproc),
        hInstance: hinst.into(),
        lpszClassName: class_name,
        ..Default::default()
    };
    let _ = RegisterClassExW(&wc);
    let sw = GetSystemMetrics(SM_CXSCREEN);
    let sh = GetSystemMetrics(SM_CYSCREEN);
    let hwnd = match CreateWindowExW(
        WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
        class_name,
        w!("HandEyeAnnotate"),
        WS_POPUP | WS_VISIBLE,
        0,
        0,
        sw,
        sh,
        None,
        None,
        Some(hinst.into()),
        None,
    ) {
        Ok(h) => h,
        Err(_) => return,
    };
    shared.hwnd.store(hwnd.0 as isize, Ordering::SeqCst);
    let _ = SetLayeredWindowAttributes(hwnd, BG_KEY, 0, LWA_COLORKEY);
    // T-041：整层不进截屏（截屏里看不到标注；给模型看的那张由 annotate::for_model 另画）
    let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
    let _ = SetWindowPos(
        hwnd,
        Some(HWND_TOPMOST),
        0,
        0,
        0,
        0,
        SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
    );
    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);

    let mut msg = MSG::default();
    while GetMessageW(&mut msg, None, 0, 0).as_bool() {
        let _ = TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }
    let _ = DestroyWindow(hwnd);
    shared.hwnd.store(0, Ordering::SeqCst);
}

// ---------- T-041：标注层挂进主循环（按需开窗、加/擦、内容跟踪） ----------

fn scene() -> &'static Arc<Mutex<Scene>> {
    static S: OnceLock<Arc<Mutex<Scene>>> = OnceLock::new();
    S.get_or_init(|| Arc::new(Mutex::new(Scene::default())))
}

static CANVAS: Mutex<Option<Canvas>> = Mutex::new(None);
static TRACKER: Mutex<Option<crate::track::Tracker>> = Mutex::new(None);
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// 标注场景本体（测试/诊断看内容用）。
pub fn layer_scene() -> Arc<Mutex<Scene>> {
    scene().clone()
}

/// 标注层是否开着。
pub fn is_open() -> bool {
    CANVAS.lock().unwrap().is_some()
}

/// 确保标注层开着（第一次用时才建窗口；不开窗就不占资源）。
pub fn ensure_open() -> Result<(), String> {
    let mut g = CANVAS.lock().unwrap();
    if g.is_some() {
        return Ok(());
    }
    let c = Canvas::open(scene().clone())?;
    *g = Some(c);
    Ok(())
}

/// 加一笔标注：第一次用时开窗口，场景加一笔并通知重画；返回标注 id。
pub fn add_mark(shape: Shape, text: &str) -> Result<String, String> {
    ensure_open()?;
    let id = format!("m{}", NEXT_ID.fetch_add(1, Ordering::Relaxed));
    {
        let mut s = scene().lock().unwrap();
        s.add(&id, shape, text, crate::annotate::INK);
    }
    if let Some(c) = CANVAS.lock().unwrap().as_ref() {
        c.refresh();
    }
    Ok(id)
}

/// 擦掉一笔；返回是否擦掉了。
pub fn erase_mark(id: &str) -> bool {
    let ok = scene().lock().unwrap().erase(id);
    if ok {
        if let Some(c) = CANVAS.lock().unwrap().as_ref() {
            c.refresh();
        }
        if let Some(t) = TRACKER.lock().unwrap().as_mut() {
            t.remove(id);
        }
    }
    ok
}

/// 全擦掉。
pub fn clear_marks() {
    scene().lock().unwrap().clear();
    *TRACKER.lock().unwrap() = None;
    if let Some(c) = CANVAS.lock().unwrap().as_ref() {
        c.refresh();
    }
}

/// 关掉标注层并清空（不留窗口、不留场景）。
pub fn close_layer() {
    clear_marks();
    if let Some(c) = CANVAS.lock().unwrap().take() {
        c.close();
    }
}

/// 当前标注笔数。
pub fn mark_count() -> usize {
    scene().lock().unwrap().len()
}

/// 一笔标注占的范围（桌面像素，四周带跟踪余量）。
fn bounds_of(shape: &Shape, text: &str) -> [f32; 4] {
    let m = crate::track::ROOM;
    let (x0, y0, x1, y1) = match shape {
        Shape::Circle(r) | Shape::Box(r) => (r[0], r[1], r[2], r[3]),
        Shape::Arrow(a, b) => (a.0.min(b.0), a.1.min(b.1), a.0.max(b.0), a.1.max(b.1)),
        Shape::Line(pts) => {
            if pts.is_empty() {
                return [0.0, 0.0, 1.0, 1.0];
            }
            let (mut x0, mut y0, mut x1, mut y1) = (pts[0].0, pts[0].1, pts[0].0, pts[0].1);
            for p in pts {
                x0 = x0.min(p.0);
                y0 = y0.min(p.1);
                x1 = x1.max(p.0);
                y1 = y1.max(p.1);
            }
            (x0, y0, x1, y1)
        }
        Shape::Text(at) => {
            let b = crate::annotate::text_box(*at, text);
            (b[0], b[1], b[2], b[3])
        }
    };
    [x0 - m, y0 - m, x1 + m, y1 + m]
}

/// 拿一帧新画面做一次内容跟踪（只在有标注时干活）：新标注登记、老标注比对，走丢 / 回来 / 挪动写日志。
pub fn track_frame(frame: Option<&crate::capture::Frame>, log: Option<&crate::logging::Logger>) -> Vec<crate::track::News> {
    let sc = scene().lock().unwrap().clone();
    if sc.is_empty() {
        return Vec::new();
    }
    let Some(f) = frame else {
        return Vec::new();
    };
    let mut g = TRACKER.lock().unwrap();
    let tracker = g.get_or_insert_with(crate::track::Tracker::new);
    let mut news = Vec::new();
    for m in &sc.marks {
        if tracker.area_of(&m.id).is_none() {
            let area = bounds_of(&m.shape, &m.text);
            if tracker.add(&m.id, f, area) {
                if let Some(l) = log {
                    let _ = l.log(crate::logging::Channel::Operation, &format!("track add id={}", m.id));
                }
            }
        }
    }
    news.extend(tracker.tick(f, Instant::now()));
    if let Some(l) = log {
        for n in &news {
            let line = match n {
                crate::track::News::Moved { id, by } => {
                    format!("track moved id={} dx={} dy={}", id, by.0, by.1)
                }
                crate::track::News::Lost { id } => {
                    format!("track lost id={} report=标注内容跟丢了 还在原处", id)
                }
                crate::track::News::Back { id } => format!("track back id={}", id),
            };
            let _ = l.log(crate::logging::Channel::Operation, &line);
        }
    }
    news
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bg_key_is_not_a_visible_ink_color() {
        // 透明色键与默认墨色不能撞；否则标注会被抠成透明
        let k = color_ref(crate::annotate::INK).0;
        assert_ne!(k, BG_KEY.0);
    }

    #[test]
    fn layer_draws_five_erases_five_and_is_click_through_and_capture_excluded_5_of_5() {
        let _desktop = crate::TEST_DESKTOP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // 5 轮：开层 → 画 5 笔 → 擦 5 笔 → 窗口样式检查
        for round in 0..5u32 {
            clear_marks();
            let shapes: Vec<(Shape, &str)> = vec![
                (Shape::Box([100.0 + round as f32, 100.0, 200.0, 160.0]), "框"),
                (Shape::Circle([300.0, 100.0, 380.0, 160.0]), "圈"),
                (Shape::Arrow((100.0, 300.0), (260.0, 220.0)), "箭头"),
                (Shape::Line(vec![(300.0, 300.0), (360.0, 340.0), (420.0, 300.0)]), "线"),
                (Shape::Text((500.0, 200.0)), "看这里"),
            ];
            let mut ids = Vec::new();
            for (sh, text) in shapes {
                ids.push(add_mark(sh, text).expect("标注层要能开起来"));
            }
            assert_eq!(mark_count(), 5, "round {}: 画 5 笔", round);
            // 窗口样式：点击穿透 / 不抢焦 / 不进截屏
            let h = CANVAS.lock().unwrap().as_ref().map(|c| c.hwnd()).unwrap_or(0);
            assert_ne!(h, 0, "round {}: 标注层窗口没建起来", round);
            unsafe {
                let ex = windows::Win32::UI::WindowsAndMessaging::GetWindowLongW(
                    HWND(h as *mut _),
                    windows::Win32::UI::WindowsAndMessaging::GWL_EXSTYLE,
                ) as u32;
                for (name, bit) in [
                    ("transparent", WS_EX_TRANSPARENT),
                    ("noactivate", WS_EX_NOACTIVATE),
                    ("toolwindow", WS_EX_TOOLWINDOW),
                    ("layered", WS_EX_LAYERED),
                    ("topmost", WS_EX_TOPMOST),
                ] {
                    assert_ne!(ex & bit.0, 0, "round {}: missing ex style {}", round, name);
                }
                let mut aff = 0u32;
                let _ = windows::Win32::UI::WindowsAndMessaging::GetWindowDisplayAffinity(
                    HWND(h as *mut _),
                    &mut aff,
                );
                assert_eq!(
                    aff,
                    windows::Win32::UI::WindowsAndMessaging::WDA_EXCLUDEFROMCAPTURE.0,
                    "round {}: 截屏里不该有标注",
                    round
                );
            }
            // 擦 5 笔
            let mut erased = 0;
            for id in &ids {
                if erase_mark(id) {
                    erased += 1;
                }
            }
            assert_eq!(erased, 5, "round {}: 擦 5 笔", round);
            assert_eq!(mark_count(), 0, "round {}: 擦完为空", round);
        }
        close_layer();
        assert!(!is_open(), "关层后不留窗口");
        assert_eq!(mark_count(), 0);
    }
}
