mod action;
mod agent;
mod app;
mod annotate;
mod annotate_window;
mod ball;
mod bench;
mod capture;
mod chain;
mod chord;
mod conversation;
mod crash;
mod crops;
mod daemon;
mod executor;
mod fault;
mod forethought;
mod frame;
mod gesture;
mod frame_history;
mod gate;
mod hearing;
mod input;
mod input_hook;
mod key;
mod keys;
mod laps;
mod ledger;
mod level_meter;
mod listener;
mod logging;
mod memory;
mod mic;
mod offers;
mod overlay;
mod png;
mod pointer_lease;
mod phrases;
mod probe;
mod prompts;
mod proto;
mod proxy;
mod privacy;
mod push_to_talk;
mod replay;
mod route;
mod services;
mod settings;
mod settings_window;
mod sim;
mod snaps;
mod snapshot;
mod start_menu;
mod steady;
mod track;
mod transcriber;
mod trouble;
mod type_box;
mod uia;
mod update;
mod usage;
mod voice;
mod watch;
mod wincrypt;
mod wire;
mod write_along;

use agent::{Agent, AgentEvent, Budget, StepOutcome, StepRunner};
use logging::{Channel, Logger, MAX_FILE_BYTES};
use settings::{load_prompt, load_settings, DEFAULT_SETTINGS_TEXT, GUIDE_TEXT};
use snapshot::{FrameStatus, Senser, SenseConfig, UiaChannel};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::channel;
use std::sync::Arc;
use wire::{ActionStep, StreamState, Transport, WireConfig};

/// Serializes tests that touch the real desktop (foreground window / GDI object counts).
#[cfg(test)]
pub(crate) static TEST_DESKTOP_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn enable_dpi_awareness() {
    // UIA rectangles and screen capture must share physical-pixel coordinates.
    unsafe {
        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        );
    }
}

fn probe(root: &Path) -> i32 {
    enable_dpi_awareness();
    let logger = Logger::init(root).ok();
    let cfg = SenseConfig::default();
    let mut senser = Senser::new(cfg.clone());
    let snap = senser.collect();
    let line = snap.summary();
    if let Some(l) = &logger {
        let _ = l.log(Channel::System, &format!("probe {}", line));
    }
    println!(
        "PROBE {} limits(depth={},nodes={},timeout_ms={})",
        line, cfg.uia.max_depth, cfg.uia.max_nodes, cfg.uia.timeout_ms
    );
    if let Some(w) = &snap.window {
        println!(
            "WINDOW hwnd=0x{:X} pid={} process={} class={} title={}",
            w.hwnd, w.pid, w.process, w.class_name, w.title
        );
    }
    match &snap.uia {
        UiaChannel::Tree(t) => {
            println!(
                "UIA nodes={} depth_truncated={} nodes_truncated={} timed_out={} elapsed_us={}",
                t.nodes.len(),
                t.depth_truncated,
                t.nodes_truncated,
                t.timed_out,
                t.elapsed_us
            );
            for n in t.nodes.iter().take(8) {
                println!(
                    "NODE depth={} type={} name={:?} automation_id={:?} rect={:?} visible={} enabled={} invoke={} value={} toggle={}",
                    n.depth,
                    n.control_type,
                    n.name,
                    n.automation_id,
                    n.rect,
                    n.visible,
                    n.enabled,
                    n.has_invoke,
                    n.has_value,
                    n.has_toggle
                );
            }
        }
        other => println!("UIA status={}", other.name()),
    }
    match (&snap.frame, snap.frame_status) {
        (Some(f), FrameStatus::Ok) => println!(
            "FRAME {}x{} origin=({},{}) backend={} bytes={} black={} capture_us={}",
            f.width,
            f.height,
            f.origin_x,
            f.origin_y,
            f.backend.name(),
            f.bytes(),
            f.is_black(),
            f.capture_us
        ),
        (_, st) => println!("FRAME status={} error={:?}", st.name(), snap.frame_error),
    }
    let stamp_ok = snap.uia_stamp_consistent() && snap.frame_stamp_consistent();
    let ident_ok = snap.window_identity_consistent();
    println!(
        "CHECK stamp_consistent={} identity_consistent={} stale={}",
        stamp_ok, ident_ok, snap.stale
    );
    if stamp_ok && ident_ok && !snap.stale {
        0
    } else {
        1
    }
}

fn gate_probe(root: &Path) -> i32 {
    enable_dpi_awareness();
    let logger = Logger::init(root).ok();
    let mut senser = Senser::new(SenseConfig::default());
    let prior = senser.collect();
    let snap = senser.collect();
    let tree = match &snap.uia {
        UiaChannel::Tree(t) if !t.nodes.is_empty() => t,
        other => {
            println!("GATE no_tree uia={}", other.name());
            return 1;
        }
    };
    // Demo target: the root node of the foreground window's control tree, plain click.
    let root_node = &tree.nodes[0];
    let req = gate::ActionRequest::new(
        gate::ActionKind::Click,
        gate::TargetQuery {
            name: Some(root_node.name.clone()),
            automation_id: None,
            control_type: Some(root_node.control_type),
        },
    );
    let expected_hwnd = snap.window.as_ref().map(|w| w.hwnd).unwrap_or(0);
    let occluders = snap
        .window
        .as_ref()
        .map(|w| gate::obstructing_rects(w.hwnd))
        .unwrap_or_default();
    let decision = gate::decide(&gate::GateInput {
        snapshot: &snap,
        prior: Some(&prior),
        expected_hwnd,
        occluders: &occluders,
        request: &req,
    });
    let line = decision.summary();
    if let Some(l) = &logger {
        let _ = l.log(Channel::System, &format!("gate {}", line));
    }
    println!(
        "GATE {} occluders={} nodes={} prior_nodes={}",
        line,
        occluders.len(),
        tree.nodes.len(),
        prior.uia_nodes()
    );
    0
}

fn demo_snapshot(tick: u64) -> snapshot::Snapshot {
    use capture::{BackendKind, Frame};
    use snapshot::{FrameStatus, Snapshot, TickStamp, UiaChannel, WindowInfo};
    use uia::{UiNode, UiTree};
    let (w, h) = (400u32, 300u32);
    let mut bgra = vec![0u8; (w * h) as usize * 4];
    for p in bgra.chunks_exact_mut(4) {
        p.copy_from_slice(&[150, 120, 90, 255]);
    }
    let mut frame = Frame::new(w, h, 0, 0, bgra, 0x1000, BackendKind::Fake);
    for y in 100..140i32 {
        for x in 100..200i32 {
            let idx = ((y as usize) * (w as usize) + (x as usize)) * 4;
            frame.bgra[idx..idx + 4].copy_from_slice(&[40, 180, 20, 255]);
        }
    }
    let stamp = TickStamp {
        tick,
        unix_ms: 1_700_000_000_000 + tick,
    };
    let nodes = vec![
        UiNode {
            depth: 0,
            name: "HandEye Demo".to_string(),
            control_type: 50032,
            automation_id: "root".to_string(),
            rect: [0, 0, 400, 300],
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
            rect: [100, 100, 200, 140],
            visible: true,
            enabled: true,
            has_invoke: false,
            has_value: false,
            has_toggle: false,
        },
    ];
    Snapshot {
        stamp,
        window: Some(WindowInfo {
            hwnd: 0x1000,
            pid: 4242,
            process: "demo.exe".to_string(),
            title: "HandEye Demo".to_string(),
            class_name: "HandEyeDemo".to_string(),
            rect: [0, 0, 400, 300],
        }),
        uia: UiaChannel::Tree(UiTree {
            hwnd: 0x1000,
            nodes,
            depth_truncated: false,
            nodes_truncated: false,
            timed_out: false,
            elapsed_us: 40,
        }),
        uia_stamp: Some(stamp),
        frame: Some(frame),
        frame_stamp: Some(stamp),
        frame_status: FrameStatus::Ok,
        frame_error: None,
        stale: false,
        elapsed_ms: 4,
    }
}

