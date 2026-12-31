//! overlay.rs — the top little ball window + tray icon (T-011).
//!
//! One dedicated thread owns a tiny layered topmost window (no taskbar button, never takes
//! focus, excluded from screen captures) placed at the top-center of the primary screen, plus
//! a tray icon. Clicking the ball routes through `ball::BallModel::on_click`:
//!   * idle/listening/done: left click → TypeInput, right click → OpenSettings;
//!   * executing: a Stop button;
//!   * confirm-pending: Cancel / Confirm buttons.
//! Actions are sent to `UiHandle::rx`; the main loop decides what to do with them.
//! Painting is plain GDI; a color-key layered window gives the pill shape.

#![allow(dead_code)]

use crate::ball::{BallClick, BallModel, WINDOW_H, WINDOW_W};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use windows::core::w;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint, FillRect,
    InvalidateRect, RoundRect, SelectObject, SetBkMode, SetTextColor, DT_CENTER, DT_SINGLELINE,
    DT_VCENTER, HDC, HGDIOBJ, PAINTSTRUCT, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, GetClientRect, GetMessageW, GetSystemMetrics, LoadIconW, PostMessageW, PostQuitMessage,
    RegisterClassExW, SetWindowDisplayAffinity, SetWindowPos, SetWindowTextW, ShowWindow,
    TrackPopupMenu, TranslateMessage, CS_HREDRAW, CS_VREDRAW, HWND_TOPMOST, IDI_APPLICATION,
    MF_STRING, MSG, SM_CXSCREEN, SW_SHOWNOACTIVATE, TPM_BOTTOMALIGN, TPM_LEFTALIGN,
    TPM_NONOTIFY, TPM_RETURNCMD, WDA_EXCLUDEFROMCAPTURE, WNDCLASSEXW, WNDCLASS_STYLES, WM_APP,
    WM_DESTROY, WM_ERASEBKGND, WM_LBUTTONUP, WM_LBUTTONDOWN, WM_PAINT, WM_RBUTTONUP,
    WM_RBUTTONDOWN, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
    WS_VISIBLE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    SetLayeredWindowAttributes, LWA_COLORKEY, SWP_NOACTIVATE,
};

const BG_KEY: COLORREF = COLORREF(0x0003_0201); // near-black key color (transparent)
const WM_UPDATE: u32 = WM_APP + 1;
const WM_TRAY: u32 = WM_APP + 2;
const MENU_SETTINGS: usize = 100;
const MENU_GUIDE: usize = 101;
const MENU_QUIT: usize = 102;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiAction {
    TypeInput,
    OpenSettings,
    Stop,
    Confirm,
    Cancel,
    OpenGuide,
    Quit,
}

pub struct UiShared {
    pub model: Mutex<BallModel>,
    actions: Sender<UiAction>,
    hwnd: AtomicIsize,
}

impl UiShared {
    /// Update the ball model and repaint.
    pub fn update(&self, f: impl FnOnce(&mut BallModel)) {
        {
            let mut m = self.model.lock().unwrap();
            f(&mut m);
        }
        let h = self.hwnd.load(Ordering::SeqCst);
        if h != 0 {
            unsafe {
                let _ = PostMessageW(Some(HWND(h as *mut _)), WM_UPDATE, WPARAM(0), LPARAM(0));
            }
        }
    }
}

pub struct UiHandle {
    pub shared: Arc<UiShared>,
    pub rx: Receiver<UiAction>,
}

static ACTIVE: Mutex<Option<Arc<UiShared>>> = Mutex::new(None);

