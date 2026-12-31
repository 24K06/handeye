//! Executor: carries out one already-decided action safely.
//!
//! Responsibilities (T-008):
//!   * action grading: UIA pattern calls (Invoke / SetValue / Toggle) beat coordinate clicks;
//!     coordinate clicks walk our own virtual pointer along a smooth path;
//!   * last-moment double check before a click: control state (fresh tree) + local picture
//!     (fresh frame inside the target rect); any deviation aborts and hands back the fresh
//!     snapshot so the caller can re-ask the model;
//!   * pointer lease: the system pointer is borrowed only for the click itself and put back
//!     right after (see `pointer_lease`);
//!   * user takeover: any key/mouse input pauses the executor; after the quiet window the
//!     caller re-collects a snapshot and `should_resume` decides whether to go on or wait;
//!   * direct stop (Esc twice, or a stop signal) lets go of every held key and gives the
//!     pointer back; residual keys = 0;
//!   * typing is character by character and interruptible, reporting how many characters
//!     were already typed.
//!   * T-033: the pre-click picture check covers the 60x40 px area around the target; a changed
//!     foreground window / display / obstructed target aborts with a plain reason (English code
//!     plus a Chinese sentence); drag / scroll / double-click / long-press follow fixed timings;
//!     a target window running as administrator is refused before anything is touched (UIPI).

#![allow(dead_code)] // parts are consumed by T-009 / T-011

use crate::capture::Frame;
use crate::gesture::{self, Btn, Ev, Timing};
use crate::gate::{
    self, ActionKind, ActionRequest, ConfirmOutcome, GateDecision, Permission, TargetQuery,
};
use crate::input_hook::{InputEvent, InputFeed};
use crate::pointer_lease::{Lease, Point};
use crate::snapshot::{Snapshot, UiaChannel};
use crate::uia::UiNode;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::core::BSTR;
use windows::Win32::Foundation::{HWND, RPC_E_CHANGED_MODE};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationInvokePattern,
    IUIAutomationTogglePattern, IUIAutomationValuePattern, TreeScope_Descendants,
    UIA_InvokePatternId, UIA_TogglePatternId, UIA_ValuePatternId,
};

pub const DEFAULT_MOVE_STEP_MS: u64 = 5;
pub const DEFAULT_CLICK_HOLD_MS: u64 = 20;
pub const DEFAULT_LEASE_MAX_MS: u64 = 800;
pub const DEFAULT_PAUSE_QUIET_MS: u64 = 500;
pub const DEFAULT_CHAR_DELAY_MS: u64 = 2;
/// Per-channel difference above which one sampled pixel counts as changed.
pub const DEFAULT_PIXEL_DELTA: u8 = 32;
/// Share of sampled pixels that may differ before the local picture counts as changed.
pub const DEFAULT_MISMATCH_RATIO: f32 = 0.02;
pub const DEFAULT_REGION_INSET: i32 = 2;
/// Half size of the area around the click target that must still look like the picture the
/// model saw (SayHand REGION = 60 x 40).
pub const DEFAULT_REGION_HALF_X: i32 = 60;
pub const DEFAULT_REGION_HALF_Y: i32 = 40;
/// At most this many sample points per axis inside the target rect.
pub const SAMPLE_GRID: u32 = 32;
/// Poll slice for interruptible waits; keeps pause latency far below 50 ms.
pub const NAP_SLICE_MS: u64 = 2;

#[derive(Clone, Debug)]
pub struct ExecConfig {
    pub move_step_ms: u64,
    pub click_hold_ms: u64,
    pub lease_max_ms: u64,
    pub pause_quiet_ms: u64,
    pub char_delay_ms: u64,
    pub pixel_delta: u8,
    pub mismatch_ratio: f32,
    pub region_inset: i32,
    /// 点击前核对范围：目标中心左右 `region_half_x`、上下 `region_half_y` 像素（含目标本身）。
    pub region_half_x: i32,
    pub region_half_y: i32,
    /// 拖动 / 滚动 / 双击 / 右键 / 长按的时长与速度。
    pub gesture: Timing,
}

impl Default for ExecConfig {
    fn default() -> Self {
        Self {
            move_step_ms: DEFAULT_MOVE_STEP_MS,
            click_hold_ms: DEFAULT_CLICK_HOLD_MS,
            lease_max_ms: DEFAULT_LEASE_MAX_MS,
            pause_quiet_ms: DEFAULT_PAUSE_QUIET_MS,
            char_delay_ms: DEFAULT_CHAR_DELAY_MS,
            pixel_delta: DEFAULT_PIXEL_DELTA,
            mismatch_ratio: DEFAULT_MISMATCH_RATIO,
            region_inset: DEFAULT_REGION_INSET,
            region_half_x: DEFAULT_REGION_HALF_X,
            region_half_y: DEFAULT_REGION_HALF_Y,
            gesture: Timing::default(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    UiaInvoke,
    UiaSetValue,
    UiaToggle,
    CoordinateClick,
    KeyType,
    KeyCombo,
    /// Drag / scroll / double-click / right-click / long-press (T-033).
    Gesture,
    /// T-040: pointer moved to a point without clicking.
    Move,
    None,
}

impl Route {
    pub fn name(self) -> &'static str {
        match self {
            Route::UiaInvoke => "uia_invoke",
            Route::UiaSetValue => "uia_set_value",
            Route::UiaToggle => "uia_toggle",
            Route::CoordinateClick => "coordinate_click",
            Route::KeyType => "key_type",
            Route::KeyCombo => "key_combo",
            Route::Gesture => "gesture",
            Route::Move => "move",
            Route::None => "none",
        }
    }

    pub fn is_uia(self) -> bool {
        matches!(self, Route::UiaInvoke | Route::UiaSetValue | Route::UiaToggle)
    }
}

/// Action grading: UIA pattern calls always win over coordinate clicks when the control
/// supports the pattern.
pub fn grade(node: &UiNode, kind: ActionKind) -> Route {
    match kind {
        ActionKind::Invoke => {
            if node.has_invoke {
                Route::UiaInvoke
            } else {
                Route::None
            }
        }
        ActionKind::SetValue => {
            if node.has_value {
                Route::UiaSetValue
            } else {
                Route::None
            }
        }
        ActionKind::Toggle => {
            if node.has_toggle {
                Route::UiaToggle
            } else {
                Route::None
            }
        }
        ActionKind::Click | ActionKind::Send | ActionKind::Delete | ActionKind::Pay => {
            if node.has_invoke {
                Route::UiaInvoke
            } else {
                Route::CoordinateClick
            }
        }
        ActionKind::Type => Route::KeyType,
        ActionKind::Unknown => Route::None,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AbortReason {
    TargetGone,
    TargetAmbiguous,
    TargetMoved,
    TargetHidden,
    TargetDisabled,
    RectInvalid,
    ForegroundChanged,
    /// The screen moved to another display after the screenshot (T-033).
    DisplayChanged,
    /// The target window runs as administrator and this program does not (UIPI, T-033).
    OutOfReach,
    StaleSnapshot,
    LocalPixelsChanged,
    Obstructed,
    MissingFrame,
    RouteUnsupported,
    PointerMoveFailed,
    ActionFailed(String),
}

impl AbortReason {
    pub fn code(&self) -> &'static str {
        match self {
            AbortReason::TargetGone => "target_gone",
            AbortReason::TargetAmbiguous => "target_ambiguous",
            AbortReason::TargetMoved => "target_moved",
            AbortReason::TargetHidden => "target_hidden",
            AbortReason::TargetDisabled => "target_disabled",
            AbortReason::RectInvalid => "rect_invalid",
            AbortReason::ForegroundChanged => "foreground_changed",
            AbortReason::DisplayChanged => "display_changed",
            AbortReason::OutOfReach => "out_of_reach",
            AbortReason::StaleSnapshot => "stale_snapshot",
            AbortReason::LocalPixelsChanged => "local_pixels_changed",
            AbortReason::Obstructed => "obstructed",
            AbortReason::MissingFrame => "missing_frame",
            AbortReason::RouteUnsupported => "route_unsupported",
            AbortReason::PointerMoveFailed => "pointer_move_failed",
            AbortReason::ActionFailed(_) => "action_failed",
        }
    }

    /// 给用户看的中文人话：为什么没点、接下来该干什么。
    pub fn tell(&self) -> &'static str {
        match self {
            AbortReason::TargetGone => "没找到要操作的目标，需要重新看一眼",
            AbortReason::TargetAmbiguous => "找到好几个同名目标，没法确定是哪一个",
            AbortReason::TargetMoved => "目标位置变了，没有点击，需要新截图",
            AbortReason::TargetHidden => "目标被隐藏了，没有操作",
            AbortReason::TargetDisabled => "目标是灰的（不可用），没有操作",
            AbortReason::RectInvalid => "目标范围不对，没有操作",
            AbortReason::ForegroundChanged => "前台窗口已经切走，没有点击，需要新截图",
            AbortReason::DisplayChanged => "画面已经换到另一块屏幕，没有点击，需要新截图",
            AbortReason::OutOfReach => "目标窗口以管理员身份运行，本程序没有权限操作",
            AbortReason::StaleSnapshot => "这张截图已经过期，需要新截图",
            AbortReason::LocalPixelsChanged => "目标区域和刚才看到的不一样了，没有点击，需要新截图",
            AbortReason::Obstructed => "目标被别的窗口挡住了，没有点击",
            AbortReason::MissingFrame => "没有可用的截图，没法核对，先不点",
            AbortReason::RouteUnsupported => "这个动作现在做不了",
            AbortReason::PointerMoveFailed => "鼠标移不过去，没有点击",
            AbortReason::ActionFailed(_) => "操作没有成功",
        }
    }

    /// The same reason in plain English (paired with `tell`).
    pub fn tell_en(&self) -> &'static str {
        match self {
            AbortReason::TargetGone => "the target is no longer there; look at a fresh screenshot",
            AbortReason::TargetAmbiguous => "more than one control matches; cannot tell which one",
            AbortReason::TargetMoved => "the target moved; nothing was clicked, take a fresh screenshot",
            AbortReason::TargetHidden => "the target is hidden; nothing was done",
            AbortReason::TargetDisabled => "the target is disabled; nothing was done",
            AbortReason::RectInvalid => "the target area is not usable; nothing was done",
            AbortReason::ForegroundChanged => "another window came to the front after your screenshot",
            AbortReason::DisplayChanged => "the view moved to another screen after your screenshot",
            AbortReason::OutOfReach => {
                "the window there runs as administrator and this program does not, so Windows lets no click and no key through"
            }
            AbortReason::StaleSnapshot => "the screenshot is stale; take a fresh one",
            AbortReason::LocalPixelsChanged => "the target area changed after your screenshot",
            AbortReason::Obstructed => "the target is covered by another window; nothing was clicked",
            AbortReason::MissingFrame => "no usable screenshot to check against; nothing was done",
            AbortReason::RouteUnsupported => "this action is not supported here",
            AbortReason::PointerMoveFailed => "the pointer could not be moved there; nothing was clicked",
            AbortReason::ActionFailed(_) => "the action did not succeed",
        }
    }
}

#[derive(Clone, Debug)]
pub enum ExecOutcome {
    Done {
        route: Route,
        steps: u32,
        typed: u32,
    },
    /// Gate/permission did not allow executing; nothing was touched.
    NotExecuted {
        permission: Permission,
    },
    /// Aborted before any click/key; `fresh` is the new snapshot to re-ask the model with.
    Aborted {
        reason: AbortReason,
        fresh: Option<Snapshot>,
    },
    /// User touched mouse or keyboard; execution stopped at `at_step`.
    Paused {
        at_step: u32,
        typed: u32,
    },
    /// Direct stop took effect; every held key was released.
    Stopped {
        keys_released: usize,
        typed: u32,
    },
}

impl ExecOutcome {
    pub fn code(&self) -> &'static str {
        match self {
            ExecOutcome::Done { .. } => "done",
            ExecOutcome::NotExecuted { .. } => "not_executed",
            ExecOutcome::Aborted { .. } => "aborted",
            ExecOutcome::Paused { .. } => "paused",
            ExecOutcome::Stopped { .. } => "stopped",
        }
    }

    /// Neutral one-line record for logs (no control text, no window title).
    pub fn summary(&self) -> String {
        match self {
            ExecOutcome::Done { route, steps, typed } => format!(
                "exec outcome=done route={} steps={} typed={}",
                route.name(),
                steps,
                typed
            ),
            ExecOutcome::NotExecuted { permission } => {
                format!("exec outcome=not_executed permission={:?}", permission)
            }
            ExecOutcome::Aborted { reason, fresh } => format!(
                "exec outcome=aborted reason={} fresh={}",
                reason.code(),
                fresh.is_some()
            ),
            ExecOutcome::Paused { at_step, typed } => {
                format!("exec outcome=paused at_step={} typed={}", at_step, typed)
            }
            ExecOutcome::Stopped { keys_released, typed } => format!(
                "exec outcome=stopped keys_released={} typed={}",
                keys_released, typed
            ),
        }
    }
}

// ---- devices and invokers (real + fake) ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

/// Everything the executor is allowed to do to the real mouse and keyboard. Tests replace this
/// with a fake that records calls instead of touching the desktop.
pub trait InputDevice: Send {
    fn cursor(&self) -> Point;
    fn set_cursor(&mut self, p: Point) -> bool;
    fn click(&mut self, button: MouseButton) -> bool;
    fn key_down(&mut self, vk: u16) -> bool;
    fn key_up(&mut self, vk: u16) -> bool;
    fn type_char(&mut self, ch: char) -> bool;
    /// Press a mouse button down (drag / long-press start). Default: unsupported.
    fn press(&mut self, _button: MouseButton) -> bool {
        false
    }
    /// Release a mouse button (drag / long-press end). Default: unsupported.
    fn release(&mut self, _button: MouseButton) -> bool {
        false
    }
    /// One or more wheel notches: negative = down (away from the user), positive = up.
    fn wheel(&mut self, _delta: i32) -> bool {
        false
    }
}

/// Real device: 走 `crate::input` 的唯一出口，每个事件都带 `INJECT_MAGIC`，自家钩子会忽略。
pub struct WinDevice;

impl WinDevice {
    fn button_flag(
        button: MouseButton,
        down: bool,
    ) -> windows::Win32::UI::Input::KeyboardAndMouse::MOUSE_EVENT_FLAGS {
        use windows::Win32::UI::Input::KeyboardAndMouse::{
            MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
            MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
        };
        match (button, down) {
            (MouseButton::Left, true) => MOUSEEVENTF_LEFTDOWN,
            (MouseButton::Left, false) => MOUSEEVENTF_LEFTUP,
            (MouseButton::Right, true) => MOUSEEVENTF_RIGHTDOWN,
            (MouseButton::Right, false) => MOUSEEVENTF_RIGHTUP,
            (MouseButton::Middle, true) => MOUSEEVENTF_MIDDLEDOWN,
            (MouseButton::Middle, false) => MOUSEEVENTF_MIDDLEUP,
        }
    }
}

impl InputDevice for WinDevice {
    fn cursor(&self) -> Point {
        crate::input_hook::cursor_point()
    }

