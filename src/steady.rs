//! steady.rs — main-loop steady rules (T-032): screen-still wait, re-look, confirm expiry,
//! retry cap, model quiet timeout, look-back history and idle clear.
//!
//! All time values are plain milliseconds passed in by the caller, so every rule here can be
//! checked offline with a fake clock (no sleeps, no real timers).
//!
//! Reference note: these rules (wait for a still screen, look again, 60 s confirm, 30 retries
//! per minute, 2 h / 8 look-back entries, 180 s idle clear) were only *learned* from SayHand;
//! no code was copied from it.

#![allow(dead_code)]

use std::collections::VecDeque;

/// How long the screen must stay unchanged to count as still.
pub const STILL_MS: u64 = 1_500;
/// How long we wait for a still screen before giving up (it keeps changing).
pub const STILL_MOST_MS: u64 = 6_000;
/// How soon after a finished step the automatic re-look happens.
pub const RELOOK_MS: u64 = 800;
/// After the automatic re-look, how many more looks are allowed when it is still wrong.
pub const RELOOK_EXTRA: u32 = 2;
/// A pending high-risk confirmation older than this is void.
pub const CONFIRM_FRESH_MS: u64 = 60_000;
/// At most this many retries inside one window.
pub const RETRY_MOST: u32 = 30;
/// Sliding window for retry counting.
pub const RETRY_WINDOW_MS: u64 = 60_000;
/// Model producing no bytes for this long is a timeout.
pub const QUIET_MS: u64 = 12_000;
/// While the model is thinking (thinking deltas seen) the limit relaxes to this.
pub const QUIET_THINK_MS: u64 = 60_000;
/// Look-back keeps entries for 2 hours.
pub const EARLIER_FOR_MS: u64 = 2 * 60 * 60 * 1_000;
/// Look-back keeps at most this many entries.
pub const EARLIER_MOST: usize = 8;
/// No activity for this long triggers an idle clear.
pub const IDLE_CLEAR_MS: u64 = 180_000;

/// What the user is told when a task is stopped (retry cap / timeout give-up).
pub const STOP_TEXT: &str = "已停止当前任务";

/// Tunable steady settings; defaults match the numbers above and settings.toml `[steady]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SteadyConfig {
    pub still_ms: u64,
    pub still_most_ms: u64,
    pub relook_ms: u64,
    pub relook_extra: u32,
    pub confirm_fresh_ms: u64,
    pub retry_most: u32,
    pub retry_window_ms: u64,
    pub quiet_ms: u64,
    pub quiet_think_ms: u64,
    pub earlier_for_ms: u64,
    pub earlier_most: usize,
    pub idle_clear_ms: u64,
}

impl Default for SteadyConfig {
    fn default() -> Self {
        Self {
            still_ms: STILL_MS,
            still_most_ms: STILL_MOST_MS,
            relook_ms: RELOOK_MS,
            relook_extra: RELOOK_EXTRA,
            confirm_fresh_ms: CONFIRM_FRESH_MS,
            retry_most: RETRY_MOST,
            retry_window_ms: RETRY_WINDOW_MS,
            quiet_ms: QUIET_MS,
            quiet_think_ms: QUIET_THINK_MS,
            earlier_for_ms: EARLIER_FOR_MS,
            earlier_most: EARLIER_MOST,
            idle_clear_ms: IDLE_CLEAR_MS,
        }
    }
}

// ---------------------------------------------------------------------------
// 1. Waiting for a still screen
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stillness {
    /// The screen has been unchanged for `still_ms` — go on.
    Steady,
    /// Still changing (or not yet quiet long enough) — keep waiting.
    Waiting,
    /// Waited `still_most_ms` and it is still changing — stop waiting.
    GaveUp,
}

/// Judge the screen at `now_ms`: `last_change_ms` is when it last changed, `started_ms` is when
/// we started waiting.
pub fn still_at(cfg: &SteadyConfig, started_ms: u64, last_change_ms: u64, now_ms: u64) -> Stillness {
    if now_ms.saturating_sub(last_change_ms) >= cfg.still_ms {
        Stillness::Steady
    } else if now_ms.saturating_sub(started_ms) >= cfg.still_most_ms {
        Stillness::GaveUp
    } else {
        Stillness::Waiting
    }
}

/// Small helper: remembers when the wait began.
#[derive(Clone, Copy, Debug)]
pub struct StillWatch {
    pub started_ms: u64,
}