fn exec_demo(root: &Path) -> i32 {
    use std::sync::Arc;
    let logger = Logger::init(root).ok();
    let (dev, dlog) = executor::FakeDevice::new((600, 400));
    let lease = Arc::new(pointer_lease::Lease::new());
    let (inv, _ilog) = executor::FakeInvoker::new();
    let mut exec = executor::Executor::new(
        executor::ExecConfig::default(),
        Box::new(dev),
        lease.clone(),
        Box::new(inv),
    );
    let base = demo_snapshot(1);
    let fresh = demo_snapshot(2);
    let req = gate::ActionRequest::new(gate::ActionKind::Click, gate::TargetQuery::by_name("OK"));
    let decision = gate::GateDecision {
        outcome: gate::GateOutcome::SkipModel { target_index: 1 },
        failed: Vec::new(),
        target_index: Some(1),
        matched: 1,
        high_risk: false,
    };
    let mut source = executor::ScriptedSource::new(vec![fresh]);
    let (_tx, rx) = std::sync::mpsc::channel();
    let mut feed = input_hook::ChannelFeed::new(rx);
    let out = exec.execute(&decision, &req, &base, None, None, &mut source, &mut feed);
    let line = out.summary();
    if let Some(l) = &logger {
        let _ = l.log(Channel::System, &format!("exec_demo {}", line));
    }
    println!(
        "EXEC {} fresh_calls={} virtual_pos={:?}",
        line,
        source.fresh_calls,
        exec.virtual_pos()
    );
    let dl = dlog.lock().unwrap();
    println!(
        "DEVICE clicks={} cursor={:?} borrowed_left={}",
        dl.clicks.len(),
        dl.cursor,
        lease.home().is_some()
    );
    if matches!(out, executor::ExecOutcome::Done { .. }) {
        0
    } else {
        1
    }
}

fn selftest(base: &Path) -> i32 {
    let root = base.join("handeye_selftest_logs");
    let _ = fs::remove_dir_all(&root);
    for ch in Channel::ALL {
        if !logging::registered(ch.file_name()) {
            println!("SELFTEST_FAIL unregistered channel={}", ch.name());
            return 1;
        }
    }
    let logger = match Logger::init(&root) {
        Ok(l) => l,
        Err(e) => {
            println!("SELFTEST_FAIL init={}", e);
            return 1;
        }
    };
    let pad = "x".repeat(200);
    for i in 0..1200 {
        let msg = format!("tick={} detail={}", i, pad);
        if logger.log(Channel::System, &msg).is_err() {
            println!("SELFTEST_FAIL write_system at={}", i);
            return 1;
        }
    }
    logger
        .log(Channel::Operation, "click target=button token=SECRET123456")
        .expect("operation log");
    logger
        .log(Channel::Ai, "request model=local Authorization: Bearer abcdef123456")
        .expect("ai log");

    let system_path = logger.path(Channel::System);
    let rotated1 = PathBuf::from(format!("{}.1", system_path.display()));
    let size = fs::metadata(&system_path).map(|m| m.len()).unwrap_or(u64::MAX);
    if size > MAX_FILE_BYTES || !rotated1.is_file() {
        println!("SELFTEST_FAIL rotate size={} rotated={}", size, rotated1.is_file());
        return 1;
    }

    let op_text = fs::read_to_string(logger.path(Channel::Operation)).unwrap_or_default();
    if !op_text.contains("[REDACTED]") || op_text.contains("SECRET123456") {
        println!("SELFTEST_FAIL desensitize operation");
        return 1;
    }
    let ai_text = fs::read_to_string(logger.path(Channel::Ai)).unwrap_or_default();
    if !ai_text.contains("[REDACTED]") || ai_text.contains("abcdef123456") {
        println!("SELFTEST_FAIL desensitize ai");
        return 1;
    }

    let export_dir = root.join("diagnostic_export");
    let exported = logger.export(&export_dir).unwrap_or(0);
    if exported < 3 {
        println!("SELFTEST_FAIL export count={}", exported);
        return 1;
    }
    let mut files = Vec::new();
    if let Ok(rd) = fs::read_dir(&export_dir) {
        for e in rd.flatten() {
            files.push(e.file_name().to_string_lossy().to_string());
        }
    }
    files.sort();
    println!(
        "SELFTEST_OK rotations_present=true last_size={} exported={} files={}",
        size,
        exported,
        files.join(",")
    );
    0
}

// ---------- T-009 CLI: check / run / mic / prompt / guide / restore ----------

/// Count plaintext-credential-looking fragments in a text (redacted markers excluded).
pub fn scan_text_for_credentials(text: &str) -> usize {
    const KEYS: [&str; 12] = [
        "sk-",
        "github_pat_",
        "ghp_",
        "bearer ",
        "token=",
        "token:",
        "password=",
        "password:",
        "api_key=",
        "api_key:",
        "secret=",
        "secret:",
    ];
    let mut hits = 0;
    for line in text.lines() {
        let lower = line.to_lowercase();
        for key in KEYS {
            let mut from = 0;
            while let Some(p) = lower[from..].find(key) {
                let at = from + p;
                let after = lower[at + key.len()..].trim_start_matches([' ', '\t', '"']);
                if !after.starts_with("[redacted]") {
                    hits += 1;
                }
                from = at + key.len();
            }
        }
    }
    hits
}

fn scan_logs(root: &Path) -> usize {
    let dir = root.join("logs");
    let mut hits = 0;
    if let Ok(rd) = fs::read_dir(&dir) {
        for e in rd.flatten() {
            if let Ok(t) = fs::read_to_string(e.path()) {
                hits += scan_text_for_credentials(&t);
            }
        }
    }
    hits
}

fn cmd_check(root: &Path) -> i32 {
    report_settings_issue(root);
    let mut ok = 0;
    let mut fail = 0;
    let base = env::temp_dir();
    if selftest(&base) == 0 {
        ok += 1;
    } else {
        fail += 1;
    }
    let s = load_settings(root);
    if s.max_steps > 0 && s.max_ms > 0 {
        ok += 1;
    } else {
        fail += 1;
    }
    let prompt = load_prompt(root);
    if !prompt.trim().is_empty() {
        ok += 1;
    } else {
        fail += 1;
    }
    if s.base.starts_with("http") {
        ok += 1;
    } else {
        fail += 1;
    }
    let hits = scan_logs(root);
    if hits == 0 {
        ok += 1;
    } else {
        fail += 1;
    }
    if !GUIDE_TEXT.trim().is_empty() {
        ok += 1;
    } else {
        fail += 1;
    }
    let logger = Logger::init(root).ok();
    if let Some(l) = &logger {
        let _ = l.log(
            Channel::System,
            &format!("check ok={} fail={} secret_hits={}", ok, fail, hits),
        );
    }
    println!("CHECK ok={} fail={} secret_hits={}", ok, fail, hits);
    if fail == 0 {
        0
    } else {
        1
    }
}

struct LiveRunner {
    exec: executor::Executor,
    senser: Senser,
    live: executor::LiveSource,
    feed: input_hook::ChannelFeed,
    prior: Option<snapshot::Snapshot>,
    dry_run: bool,
    log: Option<Logger>,
}

