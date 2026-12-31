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
//! Steady rules (T-032, see `steady.rs`): a confirmation expires after 60 s, a silent model
//! times out (12 s, 60 s while thinking), retries are capped at 30 per minute (then the task
//! stops with a notice), a finished step schedules one automatic re-look 800 ms later (up to
//! 2 more looks, then hand over to the human), the last 8 entries within 2 hours stay
//! look-back-able, and 180 s without any event clears the scene with one log line. While a
//! task is active the loop wakes exactly at the next rule deadline instead of polling.
//!
//! Reference note: the event-loop / cancellation / steady ideas are only *learned* from the
//! SayHand project; no code from it is copied or reused.

#![allow(dead_code)]

use crate::input_hook::{InputEvent, StopReason};
use crate::logging::{Channel, Logger};
use crate::proto::Quiet;
use crate::steady::{self, Earlier, LookNext, Relooker, RetryGate, SteadyConfig};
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
    /// A thinking delta (the model is reasoning; the quiet limit relaxes to 60 s).
    ModelThink { id: u64 },
    /// The model stream ended normally.
    ModelDone { id: u64 },
    /// The model stream failed (network, auth, timeout...).
    ModelError { id: u64, message: String },
    /// Execution result pushed back into the loop.
    ExecResult { id: u64, code: String },
    /// Result of a re-look: is the screen still wrong after the step?
    RelookResult { id: u64, still_wrong: bool },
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
    /// Pending confirmations that expired after 60 s without an answer.
    pub confirms_expired: u32,
    pub errors: u32,
    /// Automatic re-looks taken after a finished step.
    pub relooks: u32,
    /// Re-looks that ended with "hand over to the human" (still wrong after 3 looks).
    pub relook_handovers: u32,
    /// Model retries scheduled (inside the 60 s / 30 retry window).
    pub retries: u32,
    /// Tasks stopped because the retry cap was reached.
    pub retry_stops: u32,
    /// Model quiet timeouts (12 s without bytes, 60 s while thinking).
    pub model_timeouts: u32,
    /// Idle clears (180 s without any event).
    pub idle_clears: u32,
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
    /// Steady rules (T-032): defaults until `set_steady` loads settings.
    pub steady: SteadyConfig,
    /// Clock origin for the steady rules; `now` is milliseconds since then.
    t0: Instant,
    now: u64,
    /// When the pending high-risk confirmation was asked (ms since `t0`).
    pending_since: Option<u64>,
    model_quiet: Option<Quiet>,
    relook: Relooker,
    relook_waiting: bool,
    retry_gate: RetryGate,
    /// Last event time (0 = no event yet); 180 s without an event clears the scene once.
    last_active_ms: Option<u64>,
    cleared: bool,
    /// Look-back history: the last 8 entries within 2 hours.
    pub past: Earlier,
    /// Last sentence meant for the user (e.g. "已停止当前任务").
    pub last_notice: Option<String>,
    /// T-039: a caller (the resident daemon) is told whenever the state changes.
    pub watch: Option<Box<dyn Fn(State) + Send>>,
    /// Last state handed to `watch` (so each change is reported exactly once).
    reported: State,
    pub stats: AgentStats,
}

impl Agent {
    pub fn new(runner: Box<dyn StepRunner>, budget: Budget, log: Option<Logger>) -> Self {
        let cfg = SteadyConfig::default();
        Self {
            state: State::Idle,
            budget,
            runner,
            log,
            current_id: 0,
            started: None,
            pending_confirm: None,
            queued: VecDeque::new(),
            steady: cfg,
            t0: Instant::now(),
            now: 0,
            pending_since: None,
            model_quiet: None,
            relook: Relooker::new(cfg),
            relook_waiting: false,
            retry_gate: RetryGate::new(&cfg),
            last_active_ms: None,
            cleared: false,
            past: Earlier::new(&cfg),
            last_notice: None,
            watch: None,
            reported: State::Idle,
            stats: AgentStats::default(),
        }
    }

    /// Hand the current state to `watch` when it changed since the last report.
    fn report_state(&mut self) {
        if self.state != self.reported {
            self.reported = self.state;
            if let Some(w) = &self.watch {
                w(self.state);
            }
        }
    }

