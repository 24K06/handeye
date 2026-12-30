//! Paired snapshot: foreground window info + UIA tree + screen frame, all sharing one tick stamp.
//! Both channels run on worker threads and are polled without blocking the caller.

#![allow(dead_code)] // parts are consumed by T-007 / T-008

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows::core::PWSTR;
use windows::Win32::Foundation::{CloseHandle, HWND, RECT};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetForegroundWindow, GetWindowRect, GetWindowTextLengthW, GetWindowTextW,
    GetWindowThreadProcessId,
};

use crate::capture::{CaptureStats, Capturer, Frame, FrameSource};
use crate::uia::{self, ComUiaSource, UiaLimits, UiaResult, UiaRunner, UiaSource, UiTree};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowInfo {
    pub hwnd: isize,
    pub pid: u32,
    pub process: String,
    pub title: String,
    pub class_name: String,
    /// Screen-coordinate rect: left, top, right, bottom.
    pub rect: [i32; 4],
}

fn window_text(hwnd: HWND) -> String {
    unsafe {
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; len as usize + 1];
        let n = GetWindowTextW(hwnd, &mut buf);
        if n <= 0 {
            return String::new();
        }
        String::from_utf16_lossy(&buf[..n as usize])
    }
}

fn window_class(hwnd: HWND) -> String {
    unsafe {
        let mut buf = [0u16; 256];
        let n = GetClassNameW(hwnd, &mut buf);
        if n <= 0 {
            return String::new();
        }
        String::from_utf16_lossy(&buf[..n as usize])
    }
}

fn process_name(pid: u32) -> String {
    if pid == 0 {
        return String::new();
    }
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return String::new();
        };
        let mut buf = [0u16; 1024];
        let mut size = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut size).is_ok();
        let _ = CloseHandle(handle);
        if !ok || size == 0 {
            return String::new();
        }
        let full = String::from_utf16_lossy(&buf[..size as usize]);
        full.rsplit(['\\', '/']).next().unwrap_or("").to_string()
    }
}

