//! laps.rs — T-024 单次任务六段耗时（学 SayHand laps.rs 的思路自研，不抄代码）。
//!
//! 一次从开口到执行完的链路按顺序打五个点，得到六个数，写进一行日志：
//!   唤醒（开始 → 唤醒确认）→ 听写（→ 最终稿）→ 首字（→ 屏上第一次出字）
//!   → 首动作（→ 第一动作发出）→ 执行（→ 全部完成）；总 = 起点到终点。
//! 五段相加与实测总差不超过 50 毫秒（同一时钟取点，只会因取整差 1–2 毫秒）。

#![allow(dead_code)]

use crate::logging::{Channel, Logger};
use std::time::Instant;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// 唤醒确认（含按键/唤醒词命中）。
    Wake,
    /// 最终稿就绪。
    Listen,
    /// 屏上第一次出字。
    FirstWord,
    /// 第一个动作发出。
    FirstAction,
    /// 全部执行完。
    Execute,
}

impl Phase {
    fn idx(self) -> usize {
        match self {
            Phase::Wake => 1,
            Phase::Listen => 2,
            Phase::FirstWord => 3,
            Phase::FirstAction => 4,
            Phase::Execute => 5,
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Phase::Wake => "唤醒",
            Phase::Listen => "听写",
            Phase::FirstWord => "首字",
            Phase::FirstAction => "首动作",
            Phase::Execute => "执行",
        }
    }
}

pub const SEGMENTS: [&str; 6] = ["wake_ms", "listen_ms", "first_word_ms", "first_action_ms", "execute_ms", "total_ms"];

/// 六段耗时的记录器。时间点全部来自同一个单调时钟，可注入 `now` 以便离线测试。
pub struct Laps {
    start: Instant,
    at: [Option<Instant>; 6],
}

impl Laps {
    pub fn new(start: Instant) -> Self {
        Self {
            start,
            at: [Some(start), None, None, None, None, None],
        }
    }

    /// 记下某阶段的完成时刻。重复记取第一次；乱序不报错（那一段按 0 计）。
    pub fn mark(&mut self, p: Phase, now: Instant) {
        let i = p.idx();
        if self.at[i].is_none() {
            self.at[i] = Some(now.max(self.start));
        }
    }

    /// 是否已经到终点（执行完）。
    pub fn done(&self) -> bool {
        self.at[5].is_some()
    }

    /// 六段毫秒数：相邻两点之差；尚未到达的点按上一个已到达点算（该段记 0）。
    /// 没到终点返回 None。
    pub fn parts(&self) -> Option<[u64; 6]> {
        let end = self.at[5]?;
        let mut chain: Vec<Instant> = vec![self.start];
        let mut last = self.start;
        for slot in &self.at[1..6] {
            let t = slot.unwrap_or(last);
            let t = t.max(last); // 时间倒流时按 0 段处理
            chain.push(t);
            last = t;
        }
        let mut out = [0u64; 6];
        for i in 0..5 {
            out[i] = chain[i + 1].saturating_duration_since(chain[i]).as_millis() as u64;
        }
        out[5] = end.saturating_duration_since(self.start).as_millis() as u64;
        Some(out)
    }

    /// 写进日志的一行：`laps task=... wake_ms=.. ... total_ms=..`。没到终点不写。
    pub fn log_line(&self, log: &Logger, task: &str) -> Option<String> {
        let p = self.parts()?;
        Some(write_log(log, task, p))
    }
}

/// 用现成的六段毫秒数写一行 `laps` 日志（与 `Laps::log_line` 同一格式）。
/// T-041：主循环按传入的毫秒时钟自己打点，到终点时用这个落盘。
pub fn write_log(log: &Logger, task: &str, p: [u64; 6]) -> String {
    let line = format!(
        "laps task={} {}={} {}={} {}={} {}={} {}={} {}={}",
        sanitize(task),
        SEGMENTS[0], p[0],
        SEGMENTS[1], p[1],
        SEGMENTS[2], p[2],
        SEGMENTS[3], p[3],
        SEGMENTS[4], p[4],
        SEGMENTS[5], p[5],
    );
    let _ = log.log(Channel::Ai, &line);
    line
}

fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_whitespace() || c.is_control() { '_' } else { c })
        .collect()
}

/// 各段之和与总时长的差（毫秒绝对值）。
pub fn drift_ms(parts: [u64; 6]) -> u64 {
    let sum: u64 = parts[0..5].iter().sum();
    sum.abs_diff(parts[5])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn six_segments_add_up_to_total_within_50ms() {
        let t0 = Instant::now();
        let mut l = Laps::new(t0);
        l.mark(Phase::Wake, t0 + ms(420));
        l.mark(Phase::Listen, t0 + ms(420 + 1850));
        l.mark(Phase::FirstWord, t0 + ms(420 + 1850 + 180));
        l.mark(Phase::FirstAction, t0 + ms(420 + 1850 + 180 + 310));
        l.mark(Phase::Execute, t0 + ms(420 + 1850 + 180 + 310 + 2400));
        let p = l.parts().unwrap();
        assert_eq!(p, [420, 1850, 180, 310, 2400, 5160]);
        assert_eq!(p[0..5].iter().sum::<u64>(), p[5]);
        assert!(drift_ms(p) <= 50);
        assert!(l.done());
    }

    #[test]
    fn interleaved_and_missing_marks_still_add_up() {
        let t0 = Instant::now();
        // 首字可能早于最终稿：乱序标记，模块按已到达的前一点补 0 段，和不破
        let mut l = Laps::new(t0);
        l.mark(Phase::Wake, t0 + ms(100));
        l.mark(Phase::FirstWord, t0 + ms(900));
        l.mark(Phase::Listen, t0 + ms(800)); // 晚到且更早，按 0 段
        l.mark(Phase::FirstAction, t0 + ms(1000));
        l.mark(Phase::Execute, t0 + ms(1300));
        let p = l.parts().unwrap();
        assert_eq!(p[5], 1300);
        assert_eq!(p[0..5].iter().sum::<u64>(), p[5], "乱序标记也要相加等于总");
        assert_eq!((p[0], p[1], p[2]), (100, 700, 100), "晚到且更早的点被前一点夹齐，不倒退");
        // 未到终点不输出
        let mut l2 = Laps::new(t0);
        l2.mark(Phase::Wake, t0 + ms(50));
        assert!(l2.parts().is_none() && !l2.done());
    }

    #[test]
    fn jitter_within_50ms_passes_and_log_line_has_six_numbers() {
        for jitter in [0u64, 1, 3, 7, 15, 49] {
            let t0 = Instant::now();
            let mut l = Laps::new(t0);
            // 每段各自按真实时间取点，另加 0..jitter 的取整抖动
            let (w, li, fw, fa, ex) = (300 + jitter, 900, 120, 80 + jitter, 1500);
            l.mark(Phase::Wake, t0 + ms(w));
            l.mark(Phase::Listen, t0 + ms(w + li));
            l.mark(Phase::FirstWord, t0 + ms(w + li + fw));
            l.mark(Phase::FirstAction, t0 + ms(w + li + fw + fa));
            l.mark(Phase::Execute, t0 + ms(w + li + fw + fa + ex));
            let p = l.parts().unwrap();
            assert!(drift_ms(p) <= 50, "{p:?}");
        }
        let dir = std::env::temp_dir().join(format!("handeye_laps_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let log = Logger::init(&dir).unwrap();
        let t0 = Instant::now();
        let mut l = Laps::new(t0);
        for (p, d) in [
            (Phase::Wake, 100),
            (Phase::Listen, 500),
            (Phase::FirstWord, 50),
            (Phase::FirstAction, 40),
            (Phase::Execute, 900),
        ] {
            l.mark(p, t0 + ms(d));
        }
        let line = l.log_line(&log, "打开记事本").unwrap();
        for key in SEGMENTS {
            assert!(line.contains(key), "{line}");
        }
        let text = std::fs::read_to_string(log.path(Channel::Ai)).unwrap();
        assert!(text.contains("laps task=打开记事本"));
    }
}
