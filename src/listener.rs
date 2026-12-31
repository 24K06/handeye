//! listener.rs — push-to-talk hotkey parsing/matching and a low-level hotkey listener (T-012).
//!
//! Default hotkey F8; can be changed to right Ctrl, a mouse side button or a combination
//! ("F8+Ctrl", "RCtrl+Alt", "Mouse4", "Mouse5+Shift"). The listener only observes input
//! (the key still reaches other programs) and reports press/release so the push-to-talk gate
//! can open and close the microphone.
//!
//! Pure parts (`HotkeySpec::parse`, `matches`) are unit-tested; the Win32 hook itself is
//! compiled on Windows and usable by the app.

#![allow(dead_code)]

use std::cell::RefCell;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows::Win32::Foundation::{HINSTANCE, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetMessageW, PeekMessageW,
    PostThreadMessageW, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx,
    DispatchMessageW, KBDLLHOOKSTRUCT, MSLLHOOKSTRUCT, MSG, PM_NOREMOVE, WH_KEYBOARD_LL,
    WH_MOUSE_LL, WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_XBUTTONDOWN, WM_XBUTTONUP,
    WM_QUIT,
};

pub const VK_SHIFT_MOD: u16 = 0x10;
pub const VK_CONTROL_MOD: u16 = 0x11;
pub const VK_MENU_MOD: u16 = 0x12;
pub const VK_LSHIFT: u16 = 0xA0;
pub const VK_RSHIFT: u16 = 0xA1;
pub const VK_LCONTROL: u16 = 0xA2;
pub const VK_RCONTROL: u16 = 0xA3;
pub const VK_LMENU: u16 = 0xA4;
pub const VK_RMENU: u16 = 0xA5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HotkeyTarget {
    Key(u16),
    /// 1 = XBUTTON1 (back, typically "Mouse4"), 2 = XBUTTON2 (forward, "Mouse5").
    MouseX(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Mods {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HotkeySpec {
    pub target: HotkeyTarget,
    pub mods: Mods,
}

impl Default for HotkeySpec {
    fn default() -> Self {
        // F8
        HotkeySpec {
            target: HotkeyTarget::Key(0x77),
            mods: Mods::default(),
        }
    }
}

impl HotkeySpec {
    /// Parse e.g. "F8", "RCtrl", "LCtrl", "Mouse4", "Mouse5", "F8+Ctrl", "RCtrl+Alt".
    pub fn parse(text: &str) -> Result<HotkeySpec, String> {
        let mut target: Option<HotkeyTarget> = None;
        let mut mods = Mods::default();
        for part in text.split('+').map(|s| s.trim()).filter(|s| !s.is_empty()) {
            let lower = part.to_lowercase();
            match lower.as_str() {
                "ctrl" | "control" => mods.ctrl = true,
                "alt" => mods.alt = true,
                "shift" => mods.shift = true,
                "rctrl" | "rightctrl" | "右ctrl" => {
                    if target.is_some() {
                        return Err(format!("快捷键 {} 有多个主键", text));
                    }
                    target = Some(HotkeyTarget::Key(VK_RCONTROL));
                }
                "lctrl" | "leftctrl" | "左ctrl" => {
                    if target.is_some() {
                        return Err(format!("快捷键 {} 有多个主键", text));
                    }
                    target = Some(HotkeyTarget::Key(VK_LCONTROL));
                }
                "ralt" | "rightalt" => {
                    if target.is_some() {
                        return Err(format!("快捷键 {} 有多个主键", text));
                    }
                    target = Some(HotkeyTarget::Key(VK_RMENU));
                }
                "mouse4" | "xbutton1" | "back" | "鼠标侧键" => {
                    if target.is_some() {
                        return Err(format!("快捷键 {} 有多个主键", text));
                    }
                    target = Some(HotkeyTarget::MouseX(1));
                }
                "mouse5" | "xbutton2" | "forward" => {
                    if target.is_some() {
                        return Err(format!("快捷键 {} 有多个主键", text));
                    }
                    target = Some(HotkeyTarget::MouseX(2));
                }
                _ => {
                    if target.is_some() {
                        return Err(format!("快捷键 {} 有多个主键", text));
                    }
                    if let Some(rest) = lower.strip_prefix('f') {
                        if let Ok(n) = rest.parse::<u8>() {
                            if (1..=24).contains(&n) {
                                // VK_F1 = 0x70
                                target = Some(HotkeyTarget::Key(0x70 + (n as u16 - 1)));
                                continue;
                            }
                        }
                    }
                    return Err(format!("不认识的快捷键部分：{}", part));
                }
            }
        }
        let target = target.ok_or_else(|| format!("快捷键 {} 缺少主键（如 F8 / RCtrl / Mouse4）", text))?;
        Ok(HotkeySpec { target, mods })
    }

    pub fn matches(&self, target: HotkeyTarget, mods: Mods) -> bool {
        self.target == target && self.mods == mods
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PttEvent {
    Down,
    Up,
}

struct Shared {
    spec: HotkeySpec,
    tx: Sender<PttEvent>,
    mods: Mutex<Mods>,
    down: Mutex<bool>,
}

thread_local! {
    static LISTEN_SHARED: RefCell<Option<Arc<Shared>>> = RefCell::new(None);
}

fn current() -> Option<Arc<Shared>> {
    LISTEN_SHARED.with(|c| c.borrow().clone())
}

fn is_modifier_vk(vk: u16) -> Option<(bool, u8)> {
    // (is_ctrl, 0 ctrl / 1 alt / 2 shift) plus left/right variants
    match vk {
        VK_CONTROL_MOD | VK_LCONTROL | VK_RCONTROL => Some((true, 0)),
        VK_MENU_MOD | VK_LMENU | VK_RMENU => Some((false, 1)),
        VK_SHIFT_MOD | VK_LSHIFT | VK_RSHIFT => Some((false, 2)),
        _ => None,
    }
}

unsafe extern "system" fn kb_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code < 0 {
        return CallNextHookEx(None, code, wparam, lparam);
    }
    let Some(shared) = current() else {
        return CallNextHookEx(None, code, wparam, lparam);
    };
    let msg = wparam.0 as u32;
    let is_down = matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN);
    let is_up = matches!(msg, WM_KEYUP | WM_SYSKEYUP);
    if !is_down && !is_up {
        return CallNextHookEx(None, code, wparam, lparam);
    }
    let info = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
    let vk = info.vkCode as u16;
    if info.dwExtraInfo != 0 {
        // ignore our own synthetic input
        return CallNextHookEx(None, code, wparam, lparam);
    }
    if let Some((_, idx)) = is_modifier_vk(vk) {
        let mut m = shared.mods.lock().unwrap();
        match idx {
            0 => m.ctrl = is_down,
            1 => m.alt = is_down,
            _ => m.shift = is_down,
        }
    }
    if let HotkeyTarget::Key(spec_vk) = shared.spec.target {
        if vk == spec_vk {
            let mods = *shared.mods.lock().unwrap();
            if shared.spec.matches(shared.spec.target, mods) {
                let mut down = shared.down.lock().unwrap();
                if is_down && !*down {
                    *down = true;
                    let _ = shared.tx.send(PttEvent::Down);
                } else if is_up && *down {
                    *down = false;
                    let _ = shared.tx.send(PttEvent::Up);
                }
            }
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code < 0 {
        return CallNextHookEx(None, code, wparam, lparam);
    }
    let Some(shared) = current() else {
        return CallNextHookEx(None, code, wparam, lparam);
    };
    let msg = wparam.0 as u32;
    if msg != WM_XBUTTONDOWN && msg != WM_XBUTTONUP {
        return CallNextHookEx(None, code, wparam, lparam);
    }
    let info = &*(lparam.0 as *const MSLLHOOKSTRUCT);
    let which = ((info.mouseData >> 16) & 0xFFFF) as u8;
    if let HotkeyTarget::MouseX(b) = shared.spec.target {
        if which == b {
            let mods = *shared.mods.lock().unwrap();
            if shared.spec.matches(shared.spec.target, mods) {
                let mut down = shared.down.lock().unwrap();
                if msg == WM_XBUTTONDOWN && !*down {
                    *down = true;
                    let _ = shared.tx.send(PttEvent::Down);
                } else if msg == WM_XBUTTONUP && *down {
                    *down = false;
                    let _ = shared.tx.send(PttEvent::Up);
                }
            }
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

/// Running push-to-talk listener thread. `stop()` unhooks cleanly.
pub struct HotkeyListener {
    rx: Receiver<PttEvent>,
    tid: u32,
    join: Option<JoinHandle<()>>,
}

impl HotkeyListener {
    pub fn start(spec: HotkeySpec) -> Result<Self, String> {
        let (tx, rx) = mpsc::channel::<PttEvent>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<u32, String>>();
        let join = thread::Builder::new()
            .name("handeye-ptt-hook".to_string())
            .spawn(move || {
                let shared = Arc::new(Shared {
                    spec,
                    tx,
                    mods: Mutex::new(Mods::default()),
                    down: Mutex::new(false),
                });
                LISTEN_SHARED.with(|c| *c.borrow_mut() = Some(shared));
                let tid = unsafe { GetCurrentThreadId() };
                let mut msg = MSG::default();
                unsafe {
                    let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
                }
                let hmod = unsafe { GetModuleHandleW(None).ok() }.map(|m| HINSTANCE(m.0));
                let kb = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(kb_proc), hmod, 0) };
                let mouse = unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), hmod, 0) };
                match (kb, mouse) {
                    (Ok(kh), Ok(mh)) => {
                        let _ = ready_tx.send(Ok(tid));
                        let mut msg = MSG::default();
                        unsafe {
                            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                                let _ = TranslateMessage(&msg);
                                let _ = DispatchMessageW(&msg);
                            }
                            let _ = UnhookWindowsHookEx(kh);
                            let _ = UnhookWindowsHookEx(mh);
                        }
                    }
                    (k, m) => {
                        if let Ok(h) = k {
                            unsafe {
                                let _ = UnhookWindowsHookEx(h);
                            }
                        }
                        if let Ok(h) = m {
                            unsafe {
                                let _ = UnhookWindowsHookEx(h);
                            }
                        }
                        let _ = ready_tx.send(Err("hotkey_hook_install_failed".to_string()));
                    }
                }
                LISTEN_SHARED.with(|c| *c.borrow_mut() = None);
            })
            .map_err(|e| format!("listener thread {}", e))?;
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
            Err(_) => Err("listener_init_timeout".to_string()),
        }
    }

    pub fn try_next(&self) -> Option<PttEvent> {
        self.rx.try_recv().ok()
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

impl Drop for HotkeyListener {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Whether the modifier keys are down right now (helper for tests/debug; unused by hook).
pub fn modifiers_now() -> Mods {
    let down = |vk: u16| unsafe { (GetAsyncKeyState(vk as i32) as u16 & 0x8000) != 0 };
    Mods {
        ctrl: down(VK_CONTROL_MOD) || down(VK_LCONTROL) || down(VK_RCONTROL),
        alt: down(VK_MENU_MOD) || down(VK_LMENU) || down(VK_RMENU),
        shift: down(VK_SHIFT_MOD) || down(VK_LSHIFT) || down(VK_RSHIFT),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_default_and_alternatives() {
        let s = HotkeySpec::parse("F8").unwrap();
        assert_eq!(s, HotkeySpec::default());
        assert_eq!(s.target, HotkeyTarget::Key(0x77));
        assert_eq!(HotkeySpec::parse("RCtrl").unwrap().target, HotkeyTarget::Key(VK_RCONTROL));
        assert_eq!(HotkeySpec::parse("rctrl").unwrap().target, HotkeyTarget::Key(VK_RCONTROL));
        assert_eq!(HotkeySpec::parse("Mouse4").unwrap().target, HotkeyTarget::MouseX(1));
        assert_eq!(HotkeySpec::parse("Mouse5").unwrap().target, HotkeyTarget::MouseX(2));
        let combo = HotkeySpec::parse("F8+Ctrl").unwrap();
        assert!(combo.mods.ctrl && !combo.mods.alt && !combo.mods.shift);
        assert_eq!(combo.target, HotkeyTarget::Key(0x77));
        assert_eq!(HotkeySpec::parse("F12+Shift+Alt").unwrap().target, HotkeyTarget::Key(0x7B));
    }

    #[test]
    fn parse_rejects_bad_specs() {
        assert!(HotkeySpec::parse("").is_err());
        assert!(HotkeySpec::parse("F25").is_err());
        assert!(HotkeySpec::parse("Ctrl").is_err());
        assert!(HotkeySpec::parse("F8+F9").is_err());
        assert!(HotkeySpec::parse("Banana").is_err());
    }

    #[test]
    fn matches_exact_target_and_modifiers() {
        let f8 = HotkeySpec::parse("F8").unwrap();
        assert!(f8.matches(HotkeyTarget::Key(0x77), Mods::default()));
        assert!(!f8.matches(HotkeyTarget::Key(0x77), Mods { ctrl: true, ..Default::default() }));
        let combo = HotkeySpec::parse("F8+Ctrl").unwrap();
        assert!(combo.matches(HotkeyTarget::Key(0x77), Mods { ctrl: true, ..Default::default() }));
        assert!(!combo.matches(HotkeyTarget::Key(0x77), Mods::default()));
        let side = HotkeySpec::parse("Mouse4").unwrap();
        assert!(side.matches(HotkeyTarget::MouseX(1), Mods::default()));
        assert!(!side.matches(HotkeyTarget::MouseX(2), Mods::default()));
    }
}