impl StillWatch {
    pub fn new(now_ms: u64) -> Self {
        Self { started_ms: now_ms }
    }

    pub fn poll(&self, cfg: &SteadyConfig, last_change_ms: u64, now_ms: u64) -> Stillness {
        still_at(cfg, self.started_ms, last_change_ms, now_ms)
    }
}

// ---------------------------------------------------------------------------
// 2. Re-look after a step finished
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LookNext {
    /// The screen is right now — stop looking.
    Done,
    /// Look again at this time (ms).
    LookAt(u64),
    /// Still wrong after the allowed looks — hand over to the human.
    HandOver,
}

/// Re-look state machine: one automatic look `relook_ms` after a finished step, then up to
/// `relook_extra` more looks if it is still wrong, then hand over to the human.
#[derive(Clone, Debug)]
pub struct Relooker {
    cfg: SteadyConfig,
    next_at: Option<u64>,
    /// Looks already taken (the first one is the automatic re-look).
    pub looks: u32,
    pub handed_over: bool,
}

impl Relooker {
    pub fn new(cfg: SteadyConfig) -> Self {
        Self { cfg, next_at: None, looks: 0, handed_over: false }
    }

    pub fn clear(&mut self) {
        self.next_at = None;
        self.looks = 0;
        self.handed_over = false;
    }

    /// A step finished at `now_ms`: schedule the first automatic look. Returns its time.
    pub fn after_step(&mut self, now_ms: u64) -> u64 {
        self.looks = 0;
        self.handed_over = false;
        let at = now_ms.saturating_add(self.cfg.relook_ms);
        self.next_at = Some(at);
        at
    }

    pub fn next_at(&self) -> Option<u64> {
        self.next_at
    }

    pub fn due(&self, now_ms: u64) -> bool {
        self.next_at.is_some_and(|t| now_ms >= t)
    }

    /// Take the due look: counts as one look and returns true when a look was due.
    pub fn take(&mut self) -> bool {
        if self.next_at.take().is_some() {
            self.looks += 1;
            true
        } else {
            false
        }
    }

    /// The look is done and the screen is `still_wrong` (or right). Decide what comes next.
    pub fn settle(&mut self, still_wrong: bool, now_ms: u64) -> LookNext {
        if !still_wrong {
            self.next_at = None;
            return LookNext::Done;
        }
        // The first look is the automatic one; after that only `relook_extra` more are allowed.
        let extra_used = self.looks.saturating_sub(1);
        if extra_used < self.cfg.relook_extra {
            let at = now_ms.saturating_add(self.cfg.relook_ms);
            self.next_at = Some(at);
            LookNext::LookAt(at)
        } else {
            self.next_at = None;
            self.handed_over = true;
            LookNext::HandOver
        }
    }
}

// ---------------------------------------------------------------------------
// 3. Confirm expiry + retry cap
// ---------------------------------------------------------------------------

/// A confirmation asked at `asked_ms` is void once `now_ms - asked_ms >= confirm_fresh_ms`.
pub fn confirm_expired(cfg: &SteadyConfig, asked_ms: u64, now_ms: u64) -> bool {
    now_ms.saturating_sub(asked_ms) >= cfg.confirm_fresh_ms
}

/// Sliding-window retry gate: at most `retry_most` retries inside `retry_window_ms`.
#[derive(Clone, Debug)]
pub struct RetryGate {
    most: u32,
    window_ms: u64,
    times: VecDeque<u64>,
}

impl RetryGate {
    pub fn new(cfg: &SteadyConfig) -> Self {
        Self { most: cfg.retry_most, window_ms: cfg.retry_window_ms, times: VecDeque::new() }
    }

    fn prune(&mut self, now_ms: u64) {
        while let Some(&t) = self.times.front() {
            if now_ms.saturating_sub(t) >= self.window_ms {
                self.times.pop_front();
            } else {
                break;
            }
        }
    }

    /// May we retry at `now_ms`? If yes, one slot is taken and true is returned; otherwise
    /// false (the caller must stop and tell the user).
    pub fn allow(&mut self, now_ms: u64) -> bool {
        self.prune(now_ms);
        if self.times.len() as u32 >= self.most {
            false
        } else {
            self.times.push_back(now_ms);
            true
        }
    }