impl StepRunner for LiveRunner {
    fn execute(&mut self, step: &ActionStep) -> StepOutcome {
        let line = step.one_line();
        if self.dry_run {
            println!("ACTION {}", line);
            if let Some(l) = &self.log {
                let _ = l.log(Channel::Operation, &format!("dry_run action {}", line));
            }
            return StepOutcome::Done;
        }
        // T-040：29 个动作里除旧 8 个 UIA 以外的，走路由表（手势 → Executor::gesture；不支持 → refused）
        if let Some(act) = step.act.clone() {
            return self.execute_act(&act);
        }
        let req = gate::ActionRequest::new(step.kind, step.target.clone());
        let snap = self.senser.collect();
        // T-041：有标注时顺手做一次内容跟踪（没标注直接返回，不占开销）
        let _ = crate::annotate_window::track_frame(snap.frame.as_ref(), self.log.as_ref());
        let expected_hwnd = snap.window.as_ref().map(|w| w.hwnd).unwrap_or(0);
        let occluders = snap
            .window
            .as_ref()
            .map(|w| gate::obstructing_rects(w.hwnd))
            .unwrap_or_default();
        let dec = gate::decide(&gate::GateInput {
            snapshot: &snap,
            prior: self.prior.as_ref(),
            expected_hwnd,
            occluders: &occluders,
            request: &req,
        });
        // The agent already asked the human for high-risk steps; non-high-risk steps were
        // chosen by the model after a NeedModel decision, so both are allowed to execute here.
        let effective = if req.high_risk() {
            gate::GateDecision {
                outcome: gate::GateOutcome::RequireConfirm {
                    target_index: dec.target_index,
                },
                failed: dec.failed.clone(),
                target_index: dec.target_index,
                matched: dec.matched,
                high_risk: true,
            }
        } else {
            gate::GateDecision {
                outcome: gate::GateOutcome::SkipModel {
                    target_index: dec.target_index.unwrap_or(0),
                },
                failed: dec.failed.clone(),
                target_index: dec.target_index,
                matched: dec.matched,
                high_risk: false,
            }
        };
        let out = self.exec.execute(
            &effective,
            &req,
            &snap,
            Some(gate::ConfirmOutcome::Confirmed),
            step.text.as_deref(),
            &mut self.live,
            &mut self.feed,
        );
        self.prior = Some(snap);
        println!("EXEC {}", out.summary());
        if let Some(l) = &self.log {
            let _ = l.log(Channel::Operation, &format!("exec {}", out.summary()));
        }
        match out {
            executor::ExecOutcome::Done { .. } => StepOutcome::Done,
            executor::ExecOutcome::Aborted { reason, .. } => {
                StepOutcome::Aborted(reason.code().to_string())
            }
            executor::ExecOutcome::NotExecuted { .. } => {
                StepOutcome::NotExecuted("not_executed".to_string())
            }
            _other => StepOutcome::Skipped,
        }
    }
}

impl LiveRunner {
    /// 打完一行执行结果：控制台 `EXEC ...`，日志 `exec ...`（中性、带动作名与去路）。
    fn note_exec(&self, act: &action::Act, route_name: &str, out: &executor::ExecOutcome) {
        println!(
            "EXEC {} route={} kind={}",
            out.summary(),
            route_name,
            act.kind()
        );
        if let Some(l) = &self.log {
            let _ = l.log(
                Channel::Operation,
                &format!(
                    "exec {} route={} kind={}",
                    out.summary(),
                    route_name,
                    act.kind()
                ),
            );
        }
    }

    fn map_out(out: executor::ExecOutcome) -> StepOutcome {
        match out {
            executor::ExecOutcome::Done { .. } => StepOutcome::Done,
            executor::ExecOutcome::Aborted { reason, .. } => {
                StepOutcome::Aborted(reason.code().to_string())
            }
            executor::ExecOutcome::NotExecuted { .. } => {
                StepOutcome::NotExecuted("not_executed".to_string())
            }
            _other => StepOutcome::Skipped,
        }
    }

    /// 路由失败（或参数不行）：写 `step kind=… route=refused reason=…`，返回 refused 让人话上小球。
    fn refuse_act(&mut self, act: &action::Act, reason: &str, detail: &str) -> StepOutcome {
        let said = trouble::explain(detail);
        let line = format!(
            "step kind={} route=refused reason={}",
            act.kind(),
            reason
        );
        println!("REFUSED {} words={}", line, said.words);
        if let Some(l) = &self.log {
            let _ = l.log(Channel::Operation, &line);
            let _ = l.log(
                Channel::System,
                &format!("route refused kind={} detail={}", act.kind(), detail),
            );
        }
        StepOutcome::NotExecuted(format!("refused|{}|{}", reason, said.words))
    }

    /// T-040：29 个动作的路由出口。旧 8 个 UIA 动作原样回确定性优先路径；手势进 `Executor::gesture`；
    /// 其余按路由表做或 refused（绝不静默丢）。
    fn execute_act(&mut self, act: &action::Act) -> StepOutcome {
        use route::Routed;
        let routed = route::route(act);
        let route_name = routed.name();
        match routed {
            Routed::Uia { kind, target, text } => {
                // 旧 8 个 UIA 动作：确定性优先路径一字不改
                self.execute(&ActionStep::new(kind, target, text))
            }
            Routed::Gesture(g) => self.execute_gesture(&g, act),
            Routed::Move { x, y } => {
                let out = self.exec.move_to((x, y), &mut self.feed);
                self.note_exec(act, route_name, &out);
                Self::map_out(out)
            }
            Routed::Hotkey { keys } => match keys::Combo::parse(&keys) {
                Some(c) => {
                    let out = self.exec.key_combo(&c.keys, &mut self.feed);
                    self.note_exec(act, route_name, &out);
                    Self::map_out(out)
                }
                None => self.refuse_act(act, "bad_keys", &format!("这串组合键认不出来：{}", keys)),
            },
            Routed::Hold { keys } => match keys::Combo::parse(&keys) {
                Some(c) => {
                    let out = self.exec.key_hold(&c.keys);
                    self.note_exec(act, route_name, &out);
                    Self::map_out(out)
                }
                None => self.refuse_act(act, "bad_keys", &format!("这串按键认不出来：{}", keys)),
            },
            Routed::Release => {
                let out = self.exec.key_release();
                self.note_exec(act, route_name, &out);
                Self::map_out(out)
            }
            Routed::OpenApp { name } => {
                let ok = shell_open(&name);
                println!("EXEC open_app ok={}", ok);
                if let Some(l) = &self.log {
                    let _ = l.log(Channel::Operation, &format!("exec open_app ok={}", ok));
                }
                if ok {
                    StepOutcome::Done
                } else {
                    StepOutcome::Aborted("open_failed".to_string())
                }
            }
            Routed::Pause { ms } => {
                std::thread::sleep(std::time::Duration::from_millis(
                    ms.min(route::PAUSE_MAX_MS),
                ));
                if let Some(l) = &self.log {
                    let _ = l.log(Channel::Operation, &format!("pause ms={}", ms));
                }
                StepOutcome::Done
            }
            Routed::Done { text } => {
                let n = text.as_ref().map(|t| t.chars().count()).unwrap_or(0);
                println!("EXEC done text_len={}", n);
                if let Some(l) = &self.log {
                    let _ = l.log(Channel::Operation, &format!("exec done text_len={}", n));
                }
                StepOutcome::Done
            }
            Routed::Annotate {
                text,
                x,
                y,
                to_x,
                to_y,
            } => {
                // T-041：标注层（框 + 文字），第一次用时按需开窗
                let shape = crate::annotate::Shape::Box([x as f32, y as f32, to_x as f32, to_y as f32]);
                match crate::annotate_window::add_mark(shape, &text) {
                    Ok(id) => {
                        println!("EXEC annotate id={} text_len={}", id, text.chars().count());
                        if let Some(l) = &self.log {
                            let _ = l.log(
                                Channel::Operation,
                                &format!("exec annotate id={} text_len={}", id, text.chars().count()),
                            );
                        }
                        StepOutcome::Done
                    }
                    Err(e) => {
                        println!("EXEC annotate failed {}", e);
                        if let Some(l) = &self.log {
                            let _ = l.log(Channel::System, &format!("annotate failed {}", e));
                        }
                        StepOutcome::Aborted("annotate_failed".to_string())
                    }
                }
            }
            Routed::Refused { reason, detail, .. } => self.refuse_act(act, reason, &detail),
        }
    }

