//! annotate_window.rs — T-021 标注层窗口（学 SayHand annotate_window.rs 的做法自研，不抄代码）。
//!
//! * 一整块屏幕大小的分层窗口：WS_EX_LAYERED | WS_EX_TRANSPARENT（点击穿透）| WS_EX_TOPMOST |
//!   WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW（不抢焦点、不进任务栏）。
//! * 背景用颜色键抠掉（黑透明），只画标注；**不设** WDA_EXCLUDEFROMCAPTURE —— 默认会被截屏截到，
//!   模型看得见自己画的。
//! * 画：圈/框/箭头/线 走 GDI 折线（几何来自 annotate::Shape::strokes），文字走 GDI DrawTextW。

#![allow(dead_code)]

use crate::annotate::{text_box, Rgb, Scene, Shape};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};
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
    SM_CYSCREEN, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SW_SHOWNOACTIVATE, WDA_NONE, WM_APP,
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
    // 默认 WDA_NONE：标注层会被截到（模型要看得见自己画的），不改成排除截屏
    let _ = SetWindowDisplayAffinity(hwnd, WDA_NONE);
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
}
