//! frame.rs — T-017 帧存储、方块差分与静止判断（学 SayHand frame.rs 的做法自研，不抄代码）。
//!
//! * `FrameStore` 只留**最新 1 帧**与**对比用的上一帧**（各一个 `Arc<Frame>`，恒 ≤2 个），
//!   绝不累积历史；收到一帧先缩到预算尺寸再与上一帧做 64×64 方块差分。
//! * 判"变/没变"：整屏按每隔一像素、每隔一行取样，变化样本占比 > 0.0005（0.05%）算变
//!   （光标闪一下不算）；某个区域按逐像素，变化占比 > 0.15 算变。
//! * 判"稳没稳"：最后一次变化后满 500ms 没有新变化即 `settled`。
//! * 缩放：高度不超 1080，总像素不超 1920×1080（4K → 1920×1080；竖屏 1080×1920 →
//!   608×1080，长边不超 1080）。
//! * 全程只在内存，不落盘、不联网。

#![allow(dead_code)]

use crate::capture::{BackendKind, Frame};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 画面高度上限（缩放后）。
pub const FULL_HEIGHT: u32 = 1080;
/// 总像素预算：16:9 的 1080p。
pub const MAX_PIXELS: f64 = 1920.0 * 1080.0;
/// 方块边长。
pub const TILE: usize = 64;
/// 整屏变化判据：变化样本占比超过它才算变（0.05%）。
pub const SCREEN_CHANGED: f64 = 0.0005;
/// 区域变化判据：区域内逐像素变化占比超过它才算变（15%）。
pub const REGION_CHANGED: f64 = 0.15;
/// 像素判为不同所需的通道差（任一通道差 > 24）。
pub const PIXEL_DELTA: u8 = 24;
/// 最后一次变化后满这么久即认为画面稳了。
pub const SETTLE_QUIET: Duration = Duration::from_millis(500);

/// 一帧要缩到的目标尺寸。
pub fn fit_size(w: u32, h: u32) -> (u32, u32) {
    if w == 0 || h == 0 {
        return (w, h);
    }
    let by_pixels = (MAX_PIXELS / (w as f64 * h as f64)).sqrt();
    let by_height = FULL_HEIGHT as f64 / h as f64;
    let k = 1.0_f64.min(by_pixels).min(by_height);
    if k >= 1.0 {
        return (w, h);
    }
    let tw = ((w as f64 * k).round() as u32).max(1).min(w);
    let th = ((h as f64 * k).round() as u32).max(1).min(h);
    (tw, th)
}

/// 最近邻缩小一份画面，原点、来源不变。
pub fn downsample(f: &Frame, tw: u32, th: u32) -> Frame {
    if tw == f.width && th == f.height {
        return f.clone();
    }
    let (sw, sh) = (f.width as usize, f.height as usize);
    let (dw, dh) = (tw as usize, th as usize);
    let xs: Vec<usize> = (0..dw).map(|x| (x * sw) / dw).collect();
    let ys: Vec<usize> = (0..dh).map(|y| (y * sh) / dh).collect();
    let mut out = vec![0u8; dw * dh * 4];
    for (dy, &sy) in ys.iter().enumerate() {
        let src_row = &f.bgra[sy * sw * 4..(sy + 1) * sw * 4];
        let dst_row = &mut out[dy * dw * 4..(dy + 1) * dw * 4];
        for (dx, &sx) in xs.iter().enumerate() {
            // 4 字节整像素搬运（x86 上就是一条 32 位 mov），1080p 一帧 2M 像素也能压在 8ms 内
            unsafe {
                std::ptr::copy_nonoverlapping(
                    src_row.as_ptr().add(sx * 4),
                    dst_row.as_mut_ptr().add(dx * 4),
                    4,
                );
            }
        }
    }
    Frame {
        width: tw,
        height: th,
        origin_x: f.origin_x,
        origin_y: f.origin_y,
        bgra: out,
        hwnd: f.hwnd,
        backend: f.backend,
        capture_us: f.capture_us,
    }
}

/// 按预算缩好的一帧（尺寸已合规就不动）。
pub fn fit_frame(f: &Frame) -> Frame {
    let (tw, th) = fit_size(f.width, f.height);
    downsample(f, tw, th)
}

/// 两个 BGRA 像素是否明显不同（任一通道差 > 24）。
#[inline]
pub fn pixels_differ(a: &[u8], b: &[u8]) -> bool {
    a[0].abs_diff(b[0]) > PIXEL_DELTA
        || a[1].abs_diff(b[1]) > PIXEL_DELTA
        || a[2].abs_diff(b[2]) > PIXEL_DELTA
}

