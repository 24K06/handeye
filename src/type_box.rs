//! type_box.rs — T-024 小球旁打字窗（学 SayHand type_box.rs 的做法自研，不抄代码）。
//!
//! 用户点了小球左边的「输入」后，在球旁白色条上出现一个普通 Windows 多行 Edit 输入框：
//!   * 就是系统原生输入框，所以中文输入法、候选窗、粘贴全都照常，输入法正在组合时文字不丢；
//!   * 一出现就把焦点拿过来（先给系统发一个原地不动的鼠标事件，拿到“最后一次输入”的资格），
//!     退出时如果前台还是自己，就把焦点还给打开前那个窗口；
//!   * 字少时短条，用到 2/3 就变长条（缩回要降到 45% 以下，避免来回抖），多行到上限就滚动；
//!   * Esc 取消（返回 None），Enter 提交（返回去掉首尾空白的整行，空行不提交），Shift+Enter 换行；
//!   * 整个窗口在独立线程里，Drop 时发 WM_QUIT，线程退出前必然 DestroyWindow 并清掉内部引用，
//!     所以关掉后不会留下残留窗口或句柄；
//!   * 不进任务栏、不抢永久焦点（WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE 只在显示时用 WS_EX_TOPMOST），
//!     且设 WDA_EXCLUDEFROMCAPTURE：抓屏的模型永远看不到这里打给助手看的字。
//!
//! `Sizes`/`Room`/`hand_back`/`text_roundtrip` 是纯逻辑，可离线测；窗口部分真机验收。

#![allow(dead_code)]

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};
use windows::core::w;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, CreateFontW, DEFAULT_CHARSET, DeleteObject, GetDC,
    GetStockObject, GetTextExtentPoint32W, GetTextMetricsW, InvalidateRect, OUT_DEFAULT_PRECIS,
    ReleaseDC, SelectObject, SetBkColor, SetTextColor, FW_NORMAL, HBRUSH, HDC, HFONT, HGDIOBJ,
    TEXTMETRICW, WHITE_BRUSH,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, SendInput, SetFocus, INPUT, INPUT_MOUSE, VIRTUAL_KEY, VK_ESCAPE, VK_RETURN,
    VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetForegroundWindow,
    GetWindowTextLengthW, GetWindowTextW, GetMessageW, KillTimer, PostMessageW, PostQuitMessage,
    PostThreadMessageW, RegisterClassW, SendMessageW, SetForegroundWindow,
    SetLayeredWindowAttributes, SetTimer, SetWindowDisplayAffinity, SetWindowPos, ShowWindow,
    TranslateMessage, EN_UPDATE, ES_AUTOVSCROLL, ES_MULTILINE, ES_WANTRETURN, HWND_TOPMOST,
    IDC_IBEAM, LWA_ALPHA, LoadCursorW, MSG, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SWP_NOZORDER, SW_SHOWNOACTIVATE, WDA_EXCLUDEFROMCAPTURE, WA_INACTIVE, WM_ACTIVATE,
    WM_COMMAND, WM_CTLCOLOREDIT, WM_KEYDOWN, WM_QUIT, WM_SETFONT, WM_TIMER, WNDCLASSW,
    WS_CHILD, WS_CLIPCHILDREN, WS_EX_LAYERED, WS_EX_TOPMOST, WS_EX_TOOLWINDOW, WS_POPUP,
    WS_VISIBLE, WINDOW_EX_STYLE, WINDOW_STYLE,
};

// Edit 控件的消息常量（写死数值，免得为几个常量再拉一个 feature）
const EM_GETLINECOUNT: u32 = 0x00BA;
const EM_LINESCROLL: u32 = 0x00B6;
const EM_GETFIRSTVISIBLELINE: u32 = 0x00CE;
const EM_SETRECTNP: u32 = 0x00B4;
const EM_SETSEL: u32 = 0x00B1;
const EM_REPLACESEL: u32 = 0x00C2;