    /// T-040：指针手势。执行前先做 T-033 同一套安全核对（提权 / 换窗口 / 换屏 / 遮挡），
    /// 过了才叫 `Executor::gesture`（落点与时间序列在 gesture.rs）。
    fn execute_gesture(&mut self, g: &route::GestureKind, act: &action::Act) -> StepOutcome {
        use route::GestureKind;
        let boxed = |x: i32, y: i32| [x - 12, y - 12, x + 12, y + 12];
        let rect: [i32; 4] = match *g {
            GestureKind::DoubleClick { x, y }
            | GestureKind::RightClick { x, y }
            | GestureKind::Scroll { x, y, .. } => boxed(x, y),
            GestureKind::Drag { from, to, .. } => [
                from.0.min(to.0) - 12,
                from.1.min(to.1) - 12,
                from.0.max(to.0) + 12,
                from.1.max(to.1) + 12,
            ],
            GestureKind::LongPress { at } => {
                let (x, y) = at.unwrap_or_else(crate::input_hook::cursor_point);
                boxed(x, y)
            }
        };
        let snap = self.senser.collect();
        let _ = crate::annotate_window::track_frame(snap.frame.as_ref(), self.log.as_ref());
        let expected_hwnd = match snap.window.as_ref().map(|w| w.hwnd) {
            Some(h) => h,
            None => {
                return StepOutcome::Aborted("foreground_changed".to_string());
            }
        };
        let base = self.prior.clone().unwrap_or_else(|| snap.clone());
        let occluders = snap
            .window
            .as_ref()
            .map(|w| gate::obstructing_rects(w.hwnd))
            .unwrap_or_default();
        if let Err(reason) =
            self.exec
                .gesture_precheck(&base, &snap, &occluders, rect, expected_hwnd, &mut self.live)
        {
            println!(
                "EXEC aborted reason={} route=gesture kind={}",
                reason.code(),
                act.kind()
            );
            if let Some(l) = &self.log {
                let _ = l.log(
                    Channel::Operation,
                    &format!(
                        "exec aborted reason={} route=gesture kind={}",
                        reason.code(),
                        act.kind()
                    ),
                );
            }
            return StepOutcome::Aborted(reason.code().to_string());
        }
        let eg = match *g {
            GestureKind::DoubleClick { x, y } => executor::Gesture::DoubleClick { at: (x, y) },
            GestureKind::RightClick { x, y } => executor::Gesture::RightClick { at: (x, y) },
            GestureKind::Drag { from, to, slow } => executor::Gesture::Drag { from, to, slow },
            GestureKind::Scroll {
                x,
                y,
                down,
                notches,
            } => executor::Gesture::Scroll {
                at: (x, y),
                down,
                notches,
            },
            GestureKind::LongPress { at } => executor::Gesture::LongPress {
                at: at.unwrap_or_else(crate::input_hook::cursor_point),
            },
        };
        let out = self.exec.gesture(&eg, &mut self.feed);
        self.prior = Some(snap);
        self.note_exec(act, "gesture", &out);
        Self::map_out(out)
    }
}

/// 按名字打开程序（open_app）：交给系统 ShellExecuteW；失败返回 false（由调用方记日志）。
/// T-043：open_app 先查开始菜单快捷方式（.lnk 解析出真路径，含 Store 应用标记），
/// 找不到再按原名交给系统 ShellExecute。
fn shell_open(name: &str) -> bool {
    let wide: Vec<u16> = {
        use std::os::windows::ffi::OsStrExt;
        let target = crate::start_menu::installed()
            .into_iter()
            .find(|f| {
                let n = f.name.to_lowercase();
                let w = name.to_lowercase();
                n == w || n.contains(&w) || w.contains(&n)
            })
            .and_then(|f| f.path)
            .unwrap_or_else(|| name.to_string());
        std::ffi::OsStr::new(&target)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    };
    unsafe {
        let h = windows::Win32::UI::Shell::ShellExecuteW(
            None,
            windows::core::w!("open"),
            windows::core::PCWSTR(wide.as_ptr()),
            windows::core::PCWSTR::null(),
            windows::core::PCWSTR::null(),
            windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL,
        );
        (h.0 as isize) > 32
    }
}

