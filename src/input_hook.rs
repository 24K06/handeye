//! Low-level mouse and keyboard hooks (WH_MOUSE_LL / WH_KEYBOARD_LL) on their own message-loop
//! thread, plus the pure decision core (`HookCore`) the hook procedures delegate to.
//!
//! Responsibilities:
//!   * watch the real mouse and keyboard;
//!   * while the executor holds a pointer loan, swallow the user's own clicks/wheels and hide
//!     their movement (the lease accumulates it and puts the pointer back afterwards);
//!   * while the executor holds any key down, swallow user keys that would land on our target;
//!   * report "takeover" (user touched mouse or keyboard) and "stop" (Esc pressed twice within
//!     the configured gap, or a direct stop signal) to the executor, never through the model;
//!   * on a stop, let go of every key the executor still holds down, so nothing stays stuck.
//!
//! Synthetic events sent by our own executor carry `INJECT_MAGIC` in `dwExtraInfo` and are
//! ignored by the hooks; real input (and test-injected input) does not carry it.

#![allow(dead_code)] // parts are consumed by T-009 / T-011

use crate::pointer_lease::{Lease, Point, Verdict};
use std::cell::RefCell;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HINSTANCE, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetCursorPos, GetMessageW, PeekMessageW, PostThreadMessageW,
    SetCursorPos, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, KBDLLHOOKSTRUCT,
    MSG, MSLLHOOKSTRUCT, PM_NOREMOVE, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_KEYDOWN, WM_KEYUP,
    WM_LBUTTONDOWN, WM_MBUTTONDOWN, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_QUIT,
    WM_RBUTTONDOWN, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_XBUTTONDOWN,
};

/// Tag embedded in every synthetic event our own executor sends so the hooks ignore it.
pub const INJECT_MAGIC: usize = 0x4845_4E59; // "HENY"

pub const VK_ESCAPE_CODE: u16 = 0x1B;
pub const DEFAULT_ESC_GAP_MS: u64 = 400;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Touch {
    Move,
    Key,
    Click,
    Wheel,
}

