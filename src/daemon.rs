//! daemon.rs — T-039 阶段五A：常驻主循环（语音主链）。
//!
//! 学习 SayHand `app.rs` / `open_mic.rs` / `push_to_talk.rs` 的做法自研，不抄代码：
//!   * 界面（小球 / 托盘）常驻，工作线程按设置热重启（`app::Supervisor` + `ThreadWorker::with_loop`）；
//!   * 按住热键才开麦（`listener` 报按下/抬起，`push_to_talk::Ptt` 把关），松手立刻关麦；
//!   * 语音检测按 `voice` 的门限（RMS ≥ `voice::VOICE`）判有没有人说话；
//!   * 松手后 `transcriber` 转写；短语（确认 / 不要 / 停 / 好了）本地秒判，其余送 `Agent`；
//!   * 空闲不占麦，180 秒无操作回待命并记一条 `idle clear`；
//!   * 阶段日志 `hotkey down` / `mic open` / `stt ok` / `step` / `done` 与 T-037 的 run-*.jsonl 字段一致。
//!
//! 本文件分两层：
//!   * 纯逻辑 `Daemon`（不碰 Windows，离线可测）：事件进、指令 `Cmd` 出；
//!   * `#[cfg(windows)] mod win`：把指令落到真窗口（小球）、真麦克风、真听写与真执行器上。

#![allow(dead_code)]

use crate::ball::BallState;
use crate::laps;
use crate::level_meter::{Hint, Meter};
use crate::logging::{Channel, Logger};
use crate::phrases::{self, VoiceCommand};
use std::time::Instant;

/// 180 秒没有任何操作就回待命，记一条 `idle clear`。
pub const IDLE_CLEAR_MS: u64 = 180_000;
/// 设置改了、上一代正忙着时给用户的一句提示。
pub const SETTINGS_NOTICE: &str = "设置已更新，请再说一次";
/// 启动就绪那一行（`handeye daemon` 打印）。
pub const READY_LINE: &str = "UI_READY state=idle";
/// 太短的录音（毫秒）当没说话，不送听写。
pub const MIN_SPEECH_MS: u64 = 200;

/// 主循环大阶段。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Idle,
    Listening,
    Working,
    ConfirmPending,
    Done,
}

impl Phase {
    pub fn name(self) -> &'static str {
        match self {
            Phase::Idle => "idle",
            Phase::Listening => "listening",
            Phase::Working => "working",
            Phase::ConfirmPending => "confirm_pending",
            Phase::Done => "done",
        }
    }
}

/// 纯逻辑层交给接线层去做的事（Win32 / 麦克风 / 听写 / Agent / 小球都在接线层）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cmd {
    /// 打开麦克风开始采集（按住热键时）。
    OpenMic,
    /// 关掉麦克风（松手 / 麦克风出错 / 收尾）。
    CloseMic,
    /// 把一句完整的话交给 Agent（新任务）。
    ToAgent { utterance: String },
    /// 回答一个待确认（高风险动作）。
    Confirm { approved: bool },
    /// 取消当前任务。
    Cancel,
    /// 小球切到某个状态。
    Show(BallState),
    /// 小球状态条上显示一句人话（错误提示 / 设置已更新）。
    Notice(String),
    /// T-041：听写结果上屏到打字窗（窗口开着时才发）。
    ToTypeBox { text: String },
}

/// 小球上点出来的几个动作（接线层把 `overlay::UiAction` 翻成这几个）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiCmd {
    Confirm,
    Cancel,
    Stop,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub hotkey_downs: u32,
    pub hotkey_ups: u32,
    pub mic_opens: u32,
    pub mic_closes: u32,
    pub idle_clears: u32,
    pub utterances: u32,
    pub stops: u32,
    pub confirms: u32,
    pub refuses: u32,
    pub mic_failed: u32,
    pub stt_failed: u32,
    pub silent: u32,
    pub restart_cancels: u32,
    /// T-041：打字窗里上屏的句数 / 回车发出的句数。
    pub typebox_puts: u32,
    pub typebox_lines: u32,
}

/// 语音检测：按 `voice::VOICE` 门限数一数这段录音里有多少 40ms 块算人声。
/// 返回 (人声块数, 总块数)。
pub fn voiced_chunks(samples: &[i16]) -> (usize, usize) {
    let size = crate::voice::CHUNK.max(1);
    let mut total = 0usize;
    let mut voiced = 0usize;
    for c in samples.chunks(size) {
        total += 1;
        if crate::voice::rms(c) >= crate::voice::VOICE {
            voiced += 1;
        }
    }
    (voiced, total)
}

/// 一段录音够不够送听写：时长 ≥ 200ms 且有人声。
pub fn worth_transcribing(samples: &[i16], rate: u32) -> bool {
    let ms = (samples.len() as u64 * 1000) / rate.max(1) as u64;
    if ms < MIN_SPEECH_MS {
        return false;
    }
    let (voiced, _) = voiced_chunks(samples);
    voiced > 0
}

/// 一次任务的打点（毫秒，均来自调用方传入的同一个时钟）。
#[derive(Clone, Copy, Debug, Default)]
struct Lap {
    start: u64,
    wake: Option<u64>,
    listen: Option<u64>,
    first_word: Option<u64>,
    first_action: Option<u64>,
}

/// 把各点时刻夹成六段毫秒数：wake_ms / listen_ms / first_word_ms / first_action_ms / execute_ms / total_ms。
/// 缺的点按上一个已到达的点算（该段记 0）；乱序 / 倒流按 0 段；五段相加等于总长。
pub fn lap_parts(
    start: u64,
    wake: Option<u64>,
    listen: Option<u64>,
    first_word: Option<u64>,
    first_action: Option<u64>,
    end: u64,
) -> [u64; 6] {
    let mut last = start;
    let mut chain = Vec::with_capacity(4);
    for m in [wake, listen, first_word, first_action] {
        let t = m.unwrap_or(last).max(last);
        chain.push(t);
        last = t;
    }
    let end = end.max(last);
    let t = [start, chain[0], chain[1], chain[2], chain[3], end];
    let mut out = [0u64; 6];
    for i in 0..5 {
        out[i] = t[i + 1].saturating_sub(t[i]);
    }
    out[5] = end - start;
    out
}

/// 纯逻辑主循环：所有计时由调用方传入（毫秒），离线可测。
pub struct Daemon {
    log: Option<Logger>,
    phase: Phase,
    held: bool,
    mic_open: bool,
    /// 一次任务在跑（已送 Agent，还没收尾）。
    task: bool,
    /// 有一个待确认的高风险动作。
    confirm: bool,
    /// 距离上一次活动的毫秒数（空闲计时）。
    idle_ms: u64,
    /// 这一轮空闲是否已经记过 `idle clear`。
    idle_logged: bool,
    /// T-041：打字窗是否开着（听写结果上屏而不是送 Agent）。
    type_open: bool,
    /// T-041：音量条 + 丢话检测。
    meter: Meter,
    /// T-041：六段耗时打点（一次说话一句）。
    lap: Option<Lap>,
    lap_kind: &'static str,
    /// 语音原文只按 `[log] text` 记字数或全文（先脱敏）。
    pub stats: Stats,
}

impl Daemon {
    pub fn new(log: Option<Logger>) -> Self {
        Self {
            log,
            phase: Phase::Idle,
            held: false,
            mic_open: false,
            task: false,
            confirm: false,
            idle_ms: 0,
            idle_logged: false,
            type_open: false,
            meter: Meter::new(Instant::now()),
            lap: None,
            lap_kind: "voice",
            stats: Stats::default(),
        }
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }

    pub fn is_mic_open(&self) -> bool {
        self.mic_open
    }

    /// 正在听 / 在转写 / 有任务在跑：设置一变要取消并提示。
    pub fn is_busy(&self) -> bool {
        self.held
            || self.mic_open
            || self.task
            || matches!(self.phase, Phase::Working | Phase::ConfirmPending)
    }

    pub fn is_confirm_pending(&self) -> bool {
        self.confirm
    }

    fn note(&self, ch: Channel, msg: &str) {
        if let Some(l) = &self.log {
            let _ = l.log(ch, msg);
        }
    }

    fn touch(&mut self) {
        self.idle_ms = 0;
        self.idle_logged = false;
    }

    // ---- T-041 打字窗：听写上屏、回车发出 ----

    /// 小球「输入」点了、打字窗要开了。
    pub fn on_typebox_opened(&mut self) -> Vec<Cmd> {
        self.type_open = true;
        self.note(Channel::Operation, "typebox open");
        Vec::new()
    }

    /// 打字窗关了（Esc / 被点走 / 打开失败）：不再把听写往窗里塞。
    pub fn on_typebox_closed(&mut self) -> Vec<Cmd> {
        if self.type_open {
            self.note(Channel::Operation, "typebox closed");
        }
        self.type_open = false;
        Vec::new()
    }

    /// 打字窗里回车提交了一句话：当成一句话送 Agent（T-041「回车发出」）。
    pub fn on_typebox_line(&mut self, text: &str, now_ms: u64) -> Vec<Cmd> {
        self.touch();
        self.type_open = false;
        let t = text.trim();
        if t.is_empty() {
            return vec![Cmd::Show(BallState::Idle)];
        }
        self.stats.typebox_lines += 1;
        self.stats.utterances += 1;
        self.task = true;
        self.confirm = false;
        self.phase = Phase::Working;
        self.begin_lap("typed", now_ms);
        self.lap_listen(now_ms);
        self.note(
            Channel::Operation,
            &format!("typebox line chars={}", t.chars().count()),
        );
        vec![
            Cmd::Show(BallState::Listening),
            Cmd::ToAgent {
                utterance: t.to_string(),
            },
        ]
    }

    pub fn is_typebox_open(&self) -> bool {
        self.type_open
    }

    // ---- T-041 音量条与丢话检测 ----

    /// 喂一块 40ms 的峰值（0..1），音量条与丢话检测都看它。
    pub fn level_feed(&mut self, peak: f32) {
        self.meter.level(peak);
    }

    /// 当前音量条那一行（「音量 ▁▂… ▁▂… dB」）。
    pub fn level_line(&self) -> String {
        self.meter.live(false)
    }

