//! input.rs — 最底层输入（T-035）：SendInput 唯一出口（每个事件带自家标记）、提权检测、
//! 进程名、虚拟屏范围。
//!
//! 对照 SayHand `input.rs`：所有注入事件都带 `INJECT_MAGIC`（"HENY"）写在 `dwExtraInfo` 里，
//! 自家钩子看到这个标记就知道是自己发的，不当成用户操作（不触发接管、不误判）；
//! 发送前能查目标窗口/进程是否以管理员运行（UIPI：本程序不是管理员就发不进去）。
//! 参考说明：只学做法，没有复制 SayHand 代码。

#![allow(dead_code)]

use windows::core::PWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND};
use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, QueryFullProcessImageNameW,
    PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYBD_EVENT_FLAGS,
    KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MOUSEINPUT, MOUSE_EVENT_FLAGS, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetSystemMetrics, GetWindowThreadProcessId, SM_CXVIRTUALSCREEN,
    SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

/// 注入事件携带的标记（"HENY"）：自家钩子（input_hook）看到它就忽略这条事件。
pub const INJECT_MAGIC: usize = 0x4845_4E59;

/// 一次键盘按下/松开事件（带标记）。
pub fn key_input(vk: u16, up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: 0,
                dwFlags: if up { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS(0) },
                time: 0,
                dwExtraInfo: INJECT_MAGIC,
            },
        },
    }
}

/// 一次鼠标按键事件（左/右/中 按下或松开；flags 用 MOUSEEVENTF_*，带标记）。
pub fn mouse_button_input(flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: INJECT_MAGIC,
            },
        },
    }
}

/// 滚轮事件：delta 正 = 向上（远离用户），负 = 向下；一格 120（带标记）。
pub fn wheel_input(delta: i32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: delta as u32,
                dwFlags: windows::Win32::UI::Input::KeyboardAndMouse::MOUSEEVENTF_WHEEL,
                time: 0,
                dwExtraInfo: INJECT_MAGIC,
            },
        },
    }
}

/// 一个 UTF-16 码元的输入事件（带标记；`up` 为松开）。
pub fn unicode_input(unit: u16, up: bool) -> INPUT {
    let mut flags = KEYEVENTF_UNICODE;
    if up {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: unit,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: INJECT_MAGIC,
            },
        },
    }
}

/// 唯一出口：一次发一组输入事件，全部发出才算成功。
pub fn send(inputs: &[INPUT]) -> bool {
    if inputs.is_empty() {
        return false;
    }
    let sent = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
    sent as usize == inputs.len()
}

// ---- 提权检测（UIPI）----

fn token_elevated(process: HANDLE) -> windows::core::Result<bool> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(process, TOKEN_QUERY, &mut token)?;
        let mut e = TOKEN_ELEVATION::default();
        let mut n = 0u32;
        let r = GetTokenInformation(
            token,
            TokenElevation,
            Some((&mut e as *mut TOKEN_ELEVATION).cast()),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut n,
        );
        let _ = CloseHandle(token);
        r.map(|_| e.TokenIsElevated != 0)
    }
}

/// 本程序是否以管理员身份运行。
pub fn we_are_elevated() -> bool {
    token_elevated(unsafe { GetCurrentProcess() }).unwrap_or(false)
}

/// 该进程是否以管理员运行；查不到（打不开进程/拿不到令牌）就当权限更高——宁可不点。
pub fn process_elevated(pid: u32) -> bool {
    unsafe {
        let Ok(p) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return true;
        };
        let r = token_elevated(p).unwrap_or(true);
        let _ = CloseHandle(p);
        r
    }
}

/// 该窗口的进程是否以管理员身份运行。
pub fn window_elevated(hwnd: isize) -> bool {
    if hwnd == 0 {
        return false;
    }
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(HWND(hwnd as *mut core::ffi::c_void), Some(&mut pid));
    }
    pid != 0 && process_elevated(pid)
}

/// 目标窗口权限更高（以管理员运行，而本程序不是）：Windows 会把我们发的点击与按键丢掉，拒发。
pub fn out_of_reach(hwnd: isize) -> bool {
    !we_are_elevated() && window_elevated(hwnd)
}

/// 当前前台窗口是否权限更高（UIPI 时的快速判断）。
pub fn admin_in_front() -> bool {
    if we_are_elevated() {
        return false;
    }
    let fg = unsafe { GetForegroundWindow() };
    !fg.0.is_null() && window_elevated(fg.0 as isize)
}