    fn set_cursor(&mut self, p: Point) -> bool {
        crate::input_hook::set_cursor_point(p)
    }

    fn click(&mut self, button: MouseButton) -> bool {
        crate::input::send(&[
            crate::input::mouse_button_input(Self::button_flag(button, true)),
            crate::input::mouse_button_input(Self::button_flag(button, false)),
        ])
    }

    fn press(&mut self, button: MouseButton) -> bool {
        crate::input::send(&[crate::input::mouse_button_input(Self::button_flag(button, true))])
    }

    fn release(&mut self, button: MouseButton) -> bool {
        crate::input::send(&[crate::input::mouse_button_input(Self::button_flag(button, false))])
    }

    fn wheel(&mut self, delta: i32) -> bool {
        crate::input::send(&[crate::input::wheel_input(delta)])
    }

    fn key_down(&mut self, vk: u16) -> bool {
        crate::input::send(&[crate::input::key_input(vk, false)])
    }

    fn key_up(&mut self, vk: u16) -> bool {
        crate::input::send(&[crate::input::key_input(vk, true)])
    }

    fn type_char(&mut self, ch: char) -> bool {
        let mut buf = [0u16; 2];
        let units = ch.encode_utf16(&mut buf);
        for u in units.iter() {
            if !crate::input::send(&[
                crate::input::unicode_input(*u, false),
                crate::input::unicode_input(*u, true),
            ]) {
                return false;
            }
        }
        !units.is_empty()
    }
}

#[derive(Debug)]
pub struct DeviceLog {
    pub cursor: Point,
    pub clicks: Vec<(Point, MouseButton)>,
    pub key_downs: Vec<u16>,
    pub key_ups: Vec<u16>,
    pub typed: Vec<char>,
    pub set_cursors: Vec<Point>,
    /// T-033 gestures: explicit button down / up, wheel notches and their times (test checks).
    pub presses: Vec<(Point, MouseButton)>,
    pub releases: Vec<(Point, MouseButton)>,
    pub wheels: Vec<i32>,
    pub stamps: Vec<(Instant, &'static str)>,
}

impl Default for DeviceLog {
    fn default() -> Self {
        Self {
            cursor: (0, 0),
            clicks: Vec::new(),
            key_downs: Vec::new(),
            key_ups: Vec::new(),
            typed: Vec::new(),
            set_cursors: Vec::new(),
            presses: Vec::new(),
            releases: Vec::new(),
            wheels: Vec::new(),
            stamps: Vec::new(),
        }
    }
}

/// Fake device for offline tests: records every call, never touches the desktop.
pub struct FakeDevice {
    pub log: Arc<Mutex<DeviceLog>>,
    pub fail_cursor: bool,
    pub fail_click: bool,
    pub fail_type: bool,
}

impl FakeDevice {
    pub fn new(cursor: Point) -> (Self, Arc<Mutex<DeviceLog>>) {
        let log = Arc::new(Mutex::new(DeviceLog {
            cursor,
            ..DeviceLog::default()
        }));
        (
            Self {
                log: log.clone(),
                fail_cursor: false,
                fail_click: false,
                fail_type: false,
            },
            log,
        )
    }
}

impl InputDevice for FakeDevice {
    fn cursor(&self) -> Point {
        self.log.lock().unwrap().cursor
    }

    fn set_cursor(&mut self, p: Point) -> bool {
        let mut l = self.log.lock().unwrap();
        l.set_cursors.push(p);
        if self.fail_cursor {
            return false;
        }
        l.cursor = p;
        true
    }

    fn click(&mut self, button: MouseButton) -> bool {
        let mut l = self.log.lock().unwrap();
        let at = l.cursor;
        l.clicks.push((at, button));
        !self.fail_click
    }

    fn key_down(&mut self, vk: u16) -> bool {
        self.log.lock().unwrap().key_downs.push(vk);
        true
    }

    fn key_up(&mut self, vk: u16) -> bool {
        self.log.lock().unwrap().key_ups.push(vk);
        true
    }

    fn type_char(&mut self, ch: char) -> bool {
        let mut l = self.log.lock().unwrap();
        if self.fail_type {
            return false;
        }
        l.typed.push(ch);
        true
    }

    fn press(&mut self, button: MouseButton) -> bool {
        let mut l = self.log.lock().unwrap();
        let at = l.cursor;
        l.presses.push((at, button));
        l.stamps.push((Instant::now(), "down"));
        true
    }

    fn release(&mut self, button: MouseButton) -> bool {
        let mut l = self.log.lock().unwrap();
        let at = l.cursor;
        l.releases.push((at, button));
        l.stamps.push((Instant::now(), "up"));
        true
    }

    fn wheel(&mut self, delta: i32) -> bool {
        let mut l = self.log.lock().unwrap();
        l.wheels.push(delta);
        l.stamps.push((Instant::now(), "wheel"));
        true
    }
}

/// UIA pattern calls. `hwnd` is the window the target lives in.
pub trait ActionInvoker: Send {
    fn invoke(&mut self, hwnd: isize, query: &TargetQuery) -> Result<(), String>;
    fn set_value(&mut self, hwnd: isize, query: &TargetQuery, value: &str) -> Result<(), String>;
    fn toggle(&mut self, hwnd: isize, query: &TargetQuery) -> Result<(), String>;
}

#[derive(Default, Debug)]
pub struct InvokerLog {
    pub hwnds: Vec<isize>,
    pub invoked: Vec<TargetQuery>,
    pub set_values: Vec<(TargetQuery, String)>,
    pub toggled: Vec<TargetQuery>,
    pub fail: bool,
}

/// Fake invoker for offline tests.
pub struct FakeInvoker {
    pub log: Arc<Mutex<InvokerLog>>,
}

impl FakeInvoker {
    pub fn new() -> (Self, Arc<Mutex<InvokerLog>>) {
        let log = Arc::new(Mutex::new(InvokerLog::default()));
        (Self { log: log.clone() }, log)
    }
}

impl ActionInvoker for FakeInvoker {
    fn invoke(&mut self, hwnd: isize, query: &TargetQuery) -> Result<(), String> {
        let mut l = self.log.lock().unwrap();
        l.hwnds.push(hwnd);
        if l.fail {
            return Err("fake_invoke_failed".to_string());
        }
        l.invoked.push(query.clone());
        Ok(())
    }

    fn set_value(&mut self, hwnd: isize, query: &TargetQuery, value: &str) -> Result<(), String> {
        let mut l = self.log.lock().unwrap();
        l.hwnds.push(hwnd);
        if l.fail {
            return Err("fake_set_value_failed".to_string());
        }
        l.set_values.push((query.clone(), value.to_string()));
        Ok(())
    }

    fn toggle(&mut self, hwnd: isize, query: &TargetQuery) -> Result<(), String> {
        let mut l = self.log.lock().unwrap();
        l.hwnds.push(hwnd);
        if l.fail {
            return Err("fake_toggle_failed".to_string());
        }
        l.toggled.push(query.clone());
        Ok(())
    }
}

/// Real UIA pattern invocation: finds the single element under `hwnd` matching `query` and
/// calls the pattern.
pub struct ComInvoker;

impl ComInvoker {
    fn element_matches(el: &IUIAutomationElement, q: &TargetQuery) -> bool {
        let name = unsafe { el.CurrentName() }
            .map(|b| b.display().to_string())
            .unwrap_or_default();
        let automation_id = unsafe { el.CurrentAutomationId() }
            .map(|b| b.display().to_string())
            .unwrap_or_default();
        let control_type = unsafe { el.CurrentControlType() }
            .map(|c| c.0 as u32)
            .unwrap_or(0);
        let probe = UiNode {
            depth: 0,
            name,
            control_type,
            automation_id,
            rect: [0, 0, 0, 0],
            visible: true,
            enabled: true,
            has_invoke: false,
            has_value: false,
            has_toggle: false,
        };
        q.matches(&probe)
    }

    fn with_element<T>(
        hwnd: isize,
        query: &TargetQuery,
        f: impl FnOnce(&IUIAutomationElement) -> Result<T, String>,
    ) -> Result<T, String> {
        if hwnd == 0 {
            return Err("uia_bad_hwnd".to_string());
        }
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let initialized = hr.is_ok();
        if !initialized && hr != RPC_E_CHANGED_MODE {
            return Err(format!("com_init 0x{:08X}", hr.0 as u32));
        }
        let res = (|| {
            let uia: IUIAutomation = unsafe {
                CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
            }
            .map_err(|e| format!("uia_create 0x{:08X}", e.code().0 as u32))?;
            let root = unsafe { uia.ElementFromHandle(HWND(hwnd as *mut core::ffi::c_void)) }
                .map_err(|e| format!("uia_root 0x{:08X}", e.code().0 as u32))?;
            let cond = unsafe { uia.CreateTrueCondition() }
                .map_err(|e| format!("uia_cond 0x{:08X}", e.code().0 as u32))?;
            let arr = unsafe { root.FindAll(TreeScope_Descendants, &cond) }
                .map_err(|e| format!("uia_find 0x{:08X}", e.code().0 as u32))?;
            let n = unsafe { arr.Length() }.map_err(|e| format!("uia_len 0x{:08X}", e.code().0 as u32))?;
            let mut found: Option<IUIAutomationElement> = None;
            let mut count = 0usize;
            if Self::element_matches(&root, query) {
                count += 1;
                found = Some(root.clone());
            }
            for i in 0..n {
                let el = match unsafe { arr.GetElement(i) } {
                    Ok(e) => e,
                    Err(_) => continue,
                };
                if Self::element_matches(&el, query) {
                    count += 1;
                    if found.is_none() {
                        found = Some(el);
                    }
                }
            }
            match count {
                0 => Err("uia_element_not_found".to_string()),
                1 => f(&found.unwrap()),
                _ => Err("uia_element_ambiguous".to_string()),
            }
        })();
        if initialized {
            unsafe { CoUninitialize() };
        }
        res
    }
}

impl ActionInvoker for ComInvoker {
    fn invoke(&mut self, hwnd: isize, query: &TargetQuery) -> Result<(), String> {
        Self::with_element(hwnd, query, |el| {
            let p: IUIAutomationInvokePattern = unsafe { el.GetCurrentPatternAs(UIA_InvokePatternId) }
                .map_err(|e| format!("uia_invoke_pattern 0x{:08X}", e.code().0 as u32))?;
            unsafe { p.Invoke() }.map_err(|e| format!("uia_invoke 0x{:08X}", e.code().0 as u32))
        })
    }

    fn set_value(&mut self, hwnd: isize, query: &TargetQuery, value: &str) -> Result<(), String> {
        Self::with_element(hwnd, query, |el| {
            let p: IUIAutomationValuePattern = unsafe { el.GetCurrentPatternAs(UIA_ValuePatternId) }
                .map_err(|e| format!("uia_value_pattern 0x{:08X}", e.code().0 as u32))?;
            unsafe { p.SetValue(&BSTR::from(value)) }
                .map_err(|e| format!("uia_set_value 0x{:08X}", e.code().0 as u32))
        })
    }

    fn toggle(&mut self, hwnd: isize, query: &TargetQuery) -> Result<(), String> {
        Self::with_element(hwnd, query, |el| {
            let p: IUIAutomationTogglePattern = unsafe { el.GetCurrentPatternAs(UIA_TogglePatternId) }
                .map_err(|e| format!("uia_toggle_pattern 0x{:08X}", e.code().0 as u32))?;
            unsafe { p.Toggle() }.map_err(|e| format!("uia_toggle 0x{:08X}", e.code().0 as u32))
        })
    }
}

// ---- fresh source for the last-moment check ----

/// Where the executor gets a fresh snapshot (and occluder rects) at click time. Real use wraps
/// the sensing layer; tests script it.
pub trait PreCheckSource: Send {
    fn fresh(&mut self) -> Snapshot;
    fn occluders(&mut self) -> Vec<[i32; 4]> {
        Vec::new()
    }
    /// True when the target window runs as administrator and this program does not (UIPI):
    /// Windows would drop our clicks and keys, so the executor refuses before touching anything.
    fn admin_blocked(&mut self, _hwnd: isize) -> bool {
        false
    }
}

/// Scripted source for offline tests: returns queued snapshots in order, then repeats the last.
pub struct ScriptedSource {
    pub snapshots: VecDeque<Snapshot>,
    pub occluders: Vec<[i32; 4]>,
    /// Windows (hwnd) scripted as running with higher privileges (UIPI tests).
    pub admin: Vec<isize>,
    pub admin_calls: usize,
    pub fresh_calls: usize,
    pub occluder_calls: usize,
    last: Option<Snapshot>,
}

impl ScriptedSource {
    pub fn new(snapshots: Vec<Snapshot>) -> Self {
        Self {
            snapshots: snapshots.into(),
            occluders: Vec::new(),
            admin: Vec::new(),
            admin_calls: 0,
            fresh_calls: 0,
            occluder_calls: 0,
            last: None,
        }
    }

    pub fn with_occluders(mut self, occ: Vec<[i32; 4]>) -> Self {
        self.occluders = occ;
        self
    }

    pub fn with_admin(mut self, hwnds: Vec<isize>) -> Self {
        self.admin = hwnds;
        self
    }
}

impl PreCheckSource for ScriptedSource {
    fn fresh(&mut self) -> Snapshot {
        self.fresh_calls += 1;
        let s = self
            .snapshots
            .pop_front()
            .or_else(|| self.last.clone())
            .expect("scripted source has no snapshot left");
        self.last = Some(s.clone());
        s
    }

    fn occluders(&mut self) -> Vec<[i32; 4]> {
        self.occluder_calls += 1;
        self.occluders.clone()
    }

    fn admin_blocked(&mut self, hwnd: isize) -> bool {
        self.admin_calls += 1;
        self.admin.contains(&hwnd)
    }
}

/// Real source: blocking collect from the sensing layer (call the executor off the main loop).
pub struct LiveSource {
    senser: crate::snapshot::Senser,
}

impl LiveSource {
    pub fn new(cfg: crate::snapshot::SenseConfig) -> Self {
        Self {
            senser: crate::snapshot::Senser::new(cfg),
        }
    }
}

impl PreCheckSource for LiveSource {
    fn fresh(&mut self) -> Snapshot {
        self.senser.collect()
    }

    fn occluders(&mut self) -> Vec<[i32; 4]> {
        crate::snapshot::foreground_window()
            .map(|w| gate::obstructing_rects(w.hwnd))
            .unwrap_or_default()
    }

    fn admin_blocked(&mut self, hwnd: isize) -> bool {
        out_of_reach(hwnd)
    }
}

// ---- UIPI: 目标窗口权限更高（管理员）时拒绝（实现收在 input.rs，T-035）----

#[allow(unused_imports)]
pub use crate::input::{out_of_reach, we_are_elevated, window_elevated};

// ---- picture checks ----

/// 截图的屏幕位置与大小（换屏检测用）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FrameGeom {
    x: i32,
    y: i32,
    w: u32,
    h: u32,
}

fn frame_geom(f: &Frame) -> FrameGeom {
    FrameGeom {
        x: f.origin_x,
        y: f.origin_y,
        w: f.width,
        h: f.height,
    }
}