impl Touch {
    pub fn name(self) -> &'static str {
        match self {
            Touch::Move => "move",
            Touch::Key => "key",
            Touch::Click => "click",
            Touch::Wheel => "wheel",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopReason {
    /// Esc pressed twice within the configured gap.
    EscDouble,
    /// A direct stop signal from the UI button or another in-process source.
    Signal,
}

impl StopReason {
    pub fn name(self) -> &'static str {
        match self {
            StopReason::EscDouble => "esc_double",
            StopReason::Signal => "signal",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputEvent {
    Takeover { touch: Touch, at: Instant },
    Stop { reason: StopReason, at: Instant },
}

/// 悬浮球与状态条是点击穿透的（窗口带 WS_EX_TRANSPARENT），点击会落到下层窗口；
/// 为了球上的按钮（停止 / 确认 / 取消）和点球打字仍然能用，鼠标钩子顺手把「用户点了屏幕哪一点」
/// 交给这个回调（参数：是否右键, 屏幕 x, 屏幕 y）。它只观察、不吞事件。
pub type UiClickSink = Arc<dyn Fn(bool, i32, i32) + Send + Sync>;

static UI_CLICK: Mutex<Option<UiClickSink>> = Mutex::new(None);

/// 注册 / 取消悬浮球点击回调（overlay::spawn 注册，quit 时清掉）。
pub fn set_ui_click_sink(sink: Option<UiClickSink>) {
    if let Ok(mut g) = UI_CLICK.lock() {
        *g = sink;
    }
}

fn ui_click(right: bool, x: i32, y: i32) {
    let sink = UI_CLICK.lock().ok().and_then(|g| g.clone());
    if let Some(f) = sink {
        f(right, x, y);
    }
}

/// Where the executor gets its input events from. The real hook and test channels both feed this.
pub trait InputFeed: Send {
    fn poll(&mut self) -> Vec<InputEvent>;
}

/// Simple channel-backed feed: works with the real hook and with tests that push events by hand.
pub struct ChannelFeed {
    rx: Receiver<InputEvent>,
}

impl ChannelFeed {
    pub fn new(rx: Receiver<InputEvent>) -> Self {
        Self { rx }
    }
}

impl InputFeed for ChannelFeed {
    fn poll(&mut self) -> Vec<InputEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = self.rx.try_recv() {
            out.push(ev);
        }
        out
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HookConfig {
    /// Two Esc key-downs no further apart than this are a stop request.
    pub esc_gap_ms: u64,
}

impl Default for HookConfig {
    fn default() -> Self {
        Self {
            esc_gap_ms: DEFAULT_ESC_GAP_MS,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MouseDecision {
    pub swallow: bool,
    pub warp: Option<Point>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MouseOutcome {
    pub decision: MouseDecision,
    pub event: Option<InputEvent>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyOutcome {
    pub swallow: bool,
    pub event: Option<InputEvent>,
}

/// Pure decision core: no Win32 calls, so it can be tested offline with simulated events.
pub struct HookCore {
    lease: Arc<Lease>,
    cfg: HookConfig,
    esc_last: Option<Instant>,
}

impl HookCore {
    pub fn new(lease: Arc<Lease>, cfg: HookConfig) -> Self {
        Self {
            lease,
            cfg,
            esc_last: None,
        }
    }

    /// `proposed`: where this event would put the system pointer; `cursor`: where the pointer
    /// actually is right now; `ours`: synthetic event sent by our own executor.
    pub fn on_mouse_move(&mut self, proposed: Point, cursor: Point, ours: bool, now: Instant) -> MouseOutcome {
        if ours {
            return MouseOutcome {
                decision: MouseDecision::default(),
                event: None,
            };
        }
        let d = (proposed.0 - cursor.0, proposed.1 - cursor.1);
        let v: Verdict = self.lease.on_move(d, now);
        MouseOutcome {
            decision: MouseDecision {
                swallow: v.hide,
                warp: v.warp,
            },
            event: Some(InputEvent::Takeover {
                touch: Touch::Move,
                at: now,
            }),
        }
    }

    /// A mouse button press (not `wheel`) or a wheel turn.
    pub fn on_mouse_button(&mut self, ours: bool, wheel: bool, now: Instant) -> MouseOutcome {
        if ours {
            return MouseOutcome {
                decision: MouseDecision::default(),
                event: None,
            };
        }
        let v = if wheel {
            self.lease.on_wheel(now)
        } else {
            self.lease.on_press(now)
        };
        MouseOutcome {
            decision: MouseDecision {
                swallow: v.hide,
                warp: v.warp,
            },
            event: Some(InputEvent::Takeover {
                touch: if wheel { Touch::Wheel } else { Touch::Click },
                at: now,
            }),
        }
    }

    /// `up`: key-up event; `ours`: synthetic event sent by our own executor.
    pub fn on_key(&mut self, vk: u16, up: bool, ours: bool, now: Instant) -> KeyOutcome {
        if ours {
            return KeyOutcome {
                swallow: false,
                event: None,
            };
        }
        self.lease.touch_key(now);
        let swallow = self.lease.keys_held();
        if up {
            return KeyOutcome {
                swallow,
                event: None,
            };
        }
        // Direct stop: two Esc presses within the gap. Never goes through the model, and both
        // the trigger press and the second one are swallowed.
        if vk == VK_ESCAPE_CODE {
            if let Some(prev) = self.esc_last {
                if now.saturating_duration_since(prev).as_millis() as u64 <= self.cfg.esc_gap_ms {
                    self.esc_last = None;
                    return KeyOutcome {
                        swallow: true,
                        event: Some(InputEvent::Stop {
                            reason: StopReason::EscDouble,
                            at: now,
                        }),
                    };
                }
            }
            self.esc_last = Some(now);
        }
        KeyOutcome {
            swallow,
            event: Some(InputEvent::Takeover {
                touch: Touch::Key,
                at: now,
            }),
        }
    }
}

// ---- Win32 plumbing ----

pub fn cursor_point() -> Point {
    let mut p = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut p);
    }
    (p.x, p.y)
}

pub fn set_cursor_point(p: Point) -> bool {
    unsafe { SetCursorPos(p.0, p.1).is_ok() }
}

fn raw_key_up(vk: u16) -> bool {
    let input = INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: windows::Win32::UI::Input::KeyboardAndMouse::INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: 0,
                dwFlags: KEYEVENTF_KEYUP,
                time: 0,
                dwExtraInfo: INJECT_MAGIC,
            },
        },
    };
    unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) == 1 }
}

struct HookShared {
    core: Mutex<HookCore>,
    lease: Arc<Lease>,
    tx: Sender<InputEvent>,
}

thread_local! {
    static HOOK_SHARED: RefCell<Option<Arc<HookShared>>> = RefCell::new(None);
}

fn current_shared() -> Option<Arc<HookShared>> {
    HOOK_SHARED.with(|c| c.borrow().clone())
}

unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code < 0 {
        return CallNextHookEx(None, code, wparam, lparam);
    }
    let Some(shared) = current_shared() else {
        return CallNextHookEx(None, code, wparam, lparam);
    };
    let msg = wparam.0 as u32;
    let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
    let ours = info.dwExtraInfo == INJECT_MAGIC;
    let now = Instant::now();
    let out = match msg {
        WM_MOUSEMOVE => {
            let cursor = cursor_point();
            shared
                .core
                .lock()
                .unwrap()
                .on_mouse_move((info.pt.x, info.pt.y), cursor, ours, now)
        }
        WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN => {
            if !ours && (msg == WM_LBUTTONDOWN || msg == WM_RBUTTONDOWN) {
                // 只观察：点击照样落到下层窗口（球是点击穿透的）。
                ui_click(msg == WM_RBUTTONDOWN, info.pt.x, info.pt.y);
            }
            shared.core.lock().unwrap().on_mouse_button(ours, false, now)
        }
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => shared.core.lock().unwrap().on_mouse_button(ours, true, now),
        _ => return CallNextHookEx(None, code, wparam, lparam),
    };
    if let Some(ev) = out.event {
        let _ = shared.tx.send(ev);
    }
    if let Some(p) = out.decision.warp {
        set_cursor_point(p);
    }
    if out.decision.swallow {
        LRESULT(1)
    } else {
        CallNextHookEx(None, code, wparam, lparam)
    }
}

unsafe extern "system" fn kb_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code < 0 {
        return CallNextHookEx(None, code, wparam, lparam);
    }
    let Some(shared) = current_shared() else {
        return CallNextHookEx(None, code, wparam, lparam);
    };
    let msg = wparam.0 as u32;
    let up = match msg {
        WM_KEYDOWN | WM_SYSKEYDOWN => false,
        WM_KEYUP | WM_SYSKEYUP => true,
        _ => return CallNextHookEx(None, code, wparam, lparam),
    };
    let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
    let ours = info.dwExtraInfo == INJECT_MAGIC;
    let now = Instant::now();
    let out = shared
        .core
        .lock()
        .unwrap()
        .on_key(info.vkCode as u16, up, ours, now);
    if let Some(ev) = out.event {
        if let InputEvent::Stop { .. } = ev {
            // Direct stop: let go of every key we hold before the executor sees the event.
            shared.lease.release_all_keys(&mut |vk| {
                raw_key_up(vk);
            });
        }
        let _ = shared.tx.send(ev);
    }
    if out.swallow {
        LRESULT(1)
    } else {
        CallNextHookEx(None, code, wparam, lparam)
    }
}

/// Running low-level hook pair. Drop or `stop()` unhooks cleanly.
pub struct InputHook {
    rx: Receiver<InputEvent>,
    tid: u32,
    join: Option<JoinHandle<()>>,
}

impl InputHook {
    pub fn start(lease: Arc<Lease>, cfg: HookConfig) -> Result<Self, String> {
        let (tx, rx) = mpsc::channel::<InputEvent>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<u32, String>>();
        let join = thread::Builder::new()
            .name("handeye-input-hook".to_string())
            .spawn(move || {
                let shared = Arc::new(HookShared {
                    core: Mutex::new(HookCore::new(lease.clone(), cfg)),
                    lease,
                    tx,
                });
                HOOK_SHARED.with(|c| {
                    *c.borrow_mut() = Some(shared);
                });
                let tid = unsafe { GetCurrentThreadId() };
                // Make sure the thread has a message queue before reporting ready, otherwise a
                // stop posted right after start could be lost.
                let mut msg = MSG::default();
                unsafe {
                    let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
                }
                let hmod = unsafe { GetModuleHandleW(None).ok() }.map(|m| HINSTANCE(m.0));
                let mouse = unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), hmod, 0) };
                let kb = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(kb_proc), hmod, 0) };
                match (mouse, kb) {
                    (Ok(mh), Ok(kh)) => {
                        let _ = ready_tx.send(Ok(tid));
                        let mut msg = MSG::default();
                        unsafe {
                            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                                let _ = TranslateMessage(&msg);
                                DispatchMessageW(&msg);
                            }
                            let _ = UnhookWindowsHookEx(mh);
                            let _ = UnhookWindowsHookEx(kh);
                        }
                    }
                    (m, k) => {
                        if let Ok(h) = m {
                            unsafe {
                                let _ = UnhookWindowsHookEx(h);
                            }
                        }
                        if let Ok(h) = k {
                            unsafe {
                                let _ = UnhookWindowsHookEx(h);
                            }
                        }
                        let err = format!(
                            "hook_install_failed mouse={:?} keyboard={:?}",
                            m.err().map(|e| e.code().0),
                            k.err().map(|e| e.code().0)
                        );
                        let _ = ready_tx.send(Err(err));
                    }
                }
                HOOK_SHARED.with(|c| {
                    *c.borrow_mut() = None;
                });
            })
            .map_err(|e| format!("hook_thread {}", e))?;

        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(tid)) => Ok(Self {
                rx,
                tid,
                join: Some(join),
            }),
            Ok(Err(e)) => {
                let _ = join.join();
                Err(e)
            }
            Err(_) => Err("hook_init_timeout".to_string()),
        }
    }

    pub fn stop(&mut self) {
        if let Some(join) = self.join.take() {
            unsafe {
                let _ = PostThreadMessageW(self.tid, WM_QUIT, WPARAM(0), LPARAM(0));
            }
            let _ = join.join();
        }
    }
}