fn same_place(a: &Frame, b: &Frame) -> bool {
    a.width == b.width
        && a.height == b.height
        && a.origin_x == b.origin_x
        && a.origin_y == b.origin_y
}

/// 方块行列数。
pub fn tiles_of(w: u32, h: u32) -> (usize, usize) {
    (
        (w as usize).div_ceil(TILE),
        (h as usize).div_ceil(TILE),
    )
}

/// 取样像素总数（每隔一像素、每隔一行）。
pub fn samples_of(w: u32, h: u32) -> usize {
    (w as usize).div_ceil(2) * (h as usize).div_ceil(2)
}

/// 每块的变化样本数（每隔一像素、每隔一行取样）；两张画的位置或尺寸不同返回 None。
pub fn tile_diff(a: &Frame, b: &Frame) -> Option<Vec<u16>> {
    if !same_place(a, b) {
        return None;
    }
    let (tw, th) = tiles_of(a.width, a.height);
    let mut out = vec![0u16; tw * th];
    let row = a.width as usize * 4;
    for y in (0..a.height as usize).step_by(2) {
        let (ra, rb) = (
            &a.bgra[y * row..(y + 1) * row],
            &b.bgra[y * row..(y + 1) * row],
        );
        let ty = y / TILE;
        let line = &mut out[ty * tw..(ty + 1) * tw];
        for x in (0..a.width as usize).step_by(2) {
            let i = x * 4;
            if pixels_differ(&ra[i..i + 4], &rb[i..i + 4]) {
                line[x / TILE] += 1;
            }
        }
    }
    Some(out)
}

/// 整屏变化样本占比（0–1）；不同位置/尺寸返回 None。
pub fn changed_fraction(a: &Frame, b: &Frame) -> Option<f64> {
    let t = tile_diff(a, b)?;
    let sum: u32 = t.iter().map(|&n| n as u32).sum();
    let total = samples_of(a.width, a.height).max(1);
    Some(sum as f64 / total as f64)
}

/// 整屏算不算变了（超过 0.05% 取样像素明显不同）。
pub fn is_screen_changed(a: &Frame, b: &Frame) -> Option<bool> {
    Some(changed_fraction(a, b)? > SCREEN_CHANGED)
}

/// 区域变化占比（区域用桌面坐标 [左, 上, 右, 下]，逐像素比）；不同位置/尺寸返回 None。
pub fn region_fraction(a: &Frame, b: &Frame, rect: [i32; 4]) -> Option<f64> {
    if !same_place(a, b) {
        return None;
    }
    let [l, t, r, bm] = rect;
    let x0 = (l - a.origin_x).clamp(0, a.width as i32) as usize;
    let x1 = (r - a.origin_x).clamp(0, a.width as i32) as usize;
    let y0 = (t - a.origin_y).clamp(0, a.height as i32) as usize;
    let y1 = (bm - a.origin_y).clamp(0, a.height as i32) as usize;
    if x1 <= x0 || y1 <= y0 {
        return Some(0.0);
    }
    let row = a.width as usize * 4;
    let (mut n, mut d) = (0u32, 0u32);
    for y in y0..y1 {
        let ra = &a.bgra[y * row..(y + 1) * row];
        let rb = &b.bgra[y * row..(y + 1) * row];
        for x in x0..x1 {
            let i = x * 4;
            n += 1;
            if pixels_differ(&ra[i..i + 4], &rb[i..i + 4]) {
                d += 1;
            }
        }
    }
    Some(if n == 0 { 0.0 } else { d as f64 / n as f64 })
}

/// 区域算不算变了（逐像素变化占比超过 15%）。
pub fn is_region_changed(a: &Frame, b: &Frame, rect: [i32; 4]) -> Option<bool> {
    Some(region_fraction(a, b, rect)? > REGION_CHANGED)
}

/// 最后一次变化后满 500ms 即稳了。
pub fn settled_after(last_change: Option<Instant>, now: Instant) -> bool {
    last_change.is_some_and(|t| now.saturating_duration_since(t) >= SETTLE_QUIET)
}

struct Inner {
    latest: Option<Arc<Frame>>,
    prev: Option<Arc<Frame>>,
    last_change: Option<Instant>,
    changed_tiles: Vec<usize>,
    pushes: u64,
    changes: u64,
}

/// 只留最新 1 帧 + 上一帧的帧存储。线程安全，可直接当 `watch::FrameSink` 用。
pub struct FrameStore {
    inner: Mutex<Inner>,
}