    /// Load the `[steady]` settings; rebuilds the helpers that depend on them.
    pub fn set_steady(&mut self, cfg: SteadyConfig) {
        self.steady = cfg;
        self.relook = Relooker::new(cfg);
        self.retry_gate = RetryGate::new(&cfg);
        self.past = Earlier::new(&cfg);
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

    /// 语音原文 / 打字内容：默认只给字数，开 log.text 才给全文（交给 Logger 按设置决定）。
    fn private(&self, s: &str) -> String {
        match &self.log {
            Some(l) => l.private(s),
            None => format!("{{\"chars\":{}}}", s.chars().count()),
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
        self.pending_since = None;
        self.queued.clear();
        self.model_quiet = None;
        self.relook.clear();
        self.relook_waiting = false;
    }

    /// Stop the current utterance: old-id events become invalid from here on.
    fn cancel_current(&mut self, why: &str) {
        let was_active = self.active() || !self.queued.is_empty() || self.pending_confirm.is_some();
        self.current_id += 1;
        self.queued.clear();
        self.pending_confirm = None;
        self.pending_since = None;
        self.model_quiet = None;
        self.relook.clear();
        self.relook_waiting = false;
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
        self.pending_since = None;
        self.model_quiet = None;
        self.relook.clear();
        self.relook_waiting = false;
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
        // 打字/填值的内容：默认只记字数，开 log.text 才记全文（原文先脱敏）
        let text_field = match &step.text {
            Some(text) => format!(" text={}", self.private(text)),
            None => String::new(),
        };
        self.log(
            Channel::Operation,
            &format!(
                "step kind={} outcome={} id={}{}",
                step.kind_label(),
                outcome.code(),
                self.current_id,
                text_field
            ),
        );
        if self.state == State::Executing {
            self.state = State::Planning;
        }
        // A finished step schedules one automatic re-look 800 ms later (steady rule 2).
        if matches!(outcome, StepOutcome::Done) && self.active() {
            let at = self.relook.after_step(self.now);
            self.relook_waiting = false;
            self.log(
                Channel::Operation,
                &format!(
                    "relook scheduled at={} delay_ms={} id={}",
                    at, self.steady.relook_ms, self.current_id
                ),
            );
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
                self.pending_since = Some(self.now);
                self.state = State::ConfirmPending;
                self.log(
                    Channel::Operation,
                    &format!(
                        "confirm asked kind_high_risk=true fresh_ms={} id={}",
                        self.steady.confirm_fresh_ms, self.current_id
                    ),
                );
                return;
            }
            self.run_step(next);
        }
    }

    /// Feed one event. Pure state transition; no I/O besides the logger.
    pub fn handle(&mut self, ev: AgentEvent) {
        let now = self.mono_ms();
        self.handle_at(ev, now);
    }

    /// Like `handle`, with the caller's clock (milliseconds since the agent was created).
    /// Every steady rule (confirm expiry, model quiet, re-look, idle clear) uses this time,
    /// so tests can drive it with a fake clock instead of sleeping.
    pub fn handle_at(&mut self, ev: AgentEvent, now_ms: u64) {
        self.now = now_ms;
        if !matches!(ev, AgentEvent::AudioLevel(_)) {
            self.last_active_ms = Some(now_ms);
            self.cleared = false;
        }
        self.apply(ev);
        self.tick(now_ms);
    }

    fn mono_ms(&self) -> u64 {
        self.t0.elapsed().as_millis() as u64
    }

    /// Advance the steady timers to `now_ms`: confirm expiry, model quiet, re-look, idle clear.
    pub fn tick(&mut self, now_ms: u64) {
        self.now = now_ms;
        if self.active() && self.remaining_ms() == 0 {
            self.budget_stop("time");
        }
        // 1) A pending high-risk confirmation older than 60 s is void.
        if self.state == State::ConfirmPending {
            if let Some(since) = self.pending_since {
                if steady::confirm_expired(&self.steady, since, now_ms) {
                    self.expire_confirm(now_ms);
                }
            }
        }
        // 2) Model quiet: 12 s without bytes (60 s while thinking) is a timeout.
        if self.active() {
            let expired = self.model_quiet.as_ref().is_some_and(|q| q.expired(now_ms));
            if expired {
                let thinking = self.model_quiet.as_ref().is_some_and(|q| q.thinking());
                self.on_model_quiet(now_ms, thinking);
            }
        } else {
            self.model_quiet = None;
        }
        // 3) The automatic re-look is due.
        if self.relook.due(now_ms) && self.relook.take() {
            self.stats.relooks += 1;
            self.relook_waiting = true;
            self.log(
                Channel::Operation,
                &format!(
                    "relook due n={} delay_ms={} id={}",
                    self.relook.looks, self.steady.relook_ms, self.current_id
                ),
            );
        }
        // 4) 180 s without any event clears the scene (once per idle stretch).
        if let Some(last) = self.last_active_ms {
            if !self.cleared && !self.active() && steady::idle_expired(&self.steady, last, now_ms) {
                self.idle_clear(now_ms);
            }
        }
    }

    fn expire_confirm(&mut self, now_ms: u64) {
        let age = self.pending_since.map_or(0, |s| now_ms.saturating_sub(s));
        self.pending_confirm = None;
        self.pending_since = None;
        self.queued.clear();
        self.state = State::Idle;
        self.started = None;
        self.stats.confirms_expired += 1;
        self.log(
            Channel::Operation,
            &format!(
                "confirm expired age_ms={} limit_ms={} id={}",
                age, self.steady.confirm_fresh_ms, self.current_id
            ),
        );
        self.last_notice = Some("确认已过期，这次没有执行".to_string());
    }

    fn on_model_quiet(&mut self, now_ms: u64, thinking: bool) {
        self.stats.model_timeouts += 1;
        self.log(
            Channel::Ai,
            &format!(
                "model quiet timeout limit_ms={} thinking={} id={}",
                if thinking { self.steady.quiet_think_ms } else { self.steady.quiet_ms },
                thinking,
                self.current_id
            ),
        );
        if self.retry_gate.allow(now_ms) {
            self.stats.retries += 1;
            self.log(
                Channel::Ai,
                &format!(
                    "retry scheduled count={} window_ms={} id={}",
                    self.retry_gate.used_at(now_ms),
                    self.steady.retry_window_ms,
                    self.current_id
                ),
            );
            // Start a fresh quiet window and wait for the model to resume.
            self.model_quiet = Some(Quiet::with_limits(
                now_ms,
                self.steady.quiet_ms,
                self.steady.quiet_think_ms,
            ));
        } else {
            self.stats.retry_stops += 1;
            self.last_notice = Some(format!("模型没有回应，{}", steady::STOP_TEXT));
            self.log(
                Channel::Ai,
                &format!(
                    "retry stop count={} window_ms={} id={}",
                    self.retry_gate.used_at(now_ms),
                    self.steady.retry_window_ms,
                    self.current_id
                ),
            );
            self.cancel_current("retry_limit");
        }
    }

    fn idle_clear(&mut self, now_ms: u64) {
        let inactive = self.last_active_ms.map_or(0, |l| now_ms.saturating_sub(l));
        self.queued.clear();
        self.pending_confirm = None;
        self.pending_since = None;
        self.model_quiet = None;
        self.relook.clear();
        self.relook_waiting = false;
        self.current_id = 0;
        self.state = State::Idle;
        self.started = None;
        self.cleared = true;
        self.stats.idle_clears += 1;
        // One line per idle stretch; the look-back history keeps its own 2 h limit.
        self.log(
            Channel::System,
            &format!(
                "idle clear inactive_ms={} limit_ms={} past={}",
                inactive,
                self.steady.idle_clear_ms,
                self.past.len(now_ms)
            ),
        );
    }

    /// The original state transition (no timers); `handle` / `handle_at` wrap it.
    fn apply(&mut self, ev: AgentEvent) {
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
                        self.model_quiet = None;
                        self.relook.clear();
                        self.relook_waiting = false;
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
                // A new task: fresh retry window, fresh quiet watch, and it joins the look-back.
                self.retry_gate.clear();
                self.model_quiet = Some(Quiet::with_limits(
                    self.now,
                    self.steady.quiet_ms,
                    self.steady.quiet_think_ms,
                ));
                self.past.push(self.now, text.clone());
                self.log(
                    Channel::Operation,
                    &format!(
                        "utterance start id={} chars={} text={} past={}",
                        id,
                        text.chars().count(),
                        self.private(&text),
                        self.past.len(self.now)
                    ),
                );
            }
            AgentEvent::ModelDelta { id, .. } => {
                if id == self.current_id && self.active() {
                    if let Some(q) = &mut self.model_quiet {
                        q.note(self.now, None);
                    }
                    self.log(Channel::Ai, &format!("model delta id={}", id));
                }
            }
            AgentEvent::ModelThink { id } => {
                if id == self.current_id && self.active() {
                    if let Some(q) = &mut self.model_quiet {
                        q.note_think(self.now);
                    }
                    self.log(Channel::Ai, &format!("model think id={}", id));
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
                if let Some(q) = &mut self.model_quiet {
                    q.note(self.now, None);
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
                    self.model_quiet = None;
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
                    self.model_quiet = None;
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
            AgentEvent::RelookResult { id, still_wrong } => {
                if id != self.current_id || !self.relook_waiting {
                    return;
                }
                self.relook_waiting = false;
                match self.relook.settle(still_wrong, self.now) {
                    LookNext::Done => {
                        self.log(
                            Channel::Operation,
                            &format!("relook done n={} wrong=false id={}", self.relook.looks, id),
                        );
                    }
                    LookNext::LookAt(at) => {
                        self.log(
                            Channel::Operation,
                            &format!(
                                "relook again at={} n={} id={}",
                                at,
                                self.relook.looks + 1,
                                id
                            ),
                        );
                    }
                    LookNext::HandOver => {
                        self.stats.relook_handovers += 1;
                        self.last_notice = Some("画面还是不对，需要你看一下".to_string());
                        self.log(
                            Channel::Operation,
                            &format!(
                                "relook handover n={} id={}",
                                self.relook.looks, id
                            ),
                        );
                    }
                }
            }
            AgentEvent::Confirm { id, approved } => {
                if id != self.current_id || self.state != State::ConfirmPending {
                    return;
                }
                // Too late: the confirmation expired after 60 s, so it is void either way.
                if let Some(since) = self.pending_since {
                    if steady::confirm_expired(&self.steady, since, self.now) {
                        self.expire_confirm(self.now);
                        return;
                    }
                }
                let step = self.pending_confirm.take();
                self.pending_since = None;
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

    /// How long until the next steady deadline (ms), or None when nothing is scheduled.
    /// The loop waits exactly this long, so there is still no fixed polling interval.
    fn next_wait_ms(&self, now_ms: u64) -> Option<u64> {
        let mut wait: Option<u64> = None;
        let mut add = |ms: u64| {
            let ms = ms.max(1);
            wait = Some(wait.map_or(ms, |w: u64| w.min(ms)));
        };
        if self.active() && self.started.is_some() {
            add(self.remaining_ms());
        }
        if self.state == State::ConfirmPending {
            if let Some(since) = self.pending_since {
                add(self.steady.confirm_fresh_ms.saturating_sub(now_ms.saturating_sub(since)));
            }
        }
        if self.active() {
            if let Some(q) = &self.model_quiet {
                add(q.remaining_ms(now_ms));
            }
        }
        if let Some(at) = self.relook.next_at() {
            add(at.saturating_sub(now_ms));
        }
        if let Some(last) = self.last_active_ms {
            if !self.cleared && !self.active() {
                add(self.steady.idle_clear_ms.saturating_sub(now_ms.saturating_sub(last)));
            }
        }
        wait
    }

    /// Drive the loop until `Quit` or the channel closes.
    ///
    /// No fixed polling: the loop blocks on `recv()` when nothing is scheduled, and waits
    /// exactly until the next rule deadline (budget, confirm expiry, model quiet, re-look,
    /// idle clear) with `recv_timeout`.
    pub fn run(&mut self, rx: &Receiver<AgentEvent>) {
        loop {
            let now = self.mono_ms();
            let wait = self.next_wait_ms(now);
            let ev = match wait {
                Some(ms) => match rx.recv_timeout(Duration::from_millis(ms.max(1))) {
                    Ok(e) => e,
                    Err(RecvTimeoutError::Timeout) => {
                        if self.active() {
                            self.stats.timeouts += 1;
                        }
                        let t = self.mono_ms();
                        self.tick(t);
                        self.report_state();
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                },
                None => match rx.recv() {
                    Ok(e) => e,
                    Err(_) => break,
                },
            };
            if matches!(ev, AgentEvent::Quit) {
                break;
            }
            self.stats.wakeups += 1;
            let t = self.mono_ms();
            self.handle_at(ev, t);
            self.report_state();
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

    // ---------- T-032 主循环稳态（假时钟驱动，不 sleep） ----------

    fn buffer_named(name: &str) -> (Logger, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "handeye_agent_test_{}_{}",
            std::process::id(),
            name
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let logger = Logger::init(&dir).expect("logger");
        (logger, dir)
    }

    fn log_text(dir: &std::path::Path) -> String {
        let mut out = String::new();
        for f in ["system.log", "operation.log", "ai.log"] {
            if let Ok(t) = std::fs::read_to_string(dir.join("logs").join(f)) {
                out.push_str(&t);
            }
        }
        out
    }

    fn count_line(text: &str, needle: &str) -> usize {
        text.lines().filter(|l| l.contains(needle)).count()
    }

    #[test]
    fn model_quiet_12s_and_think_60s_timeout_and_resume_3_of_3() {
        let mut ok_timeout = 0;
        let mut ok_resume = 0;
        let mut ok_think = 0;
        let mut ok_resume_step = 0;
        for _trial in 0..3 {
            let rec = Arc::new(Mutex::new(Record::default()));
            let runner = RecordingRunner { rec: rec.clone(), delay_ms: 0 };
            let mut agent = Agent::new(Box::new(runner), Budget::default(), None);
            agent.handle_at(AgentEvent::Utterance { id: 1, text: "打开设置".to_string() }, 1_000);
            // 12 s - 1 ms of silence: not a timeout yet.
            agent.tick(1_000 + 11_999);
            assert_eq!(agent.stats.model_timeouts, 0);
            // 12 s: timeout recorded once, retry scheduled, task stays alive.
            agent.tick(1_000 + 12_000);
            if agent.stats.model_timeouts == 1 && agent.stats.retries == 1 && agent.active() {
                ok_timeout += 1;
            }
            // The model resumes: the step still runs (task continues).
            agent.handle_at(AgentEvent::ModelDelta { id: 1, text: "好的".to_string() }, 1_000 + 13_000);
            if agent.stats.model_timeouts == 1 && agent.active() {
                ok_resume += 1;
            }
            agent.handle_at(AgentEvent::ModelStep { id: 1, step: click("确定") }, 1_000 + 13_000);
            if rec.lock().unwrap().steps.len() == 1 && agent.state() == State::Planning {
                ok_resume_step += 1;
            }

            // Thinking: the quiet limit relaxes to 60 s.
            let rec2 = Arc::new(Mutex::new(Record::default()));
            let runner2 = RecordingRunner { rec: rec2, delay_ms: 0 };
            let mut think_agent = Agent::new(Box::new(runner2), Budget::default(), None);
            think_agent.handle_at(AgentEvent::Utterance { id: 1, text: "想清楚再点".to_string() }, 1_000);
            think_agent.handle_at(AgentEvent::ModelThink { id: 1 }, 1_000);
            think_agent.tick(1_000 + 59_999);
            assert_eq!(think_agent.stats.model_timeouts, 0, "thinking must not time out at 60 s - 1");
            think_agent.tick(1_000 + 60_000);
            if think_agent.stats.model_timeouts == 1 {
                ok_think += 1;
            }
        }
        assert_eq!(ok_timeout, 3, "12 s silence → timeout 3/3");
        assert_eq!(ok_resume, 3, "resume after timeout 3/3");
        assert_eq!(ok_resume_step, 3, "resumed stream still executes 3/3");
        assert_eq!(ok_think, 3, "thinking timeout at 60 s 3/3");
    }

    #[test]
    fn confirm_expired_never_executes_5_of_5() {
        let send_step = ActionStep::new(ActionKind::Send, TargetQuery::by_name("发送"), None);
        let mut ok = 0;
        for trial in 0..5u64 {
            let t0 = 10_000 * (trial + 1);
            // (a) The answer arrives too late → void, the step never runs.
            let rec = Arc::new(Mutex::new(Record::default()));
            let runner = RecordingRunner { rec: rec.clone(), delay_ms: 0 };
            let mut agent = Agent::new(Box::new(runner), Budget::default(), None);
            agent.handle_at(AgentEvent::Utterance { id: 1, text: "发送邮件".to_string() }, t0);
            agent.handle_at(AgentEvent::ModelStep { id: 1, step: send_step.clone() }, t0 + 10);
            assert_eq!(agent.state(), State::ConfirmPending);
            agent.handle_at(AgentEvent::Confirm { id: 1, approved: true }, t0 + 10 + 60_000);
            let a = rec.lock().unwrap().steps.is_empty()
                && agent.stats.confirms_expired == 1
                && agent.state() != State::ConfirmPending
                && agent.last_notice.as_deref().unwrap_or("").contains("确认已过期");

            // (b) No answer at all: a tick past 60 s voids it; a late "approved" cannot run it.
            let rec2 = Arc::new(Mutex::new(Record::default()));
            let runner2 = RecordingRunner { rec: rec2.clone(), delay_ms: 0 };
            let mut agent2 = Agent::new(Box::new(runner2), Budget::default(), None);
            agent2.handle_at(AgentEvent::Utterance { id: 1, text: "删除文件".to_string() }, t0);
            agent2.handle_at(AgentEvent::ModelStep { id: 1, step: ActionStep::new(ActionKind::Delete, TargetQuery::by_name("删除"), None) }, t0 + 10);
            agent2.tick(t0 + 10 + 59_999);
            let still_pending = agent2.state() == State::ConfirmPending;
            agent2.tick(t0 + 10 + 60_000);
            agent2.handle_at(AgentEvent::Confirm { id: 1, approved: true }, t0 + 10 + 60_000);
            let b = still_pending && rec2.lock().unwrap().steps.is_empty() && agent2.stats.confirms_expired == 1;
            if a && b {
                ok += 1;
            }
        }
        assert_eq!(ok, 5, "60 s confirm expiry 5/5");
    }

    #[test]
    fn retry_limit_stops_task_and_tells_user() {
        let (logger, dir) = buffer_named("retry_cap");
        let rec = Arc::new(Mutex::new(Record::default()));
        let runner = RecordingRunner { rec, delay_ms: 0 };
        let mut agent = Agent::new(Box::new(runner), Budget::default(), Some(logger));
        agent.set_steady(SteadyConfig { quiet_ms: 100, quiet_think_ms: 100, ..SteadyConfig::default() });
        agent.handle_at(AgentEvent::Utterance { id: 1, text: "开始".to_string() }, 0);
        let mut now = 100;
        for _ in 0..29 {
            agent.tick(now);
            now += 100;
        }
        assert_eq!(agent.stats.retries, 29);
        assert_eq!(agent.stats.retry_stops, 0);
        assert!(agent.active(), "29 retries must not stop the task");
        agent.tick(now); // 30th retry inside the window is still allowed
        assert_eq!(agent.stats.retries, 30);
        assert!(agent.active());
        now += 100;
        agent.tick(now); // 31st is over the cap → stop + notice
        assert_eq!(agent.stats.retry_stops, 1);
        assert!(!agent.active(), "task must stop at the retry cap");
        assert_eq!(agent.stats.retries, 30, "never more than 30 retries in the window");
        let notice = agent.last_notice.clone().unwrap_or_default();
        assert!(notice.contains("已停止当前任务"), "notice: {}", notice);
        let text = log_text(&dir);
        assert_eq!(count_line(&text, "retry stop"), 1);
        assert_eq!(count_line(&text, "model quiet timeout"), 31);
    }

    #[test]
    fn relook_after_step_then_handover_to_human_10_of_10() {
        let mut ok = 0;
        for _ in 0..10 {
            let rec = Arc::new(Mutex::new(Record::default()));
            let runner = RecordingRunner { rec: rec.clone(), delay_ms: 0 };
            let mut agent = Agent::new(Box::new(runner), Budget::default(), None);
            agent.handle_at(AgentEvent::Utterance { id: 1, text: "点确定".to_string() }, 0);
            agent.handle_at(AgentEvent::ModelStep { id: 1, step: click("确定") }, 10);
            assert_eq!(rec.lock().unwrap().steps.len(), 1);
            // Not due before 800 ms; due at 10 + 800.
            agent.tick(809);
            assert_eq!(agent.stats.relooks, 0);
            agent.tick(810);
            assert_eq!(agent.stats.relooks, 1);
            let mut at = 810;
            let mut extra = 0;
            loop {
                agent.handle_at(AgentEvent::RelookResult { id: 1, still_wrong: true }, at);
                if agent.stats.relook_handovers == 1 {
                    break;
                }
                at += 800;
                extra += 1;
                assert!(extra <= 2, "more than 2 extra looks");
                agent.tick(at);
            }
            let told = agent.last_notice.as_deref().unwrap_or("").contains("画面还是不对");
            if agent.stats.relooks == 3 && extra == 2 && told {
                ok += 1;
            }
        }
        assert_eq!(ok, 10, "800 ms re-look, at most 2 more, then hand over 10/10");
    }

    #[test]
    fn idle_180s_clears_scene_once_and_logs_one_line() {
        let (logger, dir) = buffer_named("idle_clear");
        let rec = Arc::new(Mutex::new(Record::default()));
        let runner = RecordingRunner { rec, delay_ms: 0 };
        let mut agent = Agent::new(Box::new(runner), Budget::default(), Some(logger));
        agent.handle_at(AgentEvent::Utterance { id: 1, text: "打开设置".to_string() }, 1_000);
        agent.handle_at(AgentEvent::ModelDone { id: 1 }, 1_100);
        assert_eq!(agent.state(), State::Done);
        agent.tick(1_100 + 179_999);
        assert_eq!(agent.stats.idle_clears, 0);
        agent.tick(1_100 + 180_000);
        assert_eq!(agent.stats.idle_clears, 1);
        assert_eq!(agent.state(), State::Idle);
        // One clear and one log line per idle stretch, not more.
        agent.tick(1_100 + 400_000);
        agent.tick(1_100 + 900_000);
        assert_eq!(agent.stats.idle_clears, 1);
        let text = log_text(&dir);
        assert_eq!(count_line(&text, "idle clear"), 1, "{}", text);
        // The look-back entry (2 h / last 8) survives the idle clear.
        assert_eq!(agent.past.len(1_100), 1);
        assert_eq!(agent.past.get(1_100, 0).map(|(_, s)| s), Some("打开设置".to_string()));
    }

    // ---------- T-037 运行日志：语音原文与打字按设置只记字数或全文 ----------

    fn run_jsonl(dir: &std::path::Path) -> String {
        crate::logging::run_logs(&dir.join("logs"))
            .iter()
            .filter_map(|p| std::fs::read_to_string(p).ok())
            .collect()
    }

    fn speak_and_type(logger: Logger) {
        let rec = Arc::new(Mutex::new(Record::default()));
        let runner = RecordingRunner { rec, delay_ms: 0 };
        let mut agent = Agent::new(Box::new(runner), Budget::default(), Some(logger));
        agent.handle_at(AgentEvent::Utterance { id: 1, text: "帮我打开记事本".to_string() }, 0);
        let step = ActionStep::new(
            ActionKind::Type,
            TargetQuery::by_name("输入框"),
            Some("你好世界，这是打字的原文".to_string()),
        );
        agent.handle_at(AgentEvent::ModelStep { id: 1, step }, 10);
        drop(agent);
    }

    #[test]
    fn utterance_and_typed_text_are_length_only_by_default_and_full_with_log_text_2_of_2_each() {
        let voice = "帮我打开记事本";
        let typed = "你好世界，这是打字的原文";
        // 默认（[log] text = false）：语音与打字都只记字数
        let (logger, dir) = buffer_named("t037_private_off");
        assert!(!logger.logs_text());
        speak_and_type(logger);
        let run = run_jsonl(&dir);
        let mut off_ok = 0;
        if run.contains(&format!("chars={}", voice.chars().count()))
            && !run.contains(voice)
        {
            off_ok += 1;
        }
        if run.contains(&format!("\\\"chars\\\":{}", typed.chars().count()))
            && !run.contains(typed)
        {
            off_ok += 1;
        }
        assert_eq!(off_ok, 2, "默认只记字数的两条（语音/打字）：{run}");

        // 开 log.text = true：语音与打字都记全文
        let dir2 = std::env::temp_dir().join(format!(
            "handeye_agent_test_{}_t037_private_on",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir2);
        let logger_on = Logger::start(
            &dir2.join("logs"),
            crate::logging::LogConfig {
                text: true,
                keep_days: 0,
                max_total_mb: 0,
            },
        )
        .expect("logger");
        assert!(logger_on.logs_text());
        speak_and_type(logger_on);
        let run_on = run_jsonl(&dir2);
        let mut on_ok = 0;
        if run_on.contains(voice) {
            on_ok += 1;
        }
        if run_on.contains(typed) {
            on_ok += 1;
        }
        assert_eq!(on_ok, 2, "开 log.text 后记全文的两条（语音/打字）：{run_on}");
    }
}
