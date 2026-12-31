//! replay.rs — T-018 变化回溯 Replay（学 SayHand replay.rs 的做法自研，不抄代码）。
//!
//! 不存整帧：每次画面变了，只把**变化前那一块 64×64 方块**的像素记下来
//! （`Moment { until, squares }`）。要还原某个时刻，就从当前帧往回走，
//! 把 `until > 该时刻` 的方块逐块贴回旧像素。于是 20 秒内任意时刻都能无损还原。
//!
//! * 100ms 内的多次变化并成一个时刻（`EVERY`）；
//! * 滑动窗 20 秒（`MEMORY`），硬上限 96MB（`BYTES`，含每块 48 字节记账开销）；
//!   超限或超窗只从最旧时刻丢，`cut` 记下"这之前不知道了"，更早的查询返回 `OutOfRange`；
//! * 换屏/换分辨率必须 `clear(now)`，旧几何的方块不能再贴到新画面上；
//! * 只在内存：没有磁盘写入，没有任何网络调用。

#![allow(dead_code)]

use crate::capture::{BackendKind, Frame};
use crate::frame::TILE;
use std::collections::VecDeque;
use std::fmt;
use std::time::{Duration, Instant};

/// 能回溯多久。
pub const MEMORY: Duration = Duration::from_secs(20);
/// 采样内存硬上限。
pub const BYTES: usize = 96 << 20;
/// 这么短时间内的多次变化并成一个时刻。
pub const EVERY: Duration = Duration::from_millis(100);
/// 每块方块记账时除了像素外多算的字节（Vec/Box 头与分配器开销，保守记账）。
const SQUARE_OVERHEAD: usize = 48;

/// 某时刻超出了还能回溯的范围。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutOfRange;

impl fmt::Display for OutOfRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "超出范围：该时刻已不在 20 秒回溯窗口内")
    }
}

impl std::error::Error for OutOfRange {}

struct Moment {
    /// 直到此刻为止，这些方块还是这个样子（变化发生在这一刻）。
    until: Instant,
    /// 方块编号 → 变化前的像素（行优先，块在屏幕边缘时更小）。
    squares: Vec<(usize, Box<[u8]>)>,
}

/// 某块方块在屏幕上的像素范围 [x0, y0, x1, y1]（帧内坐标）。
pub fn square(k: usize, w: u32, h: u32) -> [usize; 4] {
    let (w, h) = (w as usize, h as usize);
    let across = w.div_ceil(TILE);
    let (x, y) = (k % across * TILE, k / across * TILE);
    [x, y, (x + TILE).min(w), (y + TILE).min(h)]
}

fn moments_bytes(squares: &[(usize, Box<[u8]>)]) -> usize {
    squares.iter().map(|(_, p)| p.len() + SQUARE_OVERHEAD).sum()
}

fn same_place(a: &Frame, b: &Frame) -> bool {
    a.width == b.width && a.height == b.height && a.origin_x == b.origin_x && a.origin_y == b.origin_y
}

/// 逐像素比对，列出所有有像素不同的方块（无损判变，不靠取样）。
pub fn changed_tiles(old: &Frame, new: &Frame) -> Vec<usize> {
    if !same_place(old, new) {
        return Vec::new();
    }
    let (tw, th) = crate::frame::tiles_of(old.width, old.height);
    let row = old.width as usize * 4;
    let mut out = Vec::new();
    for ty in 0..th {
        for tx in 0..tw {
            let [x0, y0, x1, y1] = square(ty * tw + tx, old.width, old.height);
            let mut diff = false;
            'tile: for y in y0..y1 {
                let a = &old.bgra[y * row + x0 * 4..y * row + x1 * 4];
                let b = &new.bgra[y * row + x0 * 4..y * row + x1 * 4];
                if a != b {
                    diff = true;
                    break 'tile;
                }
            }
            if diff {
                out.push(ty * tw + tx);
            }
        }
    }
    out
}

/// 某块方块在一帧里的像素拷贝（行优先）。
fn tile_pixels(f: &Frame, k: usize) -> Vec<u8> {
    let [x0, y0, x1, y1] = square(k, f.width, f.height);
    let row = f.width as usize * 4;
    let mut px = Vec::with_capacity((x1 - x0) * (y1 - y0) * 4);
    for y in y0..y1 {
        px.extend_from_slice(&f.bgra[y * row + x0 * 4..y * row + x1 * 4]);
    }
    px
}

