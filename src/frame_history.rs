//! frame_history.rs — T-019 静止画面历史（学 SayHand frame_history.rs 的做法自研，不抄代码）。
//!
//! * 画面**停住满 700ms** 才留一张 JPEG（质量 85，按 1080 高度预算缩放）；闪过一下的菜单不留。
//! * 和上一次的 96×54 亮度格比，格子亮度差 >6 的格数占比 ≤3% 就算「同一页」，同一页只留 1 张（新图换旧图、编号不变）。
//! * 最多留 40 张；每张 30 分钟（1800 秒）过期，过期的不给取、也不列给模型。
//! * 给模型的清单只列最近 12 张（越新的越靠后），排除与当前画面同页的那张。
//! * 模型按编号取回整张 JPEG；编号对不上或已过期，明确报错、不返回错图。
//! * 1080p 每张 ≤200KB：q85 超过 200KB 就逐级降质量（80、75……40），还超就把画面比例缩一档再编码，直到 ≤200KB。
//! * 全程只在内存，不落盘、不联网（见测试 `stays_in_memory_...` 的静态守卫）。

#![allow(dead_code)]

use crate::capture::Frame;
use crate::frame::{downsample, fit_frame, is_screen_changed, FrameStore};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 画面停住这么久才留一张。
pub const STILL: Duration = Duration::from_millis(700);
/// 看屏幕的间隔。
pub const EVERY: Duration = Duration::from_millis(200);
/// 最多留这么多张。
pub const MOST: usize = 40;
/// 一张图留 30 分钟。
pub const OLDEST: Duration = Duration::from_secs(1800);
/// 一次最多列给模型看这么多张。
pub const LISTED: usize = 12;
/// JPEG 质量。
pub const QUALITY: u8 = 85;
/// 两页是不是同一页：亮度格不同的占比不超过它。
pub const SAME: f64 = 0.03;
/// 缩略亮度格的列数、行数。
pub const CELLS: (usize, usize) = (96, 54);
/// 差多少亮度才算这格变了。
pub const CELL_DELTA: u8 = 6;
/// 一张 JPEG 的大小上限（200KB）。
pub const MAX_JPEG: usize = 200 * 1024;

/// 96×54 个亮度值。
pub type Thumb = Vec<u8>;

/// 一屏画面的亮度格子（96×54）：每格取其中一部分像素的平均亮度（0.25B + 0.5G + 0.25R）。
pub fn thumb(f: &Frame) -> Thumb {
    let (w, h) = (f.width as usize, f.height as usize);
    let mut out = Vec::with_capacity(CELLS.0 * CELLS.1);
    if w == 0 || h == 0 || f.bgra.len() < w * h * 4 {
        return vec![0u8; CELLS.0 * CELLS.1];
    }
    for cy in 0..CELLS.1 {
        let y0 = cy * h / CELLS.1;
        let y1 = (cy + 1) * h / CELLS.1;
        for cx in 0..CELLS.0 {
            let x0 = cx * w / CELLS.0;
            let x1 = (cx + 1) * w / CELLS.0;
            let (mut sum, mut n) = (0u32, 0u32);
            for y in (y0..y1).step_by(2) {
                let row = y * w * 4;
                for x in (x0..x1).step_by(2) {
                    let i = row + x * 4;
                    sum += (f.bgra[i] as u32 + 2 * f.bgra[i + 1] as u32 + f.bgra[i + 2] as u32) / 4;
                    n += 1;
                }
            }
            out.push(if n == 0 { 0 } else { (sum / n) as u8 });
        }
    }
    out
}

/// 两页不同的格子占比（0–1）：格子亮度差 >6 才算不同。
pub fn differ(a: &Thumb, b: &Thumb) -> f64 {
    if a.is_empty() || a.len() != b.len() {
        return 1.0;
    }
    let mut d = 0usize;
    for (x, y) in a.iter().zip(b.iter()) {
        if x.abs_diff(*y) > CELL_DELTA {
            d += 1;
        }
    }
    d as f64 / a.len() as f64
}

/// 屏的坐标（左上角原点）：多屏时每个屏原点不同，拿它当「哪块屏」。
pub fn place_of(f: &Frame) -> (i32, i32) {
    (f.origin_x, f.origin_y)
}