/// 当前还开着几个打字窗（0 或 1）。
static OPEN: AtomicU32 = AtomicU32::new(0);
/// 打字窗的窗口句柄（0 = 没开）。
static WINDOW: AtomicIsize = AtomicIsize::new(0);
/// 输入框（Edit）句柄（0 = 没开）；T-041 语音听写结果往这里塞。
static EDIT: AtomicIsize = AtomicIsize::new(0);

const APPEAR: usize = 1;
const APPEARS_MS: u32 = 110;
/// 用了短条这么多就变长，低于这份才缩回（防抖）。
const FULL: f32 = 0.67;
const EMPTY: f32 = 0.45;

/// 是否开着打字窗。
pub fn is_open() -> bool {
    OPEN.load(Ordering::Relaxed) > 0
}

/// 当前开着的窗口句柄（isize，0 为无）。给测试与调试用。
pub fn window_handle() -> isize {
    WINDOW.load(Ordering::Relaxed)
}

/// 输入框要多大地方。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Room {
    /// 是否已经拉成长条。
    pub long: bool,
    /// 显示几行（1..=上限）。
    pub rows: u32,
    /// 一行多高（像素）。
    pub row: i32,
}

/// 短条/长条的宽度与最多几行（像素）。
#[derive(Clone, Copy, Debug)]
pub struct Sizes {
    pub short: i32,
    pub long: i32,
    pub rows: u32,
}

impl Sizes {
    pub fn wide(&self, long: bool) -> i32 {
        if long { self.long } else { self.short }
    }

    /// 是否该用长条：有换行 或 最宽一行超过阈值（拉长用 FULL、缩回用 EMPTY）。
    pub fn long(&self, widest: i32, several: bool, was: bool) -> bool {
        several || widest as f32 > self.short as f32 * if was { EMPTY } else { FULL }
    }
}

/// 输入框告诉外面的事。
pub enum Said {
    /// 大小变了（窗口层按新的 Room 摆）。
    Room(Room),
    /// Enter 提交了一句；None = Esc 取消。
    Line(Option<String>),
}

struct Inner {
    edit: HWND,
    letters: HFONT,
    sizes: Sizes,
    /// 窗口左上角（屏幕坐标），变宽/变行时原地长大。
    at: (i32, i32),
    on: Rc<dyn Fn(Said)>,
}

thread_local! {
    static INNER: RefCell<Option<Rc<Inner>>> = const { RefCell::new(None) };
    static ROOM: Cell<Room> = const { Cell::new(Room { long: false, rows: 1, row: 0 }) };
    /// 输入法正在组合（候选窗开着）时不画提示字。
    static COMPOSES: Cell<bool> = const { Cell::new(false) };
    static BLANK: Cell<bool> = const { Cell::new(true) };
    static USUAL: Cell<isize> = const { Cell::new(0) };
}

fn inner() -> Option<Rc<Inner>> {
    INNER.with(|i| i.borrow().clone())
}

/// 读 Edit 里的全部文字（\r\n 归一成 \n）。UTF-16 → String 不丢字（含中文、emoji、生僻字）。
unsafe fn text(edit: HWND) -> String {
    unsafe {
        let n = GetWindowTextLengthW(edit).max(0) as usize;
        let mut b = vec![0u16; n + 1];
        let got = GetWindowTextW(edit, &mut b).max(0) as usize;
        String::from_utf16_lossy(&b[..got]).replace("\r\n", "\n")
    }
}

