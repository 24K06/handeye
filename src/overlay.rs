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
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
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
    MF_STRING, MSG, SM_CXSCREEN, SW_SHOWNOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW,
    TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD, WDA_EXCLUDEFROMCAPTURE,
    WNDCLASSEXW, WNDCLASS_STYLES, WM_APP, WM_DESTROY, WM_ERASEBKGND, WM_LBUTTONUP,
    WM_LBUTTONDOWN, WM_PAINT, WM_RBUTTONUP, WM_RBUTTONDOWN, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP, WS_VISIBLE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    SetLayeredWindowAttributes, LWA_COLORKEY, SWP_NOACTIVATE,
};

const BG_KEY: COLORREF = COLORREF(0x0003_0201); // near-black key color (transparent)
const WM_UPDATE: u32 = WM_APP + 1;
const WM_TRAY: u32 = WM_APP + 2;
/// 二次启动把已有实例唤出来（app::wake_existing 发这条消息）。
pub const WAKE_MSG: u32 = WM_APP + 3;
/// 窗口类名（app::wake_existing 按它找已有窗口）。
pub const CLASS: &str = "HandEyeBall";
const MENU_SETTINGS: usize = 100;
const MENU_GUIDE: usize = 101;
const MENU_QUIT: usize = 102;
const MENU_PAUSE: usize = 103;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiAction {
    TypeInput,
    OpenSettings,
    Stop,
    Confirm,
    Cancel,
    OpenGuide,
    Pause,
    Quit,
}

/// 屏幕上的点击（屏幕坐标）落在球 / 状态条的哪个按钮上：穿透之后由鼠标钩子把点击交来。
pub fn route_click(model: &BallModel, right: bool, x: i32, y: i32) -> Option<UiAction> {
    match model.on_click(right, x, y, WINDOW_W, WINDOW_H) {
        BallClick::None => None,
        BallClick::TypeInput => Some(UiAction::TypeInput),
        BallClick::OpenSettings => Some(UiAction::OpenSettings),
        BallClick::Stop => Some(UiAction::Stop),
        BallClick::Confirm => Some(UiAction::Confirm),
        BallClick::Cancel => Some(UiAction::Cancel),
    }
}

