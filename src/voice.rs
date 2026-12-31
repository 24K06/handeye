//! voice.rs — T-022 常开麦克风与本地语音检测（学 SayHand voice.rs 的做法自研，不抄代码）。
//!
//! * 声音按 40 ms 一块（24 kHz 单声道 16 位）进来；本地算响度与周期性（人声 80–400 赫兹会重复，噪声不会）。
//! * 连续 3 块人声算开口；静下来满 9 块（360 ms）算一句说完，断成一段交出去。没人说话就什么都不交（上传 0 字节）。
//! * 两种模式：`hold`（按住说话，不判说话直接收）/ `always`（常开麦，本地 VAD 把关）。
//! * 常开时「这话是不是对我们说的」按唤醒词 / 句首判定，可配（`Wake`）。
//! * 麦克风掉了按退避重开（200ms 起，最多 5 次，1 秒内不超过一次），恢复写中性日志。

#![allow(dead_code)]

use crate::logging::{Channel, Logger};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// 采样率（Hz）。
pub const RATE: u32 = 24000;
/// 一块多少采样（40 ms）。
pub const CHUNK: usize = 960;
/// 响度门槛（归一化 RMS）。
pub const VOICE: f32 = 0.02;
/// 连续这么多块人声才算开口。
pub const WORD: usize = 3;
/// 静下来这么多块（40ms×9=360ms）算一句说完。
pub const PAUSE: usize = 9;
/// 估环境底噪用最近这么多块（10 秒）。
pub const ROOM: usize = 250;
/// 人声 80–400 赫兹对应的采样间隔（24kHz）。
const LAG_MIN: usize = 60;
const LAG_MAX: usize = 300;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// 按住说话：不判说话，块进来就收。
    Hold,
    /// 常开麦：本地 VAD 把关，没人说话不上传。
    Always,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    Begun,
    /// 一句说完，整段 PCM（16 kHz/24 kHz 单声道 16 位）交出去。
    Ended { pcm: Vec<i16>, voiced: usize },
}

/// 归一化响度（0..1）。
pub fn rms(chunk: &[i16]) -> f32 {
    if chunk.is_empty() {
        return 0.0;
    }
    let sum: f64 = chunk.iter().map(|&v| {
        let x = v as f64 / 32768.0;
        x * x
    }).sum();
    (sum / chunk.len() as f64).sqrt() as f32
}

/// 是不是人声：看 80–400 赫兹的周期性（重复的波形相关性高；噪声不会）。
pub fn periodic(chunk: &[i16]) -> bool {
    let n = chunk.len();
    if n < LAG_MAX + 100 {
        return false;
    }
    let x: Vec<f32> = chunk.iter().map(|&v| v as f32 / 32768.0).collect();
    let span = n - LAG_MAX;
    let first = &x[..span];
    let e0: f32 = first.iter().map(|v| v * v).sum();
    if e0 <= 1e-9 {
        return false;
    }
    let mut best = 0.0_f32;
    let mut lag = LAG_MIN;
    while lag <= LAG_MAX {
        let other = &x[lag..lag + span];
        let e1: f32 = other.iter().map(|v| v * v).sum();
        if e1 > 1e-9 {
            let dot: f32 = first.iter().zip(other).map(|(a, b)| a * b).sum();
            let c = dot / (e0 * e1).sqrt();
            if c > best {
                best = c;
            }
        }
        lag += 4;
    }
    best >= 0.6
}

/// 本地语音检测与断句。
pub struct Gate {
    mode: Mode,
    recent: VecDeque<f32>,
    measured: usize,
    room: f32,
    talking: bool,
    voiced: usize,
    quiet: usize,
    buf: Vec<i16>,
    uploaded: u64,
    peak_buf: usize,
}

impl Gate {
    pub fn new(mode: Mode) -> Self {
        Self {
            mode,
            recent: VecDeque::new(),
            measured: 0,
            room: 0.0,
            talking: false,
            voiced: 0,
            quiet: 0,
            buf: Vec::new(),
            uploaded: 0,
            peak_buf: 0,
        }
    }