    /// 一直等着却没出字时的提示（静音 / 太小声 / 有声音没字 / 中途断了）；有提示就记一条日志。
    pub fn level_hint(&mut self, now: Instant) -> Option<&'static str> {
        let h = self.meter.hint(now)?;
        self.note(Channel::System, &format!("level hint kind={:?}", h));
        Some(h.words())
    }

    // ---- T-041 六段耗时 ----

    fn begin_lap(&mut self, kind: &'static str, now_ms: u64) {
        self.lap = Some(Lap {
            start: now_ms,
            ..Lap::default()
        });
        self.lap_kind = kind;
    }

    fn lap_wake(&mut self, now_ms: u64) {
        if let Some(l) = &mut self.lap {
            if l.wake.is_none() {
                l.wake = Some(now_ms);
            }
        }
    }

    fn lap_listen(&mut self, now_ms: u64) {
        if let Some(l) = &mut self.lap {
            if l.listen.is_none() {
                l.listen = Some(now_ms);
            }
            if l.first_word.is_none() {
                l.first_word = Some(now_ms);
            }
        }
    }

    fn lap_first_action(&mut self, now_ms: u64) {
        if let Some(l) = &mut self.lap {
            if l.first_action.is_none() {
                l.first_action = Some(now_ms);
            }
        }
    }

    /// 到终点：六段耗时写一行 `laps task=…`（一次任务恰好 1 条）。
    fn lap_finish(&mut self, now_ms: u64) {
        let Some(l) = self.lap.take() else {
            return;
        };
        let parts = lap_parts(
            l.start,
            l.wake,
            l.listen,
            l.first_word,
            l.first_action,
            now_ms,
        );
        if let Some(lg) = &self.log {
            let _ = laps::write_log(lg, self.lap_kind, parts);
        }
    }

    /// 热键按下 / 抬起。按下立刻切「在听」并要求开麦（≤100ms 内球就变）。
    pub fn on_hotkey(&mut self, down: bool, _now_ms: u64) -> Vec<Cmd> {
        self.touch();
        if down {
            if self.held {
                return Vec::new();
            }
            self.held = true;
            self.stats.hotkey_downs += 1;
            self.note(Channel::Operation, "hotkey down");
            self.phase = Phase::Listening;
            if self.lap.is_none() {
                self.begin_lap("voice", _now_ms);
            }
            return vec![Cmd::Show(BallState::Listening), Cmd::OpenMic];
        }
        if !self.held {
            return Vec::new();
        }
        self.held = false;
        self.stats.hotkey_ups += 1;
        if self.mic_open {
            self.mic_open = false;
            self.stats.mic_closes += 1;
            self.note(Channel::Operation, "mic close");
            // 已经录到声音、在等听写：算「忙着」，设置变了要取消并提示
            self.phase = Phase::Working;
            return vec![Cmd::CloseMic];
        }
        Vec::new()
    }

    /// 麦克风真的打开了才记 `mic open`。
    pub fn on_mic_opened(&mut self, _now_ms: u64) -> Vec<Cmd> {
        if !self.held {
            // 松手比打开还快：立刻关掉，不留一个开着的麦
            return vec![Cmd::CloseMic];
        }
        if !self.mic_open {
            self.mic_open = true;
            self.stats.mic_opens += 1;
            self.note(Channel::Operation, "mic open");
            self.lap_wake(_now_ms);
        }
        Vec::new()
    }

    /// 麦克风打不开（没设备 / 被占用 / 权限）：给人话，回到待命，不崩不静默。
    pub fn on_mic_failed(&mut self, detail: &str, _now_ms: u64) -> Vec<Cmd> {
        self.stats.mic_failed += 1;
        self.held = false;
        self.mic_open = false;
        self.phase = Phase::Idle;
        let said = match &self.log {
            Some(l) => crate::trouble::explain_logged(detail, l),
            None => crate::trouble::explain(detail),
        };
        vec![
            Cmd::Show(BallState::Idle),
            Cmd::Notice(format!("{} {}", said.words, said.button)),
        ]
    }

    /// 松手了但没录到够长的人声（太短 / 静音）：不送听写，按丢话检测给人话（T-041）。
    pub fn on_released_empty(&mut self, _now_ms: u64) -> Vec<Cmd> {
        self.stats.silent += 1;
        let hint = if self.meter.silent() {
            Hint::Silent
        } else if !self.meter.voice() {
            Hint::Quiet
        } else {
            Hint::Unheard
        };
        self.note(
            Channel::Operation,
            &format!("voice silent hint={:?}", hint),
        );
        if self.phase == Phase::Listening || self.phase == Phase::Working {
            self.phase = Phase::Idle;
        }
        self.lap = None;
        vec![Cmd::Show(BallState::Idle), Cmd::Notice(hint.words().to_string())]
    }

    /// 听写回来的文字：短语本地秒判，其余送 Agent。
    pub fn on_transcribed(&mut self, text: &str, _now_ms: u64) -> Vec<Cmd> {
        self.touch();
        let t = text.trim();
        if t.is_empty() {
            self.note(Channel::Operation, "stt empty");
            self.phase = Phase::Idle;
            return vec![Cmd::Show(BallState::Idle)];
        }
        self.meter.heard(t, Instant::now());
        // T-041：打字窗开着 → 听写结果上屏到窗里，不送 Agent（等回车发出）
        if self.type_open {
            self.stats.typebox_puts += 1;
            self.phase = Phase::Idle;
            self.task = false;
            self.lap = None;
            self.note(
                Channel::Operation,
                &format!("typebox put chars={}", t.chars().count()),
            );
            return vec![Cmd::ToTypeBox {
                text: t.to_string(),
            }];
        }
        match phrases::classify(t) {
            VoiceCommand::Stop | VoiceCommand::Correct => {
                if matches!(phrases::classify(t), VoiceCommand::Stop) {
                    self.stats.stops += 1;
                    self.note(Channel::Operation, "voice stop");
                } else {
                    self.note(Channel::Operation, "voice correct");
                }
                self.task = false;
                self.confirm = false;
                self.phase = Phase::Idle;
                self.lap = None;
                vec![Cmd::Cancel, Cmd::Show(BallState::Idle)]
            }
            VoiceCommand::Refuse => {
                self.stats.refuses += 1;
                self.note(Channel::Operation, "voice refuse");
                let pending = self.confirm;
                self.confirm = false;
                self.lap = None;
                if pending {
                    self.task = false;
                    self.phase = Phase::Idle;
                    vec![
                        Cmd::Confirm { approved: false },
                        Cmd::Show(BallState::Idle),
                    ]
                } else {
                    self.task = false;
                    self.phase = Phase::Idle;
                    vec![Cmd::Cancel, Cmd::Show(BallState::Idle)]
                }
            }
            VoiceCommand::Confirm => {
                self.stats.confirms += 1;
                self.note(Channel::Operation, "voice confirm");
                if self.confirm {
                    self.confirm = false;
                    self.phase = Phase::Working;
                    vec![Cmd::Confirm { approved: true }]
                } else {
                    vec![Cmd::Notice("现在没有等你确认的事".to_string())]
                }
            }
            VoiceCommand::Finished => {
                self.task = false;
                self.confirm = false;
                self.phase = Phase::Idle;
                self.lap = None;
                self.note(Channel::Operation, "voice finished");
                vec![Cmd::Cancel, Cmd::Show(BallState::Idle)]
            }
            VoiceCommand::None => {
                self.stats.utterances += 1;
                self.task = true;
                self.confirm = false;
                self.phase = Phase::Working;
                self.lap_listen(_now_ms);
                vec![
                    Cmd::Show(BallState::Listening),
                    Cmd::ToAgent {
                        utterance: t.to_string(),
                    },
                ]
            }
        }
    }

    /// 听写没成：人话提示，回到待命。
    pub fn on_stt_failed(&mut self, detail: &str, _now_ms: u64) -> Vec<Cmd> {
        self.stats.stt_failed += 1;
        self.phase = Phase::Idle;
        let said = match &self.log {
            Some(l) => crate::trouble::explain_logged(detail, l),
            None => crate::trouble::explain(detail),
        };
        vec![
            Cmd::Show(BallState::Idle),
            Cmd::Notice(format!("{} {}", said.words, said.button)),
        ]
    }

    /// Agent 的状态变了：把球的状态和日志跟上去（`done` 在这里记一条）。
    pub fn on_agent_state(&mut self, st: crate::agent::State, _now_ms: u64) -> Vec<Cmd> {
        use crate::agent::State;
        match st {
            State::Planning | State::Executing => {
                if self.phase == Phase::ConfirmPending {
                    return Vec::new();
                }
                self.phase = Phase::Working;
                if st == State::Executing {
                    self.lap_first_action(_now_ms);
                }
                vec![Cmd::Show(BallState::Executing)]
            }
            State::ConfirmPending => {
                self.phase = Phase::ConfirmPending;
                self.confirm = true;
                vec![Cmd::Show(BallState::ConfirmPending)]
            }
            State::Done => {
                self.phase = Phase::Done;
                self.task = false;
                self.confirm = false;
                self.touch();
                self.note(Channel::Operation, "done");
                self.lap_finish(_now_ms);
                vec![Cmd::Show(BallState::Done)]
            }
            State::Idle => {
                if self.task {
                    self.lap = None;
                }
                self.task = false;
                self.confirm = false;
                if self.phase == Phase::Listening {
                    return Vec::new();
                }
                self.phase = Phase::Idle;
                vec![Cmd::Show(BallState::Idle)]
            }
            State::Paused => vec![Cmd::Show(BallState::Idle)],
            State::BudgetExceeded => {
                self.task = false;
                self.confirm = false;
                self.phase = Phase::Idle;
                self.note(Channel::Operation, "budget stop");
                vec![Cmd::Show(BallState::Idle)]
            }
        }
    }

    /// 小球上点出来的按钮。
    pub fn on_ui(&mut self, ui: UiCmd, _now_ms: u64) -> Vec<Cmd> {
        self.touch();
        match ui {
            UiCmd::Confirm => {
                if self.confirm {
                    self.confirm = false;
                    self.stats.confirms += 1;
                    self.note(Channel::Operation, "ui confirm");
                    self.phase = Phase::Working;
                    vec![Cmd::Confirm { approved: true }]
                } else {
                    Vec::new()
                }
            }
            UiCmd::Cancel | UiCmd::Stop => {
                self.task = false;
                self.confirm = false;
                self.phase = Phase::Idle;
                self.lap = None;
                self.note(Channel::Operation, "ui cancel");
                vec![Cmd::Cancel, Cmd::Show(BallState::Idle)]
            }
        }
    }

    /// 定时器：每过 `dt_ms` 调一次；空闲满 180 秒回待命并记一条 `idle clear`。
    pub fn on_tick(&mut self, dt_ms: u64) -> Vec<Cmd> {
        if self.is_busy() {
            self.idle_ms = 0;
            return Vec::new();
        }
        self.idle_ms = self.idle_ms.saturating_add(dt_ms);
        if !self.idle_logged && self.idle_ms >= IDLE_CLEAR_MS {
            self.idle_logged = true;
            self.stats.idle_clears += 1;
            self.phase = Phase::Idle;
            self.note(
                Channel::System,
                &format!(
                    "idle clear inactive_ms={} limit_ms={}",
                    self.idle_ms, IDLE_CLEAR_MS
                ),
            );
            return vec![Cmd::Show(BallState::Idle)];
        }
        Vec::new()
    }

    /// 设置改了、上一代被换掉（新的一代启动时调用）。
    /// 上一代正忙着（在听 / 在转写 / 有任务在跑）就取消那一次并提示「设置已更新，请再说一次」。
    pub fn on_settings_restart(&mut self, was_busy: bool, _now_ms: u64) -> Vec<Cmd> {
        self.touch();
        self.held = false;
        self.mic_open = false;
        self.task = false;
        self.confirm = false;
        self.phase = Phase::Idle;
        self.lap = None;
        if was_busy {
            self.stats.restart_cancels += 1;
            self.note(
                Channel::Operation,
                &format!("settings restart cancel=1 notice={}", SETTINGS_NOTICE),
            );
            vec![
                Cmd::Cancel,
                Cmd::Show(BallState::Idle),
                Cmd::Notice(SETTINGS_NOTICE.to_string()),
            ]
        } else {
            self.note(Channel::Operation, "settings restart cancel=0");
            Vec::new()
        }
    }

    /// 热键监听起不来（没有权限装钩子 / 快捷键写错）：给人话，不静默。
    pub fn on_hotkey_failed(&mut self, detail: &str, _now_ms: u64) -> Vec<Cmd> {
        self.phase = Phase::Idle;
        let said = match &self.log {
            Some(l) => crate::trouble::explain_logged(detail, l),
            None => crate::trouble::explain(detail),
        };
        vec![
            Cmd::Show(BallState::Idle),
            Cmd::Notice(format!("{} {}", said.words, said.button)),
        ]
    }
}

