//! Pointer lease: the system pointer belongs to the user. The executor borrows it only for
//! the click itself and gives it back right after; a loan that is not returned in time ends
//! by itself.
//!
//! While a loan is active the low-level mouse hook swallows the user's own button presses and
//! hides their movement: displacements accumulate into `home` and are applied when the pointer
//! goes back, so the user never sees a jump and no click lands on our target.
//!
//! The lease also tracks keys the executor is holding down, so the keyboard hook can hold back
//! user keys that would otherwise land on the same target, and `release_all_keys` can let go of
//! everything on a stop.

#![allow(dead_code)] // parts are consumed by T-009 / T-011

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub type Point = (i32, i32);

/// What the hook has to do with one real mouse event.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Verdict {
    /// Swallow the event: do not pass it on to any program.
    pub hide: bool,
    /// Put the system pointer here right now.
    pub warp: Option<Point>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hold {
    Free,
    Borrowed { deadline: Instant },
}

struct State {
    hold: Hold,
    /// Where the user's pointer rests, including movement hidden during the loan.
    home: Point,
    last_move: Option<Instant>,
    last_click: Option<Instant>,
    last_key: Option<Instant>,
    held_keys: Vec<u16>,
}

/// `home` after the loan starts is only trustworthy while a loan exists; `Mutex` keeps the hook
/// thread and the executor thread consistent.
pub struct Lease {
    inner: Mutex<State>,
    keys_held: AtomicBool,
}

impl Default for Lease {
    fn default() -> Self {
        Self::new()
    }
}

