//! gesture.rs — 手势时序规划（T-033）：双击、右键、拖动、滚动、长按的落点与时间序列。
//!
//! 纯逻辑：时间一律是调用方传入的毫秒（相对开始），执行器按计划照做，离线可用假时钟逐条核对。
//! 参数对照 SayHand executor.rs 的时长（按下 18ms、点后停 20ms、右键菜单停 40ms、滚轮每格 10ms、
//! 拖动按下后停 60ms、到点停 80ms 再松、拖动速度两档 2200 / 900 像素每秒、时长夹在 0.12–3 秒）。
//! 参考说明：只学做法与数值，没有复制 SayHand 代码。

#![allow(dead_code)]

/// 指针位置（屏幕像素）。
pub type Point = (i32, i32);

/// 按下的鼠标键。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Btn {
    Left,
    Right,
    Middle,
}

/// 手势里的一次事件。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ev {
    Move(i32, i32),
    Down(Btn),
    Up(Btn),
    Wheel(i32),
}

/// 带时间（毫秒，相对开始）的一次事件。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timed {
    pub at_ms: u64,
    pub ev: Ev,
}

/// 一份完整计划：按时间排好的事件 + 总时长（最后一个事件之后还要停多久）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub steps: Vec<Timed>,
    pub total_ms: u64,
}

/// 全部手势时长与速度；默认值见下方常量。
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    pub hold_ms: u64,
    pub stay_ms: u64,
    pub stay_menu_ms: u64,
    pub notch_ms: u64,
    pub double_gap_ms: u64,
    pub take_ms: u64,
    pub drop_ms: u64,
    pub drag_fast_px_s: f64,
    pub drag_slow_px_s: f64,
    pub drag_min_ms: u64,
    pub drag_max_ms: u64,
    pub wheel_notch: i32,
    pub long_press_ms: u64,
}

/// 按下到松开的时长（普通点击 / 双击每一下）。
pub const HOLD_MS: u64 = 18;
/// 点击后指针稍停。
pub const STAY_MS: u64 = 20;
/// 右键后停留（程序常在这时才取菜单位置）。
pub const STAY_MENU_MS: u64 = 40;
/// 滚轮每格之间。
pub const NOTCH_MS: u64 = 10;
/// 双击两下之间（第一下松开到第二下按下）。
pub const DOUBLE_GAP_MS: u64 = HOLD_MS;
/// 拖动：按下后停一下再动。
pub const TAKE_MS: u64 = 60;
/// 拖动：到点停一下再松。
pub const DROP_MS: u64 = 80;
/// 拖动速度（快 / 慢两档，像素每秒）。
pub const DRAG_FAST_PX_S: f64 = 2200.0;
pub const DRAG_SLOW_PX_S: f64 = 900.0;
/// 拖动时长上下限（毫秒）。
pub const DRAG_MIN_MS: u64 = 120;
pub const DRAG_MAX_MS: u64 = 3_000;
/// 滚轮一格。
pub const WHEEL_NOTCH: i32 = 120;
/// 长按时长。
pub const LONG_PRESS_MS: u64 = 600;
/// 时间核对容差（毫秒）；落点容差（像素）。
pub const TIME_TOL_MS: u64 = 4;
pub const LAND_TOL_PX: i32 = 2;

impl Default for Timing {
    fn default() -> Self {
        Self {
            hold_ms: HOLD_MS,
            stay_ms: STAY_MS,
            stay_menu_ms: STAY_MENU_MS,
            notch_ms: NOTCH_MS,
            double_gap_ms: DOUBLE_GAP_MS,
            take_ms: TAKE_MS,
            drop_ms: DROP_MS,
            drag_fast_px_s: DRAG_FAST_PX_S,
            drag_slow_px_s: DRAG_SLOW_PX_S,
            drag_min_ms: DRAG_MIN_MS,
            drag_max_ms: DRAG_MAX_MS,
            wheel_notch: WHEEL_NOTCH,
            long_press_ms: LONG_PRESS_MS,
        }
    }
}