// ============================================================================
// Windows 接线层：热键 → 开麦 → 听写 → 短语/Agent → 小球 → 执行
// ============================================================================

#[cfg(windows)]
pub mod win {
    use super::*;
    use crate::agent::{Agent, AgentEvent, Budget, State, StepOutcome, StepRunner};
    use crate::app::WorkerRun;
    use crate::overlay::{UiAction, UiShared};
    use crate::wire::ActionStep;
    use std::collections::VecDeque;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{channel, Receiver, Sender, TryRecvError};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    /// 界面线程收到的点击动作先放这里（跨代复用），工作线程每圈取走。
    pub struct Inbox<T> {
        q: Mutex<VecDeque<T>>,
    }

    impl<T> Inbox<T> {
        pub fn new() -> Self {
            Self {
                q: Mutex::new(VecDeque::new()),
            }
        }
        pub fn push(&self, item: T) {
            self.q.lock().unwrap().push_back(item);
        }
        pub fn drain(&self, out: &mut Vec<T>) {
            let mut q = self.q.lock().unwrap();
            out.extend(q.drain(..));
        }
    }

    impl<T> Default for Inbox<T> {
        fn default() -> Self {
            Self::new()
        }
    }

    /// 界面 / 打字窗 → 工作线程的消息（T-041：多出打字窗回车提交与关闭）。
    pub enum Wake {
        Ui(UiAction),
        /// 打字窗里回车提交的一句话。
        Typed(String),
        /// 打字窗关了（Esc / 取消 / 打开失败）。
        TypeClosed,
    }

    /// 走真执行器，顺手把每一步写到小球上。
    struct BallRunner {
        inner: crate::LiveRunner,
        ui: Arc<UiShared>,
    }

    impl StepRunner for BallRunner {
        fn execute(&mut self, step: &ActionStep) -> StepOutcome {
            let label = step.one_line();
            self.ui.update(|m| m.on_step(&label));
            let out = self.inner.execute(step);
            // T-040：路由 refused 时把一句人话同时给球（状态条）
            if let StepOutcome::NotExecuted(code) = &out {
                if let Some(rest) = code.strip_prefix("refused|") {
                    let words = rest
                        .splitn(2, '|')
                        .nth(1)
                        .unwrap_or(crate::route::REFUSED_WORDS)
                        .to_string();
                    self.ui.update(|m| m.on_notice(&words));
                }
            }
            out
        }
        fn cancel(&mut self) {
            self.inner.cancel();
        }
    }

    /// 一句新话：取当前画面 + 主提示词，流式请求模型，把每一步送进 Agent。
    /// T-042：复杂指令先想一句（另问一次模型，不带图，只收一句；失败就当作没想）。
    fn ask_plan(s: &crate::settings::Settings, key: &str) -> Option<String> {
        let api = crate::chain::api_for(&s.service_api, &s.base);
        let mut q = crate::proto::Question::new(
            &s.model,
            "先用一句话说明你打算怎么做（只回一句，不要写动作步骤）",
            "",
        );
        q.system = "你是桌面操作助手。先用一句话说明你打算怎么做，只回一句话，不要写任何动作 JSON。".to_string();
        q.with_tools = false;
        let body = q.body(api, &crate::proto::Manner::new(api));
        let mut reader = crate::proto::Reader::new(api);
        let mut text = String::new();
        let mut t = crate::wire::ProtoCurl {
            endpoint: crate::proto::endpoint(&s.base, api),
            api,
            api_key: key.to_string(),
            timeout_secs: 20,
        };
        let res = t.stream(&body, &mut |chunk| {
            for ev in reader.feed(chunk.as_bytes()) {
                if let crate::proto::Ev::Text(x) = ev {
                    text.push_str(&x);
                }
            }
        });
        if res.is_err() {
            return None;
        }
        for ev in reader.finish() {
            if let crate::proto::Ev::Text(x) = ev {
                text.push_str(&x);
            }
        }
        let hint = crate::forethought::clip(&text);
        if hint.is_empty() {
            None
        } else {
            Some(hint)
        }
    }

    /// T-042：一句新话 → 预算闸门 → 记忆偏好 → 先想一步 → 三家协议按设置选 → 流式解码（对象闭合才出步）
    /// → 400 点名可选参数就去掉重发一次 → 台账每次任务 1 条。
    fn ask_model(
        root: PathBuf,
        s: crate::settings::Settings,
        utterance: String,
        id: u64,
        tx: Sender<AgentEvent>,
    ) {
        std::thread::Builder::new()
            .name(format!("handeye-model-{}", id))
            .spawn(move || {
                let log = Logger::init(&root).ok();
                let note = |m: String| {
                    if let Some(l) = &log {
                        let _ = l.log(Channel::Ai, &m);
                    }
                };
                // 1) 预算闸门：超预算拒发，把原因告诉用户（T-042）
                let data = root.join("data");
                let ledger = crate::ledger::Ledger::open(
                    &data.join("costs.jsonl"),
                    s.spend_limit_usd,
                );
                if let Err(msg) = crate::chain::budget_ok(&ledger) {
                    note(format!("budget denied {}", msg));
                    let _ = tx.send(AgentEvent::ModelError {
                        id,
                        message: msg,
                    });
                    return;
                }
                // 2) Key（环境变量，运行期读；不写日志）
                let key = match std::env::var(&s.api_key_env)
                    .ok()
                    .map(|v| v.trim().to_string())
                    .filter(|v| !v.is_empty())
                {
                    Some(k) => k,
                    None => {
                        let msg = format!("未配置模型 Key（环境变量 {}）", s.api_key_env);
                        note(format!("model key missing env={}", s.api_key_env));
                        let _ = tx.send(AgentEvent::ModelError { id, message: msg });
                        return;
                    }
                };
                // 3) 记忆偏好（只从用户原话学；2000 字裁剪在 Memory 里）
                let mem = crate::memory::Memory::at(&data, None);
                let prefs = mem.preferences();
                // 4) 当前画面：窗口摘要 + 截图
                let mut senser =
                    crate::snapshot::Senser::new(crate::snapshot::SenseConfig::default());
                let snap = senser.collect();
                let summary = snap.summary();
                let image = snap.frame.as_ref().map(|f| {
                    crate::png::base64(&crate::png::encode_bgra(f.width, f.height, &f.bgra))
                });
                // 5) 提示词（分场景读盘）+ 先想一步
                let loaded = crate::prompts::load(&root);
                let prompts = loaded.prompts;
                let plan = if crate::forethought::need_plan(&utterance) {
                    ask_plan(&s, &key)
                } else {
                    None
                };
                if let Some(p) = &plan {
                    note(format!("plan chars={}", p.chars().count()));
                }
                let mut ask = crate::chain::prepare(
                    &s.base,
                    &s.model,
                    &s.service_api,
                    &prompts,
                    &prefs,
                    plan.as_deref(),
                    &utterance,
                    &summary,
                    image.as_deref(),
                );
                // 6) 发请求：超时重试 3 次（已出步不重发）；400 点名可选参数去掉重发一次；
                //    流式对象闭合才出步，半截不误执行。
                let sent_steps = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let sent_c = sent_steps.clone();
                let mut body_chars = 0usize;
                let mut answer_chars = 0usize;
                let res = crate::chain::stream_with_retry(
                    3,
                    &mut |m| note(m.to_string()),
                    &mut || sent_steps.load(std::sync::atomic::Ordering::Relaxed),
                    || -> Result<(), String> {
                        let mut attempt = 0u32;
                        loop {
                            let body = ask.body();
                            body_chars = body.chars().count();
                            let mut feed = crate::chain::Feed::new(ask.api);
                            let mut t = crate::wire::ProtoCurl {
                                endpoint: ask.endpoint.clone(),
                                api: ask.api,
                                api_key: key.clone(),
                                timeout_secs: 60,
                            };
                            let run = t.stream(&body, &mut |chunk| {
                                for step in feed.chunk(chunk.as_bytes()) {
                                    sent_c.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                    let _ = tx.send(AgentEvent::ModelStep { id, step });
                                }
                            });
                            for step in feed.finish() {
                                sent_c.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                let _ = tx.send(AgentEvent::ModelStep { id, step });
                            }
                            let err = feed.error();
                            answer_chars = feed.text().chars().count();
                            if let Some(e) = &err {
                                if attempt == 0
                                    && sent_c.load(std::sync::atomic::Ordering::Relaxed) == 0
                                {
                                    if let Some(dropped) = ask.retry_without(e) {
                                        note(format!(
                                            "ask api={} status=400 dropped={} action=retry-without",
                                            ask.api.key(),
                                            dropped.join(",")
                                        ));
                                        attempt += 1;
                                        continue;
                                    }
                                }
                                let safe = crate::proto::redact(e, Some(&key));
                                note(format!("model error api={} error={}", ask.api.key(), safe));
                                let _ = tx.send(AgentEvent::ModelError {
                                    id,
                                    message: e.clone(),
                                });
                                return Ok(());
                            }
                            match run {
                                Ok(()) => {
                                    note(format!(
                                        "model done api={} text_chars={}",
                                        ask.api.key(),
                                        answer_chars
                                    ));
                                    let _ = tx.send(AgentEvent::ModelDone { id });
                                    return Ok(());
                                }
                                Err(e) => {
                                    let safe = crate::proto::redact(&e, Some(&key));
                                    // 超时且还没出步：交给外层重试，这一轮不先报 ModelError
                                    if crate::chain::is_timeout(&safe)
                                        && sent_c.load(std::sync::atomic::Ordering::Relaxed) == 0
                                    {
                                        return Err(safe);
                                    }
                                    note(format!("model transport error {}", safe));
                                    let _ = tx.send(AgentEvent::ModelError {
                                        id,
                                        message: safe.clone(),
                                    });
                                    return Err(safe);
                                }
                            }
                        }
                    },
                );
                if let Err(e) = res {
                    // 外层放弃（超时重试耗尽 / 已出步后超时）：只补一次人话错误
                    if crate::chain::is_timeout(&e) {
                        let safe = crate::proto::redact(&e, Some(&key));
                        note(format!("model transport error {}", safe));
                        let _ = tx.send(AgentEvent::ModelError {
                            id,
                            message: safe,
                        });
                    }
                }
                // 7) 台账：每次任务 1 条（按字数估 token）；超预算拒记并在日志写明
                match crate::chain::record_task(&ledger, &s.model, "model", body_chars, answer_chars) {
                    Ok(usd) => note(format!("ledger record purpose=model usd={:.6}", usd)),
                    Err(msg) => note(format!("ledger refused {}", msg)),
                }
            })
            .ok();
    }

