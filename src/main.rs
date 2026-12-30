mod capture;
mod executor;
mod gate;
mod input_hook;
mod logging;
mod pointer_lease;
mod snapshot;
mod uia;

use logging::{Channel, Logger, MAX_FILE_BYTES};
use snapshot::{FrameStatus, Senser, SenseConfig, UiaChannel};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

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