    /// Retries used inside the window ending at `now_ms`.
    pub fn used_at(&self, now_ms: u64) -> u32 {
        self.times.iter().filter(|&&t| now_ms.saturating_sub(t) < self.window_ms).count() as u32
    }

    pub fn clear(&mut self) {
        self.times.clear();
    }
}

// ---------------------------------------------------------------------------
// 4. Idle clear
// ---------------------------------------------------------------------------

/// No event for `idle_clear_ms` → clear the scene.
pub fn idle_expired(cfg: &SteadyConfig, last_active_ms: u64, now_ms: u64) -> bool {
    now_ms.saturating_sub(last_active_ms) >= cfg.idle_clear_ms
}

// ---------------------------------------------------------------------------
// 5. Look-back history (2 hours, last 8)
// ---------------------------------------------------------------------------

/// Keeps the last `earlier_most` entries that are younger than `earlier_for_ms`.
#[derive(Clone, Debug)]
pub struct Earlier {
    for_ms: u64,
    most: usize,
    items: VecDeque<(u64, String)>,
}

impl Earlier {
    pub fn new(cfg: &SteadyConfig) -> Self {
        Self { for_ms: cfg.earlier_for_ms, most: cfg.earlier_most, items: VecDeque::new() }
    }

    /// Record one entry (a screen / a past task) at `now_ms`; old ones fall off.
    pub fn push(&mut self, now_ms: u64, what: impl Into<String>) {
        let for_ms = self.for_ms;
        self.items.retain(|(t, _)| now_ms.saturating_sub(*t) < for_ms);
        self.items.push_back((now_ms, what.into()));
        while self.items.len() > self.most {
            self.items.pop_front();
        }
    }

    /// Entries that can still be looked back at, oldest first.
    pub fn list(&self, now_ms: u64) -> Vec<(u64, String)> {
        self.items
            .iter()
            .filter(|(t, _)| now_ms.saturating_sub(*t) < self.for_ms)
            .cloned()
            .collect()
    }

    /// How many entries can still be looked back at.
    pub fn len(&self, now_ms: u64) -> usize {
        self.items.iter().filter(|(t, _)| now_ms.saturating_sub(*t) < self.for_ms).count()
    }

    /// Look back `back` entries from the newest (`0` = the newest one).
    pub fn get(&self, now_ms: u64, back: usize) -> Option<(u64, String)> {
        let live: Vec<&(u64, String)> = self
            .items
            .iter()
            .filter(|(t, _)| now_ms.saturating_sub(*t) < self.for_ms)
            .collect();
        live.len().checked_sub(1 + back).map(|i| live[i].clone())
    }