fn cmd_run(root: &Path, args: &[String]) -> i32 {
    let mut execute = false;
    let mut mock: Option<String> = None;
    let mut words: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--execute" | "-x" => execute = true,
            "--mock" => {
                i += 1;
                if i < args.len() {
                    mock = Some(args[i].clone());
                }
            }
            other => words.push(other.to_string()),
        }
        i += 1;
    }
    let utterance = words.join(" ");
    if utterance.trim().is_empty() {
        println!("usage: handeye run \"<一句话>\" [--execute] [--mock file.sse]");
        return 2;
    }
    report_settings_issue(root);
    let logger = Logger::init(root).ok();
    let s = load_settings(root);
    if let Ok(m) = proxy::parse(&s.proxy) {
        proxy::set_mode(m);
    }
    let budget = Budget {
        max_steps: env::var("HANDEYE_MAX_STEPS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .filter(|n| *n > 0)
            .unwrap_or(s.max_steps),
        max_ms: env::var("HANDEYE_MAX_MS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .filter(|n| *n > 0)
            .unwrap_or(s.max_ms),
    };
    let dry_run = !execute;
    let lease = Arc::new(pointer_lease::Lease::new());
    let (tx_in, rx_in) = channel();
    let _in_keep = tx_in;
    let runner = LiveRunner {
        exec: executor::Executor::new(
            executor::ExecConfig::default(),
            Box::new(executor::WinDevice),
            lease,
            Box::new(executor::ComInvoker),
        ),
        senser: Senser::new(SenseConfig::default()),
        live: executor::LiveSource::new(SenseConfig::default()),
        feed: input_hook::ChannelFeed::new(rx_in),
        prior: None,
        dry_run,
        log: Logger::init(root).ok(),
    };
    let mut ag = Agent::new(Box::new(runner), budget, Logger::init(root).ok());
    ag.set_steady(s.steady);
    let (tx, rx) = channel::<AgentEvent>();
    let handle = std::thread::spawn(move || {
        ag.run(&rx);
        ag
    });
    let _ = tx.send(AgentEvent::Utterance {
        id: 1,
        text: utterance.clone(),
    });

    // Build the request: text summary + screenshot when available.
    let mut senser = Senser::new(SenseConfig::default());
    let snap = senser.collect();
    let summary = snap.summary();
    let image = snap
        .frame
        .as_ref()
        .map(|f| png::base64(&png::encode_bgra(f.width, f.height, &f.bgra)));
    let cfg = WireConfig {
        base: s.base.clone(),
        model: s.model.clone(),
        api_key_env: s.api_key_env.clone(),
        timeout_secs: 60,
    };
    let prompt = load_prompt(root);
    let body = wire::build_request_body_with(&cfg, &utterance, &summary, image.as_deref(), &prompt);

    let stream_result: Result<(), String> = if let Some(path) = mock {
        match fs::read_to_string(&path) {
            Ok(text) => {
                let chunks: Vec<String> = text
                    .split_inclusive("\n\n")
                    .map(|s| s.to_string())
                    .collect();
                let mut t = wire::MockTransport::new(chunks);
                run_stream(&mut t, &body, &tx, 1)
            }
            Err(e) => Err(format!("read mock {}: {}", path, e)),
        }
    } else {
        match cfg.api_key() {
            Some(key) => {
                let mut t = wire::CurlTransport {
                    endpoint: cfg.endpoint(),
                    api_key: key,
                    timeout_secs: cfg.timeout_secs,
                };
                run_stream(&mut t, &body, &tx, 1)
            }
            None => Err(format!(
                "no_api_key env={} (set it or use --mock)",
                cfg.api_key_env
            )),
        }
    };
    match &stream_result {
        Ok(()) => {
            let _ = tx.send(AgentEvent::ModelDone { id: 1 });
        }
        Err(e) => {
            let _ = tx.send(AgentEvent::ModelError {
                id: 1,
                message: e.clone(),
            });
        }
    }
    let _ = tx.send(AgentEvent::Quit);
    let ag = match handle.join() {
        Ok(a) => a,
        Err(_) => {
            println!("RUN_FAIL agent thread panicked");
            return 1;
        }
    };
    let mode = if dry_run { "dry-run" } else { "execute" };
    println!(
        "RUN mode={} steps_seen={} executed={} aborted={} invalidated={} errors={}",
        mode,
        ag.stats.steps_seen,
        ag.stats.steps_executed,
        ag.stats.steps_aborted,
        ag.stats.steps_invalidated,
        ag.stats.errors
    );
    if let Some(l) = &logger {
        let _ = l.log(
            Channel::System,
            &format!(
                "run mode={} steps_seen={} executed={} aborted={} invalidated={} errors={}",
                mode,
                ag.stats.steps_seen,
                ag.stats.steps_executed,
                ag.stats.steps_aborted,
                ag.stats.steps_invalidated,
                ag.stats.errors
            ),
        );
    }
    if stream_result.is_err() {
        return 1;
    }
    0
}

fn run_stream(
    t: &mut dyn Transport,
    body: &str,
    tx: &std::sync::mpsc::Sender<AgentEvent>,
    id: u64,
) -> Result<(), String> {
    let mut st = StreamState::new();
    let send_steps = |steps: Vec<ActionStep>| {
        for step in steps {
            let _ = tx.send(AgentEvent::ModelStep { id, step });
        }
    };
    let res = t.stream(body, &mut |chunk| {
        let steps = st.push_chunk(chunk);
        send_steps(steps);
    });
    send_steps(st.finish());
    if let Some(err) = &st.error {
        return Err(format!("model error: {}", err));
    }
    res
}


fn cmd_suite(root: &Path) -> i32 {
    crash::install_panic_hook(root);
    let r = fault::run_suite(root);
    for (name, ok, err) in &r.lines {
        if *ok {
            println!("SUITE_CASE {} ok", name);
        } else {
            println!("SUITE_CASE {} fail {}", name, err);
        }
    }
    println!("SUITE total={} passed={} failed={}", r.total, r.passed, r.failed);
    crash::uninstall_panic_hook();
    if let Ok(log) = Logger::init(root) {
        let _ = log.log(
            Channel::System,
            &format!("suite total={} passed={} failed={}", r.total, r.passed, r.failed),
        );
    }
    if r.failed == 0 { 0 } else { 1 }
}


fn cmd_ui(root: &Path, args: &[String]) -> i32 {
    let root_buf = root.to_path_buf();
    // 单实例（T-034）：已有一份在跑就只把它唤出来并置前，不再开第二份。
    let _single = match app::try_acquire(app::INSTANCE_MUTEX) {
        Some(s) => s,
        None => {
            let woken = app::wake_existing(overlay::CLASS, overlay::WAKE_MSG);
            println!("UI_ALREADY_RUNNING woken={}", woken);
            return 0;
        }
    };
    // Crescent demo: show the ball, walk through the five states, print the click actions.
    let handle = match overlay::spawn() {
        Ok(h) => h,
        Err(e) => {
            println!("UI_FAIL {}", e);
            return 1;
        }
    };
    let sh = handle.shared.clone();
    println!("UI_READY state={}", sh.model.lock().unwrap().state().name());
    // 设置一改，工作线程按新配置热重启（3 秒内），界面线程不动。
    let ui_stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let stop = ui_stop.clone();
        let path = root.join("settings.toml");
        let initial = fs::read_to_string(&path).unwrap_or_default();
        let log = Logger::init(root).ok();
        let worker_log = Logger::init(root).ok();
        let _ = std::thread::Builder::new()
            .name("handeye-supervisor".into())
            .spawn(move || {
                let worker = app::ThreadWorker::new("handeye-worker", worker_log);
                let mut sup = app::Supervisor::new(worker, initial, app::DEFAULT_POLL_MS, log);
                sup.run(&path, &stop);
                sup.stop();
            });
    }
    // T-039：五态演示改成可选（handeye ui --demo）；默认 handeye ui 只起小球与外壳，行为保持。
    if args.iter().any(|a| a == "--demo") {
        let demo: [(&str, Box<dyn Fn(&mut ball::BallModel)>); 5] = [
            ("listening", Box::new(|m: &mut ball::BallModel| m.on_utterance("打开设置"))),
            ("executing", Box::new(|m: &mut ball::BallModel| m.on_step("点击 确定"))),
            ("confirm_pending", Box::new(|m: &mut ball::BallModel| m.on_confirm("发送 邮件"))),
            ("done", Box::new(|m: &mut ball::BallModel| m.on_done(std::time::Instant::now()))),
            ("idle", Box::new(|m: &mut ball::BallModel| m.on_cancel())),
        ];
        for (name, f) in demo {
            sh.update(|m| f(m));
            println!("UI_STATE {}", sh.model.lock().unwrap().state().name());
            std::thread::sleep(std::time::Duration::from_millis(400));
            let _ = name;
        }
    }
    // wait up to 20s for a quit action (tray → 退出) while relaying click actions
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        match handle.rx.recv_timeout(std::time::Duration::from_millis(200)) {
            Ok(overlay::UiAction::Quit) => break,
            Ok(overlay::UiAction::OpenSettings) => {
                println!("UI_ACTION OpenSettings");
                settings_window::open(&root_buf);
            }
            Ok(overlay::UiAction::Pause) => {
                let now = !sh.paused.load(std::sync::atomic::Ordering::SeqCst);
                sh.paused.store(now, std::sync::atomic::Ordering::SeqCst);
                println!("UI_PAUSED {}", now);
            }
            Ok(a) => println!("UI_ACTION {:?}", a),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if std::time::Instant::now() > deadline {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    ui_stop.store(true, std::sync::atomic::Ordering::SeqCst);
    overlay::quit_ui(&sh);
    0
}


/// T-039：常驻主循环（`handeye daemon`）。
/// 小球 / 托盘常驻，工作线程跑 `daemon::win::run_worker`；设置文件一改，Supervisor 在 3 秒内重起工作线程，
/// 界面线程不动。启动就绪打印 `UI_READY state=idle`。
fn cmd_daemon(root: &Path) -> i32 {
    let root_buf = root.to_path_buf();
    // 单实例：已有一份在跑就只把它唤出来，不再开第二份
    let _single = match app::try_acquire(app::INSTANCE_MUTEX) {
        Some(s) => s,
        None => {
            let woken = app::wake_existing(overlay::CLASS, overlay::WAKE_MSG);
            println!("UI_ALREADY_RUNNING woken={}", woken);
            return 0;
        }
    };
    report_settings_issue(root);
    report_prompt_issues(root);
    enable_dpi_awareness();
    let handle = match overlay::spawn() {
        Ok(h) => h,
        Err(e) => {
            println!("UI_FAIL {}", e);
            return 1;
        }
    };
    let sh = handle.shared.clone();
    println!("{}", daemon::READY_LINE);
    if let Ok(l) = Logger::init(root) {
        let _ = l.log(Channel::System, "daemon start");
    }
    let inbox = std::sync::Arc::new(daemon::win::Inbox::<daemon::win::Wake>::new());
    let ui_stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let stop = ui_stop.clone();
        let path = root.join("settings.toml");
        let initial = fs::read_to_string(&path).unwrap_or_default();
        let log = Logger::init(root).ok();
        let worker_log = Logger::init(root).ok();
        let r2 = root_buf.clone();
        let sh2 = sh.clone();
        let inbox2 = inbox.clone();
        let _ = std::thread::Builder::new()
            .name("handeye-supervisor".into())
            .spawn(move || {
                let run: app::LoopFn = std::sync::Arc::new(move |run| {
                    daemon::win::run_worker(r2.clone(), sh2.clone(), inbox2.clone(), run)
                });
                let worker = app::ThreadWorker::with_loop("handeye-worker", worker_log, run);
                let mut sup = app::Supervisor::new(worker, initial, app::DEFAULT_POLL_MS, log);
                sup.run(&path, &stop);
                sup.stop();
            });
    }
    // 界面线程在这里：转发点击动作给工作线程；设置窗开在界面线程；退出只收界面线程。
    loop {
        match handle.rx.recv_timeout(std::time::Duration::from_millis(100)) {
            Ok(overlay::UiAction::Quit) => break,
            Ok(overlay::UiAction::OpenSettings) => {
                println!("UI_ACTION OpenSettings");
                settings_window::open(&root_buf);
            }
            Ok(a) => {
                println!("UI_ACTION {:?}", a);
                inbox.push(daemon::win::Wake::Ui(a));
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(_) => break,
        }
    }
    ui_stop.store(true, std::sync::atomic::Ordering::SeqCst);
    overlay::quit_ui(&sh);
    0
}


fn cmd_ai_edit(root: &Path) -> i32 {
    let text = settings::export_ai_text(root);
    let dir = root.join("exports");
    let _ = fs::create_dir_all(&dir);
    let path = dir.join("让AI帮你改.txt");
    let _ = fs::write(&path, text.as_bytes());
    println!("{}", text);
    println!("AI_EDIT_EXPORTED {}", path.display());
    0
}


fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn cmd_secret(root: &Path, args: &[String]) -> i32 {
    match args.first().map(|s| s.as_str()).unwrap_or("") {
        "set" => {
            let name = match args.get(1) {
                Some(n) => n.clone(),
                None => {
                    println!("usage: handeye secret set <name>   (密钥值从标准输入读入，不回显)");
                    return 2;
                }
            };
            use std::io::Read;
            let mut buf = String::new();
            if std::io::stdin().read_to_string(&mut buf).is_err() {
                println!("SECRET_FAIL read_stdin");
                return 1;
            }
            let value = buf.trim().to_string();
            if value.is_empty() {
                println!("SECRET_FAIL empty");
                return 2;
            }
            match privacy::save_secret(root, &name, &value) {
                Ok(path) => {
                    if let Ok(l) = Logger::init(root) {
                        let _ = l.log(Channel::Operation, &format!("secret saved name={}", name));
                    }
                    println!("SECRET_SAVED name={} path={}", name, path.strip_prefix(root).unwrap_or(&path).display());
                    0
                }
                Err(e) => {
                    println!("SECRET_FAIL {}", e);
                    1
                }
            }
        }
        "status" => {
            let names = privacy::list_secrets(root);
            println!("SECRET_STORED count={} names={}", names.len(), names.join(","));
            0
        }
        "remove" => {
            let name = match args.get(1) {
                Some(n) => n.clone(),
                None => return 2,
            };
            match privacy::remove_secret(root, &name) {
                Ok(true) => {
                    println!("SECRET_REMOVED name={}", name);
                    0
                }
                _ => {
                    println!("SECRET_NOT_FOUND name={}", name);
                    1
                }
            }
        }
        _ => {
            println!("usage: handeye secret set <name> | status | remove <name>");
            2
        }
    }
}

fn cmd_update(root: &Path, args: &[String]) -> i32 {
    let logger = Logger::init(root).ok();
    match args.first().map(|s| s.as_str()).unwrap_or("") {
        "check" => {
            let url = env::var("HANDEYE_UPDATE_URL").unwrap_or_else(|_| update::DEFAULT_MANIFEST_URL.to_string());
            let mut f = update::CurlFetcher { timeout_secs: 20 };
            match update::check(&mut f, &url, update::CURRENT_BUILD) {
                Ok(update::Check::UpToDate) => {
                    if let Some(l) = &logger {
                        let _ = l.log(Channel::System, &format!("update check up_to_date build={}", update::CURRENT_BUILD));
                    }
                    println!("UPDATE up_to_date display={} build={}", update::CURRENT_DISPLAY, update::CURRENT_BUILD);
                    0
                }
                Ok(update::Check::Available(m)) => {
                    if let Some(l) = &logger {
                        let _ = l.log(Channel::System, &format!("update check available build={}", m.build));
                    }
                    println!(
                        "UPDATE available version={} build={} size={} notes={}",
                        m.version, m.build, m.size, m.notes.replace('\n', " ")
                    );
                    0
                }
                Err(e) => {
                    if let Some(l) = &logger {
                        let _ = l.log(Channel::System, "update check failed");
                    }
                    println!("UPDATE_FAIL {}", e);
                    1
                }
            }
        }
        "download" => {
            let url = env::var("HANDEYE_UPDATE_URL").unwrap_or_else(|_| update::DEFAULT_MANIFEST_URL.to_string());
            let mut f = update::CurlFetcher { timeout_secs: 120 };
            let m = match update::check(&mut f, &url, update::CURRENT_BUILD) {
                Ok(update::Check::Available(m)) => m,
                Ok(update::Check::UpToDate) => {
                    println!("UPDATE up_to_date");
                    return 0;
                }
                Err(e) => {
                    println!("UPDATE_FAIL {}", e);
                    return 1;
                }
            };
            let dir = root.join("updates");
            match update::download(&mut f, &m, &dir) {
                Ok(p) => {
                    println!("UPDATE_DOWNLOADED path={} size={} sha256={}", p.display(), m.size, m.sha256);
                    0
                }
                Err(e) => {
                    println!("UPDATE_FAIL {}", e);
                    1
                }
            }
        }
        "apply" => match update::parse_apply_args(&args[1..]) {
            Err(e) => {
                println!("UPDATE_FAIL {}", e);
                2
            }
            Ok((to, wait)) => {
                let me = match env::current_exe() {
                    Ok(p) => p,
                    Err(e) => {
                        println!("UPDATE_FAIL {}", e);
                        return 1;
                    }
                };
                match update::run_apply(&me, &to, wait) {
                    Ok(()) => {
                        if let Some(l) = &logger {
                            let _ = l.log(Channel::System, "update applied");
                        }
                        0
                    }
                    Err(e) => {
                        if let Some(l) = &logger {
                            let _ = l.log(Channel::System, "update apply failed");
                        }
                        println!("UPDATE_FAIL {}", e);
                        1
                    }
                }
            }
        },
        _ => {
            println!("usage: handeye update check|download|apply --to <exe> --wait <pid>");
            2
        }
    }
}

fn cmd_usage(root: &Path, args: &[String]) -> i32 {
    match args.first().map(|s| s.as_str()).unwrap_or("") {
        "prune" => {
            let removed = usage::prune(root, now_unix(), usage::RETENTION_DAYS);
            println!(
                "USAGE prune removed={} kept={} retention_days={}",
                removed,
                usage::entry_count(root),
                usage::RETENTION_DAYS
            );
            0
        }
        _ => {
            println!(
                "USAGE entries={} retention_days={}",
                usage::entry_count(root),
                usage::RETENTION_DAYS
            );
            0
        }
    }
}


/// `handeye idle --seconds N`: stay in the event loop doing nothing (used by the lightweight
/// measurement). Idle = blocking receive, zero polling.
fn cmd_idle(root: &Path, args: &[String]) -> i32 {
    let mut seconds = 3600u64;
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--seconds" {
            if let Some(v) = args.get(i + 1).and_then(|s| s.parse::<u64>().ok()) {
                seconds = v;
            }
            i += 1;
        }
        i += 1;
    }
    let log = Logger::init(root).ok();
    if let Some(l) = &log {
        let _ = l.log(Channel::System, &format!("idle start seconds={}", seconds));
    }
    struct NullRunner;
    impl StepRunner for NullRunner {
        fn execute(&mut self, _step: &ActionStep) -> StepOutcome {
            StepOutcome::Done
        }
    }
    let mut ag = Agent::new(Box::new(NullRunner), Budget::default(), log);
    let (tx, rx) = channel::<AgentEvent>();
    let h = std::thread::spawn(move || {
        ag.run(&rx);
        ag
    });
    std::thread::sleep(std::time::Duration::from_secs(seconds));
    let _ = tx.send(AgentEvent::Quit);
    let _ = h.join();
    println!("IDLE_DONE seconds={}", seconds);
    0
}

