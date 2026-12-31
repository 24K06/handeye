//! level_meter.rs — T-024 音量条与丢话检测（学 SayHand level_meter.rs 的思路自研，不抄代码）。
//!
//! 两件事：
//!   * 音量条：每 40 毫秒一块的峰值，先升后缓降（0.8 倍衰减），换算成 dB 与 12 格 ASCII 条；
//!     数字静音（低于 `SILENT`）一律显示「静音」，条不抖。
//!   * 丢话检测：该听见字却没听见时，按四种情况给人话提示——没声音 / 太小 / 有声没字 / 中途断线。
//!     等待 6 秒报第一次，之后 30 秒才再报；有字回来就全部清零。
//! 只做纯逻辑，画在哪里由窗口层决定。

#![allow(dead_code)]

use std::time::{Duration, Instant};

/// 数字静音：真实麦克风总有底噪，这么小说明静音了或虚拟设备没有源。
pub const SILENT: f32 = 0.00005;
/// 够得上人声的响度（峰值）。
pub const VOICE: f32 = 0.005;
/// 第一次等待多久给提示。
pub const FIRST_HINT: Duration = Duration::from_secs(6);
/// 之后隔多久才能再提示。
pub const NEXT_HINT: Duration = Duration::from_secs(30);
/// 字幕停顿多久算一句说完。
pub const CAPTION_GAP: Duration = Duration::from_millis(1000);
/// 采样块时长（与 voice.rs 一致）。
pub const BLOCK: Duration = Duration::from_millis(40);
/// 条的总格数。
pub const CELLS: i32 = 12;

/// 分贝：`20·log10`，下限钳到 -80。
pub fn db(level: f32) -> i32 {
    (20.0 * level.max(1e-5).log10()).round() as i32
}

/// ASCII 音量条（不用方块字符，中文控制台里宽度不齐）。
pub fn bar(level: f32) -> String {
    let n = ((db(level) + 72).clamp(0, 60) / 5).min(CELLS) as usize;
    format!("[{}{}]", "#".repeat(n), "-".repeat((CELLS as usize).saturating_sub(n)))
}

/// 带数值的音量条；数字静音单独写「静音」，免得看起来像坏了。
pub fn meter(level: f32) -> String {
    if level < SILENT {
        format!("{} 静音", bar(0.0))
    } else {
        format!("{} {:>3} dB", bar(level), db(level))
    }
}

/// 该听见字却没听见的原因。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hint {
    /// 一点声音都没有（设备静音或没插）。
    Silent,
    /// 有声音，但太小，不像对着麦克风说话。
    Quiet,
    /// 够响，但一直没出字。
    Unheard,
    /// 之前有字，现在连底噪都没了（中途被静音/拔了）。
    Muted,
}

impl Hint {
    /// 给用户看的一句人话。
    pub fn words(self) -> &'static str {
        match self {
            Hint::Silent => "麦克风没有声音 检查是否被静音",
            Hint::Quiet => "声音太小 靠近麦克风说",
            Hint::Unheard => "听到了声音 但没听出字",
            Hint::Muted => "麦克风中途断了 检查设备",
        }
    }
}

/// 音量条 + 丢话检测的状态机。
pub struct Meter {
    /// 平滑后的当前响度（升立刻、降 0.8）。
    now: f32,
    /// 自上次出字以来见过的最响峰值。
    loudest: f32,
    /// 自上次出字以来，够得上人声的 40ms 块数。
    voiced: u32,
    /// 连续数字静音的块数。
    zeros: u32,
    /// 已经报过「中途断了」。
    told: bool,
    /// 这一轮出过字。
    words: bool,
    /// 这一轮从什么时候开始算（出字会重置）。
    since: Instant,
    /// 已经提示过一次。
    hinted: bool,
    /// 尚在拼接的辨认文字。
    caption: String,
    caption_at: Instant,
}

impl Meter {
    pub fn new(now: Instant) -> Self {
        Self {
            now: 0.0,
            loudest: 0.0,
            voiced: 0,
            zeros: 0,
            told: false,
            words: false,
            since: now,
            hinted: false,
            caption: String::new(),
            caption_at: now,
        }
    }