/// 双击：按下→松开→（停一下）→按下→松开，两下都落在 `at`。
pub fn double_click(t0: u64, at: Point, t: &Timing) -> Plan {
    let d1 = t0;
    let u1 = d1 + t.hold_ms;
    let d2 = u1 + t.double_gap_ms;
    let u2 = d2 + t.hold_ms;
    Plan {
        steps: vec![
            Timed { at_ms: t0, ev: Ev::Move(at.0, at.1) },
            Timed { at_ms: d1, ev: Ev::Down(Btn::Left) },
            Timed { at_ms: u1, ev: Ev::Up(Btn::Left) },
            Timed { at_ms: d2, ev: Ev::Down(Btn::Left) },
            Timed { at_ms: u2, ev: Ev::Up(Btn::Left) },
        ],
        total_ms: u2 + t.stay_ms,
    }
}

/// 右键：按下→松开，然后停够 `stay_menu_ms` 再干别的。
pub fn right_click(t0: u64, at: Point, t: &Timing) -> Plan {
    let up = t0 + t.hold_ms;
    let total = (t0 + t.stay_menu_ms).max(up);
    Plan {
        steps: vec![
            Timed { at_ms: t0, ev: Ev::Move(at.0, at.1) },
            Timed { at_ms: t0, ev: Ev::Down(Btn::Right) },
            Timed { at_ms: up, ev: Ev::Up(Btn::Right) },
        ],
        total_ms: total,
    }
}

/// 拖动时长（毫秒）：按速度算，夹在上下限内。
pub fn drag_duration_ms(dist_px: f64, slow: bool, t: &Timing) -> u64 {
    let speed = if slow { t.drag_slow_px_s } else { t.drag_fast_px_s };
    let raw = (dist_px / speed * 1000.0).round() as u64;
    raw.clamp(t.drag_min_ms, t.drag_max_ms)
}

/// 拖动：按下（停 `take_ms`）→ 沿平滑曲线从 `from` 移到 `to` → 到点停 `drop_ms` → 松开。
/// 最后一个 Move 精确落在 `to`，中途每点都在 from→to 的线段上。
pub fn drag(t0: u64, from: Point, to: Point, slow: bool, t: &Timing) -> Plan {
    let dx = (to.0 - from.0) as f64;
    let dy = (to.1 - from.1) as f64;
    let dist = (dx * dx + dy * dy).sqrt();
    let dur = drag_duration_ms(dist, slow, t);
    let down_ms = t0;
    let move_start = down_ms + t.take_ms;
    let end_ms = move_start + dur;
    let up_ms = end_ms + t.drop_ms;

    let mut steps = vec![
        Timed { at_ms: t0, ev: Ev::Move(from.0, from.1) },
        Timed { at_ms: down_ms, ev: Ev::Down(Btn::Left) },
    ];
    let n = ((dur / 7).max(2)) as u32;
    for i in 1..=n {
        let at = move_start + dur * i as u64 / n as u64;
        let (x, y) = if i == n {
            to
        } else {
            let s = {
                let p = i as f64 / n as f64;
                p * p * (3.0 - 2.0 * p)
            };
            ((from.0 as f64 + dx * s).round() as i32, (from.1 as f64 + dy * s).round() as i32)
        };
        // 同一毫秒内的连续采样不重复；最终点不丢。
        if let Some(last) = steps.last() {
            if last.at_ms == at && i != n {
                continue;
            }
        }
        steps.push(Timed { at_ms: at, ev: Ev::Move(x, y) });
    }
    steps.push(Timed { at_ms: up_ms, ev: Ev::Up(Btn::Left) });
    Plan { steps, total_ms: up_ms + t.stay_ms }
}

/// 滚动：在 `at` 处一格一格滚，每格间隔 `notch_ms`，一格 `wheel_notch`（向下为负）。
pub fn scroll(t0: u64, at: Point, down: bool, notches: u32, t: &Timing) -> Plan {
    let delta = if down { -t.wheel_notch } else { t.wheel_notch };
    let mut steps = vec![Timed { at_ms: t0, ev: Ev::Move(at.0, at.1) }];
    for i in 0..notches {
        steps.push(Timed {
            at_ms: t0 + i as u64 * t.notch_ms,
            ev: Ev::Wheel(delta),
        });
    }
    let last = steps.last().map_or(t0, |s| s.at_ms);
    Plan { steps, total_ms: last + t.stay_ms }
}