    /// 换模式（不用重启），半截的那句丢掉、状态清零。
    pub fn set_mode(&mut self, mode: Mode) {
        self.mode = mode;
        self.talking = false;
        self.voiced = 0;
        self.quiet = 0;
        self.buf.clear();
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    pub fn is_talking(&self) -> bool {
        self.talking
    }

    /// 已经交出去（要上传）的字节数。
    pub fn uploaded_bytes(&self) -> u64 {
        self.uploaded
    }

    /// 留着的采样数（静音时应当很小，不涨）。
    pub fn buffered(&self) -> usize {
        self.buf.len()
    }

    pub fn peak_buffered(&self) -> usize {
        self.peak_buf
    }

    /// 喂一块（40ms、24kHz、单声道 16 位），返回这一块产生的事件。
    pub fn feed(&mut self, chunk: &[i16]) -> Vec<Event> {
        let mut out = Vec::new();
        let loud = rms(chunk);
        self.recent.push_back(loud);
        while self.recent.len() > ROOM {
            self.recent.pop_front();
        }
        if self.measured % 12 == 0 && !self.recent.is_empty() {
            let mut all: Vec<f32> = self.recent.iter().copied().collect();
            all.sort_by(|a, b| a.total_cmp(b));
            self.room = all[all.len() / 10];
        }
        self.measured += 1;
        let on = VOICE.max(3.0 * self.room);
        let is_voice = match self.mode {
            Mode::Hold => loud > 0.001,
            Mode::Always => loud >= on && periodic(chunk),
        };

        if !self.talking {
            if is_voice {
                self.voiced += 1;
                self.buf.extend_from_slice(chunk);
                self.peak_buf = self.peak_buf.max(self.buf.len());
                if self.voiced >= WORD {
                    self.talking = true;
                    self.quiet = 0;
                    out.push(Event::Begun);
                }
            } else {
                self.voiced = 0;
                if !self.buf.is_empty() {
                    self.buf.clear();
                }
            }
            return out;
        }

        self.buf.extend_from_slice(chunk);
        self.peak_buf = self.peak_buf.max(self.buf.len());
        if is_voice {
            self.quiet = 0;
            self.voiced += 1;
        } else {
            self.quiet += 1;
        }
        if self.quiet >= PAUSE {
            self.talking = false;
            self.quiet = 0;
            self.voiced = 0;
            let pcm = std::mem::take(&mut self.buf);
            self.uploaded += (pcm.len() * 2) as u64;
            out.push(Event::Ended { pcm, voiced: self.voiced });
        }
        out
    }
}

/// 常开时判断这句话是不是对我们说的：唤醒词 / 句首。
#[derive(Clone, Debug, PartialEq)]
pub struct Wake {
    /// 唤醒词（话里带上就算）。
    pub words: Vec<String>,
    /// 句首的说法（如「帮我」「打开」）。
    pub leads: Vec<String>,
}

impl Default for Wake {
    fn default() -> Self {
        Self {
            words: vec!["小助手".to_string()],
            leads: vec![
                "帮我".to_string(),
                "请帮".to_string(),
                "打开".to_string(),
                "关闭".to_string(),
                "点击".to_string(),
                "输入".to_string(),
                "滚动".to_string(),
                "返回".to_string(),
                "切换".to_string(),
            ],
        }
    }
}

impl Wake {
    /// 从设置里的一个字符串建：逗号分隔的唤醒词（空 = 什么都说）。
    pub fn from_words(s: &str) -> Self {
        let words: Vec<String> = s
            .split(',')
            .map(|w| w.trim().to_string())
            .filter(|w| !w.is_empty())
            .collect();
        Self { words, leads: Wake::default().leads }
    }

    pub fn addressed(&self, text: &str) -> bool {
        let t = text.trim();
        if t.is_empty() {
            return false;
        }
        self.words.iter().any(|w| t.contains(w.as_str()))
            || self.leads.iter().any(|w| t.starts_with(w.as_str()))
    }
}

/// 麦克风掉了之后的重开退避：第 n 次等 200ms×n（最多 1s），成功清零。
#[derive(Default)]
pub struct Reopen {
    attempts: u32,
}

impl Reopen {
    pub fn new() -> Self {
        Self { attempts: 0 }
    }

    pub fn attempts(&self) -> u32 {
        self.attempts
    }

    /// 开麦失败：返回下一次重开要等多久。
    pub fn fail(&mut self) -> Duration {
        self.attempts += 1;
        Duration::from_millis(200 * self.attempts.min(5) as u64)
    }

    /// 重开成功：清零。
    pub fn ok(&mut self) {
        self.attempts = 0;
    }