fn color(c: [u8; 3]) -> COLORREF {
    COLORREF((c[0] as u32) | ((c[1] as u32) << 8) | ((c[2] as u32) << 16))
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn client_x(lparam: LPARAM) -> i32 {
    (lparam.0 & 0xFFFF) as i16 as i32
}

fn client_y(lparam: LPARAM) -> i32 {
    ((lparam.0 >> 16) & 0xFFFF) as i16 as i32
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let shared = { ACTIVE.lock().unwrap().clone() };
    match msg {
        WM_PAINT => {
            paint(hwnd, shared.as_deref());
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_LBUTTONDOWN | WM_RBUTTONDOWN => {
            if let Some(sh) = &shared {
                let right = msg == WM_RBUTTONDOWN;
                let x = client_x(lparam);
                let y = client_y(lparam);
                let click = {
                    let m = sh.model.lock().unwrap();
                    m.on_click(right, x, y, WINDOW_W, WINDOW_H)
                };
                match click {
                    BallClick::TypeInput => {
                        let _ = sh.actions.send(UiAction::TypeInput);
                    }
                    BallClick::OpenSettings => {
                        let _ = sh.actions.send(UiAction::OpenSettings);
                    }
                    BallClick::Stop => {
                        let _ = sh.actions.send(UiAction::Stop);
                    }
                    BallClick::Confirm => {
                        let _ = sh.actions.send(UiAction::Confirm);
                    }
                    BallClick::Cancel => {
                        let _ = sh.actions.send(UiAction::Cancel);
                    }
                    BallClick::None => {}
                }
            }
            LRESULT(0)
        }
        WM_TRAY => {
            // lparam carries the mouse message that happened on the tray icon.
            let mouse = lparam.0 as u32;
            if mouse == WM_RBUTTONUP {
                if let Some(sh) = &shared {
                    let cmd = unsafe {
                        let menu = match CreatePopupMenu() {
                            Ok(m) => m,
                            Err(_) => return LRESULT(0),
                        };
                        let _ = AppendMenuW(menu, MF_STRING, MENU_SETTINGS, w!("打开设置"));
                        let _ = AppendMenuW(menu, MF_STRING, MENU_GUIDE, w!("重看引导"));
                        let _ = AppendMenuW(menu, MF_STRING, MENU_QUIT, w!("退出"));
                        let mut pt = windows::Win32::Foundation::POINT::default();
                        let _ = windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut pt);
                        let id = TrackPopupMenu(
                            menu,
                            TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RETURNCMD | TPM_NONOTIFY,
                            pt.x,
                            pt.y,
                            Some(0),
                            hwnd,
                            None,
                        );
                        let _ = DestroyMenu(menu);
                        id.0 as usize
                    };
                    match cmd {
                        MENU_SETTINGS => {
                            let _ = sh.actions.send(UiAction::OpenSettings);
                        }
                        MENU_GUIDE => {
                            let _ = sh.actions.send(UiAction::OpenGuide);
                        }
                        MENU_QUIT => {
                            let _ = sh.actions.send(UiAction::Quit);
                        }
                        _ => {}
                    }
                }
            } else if mouse == WM_LBUTTONUP {
                if let Some(sh) = &shared {
                    let _ = sh.actions.send(UiAction::OpenSettings);
                }
            }
            LRESULT(0)
        }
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

unsafe fn paint(hwnd: HWND, shared: Option<&UiShared>) {
    let mut ps = PAINTSTRUCT::default();
    let hdc: HDC = BeginPaint(hwnd, &mut ps);
    let mut rc = RECT::default();
    let _ = GetClientRect(hwnd, &mut rc);
    // background = key color → transparent
    let key = CreateSolidBrush(BG_KEY);
    FillRect(hdc, &rc, key);
    let _ = DeleteObject(HGDIOBJ(key.0));
    SetBkMode(hdc, TRANSPARENT);

    let (state, label, detail, buttons) = match shared {
        Some(sh) => {
            let m = sh.model.lock().unwrap();
            (
                m.state(),
                m.label(),
                m.detail().to_string(),
                m.buttons(WINDOW_W, WINDOW_H),
            )
        }
        None => return,
    };
    // pill/ball body
    let body = CreateSolidBrush(color(state.color()));
    let old_brush = SelectObject(hdc, HGDIOBJ(body.0));
    let _ = RoundRect(hdc, 2, 2, WINDOW_W - 2, WINDOW_H - 2, 24, 24);
    let _ = SelectObject(hdc, old_brush);
    let _ = DeleteObject(HGDIOBJ(body.0));

    SetTextColor(hdc, COLORREF(0x00FF_FFFF));
    let mut text: Vec<u16> = wide(&label);
    let mut trect = RECT {
        left: 14,
        top: 8,
        right: WINDOW_W - 84,
        bottom: WINDOW_H - 8,
    };
    let _ = DrawTextW(hdc, &mut text, &mut trect, DT_CENTER | DT_VCENTER | DT_SINGLELINE);

    // buttons (stop / cancel / confirm)
    for (rect, _action, blabel) in buttons {
        let btn = CreateSolidBrush(COLORREF(0x0033_3333));
        let r = RECT {
            left: rect.x0,
            top: rect.y0,
            right: rect.x1,
            bottom: rect.y1,
        };
        FillRect(hdc, &r, btn);
        let _ = DeleteObject(HGDIOBJ(btn.0));
        let mut bt = wide(blabel);
        let mut br = r;
        let _ = DrawTextW(hdc, &mut bt, &mut br, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
    }
    let _ = EndPaint(hwnd, &ps);
    let _ = detail;
}

/// Start the UI thread. Returns a handle whose `rx` receives user actions.
pub fn spawn() -> Result<UiHandle, String> {
    let (tx, rx) = channel::<UiAction>();
    let shared = Arc::new(UiShared {
        model: Mutex::new(BallModel::new()),
        actions: tx,
        hwnd: AtomicIsize::new(0),
    });
    {
        let mut a = ACTIVE.lock().unwrap();
        *a = Some(shared.clone());
    }
    let sh2 = shared.clone();
    std::thread::Builder::new()
        .name("handeye-ball".into())
        .spawn(move || unsafe { ui_thread(sh2) })
        .map_err(|e| format!("spawn ui: {e}"))?;
    Ok(UiHandle { shared, rx })
}

unsafe fn ui_thread(shared: Arc<UiShared>) {
    let hinst = GetModuleHandleW(None).unwrap_or_default();
    let class_name = w!("HandEyeBall");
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
    let x = (sw - WINDOW_W) / 2;
    let hwnd = match CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED,
        class_name,
        w!("HandEye"),
        WS_POPUP | WS_VISIBLE,
        x,
        8,
        WINDOW_W,
        WINDOW_H,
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
    let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
    let _ = SetWindowPos(
        hwnd,
        Some(HWND_TOPMOST),
        0,
        0,
        0,
        0,
        SWP_NOACTIVATE | windows::Win32::UI::WindowsAndMessaging::SWP_NOMOVE | windows::Win32::UI::WindowsAndMessaging::SWP_NOSIZE,
    );
    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);

    // tray icon
    let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = 1;
    nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    nid.uCallbackMessage = WM_TRAY;
    if let Ok(icon) = LoadIconW(None, IDI_APPLICATION) {
        nid.hIcon = icon;
    }
    let tip: Vec<u16> = wide("HandEye");
    for (i, c) in tip.iter().enumerate().take(nid.szTip.len() - 1) {
        nid.szTip[i] = *c;
    }
    let _ = Shell_NotifyIconW(NIM_ADD, &nid);

    let mut msg = MSG::default();
    while GetMessageW(&mut msg, None, 0, 0).as_bool() {
        let _ = TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }
    let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
    let _ = DestroyWindow(hwnd);
    let _ = SetWindowTextW(hwnd, w!(""));
}

/// Ask the UI thread to exit (for `ui` demos/tests).
pub fn quit_ui(shared: &UiShared) {
    let h = shared.hwnd.load(Ordering::SeqCst);
    if h != 0 {
        unsafe {
            let _ = PostMessageW(Some(HWND(h as *mut _)), WM_DESTROY, WPARAM(0), LPARAM(0));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ui_action_enum_is_copy_and_ordered() {
        let a = UiAction::Stop;
        let b = a;
        assert_eq!(a, b);
        assert_ne!(UiAction::Confirm, UiAction::Cancel);
    }
}