impl Drop for InputHook {
    fn drop(&mut self) {
        self.stop();
    }
}

impl InputFeed for InputHook {
    fn poll(&mut self) -> Vec<InputEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = self.rx.try_recv() {
            out.push(ev);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, INPUT_0, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP as KF_UP, MOUSEINPUT,
        MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_MOVE, VK_F24,
    };
    use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};

    fn core() -> (Arc<Lease>, HookCore) {
        let lease = Arc::new(Lease::new());
        let c = HookCore::new(lease.clone(), HookConfig::default());
        (lease, c)
    }

    #[test]
    fn ordinary_user_input_is_reported_and_never_swallowed() {
        let (lease, mut c) = core();
        let t0 = Instant::now();
        let mv = c.on_mouse_move((110, 220), (100, 200), false, t0);
        assert!(!mv.decision.swallow);
        assert_eq!(mv.decision.warp, None);
        assert!(matches!(mv.event, Some(InputEvent::Takeover { touch: Touch::Move, .. })));
        let press = c.on_mouse_button(false, false, t0);
        assert!(!press.decision.swallow);
        assert!(matches!(press.event, Some(InputEvent::Takeover { touch: Touch::Click, .. })));
        let wheel = c.on_mouse_button(false, true, t0);
        assert!(!wheel.decision.swallow);
        assert!(matches!(wheel.event, Some(InputEvent::Takeover { touch: Touch::Wheel, .. })));
        let key = c.on_key(0x41, false, false, t0);
        assert!(!key.swallow);
        assert!(matches!(key.event, Some(InputEvent::Takeover { touch: Touch::Key, .. })));
        assert!(!lease.is_borrowed(t0));
    }

    #[test]
    fn our_own_synthetic_input_is_ignored() {
        let (lease, mut c) = core();
        let t0 = Instant::now();
        lease.begin(|| (10, 10), Duration::from_millis(800), t0);
        for _ in 0..20 {
            let mv = c.on_mouse_move((300, 300), (10, 10), true, t0);
            assert!(!mv.decision.swallow && mv.event.is_none());
            let press = c.on_mouse_button(true, false, t0);
            assert!(!press.decision.swallow && press.event.is_none());
            let key = c.on_key(0x41, false, true, t0);
            assert!(!key.swallow && key.event.is_none());
        }
        assert_eq!(lease.home(), Some((10, 10)));
    }

    #[test]
    fn user_clicks_and_keys_during_a_loan_never_reach_our_target() {
        let (lease, mut c) = core();
        let t0 = Instant::now();
        let mut delivered = 0;
        for i in 0..20 {
            lease.begin(|| (100 + i, 100), Duration::from_millis(800), t0);
            let click = c.on_mouse_button(false, false, t0);
            assert!(click.decision.swallow, "user click must be swallowed");
            assert_eq!(click.decision.warp, None);
            if !click.decision.swallow {
                delivered += 1;
            }
            let wheel = c.on_mouse_button(false, true, t0);
            assert!(wheel.decision.swallow);
            lease.end();
        }
        assert_eq!(delivered, 0);

        // While the executor holds a key down, a user key would land on the same target.
        lease.hold_key(0x11);
        let key = c.on_key(0x41, false, false, t0);
        assert!(key.swallow);
        assert!(matches!(key.event, Some(InputEvent::Takeover { touch: Touch::Key, .. })));
        let up = c.on_key(0x41, true, false, t0);
        assert!(up.swallow);
        lease.release_key(0x11);
        let key_after = c.on_key(0x41, false, false, t0);
        assert!(!key_after.swallow);
    }

    #[test]
    fn double_esc_within_the_gap_is_a_direct_stop() {
        let (lease, mut c) = core();
        let t0 = Instant::now();
        let first = c.on_key(VK_ESCAPE_CODE, false, false, t0);
        assert!(!first.swallow);
        assert!(matches!(first.event, Some(InputEvent::Takeover { touch: Touch::Key, .. })));
        let second = c.on_key(VK_ESCAPE_CODE, false, false, t0 + Duration::from_millis(200));
        assert!(second.swallow);
        assert!(matches!(
            second.event,
            Some(InputEvent::Stop {
                reason: StopReason::EscDouble,
                ..
            })
        ));
        // the counter resets: one more Esc is only a takeover
        let third = c.on_key(VK_ESCAPE_CODE, false, false, t0 + Duration::from_millis(250));
        assert!(!third.swallow);
        assert!(matches!(third.event, Some(InputEvent::Takeover { .. })));
        let _ = lease;
    }

    #[test]
    fn two_esc_presses_farther_apart_than_the_gap_do_not_stop() {
        let (_lease, mut c) = core();
        let t0 = Instant::now();
        let a = c.on_key(VK_ESCAPE_CODE, false, false, t0);
        let b = c.on_key(VK_ESCAPE_CODE, false, false, t0 + Duration::from_millis(450));
        assert!(!matches!(b.event, Some(InputEvent::Stop { .. })));
        assert!(matches!(a.event, Some(InputEvent::Takeover { .. })));
        // now b armed the counter, so a press 100ms after b stops
        let d = c.on_key(VK_ESCAPE_CODE, false, false, t0 + Duration::from_millis(550));
        assert!(matches!(d.event, Some(InputEvent::Stop { .. })));
    }

    #[test]
    fn esc_double_releases_held_keys_through_the_lease() {
        let (lease, mut c) = core();
        let t0 = Instant::now();
        lease.hold_key(0x11);
        lease.hold_key(0x43);
        let _ = c.on_key(VK_ESCAPE_CODE, false, false, t0);
        let stop = c.on_key(VK_ESCAPE_CODE, false, false, t0 + Duration::from_millis(100));
        assert!(matches!(stop.event, Some(InputEvent::Stop { .. })));
        assert!(stop.swallow);
        // the hook procedure runs release_all_keys on stop; mirror it here
        let mut ups = Vec::new();
        let n = lease.release_all_keys(&mut |vk| ups.push(vk));
        assert_eq!(n, 2);
        assert_eq!(ups, vec![0x11, 0x43]);
        assert!(lease.held_keys().is_empty());
    }

    // ---- real hook tests (touch the real desktop) ----

    fn raw_input(inputs: &[INPUT]) {
        unsafe {
            let _ = SendInput(inputs, std::mem::size_of::<INPUT>() as i32);
        }
    }

    fn inject_key(vk: u16, up: bool) {
        let input = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(vk),
                    wScan: 0,
                    dwFlags: if up { KF_UP } else { KEYBD_EVENT_FLAGS(0) },
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        raw_input(&[input]);
    }

    fn inject_abs_move(x: i32, y: i32) {
        let (sw, sh) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
        let nx = ((x as i64 * 65535) / (sw.max(2) as i64 - 1)) as i32;
        let ny = ((y as i64 * 65535) / (sh.max(2) as i64 - 1)) as i32;
        let input = INPUT {
            r#type: windows::Win32::UI::Input::KeyboardAndMouse::INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: nx,
                    dy: ny,
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        raw_input(&[input]);
    }

    fn wait_event(hook: &mut InputHook, pred: impl Fn(&InputEvent) -> bool, timeout: Duration) -> Option<InputEvent> {
        let start = Instant::now();
        while start.elapsed() < timeout {
            for ev in hook.poll() {
                if pred(&ev) {
                    return Some(ev);
                }
            }
            thread::sleep(Duration::from_millis(2));
        }
        None
    }

    #[test]
    fn real_hook_reports_double_esc_and_releases_held_keys() {
        let _guard = crate::TEST_DESKTOP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let lease = Arc::new(Lease::new());
        let mut hook = match InputHook::start(lease.clone(), HookConfig::default()) {
            Ok(h) => h,
            Err(e) => panic!("real hook could not start: {}", e),
        };
        // Hold F24 down through our own synthetic path, registered as held on the lease.
        let input = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VK_F24,
                    wScan: 0,
                    dwFlags: KEYBD_EVENT_FLAGS(0),
                    time: 0,
                    dwExtraInfo: INJECT_MAGIC,
                },
            },
        };
        raw_input(&[input]);
        lease.hold_key(VK_F24.0);
        thread::sleep(Duration::from_millis(30));
        let was_down = unsafe { GetAsyncKeyState(VK_F24.0 as i32) < 0 };

        // Inject a real double Esc. The first Esc is passed through (harmless), the second is
        // swallowed and reported as a direct stop.
        inject_key(VK_ESCAPE_CODE, false);
        inject_key(VK_ESCAPE_CODE, true);
        let t0 = Instant::now();
        inject_key(VK_ESCAPE_CODE, false);
        let ev = wait_event(
            &mut hook,
            |e| matches!(e, InputEvent::Stop { reason: StopReason::EscDouble, .. }),
            Duration::from_millis(500),
        );
        let latency = t0.elapsed();
        let stop = ev.expect("double Esc must reach the hook");
        inject_key(VK_ESCAPE_CODE, true);
        match stop {
            InputEvent::Stop { reason, .. } => assert_eq!(reason, StopReason::EscDouble),
            _ => unreachable!(),
        }
        thread::sleep(Duration::from_millis(20));
        let still_down = unsafe { GetAsyncKeyState(VK_F24.0 as i32) < 0 };
        let held_left = lease.held_keys();
        hook.stop();
        if was_down {
            assert!(!still_down, "held key must be released on stop");
        }
        assert!(held_left.is_empty(), "lease must have no held keys after stop");
        assert!(latency <= Duration::from_millis(200), "stop latency too high: {:?}", latency);
    }

    #[test]
    fn real_hook_hides_user_movement_during_a_loan_and_returns_the_pointer() {
        let _guard = crate::TEST_DESKTOP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let lease = Arc::new(Lease::new());
        let mut hook = match InputHook::start(lease.clone(), HookConfig::default()) {
            Ok(h) => h,
            Err(e) => panic!("real hook could not start: {}", e),
        };
        let orig = cursor_point();
        // Target somewhere safe on the primary screen.
        let target = ((orig.0 + 120).clamp(20, 1800), (orig.1 + 60).clamp(20, 900));
        let now = Instant::now();
        let home0 = lease.begin(|| orig, Duration::from_millis(2000), now);
        assert_eq!(home0, orig);
        // Move the system pointer to the target the way the executor does.
        assert!(set_cursor_point(target));
        thread::sleep(Duration::from_millis(20));

        // Inject a real user move to an absolute point A. While the loan is active the hook must
        // swallow it (pointer stays at the target) and add (A - target) into home.
        let a = ((target.0 + 33).min(1900), (target.1 + 17).min(1000));
        inject_abs_move(a.0, a.1);
        thread::sleep(Duration::from_millis(60));
        let cursor_during = cursor_point();
        // The pointer must not have followed the user to A.
        assert!(
            (cursor_during.0 - target.0).abs() <= 2 && (cursor_during.1 - target.1).abs() <= 2,
            "cursor followed the hidden move: {:?} vs target {:?}",
            cursor_during,
            target
        );
        let returned = lease.end().expect("loan still open");
        let expected = (orig.0 + a.0 - target.0, orig.1 + a.1 - target.1);
        let err_x = (returned.0 - expected.0).abs();
        let err_y = (returned.1 - expected.1).abs();
        // Apply the return like the executor does, then check the real pointer with <= 1 px.
        assert!(set_cursor_point(returned));
        let actual = cursor_point();
        let real_err = (actual.0 - expected.0).abs().max((actual.1 - expected.1).abs());
        hook.stop();
        // restore the user's pointer before asserting
        set_cursor_point(orig);
        assert!(err_x <= 1 && err_y <= 1, "lease error {}:{}", err_x, err_y);
        assert!(real_err <= 1, "pointer back error {}: actual={:?} expected={:?}", real_err, actual, expected);
    }
}
