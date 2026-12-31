//! settings_window.rs — on-demand settings window with WebView2 (T-011).
//!
//! Learned from SayHand's approach: the window lives on its own thread together with the
//! WebView2 controller; when the window closes the thread ends, the controller is closed and
//! the WebView2 processes go away with it. The page is built into the program
//! (`assets/settings.html`), shown with NavigateToString, so it works without network.
//! Only the common items live here; the rest stays in settings.toml (see 设置说明.md).

use crate::settings;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::mpsc::channel;
use std::time::Duration;

use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::{
    take_pwstr, CoTaskMemPWSTR, CreateCoreWebView2ControllerCompletedHandler,
    CreateCoreWebView2EnvironmentCompletedHandler, WebMessageReceivedEventHandler,
};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect,
    GetMessageW, MessageBoxW, PostQuitMessage, RegisterClassW, ShowWindow, TranslateMessage,
    MB_OK, MSG, SW_SHOW, WNDCLASSW, WM_DESTROY, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};
use windows62::core::{Interface, PCWSTR as OldPcwstr, PWSTR as OldPwstr};
use windows62::Win32::Foundation::{E_POINTER, HWND as OldHwnd, RECT as OldRect};
use windows62::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};

static OPEN: AtomicIsize = AtomicIsize::new(0);
const WIN_W: i32 = 560;
const WIN_H: i32 = 470;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn available() -> Option<String> {
    let mut v = OldPwstr::null();
    unsafe { GetAvailableCoreWebView2BrowserVersionString(OldPcwstr::null(), &mut v) }.ok()?;
    Some(take_pwstr(v)).filter(|s| !s.is_empty())
}

/// Open the settings window (on demand). If it is already open, bring it to the front.
pub fn open(root: &Path) {
    let h = OPEN.load(Ordering::SeqCst);
    if h != 0 {
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::SetForegroundWindow(HWND(h as *mut _));
        }
        return;
    }
    let root = root.to_path_buf();
    std::thread::Builder::new()
        .name("handeye-settings".into())
        .spawn(move || {
            serve(&root);
        })
        .ok();
}

fn serve(root: &Path) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
    if available().is_none() {
        let msg = wide("需要 Microsoft Edge WebView2（Windows 11 自带）");
        let cap = wide("HandEye");
        unsafe {
            MessageBoxW(None, PCWSTR(msg.as_ptr()), PCWSTR(cap.as_ptr()), MB_OK);
        }
        unsafe { CoUninitialize() };
        return;
    }
    let hwnd = match make_window() {
        Ok(h) => h,
        Err(_) => {
            unsafe { CoUninitialize() };
            return;
        }
    };
    OPEN.store(hwnd.0 as isize, Ordering::SeqCst);
    let made = page(hwnd, root);
    let (controller, web) = match made {
        Ok(x) => x,
        Err(e) => {
            OPEN.store(0, Ordering::SeqCst);
            unsafe {
                let _ = DestroyWindow(hwnd);
                CoUninitialize();
            }
            let msg = wide(&format!("无法打开设置窗口：{e}"));
            let cap = wide("HandEye");
            unsafe {
                MessageBoxW(None, PCWSTR(msg.as_ptr()), PCWSTR(cap.as_ptr()), MB_OK);
            }
            return;
        }
    };
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
    }
    // read the current settings and show the built-in page
    let (s, _issue) = settings::load_settings_checked(root);
    let mut html = include_str!("../assets/settings.html").to_string();
    html = html.replace("{{max_steps}}", &s.max_steps.to_string());
    html = html.replace("{{max_ms}}", &s.max_ms.to_string());
    html = html.replace("{{base}}", &html_escape(&s.base));
    html = html.replace("{{model}}", &html_escape(&s.model));
    html = html.replace("{{api_key_env}}", &html_escape(&s.api_key_env));
    html = html.replace("{{version}}", crate::update::CURRENT_DISPLAY);
    html = html.replace("{{build}}", &crate::update::CURRENT_BUILD.to_string());
    unsafe {
        if let Ok(rect) = client_rect(hwnd) {
            let _ = controller.SetBounds(OldRect {
                left: 0,
                top: 0,
                right: rect.0,
                bottom: rect.1,
            });
        }
        let html_c = CoTaskMemPWSTR::from(html.as_str());
        let _ = web.NavigateToString(*html_c.as_ref().as_pcwstr());
    }
    // reply from the save button
    let root_for_msg = root.to_path_buf();
    unsafe {
        let web2 = web.clone();
        let mut token = 0;
        let _ = web.add_WebMessageReceived(
            &WebMessageReceivedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else { return Ok(()) };
                let mut text = OldPwstr::null();
                args.WebMessageAsJson(&mut text)?;
                let raw = take_pwstr(text);
                let reply = match crate::wire::Json::parse(&raw) {
                    Ok(j) => {
                        let cmd = j.get("cmd").and_then(|v| v.as_str()).unwrap_or("save").to_string();
                        match cmd.as_str() {
                            "check_update" => crate::update::ui_check(&root_for_msg),
                            "install_update" => crate::update::ui_install(&root_for_msg),
                            _ => settings::apply_settings_json(&root_for_msg, &j),
                        }
                    }
                    Err(_) => "{\"ok\":false,\"message\":\"消息格式不对\"}".to_string(),
                };
                let reply_c = CoTaskMemPWSTR::from(reply.as_str());
                let _ = web2.PostWebMessageAsJson(*reply_c.as_ref().as_pcwstr());
                Ok(())
            })),
            &mut token,
        );
    }
    // message loop: ends when the user closes the window
    unsafe {
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        // closing the controller lets the WebView2 processes go away with the window
        let _ = controller.Close();
    }
    OPEN.store(0, Ordering::SeqCst);
    unsafe {
        let _ = DestroyWindow(hwnd);
        CoUninitialize();
    }
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

