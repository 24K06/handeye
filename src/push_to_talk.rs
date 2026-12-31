//! push_to_talk.rs — hold-to-talk gating (T-012).
//!
//! Learned from SayHand's push-to-talk approach: audio is only sent while the hotkey is held;
//! the moment the key goes up nothing more is sent (no tail). In continuous mode nothing is
//! sent unless the utterance is addressed to the assistant or answers a pending confirmation.
//! Idle (nobody holding the key, nothing addressed) never uploads audio.

#![allow(dead_code)]

use crate::phrases;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListenMode {
    /// Hold the hotkey (default F8) while speaking.
    HoldToTalk,
    /// Microphone is always open; only addressed speech is uploaded.
    Continuous,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PttConfig {
    pub mode: ListenMode,
    /// Hotkey name as written in settings.toml, e.g. "F8", "RCtrl", "Mouse4", "F8+Ctrl".
    pub hotkey: String,
}

impl Default for PttConfig {
    fn default() -> Self {
        Self {
            mode: ListenMode::HoldToTalk,
            hotkey: "F8".to_string(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PttStats {
    pub frames_seen: u64,
    pub frames_sent: u64,
    pub downloads: u64,
    pub releases: u64,
}

/// The gate that decides which audio frames leave the machine.
pub struct Ptt {
    mode: ListenMode,
    held: bool,
    pending_confirm: bool,
    pub stats: PttStats,
}

impl Ptt {
    pub fn new(mode: ListenMode) -> Self {
        Self {
            mode,
            held: false,
            pending_confirm: false,
            stats: PttStats::default(),
        }
    }

    pub fn mode(&self) -> ListenMode {
        self.mode
    }

    pub fn is_held(&self) -> bool {
        self.held
    }

    /// The confirmation is pending: a bare "确认/取消" without a wake word counts as addressed.
    pub fn set_pending_confirm(&mut self, pending: bool) {
        self.pending_confirm = pending;
    }

    /// Hotkey state changed. In hold-to-talk this opens/closes the microphone gate right away.
    pub fn on_hotkey(&mut self, down: bool) {
        if down && !self.held {
            self.stats.downloads += 1;
        }
        if !down && self.held {
            self.stats.releases += 1;
        }
        self.held = down;
    }

    /// Offer one audio frame. Returns true when it may be sent.
    ///
    /// Hold-to-talk: only while the key is held; release stops sending immediately.
    /// Continuous: only when the gate was opened by an addressed utterance (see `mark_addressed`).
    pub fn offer_frame(&mut self, _now_ms: u64) -> bool {
        self.stats.frames_seen += 1;
        let send = match self.mode {
            ListenMode::HoldToTalk => self.held,
            ListenMode::Continuous => self.continuous_open(),
        };
        if send {
            self.stats.frames_sent += 1;
        }
        send
    }

    fn continuous_open(&self) -> bool {
        self.held
    }

    /// Continuous listening: a transcript arrived; decide if it is addressed to the assistant.
    /// Returns true when it should be acted on.
    pub fn on_transcript(&mut self, text: &str) -> bool {
        match self.mode {
            ListenMode::HoldToTalk => true,
            ListenMode::Continuous => {
                let ok = phrases::addressed(text, self.pending_confirm);
                if ok {
                    // open the gate for the follow-up words of this addressed utterance
                    self.held = true;
                }
                ok
            }
        }
    }

    /// Continuous listening: the addressed utterance is done (acted on or dropped).
    pub fn close_utterance(&mut self) {
        if self.mode == ListenMode::Continuous {
            self.held = false;
        }
    }

    /// 60 seconds of idle should never send anything.
    pub fn idle_60s_uploads(&self) -> u64 {
        self.stats.frames_sent
    }
}

/// Clear one-line hint for a microphone error; neutral wording, never contains credentials.
pub fn mic_error_hint(detail: &str) -> String {
    format!(
        "麦克风不可用（{}），请检查设备或换一个输入设备，可用 handeye mic 测音量",
        detail
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hold_to_talk_sends_only_while_held_10_of_10() {
        for round in 0..10u32 {
            let mut p = Ptt::new(ListenMode::HoldToTalk);
            let mut sent_before = 0u32;
            for i in 0..5 {
                if p.offer_frame(i * 100) {
                    sent_before += 1;
                }
            }
            assert_eq!(sent_before, 0, "round {}: sent before hold", round);
            p.on_hotkey(true);
            let mut during = 0u32;
            let hold_frames = 3 + (round % 5);
            for i in 0..hold_frames {
                if p.offer_frame(1000 + i as u64 * 100) {
                    during += 1;
                }
            }
            assert_eq!(during, hold_frames, "round {}: frames while held", round);
            p.on_hotkey(false);
            // the very next frame after release must not be sent
            for i in 0..5 {
                assert!(
                    !p.offer_frame(9000 + i * 100),
                    "round {}: sent after release",
                    round
                );
            }
            assert_eq!(p.stats.releases, 1);
            assert_eq!(p.stats.frames_sent, during as u64);
        }
    }

    #[test]
    fn idle_60s_uploads_zero() {
        // 60 s of frames at 100 ms tick while nobody holds the key.
        let mut p = Ptt::new(ListenMode::HoldToTalk);
        for i in 0..600u64 {
            assert!(!p.offer_frame(i * 100));
        }
        assert_eq!(p.idle_60s_uploads(), 0);
        // and in continuous mode, idle without an addressed utterance is also silent
        let mut c = Ptt::new(ListenMode::Continuous);
        for i in 0..600u64 {
            assert!(!c.offer_frame(i * 100));
        }
        assert_eq!(c.idle_60s_uploads(), 0);
    }

    #[test]
    fn continuous_mode_ignores_bystanders_and_opens_only_for_addressed() {
        let bystanders = [
            "今天天气不错",
            "帮我把门关上",
            "这个多少钱",
            "坐地铁去吧",
            "晚上吃什么",
            "把灯开一下",
            "你吃饭了吗",
            "这个文件放哪",
            "明天开会",
            "声音大一点",
        ];
        let mut p = Ptt::new(ListenMode::Continuous);
        for b in bystanders {
            assert!(!p.on_transcript(b), "bystander acted on: {}", b);
            assert!(!p.offer_frame(0), "audio sent for bystander: {}", b);
        }
        assert_eq!(p.stats.frames_sent, 0);
        assert!(p.on_transcript("小眼，打开设置"));
        assert!(p.offer_frame(100));
        p.close_utterance();
        assert!(!p.offer_frame(200));
    }

    #[test]
    fn continuous_pending_confirm_accepts_bare_reply() {
        let mut p = Ptt::new(ListenMode::Continuous);
        p.set_pending_confirm(true);
        assert!(p.on_transcript("确认"));
        assert!(!p.on_transcript("今天天气不错"));
    }

    #[test]
    fn mic_error_hint_is_neutral_and_names_the_command() {
        let h = mic_error_hint("waveInOpen rc=2");
        assert!(h.contains("麦克风不可用"));
        assert!(h.contains("handeye mic"));
        assert!(!h.contains("sk-"));
    }
}