    pub fn clear(&mut self) {
        self.items.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn still_within_1500ms_and_give_up_after_6s_10_of_10() {
        let cfg = SteadyConfig::default();
        let mut steady_ok = 0;
        let mut give_up_ok = 0;
        for i in 0..10u64 {
            let started = 1_000 + i * 137;
            // Unchanged for 1.5 s → continue (1499 ms is still waiting).
            assert_eq!(still_at(&cfg, started, started, started + 1_499), Stillness::Waiting);
            if still_at(&cfg, started, started, started + 1_500) == Stillness::Steady {
                steady_ok += 1;
            }
            // Keeps changing: last change is always 100 ms ago → wait 6 s, then give up.
            let now = started + 6_000;
            assert_eq!(still_at(&cfg, started, now - 100, now - 1), Stillness::Waiting);
            if still_at(&cfg, started, now - 100, now) == Stillness::GaveUp {
                give_up_ok += 1;
            }
            // A screen that settled just before the 6 s mark still goes on.
            assert_eq!(still_at(&cfg, started, started + 5_000, started + 6_500), Stillness::Steady);
        }
        assert_eq!(steady_ok, 10, "1.5 s still → continue");
        assert_eq!(give_up_ok, 10, "6 s still changing → give up");
        let w = StillWatch::new(500);
        assert_eq!(w.poll(&cfg, 500, 1_999), Stillness::Waiting);
        assert_eq!(w.poll(&cfg, 500, 2_000), Stillness::Steady);
    }

    #[test]
    fn relook_first_within_800ms_then_at_most_two_more_then_handover_10_of_10() {
        let cfg = SteadyConfig::default();
        let mut first_ok = 0;
        let mut handover_ok = 0;
        for i in 0..10u64 {
            let mut r = Relooker::new(cfg);
            let t0 = 10_000 + i * 71;
            let at = r.after_step(t0);
            // Automatic look within 800 ms (exactly at +800, not earlier).
            assert_eq!(at, t0 + 800);
            assert!(!r.due(t0 + 799));
            if r.due(t0 + 800) && r.take() && r.looks == 1 {
                first_ok += 1;
            }
            // Still wrong: look again at most 2 more times, then hand over.
            let mut now = t0 + 800;
            let mut next = r.settle(true, now);
            let mut extra = 0;
            while let LookNext::LookAt(t) = next {
                extra += 1;
                assert_eq!(t, now + 800);
                now = t;
                assert!(r.due(now) && r.take());
                next = r.settle(true, now);
            }
            if next == LookNext::HandOver && extra == 2 && r.looks == 3 && r.handed_over {
                handover_ok += 1;
            }
        }
        assert_eq!(first_ok, 10, "one automatic re-look within 800 ms");
        assert_eq!(handover_ok, 10, "at most two more looks, then hand over");

        // A right screen ends the looks right away and clears the schedule.
        let mut r = Relooker::new(cfg);
        r.after_step(0);
        assert!(r.take());
        assert_eq!(r.settle(false, 800), LookNext::Done);
        assert!(!r.due(10_000));
        assert!(!r.handed_over);
    }

    #[test]
    fn confirm_expires_after_60s_5_of_5() {
        let cfg = SteadyConfig::default();
        let mut ok = 0;
        for i in 0..5u64 {
            let asked = 5_000 + i * 311;
            assert!(!confirm_expired(&cfg, asked, asked + 59_999));
            if confirm_expired(&cfg, asked, asked + 60_000) {
                ok += 1;
            }
        }
        assert_eq!(ok, 5, "60 s confirmation expiry");
    }

    #[test]
    fn retry_capped_at_30_per_60s_and_stops_1_of_1() {
        let cfg = SteadyConfig::default();
        let mut gate = RetryGate::new(&cfg);
        // 30 retries are allowed inside one 60 s window ...
        for i in 0..30u64 {
            assert!(gate.allow(1_000 + i * 100), "retry {} should be allowed", i + 1);
        }
        assert_eq!(gate.used_at(1_000 + 29 * 100), 30);
        // ... the 31st is refused (task stops with a notice).
        assert!(!gate.allow(1_000 + 30 * 100));
        assert_eq!(gate.used_at(1_000 + 30 * 100), 30);
        // Once the window slides past the first retry, one slot frees up.
        assert!(gate.allow(1_000 + 60_000));
        assert!(!gate.allow(1_000 + 60_001));
        gate.clear();
        assert_eq!(gate.used_at(1_000 + 60_001), 0);
    }

    #[test]
    fn earlier_keeps_last_8_within_2_hours_10_of_10() {
        let cfg = SteadyConfig::default();
        let mut ok = 0;
        for trial in 0..10u64 {
            let mut e = Earlier::new(&cfg);
            let base = 1_000 + trial * 1_000;
            for i in 0..12u64 {
                e.push(base + i * 1_000, format!("shot-{}", i));
            }
            let all = e.list(base + 11_000);
            // Only the newest 8 stay (shot-4 .. shot-11).
            let names: Vec<String> = all.iter().map(|(_, s)| s.clone()).collect();
            let want: Vec<String> = (4..12).map(|i| format!("shot-{}", i)).collect();
            assert_eq!(names, want);
            assert_eq!(e.len(base + 11_000), 8);
            assert_eq!(e.get(base + 11_000, 0).map(|(_, s)| s), Some("shot-11".to_string()));
            assert_eq!(e.get(base + 11_000, 7).map(|(_, s)| s), Some("shot-4".to_string()));
            assert_eq!(e.get(base + 11_000, 8), None);
            // 2 hours after the oldest kept entry it is gone; entries younger than 2 h stay.
            let later = base + 4_000 + EARLIER_FOR_MS;
            assert!(e.list(later).iter().all(|(_, s)| s != "shot-4"));
            assert_eq!(e.len(later), 7);
            ok += 1;
        }
        assert_eq!(ok, 10, "2 h / last 8 look-back");
    }

    #[test]
    fn idle_clear_line_after_180s() {
        let cfg = SteadyConfig::default();
        assert!(!idle_expired(&cfg, 1_000, 1_000 + 179_999));
        assert!(idle_expired(&cfg, 1_000, 1_000 + 180_000));
    }
}