unsafe fn client_rect(hwnd: HWND) -> Result<(i32, i32), ()> {
    let mut r = RECT::default();
    GetClientRect(hwnd, &mut r).map_err(|_| ())?;
    Ok((r.right, r.bottom))
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn make_window() -> Result<HWND, String> {
    unsafe {
        let hinst = GetModuleHandleW(None).map_err(|e| format!("{e}"))?;
        let class = w!("HandEyeSettings");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: hinst.into(),
            lpszClassName: class,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);
        let sw = windows::Win32::UI::WindowsAndMessaging::GetSystemMetrics(
            windows::Win32::UI::WindowsAndMessaging::SM_CXSCREEN,
        );
        let sh = windows::Win32::UI::WindowsAndMessaging::GetSystemMetrics(
            windows::Win32::UI::WindowsAndMessaging::SM_CYSCREEN,
        );
        let x = (sw - WIN_W) / 2;
        let y = (sh - WIN_H) / 2;
        let title = wide("HandEye 设置");
        let hwnd = CreateWindowExW(
            windows::Win32::UI::WindowsAndMessaging::WINDOW_EX_STYLE(0),
            class,
            PCWSTR(title.as_ptr()),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            x,
            y,
            WIN_W,
            WIN_H,
            None,
            None,
            Some(hinst.into()),
            None,
        )
        .map_err(|e| format!("{e}"))?;
        Ok(hwnd)
    }
}

fn page(hwnd: HWND, _root: &Path) -> Result<(ICoreWebView2Controller, ICoreWebView2), String> {
    let parent = OldHwnd(hwnd.0);
    let folder = std::env::var_os("LOCALAPPDATA")
        .map(|p| PathBuf::from(p).join("HandEye").join("webview"))
        .unwrap_or_else(|| std::env::temp_dir().join("HandEyeWebView"));
    let folder_s = folder.to_string_lossy().to_string();
    let folder_c = CoTaskMemPWSTR::from(folder_s.as_str());
    let (tx, rx) = channel();
    CreateCoreWebView2EnvironmentCompletedHandler::wait_for_async_operation(
        Box::new(move |done| unsafe {
            CreateCoreWebView2EnvironmentWithOptions(
                OldPcwstr::null(),
                *folder_c.as_ref().as_pcwstr(),
                None,
                &done,
            )
            .map_err(webview2_com::Error::WindowsError)
        }),
        Box::new(move |code, env| {
            code?;
            let _ = tx.send(env.ok_or_else(|| windows62::core::Error::from(E_POINTER)));
            Ok(())
        }),
    )
    .map_err(|e| format!("env: {e}"))?;
    let env: ICoreWebView2Environment = rx.recv().map_err(|e| format!("{e}"))?.map_err(|e| format!("{e}"))?;
    let (tx, rx) = channel();
    CreateCoreWebView2ControllerCompletedHandler::wait_for_async_operation(
        Box::new(move |done| unsafe {
            // private mode: nothing typed here is remembered
            let env = env
                .cast::<ICoreWebView2Environment10>()
                .map_err(webview2_com::Error::WindowsError)?;
            let options = env
                .CreateCoreWebView2ControllerOptions()
                .map_err(webview2_com::Error::WindowsError)?;
            let _ = options.SetIsInPrivateModeEnabled(true);
            env.CreateCoreWebView2ControllerWithOptions(parent, &options, &done)
                .map_err(webview2_com::Error::WindowsError)
        }),
        Box::new(move |code, c| {
            code?;
            let _ = tx.send(c.ok_or_else(|| windows62::core::Error::from(E_POINTER)));
            Ok(())
        }),
    )
    .map_err(|e| format!("controller: {e}"))?;
    let controller: ICoreWebView2Controller = rx.recv().map_err(|e| format!("{e}"))?.map_err(|e| format!("{e}"))?;
    let web = unsafe { controller.CoreWebView2().map_err(|e| format!("{e}"))? };
    unsafe {
        // nothing in it reminds of a browser
        if let Ok(s) = web.Settings() {
            let _ = s.SetAreDefaultContextMenusEnabled(false);
            let _ = s.SetAreDevToolsEnabled(false);
            let _ = s.SetIsZoomControlEnabled(false);
            let _ = s.SetIsStatusBarEnabled(false);
            if let Ok(s3) = s.cast::<ICoreWebView2Settings3>() {
                let _ = s3.SetAreBrowserAcceleratorKeysEnabled(false);
            }
            if let Ok(s4) = s.cast::<ICoreWebView2Settings4>() {
                let _ = s4.SetIsPasswordAutosaveEnabled(false);
                let _ = s4.SetIsGeneralAutofillEnabled(false);
            }
        }
        let _ = controller.SetIsVisible(true);
    }
    Ok((controller, web))
}

/// Give the window a moment to close in tests (unused in production paths).
#[allow(dead_code)]
pub fn wait_closed(ms: u64) {
    let deadline = std::time::Instant::now() + Duration::from_millis(ms);
    while std::time::Instant::now() < deadline && OPEN.load(Ordering::SeqCst) != 0 {
        std::thread::sleep(Duration::from_millis(20));
    }
}