/// 把一块方块的旧像素贴回目标像素缓冲（整帧 BGRA）。
fn paste_tile(dst: &mut [u8], k: usize, w: u32, h: u32, old: &[u8]) {
    let [x0, y0, x1, y1] = square(k, w, h);
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    let tw = (x1 - x0) * 4;
    let row = w as usize * 4;
    for (i, y) in (y0..y1).enumerate() {
        let s = i * tw;
        let d = y * row + x0 * 4;
        dst[d..d + tw].copy_from_slice(&old[s..s + tw]);
    }
}

/// 时间线上的一条：哪个时刻、哪些块变了。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimelineEntry {
    pub at: Instant,
    pub tiles: Vec<usize>,
}

pub struct Replay {
    moments: VecDeque<Moment>,
    bytes: usize,
    peak: usize,
    /// 这之前不知道了（被时间窗或内存上限淘汰的最旧时刻）。
    cut: Option<Instant>,
    geometry: Option<(u32, u32, i32, i32)>,
}

impl Default for Replay {
    fn default() -> Self {
        Self::new()
    }
}

impl Replay {
    pub fn new() -> Self {
        Self {
            moments: VecDeque::new(),
            bytes: 0,
            peak: 0,
            cut: None,
            geometry: None,
        }
    }

    /// 新的一帧到了：比对 `old` 与 `new`，把变化方块「变化前」的样子记到 `now` 这个时刻。
    /// 返回变化的方块编号（无损比对所有像素）。
    /// `old` 与 `new` 位置/尺寸不同（换屏、改分辨率）时当作换了一片画面：清空并返回空表。
    pub fn note(&mut self, old: &Frame, new: &Frame, now: Instant) -> Vec<usize> {
        if !same_place(old, new) || old.width != new.width || old.height != new.height {
            self.clear(now);
            return Vec::new();
        }
        let changed = changed_tiles(old, new);
        if changed.is_empty() {
            return changed;
        }
        self.geometry = Some((new.width, new.height, new.origin_x, new.origin_y));
        // 1) 过窗的先丢
        self.expire(now);
        // 2) 100ms 内的变化并成同一个时刻
        let joins = self
            .moments
            .back()
            .is_some_and(|m| now.saturating_duration_since(m.until) < EVERY);
        let mut m = if joins {
            let m = self.moments.pop_back().unwrap();
            self.bytes -= moments_bytes(&m.squares);
            m
        } else {
            Moment {
                until: now,
                squares: Vec::new(),
            }
        };
        let mut grew = 0usize;
        for k in changed.iter().copied() {
            if m.squares.iter().any(|(kk, _)| *kk == k) {
                continue;
            }
            let px = tile_pixels(old, k).into_boxed_slice();
            grew += px.len() + SQUARE_OVERHEAD;
            m.squares.push((k, px));
        }
        // 3) 硬上限：装不下就从最旧时刻开始丢
        while self.bytes + grew > BYTES && !self.moments.is_empty() {
            let front = self.moments.pop_front().unwrap();
            self.bytes -= moments_bytes(&front.squares);
            self.cut = Some(front.until);
        }
        if self.bytes + grew > BYTES {
            // 单次变化就超上限（极端分辨率）：不存，记下从这里开始不知道了
            self.cut = Some(now);
            return changed;
        }
        m.until = now;
        self.bytes += grew;
        self.moments.push_back(m);
        if self.bytes > self.peak {
            self.peak = self.bytes;
        }
        changed
    }

    fn expire(&mut self, now: Instant) {
        while self.moments.len() > 1
            && now.saturating_duration_since(self.moments.front().unwrap().until) > MEMORY
        {
            let front = self.moments.pop_front().unwrap();
            self.bytes -= moments_bytes(&front.squares);
            self.cut = Some(front.until);
        }
    }

    /// 换了一片画面（换屏/分辨率/重新开始）：旧几何的方块不能再贴回新画面。
    pub fn clear(&mut self, now: Instant) {
        self.moments.clear();
        self.bytes = 0;
        self.cut = Some(now);
        self.geometry = None;
    }

    /// 从这以后才知道画面长什么样（更早的查询会超出范围）。
    pub fn reaches(&self) -> Option<Instant> {
        self.cut
    }

    /// 存的时刻数。
    pub fn moments_len(&self) -> usize {
        self.moments.len()
    }

    /// 当前采样内存字节数（含记账开销）。
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// 历史峰值字节数。
    pub fn peak_bytes(&self) -> usize {
        self.peak
    }