// ---- 进程名与虚拟屏 ----

/// 进程的完整路径（小写）；查不到返回空串。
pub fn process_name(pid: u32) -> String {
    if pid == 0 {
        return String::new();
    }
    unsafe {
        let Ok(p) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return String::new();
        };
        let mut buf = [0u16; 260];
        let mut n = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            p,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut n,
        )
        .is_ok();
        let _ = CloseHandle(p);
        if ok {
            String::from_utf16_lossy(&buf[..n as usize]).to_lowercase()
        } else {
            String::new()
        }
    }
}

/// 整个虚拟桌面（所有显示器合起来）的范围：x, y, 宽, 高（屏幕坐标）。
pub fn virtual_screen() -> [i32; 4] {
    unsafe {
        [
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input_hook::{HookConfig, HookCore};
    use crate::pointer_lease::Lease;
    use std::sync::Arc;
    use std::time::Instant;

    #[test]
    fn injected_events_all_carry_our_tag_10_of_10() {
        // 10 种注入事件都带 INJECT_MAGIC（"HENY"），自家钩子只认这个标记。
        assert_eq!(INJECT_MAGIC, crate::input_hook::INJECT_MAGIC);
        unsafe {
            let tag = |ev: &INPUT| -> usize {
                if ev.r#type == INPUT_KEYBOARD {
                    ev.Anonymous.ki.dwExtraInfo
                } else {
                    ev.Anonymous.mi.dwExtraInfo
                }
            };
            let mut events = vec![
                key_input(0x41, false),
                key_input(0x41, true),
                key_input(0x70, false),
                key_input(0x70, true),
                mouse_button_input(windows::Win32::UI::Input::KeyboardAndMouse::MOUSEEVENTF_LEFTDOWN),
                mouse_button_input(windows::Win32::UI::Input::KeyboardAndMouse::MOUSEEVENTF_LEFTUP),
                mouse_button_input(windows::Win32::UI::Input::KeyboardAndMouse::MOUSEEVENTF_RIGHTDOWN),
                mouse_button_input(windows::Win32::UI::Input::KeyboardAndMouse::MOUSEEVENTF_MIDDLEUP),
                wheel_input(-120),
                unicode_input(0x4E2D, false),
            ];
            assert_eq!(events.len(), 10);
            let mut ok = 0usize;
            for ev in events.drain(..) {
                if tag(&ev) == INJECT_MAGIC {
                    ok += 1;
                }
            }
            assert_eq!(ok, 10, "every injected event must carry the tag 10/10");
        }
    }

    #[test]
    fn hooks_ignore_our_tagged_events_10_of_10() {
        // 钩子判定核心：ours=true（带标记）的事件一律不上报、不拦截、不动指针。
        let mut core = HookCore::new(Arc::new(Lease::new()), HookConfig::default());
        let now = Instant::now();
        let mut ok = 0usize;
        for _ in 0..4 {
            let k = core.on_key(0x41, false, true, now);
            if k.event.is_none() && !k.swallow {
                ok += 1;
            }
        }
        for _ in 0..4 {
            let m = core.on_mouse_button(true, false, now);
            if m.event.is_none() && !m.decision.swallow && m.decision.warp.is_none() {
                ok += 1;
            }
        }
        for i in 0..2 {
            let mv = core.on_mouse_move((100 + i, 100), (100, 100), true, now);
            if mv.event.is_none() && !mv.decision.swallow && mv.decision.warp.is_none() {
                ok += 1;
            }
        }
        assert_eq!(ok, 10, "10 tagged events ignored by our own hook core 10/10");
    }

    #[test]
    fn elevation_and_process_queries_agree() {
        // 自己进程的提权判断要和自查一致；进程名能读出来。
        assert_eq!(
            process_elevated(std::process::id()),
            we_are_elevated(),
            "own process elevation must agree"
        );
        let name = process_name(std::process::id());
        assert!(name.ends_with(".exe"), "process name: {:?}", name);
        assert_eq!(process_name(0), "");
        assert!(!window_elevated(0));
        // 虚拟屏范围（真机上有正尺寸；无桌面环境下也不应为负宽）
        let vs = virtual_screen();
        assert!(vs[2] >= 0 && vs[3] >= 0, "virtual screen: {:?}", vs);
    }
}