    /// 松手后在后台转写（不阻塞热键与界面）。
    fn transcribe_async(
        cfg: crate::transcriber::SttConfig,
        wav: Vec<u8>,
        log: Option<Logger>,
    ) -> Receiver<Result<String, String>> {
        let (tx, rx) = channel::<Result<String, String>>();
        std::thread::Builder::new()
            .name("handeye-stt".into())
            .spawn(move || {
                let mut t = crate::transcriber::Transcriber::new(
                    cfg,
                    Box::new(crate::transcriber::CurlSttTransport { timeout_secs: 30 }),
                    log,
                );
                let _ = tx.send(t.transcribe(&wav));
            })
            .ok();
        rx
    }

    struct Worker {
        root: PathBuf,
        ui: Arc<UiShared>,
        inbox: Arc<Inbox<Wake>>,
        log: Option<Logger>,
        s: crate::settings::Settings,
        core: Daemon,
        cap: Option<crate::mic::Capture>,
        pcm: Vec<i16>,
        ptt: crate::push_to_talk::Ptt,
        stt_cfg: crate::transcriber::SttConfig,
        stt_rx: Option<Receiver<Result<String, String>>>,
        ag_tx: Sender<AgentEvent>,
        utt_id: u64,
        stop: Arc<AtomicBool>,
        busy: Arc<AtomicBool>,
        t0: Instant,
    }

    impl Worker {
        fn now_ms(&self) -> u64 {
            self.t0.elapsed().as_millis() as u64
        }

        fn note(&self, ch: Channel, msg: &str) {
            if let Some(l) = &self.log {
                let _ = l.log(ch, msg);
            }
        }

        fn show(&self, st: BallState) {
            self.ui.update(|m| match st {
                BallState::Idle => m.on_cancel(),
                BallState::Listening => {
                    if m.state() != BallState::Listening {
                        m.on_utterance("");
                    }
                }
                BallState::Executing => m.on_step(""),
                BallState::ConfirmPending => m.on_confirm("确认"),
                BallState::Done => m.on_done(Instant::now()),
            });
        }

        fn apply(&mut self, cmds: Vec<Cmd>) {
            for c in cmds {
                self.one(c);
            }
        }

        fn one(&mut self, c: Cmd) {
            match c {
                Cmd::Show(st) => self.show(st),
                Cmd::Notice(t) => self.ui.update(|m| m.on_notice(&t)),
                Cmd::OpenMic => match crate::mic::Capture::open() {
                    Ok(cap) => {
                        self.cap = Some(cap);
                        self.pcm.clear();
                        let cmds = self.core.on_mic_opened(self.now_ms());
                        self.apply(cmds);
                    }
                    Err(e) => {
                        self.cap = None;
                        self.pcm.clear();
                        let cmds = self
                            .core
                            .on_mic_failed(&format!("麦克风 {}", e), self.now_ms());
                        self.apply(cmds);
                    }
                },
                Cmd::CloseMic => {
                    if let Some(mut cap) = self.cap.take() {
                        // 松手前还在队列里的块也算这一句的
                        cap.poll(&mut self.pcm);
                    }
                }
                Cmd::ToAgent { utterance } => {
                    self.ui.update(|m| m.on_utterance(&utterance));
                    self.utt_id += 1;
                    let id = self.utt_id;
                    let _ = self.ag_tx.send(AgentEvent::Utterance {
                        id,
                        text: utterance.clone(),
                    });
                    ask_model(
                        self.root.clone(),
                        self.s.clone(),
                        utterance,
                        id,
                        self.ag_tx.clone(),
                    );
                }
                Cmd::ToTypeBox { text } => {
                    // T-041：听写结果上屏到打字窗
                    let ok = crate::type_box::put_text(&text);
                    self.note(
                        Channel::Operation,
                        &format!("typebox put ok={} chars={}", ok, text.chars().count()),
                    );
                }
                Cmd::Confirm { approved } => {
                    let id = self.utt_id;
                    let _ = self.ag_tx.send(AgentEvent::Confirm { id, approved });
                }
                Cmd::Cancel => {
                    // 取消词让 Agent 立刻停手（旧编号的步骤全部作废）
                    self.utt_id += 1;
                    let id = self.utt_id;
                    let _ = self.ag_tx.send(AgentEvent::Utterance {
                        id,
                        text: "取消".to_string(),
                    });
                }
            }
        }

        /// 松手之后：看录音够不够、有人声就送听写。
        fn finish_speech(&mut self) {
            let samples = std::mem::take(&mut self.pcm);
            let now = self.now_ms();
            if !worth_transcribing(&samples, crate::mic::CAPTURE_RATE) {
                let cmds = self.core.on_released_empty(now);
                self.apply(cmds);
                return;
            }
            let (voiced, total) = voiced_chunks(&samples);
            let ms = (samples.len() as u64 * 1000) / crate::mic::CAPTURE_RATE as u64;
            self.note(
                Channel::Operation,
                &format!("voice gate voiced={} total={} ms={}", voiced, total, ms),
            );
            self.note(
                Channel::Operation,
                &format!("level {}", self.core.level_line()),
            );
            let wav = crate::transcriber::encode_wav(crate::mic::CAPTURE_RATE, &samples);
            self.stt_rx = Some(transcribe_async(
                self.stt_cfg.clone(),
                wav,
                Logger::init(&self.root).ok(),
            ));
        }
    }