    /// 喂一块 40 毫秒的峰值（0..1）。
    pub fn level(&mut self, peak: f32) {
        let peak = if peak.is_finite() { peak.max(0.0) } else { 0.0 };
        self.now = peak.max(self.now * 0.8);
        self.loudest = self.loudest.max(peak);
        if peak >= VOICE {
            self.voiced += 1;
        }
        self.zeros = if peak < SILENT { self.zeros + 1 } else { 0 };
    }

    /// 此刻有说话那么响。
    pub fn voice(&self) -> bool {
        self.now >= VOICE
    }

    /// 此刻是数字静音。
    pub fn silent(&self) -> bool {
        self.now < SILENT
    }

    /// 平滑后的当前响度。
    pub fn current(&self) -> f32 {
        self.now
    }

    /// 当前的音量条。
    pub fn volume(&self) -> String {
        meter(self.now)
    }

    /// 一行实况（可选「已暂停」前缀 + 音量 + 最近听到的字）。
    pub fn live(&self, paused: bool) -> String {
        let said = if self.caption.is_empty() {
            String::new()
        } else {
            format!(" 听到：{}", tail(&self.caption, 36))
        };
        // 数字静音连续超过 10 块（0.4 秒），条直接归零，别让缓降掩盖“没信号了”
        let level = if self.zeros > 10 { 0.0 } else { self.now };
        format!("{}音量 {}{}", if paused { "‖ 已暂停  " } else { "" }, meter(level), said)
    }

    /// 来了一段辨认文字：拼到字幕里，并把丢话检测清零重新计时。
    pub fn heard(&mut self, text: &str, now: Instant) {
        self.caption += text;
        self.caption_at = now;
        self.since = now;
        self.words = true;
        self.hinted = false;
        self.voiced = 0;
        self.loudest = 0.0;
        self.told = false;
    }

    /// 停顿够久就把攒下的字幕交出去（拿去显示或送模型）。
    pub fn caption(&mut self, now: Instant) -> Option<String> {
        if self.caption.is_empty() || now.saturating_duration_since(self.caption_at) < CAPTION_GAP {
            return None;
        }
        let said = std::mem::take(&mut self.caption);
        let said = said.trim_matches(|c: char| !c.is_alphanumeric());
        if said.is_empty() {
            None
        } else {
            Some(said.to_string())
        }
    }

    /// 这一次等待是否该给个提示（每次等待最多一条）。
    pub fn hint(&mut self, now: Instant) -> Option<Hint> {
        if self.words && self.zeros >= 250 && !std::mem::replace(&mut self.told, true) {
            return Some(Hint::Muted);
        }
        let wait = if self.hinted { NEXT_HINT } else { FIRST_HINT };
        if now.saturating_duration_since(self.since) < wait {
            return None;
        }
        let h = match self.loudest {
            _ if self.words => (self.voiced >= 250).then_some(Hint::Unheard),
            l if l < SILENT => Some(Hint::Silent),
            l if l < VOICE => Some(Hint::Quiet),
            _ => (self.voiced >= 50).then_some(Hint::Unheard),
        }?;
        self.since = now;
        self.hinted = true;
        self.voiced = 0;
        Some(h)
    }
}