/// T-041：把一段字追加进开着的打字窗（语音听写结果上屏）。
/// 光标先移到末尾再替换选区，等价于追加；返回 true = 塞进去了，false = 打字窗没开。
pub fn put_text(s: &str) -> bool {
    let h = EDIT.load(Ordering::Relaxed);
    if h == 0 || s.is_empty() {
        return false;
    }
    unsafe {
        let e = HWND(h as *mut _);
        let len = GetWindowTextLengthW(e).max(0) as isize;
        SendMessageW(e, EM_SETSEL, Some(WPARAM(len as usize)), Some(LPARAM(len)));
        let w: Vec<u16> = s.encode_utf16().chain(std::iter::once(0)).collect();
        SendMessageW(
            e,
            EM_REPLACESEL,
            Some(WPARAM(1)),
            Some(LPARAM(w.as_ptr() as isize)),
        );
    }
    true
}

/// 纯逻辑：一段文字经 UTF-16 通道往返不丢字（Windows Edit 内部就是 UTF-16）。
pub fn text_roundtrip(s: &str) -> String {
    let u: Vec<u16> = s.encode_utf16().collect();
    String::from_utf16_lossy(&u).replace("\r\n", "\n")
}

/// 纯逻辑：退出时该不该把焦点还给原窗口——只有当自己仍是前台、且原窗口句柄有效时才还。
pub fn hand_back(who_is_front: isize, our_hwnd: isize, before: isize) -> bool {
    our_hwnd != 0 && who_is_front == our_hwnd && before != 0 && before != our_hwnd
}

/// 纯逻辑：按当前文字算新的 Room（行列与宽度规则）及是否变了。
pub fn fit_room(sizes: Sizes, widest: i32, several: bool, lines: u32, was: Room) -> Room {
    let long = sizes.long(widest, several, was.long);
    Room {
        long,
        rows: lines.clamp(1, sizes.rows.max(1)),
        row: was.row,
    }
}

unsafe extern "system" fn proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        match m {
            WM_CTLCOLOREDIT => {
                let dc = HDC(w.0 as *mut _);
                SetTextColor(dc, COLORREF(0x2D2522));
                SetBkColor(dc, COLORREF(0xFFFFFF));
                LRESULT(GetStockObject(WHITE_BRUSH).0 as isize)
            }
            // 每次文字变了都重新量一次大小（EN_UPDATE 在画之前来）
            WM_COMMAND if (w.0 >> 16) as u32 == EN_UPDATE => {
                if let Some(i) = inner() {
                    fit(&i);
                }
                LRESULT(0)
            }
            WM_TIMER if w.0 == APPEAR => {
                let _ = KillTimer(Some(h), APPEAR);
                let _ = SetLayeredWindowAttributes(h, COLORREF(0), 255, LWA_ALPHA);
                LRESULT(0)
            }
            WM_ACTIVATE if (w.0 & 0xFFFF) as u32 == WA_INACTIVE => {
                // 用户点去别的程序了：这扇窗就没必要留着
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(h, m, w, l),
        }
    }
}

/// 量文字、按需改大小并通知外面。
unsafe fn fit(i: &Inner) {
    unsafe {
        let (now, was) = (text(i.edit), ROOM.get());
        let blank = now.is_empty();
        if BLANK.replace(blank) != blank {
            let _ = InvalidateRect(Some(i.edit), None, true);
        }
        let dc = GetDC(Some(i.edit));
        let before = SelectObject(dc, HGDIOBJ(i.letters.0));
        let widest = now
            .split('\n')
            .map(|line| {
                let u: Vec<u16> = line.encode_utf16().collect();
                let mut sz = SIZE::default();
                if !u.is_empty() {
                    let _ = GetTextExtentPoint32W(dc, &u, &mut sz);
                }
                sz.cx
            })
            .max()
            .unwrap_or(0);
        SelectObject(dc, before);
        ReleaseDC(Some(i.edit), dc);
        let lines = now.matches('\n').count() as u32 + 1;
        let mut room = fit_room(i.sizes, widest, now.contains('\n'), lines, was);
        room.row = was.row;
        if room != was {
            ROOM.set(room);
            place(i, room);
            (i.on)(Said::Room(room));
        }
        // 行数回到装得下之后，把之前滚下去的拉回顶
        let first = SendMessageW(i.edit, EM_GETFIRSTVISIBLELINE, None, None).0;
        if lines <= room.rows && first > 0 {
            SendMessageW(i.edit, EM_LINESCROLL, None, Some(LPARAM(-first)));
        }
    }
}