    /// 一代工作线程：读设置 → 起热键 / Agent / 主循环；`stop` 置位就收尾退出。
    pub fn run_worker(
        root: PathBuf,
        ui: Arc<UiShared>,
        inbox: Arc<Inbox<Wake>>,
        run: WorkerRun,
    ) {
        let log = Logger::init(&root).ok();
        let s = crate::settings::load_settings(&root);
        // T-042：代理设置（系统 / 直连 / 固定代理）一读设置就生效
        if let Ok(m) = crate::proxy::parse(&s.proxy) {
            crate::proxy::set_mode(m);
        }
        let mut core = Daemon::new(Logger::init(&root).ok());

        // 计时原点：之前已经发生过的事（上一代在忙）用 0 传给纯逻辑层即可
        if run.prev_busy {
            let cmds = core.on_settings_restart(true, 0);
            apply_startup(&cmds, &ui);
        }

        // 热键监听（listener）：按住说话
        let mut hot: Option<crate::listener::HotkeyListener> = None;
        match crate::listener::HotkeySpec::parse(&s.hotkey) {
            Ok(spec) => match crate::listener::HotkeyListener::start(spec) {
                Ok(h) => hot = Some(h),
                Err(e) => {
                    let cmds = core.on_hotkey_failed(
                        &format!("权限不足 热键监听装不上 {}", e),
                        0,
                    );
                    apply_startup(&cmds, &ui);
                }
            },
            Err(e) => {
                let cmds = core.on_hotkey_failed(&format!("格式不对 {}", e), 0);
                apply_startup(&cmds, &ui);
            }
        }

        // 组合键说话（chord）：设置里 voice_combo 非 off 才起钩子
        let mut combo: Option<combo_hook::ComboHook> = None;
        match crate::chord::combo_mask(&s.voice_combo) {
            Some(m) if m != 0 => match combo_hook::ComboHook::start(m) {
                Ok(c) => combo = Some(c),
                Err(e) => {
                    let cmds = core.on_hotkey_failed(
                        &format!("权限不足 组合键钩子装不上 {}", e),
                        0,
                    );
                    apply_startup(&cmds, &ui);
                }
            },
            Some(_) => {}
            None => {
                let cmds = core.on_hotkey_failed(
                    &format!("格式不对 组合键 {}", s.voice_combo),
                    0,
                );
                apply_startup(&cmds, &ui);
            }
        }

        // Agent（每个设置代一份）+ 小球回写
        let lease = Arc::new(crate::pointer_lease::Lease::new());
        let (tx_in, rx_in) = channel();
        let in_keep = tx_in;
        let runner = BallRunner {
            inner: crate::LiveRunner {
                exec: crate::executor::Executor::new(
                    crate::executor::ExecConfig::default(),
                    Box::new(crate::executor::WinDevice),
                    lease,
                    Box::new(crate::executor::ComInvoker),
                ),
                senser: crate::snapshot::Senser::new(crate::snapshot::SenseConfig::default()),
                live: crate::executor::LiveSource::new(crate::snapshot::SenseConfig::default()),
                feed: crate::input_hook::ChannelFeed::new(rx_in),
                prior: None,
                dry_run: false,
                log: Logger::init(&root).ok(),
            },
            ui: ui.clone(),
        };
        let mut ag = Agent::new(
            Box::new(runner),
            Budget {
                max_steps: s.max_steps,
                max_ms: s.max_ms,
            },
            Logger::init(&root).ok(),
        );
        // 空闲清场统一由主循环计时（180 秒一条 idle clear）；Agent 内置清场在 daemon 里关掉，避免同一段空闲记两条
        let mut steady = s.steady;
        steady.idle_clear_ms = u64::MAX / 4;
        ag.set_steady(steady);
        let (state_tx, state_rx) = channel::<State>();
        ag.watch = Some(Box::new(move |st| {
            let _ = state_tx.send(st);
        }));
        let (ag_tx, ag_rx) = channel::<AgentEvent>();
        let agent_join = std::thread::Builder::new()
            .name("handeye-agent".into())
            .spawn(move || {
                ag.run(&ag_rx);
            })
            .ok();

        let ptt_mode = if s.listen == "always" {
            crate::push_to_talk::ListenMode::Continuous
        } else {
            crate::push_to_talk::ListenMode::HoldToTalk
        };
        let stt_cfg = crate::transcriber::SttConfig {
            base: s.stt_base.clone(),
            model: s.stt_model.clone(),
            api_key_env: s.stt_api_key_env.clone(),
            timeout_secs: 30,
        };
        let mut w = Worker {
            root,
            ui: ui.clone(),
            inbox: inbox.clone(),
            log,
            s,
            core,
            cap: None,
            pcm: Vec::new(),
            ptt: crate::push_to_talk::Ptt::new(ptt_mode),
            stt_cfg,
            stt_rx: None,
            ag_tx: ag_tx.clone(),
            utt_id: 0,
            stop: run.stop.clone(),
            busy: run.busy.clone(),
            t0: Instant::now(),
        };
        w.busy.store(w.core.is_busy(), Ordering::Relaxed);

        let mut last_tick = Instant::now();
        let mut acts: Vec<Wake> = Vec::new();
        while !w.stop.load(Ordering::Relaxed) {
            // 1) 热键：按下开麦 / 抬起关麦
            if let Some(h) = hot.as_ref() {
                while let Some(ev) = h.try_next() {
                    let down = ev == crate::listener::PttEvent::Down;
                    if down && w.ui.paused.load(Ordering::SeqCst) {
                        continue;
                    }
                    let now = w.now_ms();
                    w.ptt.on_hotkey(down);
                    let cmds2 = w.core.on_hotkey(down, now);
                    let released_with_mic = !down && cmds2.iter().any(|c| matches!(c, Cmd::CloseMic));
                    w.apply(cmds2);
                    if released_with_mic {
                        w.finish_speech();
                    }
                }
            }

            if let Some(ch) = combo.as_ref() {
                while let Some(down) = ch.try_next() {
                    if down && w.ui.paused.load(Ordering::SeqCst) {
                        continue;
                    }
                    let now = w.now_ms();
                    w.ptt.on_hotkey(down);
                    let cmds2 = w.core.on_hotkey(down, now);
                    let released_with_mic =
                        !down && cmds2.iter().any(|c| matches!(c, Cmd::CloseMic));
                    w.apply(cmds2);
                    if released_with_mic {
                        w.finish_speech();
                    }
                }
            }

            // 2) 采集音频块（只在开麦时）；每 40ms 一块喂音量条
            if w.core.is_mic_open() {
                if let Some(cap) = w.cap.as_mut() {
                    let before = w.pcm.len();
                    cap.poll(&mut w.pcm);
                    if w.pcm.len() > before {
                        for chunk in w.pcm[before..].chunks(crate::voice::CHUNK) {
                            w.core.level_feed(crate::voice::rms(chunk));
                        }
                    }
                }
                let now_i = Instant::now();
                if let Some(words) = w.core.level_hint(now_i) {
                    w.apply(vec![Cmd::Notice(words.to_string())]);
                }
            }

            // 3) 小球 / 托盘上的动作 + 打字窗回车提交 / 关闭
            acts.clear();
            inbox.drain(&mut acts);
            for a in acts.drain(..) {
                let now = w.now_ms();
                match a {
                    Wake::Ui(UiAction::Confirm) => {
                        let c = w.core.on_ui(UiCmd::Confirm, now);
                        w.apply(c);
                    }
                    Wake::Ui(UiAction::Cancel) => {
                        let c = w.core.on_ui(UiCmd::Cancel, now);
                        w.apply(c);
                    }
                    Wake::Ui(UiAction::Stop) => {
                        let c = w.core.on_ui(UiCmd::Stop, now);
                        w.apply(c);
                    }
                    Wake::Ui(UiAction::TypeInput) => {
                        // T-041：点小球「输入」→ 打字窗（没开才开）
                        if !crate::type_box::is_open() {
                            let c = w.core.on_typebox_opened();
                            w.apply(c);
                            let inbox2 = w.inbox.clone();
                            let root2 = w.root.clone();
                            std::thread::Builder::new()
                                .name("handeye-typebox".into())
                                .spawn(move || open_type_box(inbox2, root2))
                                .ok();
                        }
                    }
                    Wake::Ui(UiAction::Pause) => {
                        let now_paused = !w.ui.paused.load(Ordering::SeqCst);
                        w.ui.paused.store(now_paused, Ordering::SeqCst);
                        w.note(
                            Channel::System,
                            &format!("paused {} source=ui", now_paused),
                        );
                    }
                    Wake::Ui(other) => {
                        w.note(Channel::System, &format!("ui action {:?}", other));
                    }
                    Wake::Typed(text) => {
                        let c = w.core.on_typebox_line(&text, now);
                        w.apply(c);
                    }
                    Wake::TypeClosed => {
                        let c = w.core.on_typebox_closed();
                        w.apply(c);
                    }
                }
            }

            // 4) 听写结果
            if let Some(rx) = w.stt_rx.take() {
                match rx.try_recv() {
                    Ok(Ok(text)) => {
                        w.ptt.on_transcript(&text);
                        let now = w.now_ms();
                        let cmds2 = w.core.on_transcribed(&text, now);
                        w.apply(cmds2);
                        w.ptt.close_utterance();
                    }
                    Ok(Err(e)) => {
                        let now = w.now_ms();
                        let cmds2 = w.core.on_stt_failed(&e, now);
                        w.apply(cmds2);
                    }
                    Err(TryRecvError::Empty) => {
                        w.stt_rx = Some(rx);
                    }
                    Err(TryRecvError::Disconnected) => {
                        let now = w.now_ms();
                        let cmds2 = w.core.on_stt_failed("听写线程提前退出", now);
                        w.apply(cmds2);
                    }
                }
            }

            // 5) Agent 状态变化 → 小球 / 日志（含 done）
            while let Ok(st) = state_rx.try_recv() {
                let now = w.now_ms();
                let cmds2 = w.core.on_agent_state(st, now);
                w.apply(cmds2);
            }

            // 6) 空闲计时（180 秒回待命）
            let now_i = Instant::now();
            let dt = now_i.duration_since(last_tick).as_millis() as u64;
            if dt >= 50 {
                last_tick = now_i;
                let cmds2 = w.core.on_tick(dt);
                w.apply(cmds2);
            }

            w.busy.store(w.core.is_busy(), Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(10));
        }

        // 收尾：正在说的 / 正在跑的都取消，关麦
        if w.core.is_busy() {
            w.utt_id += 1;
            let id = w.utt_id;
            let _ = w.ag_tx.send(AgentEvent::Utterance {
                id,
                text: "取消".to_string(),
            });
        }
        w.cap = None;
        let _ = w.ag_tx.send(AgentEvent::Quit);
        if let Some(j) = agent_join {
            let _ = j.join();
        }
        drop(in_keep);
        drop(ag_tx);
    }

    /// 组合键说话（chord）：按住一组修饰键（默认 Ctrl+Alt，设置 `[voice] combo` 开启）说话。
    /// 只做低级键盘钩子的接线：是否拦下 / 代发什么键 / 开始或结束说话，全部由 `chord::Combo` 决定。
    pub mod combo_hook {
        use crate::chord::{self, Combo, Talk};
        use std::cell::RefCell;
        use std::sync::mpsc::{self, Receiver, Sender};
        use std::sync::{Arc, Mutex};
        use std::thread::{self, JoinHandle};
        use std::time::{Duration, Instant};
        use windows::Win32::Foundation::{HINSTANCE, LPARAM, LRESULT, WPARAM};
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::System::Threading::GetCurrentThreadId;
        use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
        use windows::Win32::UI::WindowsAndMessaging::{
            CallNextHookEx, DispatchMessageW, GetMessageW, KBDLLHOOKSTRUCT, MSG, PM_NOREMOVE,
            PeekMessageW, PostThreadMessageW, SetWindowsHookExW, TranslateMessage,
            UnhookWindowsHookEx,
            WH_KEYBOARD_LL, WM_KEYDOWN, WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP,
        };

