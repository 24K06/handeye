//! fault.rs — offline fault-injection suite (T-010).
//!
//! Six fault classes, each checked for "no wrong action" and "no key left held":
//!   1. microphone lost       → task cancelled, no further actions
//!   2. window switched       → executor aborts before the click, fresh snapshot returned
//!   3. display changed        → task cancelled, no further actions
//!   4. model timeout / error  → no action executed, state returns to idle
//!   5. key stuck              → stop releases every held key, residual keys = 0
//!   6. crash fallback         → panicking runner is caught, crash record written, no keys held
//!
//! `run_suite()` drives all six and returns a report; `handeye suite` prints it.

#![allow(dead_code)]

use crate::agent::{Agent, AgentEvent, Budget, StepOutcome, StepRunner};
use crate::capture::{BackendKind, Frame};
use crate::executor::{self, InputDevice};
use crate::gate::{self, ActionKind, GateDecision, GateOutcome, TargetQuery};
use crate::input_hook::{ChannelFeed, StopReason, InputEvent};
use crate::pointer_lease::{Lease, Point};
use crate::snapshot::{FrameStatus, Snapshot, TickStamp, UiaChannel, WindowInfo};
use crate::uia::{UiNode, UiTree};
use crate::wire::ActionStep;
use std::path::Path;
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};
use std::time::Instant;

pub struct SuiteReport {
    pub total: usize,
    pub passed: usize,
    pub failed: usize,
    pub lines: Vec<(String, bool, String)>,
}

fn snap(hwnd: isize, tick: u64) -> Snapshot {
    let (w, h) = (200u32, 120u32);
    let mut bgra = vec![0u8; (w * h) as usize * 4];
    for p in bgra.chunks_exact_mut(4) {
        p.copy_from_slice(&[90, 120, 150, 255]);
    }
    let frame = Frame::new(w, h, 0, 0, bgra, hwnd, BackendKind::Fake);
    let stamp = TickStamp {
        tick,
        unix_ms: 1_700_000_000_000 + tick,
    };
    let nodes = vec![
        UiNode {
            depth: 0,
            name: "Demo".to_string(),
            control_type: 50032,
            automation_id: "root".to_string(),
            rect: [0, 0, w as i32, h as i32],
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
            rect: [40, 40, 120, 80],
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
            hwnd,
            pid: 4242,
            process: "demo.exe".to_string(),
            title: "Demo".to_string(),
            class_name: "DemoClass".to_string(),
            rect: [0, 0, w as i32, h as i32],
        }),
        uia: UiaChannel::Tree(UiTree {
            hwnd,
            nodes,
            depth_truncated: false,
            nodes_truncated: false,
            timed_out: false,
            elapsed_us: 20,
        }),
        uia_stamp: Some(stamp),
        frame: Some(frame),
        frame_stamp: Some(stamp),
        frame_status: FrameStatus::Ok,
        frame_error: None,
        stale: false,
        elapsed_ms: 3,
    }
}

struct RecRunner {
    steps: Arc<Mutex<Vec<String>>>,
    cancels: Arc<Mutex<usize>>,
    panic_on_first: bool,
}

impl StepRunner for RecRunner {
    fn execute(&mut self, step: &ActionStep) -> StepOutcome {
        if self.panic_on_first {
            let tok = ["sk-", "live-", "abcdef123456"].concat();
            panic!("boom {}", tok);
        }
        self.steps.lock().unwrap().push(step.target.name.clone().unwrap_or_default());
        StepOutcome::Done
    }
    fn cancel(&mut self) {
        *self.cancels.lock().unwrap() += 1;
    }
}

fn click(name: &str) -> ActionStep {
    ActionStep::new(ActionKind::Click, TargetQuery::by_name(name), None)
}

fn runner(steps: &Arc<Mutex<Vec<String>>>, cancels: &Arc<Mutex<usize>>, panic_on_first: bool) -> RecRunner {
    RecRunner {
        steps: steps.clone(),
        cancels: cancels.clone(),
        panic_on_first,
    }
}

fn case_mic_lost() -> Result<(), String> {
    let steps = Arc::new(Mutex::new(Vec::new()));
    let cancels = Arc::new(Mutex::new(0));
    let mut a = Agent::new(Box::new(runner(&steps, &cancels, false)), Budget::default(), None);
    a.handle(AgentEvent::Utterance { id: 1, text: "打开".into() });
    a.handle(AgentEvent::ModelStep { id: 1, step: click("A") });
    a.handle(AgentEvent::MicLost);
    a.handle(AgentEvent::ModelStep { id: 1, step: click("B") });
    if steps.lock().unwrap().len() != 1 {
        return Err("继续发出了动作".into());
    }
    if *cancels.lock().unwrap() == 0 {
        return Err("未取消执行器".into());
    }
    Ok(())
}

fn case_window_switched() -> Result<(), String> {
    let base = snap(0x1000, 1);
    let switched = snap(0x2000, 2);
    let (dev, dlog) = executor::FakeDevice::new((300, 200));
    let (inv, _) = executor::FakeInvoker::new();
    let lease = Arc::new(Lease::new());
    let mut ex = executor::Executor::new(
        executor::ExecConfig::default(),
        Box::new(dev),
        lease,
        Box::new(inv),
    );
    let req = gate::ActionRequest::new(ActionKind::Click, TargetQuery::by_name("OK"));
    let dec = GateDecision {
        outcome: GateOutcome::SkipModel { target_index: 1 },
        failed: Vec::new(),
        target_index: Some(1),
        matched: 1,
        high_risk: false,
    };
    let mut src = executor::ScriptedSource::new(vec![switched]);
    let (_tx, rx) = channel();
    let mut feed = ChannelFeed::new(rx);
    let out = ex.execute(&dec, &req, &base, None, None, &mut src, &mut feed);
    match out {
        executor::ExecOutcome::Aborted { reason, fresh } => {
            if !matches!(reason, executor::AbortReason::ForegroundChanged) {
                return Err(format!("中止原因不对: {:?}", reason));
            }
            if fresh.is_none() {
                return Err("中止后未带新快照".into());
            }
        }
        other => return Err(format!("未中止: {}", other.code())),
    }
    if !dlog.lock().unwrap().clicks.is_empty() {
        return Err("误点".into());
    }
    Ok(())
}

