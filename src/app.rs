//! app.rs — 程序外壳（T-034）：单实例互斥、二次启动唤出已有实例、工作线程按新配置热重启。
//!
//! 学 SayHand 的做法：
//!   * 只跑一个：开始时创建一个带名字的互斥体，第二次启动拿不到就说明已有实例——不再开第二份，
//!     而是找到已有窗口把它唤出来并置前（不抢焦点），然后自己退出；
//!   * 界面常驻、工作线程来来去去：设置文件一有新内容就把工作线程按新配置重起一代，
//!     界面线程不动、程序不退出；每重起一代记 1 条日志。
//!
//! Reference note: only the approach was learned from SayHand `app.rs` / `tray.rs`; no code was
//! copied from it.

#![allow(dead_code)]

use crate::logging::{Channel, Logger};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, HWND, LPARAM, WPARAM,
};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, FindWindowW, GetWindowThreadProcessId, PostMessageW, SetWindowPos,
    ShowWindow, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW,
    SW_SHOWNOACTIVATE,
};

/// 默认互斥体名（Local\ = 当前登录会话内唯一）。
pub const INSTANCE_MUTEX: &str = "Local\\HandEye.instance";
/// 多久看一次设置文件有没有变（毫秒）：改了 3 秒内工作线程按新配置重起。
pub const DEFAULT_POLL_MS: u64 = 400;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

// ---- 单实例 ----

/// 持有它就代表「本进程是唯一实例」；进程结束（或 drop）时释放。
pub struct SingleInstance {
    handle: HANDLE,
}

unsafe impl Send for SingleInstance {}
unsafe impl Sync for SingleInstance {}

impl Drop for SingleInstance {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

/// 抢「只运行一个」的位子：Some = 本进程是唯一实例（互斥体一直持有）；None = 已有实例在跑。
pub fn try_acquire(name: &str) -> Option<SingleInstance> {
    let w = wide(name);
    unsafe {
        match CreateMutexW(None, false, PCWSTR(w.as_ptr())) {
            Ok(h) => {
                if GetLastError() == ERROR_ALREADY_EXISTS {
                    let _ = CloseHandle(h);
                    None
                } else {
                    Some(SingleInstance { handle: h })
                }
            }
            Err(_) => None,
        }
    }
}

/// 找到已有的实例窗口（按类名），把它唤出来并置前（不抢焦点），再发一条「又启动了一次」消息。
/// 返回 true = 找到了并已唤出。
pub fn wake_existing(class: &str, msg: u32) -> bool {
    let cw = wide(class);
    unsafe {
        let hwnd: HWND = match FindWindowW(PCWSTR(cw.as_ptr()), PCWSTR::null()) {
            Ok(h) if !h.0.is_null() => h,
            _ => return false,
        };
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid != 0 {
            let _ = AllowSetForegroundWindow(pid);
        }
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
        let _ = PostMessageW(Some(hwnd), msg, WPARAM(0), LPARAM(0));
        true
    }
}

// ---- 工作线程热重启 ----

/// 一种能做「按新设置重起」的工作线程（真机是 `ThreadWorker`，测试用假的）。
pub trait Worker: Send {
    /// 停掉旧的一代，按 `settings_text` 起新的一代。
    fn restart(&mut self, settings_text: &str);
    fn stop(&mut self);
}

/// 真正的工作循环（T-039）每一次被起起来时拿到的东西。
pub struct WorkerRun {
    /// 置位表示这一代要收工（设置变了，或程序要退）。
    pub stop: Arc<AtomicBool>,
    /// 1 = 第一次启动；之后每改一次设置加 1。
    pub generation: u32,
    /// 上一代被换掉时正忙着（在听 / 有任务在跑）——新的一代要提示「设置已更新，请再说一次」。
    pub prev_busy: bool,
    /// 这一代忙着时置位，下一代替换它之前据此判断。
    pub busy: Arc<AtomicBool>,
}

/// 工作循环本体（daemon 的 `run_loop`；测试用假的）。
pub type LoopFn = Arc<dyn Fn(WorkerRun) + Send + Sync>;

/// 真机工作线程：一个受 `stop` 标志控制的线程；重起 = 置位旧标志、等它退出、再起新线程。
pub struct ThreadWorker {
    name: String,
    stop: Option<Arc<AtomicBool>>,
    join: Option<JoinHandle<()>>,
    pub settings: String,
    pub generation: u32,
    log: Option<Logger>,
    /// T-039：真工作循环；为空时仍是原来的 20ms 占位循环（既有行为不动）。
    run: Option<LoopFn>,
    busy: Arc<AtomicBool>,
}

impl ThreadWorker {
    pub fn new(name: &str, log: Option<Logger>) -> Self {
        Self {
            name: name.to_string(),
            stop: None,
            join: None,
            settings: String::new(),
            generation: 0,
            log,
            run: None,
            busy: Arc::new(AtomicBool::new(false)),
        }
    }