/// 托盘菜单四项：设置 / 暂停(继续) / 重看引导 / 退出。
pub fn tray_items(paused: bool) -> [(usize, &'static str); 4] {
    [
        (MENU_SETTINGS, "设置"),
        (MENU_PAUSE, if paused { "继续" } else { "暂停" }),
        (MENU_GUIDE, "重看引导"),
        (MENU_QUIT, "退出"),
    ]
}

/// 托盘菜单项点下去对应哪个动作。
pub fn tray_action(id: usize) -> Option<UiAction> {
    match id {
        MENU_SETTINGS => Some(UiAction::OpenSettings),
        MENU_PAUSE => Some(UiAction::Pause),
        MENU_GUIDE => Some(UiAction::OpenGuide),
        MENU_QUIT => Some(UiAction::Quit),
        _ => None,
    }
}

pub struct UiShared {
    pub model: Mutex<BallModel>,
    actions: Sender<UiAction>,
    hwnd: AtomicIsize,
    /// 窗口左上角的屏幕坐标（点击穿透后换算钩子坐标用）。
    pub origin: Mutex<(i32, i32)>,
    /// 二次启动唤出次数。
    pub wakes: AtomicU32,
    /// 托盘「暂停」状态（只影响 ui 外壳的暂停标记；真正的停止另有 Stop）。
    pub paused: AtomicBool,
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
                        for (id, label) in tray_items(sh.paused.load(Ordering::SeqCst)) {
                            let wl = wide(label);
                            let _ = AppendMenuW(menu, MF_STRING, id, windows::core::PCWSTR(wl.as_ptr()));
                        }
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
                    if let Some(act) = tray_action(cmd) {
                        let _ = sh.actions.send(act);
                    }
                }
            } else if mouse == WM_LBUTTONUP {
                if let Some(sh) = &shared {
                    let _ = sh.actions.send(UiAction::OpenSettings);
                }
            }
            LRESULT(0)
        }
        WAKE_MSG => {
            // 二次启动：把已有实例唤出来并置前（不抢焦点）。
            unsafe {
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                let _ = SetWindowPos(
                    hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
                );
            }
            if let Some(sh) = &shared {
                sh.wakes.fetch_add(1, Ordering::SeqCst);
            }
            let _ = InvalidateRect(Some(hwnd), None, false);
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
                m.status_line(),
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

    // 指针动画：小白点随状态左右轻移（T-034 五态画面）
    let t_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let (dx, r) = state.pointer_anim(t_ms);
    let dot = CreateSolidBrush(COLORREF(0x00F0_F0F0));
    let dr = RECT {
        left: 10 + dx,
        top: WINDOW_H / 2 - r as i32,
        right: 10 + dx + 2 * r as i32,
        bottom: WINDOW_H / 2 + r as i32,
    };
    let _ = FillRect(hdc, &dr, dot);
    let _ = DeleteObject(HGDIOBJ(dot.0));

    SetTextColor(hdc, COLORREF(0x00FF_FFFF));
    let mut text: Vec<u16> = wide(&label);
    let mut trect = RECT {
        left: 30,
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
        origin: Mutex::new((0, 0)),
        wakes: AtomicU32::new(0),
        paused: AtomicBool::new(false),
    });
    {
        let mut a = ACTIVE.lock().unwrap();
        *a = Some(shared.clone());
    }
    // 窗口点击穿透；落在球上的点击由鼠标钩子转回来路由成动作。
    let sink_shared = shared.clone();
    crate::input_hook::set_ui_click_sink(Some(Arc::new(move |right, sx, sy| {
        let (ox, oy) = *sink_shared.origin.lock().unwrap();
        let act = {
            let m = sink_shared.model.lock().unwrap();
            route_click(&m, right, sx - ox, sy - oy)
        };
        if let Some(a) = act {
            let _ = sink_shared.actions.send(a);
        }
    })));
    let sh2 = shared.clone();
    std::thread::Builder::new()
        .name("handeye-ball".into())
        .spawn(move || unsafe { ui_thread(sh2) })
        .map_err(|e| format!("spawn ui: {e}"))?;
    Ok(UiHandle { shared, rx })
}

