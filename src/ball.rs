//! ball.rs — the top little ball's state model and click routing (T-011).
//!
//! Pure logic (unit-testable, no Win32): five states idle / listening / executing /
//! confirm-pending / done, the label & color for each, and where a click lands:
//!   * idle / listening / done: left click opens the type box, right click opens settings;
//!   * executing: right side is the stop button, shows the task name;
//!   * confirm-pending: left is cancel, right is confirm (high-risk actions wait here).
//!
//! The actual layered window lives in `overlay.rs`; it only paints what this model says.

#![allow(dead_code)]

use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BallState {
    Idle,
    Listening,
    Executing,
    ConfirmPending,
    Done,
}

impl BallState {
    pub const ALL: [BallState; 5] = [
        BallState::Idle,
        BallState::Listening,
        BallState::Executing,
        BallState::ConfirmPending,
        BallState::Done,
    ];

    pub fn name(self) -> &'static str {
        match self {
            BallState::Idle => "idle",
            BallState::Listening => "listening",
            BallState::Executing => "executing",
            BallState::ConfirmPending => "confirm_pending",
            BallState::Done => "done",
        }
    }

    /// Ball color (RGB) per state.
    pub fn color(self) -> [u8; 3] {
        match self {
            BallState::Idle => [120, 124, 132],
            BallState::Listening => [37, 99, 235],
            BallState::Executing => [22, 163, 74],
            BallState::ConfirmPending => [217, 119, 6],
            BallState::Done => [22, 163, 74],
        }
    }

    /// 画面上的小图标姿态（纯数据，绘制层按它选形状）。
    pub fn pose(self) -> &'static str {
        match self {
            BallState::Idle => "rest",
            BallState::Listening => "hear",
            BallState::Executing => "work",
            BallState::ConfirmPending => "ask",
            BallState::Done => "ok",
        }
    }

    /// 状态条上的文案（人话，T-034）：五态各一句。
    pub fn caption(self) -> &'static str {
        match self {
            BallState::Idle => "待命：按热键说话",
            BallState::Listening => "在听，请说",
            BallState::Executing => "正在做",
            BallState::ConfirmPending => "等你确认",
            BallState::Done => "好了",
        }
    }

    /// 指针动画（T-034）：按毫秒算的小圆点左右偏移与半径（周期随状态不同）。
    pub fn pointer_anim(self, t_ms: u64) -> (i32, u8) {
        let period: u64 = match self {
            BallState::Idle => 2400,
            BallState::Listening => 900,
            BallState::Executing => 700,
            BallState::ConfirmPending => 1200,
            BallState::Done => 600,
        };
        let phase = (t_ms % period) as f64 / period as f64;
        let s = (phase * std::f64::consts::TAU).sin();
        match self {
            BallState::Idle => ((s * 1.5).round() as i32, 3),
            BallState::Listening => ((s * 3.0).round() as i32, 4 + (phase * 2.0) as u8),
            BallState::Executing => ((s * 2.0).round() as i32, 4),
            BallState::ConfirmPending => ((s * 2.0).round() as i32, 5),
            BallState::Done => (0, 4),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BallClick {
    None,
    TypeInput,
    OpenSettings,
    Stop,
    Cancel,
    Confirm,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
}

impl Rect {
    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.x0 && x < self.x1 && y >= self.y0 && y < self.y1
    }
}

pub const WINDOW_W: i32 = 260;
pub const WINDOW_H: i32 = 48;
pub const DONE_LINGER: Duration = Duration::from_secs(2);

pub struct BallModel {
    state: BallState,
    detail: String,
    done_at: Option<Instant>,
}

impl Default for BallModel {
    fn default() -> Self {
        Self::new()
    }
}

impl BallModel {
    pub fn new() -> Self {
        Self {
            state: BallState::Idle,
            detail: String::new(),
            done_at: None,
        }
    }

    pub fn state(&self) -> BallState {
        self.state
    }

    pub fn detail(&self) -> &str {
        &self.detail
    }

    fn clip(s: &str, max_chars: usize) -> String {
        let t: String = s.chars().filter(|c| !c.is_control()).collect();
        let t = t.trim();
        if t.chars().count() <= max_chars {
            t.to_string()
        } else {
            let mut o: String = t.chars().take(max_chars).collect();
            o.push('…');
            o
        }
    }

    /// New utterance: go to listening; show a short task label.
    pub fn on_utterance(&mut self, text: &str) {
        self.state = BallState::Listening;
        self.detail = Self::clip(text, 12);
        self.done_at = None;
    }

    /// First step started: executing; the label is the task name (neutral).
    pub fn on_step(&mut self, label: &str) {
        if self.state == BallState::ConfirmPending {
            return;
        }
        self.state = BallState::Executing;
        if !label.trim().is_empty() {
            self.detail = Self::clip(label, 12);
        }
        self.done_at = None;
    }

    /// High-risk step: wait for a human; show what is being asked.
    pub fn on_confirm(&mut self, what: &str) {
        self.state = BallState::ConfirmPending;
        self.detail = Self::clip(what, 10);
        self.done_at = None;
    }

    /// 一句短暂提示（如「设置已更新，请再说一次」）：停在待命，只换状态条上的字；
    /// 正在听的时候提示不打断「在听」状态（T-041 丢话提示）。
    pub fn on_notice(&mut self, text: &str) {
        if self.state != BallState::Listening {
            self.state = BallState::Idle;
        }
        self.detail = Self::clip(text, 20);
        self.done_at = None;
    }

    pub fn on_done(&mut self, now: Instant) {
        self.state = BallState::Done;
        self.done_at = Some(now);
    }

    pub fn on_cancel(&mut self) {
        self.state = BallState::Idle;
        self.detail.clear();
        self.done_at = None;
    }

    /// Done fades back to idle after a short linger.
    pub fn tick(&mut self, now: Instant) {
        if self.state == BallState::Done {
            if let Some(t) = self.done_at {
                if now.duration_since(t) >= DONE_LINGER {
                    self.state = BallState::Idle;
                    self.detail.clear();
                    self.done_at = None;
                }
            }
        }
    }

    /// Button rectangles for the current state: (rect, click, label).
    pub fn buttons(&self, w: i32, h: i32) -> Vec<(Rect, BallClick, &'static str)> {
        match self.state {
            BallState::Executing => vec![(
                Rect {
                    x0: w - 72,
                    y0: 6,
                    x1: w - 8,
                    y1: h - 6,
                },
                BallClick::Stop,
                "停止",
            )],
            BallState::ConfirmPending => vec![
                (
                    Rect {
                        x0: 8,
                        y0: 6,
                        x1: w / 2 - 4,
                        y1: h - 6,
                    },
                    BallClick::Cancel,
                    "取消",
                ),
                (
                    Rect {
                        x0: w / 2 + 4,
                        y0: 6,
                        x1: w - 8,
                        y1: h - 6,
                    },
                    BallClick::Confirm,
                    "确认",
                ),
            ],
            _ => Vec::new(),
        }
    }

    /// Where a click at (x, y) inside the window (w, h) lands.
    pub fn on_click(&self, right_button: bool, x: i32, y: i32, w: i32, h: i32) -> BallClick {
        for (rect, action, _) in self.buttons(w, h) {
            if rect.contains(x, y) {
                return action;
            }
        }
        match self.state {
            BallState::Executing | BallState::ConfirmPending => BallClick::None,
            _ => {
                if right_button {
                    BallClick::OpenSettings
                } else {
                    BallClick::TypeInput
                }
            }
        }
    }

    /// 状态条上最终显示的一行：有细节显示细节，没有就显示状态名（空态另给一句文案）。
    pub fn status_line(&self) -> String {
        if self.detail.is_empty() {
            self.state.caption().to_string()
        } else {
            self.detail.clone()
        }
    }

    /// Text shown next to the ball (state name or current detail), neutral wording.
    pub fn label(&self) -> String {
        if self.detail.is_empty() {
            match self.state {
                BallState::Idle => "待命".to_string(),
                BallState::Listening => "聆听中".to_string(),
                BallState::Executing => "执行中".to_string(),
                BallState::ConfirmPending => "待确认".to_string(),
                BallState::Done => "完成".to_string(),
            }
        } else {
            self.detail.clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn five_states_have_label_and_color() {
        for st in BallState::ALL {
            let c = st.color();
            assert!(c[0] > 0 || c[1] > 0 || c[2] > 0);
            assert!(!st.name().is_empty());
        }
        assert_eq!(BallState::ALL.len(), 5);
    }

    #[test]
    fn state_transitions_cover_all_five() {
        let mut m = BallModel::new();
        assert_eq!(m.state(), BallState::Idle);
        assert_eq!(m.label(), "待命");
        m.on_utterance("打开设置");
        assert_eq!(m.state(), BallState::Listening);
        m.on_step("点击 确定");
        assert_eq!(m.state(), BallState::Executing);
        m.on_confirm("发送");
        assert_eq!(m.state(), BallState::ConfirmPending);
        // a pending confirm is not overwritten by more steps
        m.on_step("别的");
        assert_eq!(m.state(), BallState::ConfirmPending);
        m.on_done(Instant::now());
        assert_eq!(m.state(), BallState::Done);
        // done fades back to idle
        m.tick(Instant::now() + DONE_LINGER + Duration::from_millis(1));
        assert_eq!(m.state(), BallState::Idle);
        m.on_utterance("x");
        m.on_cancel();
        assert_eq!(m.state(), BallState::Idle);
        assert!(m.detail().is_empty());
    }

    #[test]
    fn click_routing_per_state() {
        let mut m = BallModel::new();
        // idle: left = type input, right = settings
        assert_eq!(m.on_click(false, 10, 10, WINDOW_W, WINDOW_H), BallClick::TypeInput);
        assert_eq!(m.on_click(true, 10, 10, WINDOW_W, WINDOW_H), BallClick::OpenSettings);
        // listening keeps the same routes
        m.on_utterance("hi");
        assert_eq!(m.on_click(false, 10, 10, WINDOW_W, WINDOW_H), BallClick::TypeInput);
        // executing: right side stops, elsewhere nothing
        m.on_step("t");
        assert_eq!(m.on_click(false, WINDOW_W - 20, 20, WINDOW_W, WINDOW_H), BallClick::Stop);
        assert_eq!(m.on_click(false, 20, 20, WINDOW_W, WINDOW_H), BallClick::None);
        // confirm: left cancels, right confirms
        m.on_confirm("发送");
        assert_eq!(m.on_click(false, 20, 20, WINDOW_W, WINDOW_H), BallClick::Cancel);
        assert_eq!(m.on_click(false, WINDOW_W - 20, 20, WINDOW_W, WINDOW_H), BallClick::Confirm);
        // done: left/right route as idle
        m.on_done(Instant::now());
        assert_eq!(m.on_click(false, 20, 20, WINDOW_W, WINDOW_H), BallClick::TypeInput);
    }

    #[test]
    fn five_states_have_screen_and_words_5_of_5() {
        // 五态各有一套「画面」（颜色 + 姿态 + 指针动画）和「文案」（状态名 + 状态条一句话）。
        let mut colors: Vec<[u8; 3]> = Vec::new();
        let mut captions: Vec<&'static str> = Vec::new();
        let mut poses: Vec<&'static str> = Vec::new();
        let mut ok = 0usize;
        for st in BallState::ALL {
            let c = st.color();
            let cap = st.caption();
            let pose = st.pose();
            let name = st.name();
            let (dx0, r0) = st.pointer_anim(0);
            let (dx1, r1) = st.pointer_anim(200);
            if c[0] > 0 || c[1] > 0 || c[2] > 0
                && !cap.is_empty()
                && !pose.is_empty()
                && !name.is_empty()
                && r0 >= 1
                && r1 >= 1
                && (dx0 != dx1 || r0 != r1 || st == BallState::Done)
            {
                ok += 1;
            }
            colors.push(c);
            captions.push(cap);
            poses.push(pose);
        }
        // 文案五句各不相同
        captions.sort();
        captions.dedup();
        assert_eq!(captions.len(), 5, "five distinct captions");
        poses.sort();
        poses.dedup();
        assert_eq!(poses.len(), 5, "five distinct poses");
        colors.sort();
        colors.dedup();
        assert_eq!(colors.len(), 4, "same colour only for executing/done, others distinct");
        assert_eq!(ok, 5, "five states each with screen + words 5/5");

        let mut m = BallModel::new();
        assert_eq!(m.status_line(), BallState::Idle.caption());
        m.on_utterance("打开设置");
        assert_eq!(m.status_line(), "打开设置");
        m.on_step("点击 确定");
        assert_eq!(m.status_line(), "点击 确定");
    }

    #[test]
    fn state_switch_within_100ms_10_of_10() {
        let mut worst = Duration::ZERO;
        let mut slow = 0usize;
        for _ in 0..10 {
            let mut m = BallModel::new();
            for (step, act) in [
                ("listening", 0u8),
                ("executing", 1),
                ("confirm", 2),
                ("done", 3),
                ("idle", 4),
            ] {
                let t0 = Instant::now();
                match act {
                    0 => m.on_utterance("做点事"),
                    1 => m.on_step("点击 确定"),
                    2 => m.on_confirm("发送"),
                    3 => m.on_done(Instant::now()),
                    _ => m.on_cancel(),
                }
                let took = t0.elapsed();
                worst = worst.max(took);
                if took > Duration::from_millis(100) {
                    slow += 1;
                }
                let _ = step;
            }
        }
        println!("BALL_SWITCH worst_ms={}", worst.as_millis());
        assert_eq!(slow, 0, "10 rounds x 5 switches, every switch must be within 100 ms");
    }

    #[test]
    fn detail_is_clipped_and_control_chars_removed() {
        let mut m = BallModel::new();
        m.on_utterance("一二三\n四五六七八九十十一十二十三");
        assert!(m.detail().chars().count() <= 13);
        assert!(!m.detail().contains('\n'));
    }
}