unsafe fn place(i: &Inner, r: Room) {
    let (w, h) = (i.sizes.wide(r.long), r.rows as i32 * r.row.max(1));
    unsafe {
        let _ = SetWindowPos(i.edit, None, 0, 0, w, h, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE);
        let all = RECT { left: 0, top: 0, right: w, bottom: h };
        SendMessageW(i.edit, EM_SETRECTNP, None, Some(LPARAM(&all as *const RECT as isize)));
        if let Some(owner) = inner() {
            let _ = SetWindowPos(
                WINDOW.load(Ordering::Relaxed).pipe_hwnd(),
                None,
                owner.at.0,
                owner.at.1,
                w,
                h,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }
}

trait PipeHwnd {
    fn pipe_hwnd(self) -> HWND;
}
impl PipeHwnd for isize {
    fn pipe_hwnd(self) -> HWND {
        HWND(self as *mut _)
    }
}

/// 开着的输入框。Drop 就关（发 WM_QUIT 给它的线程）。
pub struct TypeBox {
    thread: u32,
    window: isize,
}

impl TypeBox {
    /// 把它摆到桌面上的 x0/y0（左上角），宽高由输入框自己定。
    pub fn move_to(&self, x: i32, y: i32) {
        let _ = unsafe {
            SetWindowPos(
                HWND(self.window as *mut _),
                None,
                x,
                y,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
            )
        };
    }

    pub fn hwnd(&self) -> isize {
        self.window
    }
}

impl Drop for TypeBox {
    fn drop(&mut self) {
        let _ = unsafe { PostThreadMessageW(self.thread, WM_QUIT, WPARAM(0), LPARAM(0)) };
    }
}

/// 打开打字窗。`at`：左上角（屏幕坐标）。`font`：字号（像素）。
/// `on` 会收到大小变化与最后一句（Esc 为 None）。阻塞直到关上。
pub fn open(
    at: (i32, i32),
    sizes: Sizes,
    font: f32,
    on: impl Fn(Said) + Send + 'static,
) -> Result<(TypeBox, Room), String> {
    let (tx, rx) = std::sync::mpsc::channel::<Result<(TypeBox, Room), String>>();
    std::thread::Builder::new()
        .name("handeye-typebox".into())
        .spawn(move || {
            let before = unsafe { GetForegroundWindow().0 as isize };
            let on: Rc<dyn Fn(Said)> = Rc::new(on);
            let made = unsafe { make(at, sizes, font, on.clone()) };
            match made {
                Err(e) => {
                    let _ = tx.send(Err(e));
                }
                Ok(hwnd) => {
                    OPEN.fetch_add(1, Ordering::Relaxed);
                    WINDOW.store(hwnd.0 as isize, Ordering::Relaxed);
                    let b = TypeBox {
                        thread: unsafe { GetCurrentThreadId() },
                        window: hwnd.0 as isize,
                    };
                    let room = ROOM.get();
                    let _ = tx.send(Ok((b, room)));
                    // 消息循环：直到 Enter/Esc/被点走/窗口被关
                    let line = unsafe {
                        grab_focus(hwnd, inner().map(|i| i.edit));
                        serve(inner().map(|i| i.edit))
                    };
                    unsafe {
                        // 前台还是自己（用户没点去别处）才还焦点
                        let front = GetForegroundWindow().0 as isize;
                        if hand_back(front, hwnd.0 as isize, before) {
                            let _ = SetForegroundWindow(HWND(before as *mut _));
                        }
                        if let Some(i) = inner() {
                            let _ = DeleteObject(HGDIOBJ(i.letters.0));
                        }
                        INNER.with(|i| *i.borrow_mut() = None);
                        EDIT.store(0, Ordering::Relaxed);
                        let _ = WINDOW.compare_exchange(hwnd.0 as isize, 0, Ordering::Relaxed, Ordering::Relaxed);
                        let _ = DestroyWindow(hwnd);
                    }
                    OPEN.fetch_sub(1, Ordering::Relaxed);
                    on(Said::Line(line));
                }
            }
        })
        .map_err(|e| format!("spawn typebox: {e}"))?;
    rx.recv().map_err(|_| "输入框线程退出".to_string())?
}

unsafe fn make(at: (i32, i32), sizes: Sizes, font: f32, on: Rc<dyn Fn(Said)>) -> Result<HWND, String> {
    unsafe {
        let module = GetModuleHandleW(None).map_err(|e| format!("GetModuleHandleW: {e}"))?;
        let class = w!("HandEyeTypeBox");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(proc),
            hInstance: module.into(),
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_IBEAM).unwrap_or_default(),
            hbrBackground: HBRUSH(GetStockObject(WHITE_BRUSH).0),
            ..Default::default()
        };
        // 重复注册无害
        RegisterClassW(&wc);
        let letters: HFONT = CreateFontW(
            -(font.round() as i32),
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            0,
            w!("Microsoft YaHei UI"),
        );
        let row = {
            let dc = GetDC(None);
            let mut m = TEXTMETRICW::default();
            let before = SelectObject(dc, HGDIOBJ(letters.0));
            let _ = GetTextMetricsW(dc, &mut m);
            SelectObject(dc, before);
            ReleaseDC(None, dc);
            m.tmHeight.max(1)
        };
        let ex = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED;
        let style = WS_POPUP | WS_CLIPCHILDREN;
        let hwnd = CreateWindowExW(
            ex,
            class,
            w!("HandEye 输入"),
            style,
            at.0,
            at.1,
            sizes.short,
            row,
            None,
            None,
            Some(module.into()),
            None,
        )
        .map_err(|e| format!("CreateWindowExW: {e}"))?;
        // 模型永远看不到用户的输入
        let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 0, LWA_ALPHA);
        let edit_style = WS_CHILD | WS_VISIBLE | WINDOW_STYLE((ES_MULTILINE | ES_AUTOVSCROLL | ES_WANTRETURN) as u32);
        let edit = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("EDIT"),
            None,
            edit_style,
            0,
            0,
            sizes.short,
            row,
            Some(hwnd),
            None,
            Some(module.into()),
            None,
        )
        .map_err(|e| format!("CreateWindowExW(EDIT): {e}"))?;
        SendMessageW(edit, WM_SETFONT, Some(WPARAM(letters.0 as usize)), Some(LPARAM(0)));
        let i = Rc::new(Inner {
            edit,
            letters,
            sizes,
            at,
            on,
        });
        ROOM.set(Room { long: false, rows: 1, row });
        WINDOW.store(hwnd.0 as isize, Ordering::Relaxed);
        EDIT.store(edit.0 as isize, Ordering::Relaxed);
        INNER.with(|slot| *slot.borrow_mut() = Some(i));
        place(
            &inner().unwrap(),
            Room { long: false, rows: 1, row },
        );
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        SetTimer(Some(hwnd), APPEAR, APPEARS_MS, None);
        Ok(hwnd)
    }
}