/// `handeye watch [--idle N] [--seconds N] [--fps N]`：连续抓屏自测（不碰鼠标键盘、不联网）。
/// 先不活跃 idle 秒（应 0 抓帧），再活跃 seconds 秒，打印帧率与跳过计数，供验收读数。
fn cmd_watch(root: &Path, args: &[String]) -> i32 {
    let mut idle = 3u64;
    let mut seconds = 10u64;
    let mut fps = settings::load_settings(root).fps;
    let mut i = 0;
    while i < args.len() {
        let v = args.get(i + 1).and_then(|s| s.parse::<u64>().ok());
        match args[i].as_str() {
            "--idle" => {
                if let Some(n) = v {
                    idle = n;
                }
                i += 2;
            }
            "--seconds" => {
                if let Some(n) = v {
                    seconds = n;
                }
                i += 2;
            }
            "--fps" => {
                if let Some(n) = v {
                    fps = n as u32;
                }
                i += 2;
            }
            _ => i += 1,
        }
    }
    let logger = logging::Logger::init(root).ok();
    let view = std::sync::Arc::new(watch::View::new(watch::list_displays()));
    let sink = std::sync::Arc::new(watch::LatestSink::new());
    let mut handle = watch::spawn(view.clone(), fps, sink.clone());
    std::thread::sleep(std::time::Duration::from_secs(idle));
    let idle_frames = handle.stats().frames;
    let t0 = std::time::Instant::now();
    handle.set_active(true);
    std::thread::sleep(std::time::Duration::from_secs(seconds));
    let st = handle.stats();
    let elapsed = t0.elapsed().as_secs_f64();
    handle.set_active(false);
    std::thread::sleep(std::time::Duration::from_millis(150));
    let after = handle.stats().frames;
    handle.stop();
    let rate = if elapsed > 0.0 { st.frames as f64 / elapsed } else { 0.0 };
    let line = format!(
        "WATCH idle_s={} idle_frames={} active_s={} fps_target={} frames={} rate={:.1} dxgi={} gdi={} pointer_skipped={} unchanged={} lost={} switches={} fallbacks={} after_stop_frames={}",
        idle, idle_frames, seconds, fps, st.frames, rate, st.dxgi_frames, st.gdi_frames,
        st.pointer_skipped, st.unchanged, st.lost, st.switches, st.fallbacks, after
    );
    println!("{}", line);
    if let Some(l) = &logger {
        let _ = l.log(logging::Channel::System, &line);
    }
    let _ = view;
    0
}