/// 按给定质量编码一张 JPEG（BGRA 原样给 jpeg-encoder，无额外转换）。
pub fn encode_jpeg(f: &Frame, quality: u8) -> Option<Vec<u8>> {
    if f.width == 0 || f.height == 0 || f.width > 0xffff || f.height > 0xffff {
        return None;
    }
    let mut out = Vec::new();
    jpeg_encoder::Encoder::new(&mut out, quality)
        .encode(&f.bgra, f.width as u16, f.height as u16, jpeg_encoder::ColorType::Bgra)
        .ok()?;
    Some(out)
}

/// 一帧 → 一张 ≤200KB 的 JPEG。返回 (字节, 宽, 高, 实际质量)。
///
/// 先按高度 1080 预算缩放，q85 编码；超过 200KB 就每次降 5（最低 40），
/// 仍超就把尺寸缩到 0.7 倍再从头来；直到 ≤200KB（最小缩到 480 宽，兜底 q25）。
pub fn bounded_jpeg(f: &Frame, quality: u8) -> Option<(Vec<u8>, u32, u32, u8)> {
    let mut cur = fit_frame(f);
    let top = quality.clamp(1, 100);
    loop {
        let mut q = top;
        loop {
            let bytes = encode_jpeg(&cur, q)?;
            if bytes.len() <= MAX_JPEG {
                return Some((bytes, cur.width, cur.height, q));
            }
            if q <= 40 {
                break;
            }
            q = q.saturating_sub(5).max(40);
        }
        if cur.width <= 480 || cur.height <= 270 {
            let bytes = encode_jpeg(&cur, 25)?;
            return Some((bytes, cur.width, cur.height, 25));
        }
        let tw = ((cur.width as f64 * 0.7) as u32).max(1);
        let th = ((cur.height as f64 * 0.7) as u32).max(1);
        cur = downsample(&cur, tw, th);
    }
}

/// 一页：一次「停住的画面」。
#[derive(Clone)]
pub struct Page {
    /// 编号，从 1 开始只增不减。
    pub id: i32,
    /// 当时前台窗口的标题。
    pub title: String,
    /// 哪块屏（左原点）。
    pub place: (i32, i32),
    /// 第一次看到这一页。
    pub first: Instant,
    /// 最后一次还看到这一页。
    pub last: Instant,
    /// 亮度格子。
    pub thumb: Thumb,
    /// JPEG 字节（只读共享）。
    pub jpeg: Arc<Vec<u8>>,
    /// 编码后的宽、高。
    pub width: u32,
    pub height: u32,
    /// 实际用的质量（85 是没降质；超 200KB 会低一些）。
    pub quality: u8,
}

struct Kept {
    pages: VecDeque<Page>,
    count: i32,
    bytes: usize,
    peak: usize,
}

/// 画面历史（线程安全，只在内存）。
pub struct Pages {
    inner: Mutex<Kept>,
}

impl Default for Pages {
    fn default() -> Self {
        Self {
            inner: Mutex::new(Kept { pages: VecDeque::new(), count: 0, bytes: 0, peak: 0 }),
        }
    }
}

fn weight(p: &Page) -> usize {
    p.jpeg.len() + p.thumb.len()
}

fn recount(k: &mut Kept) {
    k.bytes = k.pages.iter().map(weight).sum();
    if k.bytes > k.peak {
        k.peak = k.bytes;
    }
}