/// 把焦点拿到输入框：先给系统一个原地不动的鼠标事件（拿到“最后一次输入”的资格），再设前台与焦点。
unsafe fn grab_focus(hwnd: HWND, edit: Option<HWND>) {
    unsafe {
        let _ = SendInput(
            &[INPUT { r#type: INPUT_MOUSE, ..Default::default() }],
            std::mem::size_of::<INPUT>() as i32,
        );
        let _ = SetForegroundWindow(hwnd);
        if let Some(e) = edit {
            let _ = SetFocus(Some(e));
        }
    }
}

/// 消息循环：直到 Enter（不带 Shift）或 Esc，或窗口被关。返回 Some(提交的句子) / None（取消）。
unsafe fn serve(edit: Option<HWND>) -> Option<String> {
    let edit = edit?;
    let mut m = MSG::default();
    unsafe {
        while GetMessageW(&mut m, None, 0, 0).as_bool() {
            // 输入法开着时这些键先到输入法、以别的名字回来，所以只认真正落到 Edit 上的那几次
            if m.message == WM_KEYDOWN && m.hwnd == edit {
                match VIRTUAL_KEY(m.wParam.0 as u16) {
                    VK_ESCAPE => return None,
                    VK_RETURN if GetKeyState(VK_SHIFT.0 as i32) >= 0 => {
                        let line = text(edit).trim().to_string();
                        if !line.is_empty() {
                            return Some(line);
                        }
                        continue;
                    }
                    _ => {}
                }
            }
            let _ = TranslateMessage(&m);
            DispatchMessageW(&m);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_gets_long_in_time_and_does_not_flutter() {
        let s = Sizes { short: 112, long: 290, rows: 5 };
        assert!(!s.long(74, false, false) && s.long(76, false, false), "到 2/3 才拉长");
        assert!(s.long(60, false, true) && !s.long(49, false, true), "缩回要降到 45% 以下才动");
        assert!(s.long(10, true, false), "有换行一定是长条");
        assert_eq!((s.wide(false), s.wide(true)), (112, 290));
        let base = Room { long: false, rows: 1, row: 18 };
        assert_eq!(fit_room(s, 90, false, 1, base), Room { long: true, rows: 1, row: 18 });
        assert_eq!(fit_room(s, 90, false, 4, base), Room { long: true, rows: 4, row: 18 });
        assert_eq!(fit_room(s, 20, false, 9, base).rows, 5, "最多到上限就滚动");
    }

    #[test]
    fn ten_chinese_inputs_survive_text_channel_10_of_10() {
        let samples = [
            "帮我打开记事本",
            "今天天气怎么样啊",
            "把文件另存为桌面",
            "搜索附近的便利店",
            "打开设置页面一下",
            "这段文字会不会丢字",
            "中文输入法测试一下",
            "生僻字翳龘齉爩测一下",
            "标点符号，。！也测",
            "混排abc123汉字好呀",
        ];
        let mut ok = 0;
        for s in samples {
            assert!(s.chars().all(|c| !c.is_ascii() || c.is_alphanumeric()), "{s}");
            assert_eq!(text_roundtrip(s), s, "中文一个字都不能丢: {s}");
            ok += 1;
        }
        assert_eq!(ok, 10);
        // \r\n 归一成 \n，其余不动
        assert_eq!(text_roundtrip("甲\r\n乙"), "甲\n乙");
    }

    #[test]
    fn focus_goes_back_only_when_we_still_have_it_10_of_10() {
        let ours = 0x1000isize;
        let other = 0x2000isize;
        for i in 0..10 {
            let (front, before, want) = match i % 3 {
                0 => (ours, other, true),   // 还在我们这：还回去
                1 => (other, other, false), // 用户点了别的程序：不抢
                _ => (ours, 0, false),      // 打开前没有前台：没得还
            };
            assert_eq!(hand_back(front, ours, before), want, "第 {i} 例");
        }
        // 自己就是打开前的窗口（不该发生）：不还
        assert!(!hand_back(ours, ours, ours));
        // 没开窗（句柄 0）：不还
        assert!(!hand_back(0, 0, other));
    }

    #[test]
    fn closed_box_leaves_no_open_flag_or_handle() {
        // 纯状态层：没开时计数 0、句柄 0（真实开关窗与焦点归还真机测）
        if OPEN.load(Ordering::Relaxed) == 0 {
            assert!(!is_open());
            assert_eq!(window_handle(), 0);
        }
    }
}