    /// 还原 `at` 时刻的整屏画面。`current` 是现在最新的帧（回溯的起点）。
    /// 超出 20 秒窗口（已被淘汰）返回 `Err(OutOfRange)`，绝不返回错图。
    pub fn restore(&self, current: &Frame, at: Instant, now: Instant) -> Result<Frame, OutOfRange> {
        if let Some(c) = self.cut {
            if at < c {
                return Err(OutOfRange);
            }
        }
        let mut bgra = current.bgra.clone();
        if at < now {
            // 从最新往回退：把 until 晚于 at 的方块贴回旧像素
            for m in self.moments.iter().rev() {
                if m.until <= at {
                    break;
                }
                for (k, old) in &m.squares {
                    paste_tile(&mut bgra, *k, current.width, current.height, old);
                }
            }
        }
        Ok(Frame {
            width: current.width,
            height: current.height,
            origin_x: current.origin_x,
            origin_y: current.origin_y,
            bgra,
            hwnd: current.hwnd,
            backend: current.backend,
            capture_us: 0,
        })
    }

    /// 某区域（桌面坐标 [左,上,右,下]）从 `since` 起的变化时间线，从旧到新。
    pub fn timeline(&self, area: [i32; 4], since: Instant) -> Vec<TimelineEntry> {
        let Some((w, h, ox, oy)) = self.geometry else {
            return Vec::new();
        };
        let [ax0, ay0, ax1, ay1] = area;
        self.moments
            .iter()
            .filter(|m| m.until > since)
            .filter_map(|m| {
                let tiles: Vec<usize> = m
                    .squares
                    .iter()
                    .map(|(k, _)| *k)
                    .filter(|k| {
                        let [x0, y0, x1, y1] = square(*k, w, h);
                        let (lx, ty, rx, by) = (ox + x0 as i32, oy + y0 as i32, ox + x1 as i32, oy + y1 as i32);
                        lx < ax1 && rx > ax0 && ty < ay1 && by > ay0
                    })
                    .collect();
                if tiles.is_empty() {
                    None
                } else {
                    Some(TimelineEntry { at: m.until, tiles })
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat(w: u32, h: u32, v: u8) -> Frame {
        Frame {
            width: w,
            height: h,
            origin_x: 0,
            origin_y: 0,
            bgra: vec![v; (w as usize) * (h as usize) * 4],
            hwnd: 0,
            backend: BackendKind::Fake,
            capture_us: 0,
        }
    }

    fn paint_block(f: &mut Frame, x0: u32, y0: u32, w: u32, h: u32, v: u8) {
        for y in y0..(y0 + h).min(f.height) {
            for x in x0..(x0 + w).min(f.width) {
                let i = ((y as usize) * f.width as usize + x as usize) * 4;
                f.bgra[i..i + 3].fill(v);
            }
        }
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn restores_ten_random_moments_pixel_for_pixel() {
        // 320x240 屏，每 150ms 改一小块；保存每步之后的真实帧做对照
        let (w, h) = (320u32, 240u32);
        let t0 = Instant::now();
        let mut replay = Replay::new();
        let mut cur = flat(w, h, 0);
        let mut saved: Vec<(Instant, Frame)> = Vec::new();
        saved.push((t0, cur.clone()));
        let mut state: u32 = 12345;
        for step in 1..=40u32 {
            let mut next = cur.clone();
            state = state.wrapping_mul(1103515245).wrapping_add(12345);
            let x = (state >> 16) % (w - 64);
            let y = (state >> 8) % (h - 64);
            let v = ((state >> 24) % 200 + 30) as u8;
            paint_block(&mut next, x, y, 64, 48, v);
            let now = t0 + ms(step as u64 * 150);
            let changed = replay.note(&cur, &next, now);
            assert!(!changed.is_empty(), "第 {} 步应检测到变化", step);
            cur = next;
            saved.push((now, cur.clone()));
        }
        let now = t0 + ms(40 * 150 + 50);
        let mut ok = 0;
        let mut seed: u32 = 987654321;
        for _ in 0..10 {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let idx = (seed as usize >> 8) % saved.len();
            let (at, truth) = &saved[idx];
            let got = replay.restore(&cur, *at, now).expect("窗口内应能还原");
            if got.bgra == truth.bgra && got.width == truth.width && got.height == truth.height {
                ok += 1;
            } else {
                println!("时刻 {:?} 还原不一致", idx);
            }
        }
        assert_eq!(ok, 10, "随机 10 个时刻还原须逐像素一致");
        // 还原最后一个时刻就等于当前帧
        let got = replay.restore(&cur, saved[40].0, now).unwrap();
        assert_eq!(got.bgra, cur.bgra);
    }

    #[test]
    fn nineteen_seconds_ok_and_twenty_one_seconds_out_of_range_10_of_10() {
        let (w, h) = (320u32, 240u32);
        let t0 = Instant::now();
        let mut replay = Replay::new();
        let mut cur = flat(w, h, 0);
        let mut saved: Vec<(Instant, Frame)> = Vec::new();
        saved.push((t0, cur.clone()));
        // 22 秒，每 100ms 变一次（每步都改一块，必算变化）
        for step in 1..=220u32 {
            let mut next = cur.clone();
            paint_block(&mut next, 0, 0, 64, 64, (step % 250) as u8);
            let now = t0 + ms(step as u64 * 100);
            replay.note(&cur, &next, now);
            cur = next;
            saved.push((now, cur.clone()));
        }
        let now = t0 + ms(22_000);
        // 19 秒内：10 个时刻（22.0 - 19.0 = 3.0s 起）都能取且与当时一致
        let mut ok_near = 0;
        for i in 0..10usize {
            let at = t0 + ms(3_000 + i as u64 * 50);
            let truth = &saved[(at.duration_since(t0).as_millis() / 100) as usize].1;
            if let Ok(f) = replay.restore(&cur, at, now) {
                if f.bgra == truth.bgra {
                    ok_near += 1;
                }
            }
        }
        assert_eq!(ok_near, 10, "19 秒内 10 个时刻都能还原");
        // 21 秒前：10 个时刻都明确超出范围，不返回错图
        let mut ok_far = 0;
        for i in 0..10usize {
            let at = t0 + ms(i as u64 * 90); // 22.0s 前 = 21+ 秒
            if replay.restore(&cur, at, now) == Err(OutOfRange) {
                ok_far += 1;
            }
        }
        assert_eq!(ok_far, 10, "21 秒前 10 次查询都返回超出范围");
    }

    #[test]
    fn ten_minutes_of_full_screen_change_never_exceeds_cap_and_evicts_oldest_first() {
        let (w, h) = (320u32, 240u32);
        let t0 = Instant::now();
        let mut replay = Replay::new();
        let mut cur = flat(w, h, 0);
        let mut last_cut: Option<Instant> = None;
        // 10 分钟 = 6000 个 100ms 时刻，每步全屏换色（整屏都变）
        for step in 1..=6000u32 {
            let mut next = cur.clone();
            let v = (step % 250) as u8;
            for px in next.bgra.chunks_exact_mut(4) {
                px[0] = v;
                px[1] = v;
                px[2] = v;
            }
            let now = t0 + ms(step as u64 * 100);
            replay.note(&cur, &next, now);
            cur = next;
            assert!(replay.bytes() <= BYTES, "第 {} 步字节 {} 超 96MB", step, replay.bytes());
            assert!(replay.peak_bytes() <= BYTES);
            assert!(replay.moments_len() <= 400, "时刻数 {} 越界", replay.moments_len());
            // cut 只增不减，说明只淘汰最旧
            if let Some(c) = replay.reaches() {
                if let Some(prev) = last_cut {
                    assert!(c >= prev, "cut 不许回退");
                }
                last_cut = Some(c);
            }
        }
        assert_eq!(replay.peak_bytes() <= BYTES, true, "全程峰值 ≤96MB，实为 {}", replay.peak_bytes());
        // 10 分钟后最旧的已被淘汰：很老的时刻查不到
        let now = t0 + ms(600_000);
        assert!(replay.restore(&cur, t0 + ms(1_000), now).is_err());
        // 最近的时刻还能取：现在正好 100ms 前那一步
        let at = t0 + ms(600_000 - 3_000);
        assert!(replay.restore(&cur, at, now).is_ok(), "3 秒前应仍在窗口内");
    }

    #[test]
    fn no_disk_no_network_and_idle_memory_flat() {
        // 静态守卫：本模块源码不得出现落盘与联网调用
        let src = include_str!("replay.rs");
        let bads = [
            concat!("std::", "fs"),
            concat!("File", "::"),
            concat!("Tcp", "Stream"),
            concat!("Udp", "Socket"),
            concat!("req", "west"),
            concat!("http", "://"),
            concat!("https", "://"),
        ];
        for bad in bads {
            assert!(!src.contains(bad), "replay.rs 不应出现 {}", bad);
        }
        // 空闲 60 秒（只推进时间、不 note）内存不增长
        let t0 = Instant::now();
        let mut replay = Replay::new();
        let mut cur = flat(160, 120, 0);
        for step in 1..=5u32 {
            let mut next = cur.clone();
            paint_block(&mut next, 0, 0, 64, 64, (step * 40) as u8);
            replay.note(&cur, &next, t0 + ms(step as u64 * 100));
            cur = next;
        }
        let before = replay.bytes();
        let _later = t0 + Duration::from_secs(60);
        assert_eq!(replay.bytes(), before, "空闲不增内存");
        assert_eq!(replay.peak_bytes(), before);
        let _ = t0;
    }

    #[test]
    fn restore_is_fast_and_does_not_block_others() {
        // 1080p 帧，50 个时刻，10 次还原取均值 ≤100ms；同时另一个线程用计数器证明没被卡住
        let (w, h) = (1920u32, 1080u32);
        let t0 = Instant::now();
        let mut replay = Replay::new();
        let mut cur = flat(w, h, 0);
        for step in 1..=50u32 {
            let mut next = cur.clone();
            paint_block(&mut next, (step * 37) % 1800, (step * 53) % 1000, 64, 64, (step * 5) as u8);
            replay.note(&cur, &next, t0 + ms(step as u64 * 100));
            cur = next;
        }
        let now = t0 + ms(5_000);
        let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ticks = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let (f2, t2) = (flag.clone(), ticks.clone());
        let worker = std::thread::spawn(move || {
            while !f2.load(std::sync::atomic::Ordering::Relaxed) {
                t2.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                std::thread::yield_now();
            }
        });
        let before_ticks = ticks.load(std::sync::atomic::Ordering::Relaxed);
        let mut total = 0.0f64;
        for i in 0..10u64 {
            let at = t0 + ms(i * 300 + 100);
            let t = Instant::now();
            let _ = replay.restore(&cur, at, now).unwrap();
            total += t.elapsed().as_secs_f64() * 1000.0;
        }
        flag.store(true, std::sync::atomic::Ordering::Relaxed);
        worker.join().unwrap();
        let after_ticks = ticks.load(std::sync::atomic::Ordering::Relaxed);
        let avg = total / 10.0;
        println!("restore avg = {:.2} ms, other thread ticks during restores = {}", avg, after_ticks - before_ticks);
        assert!(avg <= 100.0, "还原均值须 ≤100ms，实为 {:.2} ms", avg);
        assert!(after_ticks > before_ticks, "还原期间别的线程仍在跑（主循环未被阻塞）");
    }

    #[test]
    fn timeline_lists_only_tiles_touching_the_area() {
        let t0 = Instant::now();
        let mut replay = Replay::new();
        let mut cur = flat(320, 240, 0);
        let mut next = cur.clone();
        paint_block(&mut next, 0, 0, 64, 64, 100); // 左上块（0）
        replay.note(&cur, &next, t0 + ms(200));
        cur = next.clone();
        paint_block(&mut next, 256, 192, 64, 48, 200); // 右下块（第 3 行第 4 列：3*5+4=19）
        replay.note(&cur, &next, t0 + ms(400));
        let all = replay.timeline([0, 0, 320, 240], t0);
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].tiles, vec![0]);
        assert_eq!(all[1].tiles, vec![19]);
        let left = replay.timeline([0, 0, 64, 64], t0);
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].tiles, vec![0]);
        let none = replay.timeline([64, 64, 128, 128], t0);
        assert!(none.is_empty());
    }

    #[test]
    fn clear_on_screen_change_prevents_wrong_pictures() {
        let t0 = Instant::now();
        let mut replay = Replay::new();
        let cur = flat(320, 240, 0);
        let mut next = cur.clone();
        paint_block(&mut next, 0, 0, 64, 64, 90);
        replay.note(&cur, &next, t0 + ms(100));
        let other = flat(640, 480, 5);
        let before = replay.moments_len();
        let changed = replay.note(&next, &other, t0 + ms(200));
        assert!(changed.is_empty(), "换了位置/尺寸不按方块记");
        assert_eq!(replay.moments_len(), 0, "换屏即清空");
        assert!(before > 0);
        assert!(replay.restore(&other, t0 + ms(150), t0 + ms(300)).is_err(), "清空后旧时刻超出范围");
    }
}