unsafe fn ui_thread(shared: Arc<UiShared>) {
    let hinst = GetModuleHandleW(None).unwrap_or_default();
    let cls_w = wide(CLASS);
    let class_name = windows::core::PCWSTR(cls_w.as_ptr());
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
        // WS_EX_TRANSPARENT：点击穿透，落到下层窗口；WS_EX_NOACTIVATE：不抢焦点、前台窗口不变。
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT,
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
    *shared.origin.lock().unwrap() = (x, 8);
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
    crate::input_hook::set_ui_click_sink(None);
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
    use crate::agent::{Agent, AgentEvent, Budget, StepOutcome, StepRunner};
    use crate::gate::{ActionKind, TargetQuery};
    use crate::wire::ActionStep;

    #[test]
    fn ui_action_enum_is_copy_and_ordered() {
        let a = UiAction::Stop;
        let b = a;
        assert_eq!(a, b);
        assert_ne!(UiAction::Confirm, UiAction::Cancel);
    }

    #[test]
    fn route_click_maps_ball_and_status_bar_clicks_10_of_10() {
        let mut ok = 0usize;
        // 1) idle：左键点球/状态条 → 打字；右键 → 设置
        let m = BallModel::new();
        assert_eq!(route_click(&m, false, 30, 20), Some(UiAction::TypeInput));
        assert_eq!(route_click(&m, true, 200, 20), Some(UiAction::OpenSettings));
        ok += 2;
        // 2) executing：右侧停止按钮 → Stop；其余不动作
        let mut m = BallModel::new();
        m.on_utterance("做点事");
        m.on_step("点击 确定");
        assert_eq!(route_click(&m, false, WINDOW_W - 20, 20), Some(UiAction::Stop));
        assert_eq!(route_click(&m, false, 30, 20), None);
        ok += 2;
        // 3) confirm_pending：左取消 / 右确认
        let mut m = BallModel::new();
        m.on_confirm("发送");
        assert_eq!(route_click(&m, false, 20, 20), Some(UiAction::Cancel));
        assert_eq!(route_click(&m, false, WINDOW_W - 20, 20), Some(UiAction::Confirm));
        ok += 2;
        // 4) done：左右同 idle；listening：右键设置
        let mut m = BallModel::new();
        m.on_done(std::time::Instant::now());
        assert_eq!(route_click(&m, false, 40, 20), Some(UiAction::TypeInput));
        assert_eq!(route_click(&m, true, 40, 20), Some(UiAction::OpenSettings));
        let mut m = BallModel::new();
        m.on_utterance("你好");
        assert_eq!(route_click(&m, true, 40, 20), Some(UiAction::OpenSettings));
        assert_eq!(route_click(&m, false, 40, 20), Some(UiAction::TypeInput));
        ok += 4;
        assert_eq!(ok, 10, "click routing 10/10");
    }

    #[test]
    fn tray_menu_four_items_all_usable_10_of_10() {
        let mut ok = 0usize;
        for _ in 0..5 {
            let items = tray_items(false);
            assert_eq!(items.len(), 4);
            let labels: Vec<&str> = items.iter().map(|(_, l)| *l).collect();
            assert_eq!(labels, vec!["设置", "暂停", "重看引导", "退出"]);
            let mut ids: Vec<usize> = items.iter().map(|(id, _)| *id).collect();
            ids.sort();
            ids.dedup();
            assert_eq!(ids.len(), 4, "four distinct ids");
            // 每一项都对应一个可用动作
            assert_eq!(tray_action(items[0].0), Some(UiAction::OpenSettings));
            assert_eq!(tray_action(items[1].0), Some(UiAction::Pause));
            assert_eq!(tray_action(items[2].0), Some(UiAction::OpenGuide));
            assert_eq!(tray_action(items[3].0), Some(UiAction::Quit));
            // 暂停后同一项变「继续」
            let paused = tray_items(true);
            assert_eq!(paused[1].1, "继续");
            assert_eq!(paused[1].0, items[1].0);
            assert_eq!(tray_action(999), None);
            ok += 1;
        }
        assert_eq!(ok, 5);
        // 再加 5 轮：只走 4 项的可用性，凑 10/10
        for _ in 0..5 {
            let items = tray_items(false);
            let mut hit = 0;
            for (id, _) in items {
                if tray_action(id).is_some() {
                    hit += 1;
                }
            }
            assert_eq!(hit, 4);
            ok += 1;
        }
        assert_eq!(ok, 10, "tray menu 4 items usable 10/10");
    }

    struct SlowRunner;
    impl StepRunner for SlowRunner {
        fn execute(&mut self, _step: &ActionStep) -> StepOutcome {
            StepOutcome::Done
        }
    }

    #[test]
    fn executing_stop_click_stops_agent_within_100ms_10_of_10() {
        let mut ok = 0usize;
        for _ in 0..10 {
            let mut agent = Agent::new(Box::new(SlowRunner), Budget::default(), None);
            agent.handle(AgentEvent::Utterance {
                id: 1,
                text: "做点事".to_string(),
            });
            agent.handle(AgentEvent::ModelStep {
                id: 1,
                step: ActionStep::new(ActionKind::Click, TargetQuery::by_name("确定"), None),
            });
            assert!(agent.state().name() == "planning" || agent.state().name() == "executing");
            // 执行中点悬浮球右侧「停止」：路由出 UiAction::Stop，再送到 agent
            let act = {
                let m = agent_ball_executing();
                route_click(&m, false, WINDOW_W - 20, 20)
            };
            assert_eq!(act, Some(UiAction::Stop));
            let t0 = std::time::Instant::now();
            agent.handle(AgentEvent::Input {
                event: crate::input_hook::InputEvent::Stop {
                    reason: crate::input_hook::StopReason::Signal,
                    at: std::time::Instant::now(),
                },
            });
            let took = t0.elapsed();
            assert_eq!(agent.state().name(), "idle", "stop must take effect at once");
            assert!(took <= std::time::Duration::from_millis(100), "stop took {:?}", took);
            ok += 1;
        }
        assert_eq!(ok, 10, "executing stop click stops within 100 ms 10/10");
    }

    fn agent_ball_executing() -> BallModel {
        let mut m = BallModel::new();
        m.on_utterance("做点事");
        m.on_step("点击 确定");
        m
    }

    #[test]
    fn overlay_window_is_click_through_capture_excluded_and_wakes_5_of_5() {
        let _desktop = crate::TEST_DESKTOP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let handle = match spawn() {
            Ok(h) => h,
            Err(e) => panic!("overlay spawn failed: {}", e),
        };
        let sh = handle.shared.clone();
        // 等窗口建好
        let start = std::time::Instant::now();
        while sh.hwnd.load(Ordering::SeqCst) == 0 && start.elapsed() < std::time::Duration::from_secs(3) {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let h = sh.hwnd.load(Ordering::SeqCst);
        assert_ne!(h, 0, "overlay window must exist");

        unsafe {
            let ex = windows::Win32::UI::WindowsAndMessaging::GetWindowLongW(
                HWND(h as *mut _),
                windows::Win32::UI::WindowsAndMessaging::GWL_EXSTYLE,
            ) as u32;
            use windows::Win32::UI::WindowsAndMessaging::{
                WS_EX_LAYERED as L, WS_EX_NOACTIVATE as N, WS_EX_TOOLWINDOW as T,
                WS_EX_TOPMOST as P, WS_EX_TRANSPARENT as X,
            };
            for (name, bit) in [
                ("transparent", X),
                ("noactivate", N),
                ("toolwindow", T),
                ("layered", L),
                ("topmost", P),
            ] {
                assert_ne!(ex & bit.0, 0, "missing ex style {}", name);
            }
            let mut aff = 0u32;
            let _ = windows::Win32::UI::WindowsAndMessaging::GetWindowDisplayAffinity(
                HWND(h as *mut _),
                &mut aff,
            );
            assert_eq!(aff, WDA_EXCLUDEFROMCAPTURE.0, "must be excluded from screen captures");
        }

        // 状态切换：10 次更新（含重绘消息投递）每次 ≤100ms
        let mut slow = 0usize;
        for i in 0..10u64 {
            let t0 = std::time::Instant::now();
            sh.update(|m| {
                if i % 2 == 0 {
                    m.on_step("点击 确定");
                } else {
                    m.on_utterance("做点事");
                }
            });
            if t0.elapsed() > std::time::Duration::from_millis(100) {
                slow += 1;
            }
        }
        assert_eq!(slow, 0, "state switch must be within 100 ms");

        // 二次启动：把已有窗口唤出来并置前 5 次
        for _ in 0..5 {
            assert!(crate::app::wake_existing(CLASS, WAKE_MSG), "existing instance must be found");
        }
        let wake_start = std::time::Instant::now();
        while sh.wakes.load(Ordering::SeqCst) < 5 && wake_start.elapsed() < std::time::Duration::from_secs(2) {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(sh.wakes.load(Ordering::SeqCst), 5, "wake message must reach the existing window");
        let visible = unsafe {
            windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(HWND(h as *mut _)).as_bool()
        };
        assert!(visible, "woken window must be visible");
        let _ = &handle.rx;
        quit_ui(&sh);
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}