fn cmd_mic() -> i32 {
    let n = mic::device_count();
    match mic::probe(1000) {
        Ok(level) => {
            println!("MIC devices={} peak_level={}", n, level);
            0
        }
        Err(e) => {
            println!("MIC devices={} error={}", n, e);
            1
        }
    }
}

fn cmd_prompt(root: &Path) -> i32 {
    println!("{}", load_prompt(root));
    0
}

fn cmd_guide() -> i32 {
    println!("{}", GUIDE_TEXT);
    0
}

/// T-043：一键导出诊断快照（logs + settings.toml + prompts/ + MANIFEST.txt）。
/// 用途：出问题想让别人接手时一条命令打包全部现场；不发网、不打包源码。
fn cmd_export(root: &Path) -> i32 {
    let out = root.join("diagnostic_export");
    match crate::logging::export_bundle(root, &out) {
        Ok(n) => {
            println!("EXPORT_OK files={} dir={}", n, out.display());
            println!("MANIFEST {}", out.join("MANIFEST.txt").display());
            0
        }
        Err(e) => {
            println!("EXPORT_FAIL error={}", e);
            1
        }
    }
}

/// T-043：开始菜单扫描。不带参数列出全部找到的程序；带参数逐个查
/// （命中 FOUND 名字=路径，没中 MISS 名字），最后 STARTMENU_OK n/total。
/// 代测用：`handeye start-menu 记事本 计算器 …`，20 个常见程序名应 ≥18 命中。
fn cmd_start_menu(args: &[String]) -> i32 {
    let found = crate::start_menu::installed();
    if args.is_empty() {
        for f in &found {
            println!("FOUND {}", f.tell());
        }
        println!("STARTMENU_SCAN total={}", found.len());
        return 0;
    }
    let mut hits = 0usize;
    for want in args {
        let w = want.to_lowercase();
        let m = found
            .iter()
            .find(|f| {
                let n = f.name.to_lowercase();
                n == w || n.contains(&w) || w.contains(&n)
            });
        match m {
            Some(f) => {
                println!("FOUND {}", f.tell());
                hits += 1;
            }
            None => println!("MISS {}", want),
        }
    }
    println!("STARTMENU_OK {}/{}", hits, args.len());
    if hits * 20 >= args.len() * 18 {
        0
    } else {
        1
    }
}

/// T-043：假桌面瞄准基准（bench）：10 页（含 1 页副屏），每页报命中与耗时，
/// 输出 p50/p90 与表格。1/1 = 报告能跑出来且 10/10 命中。
fn cmd_bench() -> i32 {
    let spec = "screen 0 0 1920 1080
screen 1920 0 1920 1080
page main
click 80,300,200,420 -> main
click 230,300,350,420 -> main
click 380,300,500,420 -> main
click 530,300,650,420 -> main
click 680,300,800,420 -> main
click 830,300,950,420 -> main
click 980,300,1100,420 -> main
click 1130,300,1250,420 -> main
click 1280,300,1400,420 -> main
page second
click 2240,300,2360,420 -> main
start main
";
    let mut desk = match crate::sim::Desktop::parse(spec) {
        Ok(d) => d,
        Err(e) => {
            println!("BENCH_FAIL error={}", e);
            return 1;
        }
    };
    assert_eq!(desk.page_names().len(), 2, "假桌面要能解析");
    let pages = crate::bench::builtin();
    let mut n_pages = 0;
    let report = crate::bench::run_timed(&pages, &mut |p| {
        n_pages += 1;
        // 「答」来自假桌面：目标框中心（桌面坐标），耗时为真实毫秒
        let c = p.target.center();
        let _ = desk.click(c.0, c.1);
        Some(c)
    });
    let rate = report.hits * 100 / report.total.max(1);
    println!("{}", report.table());
    println!(
        "BENCH_OK pages={} hits={}/{} rate={}% p50_ms={} p90_ms={}",
        n_pages, report.hits, report.total, rate, report.p50_ms, report.p90_ms
    );
    if report.hits == report.total && n_pages == crate::bench::PAGES {
        0
    } else {
        1
    }
}

fn cmd_restore(root: &Path) -> i32 {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let lines = settings::restore_defaults(root, ts);
    let mut ok = true;
    for (rel, action) in lines {
        match action {
            "restored" => println!(
                "RESTORE file={} action=restored backup=backups/restore_{}/{}",
                rel, ts, rel
            ),
            other => {
                if other == "error" {
                    ok = false;
                }
                println!("RESTORE file={} action={}", rel, other);
            }
        }
    }
    if ok {
        0
    } else {
        1
    }
}

/// Startup hint when settings.toml has a bad item (names the exact line/item).
fn report_prompt_issues(root: &Path) {
    let l = prompts::load(root);
    for c in &l.created {
        println!("PROMPT {}", c);
    }
    for i in &l.issues {
        println!("PROMPT_WARN {}", i);
        if let Ok(lg) = Logger::init(root) {
            let _ = lg.log(Channel::System, &format!("prompt warn {}", i));
        }
    }
}

fn report_settings_issue(root: &Path) {
    let (_s, issue) = settings::load_settings_checked(root);
    if let Some(i) = issue {
        println!("SETTINGS_WARN {}", i.hint());
        if let Ok(l) = Logger::init(root) {
            let _ = l.log(Channel::System, &format!("settings warn {}", i.hint()));
        }
    }
}