fn tail(s: &str, n: usize) -> String {
    let count = s.chars().count();
    if count <= n {
        s.to_string()
    } else {
        s.chars().skip(count - n).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[test]
    fn speech_moves_the_meter_and_decays_when_quiet_10_of_10() {
        let t = Instant::now();
        let mut m = Meter::new(t);
        let peaks = [0.008f32, 0.012, 0.02, 0.03, 0.05, 0.08, 0.12, 0.2, 0.35, 0.6];
        for (i, &p) in peaks.iter().enumerate() {
            // 每句之前先静 30 块（1.2 秒），让上一句的缓降落到底
            for _ in 0..30 {
                m.level(0.0);
            }
            assert!(!m.voice(), "静音时不该显示在说话");
            m.level(p);
            assert!(m.voice(), "第 {i} 句一开口就要有响应");
            let cells = bar(m.current()).matches('#').count();
            assert!(cells >= 1 && cells <= CELLS as usize);
            assert!(meter(m.current()).contains("dB"));
            if i > 0 {
                assert!(m.current() >= peaks[i - 1] * 0.5, "更响的一句条不会变短");
            }
        }
        // 没声音了：缓降，每块乘 0.8，最终回 0
        let loud = m.current();
        m.level(0.0);
        assert!((m.current() - loud * 0.8).abs() < 1e-6);
        for _ in 0..80 {
            m.level(0.0);
        }
        assert!(!m.voice() && m.silent());
        assert_eq!(m.volume(), meter(0.0));
    }

    #[test]
    fn quiet_or_muted_room_never_moves_the_meter() {
        // 完全静音与底噪 0.00001：始终不出现「说话」、条一直归零、没有字幕
        for noise in [0.0f32, 0.00001] {
            let t = Instant::now();
            let mut m = Meter::new(t);
            for i in 0..500 {
                m.level(noise);
                assert!(!m.voice(), "静音/底噪不该判成说话 ({i})");
                assert!(m.current() < SILENT, "条不该大于静音 ({i})");
            }
            assert!(m.volume().contains("静音"));
            assert_eq!(bar(m.current()), "[------------]");
            assert_eq!(m.caption(t + secs(5)), None);
            assert!(m.live(false).contains("静音"));
            // 6 秒时给一条「没声音」，给完清掉
            assert_eq!(m.hint(t + secs(6)), Some(Hint::Silent));
            assert_eq!(m.hint(t + secs(7)), None, "提示不刷屏");
        }
    }

    #[test]
    fn lost_speech_three_cases_reported_3_of_3() {
        let t = Instant::now();
        // ① 一点声音都没有
        let mut a = Meter::new(t);
        for _ in 0..150 {
            a.level(0.0);
        }
        assert_eq!(a.hint(t + secs(3)), None, "还没等够");
        assert_eq!(a.hint(t + secs(6)), Some(Hint::Silent));
        assert_eq!(a.hint(t + secs(10)), None);
        // ② 有声音但太小（低于人声线、高于静音线）
        let mut b = Meter::new(t);
        for _ in 0..150 {
            b.level(0.004);
        }
        assert_eq!(b.hint(t + secs(6)), Some(Hint::Quiet));
        // ③ 够响、持续，但一个字都没出来
        let mut c = Meter::new(t);
        for _ in 0..60 {
            c.level(0.2);
        }
        assert_eq!(c.hint(t + secs(6)), Some(Hint::Unheard));
        assert_eq!(c.hint(t + secs(7)), None);
        // ④ 之前出过字，然后连底噪都没了（中途被静音/拔掉）
        let mut d = Meter::new(t);
        d.level(0.2);
        d.heard("打开", t + secs(1));
        for _ in 0..250 {
            d.level(0.0);
        }
        assert_eq!(d.hint(t + secs(2)), Some(Hint::Muted));
        // 每个提示都有人话
        for h in [Hint::Silent, Hint::Quiet, Hint::Unheard, Hint::Muted] {
            assert!(!h.words().is_empty() && h.words().chars().count() < 40);
        }
    }

    #[test]
    fn words_reset_the_wait_and_caption_waits_for_a_pause() {
        let t = Instant::now();
        let mut m = Meter::new(t);
        for _ in 0..100 {
            m.level(0.3);
        }
        m.heard("打开", t + secs(5));
        m.heard("记事本", t + secs(6));
        assert_eq!(m.hint(t + secs(7)), None, "有字了就不再催");
        assert_eq!(m.caption(t + secs(6)), None, "才说完不算停");
        assert_eq!(m.caption(t + secs(8)).unwrap(), "打开记事本");
        assert_eq!(m.caption(t + secs(9)), None, "交出去就清空");
        // 只有标点的「字」交出去时为空
        m.heard(" 。", t + secs(9));
        assert_eq!(m.caption(t + secs(11)), None);
        // 实况行只留尾巴 36 字
        let long = "一".repeat(60);
        m.heard(&long, t + secs(12));
        let line = m.live(true);
        assert!(line.starts_with("‖ 已暂停"), "{line}");
        assert!(line.contains("音量"));
        assert!(line.chars().filter(|c| *c == '一').count() == 36);
        // 一直有声音没字：第一次等 6 秒就报，之后要隔 30 秒才再报
        let mut e = Meter::new(t);
        e.heard("你好", t);
        for _ in 0..250 {
            e.level(0.3);
        }
        assert_eq!(e.hint(t + secs(6)), Some(Hint::Unheard));
        for _ in 0..250 {
            e.level(0.3);
        }
        assert_eq!(e.hint(t + secs(20)), None, "30 秒间隔内不刷屏");
        assert_eq!(e.hint(t + secs(37)), Some(Hint::Unheard), "满 30 秒后可以再报");
    }
}