impl Default for FrameStore {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameStore {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner {
                latest: None,
                prev: None,
                last_change: None,
                changed_tiles: Vec::new(),
                pushes: 0,
                changes: 0,
            }),
        }
    }

    /// 收一帧（缩到预算尺寸）：与上一帧比，更新"哪些块变了/何时最后变过"。
    /// 返回这一帧算不算"变了"。
    pub fn push(&self, frame: Frame) -> bool {
        self.push_at(frame, Instant::now())
    }

    /// 同 `push`，时间由调用方给（测试用）。
    pub fn push_at(&self, frame: Frame, now: Instant) -> bool {
        let scaled = fit_frame(&frame);
        let mut g = self.inner.lock().unwrap();
        let (tw, th) = tiles_of(scaled.width, scaled.height);
        let (changed, tiles) = match g.latest.as_ref() {
            None => (true, (0..tw * th).collect::<Vec<_>>()),
            Some(last) => match tile_diff(last, &scaled) {
                None => (true, (0..tw * th).collect::<Vec<_>>()),
                Some(counts) => {
                    let sum: u32 = counts.iter().map(|&n| n as u32).sum();
                    let total = samples_of(scaled.width, scaled.height).max(1);
                    let changed = sum as f64 / total as f64 > SCREEN_CHANGED;
                    let idx: Vec<usize> = counts
                        .iter()
                        .enumerate()
                        .filter(|(_, &n)| n > 0)
                        .map(|(i, _)| i)
                        .collect();
                    (changed, idx)
                }
            },
        };
        if changed {
            g.last_change = Some(now);
            g.changes += 1;
            g.changed_tiles = tiles;
        } else {
            g.changed_tiles.clear();
        }
        g.prev = g.latest.clone();
        g.latest = Some(Arc::new(scaled));
        g.pushes += 1;
        changed
    }

    /// 最新一帧（已缩放）。
    pub fn latest(&self) -> Option<Arc<Frame>> {
        self.inner.lock().unwrap().latest.clone()
    }

    /// 上一帧（对比用），只留这一张。
    pub fn previous(&self) -> Option<Arc<Frame>> {
        self.inner.lock().unwrap().prev.clone()
    }

    /// 当前持有的帧对象数（恒 ≤2）。
    pub fn held_frames(&self) -> usize {
        let g = self.inner.lock().unwrap();
        g.latest.is_some() as usize + g.prev.is_some() as usize
    }

    /// 最近一次 push 里变过的方块编号（行优先：y * tw + x）。
    pub fn changed_tiles(&self) -> Vec<usize> {
        self.inner.lock().unwrap().changed_tiles.clone()
    }

    /// 最近一次变化的时刻。
    pub fn last_change(&self) -> Option<Instant> {
        self.inner.lock().unwrap().last_change
    }

    /// 到 `now` 为止画面稳没稳（最后一次变化后已满 500ms）。
    pub fn settled(&self, now: Instant) -> bool {
        settled_after(self.inner.lock().unwrap().last_change, now)
    }

    pub fn pushes(&self) -> u64 {
        self.inner.lock().unwrap().pushes
    }

    pub fn changes(&self) -> u64 {
        self.inner.lock().unwrap().changes
    }
}