fn root_dir() -> PathBuf {
    env::var("HANDEYE_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|_| env::current_dir().unwrap_or_default())
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.iter().any(|a| a == "--selftest") {
        let base = env::temp_dir();
        std::process::exit(selftest(&base));
    }
    let root = root_dir();
    if args.iter().any(|a| a == "--probe") {
        std::process::exit(probe(&root));
    }
    if args.iter().any(|a| a == "--gate") {
        std::process::exit(gate_probe(&root));
    }
    if args.iter().any(|a| a == "--exec-demo") {
        std::process::exit(exec_demo(&root));
    }
    match args.get(1).map(|s| s.as_str()).unwrap_or("") {
        "check" => std::process::exit(cmd_check(&root)),
        "run" => std::process::exit(cmd_run(&root, &args[2..])),
        "mic" => std::process::exit(cmd_mic()),
        "prompt" => std::process::exit(cmd_prompt(&root)),
        "guide" => std::process::exit(cmd_guide()),
        "restore" => std::process::exit(cmd_restore(&root)),
        "suite" => std::process::exit(cmd_suite(&root)),
        "ui" => std::process::exit(cmd_ui(&root, &args[2..])),
        "daemon" => std::process::exit(cmd_daemon(&root)),
        "ai-edit" => std::process::exit(cmd_ai_edit(&root)),
        "secret" => std::process::exit(cmd_secret(&root, &args[2..])),
        "idle" => std::process::exit(cmd_idle(&root, &args[2..])),
        "usage" => std::process::exit(cmd_usage(&root, &args[2..])),
        "update" => std::process::exit(cmd_update(&root, &args[2..])),
        "watch" => std::process::exit(cmd_watch(&root, &args[2..])),
        "export" => std::process::exit(cmd_export(&root)),
        "bench" => std::process::exit(cmd_bench()),
        "start-menu" => std::process::exit(cmd_start_menu(&args[2..])),
        _ => {}
    }
    report_settings_issue(&root);
    report_prompt_issues(&root);
    let _ = usage::prune(&root, now_unix(), usage::RETENTION_DAYS);
    enable_dpi_awareness();
    let logger = Logger::init(&root).expect("init logger");
    logger
        .log(Channel::System, "startup display=0.0.1 build=1")
        .expect("system log");
    logger
        .log(Channel::Operation, "session entered")
        .expect("operation log");
    logger.log(Channel::Ai, "ai flow idle").expect("ai log");
    println!("HandEye 0.0.1 (build 1)");
}

#[cfg(test)]
mod cli_tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("handeye_{}_{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn restore_backs_up_changed_file_then_resets() {
        let root = tmp("restore");
        fs::create_dir_all(root.join("prompts")).unwrap();
        fs::write(root.join("settings.toml"), "max_steps = 99\n").unwrap();
        let rc = cmd_restore(&root);
        assert_eq!(rc, 0);
        let restored = fs::read_to_string(root.join("settings.toml")).unwrap();
        assert_eq!(restored, DEFAULT_SETTINGS_TEXT);
        // a backup of the modified file exists and contains the old content
        let baks = root.join("backups");
        let mut found = false;
        for entry in fs::read_dir(&baks).unwrap().flatten() {
            let p = entry.path().join("settings.toml");
            if let Ok(t) = fs::read_to_string(p) {
                if t == "max_steps = 99\n" {
                    found = true;
                }
            }
        }
        assert!(found, "backup of modified settings missing");
        // second run: nothing to change, no new backup dirs
        let before: usize = fs::read_dir(&baks).unwrap().count();
        assert_eq!(cmd_restore(&root), 0);
        let after: usize = fs::read_dir(&baks).unwrap().count();
        assert_eq!(before, after);
    }

    #[test]
    fn restore_creates_missing_defaults() {
        let root = tmp("restore_create");
        assert_eq!(cmd_restore(&root), 0);
        assert!(root.join("settings.toml").is_file());
        assert!(root.join("prompts").join("system.txt").is_file());
    }

    #[test]
    fn credential_scan_finds_plaintext_but_not_redacted() {
        assert_eq!(scan_text_for_credentials("Authorization: Bearer [REDACTED]"), 0);
        assert_eq!(scan_text_for_credentials("token=[REDACTED] ok"), 0);
        assert!(scan_text_for_credentials("Authorization: Bearer sk-abc123") >= 1);
        assert!(scan_text_for_credentials("api_key=xyz") >= 1);
        assert!(scan_text_for_credentials("plain authorization: Bearer abcd") >= 1);
    }

    #[test]
    fn settings_parse_and_defaults() {
        let root = tmp("settings");
        let s = load_settings(&root);
        assert_eq!(s.max_steps, 20);
        fs::write(
            root.join("settings.toml"),
            "[budget]\nmax_steps = 7\nmax_ms = 5000\n[model]\nbase = \"http://x\"\nmodel = \"m\"\napi_key_env = \"K\"\n",
        )
        .unwrap();
        let s = load_settings(&root);
        assert_eq!(s.max_steps, 7);
        assert_eq!(s.max_ms, 5000);
        assert_eq!(s.base, "http://x");
        assert_eq!(s.model, "m");
        assert_eq!(s.api_key_env, "K");
    }

    #[test]
    fn check_command_runs_offline_and_has_zero_secret_hits() {
        let root = tmp("check");
        let rc = cmd_check(&root);
        assert_eq!(rc, 0);
        let log = fs::read_to_string(root.join("logs").join("system.log")).unwrap();
        assert_eq!(scan_text_for_credentials(&log), 0);
    }

    #[test]
    fn routed_unsupported_action_logs_refused_and_never_touches_the_device() {
        use crate::action::Act;
        let root = tmp("route_refused");
        let log = Logger::init(&root).ok();
        let (dev, dlog) = executor::FakeDevice::new((600, 400));
        let (inv, _ilog) = executor::FakeInvoker::new();
        let lease = Arc::new(pointer_lease::Lease::new());
        let (_tx_in, rx_in) = channel();
        let mut runner = LiveRunner {
            exec: executor::Executor::new(
                executor::ExecConfig::default(),
                Box::new(dev),
                lease,
                Box::new(inv),
            ),
            senser: Senser::new(SenseConfig::default()),
            live: executor::LiveSource::new(SenseConfig::default()),
            feed: input_hook::ChannelFeed::new(rx_in),
            prior: None,
            dry_run: false,
            log,
        };
        let out = runner.execute_act(&Act::Reply {
            text: "好了".to_string(),
            finished: true,
        });
        match out {
            StepOutcome::NotExecuted(code) => {
                assert!(code.starts_with("refused|"), "{}", code);
                assert!(code.contains(crate::route::REFUSED_WORDS), "{}", code);
            }
            other => panic!("expected refused, got {:?}", other),
        }
        {
            let dl = dlog.lock().unwrap();
            assert!(dl.clicks.is_empty(), "refused action clicked the device");
            assert!(dl.key_downs.is_empty(), "refused action pressed keys");
            assert_eq!(dl.cursor, (600, 400), "refused action moved the cursor");
        }
        let text = fs::read_to_string(root.join("logs").join("operation.log")).unwrap();
        assert!(
            text.contains("step kind=reply route=refused reason=not_wired"),
            "{}",
            text
        );
        let sys = fs::read_to_string(root.join("logs").join("system.log")).unwrap();
        assert!(sys.contains("route refused kind=reply"), "{}", sys);
    }

    #[test]
    fn dry_run_makes_zero_device_changes_execute_makes_one() {
        use gate::{ActionKind, GateDecision, GateOutcome, TargetQuery};
        let step = ActionStep::new(ActionKind::Click, TargetQuery::by_name("OK"), None);

        // dry-run: LiveRunner never calls the executor, so the fake device records nothing.
        let (dev, dlog) = executor::FakeDevice::new((600, 400));
        let (inv, _ilog) = executor::FakeInvoker::new();
        let lease = Arc::new(pointer_lease::Lease::new());
        let (_tx_in, rx_in) = channel();
        let mut dry = LiveRunner {
            exec: executor::Executor::new(
                executor::ExecConfig::default(),
                Box::new(dev),
                lease.clone(),
                Box::new(inv),
            ),
            senser: Senser::new(SenseConfig::default()),
            live: executor::LiveSource::new(SenseConfig::default()),
            feed: input_hook::ChannelFeed::new(rx_in),
            prior: None,
            dry_run: true,
            log: None,
        };
        assert_eq!(dry.execute(&step), StepOutcome::Done);
        {
            let dl = dlog.lock().unwrap();
            assert!(dl.clicks.is_empty(), "dry-run clicked the device");
            assert_eq!(dl.key_downs.len(), 0, "dry-run pressed keys");
            assert_eq!(dl.cursor, (600, 400), "dry-run moved the cursor");
        }

        // execute path: same fake device, executor really clicks once.
        struct ExecRunner {
            exec: executor::Executor,
            source: executor::ScriptedSource,
            feed: input_hook::ChannelFeed,
        }
        impl StepRunner for ExecRunner {
            fn execute(&mut self, s: &ActionStep) -> StepOutcome {
                let snap = demo_snapshot(1);
                let req = gate::ActionRequest::new(s.kind, s.target.clone());
                let decision = GateDecision {
                    outcome: GateOutcome::SkipModel { target_index: 1 },
                    failed: Vec::new(),
                    target_index: Some(1),
                    matched: 1,
                    high_risk: false,
                };
                let out = self.exec.execute(
                    &decision,
                    &req,
                    &snap,
                    None,
                    s.text.as_deref(),
                    &mut self.source,
                    &mut self.feed,
                );
                match out {
                    executor::ExecOutcome::Done { .. } => StepOutcome::Done,
                    _ => StepOutcome::Skipped,
                }
            }
        }
        let (dev2, dlog2) = executor::FakeDevice::new((600, 400));
        let (inv2, _ilog2) = executor::FakeInvoker::new();
        let (_tx2, rx2) = channel();
        let runner = ExecRunner {
            exec: executor::Executor::new(
                executor::ExecConfig::default(),
                Box::new(dev2),
                Arc::new(pointer_lease::Lease::new()),
                Box::new(inv2),
            ),
            source: executor::ScriptedSource::new(vec![demo_snapshot(2)]),
            feed: input_hook::ChannelFeed::new(rx2),
        };
        let mut ag = Agent::new(
            Box::new(runner),
            Budget {
                max_steps: 5,
                max_ms: 5000,
            },
            None,
        );
        ag.handle(AgentEvent::Utterance {
            id: 1,
            text: "点确定".to_string(),
        });
        ag.handle(AgentEvent::ModelStep { id: 1, step });
        assert_eq!(ag.stats.steps_executed, 1);
        assert_eq!(dlog2.lock().unwrap().clicks.len(), 1, "execute did not click");
    }
}