    /// 带真工作循环的 `ThreadWorker`：每次起新的一代都调用 `run(WorkerRun)`。
    pub fn with_loop(name: &str, log: Option<Logger>, run: LoopFn) -> Self {
        let mut w = Self::new(name, log);
        w.run = Some(run);
        w
    }
}

impl Worker for ThreadWorker {
    fn restart(&mut self, settings_text: &str) {
        let prev_busy = self.busy.load(Ordering::Relaxed);
        self.stop();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let name = self.name.clone();
        let text = settings_text.to_string();
        let gen = self.generation + 1;
        let log = self.log.take();
        if let Some(l) = &log {
            let _ = l.log(
                Channel::System,
                &format!("worker start gen={} bytes={}", gen, text.len()),
            );
        }
        let busy = Arc::new(AtomicBool::new(false));
        let busy2 = busy.clone();
        let run = self.run.clone();
        let join = std::thread::Builder::new().name(name).spawn(move || {
            match run {
                Some(f) => f(WorkerRun {
                    stop: stop2,
                    generation: gen,
                    prev_busy,
                    busy: busy2,
                }),
                None => {
                    // 占位工作循环（没配真循环时保持旧行为）：每 20ms 看一眼是否要求停下。
                    while !stop2.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                }
            }
        });
        self.log = log;
        self.stop = Some(stop);
        self.busy = busy;
        self.join = join.ok();
        self.settings = text.to_string();
        self.generation = gen;
    }