/// 接 T-016 连续抓屏：每抓到的帧直接 `store.push(frame)` 即可。
impl crate::watch::FrameSink for FrameStore {
    fn push(&self, frame: Frame) {
        FrameStore::push(self, frame);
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

    fn set(f: &mut Frame, x: u32, y: u32, v: u8) {
        let i = ((y as usize) * f.width as usize + x as usize) * 4;
        f.bgra[i] = v;
        f.bgra[i + 1] = v;
        f.bgra[i + 2] = v;
    }

    /// 在偶坐标上铺 n 个白点（取样一定看得到），mode 决定铺法。
    fn spread_points(f: &mut Frame, n: usize, mode: usize) {
        let cols = (f.width / 2) as usize;
        let rows = (f.height / 2) as usize;
        let total = cols * rows;
        let mut placed = 0usize;
        let mut k = 0usize;
        while placed < n && k < total * 4 {
            let idx = match mode {
                0 => k % total,
                1 => total - 1 - (k % total),
                2 => (k * 7919 + 13) % total,
                _ => (k % rows) * cols + (k % cols),
            };
            let (cx, cy) = (idx % cols, idx / cols);
            set(f, (cx * 2) as u32, (cy * 2) as u32, 255);
            placed += 1;
            k += 1;
        }
    }

    #[test]
    fn fit_size_five_shapes() {
        assert_eq!(fit_size(3840, 2160), (1920, 1080), "4K 缩到 1920x1080");
        assert_eq!(fit_size(2560, 1440), (1920, 1080), "1440p 缩到 1920x1080");
        assert_eq!(fit_size(1920, 1080), (1920, 1080), "1080p 原样");
        let (w, h) = fit_size(1080, 1920);
        assert_eq!((w, h), (608, 1080), "竖屏 1080x1920 长边不超 1080");
        let (w, h) = fit_size(3440, 1440);
        assert!(h <= 1080 && (w as f64) * (h as f64) <= MAX_PIXELS * 1.001, "带鱼屏在预算内：{}x{}", w, h);
        for (w, h) in [(3840u32, 2160u32), (2560, 1440), (1920, 1080), (1080, 1920), (3440, 1440)] {
            let (tw, th) = fit_size(w, h);
            assert!(th <= FULL_HEIGHT, "{}x{} -> {}x{} 高度超 1080", w, h, tw, th);
            let ratio = tw as f64 / w as f64;
            let ratio_h = th as f64 / h as f64;
            assert!((ratio - ratio_h).abs() < 0.01, "长宽比误差 ≤1%：{}x{} -> {}x{}", w, h, tw, th);
        }
    }

    #[test]
    fn change_judging_20_cases() {
        let (w, h) = (512u32, 512u32);
        let total_samples = samples_of(w, h);
        let mut ok = 0usize;
        // 整屏：0.03% / 0.07% / 0.1% × 4 种铺法 = 12 例
        for &(frac, expect) in &[(0.0003f64, false), (0.0007, true), (0.001, true)] {
            let n = (frac * total_samples as f64).round() as usize;
            for mode in 0..4 {
                let a = flat(w, h, 0);
                let mut b = flat(w, h, 0);
                spread_points(&mut b, n, mode);
                let changed = is_screen_changed(&a, &b).unwrap();
                if changed == expect {
                    ok += 1;
                } else {
                    println!("screen frac {:.4} mode {} -> {} (expect {})", frac, mode, changed, expect);
                }
            }
        }
        // 块：64×64 方块内 10% / 20% × 4 种铺法 = 8 例
        for &(frac, expect) in &[(0.10f64, false), (0.20, true)] {
            let n = (frac * (64.0 * 64.0)) as usize;
            for mode in 0..4 {
                let mut b = flat(w, h, 0);
                let a = flat(w, h, 0);
                let mut placed = 0usize;
                let mut k = 0usize;
                while placed < n {
                    let idx = match mode {
                        0 => k,
                        1 => (64 * 64 - 1) - k,
                        2 => (k * 37 + 11) % (64 * 64),
                        _ => (k % 64) + ((k / 64) % 64) * 64,
                    };
                    let (x, y) = ((idx % 64) as u32, (idx / 64) as u32);
                    set(&mut b, x, y, 255);
                    placed += 1;
                    k += 1;
                    if k > 64 * 64 * 2 {
                        break;
                    }
                }
                let changed = is_region_changed(&a, &b, [0, 0, 64, 64]).unwrap();
                if changed == expect {
                    ok += 1;
                } else {
                    println!("block frac {:.2} mode {} -> {} (expect {})", frac, mode, changed, expect);
                }
            }
        }
        assert_eq!(ok, 20, "20 个判变用例须 20/20 判对");
    }

    #[test]
    fn settled_within_500ms_of_last_change_10_of_10() {
        let mut ok = 0;
        for i in 0..10u32 {
            let store = FrameStore::new();
            let t0 = Instant::now();
            let a = flat(256, 256, 0);
            let mut b = flat(256, 256, 0);
            for y in 0..64 {
                for x in 0..64 {
                    set(&mut b, x + i, y, 255);
                }
            }
            store.push_at(a, t0);
            store.push_at(b, t0 + Duration::from_secs(1));
            let changed_at = store.last_change().unwrap();
            assert!(!store.settled(changed_at + Duration::from_millis(499)));
            if store.settled(changed_at + Duration::from_millis(500)) {
                ok += 1;
            }
        }
        assert_eq!(ok, 10);
    }

    #[test]
    fn never_settled_while_scrolling_or_animating_10_of_10() {
        let mut ok = 0;
        let store = FrameStore::new();
        let t0 = Instant::now();
        store.push_at(flat(256, 256, 0), t0);
        for step in 1..=10u32 {
            let mut f = flat(256, 256, 0);
            let v = if step % 2 == 0 { 200 } else { 255 };
            for y in 0..64 {
                for x in 0..64 {
                    set(&mut f, x + (step % 32), y + (step % 16), v);
                }
            }
            let now = t0 + Duration::from_millis(step as u64 * 100);
            store.push_at(f, now);
            if !store.settled(now) && !store.settled(now + Duration::from_millis(99)) {
                ok += 1;
            }
        }
        assert_eq!(ok, 10, "滚动/动画期间不报 settled");
    }

    #[test]
    fn store_keeps_at_most_two_frames_forever() {
        let store = FrameStore::new();
        let t0 = Instant::now();
        for i in 0..500u32 {
            let mut f = flat(320, 240, 0);
            // 每帧都改满一块，必判"变了"
            for y in 0..64 {
                for x in 0..64 {
                    set(&mut f, (x + i) % 320, y, 255);
                }
            }
            store.push_at(f, t0 + Duration::from_millis(i as u64 * 33));
            assert!(store.held_frames() <= 2, "第 {} 帧后持有了 {} 个帧对象", i, store.held_frames());
            assert!(store.latest().is_some());
        }
        assert_eq!(store.held_frames(), 2, "连推 500 帧只持有最新 + 上一帧");
        assert_eq!(store.pushes(), 500);
        assert!(store.changes() > 0);
        // 帧尺寸始终在预算内
        let l = store.latest().unwrap();
        assert!(l.height <= 1080 && (l.width as f64 * l.height as f64) <= MAX_PIXELS * 1.001);
    }

    #[test]
    fn scale_and_diff_p95_under_8ms() {
        // 4K 一帧 → 缩到 1920x1080 → 与另一张做方块差分，循环 30 次取 P95
        let mut src = flat(3840, 2160, 10);
        for y in (0..2160).step_by(97) {
            for x in (0..3840).step_by(89) {
                set(&mut src, x, y, 240);
            }
        }
        let scaled = fit_frame(&src);
        let mut other = scaled.clone();
        for y in (0..1080).step_by(50) {
            for x in (0..1920).step_by(53) {
                set(&mut other, x, y, 250);
            }
        }
        let mut times: Vec<f64> = Vec::new();
        for _ in 0..30 {
            let t = Instant::now();
            let s = fit_frame(&src);
            let d = tile_diff(&s, &other).unwrap();
            let _ = d.iter().map(|&n| n as u32).sum::<u32>();
            times.push(t.elapsed().as_secs_f64() * 1000.0);
        }
        times.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let p95 = times[(times.len() * 95 / 100).min(times.len() - 1)];
        println!("scale+diff p95 = {:.2} ms (debug={})", p95, cfg!(debug_assertions));
        if cfg!(debug_assertions) {
            assert!(p95 < 500.0, "调试版仅做冒烟，实测 {:.1} ms", p95);
        } else {
            assert!(p95 <= 8.0, "发布版 P95 须 ≤8ms，实测 {:.2} ms", p95);
        }
    }

    #[test]
    fn watching_into_store_keeps_two_frames_and_flat_handles() {
        use crate::watch::{spawn_with, Display, Factory, FrameSource, Grab, View};
        use windows::Win32::System::Threading::{GetCurrentProcess, GetGuiResources, GR_GDIOBJECTS};

        struct Src {
            at: usize,
        }
        impl FrameSource for Src {
            fn kind(&self) -> BackendKind {
                BackendKind::Fake
            }
            fn grab(&mut self, _wait_ms: u32) -> Grab {
                let mut f = flat(320, 240, 0);
                let x = (self.at % 200) as u32;
                for y in 0..32 {
                    for xx in 0..32 {
                        set(&mut f, (x + xx) % 320, y, 255);
                    }
                }
                self.at += 1;
                Grab::Frame(f)
            }
        }
        let factory: Factory = Arc::new(|_d: &Display, _i: usize, _dxgi: bool| {
            Ok(Box::new(Src { at: 0 }) as Box<dyn FrameSource>)
        });
        let handles = || unsafe { GetGuiResources(GetCurrentProcess(), GR_GDIOBJECTS) };
        let before = handles();
        let store = Arc::new(FrameStore::new());
        let view = Arc::new(View::new(vec![Display {
            x: 0,
            y: 0,
            w: 320,
            h: 240,
            scale: 100,
            primary: true,
        }]));
        let mut h = spawn_with(view, 50, store.clone(), factory, Duration::from_millis(0));
        h.set_active(true);
        std::thread::sleep(Duration::from_millis(1200));
        let mid = store.pushes();
        assert!(mid >= 20, "应收到 ≥20 帧，实得 {}", mid);
        assert_eq!(store.held_frames(), 2, "只看最新与上一帧");
        h.set_active(false);
        h.stop();
        let after = handles();
        let delta = if after >= before { after - before } else { before - after };
        assert!(delta <= 2, "GDI 句柄差 {} 应 ≤2", delta);
        assert_eq!(store.held_frames(), 2, "停下后仍只留 2 帧");
    }
}