fn clip(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

impl Pages {
    pub fn new() -> Self {
        Self::default()
    }

    /// 起一个看屏幕的线程：每 200ms 看一次 `store.latest()`，真的停满 700ms 才留。
    /// `title` 取当时前台窗口的标题。返回的历史不会自己停，外部把它丢掉（Arc 计数归零）线程就退出。
    pub fn start(store: Arc<FrameStore>, title: impl Fn() -> String + Send + 'static) -> Arc<Self> {
        let pages = Arc::new(Self::default());
        let weak = Arc::downgrade(&pages);
        std::thread::spawn(move || {
            let mut watcher = Watcher::default();
            loop {
                std::thread::sleep(EVERY);
                let Some(me) = weak.upgrade() else { break };
                let Some(f) = store.latest() else { continue };
                let t = title();
                watcher.tick(&me, &f, &t, Instant::now());
            }
        });
        pages
    }

    /// 留一张（或把同页的旧图换成新图）。`since` 是这一页开始停住的时刻。返回它的编号。
    pub fn keep_at(&self, f: &Frame, title: &str, since: Instant, now: Instant) -> Option<i32> {
        let (raw, w, h, q) = bounded_jpeg(f, QUALITY)?;
        let jpeg = Arc::new(raw);
        let th = thumb(f);
        let place = place_of(f);
        let mut k = self.inner.lock().unwrap();
        k.pages.retain(|p| now.saturating_duration_since(p.last) < OLDEST);
        let known = k.pages.iter().position(|p| p.place == place && differ(&p.thumb, &th) <= SAME);
        let id = match known {
            Some(i) => {
                let mut p = k.pages.remove(i).unwrap();
                let id = p.id;
                p.title = clip(title, 60);
                p.last = now;
                p.thumb = th;
                p.jpeg = jpeg;
                p.width = w;
                p.height = h;
                p.quality = q;
                k.pages.push_back(p);
                id
            }
            None => {
                k.count += 1;
                let id = k.count;
                k.pages.push_back(Page {
                    id,
                    title: clip(title, 60),
                    place,
                    first: since,
                    last: now,
                    thumb: th,
                    jpeg,
                    width: w,
                    height: h,
                    quality: q,
                });
                id
            }
        };
        while k.pages.len() > MOST {
            k.pages.pop_front();
        }
        recount(&mut k);
        Some(id)
    }

    /// 这一页还在屏幕上：续期（不让它 30 分钟过期）。
    pub fn still_there_at(&self, id: i32, now: Instant) {
        let mut k = self.inner.lock().unwrap();
        if let Some(p) = k.pages.iter_mut().find(|p| p.id == id) {
            p.last = now;
        }
    }

    /// 清掉超过 30 分钟的。
    pub fn expire_at(&self, now: Instant) {
        let mut k = self.inner.lock().unwrap();
        let before = k.pages.len();
        k.pages.retain(|p| now.saturating_duration_since(p.last) < OLDEST);
        if k.pages.len() != before {
            recount(&mut k);
        }
    }

    /// 已发出的最大编号（不一定还在留存内）。
    pub fn newest(&self) -> i32 {
        self.inner.lock().unwrap().count
    }

    /// 现在留着几张。
    pub fn len(&self) -> usize {
        self.inner.lock().unwrap().pages.len()
    }

    /// 编号从小到大（留着的那几张）。
    pub fn ids(&self) -> Vec<i32> {
        self.inner.lock().unwrap().pages.iter().map(|p| p.id).collect()
    }

    /// 现在所有留存 JPEG + 亮度格一共多少字节。
    pub fn bytes(&self) -> usize {
        self.inner.lock().unwrap().bytes
    }

    /// 历史峰值（字节）。
    pub fn peak_bytes(&self) -> usize {
        self.inner.lock().unwrap().peak
    }

    /// 一张 JPEG 多少字节。
    pub fn jpeg_bytes(&self, id: i32) -> Option<usize> {
        self.inner.lock().unwrap().pages.iter().find(|p| p.id == id).map(|p| p.jpeg.len())
    }

    /// 一张实际用的质量。
    pub fn quality_of(&self, id: i32) -> Option<u8> {
        self.inner.lock().unwrap().pages.iter().find(|p| p.id == id).map(|p| p.quality)
    }

    /// 一张是不是被降过尺寸/质量。
    pub fn size_of(&self, id: i32) -> Option<(u32, u32)> {
        self.inner.lock().unwrap().pages.iter().find(|p| p.id == id).map(|p| (p.width, p.height))
    }

    /// 按编号取回整张 JPEG（不管过没过期，纯取值）。
    pub fn get(&self, id: i32) -> Option<Arc<Vec<u8>>> {
        self.inner.lock().unwrap().pages.iter().find(|p| p.id == id).map(|p| p.jpeg.clone())
    }

    /// 模型按编号取回整张。过期或编号对不上都明确报错，绝不返回别的图。
    pub fn look_back(&self, id: i32, now: Instant) -> Result<Arc<Vec<u8>>, String> {
        let k = self.inner.lock().unwrap();
        match k.pages.iter().find(|p| p.id == id) {
            Some(p) if now.saturating_duration_since(p.last) < OLDEST => Ok(p.jpeg.clone()),
            Some(_) => Err(format!("第 {id} 号画面已超过 30 分钟，不再保留（最近编号 {}）", k.count)),
            None => Err(format!("没有第 {id} 号画面（可回看的编号 1–{}，且只在最近 30 分钟内）", k.count)),
        }
    }

    /// 列给模型的清单文本（按编号 excluded 之后、与当前画面不同页的最近 12 张）。空串表示没有。
    pub fn list_at(&self, now_frame: &Frame, after: i32, now: Instant) -> String {
        let t = thumb(now_frame);
        let place = place_of(now_frame);
        let k = self.inner.lock().unwrap();
        let old: Vec<&Page> = k
            .pages
            .iter()
            .filter(|p| {
                p.id > after
                    && now.saturating_duration_since(p.last) < OLDEST
                    && (p.place != place || differ(&p.thumb, &t) > SAME)
            })
            .collect();
        if old.is_empty() {
            return String::new();
        }
        let mut s = String::from("之前的画面（越新的越靠后；按编号取回整张）：");
        for p in &old[old.len().saturating_sub(LISTED)..] {
            s += &format!(
                "\n- {}：{:?}，{} 秒前，当时停留 {} 秒",
                p.id,
                clip(&p.title, 60),
                now.saturating_duration_since(p.last).as_secs(),
                p.last.saturating_duration_since(p.first).as_secs()
            );
        }
        s
    }

    pub fn list(&self, now_frame: &Frame, after: i32) -> String {
        self.list_at(now_frame, after, Instant::now())
    }
}

/// 「画面有没有停够 700ms」的判定器（线程里用，也能拿假时间手测）。
#[derive(Default)]
pub struct Watcher {
    seen: Option<Seen>,
}

struct Seen {
    frame: Arc<Frame>,
    place: (i32, i32),
    since: Instant,
    title: String,
    id: Option<i32>,
}

impl Watcher {
    /// 看一次：同一位置、画面没变（按 T-017 的整屏变化判据）就累计静止时间；
    /// 满 700ms 还没存过就存一张；变了或换了屏就从头计时。
    /// 返回这次新存的编号（没新存就 None）。
    pub fn tick(&mut self, pages: &Pages, f: &Arc<Frame>, title: &str, now: Instant) -> Option<i32> {
        let place = place_of(f);
        let prev = self.seen.take();
        let kept = match prev {
            Some(mut s) if s.place == place && is_screen_changed(&s.frame, f) == Some(false) => {
                let mut kept = None;
                match s.id {
                    Some(id) => pages.still_there_at(id, now),
                    None if now.saturating_duration_since(s.since) >= STILL => {
                        kept = pages.keep_at(f, &s.title, s.since, now);
                        s.id = kept;
                    }
                    None => {}
                }
                s.title = clip(title, 60);
                self.seen = Some(s);
                kept
            }
            _ => {
                self.seen = Some(Seen {
                    frame: f.clone(),
                    place,
                    since: now,
                    title: clip(title, 60),
                    id: None,
                });
                None
            }
        };
        kept
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::BackendKind;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn flat(w: u32, h: u32, v: u8) -> Frame {
        let mut bgra = vec![0u8; (w as usize) * (h as usize) * 4];
        for px in bgra.chunks_exact_mut(4) {
            px[0] = v;
            px[1] = v;
            px[2] = v;
            px[3] = 255;
        }
        Frame::new(w, h, 0, 0, bgra, 0, BackendKind::Fake)
    }

    fn fill_rect(f: &mut Frame, x: u32, y: u32, rw: u32, rh: u32, b: u8, g: u8, r: u8) {
        let x1 = (x + rw).min(f.width);
        let y1 = (y + rh).min(f.height);
        for yy in y..y1 {
            for xx in x..x1 {
                let i = ((yy as usize) * (f.width as usize) + xx as usize) * 4;
                f.bgra[i] = b;
                f.bgra[i + 1] = g;
                f.bgra[i + 2] = r;
                f.bgra[i + 3] = 255;
            }
        }
    }

    /// 造一张「桌面样」的图：灰底、任务栏、白色主窗 + 标题条、十几行文字样条纹、右侧小窗。seed 不同内容不同。
    fn desktop(w: u32, h: u32, seed: u32) -> Frame {
        let mut f = flat(w, h, 238);
        fill_rect(&mut f, 0, 0, w, h / 20, 48, 48, 58);
        let x = (seed % 3) * w / 40;
        let y = h / 12 + (seed % 4) * h / 70;
        let ww = w / 2;
        let wh = h * 3 / 5;
        fill_rect(&mut f, x, y, ww, wh, 255, 255, 255);
        let title_r = (70 + seed * 37 % 130) as u8;
        fill_rect(&mut f, x, y, ww, h / 20, 80, 140, title_r);
        let mut s = seed.wrapping_mul(2654435761).wrapping_add(1);
        for line in 0..14u32 {
            s = s.wrapping_mul(1103515245).wrapping_add(12345);
            let len = (ww * 2 / 3) * (1 + (s >> 16) % 3) / 4;
            let ly = y + h / 16 + line * (h / 22);
            if ly + h / 40 < y + wh {
                fill_rect(&mut f, x + w / 60, ly, len, h / 48, 62, 62, 72);
            }
        }
        let (bx, by, bw, bh) = (w * 3 / 5, h / 3, w / 4, h / 3);
        fill_rect(&mut f, bx, by, bw, bh, 40, (80 + (seed % 5) * 30) as u8, 130);
        fill_rect(&mut f, bx + bw / 10, by + bh / 8, bw / 2, bh / 6, 240, 240, 250);
        // 大色块：每页位置/大小不同、颜色深，保证换页一眼能判出来
        let bw2 = w * (3 + (seed * 7 % 3)) / 10;
        let bh2 = h * (3 + (seed * 11 % 3)) / 10;
        let bx2 = ((seed * 13) % 7) * (w - bw2) / 7;
        let by2 = ((seed * 17) % 5) * (h - bh2) / 5;
        fill_rect(&mut f, bx2, by2, bw2, bh2, 40 + (seed % 60) as u8, 50 + (seed * 3 % 60) as u8, 60 + (seed * 7 % 60) as u8);
        f
    }

    /// 同一页的轻微抖动：光标闪一下、小提示条，变化面积都很小。
    fn jitter(base: &Frame, k: u32) -> Frame {
        let mut f = base.clone();
        let x = 20 + k * 30;
        let y = base.height - 40;
        fill_rect(&mut f, x, y, 8, 16, 20, 20, 20);
        if k % 2 == 0 {
            fill_rect(&mut f, x + 20, y.saturating_sub(20), 80, 24, 250, 250, 210);
        }
        f
    }

    /// 弹窗：屏幕上多出一块 1/3 宽、3/10 高的窗口。
    fn popup(base: &Frame, k: u32) -> Frame {
        let mut f = base.clone();
        let pw = base.width / 3;
        let ph = base.height * 3 / 10;
        let x = (base.width - pw) * k / 5;
        let y = (base.height - ph) * (k % 3) / 3;
        fill_rect(&mut f, x, y, pw, ph, 250, 250, 250);
        fill_rect(&mut f, x, y, pw, base.height / 24, 70, 120, 200);
        fill_rect(&mut f, x + 20, y + ph / 2, pw / 2, base.height / 30, 80, 80, 90);
        f
    }

    /// 滚动：内容整体上移若干像素。
    fn scroll(base: &Frame, k: u32) -> Frame {
        let dy = (10 + k * 12) as usize;
        let (w, h) = (base.width as usize, base.height as usize);
        let mut bgra = vec![0u8; w * h * 4];
        for y in 0..h {
            let src = (y + dy).min(h - 1);
            bgra[y * w * 4..(y + 1) * w * 4].copy_from_slice(&base.bgra[src * w * 4..(src + 1) * w * 4]);
        }
        Frame::new(base.width, base.height, base.origin_x, base.origin_y, bgra, 0, BackendKind::Fake)
    }

    #[test]
    fn still_rule_waits_700ms_and_drops_flashing_ones() {
        let pages = Pages::default();
        let mut w = Watcher::default();
        let t0 = Instant::now();
        let menu = Arc::new(desktop(640, 360, 3));
        let doc = Arc::new(desktop(640, 360, 4));
        // 菜单只闪 300ms：每 200ms 看一次，只看到两次，不到 700ms
        assert!(w.tick(&pages, &menu, "菜单", t0).is_none());
        assert!(w.tick(&pages, &menu, "菜单", t0 + ms(200)).is_none());
        // 换页：静止计时从这一刻（300ms）重新开始
        assert!(w.tick(&pages, &doc, "文档", t0 + ms(300)).is_none());
        assert_eq!(pages.len(), 0, "闪一下的菜单不留");
        assert!(w.tick(&pages, &doc, "文档", t0 + ms(500)).is_none());
        assert!(w.tick(&pages, &doc, "文档", t0 + ms(700)).is_none());
        assert!(w.tick(&pages, &doc, "文档", t0 + ms(999)).is_none());
        assert_eq!(pages.len(), 0, "才停 699ms，还差 1ms");
        assert_eq!(w.tick(&pages, &doc, "文档", t0 + ms(1000)), Some(1), "满 700ms 存一张");
        assert_eq!(pages.len(), 1);
        assert!(w.tick(&pages, &doc, "文档", t0 + ms(1200)).is_none(), "已经存过，不重复存");
        assert_eq!(pages.len(), 1);
        // 又换一页：重新计时，再停满 700ms 才存第二张
        let doc2 = Arc::new(desktop(640, 360, 5));
        assert!(w.tick(&pages, &doc2, "另一页", t0 + ms(1300)).is_none());
        assert!(w.tick(&pages, &doc2, "另一页", t0 + ms(1500)).is_none());
        assert!(w.tick(&pages, &doc2, "另一页", t0 + ms(1999)).is_none());
        assert_eq!(w.tick(&pages, &doc2, "另一页", t0 + ms(2000)), Some(2));
        assert_eq!(pages.len(), 2);
        assert_eq!(pages.newest(), 2);
    }

    #[test]
    fn similarity_twenty_cases_all_judged_and_same_page_kept_once() {
        let base = desktop(960, 540, 7);
        let bt = thumb(&base);
        let mut ok = 0usize;
        // 同页抖动 5 例（期望同一页）
        for k in 0..5u32 {
            let v = jitter(&base, k);
            let d = differ(&bt, &thumb(&v));
            println!("抖动 {}: differ={:.4}", k, d);
            if d <= SAME {
                ok += 1;
            }
        }
        // 换页 5 例
        for k in 0..5u32 {
            let v = desktop(960, 540, 100 + k * 7);
            let d = differ(&bt, &thumb(&v));
            println!("换页 {}: differ={:.4}", k, d);
            if d > SAME {
                ok += 1;
            }
        }
        // 弹窗 5 例
        for k in 0..5u32 {
            let v = popup(&base, k);
            let d = differ(&bt, &thumb(&v));
            println!("弹窗 {}: differ={:.4}", k, d);
            if d > SAME {
                ok += 1;
            }
        }
        // 滚动 5 例
        for k in 0..5u32 {
            let v = scroll(&base, k);
            let d = differ(&bt, &thumb(&v));
            println!("滚动 {}: differ={:.4}", k, d);
            if d > SAME {
                ok += 1;
            }
        }
        assert_eq!(ok, 20, "20 例（抖动/换页/弹窗/滚动）须 20/20 判对");

        // 同一页只留 1 张：同页抖动只换新图、编号不变、张数不增
        let pages = Pages::default();
        let t0 = Instant::now();
        let id1 = pages.keep_at(&base, "文档", t0, t0).unwrap();
        let v = jitter(&base, 3);
        let id2 = pages.keep_at(&v, "文档", t0 + ms(1000), t0 + ms(1500)).unwrap();
        assert_eq!(id1, id2, "同一页只留 1 张、编号不变");
        assert_eq!(pages.len(), 1);
        assert_eq!(pages.newest(), 1);
        // 换页才多一张、编号 +1
        let other = desktop(960, 540, 200);
        let id3 = pages.keep_at(&other, "另一页", t0 + ms(2000), t0 + ms(2000)).unwrap();
        assert_eq!(id3, 2);
        assert_eq!(pages.len(), 2);
    }

    #[test]
    fn two_hours_fifty_page_switches_never_exceed_forty_and_evict_oldest() {
        let t0 = Instant::now();
        // 密集 50 页（20 秒一页，全在 17 分钟内，不触发 30 分钟过期）：靠「最多 40 张」淘汰最旧
        let pages = Pages::default();
        let mut worst = 0usize;
        for i in 0..50u32 {
            let f = desktop(480, 270, 500 + i * 3);
            let at = t0 + Duration::from_secs(i as u64 * 20);
            let id = pages.keep_at(&f, "页", at, at).unwrap();
            assert_eq!(id, i as i32 + 1, "每张不同的页编号 +1");
            assert!(pages.len() <= MOST, "第 {} 张时留存 {} 越界", i + 1, pages.len());
            worst = worst.max(pages.len());
        }
        assert_eq!(worst, 40, "第 40 张后到顶、以后不再涨");
        assert_eq!(pages.len(), 40);
        assert_eq!(pages.ids(), (11..=50).collect::<Vec<_>>(), "淘汰最旧，留最近 40 个");
        assert!(pages.look_back(1, t0 + Duration::from_secs(1001)).is_err(), "最旧的 10 张已淘汰，取不到");

        // 稀疏 50 页（差不多 2 小时，每 144 秒一页）：靠 30 分钟过期，留存更少且从不越界
        let pages2 = Pages::default();
        let mut worst2 = 0usize;
        for i in 0..50u32 {
            let f = desktop(480, 270, 900 + i * 3);
            let at = t0 + Duration::from_secs(i as u64 * 144);
            pages2.keep_at(&f, "页", at, at);
            assert!(pages2.len() <= MOST);
            worst2 = worst2.max(pages2.len());
        }
        assert!(worst2 <= 13, "144 秒一页、30 分钟窗口最多 13 张，实为 {}", worst2);
    }

    #[test]
    fn thirty_one_minutes_drops_earliest_and_twenty_nine_keeps_it_5_of_5() {
        let mut ok29 = 0;
        let mut ok31 = 0;
        for round in 0..5u32 {
            let pages = Pages::default();
            let t0 = Instant::now();
            let a = desktop(320, 180, 40 + round);
            let expect = bounded_jpeg(&a, QUALITY).unwrap().0;
            let id = pages.keep_at(&a, "最早", t0, t0).unwrap();
            let b = desktop(320, 180, 80 + round);
            let tb = t0 + Duration::from_secs(60);
            pages.keep_at(&b, "后面", tb, tb);
            // 第 29 分钟：最早那张仍在，内容对
            let t29 = t0 + Duration::from_secs(29 * 60);
            if let Ok(got) = pages.look_back(id, t29) {
                if *got == expect {
                    ok29 += 1;
                }
            }
            // 第 31 分钟：取不到，明确说超过 30 分钟
            let t31 = t0 + Duration::from_secs(31 * 60);
            if let Err(e) = pages.look_back(id, t31) {
                if e.contains("超过 30 分钟") {
                    ok31 += 1;
                }
            }
            // 真的清掉
            pages.expire_at(t31);
            assert!(pages.get(id).is_none(), "过期后不再留存");
            assert!(pages.len() <= 1);
        }
        assert_eq!((ok29, ok31), (5, 5), "29 分钟仍在 {} 次、31 分钟取不到 {} 次", ok29, ok31);
    }

    #[test]
    fn jpeg_is_at_most_200kb_each_and_40_at_most_8mb() {
        let pages = Pages::default();
        let t0 = Instant::now();
        let (mut max, mut minq, mut shrunk) = (0usize, 255u8, 0usize);
        for i in 0..40u32 {
            let f = desktop(1920, 1080, 700 + i * 5);
            let at = t0 + Duration::from_secs(i as u64 * 30);
            let id = pages.keep_at(&f, "桌面", at, at).unwrap();
            let n = pages.jpeg_bytes(id).unwrap();
            let q = pages.quality_of(id).unwrap();
            max = max.max(n);
            minq = minq.min(q);
            if pages.size_of(id) != Some((1920, 1080)) {
                shrunk += 1;
            }
            assert!(n <= MAX_JPEG, "第 {} 张 {} 字节超 200KB", id, n);
            let j = pages.get(id).unwrap();
            assert_eq!(&j[..2], &[0xFF, 0xD8], "JPEG 头");
            assert_eq!(&j[j.len() - 2..], &[0xFF, 0xD9], "JPEG 尾");
            assert_eq!(id, i as i32 + 1, "每张都是不同页");
        }
        assert_eq!(pages.len(), 40);
        assert!(pages.bytes() <= 8 * 1024 * 1024, "40 张合计 {} 字节超 8MB", pages.bytes());
        assert!(pages.peak_bytes() <= 8 * 1024 * 1024);
        println!(
            "40 张 1080p JPEG：最大 {} 字节、最低质量 {}、缩过尺寸 {} 张、合计 {} 字节、峰值 {} 字节",
            max,
            minq,
            shrunk,
            pages.bytes(),
            pages.peak_bytes()
        );

        // 最难的图（全屏高细节噪点）也得压进 200KB
        let mut noisy = flat(1920, 1080, 0);
        let mut s = 0x9e3779b9u32;
        for px in noisy.bgra.chunks_exact_mut(4) {
            s = s.wrapping_mul(1664525).wrapping_add(1013904223);
            px[0] = (s >> 24) as u8;
            px[1] = (s >> 16) as u8;
            px[2] = (s >> 8) as u8;
        }
        let (bytes, w, h, q) = bounded_jpeg(&noisy, QUALITY).unwrap();
        println!("噪点图：{} 字节、{}x{}、质量 {}", bytes.len(), w, h, q);
        assert!(bytes.len() <= MAX_JPEG, "噪点图也要 ≤200KB，实为 {} 字节（{}x{} q{}）", bytes.len(), w, h, q);
    }

    #[test]
    fn stays_in_memory_and_memory_budget_is_under_120mb() {
        let src = include_str!("frame_history.rs");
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
            assert!(!src.contains(bad), "frame_history.rs 不应出现 {}", bad);
        }
        let jpegs = MOST * MAX_JPEG;
        let frames = 2 * 1920 * 1080 * 4;
        let thumbs = MOST * CELLS.0 * CELLS.1;
        assert!(
            jpegs + frames + thumbs < 120 * 1024 * 1024,
            "预算 {} 字节超 120MB 线",
            jpegs + frames + thumbs
        );
    }

    #[test]
    fn list_shows_latest_twelve_and_look_back_is_fast_and_rejects_unknown_ids() {
        let pages = Pages::default();
        let t0 = Instant::now();
        for i in 0..15u32 {
            let f = desktop(640, 360, 1000 + i * 9);
            let at = t0 + Duration::from_secs(i as u64);
            pages.keep_at(&f, &format!("第 {} 页", i + 1), at, at);
        }
        assert_eq!(pages.newest(), 15);
        assert_eq!(pages.len(), 15);
        let now = t0 + Duration::from_secs(20);
        let cur = desktop(640, 360, 4321);
        let s = pages.list_at(&cur, 0, now);
        let lines: Vec<&str> = s.lines().filter(|l| l.starts_with("- ")).collect();
        assert_eq!(lines.len(), LISTED, "只列最近 12 张");
        let shown: Vec<i32> = lines
            .iter()
            .map(|l| l[2..].split('：').next().unwrap().parse::<i32>().unwrap())
            .collect();
        assert_eq!(shown, (4..=15).collect::<Vec<_>>(), "从旧到新列出最近 12 张");
        assert!(!s.contains("\n- 1：") && !s.contains("\n- 2：") && !s.contains("\n- 3："));
        // after 过滤：只看编号比它大的
        let s2 = pages.list_at(&cur, 10, now);
        assert_eq!(s2.lines().filter(|l| l.starts_with("- ")).count(), 5, "after=10 剩 11–15 共 5 张");
        // 与当前画面同页的那张不列
        let same_as_last = desktop(640, 360, 1000 + 14 * 9);
        assert!(!pages.list_at(&same_as_last, 0, now).contains("\n- 15："), "与当前画面同页的不列");
        // 取回很快：10 次取回（15 张里各取一遍）均值 ≤100ms
        let mut total = 0.0f64;
        for i in 0..10u64 {
            let id = (i as i32 % 15) + 1;
            let t = Instant::now();
            let got = pages.look_back(id, now).unwrap();
            total += t.elapsed().as_secs_f64() * 1000.0;
            assert!(!got.is_empty());
        }
        let avg = total / 10.0;
        println!("look_back avg = {:.3} ms", avg);
        assert!(avg <= 100.0, "取回均值须 ≤100ms，实为 {:.3} ms", avg);
        // 编号对不上：明确报错、不返回错图
        let e = pages.look_back(999, now).unwrap_err();
        assert!(e.contains("没有第 999 号"), "报错文案：{}", e);
        assert!(pages.look_back(0, now).is_err());
        assert!(pages.look_back(-1, now).is_err());
        // 取回的图与那一页自己编码出来的一致（不取错图）
        let page13 = desktop(640, 360, 1000 + 12 * 9);
        let expect = bounded_jpeg(&page13, QUALITY).unwrap().0;
        assert_eq!(*pages.look_back(13, now).unwrap(), expect);
    }

    #[test]
    fn started_thread_keeps_a_still_page_and_ignores_flashing_ones() {
        let store = Arc::new(FrameStore::new());
        let title = Arc::new(Mutex::new("菜单".to_string()));
        let t2 = title.clone();
        let pages = Pages::start(store.clone(), move || t2.lock().unwrap().clone());
        store.push(desktop(640, 360, 60));
        std::thread::sleep(ms(250));
        *title.lock().unwrap() = "文档".into();
        store.push(desktop(640, 360, 61));
        std::thread::sleep(ms(1500));
        assert_eq!(pages.len(), 1, "闪一下的菜单不留，停住的文档留一张");
        assert_eq!(pages.newest(), 1, "只存了 1 张");
    }
}