    fn stop(&mut self) {
        if let Some(s) = self.stop.take() {
            s.store(true, Ordering::Relaxed);
        }
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

impl Drop for ThreadWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

/// 监督工作线程：设置文件或设置文本一变，就在 3 秒内按新配置重起工作线程；界面线程不动。
pub struct Supervisor<W: Worker> {
    worker: W,
    last_text: String,
    poll_ms: u64,
    log: Option<Logger>,
    /// 已经因为「设置变了」重起过几代（不含初代）。
    pub restarts: u32,
}

impl<W: Worker> Supervisor<W> {
    /// `initial_text`：当前生效的设置文本（先起第一代由调用方做，或这里就启动）。
    pub fn new(mut worker: W, initial_text: String, poll_ms: u64, log: Option<Logger>) -> Self {
        worker.restart(&initial_text);
        Self {
            worker,
            last_text: initial_text,
            poll_ms: poll_ms.max(20),
            log,
            restarts: 0,
        }
    }

    /// 看一眼新的设置文本：变了就重起工作线程并记 1 条日志，返回是否重起。
    pub fn poll(&mut self, new_text: &str) -> bool {
        if new_text == self.last_text {
            return false;
        }
        self.last_text = new_text.to_string();
        self.worker.restart(&self.last_text);
        self.restarts += 1;
        if let Some(l) = &self.log {
            let _ = l.log(
                Channel::System,
                &format!(
                    "worker restart reason=settings gen={} bytes={}",
                    self.restarts + 1,
                    self.last_text.len()
                ),
            );
        }
        true
    }

    /// 读设置文件，变了就重起。
    pub fn poll_file(&mut self, path: &Path) -> bool {
        match fs::read_to_string(path) {
            Ok(t) => self.poll(&t),
            Err(_) => false,
        }
    }

    /// 一直看着设置文件，直到 `stop` 置位。返回重起次数。
    pub fn run(&mut self, path: &Path, stop: &Arc<AtomicBool>) -> u32 {
        let mut n = 0u32;
        while !stop.load(Ordering::Relaxed) {
            if self.poll_file(path) {
                n += 1;
            }
            std::thread::sleep(Duration::from_millis(self.poll_ms));
        }
        n
    }

    pub fn stop(&mut self) {
        self.worker.stop();
    }
}

impl<W: Worker> Drop for Supervisor<W> {
    fn drop(&mut self) {
        self.worker.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[derive(Default)]
    struct FakeWorker {
        texts: Vec<String>,
        stops: usize,
    }

    impl Worker for FakeWorker {
        fn restart(&mut self, settings_text: &str) {
            self.texts.push(settings_text.to_string());
        }
        fn stop(&mut self) {
            self.stops += 1;
        }
    }

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("handeye_app_{}_{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn single_instance_only_one_primary_5_of_5() {
        // 5 轮：每轮 5 个「启动者」同时抢同一个互斥体，只能有一个拿到（其余是二次启动，会直接退出）。
        for trial in 0..5u32 {
            let name = format!("Local\\HandEyeTest_{}_{}", std::process::id(), trial);
            let mut holders: Vec<SingleInstance> = Vec::new();
            let mut got = 0usize;
            let (tx, rx) = mpsc::channel();
            for _ in 0..5 {
                let n = name.clone();
                let tx2 = tx.clone();
                std::thread::spawn(move || {
                    let held = try_acquire(&n);
                    let ok = held.is_some();
                    let _ = tx2.send((ok, held));
                });
            }
            drop(tx);
            for _ in 0..5 {
                let (ok, held) = rx.recv().unwrap();
                if ok {
                    got += 1;
                    holders.push(held.unwrap());
                }
            }
            assert_eq!(got, 1, "trial {}: exactly one primary", trial);
            // 拿着的时候再抢一次也拿不到
            assert!(try_acquire(&name).is_none(), "trial {}: second launch must not become primary", trial);
            drop(holders);
            // 释放之后又能抢到
            assert!(try_acquire(&name).is_some(), "trial {}: released mutex can be taken again", trial);
        }
    }

    #[test]
    fn worker_hot_restart_within_3s_three_of_3_one_log_each() {
        for trial in 0..3u32 {
            let dir = temp_dir(&format!("hot{}", trial));
            let path = dir.join("settings.toml");
            fs::write(&path, "[budget]\nmax_steps = 20\n").unwrap();
            let log = Logger::init(&dir).unwrap();
            let initial = fs::read_to_string(&path).unwrap();
            let mut sup = Supervisor::new(FakeWorker::default(), initial, 30, Some(log));

            // 界面线程（假）：只要它还在跑，就说明界面没退出、没被重起。
            let ui_starts = Arc::new(std::sync::atomic::AtomicU32::new(0));
            let ui_alive = Arc::new(AtomicBool::new(true));
            let ui_ticks = Arc::new(std::sync::atomic::AtomicU32::new(0));
            let ui_go = Arc::new(AtomicBool::new(true));
            let starts2 = ui_starts.clone();
            let alive2 = ui_alive.clone();
            let ticks2 = ui_ticks.clone();
            let go2 = ui_go.clone();
            let ui = std::thread::spawn(move || {
                starts2.fetch_add(1, Ordering::SeqCst);
                while go2.load(Ordering::Relaxed) {
                    ticks2.fetch_add(1, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(5));
                }
                alive2.store(false, Ordering::SeqCst);
            });
            // 等界面线程真的开始转圈再改设置（机器忙时线程调度可能晚一拍）
            let ready = std::time::Instant::now();
            while ui_ticks.load(Ordering::SeqCst) == 0 {
                assert!(
                    ready.elapsed() <= Duration::from_secs(2),
                    "fake UI thread never started"
                );
                std::thread::sleep(Duration::from_millis(1));
            }

            let mut worst = Duration::ZERO;
            for round in 0..3u32 {
                let new_text = format!("[budget]\nmax_steps = {}\n", 30 + round);
                let t0 = std::time::Instant::now();
                fs::write(&path, &new_text).unwrap();
                // 轮询直到重起（最多等 3 秒）
                let mut restarted = false;
                while t0.elapsed() < Duration::from_secs(3) {
                    if sup.poll_file(&path) {
                        restarted = true;
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                let took = t0.elapsed();
                assert!(restarted, "trial {} round {}: no hot restart within 3 s", trial, round);
                assert!(took <= Duration::from_secs(3), "restart took {:?}", took);
                worst = worst.max(took);
            }
            ui_go.store(false, Ordering::Relaxed);
            ui.join().unwrap();
            assert_eq!(ui_starts.load(Ordering::SeqCst), 1, "the UI must not be restarted");
            assert!(ui_ticks.load(Ordering::SeqCst) > 0, "the UI kept running while worker restarted");
            assert!(!ui_alive.load(Ordering::SeqCst), "fake UI thread ended cleanly when asked");
            assert_eq!(sup.restarts, 3, "three restarts in this trial");
            sup.stop();

            // 日志：每次重起恰好 1 条 `worker restart`
            let logs = fs::read_to_string(dir.join("logs").join("system.log")).unwrap();
            let lines: Vec<&str> = logs.lines().filter(|l| l.contains("worker restart")).collect();
            assert_eq!(lines.len(), 3, "one log line per hot restart");
            assert_eq!(lines.iter().filter(|l| l.contains("reason=settings")).count(), 3);
            println!("HOT_RESTART trial={} worst_ms={}", trial, worst.as_millis());
        }
    }
}