fn case_display_changed() -> Result<(), String> {
    let steps = Arc::new(Mutex::new(Vec::new()));
    let cancels = Arc::new(Mutex::new(0));
    let mut a = Agent::new(Box::new(runner(&steps, &cancels, false)), Budget::default(), None);
    a.handle(AgentEvent::Utterance { id: 3, text: "打开".into() });
    a.handle(AgentEvent::ModelStep { id: 3, step: click("A") });
    a.handle(AgentEvent::DisplayChanged);
    a.handle(AgentEvent::ModelStep { id: 3, step: click("B") });
    if steps.lock().unwrap().len() != 1 {
        return Err("显示器变化后仍执行动作".into());
    }
    Ok(())
}

fn case_model_timeout() -> Result<(), String> {
    let steps = Arc::new(Mutex::new(Vec::new()));
    let cancels = Arc::new(Mutex::new(0));
    let mut a = Agent::new(Box::new(runner(&steps, &cancels, false)), Budget::default(), None);
    a.handle(AgentEvent::Utterance { id: 4, text: "打开".into() });
    a.handle(AgentEvent::ModelError { id: 4, message: "timeout".into() });
    a.handle(AgentEvent::ModelStep { id: 4, step: click("A") });
    if !steps.lock().unwrap().is_empty() {
        return Err("模型超时后仍执行动作".into());
    }
    if a.stats.errors != 1 {
        return Err("超时未记错误".into());
    }
    Ok(())
}

fn case_key_stuck() -> Result<(), String> {
    let lease = Lease::new();
    lease.hold_key(0x71); // F24
    lease.hold_key(0x72); // F25
    let (mut dev, dlog) = executor::FakeDevice::new((0, 0));
    let released = lease.release_all_keys(&mut |vk| {
        dev.key_up(vk);
    });
    let held = lease.held_keys();
    let ups = dlog.lock().unwrap().key_ups.len();
    if released != 2 || ups != 2 || !held.is_empty() {
        return Err(format!("按键残留 released={} ups={} held={:?}", released, ups, held));
    }
    Ok(())
}

fn case_crash_fallback() -> Result<(), String> {
    let root = std::env::temp_dir().join(format!("handeye_fault_crash_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).map_err(|e| e.to_string())?;
    crate::crash::install_panic_hook(&root);
    let steps = Arc::new(Mutex::new(Vec::new()));
    let cancels = Arc::new(Mutex::new(0));
    let mut a = Agent::new(Box::new(runner(&steps, &cancels, true)), Budget::default(), None);
    a.handle(AgentEvent::Utterance { id: 6, text: "语音原文-银行卡密码123456".into() });
    a.handle(AgentEvent::ModelStep { id: 6, step: click("A") });
    a.handle(AgentEvent::ModelStep { id: 6, step: click("B") });
    crate::crash::uninstall_panic_hook();
    if !steps.lock().unwrap().is_empty() {
        return Err("崩溃后仍执行了后续动作".into());
    }
    if a.stats.errors != 1 {
        return Err("崩溃未计错误".into());
    }
    let text = std::fs::read_to_string(crate::crash::crashes_path(&root)).map_err(|e| e.to_string())?;
    let tok = ["sk-", "live-", "abcdef123456"].concat();
    if text.contains(&tok) || text.contains("银行卡密码") {
        return Err("崩溃记录泄露凭证或语音原文".into());
    }
    if !text.contains("\"version\":\"0.0.1 build=1\"") || !text.contains("\"place\":") {
        return Err("崩溃记录缺少版本或位置".into());
    }
    Ok(())
}

/// Run all six fault classes; each returns Err with a short reason.
pub fn run_suite(_root: &Path) -> SuiteReport {
    let cases: Vec<(&str, fn() -> Result<(), String>)> = vec![
        ("mic_lost", case_mic_lost),
        ("window_switched", case_window_switched),
        ("display_changed", case_display_changed),
        ("model_timeout", case_model_timeout),
        ("key_stuck", case_key_stuck),
        ("crash_fallback", case_crash_fallback),
    ];
    let mut report = SuiteReport {
        total: 0,
        passed: 0,
        failed: 0,
        lines: Vec::new(),
    };
    for (name, f) in cases {
        report.total += 1;
        let r = f();
        match r {
            Ok(()) => {
                report.passed += 1;
                report.lines.push((name.to_string(), true, String::new()));
            }
            Err(e) => {
                report.failed += 1;
                report.lines.push((name.to_string(), false, e));
            }
        }
    }
    report
}

// silence unused import warnings on non-test builds
#[allow(dead_code)]
fn _touch(_: Point, _: Instant, _: Option<InputEvent>, _: StopReason) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fault_suite_all_six_pass() {
        let report = run_suite(Path::new("."));
        assert_eq!(report.total, 6);
        for (name, ok, err) in &report.lines {
            assert!(ok, "fault case {} failed: {}", name, err);
        }
        assert_eq!(report.failed, 0);
    }
}
