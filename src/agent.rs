//! agent.rs — single-threaded state-machine event loop (T-009).
//!
//! Everything that happens in a task is an event posted into one channel: what the user said
//! (voice), model stream deltas / completed steps, execution results, input-hook takeover or
//! stop, audio level and markers. One thread drains that channel and owns all state, so there
//! is no concurrent shared mutable state and no idle tick:
//!
//!   * idle: plain blocking `recv()` — zero wakeups, zero CPU;
//!   * while a task is active: `recv_timeout(remaining budget)` so the task deadline can fire
//!     without a periodic poll;
//!   * a complete model step is dispatched the moment it arrives (stepwise streaming);
//!   * saying "不对 / 算了" bumps the utterance id, cancels the runner and drops every step
//!     carrying an older id (invalidated, never executed);
//!   * steps beyond `Budget::max_steps` or past `Budget::max_ms` stop the task;
//!   * high-risk steps (send / delete / pay) wait for an explicit `Confirm` event.
//!
//! Reference note: the event-loop / cancellation ideas are only *learned* from the SayHand
//! project; no code from it is copied or reused.

#![allow(dead_code)]

use crate::input_hook::{InputEvent, StopReason};
use crate::logging::{Channel, Logger};
use crate::wire::ActionStep;
use std::collections::VecDeque;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

pub const CANCEL_WORDS: [&str; 5] = ["不对", "算了", "取消", "停下", "别动"];
pub const DEFAULT_MAX_STEPS: usize = 20;
pub const DEFAULT_MAX_MS: u64 = 120_000;

/// True when the utterance is a correction / abort phrase.
pub fn is_cancel_utterance(text: &str) -> bool {
    let t = text.trim();
    if t.is_empty() {
        return false;
    }
    CANCEL_WORDS.iter().any(|w| t.contains(w))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Budget {
    pub max_steps: usize,
    pub max_ms: u64,
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            max_steps: DEFAULT_MAX_STEPS,
            max_ms: DEFAULT_MAX_MS,
        }
    }
}

impl Budget {
    pub fn from_env() -> Self {
        let mut b = Self::default();
        if let Ok(v) = std::env::var("HANDEYE_MAX_STEPS") {
            if let Ok(n) = v.trim().parse::<usize>() {
                if n > 0 {
                    b.max_steps = n;
                }
            }
        }
        if let Ok(v) = std::env::var("HANDEYE_MAX_MS") {
            if let Ok(n) = v.trim().parse::<u64>() {
                if n > 0 {
                    b.max_ms = n;
                }
            }
        }
        b
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StepOutcome {
    Done,
    Skipped,
    Aborted(String),
    NotExecuted(String),
}

impl StepOutcome {
    pub fn code(&self) -> &'static str {
        match self {
            StepOutcome::Done => "done",
            StepOutcome::Skipped => "skipped",
            StepOutcome::Aborted(_) => "aborted",
            StepOutcome::NotExecuted(_) => "not_executed",
        }
    }
}

/// Executes one validated step. The production runner wraps the executor/gate; tests record.
pub trait StepRunner: Send {
    fn execute(&mut self, step: &ActionStep) -> StepOutcome;
    /// Called when the current utterance is cancelled (correction phrase, stop, takeover).
    fn cancel(&mut self) {}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Idle,
    Planning,
    Executing,
    ConfirmPending,
    Paused,
    BudgetExceeded,
    Done,
}

impl State {
    pub fn name(self) -> &'static str {
        match self {
            State::Idle => "idle",
            State::Planning => "planning",
            State::Executing => "executing",
            State::ConfirmPending => "confirm_pending",
            State::Paused => "paused",
            State::BudgetExceeded => "budget_exceeded",
            State::Done => "done",
        }
    }
}