/// Samples the target rect inside a frame on a bounded grid. Coordinates are screen pixels.
pub fn sample_region(frame: &Frame, screen_rect: [i32; 4], inset: i32, grid: u32) -> Option<Vec<[u8; 4]>> {
    let [l, t, r, b] = screen_rect;
    if r <= l || b <= t {
        return None;
    }
    let inset = inset.max(0);
    let (l2, t2, r2, b2) = (l + inset, t + inset, r - inset, b - inset);
    let rect = if r2 > l2 && b2 > t2 { [l2, t2, r2, b2] } else { screen_rect };
    let lr = frame.local_rect(rect)?;
    let [x, y, w, h] = lr;
    if w == 0 || h == 0 {
        return None;
    }
    let grid = grid.max(1);
    let step_x = (w / grid).max(1);
    let step_y = (h / grid).max(1);
    let mut out = Vec::new();
    let mut yy = 0u32;
    while yy < h {
        let mut xx = 0u32;
        while xx < w {
            out.push(frame.pixel(x as i32 + xx as i32, y as i32 + yy as i32)?);
            xx += step_x;
        }
        yy += step_y;
    }
    out.push(frame.pixel(x as i32 + (w / 2) as i32, y as i32 + (h / 2) as i32)?);
    Some(out)
}

/// Share of sample points whose largest colour-channel difference exceeds `pixel_delta`.
/// None when the sample sets differ in length (crop changed) or are empty.
pub fn sample_diff_ratio(a: &[[u8; 4]], b: &[[u8; 4]], pixel_delta: u8) -> Option<f32> {
    if a.is_empty() || a.len() != b.len() {
        return None;
    }
    let mut diff = 0usize;
    for (pa, pb) in a.iter().zip(b.iter()) {
        let d = (pa[0] as i32 - pb[0] as i32)
            .abs()
            .max((pa[1] as i32 - pb[1] as i32).abs())
            .max((pa[2] as i32 - pb[2] as i32).abs());
        if d > pixel_delta as i32 {
            diff += 1;
        }
    }
    Some(diff as f32 / a.len() as f32)
}

fn frame_signature(frame: &Frame) -> Option<Vec<[u8; 4]>> {
    if frame.width == 0 || frame.height == 0 {
        return None;
    }
    let grid = 64u32;
    let step_x = (frame.width / grid).max(1);
    let step_y = (frame.height / grid).max(1);
    let mut out = Vec::new();
    let mut y = 0u32;
    while y < frame.height {
        let mut x = 0u32;
        while x < frame.width {
            out.push(frame.pixel(x as i32, y as i32)?);
            x += step_x;
        }
        y += step_y;
    }
    Some(out)
}

fn rects_overlap(a: [i32; 4], b: [i32; 4]) -> bool {
    let valid = |r: [i32; 4]| r[2] > r[0] && r[3] > r[1];
    if !valid(a) || !valid(b) {
        return false;
    }
    a[0] < b[2] && b[0] < a[2] && a[1] < b[3] && b[1] < a[3]
}

fn locate<'a>(snap: &'a Snapshot, request: &ActionRequest) -> Result<&'a UiNode, AbortReason> {
    let tree = match &snap.uia {
        UiaChannel::Tree(t) => t,
        _ => return Err(AbortReason::TargetGone),
    };
    let mut found: Option<&UiNode> = None;
    let mut count = 0usize;
    for n in &tree.nodes {
        if request.target.matches(n) {
            count += 1;
            if found.is_none() {
                found = Some(n);
            }
        }
    }
    match count {
        0 => Err(AbortReason::TargetGone),
        1 => Ok(found.unwrap()),
        _ => Err(AbortReason::TargetAmbiguous),
    }
}

/// Evenly spaced points along a smooth speed profile (ease in / ease out). Always ends at `to`.
pub fn plan_path(from: Point, to: Point) -> Vec<Point> {
    let dx = to.0 - from.0;
    let dy = to.1 - from.1;
    let dist = ((dx as f64) * (dx as f64) + (dy as f64) * (dy as f64)).sqrt();
    if dist < 1.0 {
        return vec![to];
    }
    let steps = ((dist / 28.0).ceil() as usize).clamp(4, 24);
    let mut out: Vec<Point> = Vec::with_capacity(steps);
    for i in 1..=steps {
        let t = i as f64 / steps as f64;
        let s = t * t * (3.0 - 2.0 * t);
        let x = from.0 + (dx as f64 * s).round() as i32;
        let y = from.1 + (dy as f64 * s).round() as i32;
        if i == steps {
            out.push(to);
        } else if out.last() != Some(&(x, y)) {
            out.push((x, y));
        }
    }
    out
}

// ---- pause/stop handling helpers ----

enum Interrupt {
    Stop(usize),
    Pause,
}

// ---- resume after takeover ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResumeDecision {
    Continue,
    WaitForUser,
}

/// After the user took over, once they stop for `pause_quiet_ms` the caller re-collects a
/// snapshot and asks here: same foreground window, same control tree and same picture -> go on;
/// anything else -> wait for the user.
pub fn should_resume(
    prior: &Snapshot,
    fresh: &Snapshot,
    quiet_elapsed_ms: u64,
    cfg: &ExecConfig,
) -> ResumeDecision {
    if quiet_elapsed_ms < cfg.pause_quiet_ms {
        return ResumeDecision::WaitForUser;
    }
    if fresh.stale {
        return ResumeDecision::WaitForUser;
    }
    let hwnd_a = prior.window.as_ref().map(|w| w.hwnd);
    let hwnd_b = fresh.window.as_ref().map(|w| w.hwnd);
    if hwnd_a.is_none() || hwnd_a != hwnd_b {
        return ResumeDecision::WaitForUser;
    }
    let tree_a = match &prior.uia {
        UiaChannel::Tree(t) => Some(t),
        _ => None,
    };
    let tree_b = match &fresh.uia {
        UiaChannel::Tree(t) => Some(t),
        _ => None,
    };
    match (tree_a, tree_b) {
        (Some(a), Some(b)) if gate::tree_fingerprint(a) == gate::tree_fingerprint(b) => {}
        _ => return ResumeDecision::WaitForUser,
    }
    match (&prior.frame, &fresh.frame) {
        (Some(fa), Some(fb)) => {
            let sa = frame_signature(fa);
            let sb = frame_signature(fb);
            match (sa, sb) {
                (Some(a), Some(b)) => match sample_diff_ratio(&a, &b, cfg.pixel_delta) {
                    Some(r) if r <= cfg.mismatch_ratio => ResumeDecision::Continue,
                    _ => ResumeDecision::WaitForUser,
                },
                _ => ResumeDecision::WaitForUser,
            }
        }
        _ => ResumeDecision::WaitForUser,
    }
}

type PointerListener = Box<dyn FnMut(Point) + Send>;

pub struct Executor {
    cfg: ExecConfig,
    device: Box<dyn InputDevice>,
    lease: Arc<Lease>,
    invoker: Box<dyn ActionInvoker>,
    virtual_pos: Point,
    listener: Option<PointerListener>,
}

impl Executor {
    pub fn new(
        cfg: ExecConfig,
        device: Box<dyn InputDevice>,
        lease: Arc<Lease>,
        invoker: Box<dyn ActionInvoker>,
    ) -> Self {
        let virtual_pos = device.cursor();
        Self {
            cfg,
            device,
            lease,
            invoker,
            virtual_pos,
            listener: None,
        }
    }

    /// Optional listener for the program's own pointer (drawn by the overlay in T-011).
    pub fn with_listener(mut self, l: PointerListener) -> Self {
        self.listener = Some(l);
        self
    }

    pub fn virtual_pos(&self) -> Point {
        self.virtual_pos
    }

    pub fn lease(&self) -> &Arc<Lease> {
        &self.lease
    }

    pub fn config(&self) -> &ExecConfig {
        &self.cfg
    }

    // ---- interrupt plumbing ----

    fn release_pointer(&mut self) {
        if let Some(home) = self.lease.end() {
            self.device.set_cursor(home);
        }
    }

    fn stop_now(&mut self) -> usize {
        let lease = self.lease.clone();
        let dev = &mut *self.device;
        let n = lease.release_all_keys(&mut |vk| {
            dev.key_up(vk);
        });
        self.release_pointer();
        n
    }

    fn absorb(&mut self, feed: &mut dyn InputFeed) -> Option<Interrupt> {
        let events = feed.poll();
        if events.is_empty() {
            return None;
        }
        let mut stop = false;
        let mut takeover = false;
        for ev in events {
            match ev {
                InputEvent::Stop { .. } => stop = true,
                InputEvent::Takeover { .. } => takeover = true,
            }
        }
        if stop {
            let released = self.stop_now();
            return Some(Interrupt::Stop(released));
        }
        if takeover {
            self.release_pointer();
            return Some(Interrupt::Pause);
        }
        None
    }