impl Lease {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(State {
                hold: Hold::Free,
                home: (0, 0),
                last_move: None,
                last_click: None,
                last_key: None,
                held_keys: Vec::new(),
            }),
            keys_held: AtomicBool::new(false),
        }
    }

    // ---- called by the executor ----

    /// Start a loan. `cursor` is only read when no live loan exists, so movement hidden by an
    /// existing loan is never lost. Returns the position the pointer goes back to.
    pub fn begin(&self, cursor: impl FnOnce() -> Point, longest: Duration, now: Instant) -> Point {
        let mut s = self.inner.lock().unwrap();
        let live = matches!(s.hold, Hold::Borrowed { deadline } if now < deadline);
        if !live {
            s.home = cursor();
        }
        s.hold = Hold::Borrowed { deadline: now + longest };
        s.home
    }

    /// Something is being dragged or the click is taking longer than planned.
    pub fn extend(&self, longest: Duration, now: Instant) {
        let mut s = self.inner.lock().unwrap();
        if matches!(s.hold, Hold::Borrowed { .. }) {
            s.hold = Hold::Borrowed { deadline: now + longest };
        }
    }

    /// Where the pointer has to go back to (including hidden movement). None when nothing is on loan.
    pub fn home(&self) -> Option<Point> {
        let s = self.inner.lock().unwrap();
        match s.hold {
            Hold::Free => None,
            Hold::Borrowed { .. } => Some(s.home),
        }
    }

    /// Give the pointer back now. Returns where it has to be put; None if nothing was on loan.
    pub fn end(&self) -> Option<Point> {
        let mut s = self.inner.lock().unwrap();
        match std::mem::replace(&mut s.hold, Hold::Free) {
            Hold::Free => None,
            Hold::Borrowed { .. } => Some(s.home),
        }
    }

    /// A loan that ran past its deadline ends here. The hook calls this on every mouse event and
    /// the executor calls it between steps, so a forgotten loan can never outlive `longest` by
    /// more than one poll interval.
    pub fn sweep(&self, now: Instant) -> Option<Point> {
        let mut s = self.inner.lock().unwrap();
        if let Hold::Borrowed { deadline } = s.hold {
            if now >= deadline {
                s.hold = Hold::Free;
                return Some(s.home);
            }
        }
        None
    }

    pub fn is_borrowed(&self, now: Instant) -> bool {
        let s = self.inner.lock().unwrap();
        matches!(s.hold, Hold::Borrowed { deadline } if now < deadline)
    }

    /// Keys the executor currently holds down on the user's behalf.
    pub fn hold_key(&self, vk: u16) {
        let mut s = self.inner.lock().unwrap();
        if !s.held_keys.contains(&vk) {
            s.held_keys.push(vk);
        }
        self.keys_held.store(true, Ordering::SeqCst);
    }

    pub fn release_key(&self, vk: u16) -> bool {
        let mut s = self.inner.lock().unwrap();
        let had = if let Some(pos) = s.held_keys.iter().position(|k| *k == vk) {
            s.held_keys.remove(pos);
            true
        } else {
            false
        };
        if s.held_keys.is_empty() {
            self.keys_held.store(false, Ordering::SeqCst);
        }
        had
    }

    pub fn held_keys(&self) -> Vec<u16> {
        self.inner.lock().unwrap().held_keys.clone()
    }

    /// Let go of every key the executor holds. Used on a stop, so no key is left stuck down.
    /// Returns how many keys were released.
    pub fn release_all_keys(&self, send_up: &mut dyn FnMut(u16)) -> usize {
        let keys: Vec<u16> = {
            let mut s = self.inner.lock().unwrap();
            std::mem::take(&mut s.held_keys)
        };
        self.keys_held.store(false, Ordering::SeqCst);
        for k in &keys {
            send_up(*k);
        }
        keys.len()
    }

    /// Whether the executor holds any key down right now. While true the keyboard hook hides
    /// user key events that would land on our target.
    pub fn keys_held(&self) -> bool {
        self.keys_held.load(Ordering::SeqCst)
    }

    // ---- called by the hooks for real events only ----

    pub fn touch_key(&self, now: Instant) {
        self.inner.lock().unwrap().last_key = Some(now);
    }

    /// Most recent time the user touched mouse or keyboard.
    pub fn last_input(&self) -> Option<Instant> {
        let s = self.inner.lock().unwrap();
        [s.last_move, s.last_click, s.last_key].into_iter().flatten().max()
    }

    pub fn in_use(&self, gap: Duration, now: Instant) -> bool {
        self.last_input()
            .is_some_and(|t| now.duration_since(t) < gap)
    }

    /// `d`: movement proposed by this event, relative to where the pointer actually is.
    pub fn on_move(&self, d: Point, now: Instant) -> Verdict {
        let mut s = self.inner.lock().unwrap();
        s.last_move = Some(now);
        match s.hold {
            Hold::Free => Verdict::default(),
            Hold::Borrowed { deadline } if now < deadline => {
                s.home = (s.home.0 + d.0, s.home.1 + d.1);
                Verdict { hide: true, warp: None }
            }
            Hold::Borrowed { .. } => {
                s.home = (s.home.0 + d.0, s.home.1 + d.1);
                s.hold = Hold::Free;
                Verdict { hide: true, warp: Some(s.home) }
            }
        }
    }

    /// A click or wheel turn during a loan would hit our target instead of what the user points
    /// at, so it is swallowed. The executor still gives the pointer back.
    pub fn on_press(&self, now: Instant) -> Verdict {
        let mut s = self.inner.lock().unwrap();
        s.last_click = Some(now);
        match s.hold {
            Hold::Free => Verdict::default(),
            Hold::Borrowed { deadline } if now < deadline => Verdict { hide: true, warp: None },
            Hold::Borrowed { .. } => {
                s.hold = Hold::Free;
                Verdict { hide: true, warp: Some(s.home) }
            }
        }
    }

    pub fn on_wheel(&self, now: Instant) -> Verdict {
        self.on_press(now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LONG: Duration = Duration::from_millis(800);

    #[test]
    fn movement_during_a_loan_is_added_when_it_is_given_back() {
        let l = Lease::new();
        let now = Instant::now();
        // nothing on loan: movement is the user's own
        assert_eq!(l.on_move((3, 3), now), Verdict::default());
        assert!(l.last_input().is_some());

        let home = l.begin(|| (100, 200), LONG, now);
        assert_eq!(home, (100, 200));
        assert_eq!(l.on_move((5, -2), now), Verdict { hide: true, warp: None });
        assert_eq!(l.on_move((5, -2), now), Verdict { hide: true, warp: None });
        assert_eq!(l.home(), Some((110, 196)));
        assert_eq!(l.end(), Some((110, 196)));
        assert_eq!(l.end(), None);
        assert_eq!(l.home(), None);
    }

    #[test]
    fn twenty_loans_return_within_one_pixel_of_original_plus_user_movement() {
        let originals = [
            (0, 0),
            (1, 1),
            (960, 540),
            (1919, 1079),
            (300, 200),
            (17, 903),
            (1024, 768),
            (5, 400),
            (640, 10),
            (48, 48),
        ];
        let moves: [&[(i32, i32)]; 4] = [
            &[(1, 0), (0, 1), (1, 1)],
            &[(7, -3), (-2, 5), (4, 4), (0, -9)],
            &[(-13, 11), (6, -6)],
            &[(25, 25), (-25, -25), (12, -8), (3, 3), (1, 0)],
        ];
        let mut worst_err = 0i32;
        for (i, orig) in originals.iter().enumerate() {
            for (j, seq) in moves.iter().enumerate() {
                let now = Instant::now();
                let lease = Lease::new();
                let _home = lease.begin(|| *orig, LONG, now);
                // The hook warps the pointer to the target; the user's own movement is proposed
                // relative to where the pointer actually is, and is swallowed.
                let mut cursor = (777, 333);
                let mut expected = (orig.0 as f64, orig.1 as f64);
                for (dx, dy) in seq.iter() {
                    let proposed = (cursor.0 + dx, cursor.1 + dy);
                    let d = (proposed.0 - cursor.0, proposed.1 - cursor.1);
                    let v = lease.on_move(d, now);
                    assert!(v.hide);
                    assert_eq!(v.warp, None);
                    expected.0 += *dx as f64;
                    expected.1 += *dy as f64;
                }
                let returned = lease.end().expect("loan must be open");
                // Simulate the executor putting the system pointer back.
                cursor = returned;
                let err = ((cursor.0 as f64) - expected.0)
                    .abs()
                    .max(((cursor.1 as f64) - expected.1).abs());
                assert!(err <= 1.0, "trial {}:{} err={}", i, j, err);
                worst_err = worst_err.max(err as i32);
                // home is the original position the loan started from, plus the hidden movement
                assert_eq!(returned, (expected.0.round() as i32, expected.1.round() as i32));
                assert_eq!(lease.home(), None);
            }
        }
        assert_eq!(worst_err, 0);
    }

    #[test]
    fn a_forgotten_loan_ends_by_itself_within_the_limit() {
        let lease = Lease::new();
        let t0 = Instant::now();
        let limit = Duration::from_millis(40);
        let home = lease.begin(|| (500, 400), limit, t0);
        assert_eq!(home, (500, 400));
        let mut returned = None;
        let mut waited = Duration::ZERO;
        while waited <= Duration::from_millis(120) {
            std::thread::sleep(Duration::from_millis(2));
            waited = t0.elapsed();
            if let Some(p) = lease.sweep(Instant::now()) {
                returned = Some((p, waited));
                break;
            }
        }
        let (p, elapsed) = returned.expect("sweep must give the pointer back");
        assert_eq!(p, (500, 400));
        assert!(elapsed >= limit, "returned too early: {:?}", elapsed);
        assert!(elapsed <= limit + Duration::from_millis(25), "returned too late: {:?}", elapsed);
        assert_eq!(lease.home(), None);
        assert_eq!(lease.end(), None);
    }

    #[test]
    fn a_move_after_the_deadline_returns_the_pointer_and_ends_the_loan() {
        let lease = Lease::new();
        let t0 = Instant::now();
        lease.begin(|| (10, 10), Duration::from_millis(20), t0);
        let late = t0 + Duration::from_millis(21);
        let v = lease.on_move((1, 0), late);
        assert_eq!(v, Verdict { hide: true, warp: Some((11, 10)) });
        assert_eq!(lease.home(), None);
        assert!(!lease.is_borrowed(late));
    }

    #[test]
    fn a_user_press_never_reaches_our_target_during_a_loan() {
        let lease = Lease::new();
        let t0 = Instant::now();
        // free: the user's own click goes through untouched
        assert_eq!(lease.on_press(t0), Verdict::default());
        let mut clicked_through = 0;
        for i in 0..20 {
            let now = t0;
            lease.begin(|| (10 + i, 20), LONG, now);
            let v = lease.on_press(now);
            assert!(v.hide, "click during loan must be swallowed");
            assert_eq!(v.warp, None, "executor still owns the pointer");
            assert_eq!(lease.home(), Some((10 + i, 20)), "home is untouched by a swallowed click");
            assert!(lease.end().is_some());
            clicked_through += 1;
        }
        assert_eq!(clicked_through, 20);
        // a press after the deadline ends the loan and gives the pointer back
        lease.begin(|| (10, 10), Duration::from_millis(5), t0);
        let v = lease.on_press(t0 + Duration::from_millis(10));
        assert_eq!(v, Verdict { hide: true, warp: Some((10, 10)) });
        assert_eq!(lease.home(), None);
    }

    #[test]
    fn keys_held_are_tracked_and_all_released_on_stop() {
        let lease = Lease::new();
        assert!(!lease.keys_held());
        lease.hold_key(0x11);
        lease.hold_key(0x43);
        lease.hold_key(0x11); // duplicate ignored
        assert!(lease.keys_held());
        assert_eq!(lease.held_keys(), vec![0x11, 0x43]);
        assert!(lease.release_key(0x43));
        assert!(!lease.release_key(0x43));
        assert_eq!(lease.held_keys(), vec![0x11]);

        lease.hold_key(0x10);
        let mut released = Vec::new();
        let n = lease.release_all_keys(&mut |vk| released.push(vk));
        assert_eq!(n, 2);
        assert_eq!(released, vec![0x11, 0x10]);
        assert!(lease.held_keys().is_empty());
        assert!(!lease.keys_held());
        // releasing again is a no-op
        assert_eq!(lease.release_all_keys(&mut |_| panic!("nothing left to release")), 0);
    }

    #[test]
    fn recent_input_is_detected() {
        let lease = Lease::new();
        let now = Instant::now();
        assert!(!lease.in_use(Duration::from_millis(500), now));
        lease.touch_key(now);
        assert!(lease.in_use(Duration::from_millis(500), now));
        assert!(!lease.in_use(Duration::from_millis(500), now + Duration::from_millis(600)));
    }
}