/// Reads the current foreground window through Win32. Fast and non-blocking.
pub fn foreground_window() -> Option<WindowInfo> {
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.0.is_null() {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let mut rect = RECT::default();
        let rect = if GetWindowRect(hwnd, &mut rect).is_ok() {
            [rect.left, rect.top, rect.right, rect.bottom]
        } else {
            [0, 0, 0, 0]
        };
        Some(WindowInfo {
            hwnd: hwnd.0 as isize,
            pid,
            process: process_name(pid),
            title: window_text(hwnd),
            class_name: window_class(hwnd),
            rect,
        })
    }
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Stamp assigned once per decision tick; both channels carry the same stamp.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TickStamp {
    pub tick: u64,
    pub unix_ms: u64,
}

#[derive(Clone, Debug)]
pub struct SenseConfig {
    pub uia: UiaLimits,
}

impl Default for SenseConfig {
    fn default() -> Self {
        Self {
            uia: UiaLimits::from_env(),
        }
    }
}

impl SenseConfig {
    pub fn with_limits(limits: UiaLimits) -> Self {
        Self {
            uia: limits.sanitized(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UiaChannel {
    Tree(UiTree),
    Empty,
    Denied(String),
    Timeout,
    Busy,
    Failed(String),
}

impl UiaChannel {
    pub fn name(&self) -> &'static str {
        match self {
            UiaChannel::Tree(_) => "tree",
            UiaChannel::Empty => "empty",
            UiaChannel::Denied(_) => "denied",
            UiaChannel::Timeout => "timeout",
            UiaChannel::Busy => "busy",
            UiaChannel::Failed(_) => "failed",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameStatus {
    Ok,
    Timeout,
    Failed,
}

impl FrameStatus {
    pub fn name(self) -> &'static str {
        match self {
            FrameStatus::Ok => "ok",
            FrameStatus::Timeout => "timeout",
            FrameStatus::Failed => "failed",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    /// Decision tick stamp shared by all channels.
    pub stamp: TickStamp,
    /// Foreground window observed at tick start.
    pub window: Option<WindowInfo>,
    pub uia: UiaChannel,
    /// Always equals `stamp` when the UIA channel was requested for this tick.
    pub uia_stamp: Option<TickStamp>,
    pub frame: Option<Frame>,
    pub frame_stamp: Option<TickStamp>,
    pub frame_status: FrameStatus,
    pub frame_error: Option<String>,
    /// Foreground window changed while collecting.
    pub stale: bool,
    pub elapsed_ms: u64,
}

impl Snapshot {
    pub fn uia_stamp_consistent(&self) -> bool {
        self.uia_stamp == Some(self.stamp)
    }

    pub fn frame_stamp_consistent(&self) -> bool {
        match self.frame {
            Some(_) => self.frame_stamp == Some(self.stamp),
            None => true,
        }
    }

    /// Control tree hwnd and frame hwnd must both equal the foreground window hwnd.
    pub fn window_identity_consistent(&self) -> bool {
        let win = match &self.window {
            Some(w) => w,
            None => return true,
        };
        if let Some(f) = &self.frame {
            if f.hwnd != win.hwnd {
                return false;
            }
        }
        if let UiaChannel::Tree(t) = &self.uia {
            if t.hwnd != win.hwnd {
                return false;
            }
        }
        true
    }

    pub fn uia_nodes(&self) -> usize {
        match &self.uia {
            UiaChannel::Tree(t) => t.nodes.len(),
            _ => 0,
        }
    }

    /// Neutral factual one-liner for logs (no window title or control text).
    pub fn summary(&self) -> String {
        let hwnd = self
            .window
            .as_ref()
            .map(|w| format!("0x{:X}", w.hwnd))
            .unwrap_or_else(|| "none".to_string());
        let title_len = self.window.as_ref().map(|w| w.title.chars().count()).unwrap_or(0);
        let frame = self
            .frame
            .as_ref()
            .map(|f| format!("{}x{}:{}:{}b", f.width, f.height, f.backend.name(), f.bytes()))
            .unwrap_or_else(|| "none".to_string());
        format!(
            "sense tick={} hwnd={} title_len={} uia={} nodes={} frame={} frame_status={} stale={} elapsed_ms={}",
            self.stamp.tick,
            hwnd,
            title_len,
            self.uia.name(),
            self.uia_nodes(),
            frame,
            self.frame_status.name(),
            self.stale,
            self.elapsed_ms
        )
    }
}

struct InFlightGuard(Arc<AtomicUsize>);

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

type WindowProbe = Box<dyn Fn() -> Option<WindowInfo> + Send + Sync>;

/// Collects paired snapshots. `begin` returns immediately; `poll` never blocks.
pub struct Senser {
    cfg: SenseConfig,
    uia: UiaRunner,
    frames: Arc<Mutex<Box<dyn FrameSource>>>,
    frame_in_flight: Arc<AtomicUsize>,
    max_frame_in_flight: usize,
    probe: WindowProbe,
    tick: u64,
}

/// Handle for one in-flight decision tick.
pub struct Pending {
    pub stamp: TickStamp,
    pub window: Option<WindowInfo>,
    uia_rx: Receiver<UiaResult>,
    frame_rx: Receiver<Result<Frame, String>>,
    uia: Option<UiaChannel>,
    frame: Option<Result<Frame, String>>,
    started: Instant,
}

impl Pending {
    pub fn is_ready(&self) -> bool {
        self.uia.is_some() && self.frame.is_some()
    }
    pub fn started(&self) -> Instant {
        self.started
    }
}

impl Senser {
    pub fn new(cfg: SenseConfig) -> Self {
        Self::with_sources(
            cfg,
            Arc::new(ComUiaSource),
            Arc::new(Mutex::new(Box::new(Capturer::new()) as Box<dyn FrameSource>)),
            Box::new(foreground_window),
        )
    }

    pub fn with_sources(
        cfg: SenseConfig,
        uia: Arc<dyn UiaSource>,
        frames: Arc<Mutex<Box<dyn FrameSource>>>,
        probe: WindowProbe,
    ) -> Self {
        Self {
            cfg,
            uia: UiaRunner::new(uia),
            frames,
            frame_in_flight: Arc::new(AtomicUsize::new(0)),
            max_frame_in_flight: 2,
            probe,
            tick: 0,
        }
    }

    pub fn config(&self) -> &SenseConfig {
        &self.cfg
    }

    pub fn uia_in_flight(&self) -> usize {
        self.uia.in_flight()
    }

    pub fn frame_in_flight(&self) -> usize {
        self.frame_in_flight.load(Ordering::SeqCst)
    }

    /// Issues both channels for one decision tick and returns immediately.
    pub fn begin(&mut self) -> Pending {
        self.tick += 1;
        let stamp = TickStamp {
            tick: self.tick,
            unix_ms: unix_ms(),
        };
        let started = Instant::now();
        let window = (self.probe)();
        let hwnd = window.as_ref().map(|w| w.hwnd).unwrap_or(0);

        let uia_rx = self.uia.request(hwnd, self.cfg.uia);

        let (ftx, frx) = mpsc::channel();
        let prev = self.frame_in_flight.fetch_add(1, Ordering::SeqCst);
        if prev >= self.max_frame_in_flight {
            self.frame_in_flight.fetch_sub(1, Ordering::SeqCst);
            let _ = ftx.send(Err("capture_busy".to_string()));
        } else {
            let guard = InFlightGuard(self.frame_in_flight.clone());
            let source = self.frames.clone();
            let spawned = std::thread::Builder::new()
                .name("handeye-capture".to_string())
                .spawn(move || {
                    let _guard = guard;
                    let res = match source.lock() {
                        Ok(mut s) => s.capture(hwnd),
                        Err(_) => Err("capture_lock_poisoned".to_string()),
                    };
                    let _ = ftx.send(res);
                });
            if spawned.is_err() {
                // channel closed; poll maps disconnect to Failed
            }
        }

        Pending {
            stamp,
            window,
            uia_rx,
            frame_rx: frx,
            uia: None,
            frame: None,
            started,
        }
    }

    /// Non-blocking progress. Returns a snapshot once both channels answered or the time budget
    /// (UIA timeout, default 100ms) elapsed. Never waits.
    pub fn poll(&mut self, p: &mut Pending) -> Option<Snapshot> {
        if p.uia.is_none() {
            if let Some(r) = uia::poll_result(&p.uia_rx) {
                p.uia = Some(match r {
                    Ok(UiaResult::Tree(t)) => UiaChannel::Tree(t),
                    Ok(UiaResult::Empty) => UiaChannel::Empty,
                    Ok(UiaResult::Denied(e)) => UiaChannel::Denied(e),
                    Ok(UiaResult::Busy) => UiaChannel::Busy,
                    Ok(UiaResult::Failed(e)) => UiaChannel::Failed(e),
                    Err(e) => UiaChannel::Failed(e),
                });
            }
        }
        if p.frame.is_none() {
            if let Some(r) = uia::poll_result(&p.frame_rx) {
                p.frame = Some(match r {
                    Ok(v) => v,
                    Err(e) => Err(e),
                });
            }
        }
        let budget = Duration::from_millis(self.cfg.uia.timeout_ms);
        let expired = p.started.elapsed() >= budget;
        if !(p.is_ready() || expired) {
            return None;
        }

        let elapsed_ms = p.started.elapsed().as_millis() as u64;
        let uia = p.uia.take().unwrap_or(UiaChannel::Timeout);
        let (frame, frame_status, frame_error) = match p.frame.take() {
            Some(Ok(f)) => (Some(f), FrameStatus::Ok, None),
            Some(Err(e)) => (None, FrameStatus::Failed, Some(e)),
            None => (None, FrameStatus::Timeout, None),
        };
        let frame_stamp = frame.as_ref().map(|_| p.stamp);
        let current = (self.probe)();
        let stale = match (&p.window, &current) {
            (Some(a), Some(b)) => a.hwnd != b.hwnd,
            (None, None) => false,
            _ => true,
        };
        Some(Snapshot {
            stamp: p.stamp,
            window: p.window.clone(),
            uia,
            uia_stamp: Some(p.stamp),
            frame,
            frame_stamp,
            frame_status,
            frame_error,
            stale,
            elapsed_ms,
        })
    }

    /// Convenience for CLI/probe/tests: collects one snapshot while polling with short sleeps.
    /// Never used by the main event loop (which calls begin/poll directly).
    pub fn collect(&mut self) -> Snapshot {
        let mut p = self.begin();
        loop {
            if let Some(s) = self.poll(&mut p) {
                return s;
            }
            std::thread::yield_now();
        }
    }
}

/// Builds a one-line status for the capture stats (for logs).
pub fn capture_stats_summary(s: &CaptureStats) -> String {
    format!(
        "gdi_calls={} dxgi_calls={} dxgi_fallbacks={}",
        s.gdi_calls, s.dxgi_calls, s.dxgi_fallbacks
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::{BackendKind, Frame};
    use crate::uia::{UiNode, UiTree};
    use std::sync::atomic::AtomicUsize;

    fn fake_window(hwnd: isize) -> WindowInfo {
        WindowInfo {
            hwnd,
            pid: 4242,
            process: "fake.exe".to_string(),
            title: "Fake Window".to_string(),
            class_name: "FakeClass".to_string(),
            rect: [0, 0, 640, 480],
        }
    }

    type FnUia = Box<dyn Fn(isize) -> UiaResult + Send + Sync>;
    struct ClosureUia(FnUia);
    impl UiaSource for ClosureUia {
        fn capture(&self, hwnd: isize, _limits: &UiaLimits) -> UiaResult {
            (self.0)(hwnd)
        }
    }

    type FnFrames = Box<dyn Fn(isize) -> Result<Frame, String> + Send>;
    struct ClosureFrames(FnFrames);
    impl FrameSource for ClosureFrames {
        fn capture(&mut self, hwnd: isize) -> Result<Frame, String> {
            (self.0)(hwnd)
        }
    }

    fn echo_tree(hwnd: isize) -> UiaResult {
        UiaResult::Tree(UiTree {
            hwnd,
            nodes: vec![
                UiNode {
                    depth: 0,
                    name: "Fake Window".to_string(),
                    control_type: 50032,
                    automation_id: String::new(),
                    rect: [0, 0, 640, 480],
                    visible: true,
                    enabled: true,
                    has_invoke: false,
                    has_value: false,
                    has_toggle: false,
                },
                UiNode {
                    depth: 1,
                    name: "OK".to_string(),
                    control_type: 50000,
                    automation_id: "okBtn".to_string(),
                    rect: [10, 10, 80, 40],
                    visible: true,
                    enabled: true,
                    has_invoke: true,
                    has_value: false,
                    has_toggle: false,
                },
            ],
            depth_truncated: false,
            nodes_truncated: false,
            timed_out: false,
            elapsed_us: 50,
        })
    }

    fn good_frame(hwnd: isize) -> Result<Frame, String> {
        let mut f = Frame::new(8, 8, 0, 0, vec![0u8; 8 * 8 * 4], hwnd, BackendKind::Fake);
        for p in f.bgra.chunks_exact_mut(4) {
            p.copy_from_slice(&[12, 34, 56, 255]);
        }
        Ok(f)
    }

    fn wait_snapshot(s: &mut Senser, p: &mut Pending) -> (Snapshot, Duration, usize) {
        // Simulates a non-blocking loop: poll often, sleep 1ms, measure the slowest poll call.
        let mut max_poll = Duration::ZERO;
        let mut over_20ms = 0usize;
        loop {
            let t0 = Instant::now();
            let got = s.poll(p);
            let dt = t0.elapsed();
            if dt > max_poll {
                max_poll = dt;
            }
            if dt > Duration::from_millis(20) {
                over_20ms += 1;
            }
            if let Some(sn) = got {
                return (sn, max_poll, over_20ms);
            }
            std::thread::yield_now();
        }
    }

    #[test]
    fn timestamps_and_window_identity_consistent_for_200_ticks() {
        let hwnd = 0x1001isize;
        let mut senser = Senser::with_sources(
            SenseConfig::with_limits(UiaLimits::default()),
            Arc::new(ClosureUia(Box::new(echo_tree))),
            Arc::new(Mutex::new(Box::new(ClosureFrames(Box::new(good_frame))) as Box<dyn FrameSource>)),
            Box::new(move || Some(fake_window(hwnd))),
        );
        let mut consistent = 0usize;
        let mut with_both = 0usize;
        for _ in 0..200 {
            let mut p = senser.begin();
            let (sn, _, _) = wait_snapshot(&mut senser, &mut p);
            assert_eq!(sn.frame_status, FrameStatus::Ok);
            assert_eq!(sn.uia.name(), "tree");
            assert!(!sn.stale);
            let both = sn.uia_stamp_consistent() && sn.frame_stamp_consistent();
            let ident = sn.window_identity_consistent();
            if both && ident {
                consistent += 1;
            }
            if sn.frame.is_some() {
                with_both += 1;
            }
        }
        assert_eq!(with_both, 200);
        assert_eq!(consistent, 200);
    }

    #[test]
    fn uia_timeout_does_not_block_loop_and_vision_still_works() {
        let hwnd = 0x2002isize;
        let mut senser = Senser::with_sources(
            SenseConfig::with_limits(UiaLimits {
                max_depth: 4,
                max_nodes: 50,
                timeout_ms: 100,
            }),
            Arc::new(ClosureUia(Box::new(move |_h| {
                std::thread::sleep(Duration::from_millis(400));
                echo_tree(0x2002)
            }))),
            Arc::new(Mutex::new(Box::new(ClosureFrames(Box::new(good_frame))) as Box<dyn FrameSource>)),
            Box::new(move || Some(fake_window(hwnd))),
        );
        let t0 = Instant::now();
        let mut p = senser.begin();
        let (sn, max_poll, over_20ms) = wait_snapshot(&mut senser, &mut p);
        let total = t0.elapsed();
        assert_eq!(sn.uia, UiaChannel::Timeout);
        assert_eq!(sn.frame_status, FrameStatus::Ok);
        assert!(sn.frame.is_some(), "vision channel must still produce a frame");
        assert!(sn.uia_stamp_consistent() && sn.frame_stamp_consistent());
        assert!(
            total < Duration::from_millis(250),
            "timeout should end near 100ms, got {:?}",
            total
        );
        assert_eq!(over_20ms, 0, "no poll may block the loop");
        assert!(max_poll < Duration::from_millis(20), "max poll {:?}", max_poll);
        // snapshot still carries the shared tick stamp
        assert_eq!(sn.frame.as_ref().unwrap().hwnd, hwnd);
    }

    #[test]
    fn denied_or_empty_uia_still_yields_frame() {
        for variant in 0..2 {
            let hwnd = 0x3003isize;
            let fake = ClosureUia(Box::new(move |_h| match variant {
                0 => UiaResult::Denied("access_denied 0x80070005".to_string()),
                _ => UiaResult::Empty,
            }));
            let mut senser = Senser::with_sources(
                SenseConfig::default(),
                Arc::new(fake),
                Arc::new(Mutex::new(Box::new(ClosureFrames(Box::new(good_frame))) as Box<dyn FrameSource>)),
                Box::new(move || Some(fake_window(hwnd))),
            );
            let mut p = senser.begin();
            let (sn, _, _) = wait_snapshot(&mut senser, &mut p);
            match variant {
                0 => assert!(matches!(sn.uia, UiaChannel::Denied(_))),
                _ => assert_eq!(sn.uia, UiaChannel::Empty),
            }
            assert_eq!(sn.frame_status, FrameStatus::Ok);
            let f = sn.frame.as_ref().expect("frame must exist");
            assert!(!f.is_black());
            assert_eq!(f.hwnd, hwnd);
            assert!(sn.uia_stamp_consistent() && sn.frame_stamp_consistent());
            assert!(sn.window_identity_consistent());
        }
    }

    #[test]
    fn limits_flow_from_config_to_uia_channel() {
        let seen = Arc::new(Mutex::new(None::<UiaLimits>));
        let seen2 = seen.clone();
        struct RecordUia(Arc<Mutex<Option<UiaLimits>>>);
        impl UiaSource for RecordUia {
            fn capture(&self, hwnd: isize, limits: &UiaLimits) -> UiaResult {
                *self.0.lock().unwrap() = Some(*limits);
                echo_tree(hwnd)
            }
        }
        let limits = UiaLimits {
            max_depth: 2,
            max_nodes: 3,
            timeout_ms: 50,
        };
        let hwnd = 0x4004isize;
        let mut senser = Senser::with_sources(
            SenseConfig::with_limits(limits),
            Arc::new(RecordUia(seen2)),
            Arc::new(Mutex::new(Box::new(ClosureFrames(Box::new(good_frame))) as Box<dyn FrameSource>)),
            Box::new(move || Some(fake_window(hwnd))),
        );
        let sn = senser.collect();
        assert_eq!(*seen.lock().unwrap(), Some(limits));
        assert_eq!(sn.uia_nodes(), 2);
    }

    #[test]
    fn stale_flag_set_when_foreground_changes() {
        let current = Arc::new(AtomicUsize::new(0x5005));
        let cur2 = current.clone();
        let mut senser = Senser::with_sources(
            SenseConfig::default(),
            Arc::new(ClosureUia(Box::new(echo_tree))),
            Arc::new(Mutex::new(Box::new(ClosureFrames(Box::new(|h| {
                std::thread::sleep(Duration::from_millis(20));
                good_frame(h)
            }))) as Box<dyn FrameSource>)),
            Box::new(move || {
                let h = cur2.load(Ordering::SeqCst) as isize;
                Some(WindowInfo {
                    hwnd: h,
                    ..fake_window(h)
                })
            }),
        );
        let mut p = senser.begin();
        // foreground switches while channels are collecting
        current.store(0x6006, Ordering::SeqCst);
        let (sn, _, _) = wait_snapshot(&mut senser, &mut p);
        assert!(sn.stale, "stale must be flagged when foreground window changes");
        assert_eq!(sn.window.unwrap().hwnd, 0x5005);
    }

    #[test]
    fn snapshot_summary_is_neutral_and_has_no_title() {
        let hwnd = 0x7007isize;
        let mut senser = Senser::with_sources(
            SenseConfig::default(),
            Arc::new(ClosureUia(Box::new(echo_tree))),
            Arc::new(Mutex::new(Box::new(ClosureFrames(Box::new(good_frame))) as Box<dyn FrameSource>)),
            Box::new(move || Some(fake_window(hwnd))),
        );
        let sn = senser.collect();
        let line = sn.summary();
        assert!(line.contains("uia=tree"));
        assert!(line.contains("nodes=2"));
        assert!(!line.contains("Fake Window"));
        assert!(line.contains("title_len=11"));
    }

    // ---- Real desktop integration tests (create own test window; no network, no external app) ----

    struct TestWindow {
        hwnd: windows::Win32::Foundation::HWND,
    }

    impl Drop for TestWindow {
        fn drop(&mut self) {
            unsafe {
                let _ = windows::Win32::UI::WindowsAndMessaging::DestroyWindow(self.hwnd);
            }
        }
    }

    unsafe extern "system" fn sense_test_wndproc(
        hwnd: windows::Win32::Foundation::HWND,
        msg: u32,
        wp: windows::Win32::Foundation::WPARAM,
        lp: windows::Win32::Foundation::LPARAM,
    ) -> windows::Win32::Foundation::LRESULT {
        unsafe { windows::Win32::UI::WindowsAndMessaging::DefWindowProcW(hwnd, msg, wp, lp) }
    }


    /// Brings the test window to the foreground even when the test process does not own the
    /// current foreground lock (AttachThreadInput to the foreground thread, then detach).

    /// Pumps the test thread's window messages while waiting: the test window is owned by this
    /// thread, and UIA calls into it from the worker need this thread to dispatch messages.
    fn collect_pumping(senser: &mut Senser) -> Snapshot {
        use windows::Win32::UI::WindowsAndMessaging::{
            DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE,
        };
        let mut p = senser.begin();
        let start = Instant::now();
        loop {
            if let Some(sn) = senser.poll(&mut p) {
                return sn;
            }
            unsafe {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            if start.elapsed() > Duration::from_secs(3) {
                panic!("snapshot did not finish within 3s");
            }
            std::thread::yield_now();
        }
    }

    fn force_foreground(hwnd: windows::Win32::Foundation::HWND) {
        use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
        use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
        use windows::Win32::UI::WindowsAndMessaging::{
            BringWindowToTop, GetWindowThreadProcessId, SetForegroundWindow,
        };
        unsafe {
            let fg = GetForegroundWindow();
            if fg == hwnd {
                return;
            }
            let fg_tid = GetWindowThreadProcessId(fg, None);
            let cur_tid = GetCurrentThreadId();
            let attached = fg_tid != 0 && AttachThreadInput(cur_tid, fg_tid, true).as_bool();
            let _ = BringWindowToTop(hwnd);
            let _ = SetForegroundWindow(hwnd);
            let _ = SetFocus(Some(hwnd));
            if attached {
                let _ = AttachThreadInput(cur_tid, fg_tid, false);
            }
            for _ in 0..100 {
                if GetForegroundWindow() == hwnd {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    fn create_test_window() -> TestWindow {
        use windows::core::w;
        use windows::Win32::Foundation::HINSTANCE;
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, RegisterClassW, ShowWindow, HMENU,
            SW_SHOW, WINDOW_EX_STYLE, WNDCLASSW, WS_BORDER, WS_CHILD, WS_OVERLAPPEDWINDOW,
            WS_VISIBLE,
        };
        let _ = DefWindowProcW;
        unsafe {
            let hmod = GetModuleHandleW(None).expect("module handle");
            let hinst = HINSTANCE(hmod.0);
            let class = w!("HandEyeSenseTestWnd");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(sense_test_wndproc),
                hInstance: hinst,
                lpszClassName: class,
                ..Default::default()
            };
            RegisterClassW(&wc);
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                w!("HandEye Sensing Test"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                120,
                120,
                460,
                320,
                None,
                None,
                Some(hinst),
                None,
            )
            .expect("create test window");
            let _ = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("BUTTON"),
                w!("OK"),
                WS_CHILD | WS_VISIBLE,
                20,
                20,
                90,
                30,
                Some(hwnd),
                Some(HMENU(1 as *mut core::ffi::c_void)),
                Some(hinst),
                None,
            )
            .expect("create button");
            let _ = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("EDIT"),
                w!("hello"),
                WS_CHILD | WS_VISIBLE | WS_BORDER,
                20,
                70,
                220,
                26,
                Some(hwnd),
                Some(HMENU(2 as *mut core::ffi::c_void)),
                Some(hinst),
                None,
            )
            .expect("create edit");
            let _ = ShowWindow(hwnd, SW_SHOW);
            force_foreground(hwnd);
            TestWindow { hwnd }
        }
    }

    #[test]
    fn real_window_snapshot_has_tree_frame_and_consistent_identity() {
        let _guard = crate::TEST_DESKTOP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let win = create_test_window();
        let expected = win.hwnd.0 as isize;
        assert_eq!(
            unsafe { GetForegroundWindow() },
            win.hwnd,
            "test window must be foreground to exercise foreground-only sensing"
        );

        let mut senser = Senser::new(SenseConfig::with_limits(UiaLimits::default()));
        let snap = collect_pumping(&mut senser);

        assert_eq!(snap.window.as_ref().unwrap().hwnd, expected);
        let tree = match &snap.uia {
            UiaChannel::Tree(t) => t,
            other => panic!("expected real UIA tree, got {:?}", other),
        };
        assert_eq!(tree.hwnd, expected);
        assert!(tree.nodes.len() >= 3, "expected root + button + edit, got {}", tree.nodes.len());
        assert!(!tree.timed_out);
        assert!(tree.elapsed_us > 0);

        let button = tree
            .nodes
            .iter()
            .find(|n| n.name == "OK")
            .expect("button node named OK");
        assert_eq!(button.control_type, 50000, "button control type");
        assert!(button.has_invoke, "button must expose Invoke pattern");
        assert!(button.visible);
        assert!(button.rect[2] > button.rect[0] && button.rect[3] > button.rect[1]);

        let edit = tree
            .nodes
            .iter()
            .find(|n| n.control_type == 50004)
            .expect("edit control node");
        assert!(edit.has_value, "edit must expose Value pattern");

        let frame = snap.frame.as_ref().expect("real frame");
        assert_eq!(snap.frame_status, FrameStatus::Ok);
        assert_eq!(frame.hwnd, expected);
        assert_eq!(frame.backend, BackendKind::Gdi, "dxgi must stay lazy by default");
        assert!(!frame.is_black());
        assert_eq!(frame.bgra.len(), (frame.width as usize) * (frame.height as usize) * 4);
        let area = crate::capture::monitor_area_for(expected);
        assert_eq!((frame.width as i32, frame.height as i32), (area.width, area.height));
        // UIA rects and the frame share screen coordinates: the button rect maps into the frame.
        let local = frame.local_rect(button.rect).expect("button rect inside frame");
        assert!(local[2] > 0 && local[3] > 0);

        assert!(snap.uia_stamp_consistent());
        assert!(snap.frame_stamp_consistent());
        assert!(snap.window_identity_consistent());
        assert!(!snap.stale);
    }

    #[test]
    fn real_limits_take_effect_on_live_tree() {
        let _guard = crate::TEST_DESKTOP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let win = create_test_window();
        assert_eq!(unsafe { GetForegroundWindow() }, win.hwnd);
        let limits = UiaLimits {
            max_depth: 0,
            max_nodes: 2,
            timeout_ms: 100,
        };
        let mut senser = Senser::new(SenseConfig::with_limits(limits));
        let snap = collect_pumping(&mut senser);
        let tree = match &snap.uia {
            UiaChannel::Tree(t) => t,
            other => panic!("expected real UIA tree, got {:?}", other),
        };
        assert!(tree.nodes.len() <= 2, "node cap must hold, got {}", tree.nodes.len());
        assert!(tree.nodes.iter().all(|n| n.depth <= 0), "depth cap must hold");
        assert!(tree.nodes_truncated || tree.depth_truncated, "truncation must be reported");
    }

}