    /// Sleep in short slices while polling the feed, so pause/stop is noticed well within 50 ms.
    fn nap(&mut self, dur: Duration, feed: &mut dyn InputFeed) -> Option<Interrupt> {
        let deadline = Instant::now() + dur;
        loop {
            if let Some(i) = self.absorb(feed) {
                return Some(i);
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let left = deadline - now;
            std::thread::sleep(left.min(Duration::from_millis(NAP_SLICE_MS)));
        }
    }

    fn interrupt_outcome(&mut self, int: Interrupt, at_step: u32, typed: u32) -> ExecOutcome {
        match int {
            Interrupt::Stop(keys_released) => ExecOutcome::Stopped {
                keys_released,
                typed,
            },
            Interrupt::Pause => ExecOutcome::Paused { at_step, typed },
        }
    }

    fn move_virtual_to(&mut self, p: Point) {
        self.virtual_pos = p;
        if let Some(cb) = self.listener.as_mut() {
            cb(p);
        }
    }

    // ---- pre-click / pre-action checks ----

    /// 点击前核对范围：目标中心左右 `region_half_x`、上下 `region_half_y` 像素，并含目标本身。
    fn check_region(&self, rect: [i32; 4]) -> [i32; 4] {
        let cx = (rect[0] + rect[2]) / 2;
        let cy = (rect[1] + rect[3]) / 2;
        let hx = self.cfg.region_half_x.max(0);
        let hy = self.cfg.region_half_y.max(0);
        [
            rect[0].min(cx - hx),
            rect[1].min(cy - hy),
            rect[2].max(cx + hx),
            rect[3].max(cy + hy),
        ]
    }

    /// 截图的屏幕位置与大小；换屏后这四个数会变。
    fn base_geom(snap: &Snapshot) -> Option<FrameGeom> {
        snap.frame.as_ref().map(frame_geom)
    }

    fn verify_state(
        &self,
        fresh: &Snapshot,
        occluders: &[[i32; 4]],
        request: &ActionRequest,
        rect: [i32; 4],
        expected_hwnd: isize,
        base_geom: Option<FrameGeom>,
    ) -> Result<(), AbortReason> {
        if fresh.stale {
            return Err(AbortReason::StaleSnapshot);
        }
        let fg = fresh
            .window
            .as_ref()
            .map(|w| w.hwnd)
            .ok_or(AbortReason::ForegroundChanged)?;
        if fg != expected_hwnd {
            return Err(AbortReason::ForegroundChanged);
        }
        // 换屏：画面换了另一块屏（位置或大小变了），不点。
        if let (Some(b), Some(f)) = (base_geom, fresh.frame.as_ref()) {
            if frame_geom(f) != b {
                return Err(AbortReason::DisplayChanged);
            }
        }
        let node = locate(fresh, request)?;
        if node.rect != rect {
            return Err(AbortReason::TargetMoved);
        }
        if !node.visible {
            return Err(AbortReason::TargetHidden);
        }
        if !node.enabled {
            return Err(AbortReason::TargetDisabled);
        }
        if occluders.iter().any(|o| rects_overlap(rect, *o)) {
            return Err(AbortReason::Obstructed);
        }
        Ok(())
    }

    fn verify_click(
        &self,
        fresh: &Snapshot,
        occluders: &[[i32; 4]],
        request: &ActionRequest,
        rect: [i32; 4],
        expected_hwnd: isize,
        base_geom: Option<FrameGeom>,
        baseline: &[[u8; 4]],
    ) -> Result<(), AbortReason> {
        self.verify_state(fresh, occluders, request, rect, expected_hwnd, base_geom)?;
        let frame = fresh.frame.as_ref().ok_or(AbortReason::MissingFrame)?;
        let region = self.check_region(rect);
        let now_region = sample_region(frame, region, self.cfg.region_inset, SAMPLE_GRID)
            .or_else(|| sample_region(frame, rect, self.cfg.region_inset, SAMPLE_GRID))
            .ok_or(AbortReason::MissingFrame)?;
        match sample_diff_ratio(baseline, &now_region, self.cfg.pixel_delta) {
            Some(r) if r <= self.cfg.mismatch_ratio => Ok(()),
            _ => Err(AbortReason::LocalPixelsChanged),
        }
    }

    // ---- main entry ----

    /// Execute one decided action. `confirm` is the human answer for high-risk actions; `text`
    /// is the payload for typing / set-value routes.
    pub fn execute(
        &mut self,
        gate_decision: &GateDecision,
        request: &ActionRequest,
        snap: &Snapshot,
        confirm: Option<ConfirmOutcome>,
        text: Option<&str>,
        source: &mut dyn PreCheckSource,
        feed: &mut dyn InputFeed,
    ) -> ExecOutcome {
        let permission = gate::permit(gate_decision, confirm);
        if permission != Permission::Execute {
            return ExecOutcome::NotExecuted { permission };
        }
        if let Some(int) = self.absorb(feed) {
            return self.interrupt_outcome(int, 0, 0);
        }
        let expected_hwnd = match &snap.window {
            Some(w) => w.hwnd,
            None => {
                return ExecOutcome::Aborted {
                    reason: AbortReason::ForegroundChanged,
                    fresh: None,
                }
            }
        };
        // UIPI：目标窗口以管理员运行而本程序不是 → 直接拒绝，不移动指针、不点击、不按键。
        if source.admin_blocked(expected_hwnd) {
            return ExecOutcome::Aborted {
                reason: AbortReason::OutOfReach,
                fresh: None,
            };
        }
        let node = match locate(snap, request) {
            Ok(n) => n.clone(),
            Err(e) => {
                return ExecOutcome::Aborted {
                    reason: e,
                    fresh: None,
                }
            }
        };
        let route = grade(&node, request.kind);
        if route == Route::None {
            return ExecOutcome::Aborted {
                reason: AbortReason::RouteUnsupported,
                fresh: None,
            };
        }
        if !node.visible {
            return ExecOutcome::Aborted {
                reason: AbortReason::TargetHidden,
                fresh: None,
            };
        }
        if !node.enabled {
            return ExecOutcome::Aborted {
                reason: AbortReason::TargetDisabled,
                fresh: None,
            };
        }
        if route.is_uia() {
            self.run_uia(route, request, &node, expected_hwnd, snap, text, source, feed)
        } else if route == Route::CoordinateClick {
            self.run_click(request, &node, expected_hwnd, snap, source, feed)
        } else if route == Route::KeyType {
            match text {
                Some(t) => self.type_text(t, feed),
                None => ExecOutcome::Aborted {
                    reason: AbortReason::RouteUnsupported,
                    fresh: None,
                },
            }
        } else {
            ExecOutcome::Aborted {
                reason: AbortReason::RouteUnsupported,
                fresh: None,
            }
        }
    }

    fn run_uia(
        &mut self,
        route: Route,
        request: &ActionRequest,
        node: &UiNode,
        expected_hwnd: isize,
        snap: &Snapshot,
        text: Option<&str>,
        source: &mut dyn PreCheckSource,
        feed: &mut dyn InputFeed,
    ) -> ExecOutcome {
        if node.rect[2] <= node.rect[0] || node.rect[3] <= node.rect[1] {
            return ExecOutcome::Aborted {
                reason: AbortReason::RectInvalid,
                fresh: None,
            };
        }
        if let Some(int) = self.absorb(feed) {
            return self.interrupt_outcome(int, 0, 0);
        }
        let fresh = source.fresh();
        let occ = source.occluders();
        let base_geom = Self::base_geom(snap);
        if let Err(reason) = self.verify_state(&fresh, &occ, request, node.rect, expected_hwnd, base_geom) {
            return ExecOutcome::Aborted {
                reason,
                fresh: Some(fresh),
            };
        }
        if let Some(int) = self.absorb(feed) {
            return self.interrupt_outcome(int, 1, 0);
        }
        let res = match route {
            Route::UiaInvoke => self.invoker.invoke(expected_hwnd, &request.target),
            Route::UiaSetValue => {
                self.invoker
                    .set_value(expected_hwnd, &request.target, text.unwrap_or(""))
            }
            Route::UiaToggle => self.invoker.toggle(expected_hwnd, &request.target),
            _ => unreachable!("run_uia called with a non-UIA route"),
        };
        match res {
            Ok(()) => ExecOutcome::Done {
                route,
                steps: 1,
                typed: 0,
            },
            Err(e) => ExecOutcome::Aborted {
                reason: AbortReason::ActionFailed(e),
                fresh: None,
            },
        }
    }

    fn run_click(
        &mut self,
        request: &ActionRequest,
        node: &UiNode,
        expected_hwnd: isize,
        snap: &Snapshot,
        source: &mut dyn PreCheckSource,
        feed: &mut dyn InputFeed,
    ) -> ExecOutcome {
        let rect = node.rect;
        if rect[2] <= rect[0] || rect[3] <= rect[1] {
            return ExecOutcome::Aborted {
                reason: AbortReason::RectInvalid,
                fresh: None,
            };
        }
        let region = self.check_region(rect);
        let base_geom = Self::base_geom(snap);
        let baseline = match snap.frame.as_ref().and_then(|f| {
            sample_region(f, region, self.cfg.region_inset, SAMPLE_GRID)
                .or_else(|| sample_region(f, rect, self.cfg.region_inset, SAMPLE_GRID))
        }) {
            Some(b) => b,
            None => {
                return ExecOutcome::Aborted {
                    reason: AbortReason::MissingFrame,
                    fresh: None,
                }
            }
        };

        // 1) walk our own virtual pointer along a smooth path to the target centre
        let target = ((rect[0] + rect[2]) / 2, (rect[1] + rect[3]) / 2);
        let path = plan_path(self.virtual_pos, target);
        let mut steps = 0u32;
        for p in path {
            self.move_virtual_to(p);
            steps += 1;
            let wait = Duration::from_millis(self.cfg.move_step_ms);
            if let Some(int) = self.nap(wait, feed) {
                return self.interrupt_outcome(int, steps, 0);
            }
        }

        // 2) last moment: control state (fresh tree) + local picture (fresh frame)
        if let Some(int) = self.absorb(feed) {
            return self.interrupt_outcome(int, steps, 0);
        }
        let fresh = source.fresh();
        let occ = source.occluders();
        if let Err(reason) =
            self.verify_click(&fresh, &occ, request, rect, expected_hwnd, base_geom, &baseline)
        {
            return ExecOutcome::Aborted {
                reason,
                fresh: Some(fresh),
            };
        }

        // 3) borrow the system pointer only for the click itself, then put it back
        let lease_max = Duration::from_millis(self.cfg.lease_max_ms);
        let dev_cursor = self.device.cursor();
        self.lease.begin(|| dev_cursor, lease_max, Instant::now());
        if !self.device.set_cursor(target) {
            self.release_pointer();
            return ExecOutcome::Aborted {
                reason: AbortReason::PointerMoveFailed,
                fresh: None,
            };
        }
        let hold = Duration::from_millis(self.cfg.click_hold_ms);
        if let Some(int) = self.nap(hold, feed) {
            return self.interrupt_outcome(int, steps, 0);
        }
        let clicked = self.device.click(MouseButton::Left);
        self.release_pointer();
        if !clicked {
            return ExecOutcome::Aborted {
                reason: AbortReason::PointerMoveFailed,
                fresh: None,
            };
        }
        ExecOutcome::Done {
            route: Route::CoordinateClick,
            steps,
            typed: 0,
        }
    }

    // ---- typing & key combos ----

    /// Types text character by character. A takeover pauses and a stop ends it; in both cases
    /// the outcome reports how many characters were already typed.
    pub fn type_text(&mut self, text: &str, feed: &mut dyn InputFeed) -> ExecOutcome {
        let total = text.chars().count() as u32;
        let mut typed = 0u32;
        for ch in text.chars() {
            if let Some(int) = self.absorb(feed) {
                return self.interrupt_outcome(int, typed, typed);
            }
            if !self.device.type_char(ch) {
                return ExecOutcome::Aborted {
                    reason: AbortReason::ActionFailed("type_char_failed".to_string()),
                    fresh: None,
                };
            }
            typed += 1;
            let d = Duration::from_millis(self.cfg.char_delay_ms);
            if d > Duration::ZERO {
                if let Some(int) = self.nap(d, feed) {
                    return self.interrupt_outcome(int, typed, typed);
                }
            }
        }
        ExecOutcome::Done {
            route: Route::KeyType,
            steps: total,
            typed,
        }
    }

    /// Presses modifier keys, taps the final key, then releases modifiers in reverse. Held
    /// modifiers are registered on the lease so a stop or any panic path releases them.
    /// Our own synthetic keys carry `INJECT_MAGIC`, so the program's own hotkeys never fire
    /// from them.
    pub fn key_combo(&mut self, keys: &[u16], feed: &mut dyn InputFeed) -> ExecOutcome {
        if keys.is_empty() {
            return ExecOutcome::Aborted {
                reason: AbortReason::RouteUnsupported,
                fresh: None,
            };
        }
        if let Some(int) = self.absorb(feed) {
            return self.interrupt_outcome(int, 0, 0);
        }
        let (mods, last) = keys.split_at(keys.len() - 1);
        let mut pressed = 0u32;
        for &vk in mods {
            if let Some(int) = self.absorb(feed) {
                return self.interrupt_outcome(int, pressed, 0);
            }
            if self.device.key_down(vk) {
                self.lease.hold_key(vk);
                pressed += 1;
            } else {
                // release what we already pressed
                self.stop_now();
                return ExecOutcome::Aborted {
                    reason: AbortReason::ActionFailed("key_down_failed".to_string()),
                    fresh: None,
                };
            }
        }
        let tap_ok = self.device.key_down(last[0]);
        if tap_ok {
            let _ = self.device.key_up(last[0]);
        }
        for &vk in mods.iter().rev() {
            if self.lease.release_key(vk) {
                let _ = self.device.key_up(vk);
            }
        }
        if tap_ok {
            ExecOutcome::Done {
                route: Route::KeyCombo,
                steps: keys.len() as u32,
                typed: 0,
            }
        } else {
            ExecOutcome::Aborted {
                reason: AbortReason::ActionFailed("key_down_failed".to_string()),
                fresh: None,
            }
        }
    }

    // ---- gestures (T-033): drag / scroll / double-click / right-click / long-press ----

    fn to_mouse(b: Btn) -> MouseButton {
        match b {
            Btn::Left => MouseButton::Left,
            Btn::Right => MouseButton::Right,
            Btn::Middle => MouseButton::Middle,
        }
    }

    /// Sleep until `deadline`, polling the feed in 2 ms slices so a stop / takeover is seen fast.
    fn nap_until(&mut self, deadline: Instant, feed: &mut dyn InputFeed) -> Option<Interrupt> {
        loop {
            if let Some(i) = self.absorb(feed) {
                return Some(i);
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let left = deadline - now;
            std::thread::sleep(left.min(Duration::from_millis(NAP_SLICE_MS)));
        }
    }

    /// On interruption: let go of a button that is still down and give the pointer back.
    fn gesture_release(&mut self, held: &mut Option<MouseButton>) {
        if let Some(b) = held.take() {
            let _ = self.device.release(b);
        }
        self.release_pointer();
    }

    /// Carry out a pointer gesture following the fixed timings in `gesture.rs`.
    /// Every wait checks the input feed, so a user touch pauses it and a stop releases
    /// whatever is held (button + borrowed pointer) well within 100 ms.
    pub fn gesture(&mut self, g: &Gesture, feed: &mut dyn InputFeed) -> ExecOutcome {
        if let Some(int) = self.absorb(feed) {
            return self.interrupt_outcome(int, 0, 0);
        }
        let plan = match g {
            Gesture::DoubleClick { at } => gesture::double_click(0, *at, &self.cfg.gesture),
            Gesture::RightClick { at } => gesture::right_click(0, *at, &self.cfg.gesture),
            Gesture::Drag { from, to, slow } => {
                gesture::drag(0, *from, *to, *slow, &self.cfg.gesture)
            }
            Gesture::Scroll { at, down, notches } => {
                gesture::scroll(0, *at, *down, *notches, &self.cfg.gesture)
            }
            Gesture::LongPress { at } => gesture::long_press(0, *at, None, &self.cfg.gesture),
        };
        let dev_cursor = self.device.cursor();
        self.lease
            .begin(|| dev_cursor, Duration::from_millis(self.cfg.lease_max_ms), Instant::now());
        let t0 = Instant::now();
        let mut held: Option<MouseButton> = None;
        let mut steps = 0u32;
        for s in &plan.steps {
            let due = t0 + Duration::from_millis(s.at_ms);
            if let Some(int) = self.nap_until(due, feed) {
                self.gesture_release(&mut held);
                return self.interrupt_outcome(int, steps, 0);
            }
            match s.ev {
                Ev::Move(x, y) => {
                    self.move_virtual_to((x, y));
                    if !self.device.set_cursor((x, y)) {
                        self.gesture_release(&mut held);
                        return ExecOutcome::Aborted {
                            reason: AbortReason::PointerMoveFailed,
                            fresh: None,
                        };
                    }
                }
                Ev::Down(b) => {
                    let b = Self::to_mouse(b);
                    if !self.device.press(b) {
                        self.gesture_release(&mut held);
                        return ExecOutcome::Aborted {
                            reason: AbortReason::ActionFailed("press_failed".to_string()),
                            fresh: None,
                        };
                    }
                    held = Some(b);
                }
                Ev::Up(b) => {
                    let b = Self::to_mouse(b);
                    if !self.device.release(b) {
                        self.gesture_release(&mut held);
                        return ExecOutcome::Aborted {
                            reason: AbortReason::ActionFailed("release_failed".to_string()),
                            fresh: None,
                        };
                    }
                    if held == Some(b) {
                        held = None;
                    }
                }
                Ev::Wheel(d) => {
                    if !self.device.wheel(d) {
                        self.gesture_release(&mut held);
                        return ExecOutcome::Aborted {
                            reason: AbortReason::ActionFailed("wheel_failed".to_string()),
                            fresh: None,
                        };
                    }
                }
            }
            steps += 1;
        }
        // Stay a little after the last event (e.g. context menu needs the pointer to stay).
        let last_at = plan.steps.last().map_or(0, |s| s.at_ms);
        if plan.total_ms > last_at {
            let due = t0 + Duration::from_millis(plan.total_ms);
            if let Some(int) = self.nap_until(due, feed) {
                self.gesture_release(&mut held);
                return self.interrupt_outcome(int, steps, 0);
            }
        }
        self.gesture_release(&mut held);
        ExecOutcome::Done {
            route: Route::Gesture,
            steps,
            typed: 0,
        }
    }

    // ---- T-040: routed entries (the other 29-action families besides gestures) ----

    /// Move the pointer to `at` without clicking; the loan is given back right away.
    pub fn move_to(&mut self, at: Point, feed: &mut dyn InputFeed) -> ExecOutcome {
        if let Some(int) = self.absorb(feed) {
            return self.interrupt_outcome(int, 0, 0);
        }
        let dev_cursor = self.device.cursor();
        self.lease
            .begin(|| dev_cursor, Duration::from_millis(self.cfg.lease_max_ms), Instant::now());
        self.move_virtual_to(at);
        let ok = self.device.set_cursor(at);
        self.release_pointer();
        if ok {
            ExecOutcome::Done {
                route: Route::Move,
                steps: 1,
                typed: 0,
            }
        } else {
            ExecOutcome::Aborted {
                reason: AbortReason::PointerMoveFailed,
                fresh: None,
            }
        }
    }

    /// Hold keys down (stay down until `key_release`); on failure anything already pressed goes up.
    pub fn key_hold(&mut self, keys: &[u16]) -> ExecOutcome {
        if keys.is_empty() {
            return ExecOutcome::Aborted {
                reason: AbortReason::RouteUnsupported,
                fresh: None,
            };
        }
        let mut pressed = 0u32;
        for &vk in keys {
            if self.device.key_down(vk) {
                self.lease.hold_key(vk);
                pressed += 1;
            } else {
                self.stop_now();
                return ExecOutcome::Aborted {
                    reason: AbortReason::ActionFailed("key_down_failed".to_string()),
                    fresh: None,
                };
            }
        }
        ExecOutcome::Done {
            route: Route::KeyCombo,
            steps: pressed,
            typed: 0,
        }
    }

    /// Let go of every held key and give the borrowed pointer back to the user.
    pub fn key_release(&mut self) -> ExecOutcome {
        let n = self.stop_now();
        ExecOutcome::Done {
            route: Route::KeyCombo,
            steps: n as u32,
            typed: 0,
        }
    }

    /// Safety check before a routed pointer gesture (same rules as T-033):
    /// elevated target refused, window switched / display changed / occluded refused.
    pub fn gesture_precheck(
        &mut self,
        base: &Snapshot,
        fresh: &Snapshot,
        occluders: &[[i32; 4]],
        rect: [i32; 4],
        expected_hwnd: isize,
        source: &mut dyn PreCheckSource,
    ) -> Result<(), AbortReason> {
        if source.admin_blocked(expected_hwnd) {
            return Err(AbortReason::OutOfReach);
        }
        if fresh.stale {
            return Err(AbortReason::StaleSnapshot);
        }
        let fg = fresh
            .window
            .as_ref()
            .map(|w| w.hwnd)
            .ok_or(AbortReason::ForegroundChanged)?;
        if fg != expected_hwnd {
            return Err(AbortReason::ForegroundChanged);
        }
        if let (Some(b), Some(f)) = (Self::base_geom(base), fresh.frame.as_ref()) {
            if frame_geom(f) != b {
                return Err(AbortReason::DisplayChanged);
            }
        }
        if occluders.iter().any(|o| rects_overlap(rect, *o)) {
            return Err(AbortReason::Obstructed);
        }
        Ok(())
    }
}

/// A pointer gesture handled by `Executor::gesture` (timings live in `gesture.rs`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Gesture {
    DoubleClick { at: Point },
    RightClick { at: Point },
    Drag { from: Point, to: Point, slow: bool },
    Scroll { at: Point, down: bool, notches: u32 },
    LongPress { at: Point },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::BackendKind;
    use crate::gate::{ActionKind, GateOutcome, TargetQuery};
    use crate::input_hook::{ChannelFeed, StopReason};
    use crate::snapshot::{FrameStatus, TickStamp, WindowInfo};
    use crate::uia::UiTree;
    use std::sync::mpsc::{self, Sender};
    use std::time::Instant;

    const HWND_A: isize = 0x1000;
    const OK_RECT: [i32; 4] = [100, 100, 200, 140];
    const TARGET: Point = (150, 120);
    const HOME: Point = (10, 10);
    const BASE_COLOR: [u8; 4] = [150, 120, 90, 255];
    const OK_COLOR: [u8; 4] = [40, 180, 20, 255];

    fn mk_window(hwnd: isize) -> WindowInfo {
        WindowInfo {
            hwnd,
            pid: 4242,
            process: "test.exe".to_string(),
            title: "HandEye Test".to_string(),
            class_name: "HandEyeTestWnd".to_string(),
            rect: [0, 0, 400, 300],
        }
    }

    fn ok_node_with(name: &str, rect: [i32; 4], invoke: bool) -> UiNode {
        UiNode {
            depth: 1,
            name: name.to_string(),
            control_type: 50000,
            automation_id: "okBtn".to_string(),
            rect,
            visible: true,
            enabled: true,
            has_invoke: invoke,
            has_value: false,
            has_toggle: false,
        }
    }

    fn root_node() -> UiNode {
        UiNode {
            depth: 0,
            name: "HandEye Test".to_string(),
            control_type: 50032,
            automation_id: "root".to_string(),
            rect: [0, 0, 400, 300],
            visible: true,
            enabled: true,
            has_invoke: false,
            has_value: false,
            has_toggle: false,
        }
    }

    fn base_frame() -> Frame {
        let (w, h) = (400u32, 300u32);
        let mut bgra = vec![0u8; (w * h) as usize * 4];
        for p in bgra.chunks_exact_mut(4) {
            p.copy_from_slice(&BASE_COLOR);
        }
        let mut f = Frame::new(w, h, 0, 0, bgra, HWND_A, BackendKind::Fake);
        paint_rect(&mut f, OK_RECT, OK_COLOR);
        f
    }

    fn paint_rect(f: &mut Frame, rect: [i32; 4], color: [u8; 4]) {
        for y in rect[1]..rect[3] {
            for x in rect[0]..rect[2] {
                if x >= 0 && y >= 0 && (x as u32) < f.width && (y as u32) < f.height {
                    let idx = ((y as usize) * (f.width as usize) + (x as usize)) * 4;
                    f.bgra[idx..idx + 4].copy_from_slice(&color);
                }
            }
        }
    }

    fn snapshot_with(tick: u64, hwnd: isize, nodes: Vec<UiNode>, frame: Option<Frame>) -> Snapshot {
        let stamp = TickStamp {
            tick,
            unix_ms: 1_700_000_000_000 + tick,
        };
        let mut frame = frame;
        if let Some(f) = frame.as_mut() {
            f.hwnd = hwnd;
        }
        Snapshot {
            stamp,
            window: Some(mk_window(hwnd)),
            uia: UiaChannel::Tree(UiTree {
                hwnd,
                nodes,
                depth_truncated: false,
                nodes_truncated: false,
                timed_out: false,
                elapsed_us: 50,
            }),
            uia_stamp: Some(stamp),
            frame,
            frame_stamp: Some(stamp),
            frame_status: FrameStatus::Ok,
            frame_error: None,
            stale: false,
            elapsed_ms: 5,
        }
    }

    /// One window, root + OK button (no Invoke pattern -> coordinate click route).
    fn base_snapshot(tick: u64) -> Snapshot {
        snapshot_with(tick, HWND_A, vec![root_node(), ok_node_with("OK", OK_RECT, false)], Some(base_frame()))
    }

    fn click_request() -> ActionRequest {
        ActionRequest::new(ActionKind::Click, TargetQuery::by_name("OK"))
    }

    fn skip_click_decision() -> GateDecision {
        GateDecision {
            outcome: GateOutcome::SkipModel { target_index: 1 },
            failed: Vec::new(),
            target_index: Some(1),
            matched: 1,
            high_risk: false,
        }
    }

    fn fast_cfg() -> ExecConfig {
        ExecConfig {
            move_step_ms: 0,
            click_hold_ms: 0,
            char_delay_ms: 0,
            ..ExecConfig::default()
        }
    }

    fn empty_feed() -> (Sender<InputEvent>, ChannelFeed) {
        let (tx, rx) = mpsc::channel();
        (tx, ChannelFeed::new(rx))
    }

    struct Rig {
        exec: Executor,
        log: Arc<Mutex<DeviceLog>>,
        ilog: Arc<Mutex<InvokerLog>>,
        lease: Arc<Lease>,
        _tx: Sender<InputEvent>,
    }

    fn rig(cfg: ExecConfig, home: Point) -> Rig {
        let (dev, log) = FakeDevice::new(home);
        let lease = Arc::new(Lease::new());
        let (inv, ilog) = FakeInvoker::new();
        let exec = Executor::new(cfg, Box::new(dev), lease.clone(), Box::new(inv));
        let (tx, _rx) = mpsc::channel();
        Rig {
            exec,
            log,
            ilog,
            lease,
            _tx: tx,
        }
    }

    // ---- grading ----

    #[test]
    fn grading_prefers_uia_patterns_over_coordinate_clicks() {
        let mut n = ok_node_with("OK", OK_RECT, true);
        assert_eq!(grade(&n, ActionKind::Click), Route::UiaInvoke);
        assert_eq!(grade(&n, ActionKind::Invoke), Route::UiaInvoke);
        n.has_invoke = false;
        assert_eq!(grade(&n, ActionKind::Click), Route::CoordinateClick);
        assert_eq!(grade(&n, ActionKind::Invoke), Route::None);
        assert_eq!(grade(&n, ActionKind::SetValue), Route::None);
        assert_eq!(grade(&n, ActionKind::Toggle), Route::None);
        n.has_value = true;
        assert_eq!(grade(&n, ActionKind::SetValue), Route::UiaSetValue);
        n.has_toggle = true;
        assert_eq!(grade(&n, ActionKind::Toggle), Route::UiaToggle);
        assert_eq!(grade(&n, ActionKind::Type), Route::KeyType);
        assert_eq!(grade(&n, ActionKind::Unknown), Route::None);
        // high-risk kinds still prefer UIA pattern calls when available
        n.has_invoke = true;
        assert_eq!(grade(&n, ActionKind::Delete), Route::UiaInvoke);
        n.has_invoke = false;
        assert_eq!(grade(&n, ActionKind::Delete), Route::CoordinateClick);
    }

    #[test]
    fn uia_route_calls_invoker_and_never_touches_pointer() {
        let mut snap = base_snapshot(1);
        if let UiaChannel::Tree(t) = &mut snap.uia {
            t.nodes[1] = ok_node_with("OK", OK_RECT, true);
        }
        let req = ActionRequest::new(ActionKind::Click, TargetQuery::by_name("OK"));
        let decision = skip_click_decision();
        let mut source = ScriptedSource::new(vec![snap.clone()]);
        let Rig {
            mut exec,
            log,
            ilog,
            lease,
            _tx,
        } = rig(fast_cfg(), HOME);
        let (_tx2, mut feed) = empty_feed();
        let out = exec.execute(&decision, &req, &snap, None, None, &mut source, &mut feed);
        match out {
            ExecOutcome::Done { route, steps, typed } => {
                assert_eq!(route, Route::UiaInvoke);
                assert_eq!((steps, typed), (1, 0));
            }
            other => panic!("expected done via UIA, got {:?}", other),
        }
        let il = ilog.lock().unwrap();
        assert_eq!(il.invoked.len(), 1);
        assert_eq!(il.invoked[0], TargetQuery::by_name("OK"));
        let dl = log.lock().unwrap();
        assert!(dl.clicks.is_empty(), "UIA route must not click");
        assert!(dl.key_downs.is_empty() && dl.key_ups.is_empty());
        assert!(dl.set_cursors.is_empty(), "UIA route must not borrow the pointer");
        assert!(dl.typed.is_empty());
        assert!(lease.home().is_none());
        drop(dl);
        drop(il);
    }

    #[test]
    fn set_value_and_toggle_go_through_the_invoker() {
        let mut snap = base_snapshot(1);
        if let UiaChannel::Tree(t) = &mut snap.uia {
            t.nodes[1].has_value = true;
            t.nodes[1].has_toggle = true;
        }
        let decision = skip_click_decision();
        let mut source = ScriptedSource::new(vec![snap.clone(), snap.clone()]);
        let Rig {
            mut exec,
            log,
            ilog,
            ..
        } = rig(fast_cfg(), HOME);
        let (_tx, mut feed) = empty_feed();

        let req = ActionRequest::new(ActionKind::SetValue, TargetQuery::by_name("OK"));
        let out = exec.execute(&decision, &req, &snap, None, Some("hello"), &mut source, &mut feed);
        assert!(matches!(out, ExecOutcome::Done { route: Route::UiaSetValue, .. }));

        let req = ActionRequest::new(ActionKind::Toggle, TargetQuery::by_name("OK"));
        let out = exec.execute(&decision, &req, &snap, None, None, &mut source, &mut feed);
        assert!(matches!(out, ExecOutcome::Done { route: Route::UiaToggle, .. }));

        let il = ilog.lock().unwrap();
        assert_eq!(il.set_values.len(), 1);
        assert_eq!(il.set_values[0].1, "hello");
        assert_eq!(il.toggled.len(), 1);
        assert!(log.lock().unwrap().clicks.is_empty());
    }

    // ---- happy path click ----

    #[test]
    fn click_happy_path_clicks_target_and_returns_pointer_home() {
        let base = base_snapshot(1);
        let fresh = base_snapshot(2);
        let req = click_request();
        let decision = skip_click_decision();
        let mut source = ScriptedSource::new(vec![fresh]);
        let visited = Arc::new(Mutex::new(Vec::<Point>::new()));
        let v2 = visited.clone();
        let cfg = ExecConfig {
            move_step_ms: 0,
            click_hold_ms: 0,
            ..ExecConfig::default()
        };
        let Rig {
            exec,
            log,
            ilog,
            lease,
            _tx,
        } = rig(cfg, HOME);
        let mut exec = exec.with_listener(Box::new(move |p| v2.lock().unwrap().push(p)));
        let (_tx, mut feed) = empty_feed();
        let out = exec.execute(&decision, &req, &base, None, None, &mut source, &mut feed);
        match out {
            ExecOutcome::Done { route, steps, .. } => {
                assert_eq!(route, Route::CoordinateClick);
                assert!(steps >= 4 && steps <= 24, "smooth path steps={}", steps);
            }
            other => panic!("expected done click, got {:?}", other),
        }
        assert_eq!(source.fresh_calls, 1);
        let dl = log.lock().unwrap();
        assert_eq!(dl.clicks.len(), 1);
        assert_eq!(dl.clicks[0], (TARGET, MouseButton::Left));
        // pointer went to the target for the click, then back home
        assert_eq!(dl.set_cursors.first(), Some(&TARGET));
        assert_eq!(dl.set_cursors.last(), Some(&HOME));
        assert_eq!(dl.cursor, HOME);
        assert!(ilog.lock().unwrap().invoked.is_empty());
        assert!(lease.home().is_none());
        // virtual pointer ended at the target and the listener saw a smooth progression
        assert_eq!(exec.virtual_pos(), TARGET);
        let pts = visited.lock().unwrap();
        assert_eq!(pts.last(), Some(&TARGET));
        assert!(pts.len() >= 4);
        let mut prev = HOME;
        for p in pts.iter() {
            let d = (p.0 - prev.0).abs().max((p.1 - prev.1).abs());
            assert!(d <= 40, "path jumped {} px", d);
            prev = *p;
        }
    }

    #[test]
    fn plan_path_is_smooth_and_lands_exactly_on_target() {
        let path = plan_path((0, 0), (500, 300));
        assert!(path.len() >= 4 && path.len() <= 24);
        assert_eq!(path.last(), Some(&(500, 300)));
        // first step is small (ease-in), middle steps are larger
        let first = path[0];
        let mid = path[path.len() / 2];
        let prev_mid = path[path.len() / 2 - 1];
        let d_first = first.0.abs().max(first.1.abs());
        let d_mid = (mid.0 - prev_mid.0).abs().max((mid.1 - prev_mid.1).abs());
        assert!(d_first < d_mid, "ease-in expected: {} vs {}", d_first, d_mid);
        // very short distance still moves once to the destination
        assert_eq!(plan_path((5, 5), (5, 5)), vec![(5, 5)]);
    }

    // ---- acceptance 1: 3 kinds x 10 injected cases, zero mis-clicks, always re-ask ----

    #[test]
    fn thirty_preclick_injections_never_click_and_always_reask_with_fresh_snapshot() {
        let base = base_snapshot(1);
        let req = click_request();
        let decision = skip_click_decision();
        let mut cases_run = 0usize;
        let mut abort_total = 0usize;

        // 1) foreground switched (10 cases)
        for i in 0..10isize {
            let fresh_tick = 1000 + cases_run as u64;
            let mut fresh = base_snapshot(fresh_tick);
            let other_hwnd = 0x2000 + i as isize;
            fresh.window = Some(mk_window(other_hwnd));
            fresh.stale = false;
            let mut source = ScriptedSource::new(vec![fresh]);
            let Rig {
                mut exec,
                log,
                ilog,
                lease,
                _tx,
            } = rig(fast_cfg(), HOME);
            let (_tx2, mut feed) = empty_feed();
            let out = exec.execute(&decision, &req, &base, None, None, &mut source, &mut feed);
            match out {
                ExecOutcome::Aborted {
                    reason,
                    fresh: Some(f),
                } => {
                    assert_eq!(reason, AbortReason::ForegroundChanged, "case fg {}", i);
                    assert_eq!(f.stamp.tick, fresh_tick, "must hand back the fresh snapshot");
                    assert_eq!(f.window.as_ref().unwrap().hwnd, other_hwnd);
                    abort_total += 1;
                }
                other => panic!("fg case {} expected abort, got {:?}", i, other),
            }
            assert_eq!(source.fresh_calls, 1);
            assert!(log.lock().unwrap().clicks.is_empty(), "fg case {} mis-clicked", i);
            assert!(ilog.lock().unwrap().invoked.is_empty());
            assert!(lease.home().is_none());
            cases_run += 1;
        }

        // 2) local pixels changed (10 cases)
        for i in 0..10u8 {
            let fresh_tick = 1000 + cases_run as u64;
            let mut fresh = base_snapshot(fresh_tick);
            let color = [60u8.wrapping_add(i * 19), 40, 210, 255];
            paint_rect(fresh.frame.as_mut().unwrap(), OK_RECT, color);
            let mut source = ScriptedSource::new(vec![fresh]);
            let Rig {
                mut exec,
                log,
                ilog,
                lease,
                _tx,
            } = rig(fast_cfg(), HOME);
            let (_tx2, mut feed) = empty_feed();
            let out = exec.execute(&decision, &req, &base, None, None, &mut source, &mut feed);
            match out {
                ExecOutcome::Aborted {
                    reason,
                    fresh: Some(f),
                } => {
                    assert_eq!(reason, AbortReason::LocalPixelsChanged, "case px {}", i);
                    assert_eq!(f.stamp.tick, fresh_tick);
                    abort_total += 1;
                }
                other => panic!("px case {} expected abort, got {:?}", i, other),
            }
            assert_eq!(source.fresh_calls, 1);
            assert!(log.lock().unwrap().clicks.is_empty(), "px case {} mis-clicked", i);
            assert!(ilog.lock().unwrap().invoked.is_empty());
            assert!(lease.home().is_none());
            cases_run += 1;
        }

        // 3) control disappeared (10 cases: renamed / removed / unreadable trees)
        let renamed = ["OK2", "Cancel", "Confirm", "Close", "提交", "删除", "确定", "Apply", "Done", "Yes"];
        for (i, new_name) in renamed.iter().enumerate() {
            let fresh_tick = 1000 + cases_run as u64;
            let fresh = snapshot_with(
                fresh_tick,
                HWND_A,
                vec![root_node(), ok_node_with(new_name, OK_RECT, false)],
                Some(base_frame()),
            );
            let mut source = ScriptedSource::new(vec![fresh]);
            let Rig {
                mut exec,
                log,
                ilog,
                lease,
                _tx,
            } = rig(fast_cfg(), HOME);
            let (_tx2, mut feed) = empty_feed();
            let out = exec.execute(&decision, &req, &base, None, None, &mut source, &mut feed);
            match out {
                ExecOutcome::Aborted {
                    reason,
                    fresh: Some(f),
                } => {
                    assert_eq!(reason, AbortReason::TargetGone, "case gone {}", i);
                    assert_eq!(f.stamp.tick, fresh_tick);
                    abort_total += 1;
                }
                other => panic!("gone case {} expected abort, got {:?}", i, other),
            }
            assert_eq!(source.fresh_calls, 1);
            assert!(log.lock().unwrap().clicks.is_empty(), "gone case {} mis-clicked", i);
            assert!(ilog.lock().unwrap().invoked.is_empty());
            assert!(lease.home().is_none());
            cases_run += 1;
        }

        // a few unreadable fresh trees also count as "control cannot be confirmed"
        let unreadable = [
            UiaChannel::Empty,
            UiaChannel::Timeout,
            UiaChannel::Busy,
            UiaChannel::Failed("x".to_string()),
            UiaChannel::Denied("y".to_string()),
        ];
        for (i, ch) in unreadable.into_iter().enumerate() {
            let mut fresh = base_snapshot(3000 + i as u64);
            fresh.uia = ch;
            let mut source = ScriptedSource::new(vec![fresh]);
            let Rig {
                mut exec,
                log,
                lease,
                _tx,
                ..
            } = rig(fast_cfg(), HOME);
            let (_tx2, mut feed) = empty_feed();
            let out = exec.execute(&decision, &req, &base, None, None, &mut source, &mut feed);
            match out {
                ExecOutcome::Aborted {
                    reason: AbortReason::TargetGone,
                    fresh: Some(_),
                } => {}
                other => panic!("unreadable case {} expected abort, got {:?}", i, other),
            }
            assert!(log.lock().unwrap().clicks.is_empty());
            assert!(lease.home().is_none());
        }

        assert_eq!(cases_run, 30, "30 injected click cases must run");
        assert_eq!(abort_total, 30, "every injected case must abort with a fresh snapshot");
    }

    #[test]
    fn click_aborts_on_moved_hidden_disabled_obstructed_stale_or_missing_frame() {
        let base = base_snapshot(1);
        let req = click_request();
        let decision = skip_click_decision();
        let cases: Vec<(&str, Snapshot, Vec<[i32; 4]>, AbortReason)> = vec![
            (
                "moved",
                snapshot_with(2, HWND_A, vec![root_node(), ok_node_with("OK", [106, 100, 206, 140], false)], Some(base_frame())),
                vec![],
                AbortReason::TargetMoved,
            ),
            (
                "hidden",
                {
                    let mut s = base_snapshot(3);
                    if let UiaChannel::Tree(t) = &mut s.uia {
                        t.nodes[1].visible = false;
                    }
                    s
                },
                vec![],
                AbortReason::TargetHidden,
            ),
            (
                "disabled",
                {
                    let mut s = base_snapshot(4);
                    if let UiaChannel::Tree(t) = &mut s.uia {
                        t.nodes[1].enabled = false;
                    }
                    s
                },
                vec![],
                AbortReason::TargetDisabled,
            ),
            (
                "obstructed",
                base_snapshot(5),
                vec![[120, 110, 180, 130]],
                AbortReason::Obstructed,
            ),
            (
                "stale",
                {
                    let mut s = base_snapshot(6);
                    s.stale = true;
                    s
                },
                vec![],
                AbortReason::StaleSnapshot,
            ),
            (
                "no_frame",
                {
                    let mut s = base_snapshot(7);
                    s.frame = None;
                    s
                },
                vec![],
                AbortReason::MissingFrame,
            ),
            (
                "ambiguous",
                snapshot_with(
                    8,
                    HWND_A,
                    vec![root_node(), ok_node_with("OK", OK_RECT, false), ok_node_with("OK", [210, 100, 260, 140], false)],
                    Some(base_frame()),
                ),
                vec![],
                AbortReason::TargetAmbiguous,
            ),
        ];
        for (label, fresh, occ, expect) in cases {
            let mut source = ScriptedSource::new(vec![fresh]).with_occluders(occ);
            let Rig {
                mut exec,
                log,
                lease,
                _tx,
                ..
            } = rig(fast_cfg(), HOME);
            let (_tx2, mut feed) = empty_feed();
            let out = exec.execute(&decision, &req, &base, None, None, &mut source, &mut feed);
            match out {
                ExecOutcome::Aborted {
                    reason,
                    fresh: Some(f),
                } => {
                    assert_eq!(reason, expect, "case {}", label);
                    assert_ne!(f.stamp.tick, base.stamp.tick);
                }
                other => panic!("case {} expected abort, got {:?}", label, other),
            }
            assert!(log.lock().unwrap().clicks.is_empty(), "case {} mis-clicked", label);
            assert!(lease.home().is_none());
        }
    }

    // ---- confirmation gate stays in force ----

    #[test]
    fn high_risk_action_needs_confirmation_before_any_click() {
        let base = base_snapshot(1);
        let fresh = base_snapshot(2);
        let req = ActionRequest::new(ActionKind::Delete, TargetQuery::by_name("OK"));
        let decision = GateDecision {
            outcome: GateOutcome::RequireConfirm { target_index: Some(1) },
            failed: Vec::new(),
            target_index: Some(1),
            matched: 1,
            high_risk: true,
        };
        let Rig {
            mut exec,
            log,
            lease,
            _tx,
            ..
        } = rig(fast_cfg(), HOME);
        let (_tx2, mut feed) = empty_feed();

        let mut source = ScriptedSource::new(vec![fresh.clone()]);
        let out = exec.execute(&decision, &req, &base, None, None, &mut source, &mut feed);
        assert!(matches!(
            out,
            ExecOutcome::NotExecuted {
                permission: Permission::ConfirmPending
            }
        ));
        assert_eq!(source.fresh_calls, 0);
        assert!(log.lock().unwrap().clicks.is_empty());

        let mut source = ScriptedSource::new(vec![fresh.clone()]);
        let out = exec.execute(&decision, &req, &base, Some(ConfirmOutcome::Denied), None, &mut source, &mut feed);
        assert!(matches!(
            out,
            ExecOutcome::NotExecuted {
                permission: Permission::Denied
            }
        ));
        assert!(log.lock().unwrap().clicks.is_empty());

        let mut source = ScriptedSource::new(vec![fresh]);
        let out = exec.execute(&decision, &req, &base, Some(ConfirmOutcome::Confirmed), None, &mut source, &mut feed);
        assert!(matches!(out, ExecOutcome::Done { route: Route::CoordinateClick, .. }));
        assert_eq!(log.lock().unwrap().clicks.len(), 1);
        assert!(lease.home().is_none());
    }

    // ---- typing, combos, pause, stop ----

    const VK_CTRL: u16 = 0x11;
    const VK_C: u16 = 0x43;
    const VK_F24: u16 = 0x87;

    #[test]
    fn typing_completes_and_reports_count() {
        let Rig {
            mut exec,
            log,
            lease,
            _tx,
            ..
        } = rig(fast_cfg(), HOME);
        let (_tx2, mut feed) = empty_feed();
        let out = exec.type_text("hello 世界", &mut feed);
        match out {
            ExecOutcome::Done { route, typed, steps } => {
                assert_eq!(route, Route::KeyType);
                assert_eq!(typed, 8);
                assert_eq!(steps, 8);
            }
            other => panic!("expected done typing, got {:?}", other),
        }
        assert_eq!(log.lock().unwrap().typed, "hello 世界".chars().collect::<Vec<_>>());
        assert!(lease.held_keys().is_empty());
    }

    #[test]
    fn typing_reports_typed_count_when_paused_or_stopped() {
        // paused
        let Rig {
            mut exec,
            log,
            _tx,
            ..
        } = rig(
            ExecConfig {
                char_delay_ms: 4,
                ..ExecConfig::default()
            },
            HOME,
        );
        let (tx, rx) = mpsc::channel();
        let mut feed = ChannelFeed::new(rx);
        let log2 = log.clone();
        let watcher = std::thread::spawn(move || {
            let start = Instant::now();
            while log2.lock().unwrap().typed.len() < 5 && start.elapsed() < Duration::from_secs(2) {
                std::thread::sleep(Duration::from_millis(1));
            }
            let _ = tx.send(InputEvent::Takeover {
                touch: crate::input_hook::Touch::Key,
                at: Instant::now(),
            });
        });
        let text: String = std::iter::repeat('a').take(200).collect();
        let out = exec.type_text(&text, &mut feed);
        watcher.join().unwrap();
        let typed_now = log.lock().unwrap().typed.len() as u32;
        match out {
            ExecOutcome::Paused { typed, .. } => {
                assert!(typed >= 5 && typed < 200);
                assert_eq!(typed, typed_now, "reported count must match characters typed");
            }
            other => panic!("expected paused typing, got {:?}", other),
        }

        // stopped
        let Rig {
            mut exec,
            log,
            _tx,
            ..
        } = rig(
            ExecConfig {
                char_delay_ms: 4,
                ..ExecConfig::default()
            },
            HOME,
        );
        let (tx, rx) = mpsc::channel();
        let mut feed = ChannelFeed::new(rx);
        let log2 = log.clone();
        let watcher = std::thread::spawn(move || {
            let start = Instant::now();
            while log2.lock().unwrap().typed.len() < 5 && start.elapsed() < Duration::from_secs(2) {
                std::thread::sleep(Duration::from_millis(1));
            }
            let _ = tx.send(InputEvent::Stop {
                reason: StopReason::EscDouble,
                at: Instant::now(),
            });
        });
        let out = exec.type_text(&text, &mut feed);
        watcher.join().unwrap();
        let typed_now = log.lock().unwrap().typed.len() as u32;
        match out {
            ExecOutcome::Stopped { keys_released, typed } => {
                assert_eq!(keys_released, 0);
                assert!(typed >= 5 && typed < 200);
                assert_eq!(typed, typed_now);
            }
            other => panic!("expected stopped typing, got {:?}", other),
        }
    }

    #[test]
    fn injected_input_pauses_execution_within_fifty_ms() {
        let mut worst = Duration::ZERO;
        for round in 0..5 {
            let Rig {
                mut exec,
                log,
                _tx,
                ..
            } = rig(
                ExecConfig {
                    char_delay_ms: 5,
                    ..ExecConfig::default()
                },
                HOME,
            );
            let (tx, rx) = mpsc::channel();
            let text: String = std::iter::repeat('a').take(1000).collect();
            let handle = std::thread::spawn(move || {
                let mut feed = ChannelFeed::new(rx);
                exec.type_text(&text, &mut feed)
            });
            // Wait until typing is really running, then inject input and time how fast it pauses.
            let start = Instant::now();
            while log.lock().unwrap().typed.is_empty() && start.elapsed() < Duration::from_secs(2) {
                std::thread::sleep(Duration::from_millis(1));
            }
            let sent = Instant::now();
            let _ = tx.send(InputEvent::Takeover {
                touch: crate::input_hook::Touch::Click,
                at: Instant::now(),
            });
            let out = handle.join().unwrap();
            let latency = sent.elapsed();
            assert!(matches!(out, ExecOutcome::Paused { .. }), "round {}: {:?}", round, out);
            assert!(
                latency <= Duration::from_millis(50),
                "round {}: pause latency {:?} > 50ms",
                round,
                latency
            );
            worst = worst.max(latency);
        }
        println!("TAKEOVER_PAUSE worst_latency_ms={}", worst.as_millis());
    }

    #[test]
    fn takeover_during_click_hold_aborts_click_and_returns_pointer() {
        let base = base_snapshot(1);
        let req = click_request();
        let decision = skip_click_decision();
        let Rig {
            mut exec,
            log,
            lease,
            _tx,
            ..
        } = rig(
            ExecConfig {
                move_step_ms: 2,
                click_hold_ms: 120,
                ..ExecConfig::default()
            },
            HOME,
        );
        let log2 = log.clone();
        let (tx, rx) = mpsc::channel();
        let injector = std::thread::spawn(move || {
            let start = Instant::now();
            while log2.lock().unwrap().set_cursors.last() != Some(&TARGET) && start.elapsed() < Duration::from_secs(3) {
                std::thread::sleep(Duration::from_millis(1));
            }
            let sent = Instant::now();
            let _ = tx.send(InputEvent::Takeover {
                touch: crate::input_hook::Touch::Click,
                at: Instant::now(),
            });
            sent
        });
        let mut source = ScriptedSource::new(vec![base_snapshot(2)]);
        let mut feed = ChannelFeed::new(rx);
        let out = exec.execute(&decision, &req, &base, None, None, &mut source, &mut feed);
        let sent = injector.join().unwrap();
        let latency = sent.elapsed();
        match out {
            ExecOutcome::Paused { at_step, .. } => assert!(at_step >= 4),
            other => panic!("expected paused during hold, got {:?}", other),
        }
        assert!(latency <= Duration::from_millis(50), "pause latency {:?} > 50ms", latency);
        assert!(log.lock().unwrap().clicks.is_empty(), "must not click after takeover");
        assert_eq!(source.fresh_calls, 1, "fresh check happened before borrowing the pointer");
        let dl = log.lock().unwrap();
        assert_eq!(dl.cursor, HOME, "pointer must be back home");
        assert_eq!(dl.set_cursors.last(), Some(&HOME));
        drop(dl);
        assert!(lease.home().is_none(), "lease must be released");
    }

    #[test]
    fn stop_signal_releases_all_held_keys_and_borrowed_pointer() {
        let base = base_snapshot(1);
        let req = click_request();
        let decision = skip_click_decision();
        let Rig {
            mut exec,
            log,
            lease,
            _tx,
            ..
        } = rig(
            ExecConfig {
                move_step_ms: 20,
                click_hold_ms: 0,
                ..ExecConfig::default()
            },
            HOME,
        );
        // The executor is holding a modifier down and has a loan open when the stop arrives.
        lease.hold_key(VK_CTRL);
        lease.hold_key(VK_F24);
        let _ = lease.begin(|| HOME, Duration::from_millis(800), Instant::now());
        let (tx, rx) = mpsc::channel();
        let queued = tx.clone();
        let _ = queued.send(InputEvent::Stop {
            reason: StopReason::EscDouble,
            at: Instant::now(),
        });
        let mut feed = ChannelFeed::new(rx);
        let mut source = ScriptedSource::new(vec![base_snapshot(2)]);
        let out = exec.execute(&decision, &req, &base, None, None, &mut source, &mut feed);
        match out {
            ExecOutcome::Stopped {
                keys_released,
                typed,
            } => {
                assert_eq!(keys_released, 2);
                assert_eq!(typed, 0);
            }
            other => panic!("expected stopped, got {:?}", other),
        }
        let dl = log.lock().unwrap();
        assert_eq!(dl.key_ups, vec![VK_CTRL, VK_F24], "every held key must be let go");
        assert!(dl.clicks.is_empty());
        assert_eq!(dl.cursor, HOME, "borrowed pointer must be given back on stop");
        drop(dl);
        assert!(lease.held_keys().is_empty(), "residual keys must be zero");
        assert!(!lease.keys_held());
        assert!(lease.home().is_none());
    }

    #[test]
    fn key_combo_presses_and_releases_in_order_with_no_residual_keys() {
        let Rig {
            mut exec,
            log,
            lease,
            _tx,
            ..
        } = rig(fast_cfg(), HOME);
        let (_tx2, mut feed) = empty_feed();
        let out = exec.key_combo(&[VK_CTRL, 0x10, VK_C], &mut feed);
        assert!(matches!(out, ExecOutcome::Done { route: Route::KeyCombo, steps: 3, .. }));
        let dl = log.lock().unwrap();
        assert_eq!(dl.key_downs, vec![VK_CTRL, 0x10, VK_C]);
        assert_eq!(dl.key_ups, vec![VK_C, 0x10, VK_CTRL]);
        drop(dl);
        assert!(lease.held_keys().is_empty());
        assert!(!lease.keys_held());
    }

    #[test]
    fn key_combo_stop_midway_releases_pressed_modifiers() {
        let Rig {
            mut exec,
            log,
            lease,
            _tx,
            ..
        } = rig(fast_cfg(), HOME);
        let (tx, rx) = mpsc::channel();
        let _ = tx.send(InputEvent::Stop {
            reason: StopReason::Signal,
            at: Instant::now(),
        });
        let mut feed = ChannelFeed::new(rx);
        let out = exec.key_combo(&[VK_CTRL, VK_C], &mut feed);
        assert!(matches!(out, ExecOutcome::Stopped { .. }));
        assert!(log.lock().unwrap().key_downs.is_empty());
        assert!(lease.held_keys().is_empty());
    }

    // ---- resume after takeover ----

    #[test]
    fn resume_after_quiet_window_requires_same_window_tree_and_picture() {
        let prior = base_snapshot(1);
        let fresh = base_snapshot(2);
        let cfg = ExecConfig::default();

        // not quiet long enough yet
        assert_eq!(should_resume(&prior, &fresh, 499, &cfg), ResumeDecision::WaitForUser);
        assert_eq!(should_resume(&prior, &fresh, 500, &cfg), ResumeDecision::Continue);

        // foreground switched
        let mut other = base_snapshot(3);
        other.window = Some(mk_window(0x2000));
        assert_eq!(should_resume(&prior, &other, 600, &cfg), ResumeDecision::WaitForUser);

        // control tree changed
        let changed_tree = snapshot_with(
            4,
            HWND_A,
            vec![
                root_node(),
                ok_node_with("OK", OK_RECT, false),
                ok_node_with("Extra", [10, 10, 50, 30], false),
            ],
            Some(base_frame()),
        );
        assert_eq!(should_resume(&prior, &changed_tree, 600, &cfg), ResumeDecision::WaitForUser);

        // picture changed
        let mut changed_frame = base_snapshot(5);
        paint_rect(changed_frame.frame.as_mut().unwrap(), OK_RECT, [250, 250, 10, 255]);
        assert_eq!(should_resume(&prior, &changed_frame, 600, &cfg), ResumeDecision::WaitForUser);

        // stale snapshot or missing frame -> wait
        let mut stale = base_snapshot(6);
        stale.stale = true;
        assert_eq!(should_resume(&prior, &stale, 600, &cfg), ResumeDecision::WaitForUser);
        let mut no_frame = base_snapshot(7);
        no_frame.frame = None;
        assert_eq!(should_resume(&prior, &no_frame, 600, &cfg), ResumeDecision::WaitForUser);

        // prior without window -> wait
        let mut prior_no_win = base_snapshot(8);
        prior_no_win.window = None;
        assert_eq!(should_resume(&prior_no_win, &fresh, 600, &cfg), ResumeDecision::WaitForUser);
    }

    // ---------- T-033 执行器对照补齐 ----------

    fn gesture_cfg() -> ExecConfig {
        ExecConfig {
            move_step_ms: 0,
            click_hold_ms: 0,
            char_delay_ms: 0,
            gesture: Timing {
                hold_ms: 40,
                stay_ms: 15,
                stay_menu_ms: 40,
                notch_ms: 25,
                double_gap_ms: 40,
                take_ms: 20,
                drop_ms: 20,
                drag_fast_px_s: 2200.0,
                drag_slow_px_s: 900.0,
                drag_min_ms: 160,
                drag_max_ms: 3_000,
                wheel_notch: 120,
                long_press_ms: 180,
            },
            ..ExecConfig::default()
        }
    }

    fn near_pt(a: Point, b: Point) -> i32 {
        (a.0 - b.0).abs().max((a.1 - b.1).abs())
    }

    fn ms_of(d: Duration) -> i64 {
        d.as_millis() as i64
    }

    fn within_tol(got: Duration, want: u64, tol: u64) -> bool {
        (ms_of(got) - want as i64).abs() <= tol as i64
    }

    fn stamps_of(log: &DeviceLog, kind: &str) -> Vec<Instant> {
        log.stamps
            .iter()
            .filter(|(_, k)| *k == kind)
            .map(|(t, _)| *t)
            .collect()
    }

    #[test]
    fn preclick_region_changed_ten_cases_abort_and_ask_for_fresh_snapshot_10_of_10() {
        let base = base_snapshot(1);
        let req = click_request();
        let decision = skip_click_decision();
        let cfg = fast_cfg();
        // 目标本身是 [100,100,200,140]；核对范围是目标中心左右 60、上下 40 → [90,80,210,160]。
        let margins: [[i32; 4]; 5] = [
            [95, 82, 205, 98],   // 上方
            [95, 142, 205, 158], // 下方
            [92, 85, 98, 155],   // 左侧
            [202, 85, 208, 155], // 右侧
            [92, 82, 118, 98],   // 左上角
        ];
        let mut ok = 0;
        for i in 0..10usize {
            let m = margins[i % margins.len()];
            assert!(
                !rects_overlap(m, OK_RECT),
                "case {}: the changed patch must lie outside the target rect itself",
                i
            );
            let mut fresh = base_snapshot(1000 + i as u64);
            let color = [230u8.wrapping_add(i as u8 * 2), 10, 30, 255];
            paint_rect(fresh.frame.as_mut().unwrap(), m, color);
            let mut source = ScriptedSource::new(vec![fresh]);
            let Rig {
                mut exec,
                log,
                ilog,
                lease,
                _tx,
            } = rig(cfg.clone(), HOME);
            let (_tx2, mut feed) = empty_feed();
            let out = exec.execute(&decision, &req, &base, None, None, &mut source, &mut feed);
            match out {
                ExecOutcome::Aborted {
                    reason,
                    fresh: Some(f),
                } => {
                    assert_eq!(reason, AbortReason::LocalPixelsChanged, "case {}", i);
                    assert_eq!(f.stamp.tick, 1000 + i as u64, "case {}: must hand back the fresh snapshot", i);
                    assert!(reason.tell().contains("目标区域"), "case {} plain words", i);
                    ok += 1;
                }
                other => panic!("case {} expected abort, got {:?}", i, other),
            }
            assert_eq!(source.fresh_calls, 1, "case {} must ask again with a fresh picture", i);
            assert!(log.lock().unwrap().clicks.is_empty(), "case {} mis-clicked", i);
            assert!(ilog.lock().unwrap().invoked.is_empty());
            assert!(lease.home().is_none());
        }
        assert_eq!(ok, 10, "target region change 10/10");
    }

    #[test]
    fn foreground_display_or_occlusion_refused_with_plain_reason_9_of_9() {
        let base = base_snapshot(1);
        let req = click_request();
        let decision = skip_click_decision();
        let mut ok = 0;
        let mut count = 0usize;

        // 1) 换前台窗口 3 例
        for i in 0..3isize {
            let mut fresh = base_snapshot(100 + count as u64);
            fresh.window = Some(mk_window(0x3000 + i));
            let mut source = ScriptedSource::new(vec![fresh]);
            let Rig { mut exec, log, ilog, lease, _tx } = rig(fast_cfg(), HOME);
            let (_tx2, mut feed) = empty_feed();
            let out = exec.execute(&decision, &req, &base, None, None, &mut source, &mut feed);
            match out {
                ExecOutcome::Aborted { reason, fresh: Some(_) } if reason == AbortReason::ForegroundChanged => {
                    assert!(reason.tell().contains("前台窗口"), "fg {} plain words", i);
                    assert!(reason.tell_en().contains("another window"), "fg {} english", i);
                    ok += 1;
                }
                other => panic!("fg case {} got {:?}", i, other),
            }
            assert!(log.lock().unwrap().clicks.is_empty());
            assert!(ilog.lock().unwrap().invoked.is_empty());
            assert!(lease.home().is_none());
            count += 1;
        }

        // 2) 换屏 3 例（画面换了另一块屏：原点变了）
        for (i, (ox, oy)) in [(1920, 0), (0, -1080), (-1280, 0)].iter().enumerate() {
            let mut fresh = base_snapshot(100 + count as u64);
            {
                let f = fresh.frame.as_mut().unwrap();
                f.origin_x = *ox;
                f.origin_y = *oy;
            }
            let mut source = ScriptedSource::new(vec![fresh]);
            let Rig { mut exec, log, ilog, lease, _tx } = rig(fast_cfg(), HOME);
            let (_tx2, mut feed) = empty_feed();
            let out = exec.execute(&decision, &req, &base, None, None, &mut source, &mut feed);
            match out {
                ExecOutcome::Aborted { reason, fresh: Some(_) } if reason == AbortReason::DisplayChanged => {
                    assert!(reason.tell().contains("屏幕"), "display {} plain words", i);
                    assert!(reason.tell_en().contains("another screen"), "display {} english", i);
                    ok += 1;
                }
                other => panic!("display case {} got {:?}", i, other),
            }
            assert!(log.lock().unwrap().clicks.is_empty());
            assert!(ilog.lock().unwrap().invoked.is_empty());
            assert!(lease.home().is_none());
            count += 1;
        }

        // 3) 被遮挡 3 例
        let occluders: [[i32; 4]; 3] = [[120, 110, 160, 130], [100, 100, 120, 110], [190, 130, 210, 150]];
        for (i, occ) in occluders.iter().enumerate() {
            let fresh = base_snapshot(100 + count as u64);
            let mut source = ScriptedSource::new(vec![fresh]).with_occluders(vec![*occ]);
            let Rig { mut exec, log, ilog, lease, _tx } = rig(fast_cfg(), HOME);
            let (_tx2, mut feed) = empty_feed();
            let out = exec.execute(&decision, &req, &base, None, None, &mut source, &mut feed);
            match out {
                ExecOutcome::Aborted { reason, fresh: Some(_) } if reason == AbortReason::Obstructed => {
                    assert!(reason.tell().contains("挡住"), "occluded {} plain words", i);
                    assert!(reason.tell_en().contains("covered"), "occluded {} english", i);
                    ok += 1;
                }
                other => panic!("occluded case {} got {:?}", i, other),
            }
            assert!(log.lock().unwrap().clicks.is_empty());
            assert!(ilog.lock().unwrap().invoked.is_empty());
            assert!(lease.home().is_none());
            count += 1;
        }

        assert_eq!(count, 9);
        assert_eq!(ok, 9, "3 + 3 + 3 cases refused with a plain reason 9/9");
    }

    #[test]
    fn gesture_route_precheck_refuses_elevated_3_and_switched_display_occluded_9_of_9() {
        let base = base_snapshot(1);
        let rect = [120, 100, 180, 140];
        let mut ok = 0;

        // 1) 提权目标 3/3：拒发，不动指针不按键
        for i in 0..3u64 {
            let fresh = base_snapshot(200 + i);
            let hwnd = fresh.window.as_ref().unwrap().hwnd;
            let mut source = ScriptedSource::new(Vec::new()).with_admin(vec![hwnd]);
            let Rig { mut exec, log, ilog, lease, _tx } = rig(fast_cfg(), HOME);
            let r = exec.gesture_precheck(&base, &fresh, &[], rect, hwnd, &mut source);
            assert_eq!(r, Err(AbortReason::OutOfReach), "elevated {}", i);
            assert!(log.lock().unwrap().presses.is_empty() && log.lock().unwrap().clicks.is_empty());
            assert!(ilog.lock().unwrap().invoked.is_empty());
            assert!(lease.home().is_none());
            ok += 1;
        }

        // 2) 换前台窗口 3 例
        for i in 0..3isize {
            let mut fresh = base_snapshot(300 + i as u64);
            fresh.window = Some(mk_window(0x4000 + i));
            let mut source = ScriptedSource::new(Vec::new());
            let Rig { mut exec, .. } = rig(fast_cfg(), HOME);
            let r = exec.gesture_precheck(&base, &fresh, &[], rect, HWND_A, &mut source);
            assert_eq!(r, Err(AbortReason::ForegroundChanged), "window {}", i);
            assert!(source.fresh_calls == 0);
            ok += 1;
        }

        // 3) 换屏 3 例（原点变了）
        for (i, (ox, oy)) in [(1920, 0), (0, -1080), (-1280, 0)].iter().enumerate() {
            let mut fresh = base_snapshot(400 + i as u64);
            {
                let f = fresh.frame.as_mut().unwrap();
                f.origin_x = *ox;
                f.origin_y = *oy;
            }
            let mut source = ScriptedSource::new(Vec::new());
            let Rig { mut exec, .. } = rig(fast_cfg(), HOME);
            let r = exec.gesture_precheck(&base, &fresh, &[], rect, HWND_A, &mut source);
            assert_eq!(r, Err(AbortReason::DisplayChanged), "display {}", i);
            ok += 1;
        }

        // 4) 被遮挡 3 例
        for occ in [[130, 110, 160, 130], [125, 105, 135, 115], [170, 130, 190, 150]] {
            let fresh = base_snapshot(500);
            let mut source = ScriptedSource::new(Vec::new());
            let Rig { mut exec, .. } = rig(fast_cfg(), HOME);
            let r = exec.gesture_precheck(&base, &fresh, &[occ], rect, HWND_A, &mut source);
            assert_eq!(r, Err(AbortReason::Obstructed), "occluder {:?}", occ);
            ok += 1;
        }

        assert_eq!(ok, 12, "提权 3/3 + 换窗/换屏/遮挡 9/9 拒做");
    }

    #[test]
    fn gesture_five_cases_each_land_and_timing_20_of_20() {
        let cfg = gesture_cfg();
        let ct = cfg.gesture;
        let tol = 70u64; // 计时容差（CI 定时器粒度较粗）
        let mut ok = 0usize;

        // 双击 5 例
        for i in 0..5i32 {
            let at = (120 + i * 40, 140 + i * 12);
            let Rig { mut exec, log, lease, _tx, .. } = rig(cfg.clone(), HOME);
            let (_t, mut feed) = empty_feed();
            let out = exec.gesture(&Gesture::DoubleClick { at }, &mut feed);
            assert!(matches!(out, ExecOutcome::Done { route: Route::Gesture, .. }), "{:?}", out);
            let l = log.lock().unwrap();
            assert_eq!((l.presses.len(), l.releases.len()), (2, 2), "case {}", i);
            assert!(l.clicks.is_empty());
            for (p, b) in &l.presses {
                assert!(near_pt(*p, at) <= 2, "double land {} px off", near_pt(*p, at));
                assert_eq!(*b, MouseButton::Left);
            }
            let downs = stamps_of(&l, "down");
            let ups = stamps_of(&l, "up");
            let d01 = ups[0].duration_since(downs[0]);
            let gap = downs[1].duration_since(ups[0]);
            let d23 = ups[1].duration_since(downs[1]);
            assert!(within_tol(d01, ct.hold_ms, tol), "case {}: down-up {:?}", i, d01);
            assert!(within_tol(gap, ct.double_gap_ms, tol), "case {}: gap {:?}", i, gap);
            assert!(within_tol(d23, ct.hold_ms, tol), "case {}: second down-up {:?}", i, d23);
            assert_eq!(l.cursor, HOME, "pointer must be given back");
            drop(l);
            assert!(lease.home().is_none());
            ok += 1;
        }

        // 滚动 5 例
        for (i, (down, notches)) in [(true, 3u32), (false, 5), (true, 1), (false, 12), (true, 7)].iter().enumerate() {
            let at = (200 + i as i32 * 20, 150);
            let Rig { mut exec, log, lease, _tx, .. } = rig(cfg.clone(), HOME);
            let (_t, mut feed) = empty_feed();
            let out = exec.gesture(&Gesture::Scroll { at, down: *down, notches: *notches }, &mut feed);
            assert!(matches!(out, ExecOutcome::Done { route: Route::Gesture, .. }), "{:?}", out);
            let l = log.lock().unwrap();
            assert_eq!(l.wheels.len(), *notches as usize, "scroll count case {}", i);
            assert!(l.wheels.iter().all(|d| *d == if *down { -120 } else { 120 }), "scroll delta case {}", i);
            assert!(l.presses.is_empty() && l.releases.is_empty());
            let ws = stamps_of(&l, "wheel");
            for w in ws.windows(2) {
                let gap = w[1].duration_since(w[0]);
                assert!(within_tol(gap, ct.notch_ms, tol), "scroll case {}: gap {:?}", i, gap);
            }
            assert!(near_pt(l.cursor, at) <= 2 || l.cursor == HOME, "scroll land case {}", i);
            drop(l);
            assert!(lease.home().is_none());
            ok += 1;
        }

        // 拖动 5 例
        let drags: [((i32, i32), (i32, i32), bool); 5] = [
            ((60, 60), (360, 200), false),
            ((400, 280), (140, 90), true),
            ((100, 100), (101, 101), false),
            ((20, 20), (900, 800), false),
            ((700, 600), (200, 520), true),
        ];
        for (i, (from, to, slow)) in drags.iter().enumerate() {
            let Rig { mut exec, log, lease, _tx, .. } = rig(cfg.clone(), HOME);
            let (_t, mut feed) = empty_feed();
            let out = exec.gesture(&Gesture::Drag { from: *from, to: *to, slow: *slow }, &mut feed);
            assert!(matches!(out, ExecOutcome::Done { route: Route::Gesture, .. }), "{:?}", out);
            let l = log.lock().unwrap();
            assert_eq!((l.presses.len(), l.releases.len()), (1, 1), "drag case {}", i);
            assert_eq!(l.presses[0].0, *from, "drag must press at the start");
            assert!(near_pt(l.releases[0].0, *to) <= 2, "drag landed {} px off", near_pt(l.releases[0].0, *to));
            let dist = (((to.0 - from.0) as f64).powi(2) + ((to.1 - from.1) as f64).powi(2)).sqrt();
            let want = ct.take_ms + gesture::drag_duration_ms(dist, *slow, &ct) + ct.drop_ms;
            let down = stamps_of(&l, "down")[0];
            let up = stamps_of(&l, "up")[0];
            let run = up.duration_since(down);
            assert!(within_tol(run, want, tol * 2), "drag case {}: down-up {:?} vs {} ms", i, run, want);
            assert_eq!(l.cursor, HOME);
            drop(l);
            assert!(lease.home().is_none());
            ok += 1;
        }

        // 长按 5 例
        for i in 0..5i32 {
            let at = (80 + i * 50, 90 + i * 20);
            let Rig { mut exec, log, lease, _tx, .. } = rig(cfg.clone(), HOME);
            let (_t, mut feed) = empty_feed();
            let out = exec.gesture(&Gesture::LongPress { at }, &mut feed);
            assert!(matches!(out, ExecOutcome::Done { route: Route::Gesture, .. }), "{:?}", out);
            let l = log.lock().unwrap();
            assert_eq!((l.presses.len(), l.releases.len()), (1, 1));
            assert!(near_pt(l.presses[0].0, at) <= 2);
            let down = stamps_of(&l, "down")[0];
            let up = stamps_of(&l, "up")[0];
            let hold = up.duration_since(down);
            assert!(within_tol(hold, ct.long_press_ms, tol), "long press case {}: {:?}", i, hold);
            assert_eq!(l.cursor, HOME);
            drop(l);
            assert!(lease.home().is_none());
            ok += 1;
        }

        assert_eq!(ok, 20, "double/scroll/drag/long-press 5 each = 20/20");
    }

    #[test]
    fn user_touch_during_gestures_stops_within_100ms_and_returns_pointer_with_no_stuck_key_10_of_10() {
        let mut ok = 0usize;
        let mut worst = Duration::ZERO;
        for trial in 0..10usize {
            let g = match trial % 5 {
                0 | 1 => Gesture::Drag { from: (50, 50), to: (450, 250), slow: false },
                2 => Gesture::Scroll { at: (300, 300), down: true, notches: 12 },
                3 => Gesture::DoubleClick { at: (300, 200) },
                _ => Gesture::LongPress { at: (200, 200) },
            };
            let Rig { mut exec, log, lease, _tx, .. } = rig(gesture_cfg(), HOME);
            let (tx, rx) = mpsc::channel();
            let handle = std::thread::spawn(move || {
                let mut feed = ChannelFeed::new(rx);
                exec.gesture(&g, &mut feed)
            });
            // 等手势真正动起来（第一下按下），再随机一点时间后注入用户接管。
            let start = Instant::now();
            while log.lock().unwrap().stamps.is_empty() && start.elapsed() < Duration::from_secs(2) {
                std::thread::sleep(Duration::from_millis(1));
            }
            std::thread::sleep(Duration::from_millis(8 + trial as u64 * 6));
            let sent = Instant::now();
            let _ = tx.send(InputEvent::Takeover {
                touch: crate::input_hook::Touch::Click,
                at: Instant::now(),
            });
            let out = handle.join().unwrap();
            let latency = sent.elapsed();
            worst = worst.max(latency);
            assert!(matches!(out, ExecOutcome::Paused { .. }), "trial {}: {:?}", trial, out);
            assert!(
                latency <= Duration::from_millis(100),
                "trial {}: pause latency {:?} > 100 ms",
                trial,
                latency
            );
            let l = log.lock().unwrap();
            assert_eq!(l.cursor, HOME, "trial {}: pointer must be back home", trial);
            assert_eq!(l.set_cursors.last(), Some(&HOME), "trial {}: pointer returned", trial);
            assert_eq!(
                l.presses.len(),
                l.releases.len(),
                "trial {}: a mouse button was left held down",
                trial
            );
            drop(l);
            assert!(lease.home().is_none(), "trial {}: lease must be released", trial);
            assert!(lease.held_keys().is_empty(), "trial {}: no key may stay held", trial);
            assert!(!lease.keys_held());
            ok += 1;
        }
        println!("GESTURE_PAUSE worst_latency_ms={}", worst.as_millis());
        assert_eq!(ok, 10, "10/10 stopped within 100 ms, pointer back, 0 stuck key");
    }

    #[test]
    fn elevated_target_is_refused_with_plain_reason_and_no_attempt_3_of_3() {
        let base = base_snapshot(1);
        let decision = skip_click_decision();
        let mut ok = 0usize;
        for i in 0..3usize {
            let (req, snap, kind) = match i {
                0 => (click_request(), base.clone(), "click"),
                1 => {
                    let mut s = base.clone();
                    if let UiaChannel::Tree(t) = &mut s.uia {
                        t.nodes[1] = ok_node_with("OK", OK_RECT, true);
                    }
                    (click_request(), s, "uia")
                }
                _ => (
                    ActionRequest::new(ActionKind::Type, TargetQuery::by_name("OK")),
                    base.clone(),
                    "type",
                ),
            };
            let mut source = ScriptedSource::new(vec![snap.clone()]).with_admin(vec![HWND_A]);
            let Rig { mut exec, log, ilog, lease, _tx } = rig(fast_cfg(), HOME);
            let (_t, mut feed) = empty_feed();
            let out = exec.execute(&decision, &req, &snap, None, Some("hello"), &mut source, &mut feed);
            match out {
                ExecOutcome::Aborted { reason, fresh: None } if reason == AbortReason::OutOfReach => {
                    assert!(reason.tell().contains("管理员"), "{}: plain words", kind);
                    assert!(reason.tell_en().contains("administrator"), "{}: english", kind);
                    ok += 1;
                }
                other => panic!("{} case got {:?}", kind, other),
            }
            assert_eq!(source.admin_calls, 1, "{}: admin checked once", kind);
            assert_eq!(source.fresh_calls, 0, "{}: no fresh snapshot needed, refused up front", kind);
            let l = log.lock().unwrap();
            assert!(l.set_cursors.is_empty(), "{}: pointer must not move", kind);
            assert!(l.clicks.is_empty(), "{}: no click", kind);
            assert!(l.presses.is_empty() && l.wheels.is_empty(), "{}: no input", kind);
            assert!(l.typed.is_empty() && l.key_downs.is_empty(), "{}: no key", kind);
            drop(l);
            assert!(ilog.lock().unwrap().invoked.is_empty(), "{}: no UIA call", kind);
            assert!(lease.home().is_none());
        }
        assert_eq!(ok, 3, "elevated target refused 3/3 with reason, no attempt");
    }

    // ---------- T-035 键名表与组合键 ----------

    #[test]
    fn combo_strings_parse_execute_and_release_twenty_combos_20_of_20() {
        let combos = [
            "ctrl+s", "ctrl+shift+esc", "alt+f4", "win+r", "ctrl+c", "ctrl+v", "ctrl+z", "ctrl+y",
            "alt+tab", "ctrl+alt+delete", "shift+down", "alt+left", "ctrl+alt+a", "win+shift+s",
            "ctrl+shift+t", "alt+space", "ctrl+home", "shift+f10", "ctrl+pageup", "win+up",
        ];
        assert_eq!(combos.len(), 20);
        let mut ok = 0usize;
        for s in combos {
            let combo = match crate::keys::Combo::parse(s) {
                Some(c) => c,
                None => panic!("parse failed: {}", s),
            };
            assert!(!combo.keys.is_empty(), "{}", s);
            let Rig { mut exec, log, lease, _tx, .. } = rig(fast_cfg(), HOME);
            let (_t, mut feed) = empty_feed();
            let out = exec.key_combo(&combo.keys, &mut feed);
            let done = matches!(
                out,
                ExecOutcome::Done { route: Route::KeyCombo, steps, .. } if steps as usize == combo.keys.len()
            );
            let l = log.lock().unwrap();
            let downs_ok = l.key_downs == combo.keys;
            let mut want_up = vec![*combo.keys.last().unwrap()];
            want_up.extend(combo.keys[..combo.keys.len() - 1].iter().rev().copied());
            let ups_ok = l.key_ups == want_up;
            let stuck = !lease.held_keys().is_empty() || lease.keys_held() || l.key_downs.len() != l.key_ups.len();
            if done && downs_ok && ups_ok && !stuck {
                ok += 1;
            } else {
                panic!("combo {}: out={:?} downs={:?} ups={:?} stuck={}", s, out, l.key_downs, l.key_ups, stuck);
            }
        }
        assert_eq!(ok, 20, "20 combos parsed, executed, released, 0 stuck key 20/20");
    }

    #[test]
    fn elevated_targets_refused_before_any_send_3_of_3() {
        let base = base_snapshot(1);
        let decision = skip_click_decision();
        let req = click_request();
        let mut ok = 0usize;
        for i in 0..3isize {
            let mut snap = base.clone();
            let hwnd = 0x5000 + i as isize;
            snap.window = Some(mk_window(hwnd));
            let mut source = ScriptedSource::new(vec![snap.clone()]).with_admin(vec![hwnd]);
            let Rig { mut exec, log, ilog, lease, _tx } = rig(fast_cfg(), HOME);
            let (_t, mut feed) = empty_feed();
            let out = exec.execute(&decision, &req, &snap, None, None, &mut source, &mut feed);
            match out {
                ExecOutcome::Aborted { reason, fresh: None } if reason == AbortReason::OutOfReach => {
                    assert_eq!(source.admin_calls, 1);
                    assert_eq!(source.fresh_calls, 0, "must refuse before taking a fresh picture");
                    let l = log.lock().unwrap();
                    assert!(l.set_cursors.is_empty() && l.clicks.is_empty() && l.presses.is_empty());
                    assert!(l.key_downs.is_empty() && l.typed.is_empty() && l.wheels.is_empty());
                    drop(l);
                    assert!(ilog.lock().unwrap().invoked.is_empty());
                    assert!(lease.home().is_none());
                    ok += 1;
                }
                other => panic!("case {} got {:?}", i, other),
            }
        }
        assert_eq!(ok, 3, "elevated targets refused before sending anything 3/3");
    }
}