/// 长按：在 `at` 按下，按住 `hold_ms`（默认 `long_press_ms`）后松开。
pub fn long_press(t0: u64, at: Point, hold_ms: Option<u64>, t: &Timing) -> Plan {
    let hold = hold_ms.unwrap_or(t.long_press_ms);
    let up = t0 + hold;
    Plan {
        steps: vec![
            Timed { at_ms: t0, ev: Ev::Move(at.0, at.1) },
            Timed { at_ms: t0, ev: Ev::Down(Btn::Left) },
            Timed { at_ms: up, ev: Ev::Up(Btn::Left) },
        ],
        total_ms: up,
    }
}

/// 计划里最后出现的位置（没有 Move 就返回给定起点）。
pub fn final_point(plan: &Plan, start: Point) -> Point {
    let mut p = start;
    for s in &plan.steps {
        if let Ev::Move(x, y) = s.ev {
            p = (x, y);
        }
    }
    p
}

/// 计划是否按时间不下降排列。
pub fn sorted(plan: &Plan) -> bool {
    plan.steps.windows(2).all(|w| w[0].at_ms <= w[1].at_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn near(a: Point, b: Point) -> i32 {
        (a.0 - b.0).abs().max((a.1 - b.1).abs())
    }

    #[test]
    fn drag_five_cases_land_within_two_pixels_and_time_within_tolerance_5_of_5() {
        let t = Timing::default();
        let cases: [((i32, i32), (i32, i32), bool); 5] = [
            ((100, 100), (300, 200), false),
            ((400, 300), (100, 100), true),
            ((50, 50), (51, 51), false),
            ((0, 0), (2000, 1500), false),
            ((900, 700), (200, 650), true),
        ];
        let mut ok = 0;
        for (from, to, slow) in cases {
            let plan = drag(1_000, from, to, slow, &t);
            assert!(sorted(&plan));
            // 落点误差 ≤2px（最后一个 Move 与 Up 的位置）
            let landed = final_point(&plan, from);
            assert!(near(landed, to) <= LAND_TOL_PX, "land {:?} vs {:?}", landed, to);
            let last_move = plan.steps.iter().rev().find(|s| matches!(s.ev, Ev::Move(..))).unwrap();
            assert!(matches!(last_move.ev, Ev::Move(x, y) if near((x, y), to) <= LAND_TOL_PX));
            // 中途每个 Move 都在 from→to 的线段上（误差 ≤2px）
            let (fx, fy) = (from.0 as f64, from.1 as f64);
            let (dx, dy) = ((to.0 - from.0) as f64, (to.1 - from.1) as f64);
            let len = (dx * dx + dy * dy).sqrt().max(1e-9);
            for s in &plan.steps {
                if let Ev::Move(x, y) = s.ev {
                    let cross = ((x as f64 - fx) * dy - (y as f64 - fy) * dx).abs() / len;
                    assert!(cross <= 2.0, "path off the line by {} px", cross);
                }
            }
            // 时间间隔：按下→开始移动 = take，移动时长 = 速度决定的时长（夹在上下限），到点→松开 = drop
            let down = plan.steps.iter().find(|s| s.ev == Ev::Down(Btn::Left)).unwrap().at_ms;
            let ups = plan.steps.iter().find(|s| s.ev == Ev::Up(Btn::Left)).unwrap().at_ms;
            let dist = ((to.0 - from.0).pow(2) as f64 + (to.1 - from.1).pow(2) as f64).sqrt();
            let want_dur = drag_duration_ms(dist, slow, &t);
            let expect_up = down + t.take_ms + want_dur + t.drop_ms;
            assert!(ups.abs_diff(expect_up) <= TIME_TOL_MS, "up {} vs {}", ups, expect_up);
            // 按下后要停够 take 才动；第一小步在 take 之后一小格内。
            let first_move = plan.steps.iter().find(|s| matches!(s.ev, Ev::Move(..)) && s.at_ms > down).unwrap();
            assert!(first_move.at_ms >= down + t.take_ms, "moved before take: {} < {}", first_move.at_ms, down + t.take_ms);
            assert!(
                first_move.at_ms <= down + t.take_ms + (want_dur / 2).max(8),
                "first move too late: {}",
                first_move.at_ms
            );
            ok += 1;
        }
        assert_eq!(ok, 5, "drag land ≤2px and timing within tolerance 5/5");
    }

    #[test]
    fn scroll_five_cases_time_within_tolerance_5_of_5() {
        let t = Timing::default();
        let cases = [(true, 3u32), (false, 5), (true, 1), (false, 12), (true, 7)];
        let mut ok = 0;
        for (down, notches) in cases {
            let plan = scroll(2_000, (400, 300), down, notches, &t);
            assert!(sorted(&plan));
            let wheels: Vec<u64> = plan.steps.iter().filter(|s| matches!(s.ev, Ev::Wheel(_))).map(|s| s.at_ms).collect();
            assert_eq!(wheels.len(), notches as usize);
            for w in wheels.windows(2) {
                assert!(w[1] - w[0] == t.notch_ms, "notch gap {} != {}", w[1] - w[0], t.notch_ms);
            }
            for s in &plan.steps {
                if let Ev::Wheel(d) = s.ev {
                    assert_eq!(d, if down { -120 } else { 120 });
                }
            }
            let landed = final_point(&plan, (0, 0));
            assert!(near(landed, (400, 300)) <= LAND_TOL_PX);
            ok += 1;
        }
        assert_eq!(ok, 5, "scroll timing 5/5");
    }

    #[test]
    fn double_click_five_cases_time_within_tolerance_5_of_5() {
        let t = Timing::default();
        let pts = [(10, 20), (150, 120), (300, 400), (5, 5), (799, 599)];
        let mut ok = 0;
        for p in pts {
            let plan = double_click(3_000, p, &t);
            assert!(sorted(&plan));
            let downs: Vec<u64> = plan.steps.iter().filter(|s| s.ev == Ev::Down(Btn::Left)).map(|s| s.at_ms).collect();
            let ups: Vec<u64> = plan.steps.iter().filter(|s| s.ev == Ev::Up(Btn::Left)).map(|s| s.at_ms).collect();
            assert_eq!((downs.len(), ups.len()), (2, 2));
            assert!(ups[0] - downs[0] == t.hold_ms);
            assert!(downs[1] - ups[0] == t.double_gap_ms);
            assert!(ups[1] - downs[1] == t.hold_ms);
            assert!(near(final_point(&plan, (0, 0)), p) <= LAND_TOL_PX);
            ok += 1;
        }
        assert_eq!(ok, 5, "double click timing 5/5");
    }

    #[test]
    fn long_press_five_cases_time_within_tolerance_5_of_5() {
        let t = Timing::default();
        let cases = [(10, 20, None), (150, 120, Some(400)), (300, 400, None), (5, 5, Some(250)), (799, 599, Some(1200))];
        let mut ok = 0;
        for (x, y, hold) in cases {
            let plan = long_press(4_000, (x, y), hold, &t);
            assert!(sorted(&plan));
            let down = plan.steps.iter().find(|s| s.ev == Ev::Down(Btn::Left)).unwrap().at_ms;
            let up = plan.steps.iter().find(|s| s.ev == Ev::Up(Btn::Left)).unwrap().at_ms;
            let want = hold.unwrap_or(t.long_press_ms);
            assert_eq!(up - down, want);
            assert_eq!(plan.total_ms, up);
            assert!(near(final_point(&plan, (0, 0)), (x, y)) <= LAND_TOL_PX);
            ok += 1;
        }
        assert_eq!(ok, 5, "long press timing 5/5");
    }

    #[test]
    fn right_click_stays_for_the_menu_and_duration_respects_bounds() {
        let t = Timing::default();
        let plan = right_click(0, (50, 60), &t);
        assert!(sorted(&plan));
        let up = plan.steps.iter().find(|s| s.ev == Ev::Up(Btn::Right)).unwrap().at_ms;
        assert_eq!(up, t.hold_ms);
        assert_eq!(plan.total_ms, t.stay_menu_ms);

        // Drag duration: speed decides, clamped to [min, max].
        assert_eq!(drag_duration_ms(100.0, false, &t), t.drag_min_ms);
        assert_eq!(drag_duration_ms(50_000.0, false, &t), t.drag_max_ms);
        let fast = drag_duration_ms(1100.0, false, &t);
        let slow = drag_duration_ms(1100.0, true, &t);
        assert!(slow > fast, "slow drag must take longer ({} vs {})", slow, fast);
        assert!((fast as i64 - 500).abs() <= 2, "fast 1 move over 1100 px ≈ 500 ms, got {}", fast);
    }
}