        struct Shared {
            tx: Sender<bool>,
            combo: Mutex<Combo>,
        }

        thread_local! {
            static CUR: RefCell<Option<Arc<Shared>>> = RefCell::new(None);
        }

        /// 此刻系统认为按着的修饰键位（Ctrl=1 Alt=2 Shift=4 Win=8）。
        fn held_bits() -> u8 {
            let down = |vk: u16| unsafe { (GetAsyncKeyState(vk as i32) as u16 & 0x8000) != 0 };
            let mut m = 0u8;
            if down(0x11) || down(0xA2) || down(0xA3) {
                m |= 1;
            }
            if down(0x12) || down(0xA4) || down(0xA5) {
                m |= 2;
            }
            if down(0x10) || down(0xA0) || down(0xA1) {
                m |= 4;
            }
            if down(0x5B) || down(0x5C) {
                m |= 8;
            }
            m
        }

        unsafe extern "system" fn kb_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
            if code < 0 {
                return CallNextHookEx(None, code, wparam, lparam);
            }
            let Some(shared) = CUR.with(|c| c.borrow().clone()) else {
                return CallNextHookEx(None, code, wparam, lparam);
            };
            let msg = wparam.0 as u32;
            let is_down = matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN);
            let is_up = matches!(msg, WM_KEYUP | WM_SYSKEYUP);
            if !is_down && !is_up {
                return CallNextHookEx(None, code, wparam, lparam);
            }
            let info = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
            if info.dwExtraInfo != 0 {
                // 自己注入的键不算
                return CallNextHookEx(None, code, wparam, lparam);
            }
            let vk = info.vkCode as u16;
            let scan = info.scanCode;
            let now = Instant::now();
            let step = {
                let mut c = shared.combo.lock().unwrap();
                if chord::modifier(vk) != 0 {
                    c.modifier(vk, scan, is_down, held_bits(), now)
                } else if is_down {
                    c.other(vk, now)
                } else {
                    chord::Step::default()
                }
            };
            if let Some(t) = step.talk {
                match t {
                    Talk::Began => {
                        let _ = shared.tx.send(true);
                    }
                    Talk::Ended => {
                        let _ = shared.tx.send(false);
                    }
                    Talk::NotTalk => {}
                }
            }
            if !step.tell.is_empty() {
                let inputs: Vec<_> = step
                    .tell
                    .iter()
                    .map(|&(k, down)| crate::input::key_input(k, !down))
                    .collect();
                let _ = crate::input::send(&inputs);
            }
            if step.hide {
                return LRESULT(1);
            }
            CallNextHookEx(None, code, wparam, lparam)
        }

        /// 组合键说话钩子：`try_next()` 给出按下(true)/松开(false)。
        pub struct ComboHook {
            rx: Receiver<bool>,
            tid: u32,
            join: Option<JoinHandle<()>>,
        }

        impl ComboHook {
            pub fn start(want: u8) -> Result<Self, String> {
                let (tx, rx) = mpsc::channel::<bool>();
                let (ready_tx, ready_rx) = mpsc::channel::<Result<u32, String>>();
                let join = thread::Builder::new()
                    .name("handeye-combo-hook".into())
                    .spawn(move || {
                        let shared = Arc::new(Shared {
                            tx,
                            combo: Mutex::new(Combo::new(want)),
                        });
                        CUR.with(|c| *c.borrow_mut() = Some(shared));
                        let tid = unsafe { GetCurrentThreadId() };
                        let mut msg = MSG::default();
                        unsafe {
                            let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
                        }
                        let hmod = unsafe { GetModuleHandleW(None).ok() }.map(|m| HINSTANCE(m.0));
                        let kb = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(kb_proc), hmod, 0) };
                        match kb {
                            Ok(kh) => {
                                let _ = ready_tx.send(Ok(tid));
                                let mut msg = MSG::default();
                                unsafe {
                                    while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                                        let _ = TranslateMessage(&msg);
                                        let _ = DispatchMessageW(&msg);
                                    }
                                    let _ = UnhookWindowsHookEx(kh);
                                }
                            }
                            Err(_) => {
                                let _ = ready_tx.send(Err("combo_hook_install_failed".into()));
                            }
                        }
                        CUR.with(|c| *c.borrow_mut() = None);
                    })
                    .map_err(|e| format!("combo thread {e}"))?;
                match ready_rx.recv_timeout(Duration::from_secs(5)) {
                    Ok(Ok(tid)) => Ok(Self {
                        rx,
                        tid,
                        join: Some(join),
                    }),
                    Ok(Err(e)) => {
                        let _ = join.join();
                        Err(e)
                    }
                    Err(_) => Err("combo_init_timeout".into()),
                }
            }

            pub fn try_next(&self) -> Option<bool> {
                self.rx.try_recv().ok()
            }

            pub fn stop(&mut self) {
                if let Some(j) = self.join.take() {
                    unsafe {
                        let _ = PostThreadMessageW(self.tid, WM_QUIT, WPARAM(0), LPARAM(0));
                    }
                    let _ = j.join();
                }
            }
        }

        impl Drop for ComboHook {
            fn drop(&mut self) {
                self.stop();
            }
        }
    }

    /// T-041：开打字窗（独立线程；回车提交 / 关闭经 Inbox 回到工作线程）。
    fn open_type_box(inbox: Arc<Inbox<Wake>>, root: PathBuf) {
        let (done_tx, done_rx) = channel::<()>();
        let inbox2 = inbox.clone();
        let on = move |said: crate::type_box::Said| match said {
            crate::type_box::Said::Line(Some(text)) => {
                inbox2.push(Wake::Typed(text));
                let _ = done_tx.send(());
            }
            crate::type_box::Said::Line(None) => {
                inbox2.push(Wake::TypeClosed);
                let _ = done_tx.send(());
            }
            crate::type_box::Said::Room(_) => {}
        };
        let sizes = crate::type_box::Sizes {
            short: 260,
            long: 520,
            rows: 5,
        };
        match crate::type_box::open((480, 72), sizes, 18.0, on) {
            Ok((tb, _room)) => {
                // 等回车 / Esc（回调里发 done）；拿住 TypeBox 不让它被提前 Drop 关掉
                let _ = done_rx.recv_timeout(Duration::from_secs(600));
                drop(tb);
            }
            Err(e) => {
                if let Ok(l) = Logger::init(&root) {
                    let _ = l.log(Channel::System, &format!("typebox open failed {}", e));
                }
                inbox.push(Wake::TypeClosed);
            }
        }
    }

    /// 启动阶段（还没有 Worker）只把指令落到小球上。
    fn apply_startup(cmds: &[Cmd], ui: &Arc<UiShared>) {
        for c in cmds {
            match c {
                Cmd::Show(BallState::Idle) => ui.update(|m| m.on_cancel()),
                Cmd::Show(BallState::Listening) => ui.update(|m| m.on_utterance("")),
                Cmd::Show(BallState::Executing) => ui.update(|m| m.on_step("")),
                Cmd::Show(BallState::ConfirmPending) => ui.update(|m| m.on_confirm("确认")),
                Cmd::Show(BallState::Done) => ui.update(|m| m.on_done(Instant::now())),
                Cmd::Notice(t) => ui.update(|m| m.on_notice(t)),
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn dir(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("handeye_daemon_{}_{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn run_log_text(d: &std::path::Path) -> String {
        let logs = d.join("logs");
        let mut all = String::new();
        if let Ok(rd) = fs::read_dir(&logs) {
            for e in rd.flatten() {
                let p = e.path();
                let name = p.file_name().unwrap().to_string_lossy().to_string();
                if name.starts_with("run-") && name.ends_with(".jsonl") {
                    all.push_str(&fs::read_to_string(&p).unwrap_or_default());
                }
            }
        }
        all
    }

    fn count(hay: &str, needle: &str) -> usize {
        hay.lines().filter(|l| l.contains(needle)).count()
    }

    #[test]
    fn startup_ready_line_is_exact() {
        assert_eq!(READY_LINE, "UI_READY state=idle");
    }

    #[test]
    fn hotkey_down_switches_to_listening_immediately_10_of_10() {
        for round in 0..10u32 {
            let d = dir(&format!("hk{}", round));
            let log = Logger::init(&d).ok();
            let mut core = Daemon::new(log);
            assert_eq!(core.phase(), Phase::Idle);
            let cmds = core.on_hotkey(true, 10);
            // 同一拍就要切「在听」并开麦，不等定时器
            assert!(cmds.contains(&Cmd::Show(BallState::Listening)), "round {}", round);
            assert!(cmds.contains(&Cmd::OpenMic), "round {}", round);
            assert_eq!(core.phase(), Phase::Listening);
            let opened = core.on_mic_opened(12);
            assert!(opened.is_empty());
            assert!(core.is_mic_open());
            let text = fs::read_to_string(d.join("logs").join("operation.log")).unwrap();
            assert_eq!(count(&text, "hotkey down"), 1);
            assert_eq!(count(&text, "mic open"), 1);
            let _ = fs::remove_dir_all(&d);
        }
    }

    #[test]
    fn idle_never_opens_mic_and_180s_clears_once_with_one_log() {
        let d = dir("idle");
        let log = Logger::init(&d).ok();
        let mut core = Daemon::new(log);
        // 180 秒之前：一次都不开麦，也不记 idle clear
        for _ in 0..1799 {
            let cmds = core.on_tick(100);
            assert!(!cmds.contains(&Cmd::OpenMic));
            assert_eq!(core.stats.mic_opens, 0);
        }
        let logs_so_far = run_log_text(&d);
        assert_eq!(count(&logs_so_far, "idle clear"), 0);
        // 第 180 秒：回待命，记恰好 1 条
        let mut hit = 0;
        for _ in 0..50 {
            let cmds = core.on_tick(100);
            if cmds.contains(&Cmd::Show(BallState::Idle)) {
                hit += 1;
            }
        }
        assert_eq!(hit, 1, "idle clear must fire exactly once per idle stretch");
        assert_eq!(core.stats.idle_clears, 1);
        assert_eq!(core.stats.mic_opens, 0);
        let text = run_log_text(&d);
        assert_eq!(count(&text, "idle clear"), 1, "{}", text);
        assert!(text.contains("inactive_ms="), "fields: {}", text);
        // 再次有操作之后又满 180 秒 → 第二次
        let _ = core.on_hotkey(true, 0);
        let _ = core.on_mic_opened(1);
        let _ = core.on_hotkey(false, 2);
        let _ = core.on_released_empty(3);
        let mut cleared = 0;
        for _ in 0..1800 {
            let cmds = core.on_tick(100);
            if cmds.iter().any(|c| matches!(c, Cmd::Show(BallState::Idle))) {
                cleared += 1;
            }
        }
        assert_eq!(cleared, 1);
        assert_eq!(core.stats.idle_clears, 2);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn hold_10_times_opens_10_closes_10_and_never_leaks_mic() {
        let d = dir("hold10");
        let log = Logger::init(&d).ok();
        let mut core = Daemon::new(log);
        let mut opens = 0;
        let mut closes = 0;
        for i in 0..10u32 {
            let cmds = core.on_hotkey(true, i as u64 * 100);
            if cmds.contains(&Cmd::OpenMic) {
                opens += 1;
            }
            let _ = core.on_mic_opened(i as u64 * 100 + 5);
            assert!(core.is_mic_open());
            let up = core.on_hotkey(false, i as u64 * 100 + 50);
            if up.contains(&Cmd::CloseMic) {
                closes += 1;
            }
            assert!(!core.is_mic_open(), "mic still open after release (round {})", i);
            // 松手后在等听写：这段也算忙着
            assert_eq!(core.phase(), Phase::Working);
            assert!(core.is_busy());
            let _ = core.on_transcribed("打开记事本", i as u64 * 100 + 80);
            let _ = core.on_agent_state(crate::agent::State::Done, i as u64 * 100 + 90);
        }
        assert_eq!(opens, 10);
        assert_eq!(closes, 10);
        assert_eq!(core.stats.mic_opens, 10);
        assert_eq!(core.stats.mic_closes, 10);
        let text = fs::read_to_string(d.join("logs").join("operation.log")).unwrap();
        assert_eq!(count(&text, "mic open"), 10);
        assert_eq!(count(&text, "mic close"), 10);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn release_without_speech_skips_stt_and_routes_text_to_agent() {
        let d = dir("route");
        let log = Logger::init(&d).ok();
        let mut core = Daemon::new(log);
        // 太短（<200ms）不送听写
        let short = vec![0i16; 100];
        assert!(!worth_transcribing(&short, 24_000));
        let _ = core.on_hotkey(true, 0);
        let _ = core.on_mic_opened(1);
        let _ = core.on_hotkey(false, 10);
        let cmds = core.on_released_empty(11);
        assert!(cmds.contains(&Cmd::Show(BallState::Idle)));
        assert!(!cmds.iter().any(|c| matches!(c, Cmd::ToAgent { .. })));
        // 正常一句：送 Agent，并显示原文
        let _ = core.on_hotkey(true, 100);
        let _ = core.on_mic_opened(101);
        let _ = core.on_hotkey(false, 200);
        let cmds = core.on_transcribed("打开记事本", 300);
        assert!(cmds.contains(&Cmd::ToAgent {
            utterance: "打开记事本".to_string()
        }));
        assert!(core.is_busy());
        assert_eq!(core.stats.utterances, 1);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn voice_phrases_confirm_refuse_stop_route_locally_10_of_10() {
        // 短语走本地秒判：确认/不要/停 不进模型
        let cases: [(&str, Cmd); 3] = [
            ("确认", Cmd::Confirm { approved: true }),
            ("不要", Cmd::Confirm { approved: false }),
            ("停", Cmd::Cancel),
        ];
        for round in 0..10u32 {
            for (said, want) in cases.iter() {
                let mut core = Daemon::new(None);
                // 进入「等你确认」状态
                let _ = core.on_hotkey(true, 0);
                let _ = core.on_mic_opened(1);
                let _ = core.on_hotkey(false, 2);
                let _ = core.on_transcribed("发送邮件", 3);
                let _ = core.on_agent_state(crate::agent::State::ConfirmPending, 4);
                assert!(core.is_confirm_pending(), "round {} {}", round, said);
                let cmds = core.on_transcribed(said, 5);
                assert!(cmds.contains(want), "round {} said {} got {:?}", round, said, cmds);
                assert!(
                    !cmds.iter().any(|c| matches!(c, Cmd::ToAgent { .. })),
                    "phrase went to model: {}",
                    said
                );
            }
        }
        // 状态里没有确认时，说「确认」不发确认也不乱执行
        let mut core = Daemon::new(None);
        let cmds = core.on_transcribed("确认", 0);
        assert!(!cmds.iter().any(|c| matches!(c, Cmd::Confirm { .. })));
        assert!(cmds.iter().any(|c| matches!(c, Cmd::Notice(_))));
    }

    #[test]
    fn mic_failure_and_stt_failure_give_plain_words_not_silence() {
        let mut core = Daemon::new(None);
        let _ = core.on_hotkey(true, 0);
        let cmds = core.on_mic_failed("麦克风 waveInOpen rc=2 设备被占用", 5);
        let notice = cmds
            .iter()
            .find_map(|c| match c {
                Cmd::Notice(t) => Some(t.clone()),
                _ => None,
            })
            .expect("a plain-word notice is required");
        assert!(notice.contains("麦克风"), "{}", notice);
        assert!(!notice.contains("rc=2"), "raw detail leaked: {}", notice);
        assert!(cmds.contains(&Cmd::Show(BallState::Idle)));
        // 提示必须排在「回待命」之后，否则会被 on_cancel 清掉
        let show_at = cmds.iter().position(|c| *c == Cmd::Show(BallState::Idle)).unwrap();
        let notice_at = cmds.iter().position(|c| matches!(c, Cmd::Notice(_))).unwrap();
        assert!(notice_at > show_at, "{:?}", cmds);
        assert_eq!(core.phase(), Phase::Idle);
        assert!(!core.is_busy());

        let cmds = core.on_stt_failed("timeout 超时", 10);
        assert!(cmds.iter().any(|c| matches!(c, Cmd::Notice(_))));
        assert!(cmds.contains(&Cmd::Show(BallState::Idle)));
        assert_eq!(core.stats.stt_failed, 1);
    }

    #[test]
    fn settings_restart_cancels_the_one_being_said_and_notices_1_of_1() {
        let d = dir("restart");
        let log = Logger::init(&d).ok();
        let mut core = Daemon::new(log);
        // 没在忙：只记 cancel=0，不打扰用户
        let cmds = core.on_settings_restart(false, 0);
        assert!(!cmds.iter().any(|c| matches!(c, Cmd::Notice(_))));
        assert!(cmds.is_empty());
        // 正在说：取消 + 提示一句
        let _ = core.on_hotkey(true, 100);
        let _ = core.on_mic_opened(101);
        assert!(core.is_busy());
        let cmds = core.on_settings_restart(true, 200);
        assert!(cmds.contains(&Cmd::Cancel));
        assert!(cmds.contains(&Cmd::Notice(SETTINGS_NOTICE.to_string())));
        assert_eq!(core.stats.restart_cancels, 1);
        let text = fs::read_to_string(d.join("logs").join("operation.log")).unwrap();
        assert_eq!(count(&text, "settings restart cancel=1"), 1, "{}", text);
        assert!(text.contains(SETTINGS_NOTICE));
        // 再来一次忙时重启：提示次数跟着走
        let _ = core.on_hotkey(true, 300);
        let _ = core.on_mic_opened(301);
        let cmds = core.on_settings_restart(true, 400);
        assert_eq!(
            cmds.iter().filter(|c| matches!(c, Cmd::Notice(_))).count(),
            1
        );
        assert_eq!(core.stats.restart_cancels, 2);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn agent_states_drive_the_ball_and_done_is_logged_once() {
        let d = dir("states");
        let log = Logger::init(&d).ok();
        let mut core = Daemon::new(log);
        let _ = core.on_hotkey(true, 0);
        let _ = core.on_mic_opened(1);
        let _ = core.on_hotkey(false, 2);
        let _ = core.on_transcribed("打开记事本", 3);
        assert!(core
            .on_agent_state(crate::agent::State::Planning, 4)
            .contains(&Cmd::Show(BallState::Executing)));
        assert!(core
            .on_agent_state(crate::agent::State::Executing, 5)
            .contains(&Cmd::Show(BallState::Executing)));
        assert!(core
            .on_agent_state(crate::agent::State::ConfirmPending, 6)
            .contains(&Cmd::Show(BallState::ConfirmPending)));
        assert!(core.is_confirm_pending());
        // 确认后直接走完
        let c = core.on_ui(UiCmd::Confirm, 7);
        assert!(c.contains(&Cmd::Confirm { approved: true }));
        let cmds = core.on_agent_state(crate::agent::State::Done, 8);
        assert!(cmds.contains(&Cmd::Show(BallState::Done)));
        assert_eq!(core.phase(), Phase::Done);
        let text = fs::read_to_string(d.join("logs").join("operation.log")).unwrap();
        assert_eq!(count(&text, "done"), 1, "{}", text);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn voice_gate_threshold_counts_only_loud_chunks() {
        // 24kHz、960 采样一块的 200Hz 正弦（响度够）vs 静音
        let loud: Vec<i16> = (0..crate::voice::CHUNK)
            .map(|i| {
                let t = i as f32 / 24_000.0;
                ((t * 200.0 * std::f32::consts::TAU).sin() * 6000.0) as i16
            })
            .collect();
        let quiet = vec![0i16; crate::voice::CHUNK];
        let (v, t) = voiced_chunks(&quiet);
        assert_eq!((v, t), (0, 1));
        let (v, t) = voiced_chunks(&loud);
        assert_eq!(v, 1);
        assert_eq!(t, 1);
        // 1 块静音 + 5 块人声 = 240ms：够长且有人声
        let mut mixed = Vec::new();
        mixed.extend_from_slice(&quiet);
        for _ in 0..5 {
            mixed.extend_from_slice(&loud);
        }
        let (v, t) = voiced_chunks(&mixed);
        assert_eq!((v, t), (5, 6));
        assert!(worth_transcribing(&mixed, 24_000));
        // 两块钱全静音（80ms）不行；只有 80ms 人声（不足 200ms）也不行
        assert!(!worth_transcribing(&quiet, 24_000));
        let mut short = Vec::new();
        short.extend_from_slice(&loud);
        short.extend_from_slice(&loud);
        assert!(!worth_transcribing(&short, 24_000));
    }

    #[test]
    fn one_log_line_per_stage_event_with_run_jsonl_fields() {
        let d = dir("events");
        let log = Logger::init(&d).ok();
        let mut core = Daemon::new(Logger::init(&d).ok());
        let _ = core.on_hotkey(true, 0);
        let _ = core.on_mic_opened(1);
        let _ = core.on_hotkey(false, 2);
        // 听写用真的 Transcriber + 假传输，验证 stt ok 也进同一份运行日志
        let cfg = crate::transcriber::SttConfig::default();
        std::env::set_var(&cfg.api_key_env, "test-key");
        let mut tr = crate::transcriber::Transcriber::new(
            cfg,
            Box::new(crate::transcriber::MockSttTransport::new(vec![Ok(
                "{\"text\":\"打开记事本\"}".to_string(),
            )])),
            log,
        )
        .no_sleep();
        let wav = crate::transcriber::encode_wav(24_000, &[100i16; 960]);
        let text = tr.transcribe(&wav).unwrap();
        let cmds = core.on_transcribed(&text, 3);
        assert!(cmds.iter().any(|c| matches!(c, Cmd::ToAgent { .. })));
        let _ = core.on_agent_state(crate::agent::State::Executing, 4);
        let _ = core.on_agent_state(crate::agent::State::Done, 5);

        let run = run_log_text(&d);
        // event 字段取消息头一个词（T-037 的 event_of）；整句在 msg 里
        assert_eq!(count(&run, "\"event\":\"hotkey\""), 1, "{}", run);
        assert_eq!(count(&run, "\"msg\":\"hotkey down\""), 1, "{}", run);
        assert_eq!(count(&run, "\"msg\":\"mic open\""), 1, "{}", run);
        assert_eq!(count(&run, "\"msg\":\"mic close\""), 1, "{}", run);
        assert_eq!(count(&run, "\"event\":\"stt\""), 1, "{}", run);
        assert!(run.contains("\"msg\":\"stt ok attempt="), "{}", run);
        assert_eq!(count(&run, "\"event\":\"done\""), 1, "{}", run);
        // 字段与 T-037 一致：at/t/level/module/event/msg
        let first = run.lines().next().unwrap();
        for key in ["\"at\":", "\"t\":", "\"level\":", "\"module\":", "\"event\":", "\"msg\":"] {
            assert!(first.contains(key), "missing {} in {}", key, first);
        }
    }

    #[test]
    fn empty_transcript_and_finished_phrase_do_not_reach_the_model() {
        let mut core = Daemon::new(None);
        let cmds = core.on_transcribed("   ", 0);
        assert!(!cmds.iter().any(|c| matches!(c, Cmd::ToAgent { .. })));
        assert!(cmds.contains(&Cmd::Show(BallState::Idle)));
        let _ = core.on_hotkey(true, 1);
        let _ = core.on_mic_opened(2);
        let _ = core.on_hotkey(false, 3);
        let _ = core.on_transcribed("打开记事本", 4);
        assert!(core.is_busy());
        let cmds = core.on_transcribed("好了", 5);
        assert!(cmds.contains(&Cmd::Cancel));
        assert!(!cmds.iter().any(|c| matches!(c, Cmd::ToAgent { .. })));
        assert!(!core.is_busy());
    }

    #[test]
    fn typebox_takes_three_dictated_sentences_and_enter_sends_three_of_three() {
        let d = dir("typebox");
        let log = Logger::init(&d).ok();
        let mut core = Daemon::new(log);
        let _ = core.on_typebox_opened();
        assert!(core.is_typebox_open());
        let mut puts = 0;
        for i in 0..3u32 {
            let t0 = i as u64 * 100;
            let _ = core.on_hotkey(true, t0);
            let _ = core.on_mic_opened(t0 + 5);
            let _ = core.on_hotkey(false, t0 + 50);
            let cmds = core.on_transcribed(&format!("第{}句", i + 1), t0 + 90);
            assert!(
                !cmds.iter().any(|c| matches!(c, Cmd::ToAgent { .. })),
                "打字窗开着时听写不该直接送 Agent"
            );
            if cmds.iter().any(|c| matches!(c, Cmd::ToTypeBox { .. })) {
                puts += 1;
            }
            assert!(!core.is_busy(), "上屏不进任务");
        }
        assert_eq!(puts, 3, "说 3 句 → 3 句进窗");
        assert_eq!(core.stats.typebox_puts, 3);
        // 回车发出 3 次（每次重新开窗 → 提交）
        let mut sent = 0;
        for i in 0..3u32 {
            let _ = core.on_typebox_opened();
            let cmds = core.on_typebox_line(&format!("发出去{}", i + 1), 1000 + i as u64 * 100);
            if cmds.iter().any(|c| matches!(c, Cmd::ToAgent { .. })) {
                sent += 1;
            }
            let _ = core.on_agent_state(crate::agent::State::Done, 1000 + i as u64 * 100 + 50);
        }
        assert_eq!(sent, 3, "回车发出 3/3");
        assert_eq!(core.stats.typebox_lines, 3);
        // Esc 关窗后，听写恢复直接送 Agent
        let _ = core.on_typebox_opened();
        let _ = core.on_typebox_closed();
        assert!(!core.is_typebox_open());
        let cmds = core.on_transcribed("打开记事本", 2000);
        assert!(cmds.iter().any(|c| matches!(c, Cmd::ToAgent { .. })));
    }

    #[test]
    fn level_meter_has_readings_3_of_3_and_missing_word_hints_3_of_3() {
        use crate::level_meter::Hint;
        // 音量条 3/3 有读数（静音 / 普通 / 大声）
        let mut core = Daemon::new(None);
        let mut readings = 0;
        for peak in [0.0f32, 0.01, 0.3] {
            for _ in 0..3 {
                core.level_feed(peak);
            }
            let line = core.level_line();
            if line.contains("音量") && (line.contains("dB") || line.contains("静音")) {
                readings += 1;
            }
        }
        assert_eq!(readings, 3, "音量条 3/3 有读数");
        // 丢话检测 3/3：静音 → Silent；太小声 → Quiet；够响但没出字 → Unheard
        let cases = [
            (0.0f32, Hint::Silent),
            (0.001, Hint::Quiet),
            (0.2, Hint::Unheard),
        ];
        let mut hits = 0;
        for (peak, want) in cases {
            let mut c = Daemon::new(None);
            let _ = c.on_hotkey(true, 0);
            let _ = c.on_mic_opened(1);
            for _ in 0..20 {
                c.level_feed(peak);
            }
            let _ = c.on_hotkey(false, 5);
            let cmds = c.on_released_empty(6);
            let words = cmds
                .iter()
                .find_map(|x| match x {
                    Cmd::Notice(t) => Some(t.clone()),
                    _ => None,
                })
                .unwrap_or_default();
            if words == want.words() {
                hits += 1;
            } else {
                println!("{:?} got {:?}", want, words);
            }
        }
        assert_eq!(hits, 3, "丢话检测 3/3 给人话");
    }

    #[test]
    fn laps_six_segments_one_line_per_task_with_all_fields() {
        // 纯函数：按传入时刻夹齐六段，五段相加等于总长
        let p = lap_parts(100, Some(110), Some(900), Some(900), Some(1500), 2100);
        assert_eq!(p, [10, 790, 0, 600, 600, 2000]);
        assert_eq!(p[0..5].iter().sum::<u64>(), p[5]);
        // 主循环：一句任务恰好 1 条 laps，字段齐
        let d = dir("laps");
        let log = Logger::init(&d).ok();
        let mut core = Daemon::new(log);
        let _ = core.on_hotkey(true, 100);
        let _ = core.on_mic_opened(110);
        let _ = core.on_hotkey(false, 600);
        let _ = core.on_transcribed("打开记事本", 900);
        let _ = core.on_agent_state(crate::agent::State::Executing, 1500);
        let _ = core.on_agent_state(crate::agent::State::Done, 2100);
        let run = run_log_text(&d);
        let lines: Vec<&str> = run
            .lines()
            .filter(|l| l.contains("\"event\":\"laps\""))
            .collect();
        assert_eq!(lines.len(), 1, "每次任务 1 条 laps：{}", run);
        let l = lines[0];
        for k in [
            "task=voice",
            "wake_ms=10",
            "listen_ms=790",
            "first_word_ms=0",
            "first_action_ms=600",
            "execute_ms=600",
            "total_ms=2000",
        ] {
            assert!(l.contains(k), "missing {} in {}", k, l);
        }
        // 没到终点（取消了）不记 laps
        let d2 = dir("laps_cancel");
        let log2 = Logger::init(&d2).ok();
        let mut c2 = Daemon::new(log2);
        let _ = c2.on_hotkey(true, 0);
        let _ = c2.on_mic_opened(1);
        let _ = c2.on_hotkey(false, 2);
        let _ = c2.on_transcribed("打开记事本", 3);
        let _ = c2.on_ui(UiCmd::Stop, 4);
        let run2 = run_log_text(&d2);
        assert!(!run2.contains("\"event\":\"laps\""), "取消的任务不记 laps：{}", run2);
    }

    #[test]
    fn ui_stop_cancels_running_task_and_hotkey_while_held_is_ignored_twice() {
        let mut core = Daemon::new(None);
        let first = core.on_hotkey(true, 0);
        assert!(first.contains(&Cmd::OpenMic));
        // 系统连发的重复按下不重复开麦
        let again = core.on_hotkey(true, 1);
        assert!(again.is_empty());
        assert_eq!(core.stats.hotkey_downs, 1);
        let _ = core.on_mic_opened(2);
        let _ = core.on_hotkey(false, 3);
        let _ = core.on_transcribed("打开记事本", 4);
        assert!(core.is_busy());
        let cmds = core.on_ui(UiCmd::Stop, 5);
        assert!(cmds.contains(&Cmd::Cancel));
        assert!(!core.is_busy());
        assert_eq!(core.phase(), Phase::Idle);
    }
}