/// Every input to the state machine arrives as one of these.
#[derive(Clone, Debug)]
pub enum AgentEvent {
    /// Voice text for a new utterance. `id` is assigned by the producer (monotonic).
    Utterance { id: u64, text: String },
    /// A text delta from the model stream (display / logging only).
    ModelDelta { id: u64, text: String },
    /// One complete action parsed from the model stream.
    ModelStep { id: u64, step: ActionStep },
    /// The model stream ended normally.
    ModelDone { id: u64 },
    /// The model stream failed (network, auth, timeout...).
    ModelError { id: u64, message: String },
    /// Execution result pushed back into the loop.
    ExecResult { id: u64, code: String },
    /// Input hook event (takeover / stop).
    Input { event: InputEvent },
    /// Microphone level sample 0-100.
    AudioLevel(u8),
    /// Free-form marker (start / end / user correction).
    Marker(String),
    /// Answer to a pending high-risk confirmation.
    Confirm { id: u64, approved: bool },
    /// Microphone was lost mid-task (device unplugged / capture error).
    MicLost,
    /// Display geometry changed (resolution / monitor removed).
    DisplayChanged,
    Quit,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentStats {
    pub utterances: u32,
    pub steps_seen: u32,
    pub steps_executed: u32,
    pub steps_aborted: u32,
    pub steps_invalidated: u32,
    pub cancels: u32,
    pub budget_stops: u32,
    pub confirms_asked: u32,
    pub confirms_denied: u32,
    pub errors: u32,
    /// Messages actually delivered to the loop (idle expects 0 over a quiet window).
    pub wakeups: u32,
    /// Deadline re-arms while a task is active (idle expects 0).
    pub timeouts: u32,
}

pub struct Agent {
    state: State,
    pub budget: Budget,
    runner: Box<dyn StepRunner>,
    log: Option<Logger>,
    current_id: u64,
    started: Option<Instant>,
    pending_confirm: Option<ActionStep>,
    queued: VecDeque<ActionStep>,
    pub stats: AgentStats,
}

impl Agent {
    pub fn new(runner: Box<dyn StepRunner>, budget: Budget, log: Option<Logger>) -> Self {
        Self {
            state: State::Idle,
            budget,
            runner,
            log,
            current_id: 0,
            started: None,
            pending_confirm: None,
            queued: VecDeque::new(),
            stats: AgentStats::default(),
        }
    }

    pub fn state(&self) -> State {
        self.state
    }

    pub fn current_id(&self) -> u64 {
        self.current_id
    }

    fn active(&self) -> bool {
        matches!(
            self.state,
            State::Planning | State::Executing | State::ConfirmPending
        )
    }

    fn log(&self, ch: Channel, msg: &str) {
        if let Some(l) = &self.log {
            let _ = l.log(ch, msg);
        }
    }

    fn remaining_ms(&self) -> u64 {
        match self.started {
            Some(t) => {
                let spent = t.elapsed().as_millis() as u64;
                self.budget.max_ms.saturating_sub(spent)
            }
            None => self.budget.max_ms,
        }
    }

    fn reset_task(&mut self) {
        self.started = None;
        self.pending_confirm = None;
        self.queued.clear();
    }

    /// Stop the current utterance: old-id events become invalid from here on.
    fn cancel_current(&mut self, why: &str) {
        let was_active = self.active() || !self.queued.is_empty() || self.pending_confirm.is_some();
        self.current_id += 1;
        self.queued.clear();
        self.pending_confirm = None;
        self.runner.cancel();
        self.state = State::Idle;
        self.started = None;
        if was_active {
            self.stats.cancels += 1;
            self.log(
                Channel::Operation,
                &format!("utterance cancelled reason={} id={}", why, self.current_id),
            );
        }
    }

    fn budget_stop(&mut self, why: &str) {
        self.stats.budget_stops += 1;
        self.queued.clear();
        self.pending_confirm = None;
        self.runner.cancel();
        self.state = State::BudgetExceeded;
        self.started = None;
        self.log(
            Channel::System,
            &format!(
                "budget stop reason={} max_steps={} max_ms={}",
                why, self.budget.max_steps, self.budget.max_ms
            ),
        );
    }