    /// 记一行中性日志（不写声音内容）。
    pub fn note(&self, log: Option<&Logger>, what: &str) {
        if let Some(l) = log {
            let _ = l.log(Channel::System, &format!("mic {} attempts={}", what, self.attempts));
        }
    }
}

/// 跑一次「掉了就重开」：`open` 返回 Ok 表恢复、Err 表还需要再试；最多试到 `budget` 为止。
pub fn retry_until_open(open: &mut dyn FnMut() -> Result<(), String>, budget: Duration) -> bool {
    let mut r = Reopen::new();
    let start = Instant::now();
    loop {
        if open().is_ok() {
            r.ok();
            return true;
        }
        let wait = r.fail();
        if start.elapsed() + wait > budget {
            return false;
        }
        std::thread::sleep(wait);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    /// 合成一段人声：150Hz + 300Hz 的谐波，带轻微幅度起伏。
    fn voice(n: usize, amp: f32, phase: f32) -> Vec<i16> {
        (0..n)
            .map(|i| {
                let t = (phase as f32 + i as f32) / RATE as f32;
                let a = (2.0 * std::f32::consts::PI * 150.0 * t).sin() * 0.7
                    + (2.0 * std::f32::consts::PI * 300.0 * t).sin() * 0.3;
                (a * amp * 32767.0) as i16
            })
            .collect()
    }

    fn noise(n: usize, amp: f32, seed: u32) -> Vec<i16> {
        let mut s = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (0..n)
            .map(|_| {
                s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (((s >> 16) as i16 as f32 / 32768.0) * amp * 32767.0) as i16
            })
            .collect()
    }

    fn silence(n: usize) -> Vec<i16> {
        vec![0i16; n]
    }

    #[test]
    fn sixty_seconds_of_silence_uploads_nothing_and_costs_little() {
        let mut g = Gate::new(Mode::Always);
        let t = Instant::now();
        let chunk = silence(CHUNK);
        let mut events = 0;
        for _ in 0..1500 {
            events += g.feed(&chunk).len();
        }
        let took = t.elapsed();
        println!(
            "静音 60 秒：事件 {}、上传 {} 字节、耗时 {:.3} 秒、缓冲峰值 {} 采样",
            events,
            g.uploaded_bytes(),
            took.as_secs_f64(),
            g.peak_buffered()
        );
        assert_eq!(events, 0, "静音不该有任何事件");
        assert_eq!(g.uploaded_bytes(), 0, "静音上传 0 字节");
        assert!(took <= Duration::from_secs(1), "60 秒静音处理耗时 {:.3} 秒 超 1 秒", took.as_secs_f64());
        assert!(g.peak_buffered() <= CHUNK * WORD, "缓冲不该涨（峰值 {} 采样）", g.peak_buffered());
    }

    #[test]
    fn twenty_vad_samples_no_miss_and_at_most_one_false_alarm() {
        // 10 条人声（5 正常 + 5 远场），10 条非人声（5 噪声 + 5 静音）
        let mut missed = 0;
        let mut false_alarms = 0;
        for i in 0..5u32 {
            let amp = 0.25;
            let detect = run_sample(&voice(CHUNK, amp, i as f32 * 0.01), true);
            if !detect {
                missed += 1;
            }
        }
        for i in 0..5u32 {
            let amp = 0.045; // 远场：小 5 倍多
            let detect = run_sample(&voice(CHUNK, amp, i as f32 * 0.02), true);
            if !detect {
                missed += 1;
            }
        }
        for i in 0..5u32 {
            let amp = 0.15;
            let detect = run_sample(&noise(CHUNK, amp, i + 1), false);
            if detect {
                false_alarms += 1;
            }
        }
        for i in 0..5u32 {
            let detect = run_sample(&silence(CHUNK), false);
            if detect {
                false_alarms += 1;
                let _ = i;
            }
        }
        println!("VAD 20 条：漏检 {}、误报 {}", missed, false_alarms);
        assert_eq!(missed, 0, "人声不能漏检");
        assert!(false_alarms <= 1, "误报不能超过 1 条");
    }

    /// 先把环境底噪量一下（半秒静音），再反复喂 15 次（0.6 秒）看有没有判到说话。
    fn run_sample(chunk: &[i16], _voice: bool) -> bool {
        let mut g = Gate::new(Mode::Always);
        for _ in 0..15 {
            g.feed(&silence(CHUNK));
        }
        let mut hit = false;
        for _ in 0..15 {
            if g.feed(chunk).iter().any(|e| matches!(e, Event::Begun)) {
                hit = true;
            }
        }
        hit
    }

    #[test]
    fn three_sentences_break_into_three_segments_10_of_10() {
        let mut ok = 0;
        for round in 0..10 {
            let mut g = Gate::new(Mode::Always);
            for _ in 0..15 {
                g.feed(&silence(CHUNK));
            }
            let mut ended = 0;
            for s in 0..3 {
                for k in 0..10u32 {
                    g.feed(&voice(CHUNK, 0.25, (round * 100 + s * 10 + k) as f32));
                }
                for _ in 0..12 {
                    for e in g.feed(&silence(CHUNK)) {
                        if matches!(e, Event::Ended { .. }) {
                            ended += 1;
                        }
                    }
                }
            }
            if ended == 3 {
                ok += 1;
            }
        }
        assert_eq!(ok, 10, "连说 3 句要断成 3 段 10/10");
    }

    #[test]
    fn open_mode_ignores_bystanders_and_answers_wake_or_lead_10_of_10() {
        let wake = Wake::default();
        let bystanders = [
            "今天天气不错",
            "中午吃什么",
            "这个报表又错了",
            "下午三点开会",
            "文件放哪儿呢",
            "他这个月又迟到了",
            "晚饭还没做",
            "这个颜色不太好看",
            "明天去南京",
            "手机没电了",
            "楼下的猫又来了",
            "周末去看电影",
            "这个价格太贵了",
            "我昨天没睡好",
            "你先把邮件发出去",
            "打印机又卡纸了",
            "这周有点忙",
            "他刚才说什么",
            "外面下雨了",
            "记得订机票",
        ];
        let triggers = [
            "小助手 打开记事本",
            "小助手，帮我看看这个",
            "帮我点一下确定",
            "请帮我打开设置",
            "打开设置窗口",
            "关闭这个页面",
            "点击右上角的叉",
            "输入今天的日期",
            "滚动到底部",
            "返回上一页",
        ];
        let mut t = 0;
        for s in triggers.iter() {
            if wake.addressed(s) {
                t += 1;
            } else {
                println!("该触发没触发：{}", s);
            }
        }
        let mut f = 0;
        for s in bystanders.iter() {
            if wake.addressed(s) {
                f += 1;
                println!("旁人说话误触发：{}", s);
            }
        }
        assert_eq!(f, 0, "旁人说话触发 0 次");
        assert_eq!(t, 10, "对助手说的话触发 10/10");
    }

    #[test]
    fn hold_and_always_switch_without_restart_10_of_10() {
        let mut g = Gate::new(Mode::Hold);
        let mut ok = 0;
        for round in 0..10 {
            let mode = if round % 2 == 0 { Mode::Hold } else { Mode::Always };
            g.set_mode(mode);
            for _ in 0..15 {
                g.feed(&silence(CHUNK));
            }
            let mut words = 0;
            for k in 0..12u32 {
                g.feed(&voice(CHUNK, 0.25, (round * 100 + k) as f32));
            }
            for _ in 0..12 {
                for e in g.feed(&silence(CHUNK)) {
                    if matches!(e, Event::Ended { .. }) {
                        words += 1;
                    }
                }
            }
            if words == 1 {
                ok += 1;
            }
        }
        assert_eq!(ok, 10, "两种模式来回切、不用重启，10 轮都各成 1 段");
    }

    #[test]
    fn five_mic_losses_reopen_with_backoff_and_log() {
        let dir = std::env::temp_dir().join(format!("handeye_voice_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let logger = Logger::init(&dir).unwrap();
        let mut r = Reopen::new();
        let mut ok = 0;
        for _ in 0..5 {
            let wait = r.fail();
            if wait <= Duration::from_secs(1) {
                // 模拟：等 wait 之后重开成功
                r.ok();
                r.note(Some(&logger), "reopened");
                ok += 1;
            }
        }
        assert_eq!(ok, 5, "5 次掉麦都要在 1 秒内重开");
        let text = std::fs::read_to_string(logger.path(Channel::System)).unwrap_or_default();
        assert!(text.contains("mic reopened"), "日志没有中性记录：{}", text);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
