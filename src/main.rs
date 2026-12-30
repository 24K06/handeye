mod capture;
mod gate;
mod logging;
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