    fn run_step(&mut self, step: ActionStep) {
        self.state = State::Executing;
        // Crash fallback: a panicking runner must not leave the loop wedged or keys held.
        let outcome = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.runner.execute(&step)
        })) {
            Ok(o) => o,
            Err(payload) => {
                let msg = if let Some(s) = payload.downcast_ref::<&str>() {
                    (*s).to_string()
                } else if let Some(s) = payload.downcast_ref::<String>() {
                    s.clone()
                } else {
                    "panic".to_string()
                };
                crate::crash::record_if_installed("agent::run_step", &msg);
                self.log(
                    Channel::System,
                    &format!("runner panic scrubbed={}", crate::crash::scrub_reason(&msg)),
                );
                self.runner.cancel();
                self.queued.clear();
                self.pending_confirm = None;
                self.stats.errors += 1;
                self.stats.steps_aborted += 1;
                self.state = State::Idle;
                self.started = None;
                return;
            }
        };
        match &outcome {
            StepOutcome::Done => self.stats.steps_executed += 1,
            StepOutcome::Skipped => self.stats.steps_aborted += 1,
            StepOutcome::Aborted(_) => self.stats.steps_aborted += 1,
            StepOutcome::NotExecuted(_) => self.stats.steps_aborted += 1,
        }
        self.log(
            Channel::Operation,
            &format!(
                "step kind={} outcome={} id={}",
                step.kind.code(),
                outcome.code(),
                self.current_id
            ),
        );
        if self.state == State::Executing {
            self.state = State::Planning;
        }
    }

    fn drain_queue(&mut self) {
        while self.state != State::ConfirmPending {
            let next = match self.queued.pop_front() {
                Some(s) => s,
                None => break,
            };
            if next.high_risk() {
                self.stats.confirms_asked += 1;
                self.pending_confirm = Some(next);
                self.state = State::ConfirmPending;
                self.log(Channel::Operation, "confirm asked kind_high_risk=true");
                return;
            }
            self.run_step(next);
        }
    }

    /// Feed one event. Pure state transition; no I/O besides the logger.
    pub fn handle(&mut self, ev: AgentEvent) {
        match ev {
            AgentEvent::Quit => {}
            AgentEvent::AudioLevel(_) => {}
            AgentEvent::Marker(m) => self.log(Channel::System, &format!("marker {}", m)),
            AgentEvent::MicLost => {
                self.log(Channel::System, "fault mic_lost");
                self.cancel_current("mic_lost");
            }
            AgentEvent::DisplayChanged => {
                self.log(Channel::System, "fault display_changed");
                self.cancel_current("display_changed");
            }
            AgentEvent::Input { event } => match event {
                InputEvent::Takeover { .. } => {
                    if self.active() {
                        self.runner.cancel();
                        self.state = State::Paused;
                        self.log(Channel::Operation, "paused takeover=true");
                    }
                }
                InputEvent::Stop { reason, .. } => {
                    let why = match reason {
                        StopReason::EscDouble => "esc_double",
                        StopReason::Signal => "stop_signal",
                    };
                    self.cancel_current(why);
                }
            },
            AgentEvent::Utterance { id, text } => {
                if is_cancel_utterance(&text) {
                    self.cancel_current("correction_phrase");
                    return;
                }
                self.reset_task();
                self.current_id = id;
                self.started = Some(Instant::now());
                self.state = State::Planning;
                self.stats.utterances += 1;
                self.log(
                    Channel::Operation,
                    &format!("utterance start id={} chars={}", id, text.chars().count()),
                );
            }
            AgentEvent::ModelDelta { id, .. } => {
                if id == self.current_id && self.active() {
                    self.log(Channel::Ai, &format!("model delta id={}", id));
                }
            }
            AgentEvent::ModelStep { id, step } => {
                if id != self.current_id || !self.active() {
                    self.stats.steps_invalidated += 1;
                    self.log(
                        Channel::Ai,
                        &format!("model step invalidated id={}", id),
                    );
                    return;
                }
                if self.remaining_ms() == 0 {
                    self.stats.steps_invalidated += 1;
                    self.budget_stop("time");
                    return;
                }
                if self.stats.steps_seen as usize >= self.budget.max_steps {
                    self.stats.steps_invalidated += 1;
                    self.budget_stop("steps");
                    return;
                }
                self.stats.steps_seen += 1;
                if self.state == State::ConfirmPending {
                    self.queued.push_back(step);
                    return;
                }
                if step.high_risk() {
                    // Flush earlier queued steps first, then ask for confirmation.
                    self.queued.push_back(step);
                    self.drain_queue();
                    return;
                }
                self.run_step(step);
            }
            AgentEvent::ModelDone { id } => {
                if id == self.current_id {
                    self.log(Channel::Ai, &format!("model done id={}", id));
                    if self.state == State::Planning {
                        self.state = State::Done;
                        self.started = None;
                    }
                }
            }
            AgentEvent::ModelError { id, message } => {
                if id == self.current_id {
                    self.stats.errors += 1;
                    self.log(Channel::Ai, &format!("model error id={} msg={}", id, message));
                    self.state = State::Idle;
                    self.started = None;
                }
            }
            AgentEvent::ExecResult { id, code } => {
                if id == self.current_id {
                    self.log(Channel::System, &format!("exec result id={} code={}", id, code));
                }
            }
            AgentEvent::Confirm { id, approved } => {
                if id != self.current_id || self.state != State::ConfirmPending {
                    return;
                }
                let step = self.pending_confirm.take();
                if !approved {
                    self.stats.confirms_denied += 1;
                    self.log(Channel::Operation, "confirm denied");
                    self.queued.clear();
                    self.state = State::Planning;
                    return;
                }
                self.state = State::Planning;
                if let Some(s) = step {
                    // Human explicitly approved this high-risk step: run it directly.
                    self.run_step(s);
                }
                self.drain_queue();
            }
        }
    }

    /// Check the time budget while a task is active. Returns true if the task was stopped.
    fn check_deadline(&mut self) -> bool {
        if self.active() && self.remaining_ms() == 0 {
            self.budget_stop("time");
            return true;
        }
        false
    }

    /// Drive the loop until `Quit` or the channel closes.
    ///
    /// Idle = blocking recv (no timer, no wakeups). Active task = recv_timeout bounded by the
    /// remaining budget so the deadline can fire; no fixed polling interval.
    pub fn run(&mut self, rx: &Receiver<AgentEvent>) {
        loop {
            let ev = if self.active() && self.started.is_some() {
                let rem = self.remaining_ms().max(1);
                match rx.recv_timeout(Duration::from_millis(rem)) {
                    Ok(e) => e,
                    Err(RecvTimeoutError::Timeout) => {
                        self.stats.timeouts += 1;
                        self.check_deadline();
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            } else {
                match rx.recv() {
                    Ok(e) => e,
                    Err(_) => break,
                }
            };
            if matches!(ev, AgentEvent::Quit) {
                break;
            }
            self.stats.wakeups += 1;
            self.handle(ev);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gate::{ActionKind, TargetQuery};
    use crate::wire::{StreamState, WireConfig};
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct Record {
        steps: Vec<ActionStep>,
        cancels: usize,
    }

    struct RecordingRunner {
        rec: Arc<Mutex<Record>>,
        delay_ms: u64,
    }

    impl StepRunner for RecordingRunner {
        fn execute(&mut self, step: &ActionStep) -> StepOutcome {
            if self.delay_ms > 0 {
                std::thread::sleep(Duration::from_millis(self.delay_ms));
            }
            self.rec.lock().unwrap().steps.push(step.clone());
            StepOutcome::Done
        }
        fn cancel(&mut self) {
            self.rec.lock().unwrap().cancels += 1;
        }
    }

    fn click(name: &str) -> ActionStep {
        ActionStep::new(ActionKind::Click, TargetQuery::by_name(name), None)
    }

    fn buffer(lines: &[&str]) -> Logger {
        let dir = std::env::temp_dir().join(format!(
            "handeye_agent_test_{}_{}",
            std::process::id(),
            lines.len()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        Logger::init(&dir).expect("logger")
    }

    #[test]
    fn cancel_words_detected() {
        assert!(is_cancel_utterance("不对"));
        assert!(is_cancel_utterance("算了，别弄了"));
        assert!(is_cancel_utterance("取消"));
        assert!(!is_cancel_utterance("打开设置"));
    }

    #[test]
    fn streaming_first_step_runs_before_stream_ends() {
        // Feed the model stream chunk by chunk on a worker thread; step 1 must be executing
        // while the stream still has not reached [DONE].
        let rec = Arc::new(Mutex::new(Record::default()));
        let runner = RecordingRunner {
            rec: rec.clone(),
            delay_ms: 0,
        };
        let agent = Agent::new(Box::new(runner), Budget::default(), None);
        let log = buffer(&["stream_first"]);
        let mut agent = agent;
        agent.log = Some(log);
        let (tx, rx) = mpsc::channel::<AgentEvent>();
        let handle = std::thread::spawn(move || {
            agent.run(&rx);
            agent
        });
        tx.send(AgentEvent::Utterance {
            id: 1,
            text: "点确定".to_string(),
        })
        .unwrap();
        // Step 1 arrives complete, stream still open.
        tx.send(AgentEvent::ModelStep {
            id: 1,
            step: click("OK"),
        })
        .unwrap();
        // Wait until step 1 has actually been executed, before ModelDone is ever sent.
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if rec.lock().unwrap().steps.len() == 1 {
                break;
            }
            assert!(Instant::now() < deadline, "step 1 was not executed while stream open");
            std::thread::sleep(Duration::from_millis(5));
        }
        // Now the second step + end of stream arrive.
        tx.send(AgentEvent::ModelStep {
            id: 1,
            step: click("Next"),
        })
        .unwrap();
        tx.send(AgentEvent::ModelDone { id: 1 }).unwrap();
        tx.send(AgentEvent::Quit).unwrap();
        let agent = handle.join().unwrap();
        assert_eq!(rec.lock().unwrap().steps.len(), 2);
        assert_eq!(agent.stats.steps_executed, 2);
    }

    #[test]
    fn cancel_invalidates_all_pending_steps() {
        // 10 trials: feed steps; at a random-ish point send a correction phrase; every step
        // that arrives afterwards is invalidated and no new action is emitted.
        for trial in 0..10u32 {
            let rec = Arc::new(Mutex::new(Record::default()));
            let runner = RecordingRunner {
                rec: rec.clone(),
                delay_ms: 0,
            };
            let mut agent = Agent::new(Box::new(runner), Budget::default(), None);
            let (tx, rx) = mpsc::channel::<AgentEvent>();
            let handle = std::thread::spawn(move || {
                agent.run(&rx);
                agent
            });
            let cut = (trial as usize) % 3; // how many pre-cancel steps run
            tx.send(AgentEvent::Utterance {
                id: 100 + trial as u64,
                text: "打开设置".to_string(),
            })
            .unwrap();
            for i in 0..cut {
                tx.send(AgentEvent::ModelStep {
                    id: 100 + trial as u64,
                    step: click(&format!("step{}", i)),
                })
                .unwrap();
            }
            // Make sure the pre-cancel steps were processed before cancelling.
            let deadline = Instant::now() + Duration::from_secs(2);
            while rec.lock().unwrap().steps.len() < cut {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(2));
            }
            let t0 = Instant::now();
            tx.send(AgentEvent::Utterance {
                id: 200 + trial as u64,
                text: "不对，算了".to_string(),
            })
            .unwrap();
            // Remaining steps from the old stream keep arriving.
            for i in cut..6 {
                tx.send(AgentEvent::ModelStep {
                    id: 100 + trial as u64,
                    step: click(&format!("stale{}", i)),
                })
                .unwrap();
            }
            tx.send(AgentEvent::Quit).unwrap();
            let agent = handle.join().unwrap();
            let elapsed = t0.elapsed();
            assert!(elapsed <= Duration::from_millis(100), "cancel latency too high: {:?}", elapsed);
            let rec = rec.lock().unwrap();
            assert_eq!(rec.steps.len(), cut, "a stale step was executed after cancel");
            assert_eq!(agent.stats.cancels, 1);
            let stale_arrived = 6 - cut;
            assert!(
                agent.stats.steps_invalidated as usize >= stale_arrived,
                "not every pending step was invalidated"
            );
        }
    }

    #[test]
    fn cancel_within_100ms_under_load() {
        // Pre-cancel pending steps queued behind a high-risk confirmation also get voided.
        let rec = Arc::new(Mutex::new(Record::default()));
        let runner = RecordingRunner {
            rec: rec.clone(),
            delay_ms: 0,
        };
        let mut agent = Agent::new(Box::new(runner), Budget::default(), None);
        let (tx, rx) = mpsc::channel::<AgentEvent>();
        let handle = std::thread::spawn(move || {
            agent.run(&rx);
            agent
        });
        tx.send(AgentEvent::Utterance {
            id: 1,
            text: "发送邮件".to_string(),
        })
        .unwrap();
        tx.send(AgentEvent::ModelStep {
            id: 1,
            step: ActionStep::new(ActionKind::Send, TargetQuery::by_name("发送"), None),
        })
        .unwrap();
        tx.send(AgentEvent::ModelStep {
            id: 1,
            step: click("后续步骤"),
        })
        .unwrap();
        std::thread::sleep(Duration::from_millis(20));
        let t0 = Instant::now();
        tx.send(AgentEvent::Utterance {
            id: 99,
            text: "算了".to_string(),
        })
        .unwrap();
        tx.send(AgentEvent::Quit).unwrap();
        let agent = handle.join().unwrap();
        assert!(t0.elapsed() <= Duration::from_millis(100));
        assert!(rec.lock().unwrap().steps.is_empty(), "queued steps survived cancel");
        assert_eq!(agent.stats.steps_executed, 0);
    }

    #[test]
    fn high_risk_step_waits_for_confirm() {
        let rec = Arc::new(Mutex::new(Record::default()));
        let runner = RecordingRunner {
            rec: rec.clone(),
            delay_ms: 0,
        };
        let mut agent = Agent::new(Box::new(runner), Budget::default(), None);
        let send_step = ActionStep::new(ActionKind::Send, TargetQuery::by_name("发送"), None);
        agent.handle(AgentEvent::Utterance {
            id: 1,
            text: "发出去".to_string(),
        });
        agent.handle(AgentEvent::ModelStep {
            id: 1,
            step: send_step.clone(),
        });
        assert_eq!(agent.state(), State::ConfirmPending);
        assert_eq!(rec.lock().unwrap().steps.len(), 0, "high-risk ran before confirm");
        agent.handle(AgentEvent::Confirm {
            id: 1,
            approved: false,
        });
        assert_eq!(rec.lock().unwrap().steps.len(), 0, "high-risk ran after denial");
        assert_eq!(agent.stats.confirms_denied, 1);

        // Confirm path.
        let rec2 = Arc::new(Mutex::new(Record::default()));
        let runner2 = RecordingRunner {
            rec: rec2.clone(),
            delay_ms: 0,
        };
        let mut agent2 = Agent::new(Box::new(runner2), Budget::default(), None);
        agent2.handle(AgentEvent::Utterance {
            id: 1,
            text: "发出去".to_string(),
        });
        agent2.handle(AgentEvent::ModelStep {
            id: 1,
            step: send_step,
        });
        agent2.handle(AgentEvent::Confirm {
            id: 1,
            approved: true,
        });
        assert_eq!(rec2.lock().unwrap().steps.len(), 1);
    }

    #[test]
    fn budget_steps_stops_task() {
        let rec = Arc::new(Mutex::new(Record::default()));
        let runner = RecordingRunner {
            rec: rec.clone(),
            delay_ms: 0,
        };
        let mut agent = Agent::new(
            Box::new(runner),
            Budget {
                max_steps: 3,
                max_ms: 10_000,
            },
            None,
        );
        agent.handle(AgentEvent::Utterance {
            id: 1,
            text: "做很多事".to_string(),
        });
        for i in 0..5 {
            agent.handle(AgentEvent::ModelStep {
                id: 1,
                step: click(&format!("s{}", i)),
            });
        }
        assert_eq!(rec.lock().unwrap().steps.len(), 3);
        assert_eq!(agent.state(), State::BudgetExceeded);
        assert_eq!(agent.stats.budget_stops, 1);
        assert!(agent.stats.steps_invalidated >= 1);
    }

    #[test]
    fn budget_time_stops_task() {
        let rec = Arc::new(Mutex::new(Record::default()));
        let runner = RecordingRunner {
            rec: rec.clone(),
            delay_ms: 0,
        };
        let mut agent = Agent::new(
            Box::new(runner),
            Budget {
                max_steps: 20,
                max_ms: 30,
            },
            None,
        );
        agent.handle(AgentEvent::Utterance {
            id: 1,
            text: "慢慢来".to_string(),
        });
        std::thread::sleep(Duration::from_millis(60));
        agent.handle(AgentEvent::ModelStep {
            id: 1,
            step: click("太晚"),
        });
        assert!(rec.lock().unwrap().steps.is_empty());
        assert_eq!(agent.state(), State::BudgetExceeded);
    }

    #[test]
    fn idle_loop_has_no_wakeups_or_timeouts() {
        let rec = Arc::new(Mutex::new(Record::default()));
        let runner = RecordingRunner {
            rec,
            delay_ms: 0,
        };
        let mut agent = Agent::new(Box::new(runner), Budget::default(), None);
        let (tx, rx) = mpsc::channel::<AgentEvent>();
        let handle = std::thread::spawn(move || {
            agent.run(&rx);
            agent
        });
        std::thread::sleep(Duration::from_millis(400));
        tx.send(AgentEvent::Quit).unwrap();
        let agent = handle.join().unwrap();
        assert_eq!(agent.stats.wakeups, 0, "idle loop woke up without a message");
        assert_eq!(agent.stats.timeouts, 0, "idle loop armed a timer");
    }

    #[test]
    fn issue_event_triggers_cancel() {
        let rec = Arc::new(Mutex::new(Record::default()));
        let runner = RecordingRunner {
            rec: rec.clone(),
            delay_ms: 0,
        };
        let mut agent = Agent::new(Box::new(runner), Budget::default(), None);
        agent.handle(AgentEvent::Utterance {
            id: 1,
            text: "操作".to_string(),
        });
        agent.handle(AgentEvent::ModelStep {
            id: 1,
            step: click("a"),
        });
        assert_eq!(rec.lock().unwrap().steps.len(), 1);
        agent.handle(AgentEvent::Input {
            event: InputEvent::Stop {
                reason: StopReason::EscDouble,
                at: Instant::now(),
            },
        });
        agent.handle(AgentEvent::ModelStep {
            id: 1,
            step: click("b"),
        });
        assert_eq!(rec.lock().unwrap().steps.len(), 1);
        assert_eq!(agent.state(), State::Idle);
    }

    #[test]
    fn wire_stream_feeds_agent_stepwise() {
        // An SSE stream where the first step closes halfway: the agent executes it before the
        // second chunk is even parsed.
        let rec = Arc::new(Mutex::new(Record::default()));
        let runner = RecordingRunner {
            rec: rec.clone(),
            delay_ms: 0,
        };
        let mut agent = Agent::new(Box::new(runner), Budget::default(), None);
        agent.handle(AgentEvent::Utterance {
            id: 1,
            text: "点确定".to_string(),
        });
        let mut st = StreamState::new();
        let step1 = r#"{"kind":"click","target":{"name":"OK"}}"#;
        let chunk1 = format!(
            "data: {{\"choices\":[{{\"delta\":{{\"content\":{}}}}}]}}\n\n",
            crate::wire::Json::Str(step1.to_string()).render()
        );
        for step in st.push_chunk(&chunk1) {
            agent.handle(AgentEvent::ModelStep { id: 1, step });
        }
        assert_eq!(rec.lock().unwrap().steps.len(), 1);
        let _ = WireConfig::default();
    }

    #[cfg(windows)]
    fn thread_cpu_time_100ns() -> u64 {
        use windows::Win32::Foundation::FILETIME;
        use windows::Win32::System::Threading::{GetCurrentThread, GetThreadTimes};
        unsafe {
            let mut c = FILETIME::default();
            let mut e = FILETIME::default();
            let mut k = FILETIME::default();
            let mut u = FILETIME::default();
            let _ = GetThreadTimes(GetCurrentThread(), &mut c, &mut e, &mut k, &mut u);
            let fused = |f: &FILETIME| -> u64 {
                ((f.dwHighDateTime as u64) << 32) | (f.dwLowDateTime as u64)
            };
            fused(&k).saturating_add(fused(&u))
        }
    }

    /// Acceptance: over 60 idle seconds the loop thread burns at most 1 s of CPU and never
    /// wakes up on a timer.
    #[cfg(windows)]
    #[test]
    fn idle_60s_cpu_budget() {
        let rec = Arc::new(Mutex::new(Record::default()));
        let runner = RecordingRunner {
            rec,
            delay_ms: 0,
        };
        let (tx, rx) = mpsc::channel::<AgentEvent>();
        let (tx_ready, rx_ready) = mpsc::channel::<()>();
        let h = std::thread::spawn(move || {
            let mut agent = Agent::new(Box::new(runner), Budget::default(), None);
            let c0 = thread_cpu_time_100ns();
            tx_ready.send(()).unwrap();
            agent.run(&rx);
            let c1 = thread_cpu_time_100ns();
            (c1.saturating_sub(c0), agent.stats)
        });
        rx_ready.recv().unwrap();
        std::thread::sleep(Duration::from_secs(60));
        tx.send(AgentEvent::Quit).unwrap();
        let (cpu_100ns, stats) = h.join().unwrap();
        let cpu_ms = cpu_100ns / 10_000;
        assert!(cpu_ms <= 1000, "idle CPU too high: {} ms over 60 s", cpu_ms);
        assert_eq!(stats.wakeups, 0, "idle loop woke without a message");
        assert_eq!(stats.timeouts, 0, "idle loop armed a timer");
    }
}
