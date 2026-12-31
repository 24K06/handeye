//! crops.rs — T-020 图像压缩、缩放与局部裁剪（学 SayHand crops.rs 的做法自研，不抄代码）。
//!
//! 服务方会把过大的图再缩小，发大了白费：整图先缩到服务方「不再二次缩」的尺寸。
//! * 已知服务（DeepSeek 类）：42 像素格子、14 像素对齐，行数 × (列数 + 1) + 2 ≤ 1024。
//! * 通用：长边 ≤ 1568，且 28×28 格子总数 ≤ 1568（上限可配，见 settings [image] long_side）。
//! * 要看清小东西就另发一张局部图：目标周围 480×270（最小 240×180）放大 2 倍，最多 3 倍；
//!   分左右/上下两半时重叠 6%，每半放大率比整图 ≥1.25 倍才发。
//! * 回答里的坐标永远按全屏像素；图上的点用 `on_screen` 换回全屏像素。
//! * 模型主动要图（look）一轮最多 2 次，第 3 次明确拒绝并记日志。
//! * 全程只在内存，不落盘、不联网。

#![allow(dead_code)]

use crate::capture::Frame;
use crate::frame::downsample;
use crate::frame_history::encode_jpeg;
use crate::logging::{Channel, Logger};

/// 已知服务的格子边长（像素）。
pub const CELL: u32 = 42;
/// 已知服务的格子总数上限（行 × (列 + 1) + 2 ≤ MOST）。
pub const MOST: u32 = 1024;
/// 通用服务的长边上限默认值（可被设置覆盖）。
pub const SIDE_LIMIT: u32 = 1568;
/// 通用服务的格子边长（像素）。
pub const SIDE: u32 = 28;
/// 最多放大 3 倍（再大也看不清）。
pub const ZOOM: f64 = 3.0;
/// 点周围看多大（100% 缩放下的屏幕像素）。
pub const NEAR: (f64, f64) = (480.0, 270.0);
/// 点周围放大几倍。
pub const NEARER: f64 = 2.0;
/// 分半时重叠的比例。
pub const OVERLAP: f64 = 0.06;
/// 每半要比整图大这么多倍才值得发。
pub const WORTH: f64 = 1.25;
/// 看清一个点至少要看到多大范围。
pub const LEAST: (f64, f64) = (240.0, 180.0);
/// 小目标判定：宽或高不到屏宽的 4%……
pub const SMALL_FRAC: f64 = 0.04;
/// ……或不到 60 像素。
pub const SMALL_PX: u32 = 60;
/// 一轮里模型最多主动补看几次。
pub const MAX_LOOKS: usize = 2;
/// 整图 JPEG 质量（标准档）。
pub const QUALITY: u8 = 85;

/// 服务方对图片的处理方式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LimitKind {
    /// 已知服务（按它的格子算法算，发过去不再被缩）。
    Known,
    /// 通用（长边与格子数上限）。
    Anybody,
}

/// 省流档位：原图 / 标准（默认）/ 省流。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageQuality {
    Original,
    Standard,
    Low,
}

impl ImageQuality {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "original" | "原图" => Some(Self::Original),
            "standard" | "标准" => Some(Self::Standard),
            "low" | "省流" => Some(Self::Low),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Original => "original",
            Self::Standard => "standard",
            Self::Low => "low",
        }
    }

    pub fn jpeg_quality(self) -> u8 {
        match self {
            Self::Original => 92,
            Self::Standard => QUALITY,
            Self::Low => 70,
        }
    }
}

/// 已知服务（DeepSeek 类）最大能发多大：行 × (列 + 1) + 2 ≤ 1024，最多放大 zoom 倍。
pub fn kept(w: u32, h: u32, zoom: f64) -> (u32, u32) {
    let (wf, hf) = (w.max(1) as f64, h.max(1) as f64);
    let zoom = zoom.max(1.0);
    let mut k = zoom;
    loop {
        let a = ((wf * k).round() as u32).max(1);
        let b = ((hf * k).round() as u32).max(1);
        let cols = a.div_ceil(CELL);
        let rows = b.div_ceil(CELL);
        if rows * (cols + 1) + 2 <= MOST {
            return (a, b);
        }
        if k <= 0.05 {
            return (a, b);
        }
        k -= 0.001;
    }
}

/// 通用服务最大能发多大：长边 ≤ limit，且 28×28 格子总数 ≤ limit，最多放大 zoom 倍。
pub fn for_anybody(w: u32, h: u32, zoom: f64, limit: u32) -> (u32, u32) {
    let limit = limit.max(SIDE);
    let side = |n: u32, k: f64| -> u32 { (((n.max(1) as f64) * k).floor() as u32).max(1) };
    let fits = |k: f64| -> bool {
        let (a, b) = (side(w, k), side(h, k));
        a.max(b) <= limit && a.div_ceil(SIDE) * b.div_ceil(SIDE) <= limit
    };
    let mut k = zoom.max(1.0);
    while !fits(k) && k > 0.01 {
        k *= 0.995;
    }
    (side(w, k), side(h, k))
}

/// 按服务方类型算一张图最大能发多大。
pub fn size_for(w: u32, h: u32, zoom: f64, kind: LimitKind, limit: u32) -> (u32, u32) {
    match kind {
        LimitKind::Known => kept(w, h, zoom),
        LimitKind::Anybody => for_anybody(w, h, zoom, limit),
    }
}

/// 整图发出去时的尺寸（按档位）。
pub fn whole_size(f: &Frame, q: ImageQuality, kind: LimitKind, limit: u32) -> (u32, u32) {
    match q {
        ImageQuality::Original => (f.width.max(1), f.height.max(1)),
        ImageQuality::Standard => size_for(f.width, f.height, 1.0, kind, limit),
        ImageQuality::Low => {
            let (w, h) = size_for(f.width, f.height, 1.0, kind, limit);
            (((w as f64 * 0.7).round() as u32).max(1), ((h as f64 * 0.7).round() as u32).max(1))
        }
    }
}

/// 一帧整图 → 该档位该发的 JPEG 与尺寸。
pub fn whole_jpeg(f: &Frame, q: ImageQuality, kind: LimitKind, limit: u32) -> Option<(Vec<u8>, (u32, u32))> {
    let (tw, th) = whole_size(f, q, kind, limit);
    let scaled = downsample(f, tw, th);
    let bytes = encode_jpeg(&scaled, q.jpeg_quality())?;
    Some((bytes, (tw, th)))
}

/// 一张局部图：全屏上的哪块、送出去多大、随图附的坐标说明。
#[derive(Clone, Debug, PartialEq)]
pub struct View {
    /// 全屏像素里的区域：左、上、右、下。
    pub area: [u32; 4],
    /// 送出去的图多大。
    pub size: (u32, u32),
    /// 附在图旁的文字：这张图在哪、图上的点怎么换回全屏。
    pub text: String,
}

/// 屏幕与整图尺寸；局部裁块都从它算。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Whole {
    pub screen: (u32, u32),
    pub sent: (u32, u32),
    /// 显示缩放（100% = 1.0）。
    pub scale: f64,
    pub kind: LimitKind,
    pub limit: u32,
}

impl Whole {
    pub fn new(screen: (u32, u32), scale: f64, kind: LimitKind, limit: u32) -> Self {
        let sent = size_for(screen.0, screen.1, 1.0, kind, limit);
        Self { screen, sent, scale: if scale > 0.0 { scale } else { 1.0 }, kind, limit }
    }

    /// 整图相对屏幕的缩放比。
    fn k(&self) -> (f64, f64) {
        (
            self.sent.0 as f64 / self.screen.0.max(1) as f64,
            self.sent.1 as f64 / self.screen.1.max(1) as f64,
        )
    }

    fn with(&self, area: [u32; 4], size: (u32, u32), what: &str) -> View {
        let (aw, ah) = ((area[2] - area[0]).max(1), (area[3] - area[1]).max(1));
        let a = aw as f64 / size.0.max(1) as f64;
        let b = ah as f64 / size.1.max(1) as f64;
        let text = format!(
            "{what} 这张图显示全屏 ({}, {}) 到 ({}, {})；图上的点 (u, v) 对应全屏 ({}, {}) + ({:.3} u, {:.3} v)。回答里的 x、y 一律按全屏像素算。图 {}x{}：",
            area[0], area[1], area[2], area[3], area[0], area[1], a, b, size.0, size.1
        );
        View { area, size, text }
    }

    fn view(&self, area: [u32; 4], what: &str) -> View {
        let (aw, ah) = ((area[2] - area[0]).max(1), (area[3] - area[1]).max(1));
        let size = size_for(aw, ah, ZOOM, self.kind, self.limit);
        self.with(area, size, what)
    }

    /// 以某点为中心取一块，出界时挪回屏内。
    fn around(&self, at: (f64, f64), size: (f64, f64)) -> [u32; 4] {
        let axis = |at: f64, size: f64, all: u32| -> (u32, u32) {
            let size = size.min(all as f64).round().max(1.0);
            let from = (at - size / 2.0).round().clamp(0.0, (all as f64 - size).max(0.0));
            (from as u32, (from + size) as u32)
        };
        let (x0, x1) = axis(at.0, size.0, self.screen.0);
        let (y0, y1) = axis(at.1, size.1, self.screen.1);
        [x0, y0, x1, y1]
    }

    /// 某个点周围，放大后另发一张（点击前看目标周围用）。
    pub fn near(&self, at: (i32, i32)) -> View {
        let size = (NEAR.0 * self.scale, NEAR.1 * self.scale);
        let area = self.around((at.0 as f64, at.1 as f64), size);
        let (aw, ah) = (area[2] - area[0], area[3] - area[1]);
        let ts = size_for(aw, ah, NEARER.max(1.0), self.kind, self.limit);
        self.with(area, ts, "你点的位置周围，放大看：")
    }

    /// 模型指定一块（全屏像素）要放大看。
    pub fn closer(&self, c: [i32; 4]) -> View {
        let clamp = |v: i32, all: u32| v.clamp(0, all as i32) as u32;
        let (x0, x1) = (clamp(c[0].min(c[2]), self.screen.0), clamp(c[0].max(c[2]), self.screen.0));
        let (y0, y1) = (clamp(c[1].min(c[3]), self.screen.1), clamp(c[1].max(c[3]), self.screen.1));
        let w = (x1 - x0).max((LEAST.0 * self.scale) as u32).max(1);
        let h = (y1 - y0).max((LEAST.1 * self.scale) as u32).max(1);
        let area = self.around(((x0 + x1) as f64 / 2.0, (y0 + y1) as f64 / 2.0), (w as f64, h as f64));
        self.view(area, "你要看的那块，放大：")
    }

    /// 整屏拆成左右（或上下）两半，中间重叠 6%；每半放大率不够 1.25 倍就不发（空）。
    pub fn halves(&self) -> Vec<View> {
        let (w, h) = self.screen;
        let cut = |n: u32| -> (u32, u32) {
            let a = ((n as f64) * (0.5 - OVERLAP / 2.0)) as u32;
            let b = (n as f64 * (0.5 + OVERLAP / 2.0)).ceil() as u32;
            (a, b)
        };
        let parts: [([u32; 4], &str); 2] = if w >= h {
            let (a, b) = cut(w);
            [([0, 0, b, h], "左半"), ([a, 0, w, h], "右半")]
        } else {
            let (a, b) = cut(h);
            [([0, 0, w, b], "上半"), ([0, a, w, h], "下半")]
        };
        let views: Vec<View> = parts.iter().map(|(area, name)| self.view(*area, &format!("整屏的{name}，放大看："))).collect();
        let gain = (views[0].size.0 as f64 / (views[0].area[2] - views[0].area[0]) as f64).min(1.0) / self.k().0;
        if gain < WORTH {
            vec![]
        } else {
            views
        }
    }

    /// 目标是不是小：宽或高不到屏宽 4%，或不到 60 像素。
    pub fn is_small_target(&self, rect: [i32; 4]) -> bool {
        let w = (rect[2] - rect[0]).unsigned_abs();
        let h = (rect[3] - rect[1]).unsigned_abs();
        let frac = ((self.screen.0 as f64 * SMALL_FRAC) as u32).max(1);
        w < frac || h < frac || w < SMALL_PX || h < SMALL_PX
    }

    /// 小目标自动补一张局部图（点周围、放大 2 倍）；不是小目标返回 None。
    pub fn auto_local(&self, rect: [i32; 4]) -> Option<View> {
        if !self.is_small_target(rect) {
            return None;
        }
        let cx = (rect[0] + rect[2]) / 2;
        let cy = (rect[1] + rect[3]) / 2;
        Some(self.near((cx, cy)))
    }
}

/// 图上的点 (u, v) 换回全屏像素。
pub fn on_screen(v: &View, at: (f64, f64)) -> (i32, i32) {
    let axis = |lo: u32, hi: u32, t: f64, n: u32| -> i32 {
        (lo as f64 + t * (hi - lo) as f64 / n.max(1) as f64).round() as i32
    };
    (
        axis(v.area[0], v.area[2], at.0, v.size.0),
        axis(v.area[1], v.area[3], at.1, v.size.1),
    )
}

/// 从一帧里裁一块 area（全屏像素）并缩放到 size（最近邻，放大按整数倍取整）。
pub fn crop(f: &Frame, area: [u32; 4], size: (u32, u32)) -> Option<Frame> {
    if size.0 == 0 || size.1 == 0 {
        return None;
    }
    if area[0] >= area[2] || area[1] >= area[3] {
        return None;
    }
    if area[2] > f.width || area[3] > f.height {
        return None;
    }
    let (aw, ah) = (area[2] - area[0], area[3] - area[1]);
    let sw = f.width as usize;
    let mut out = vec![0u8; size.0 as usize * size.1 as usize * 4];
    for dy in 0..size.1 {
        let sy = area[1] + ((dy as u64 * ah as u64) / size.1 as u64) as u32;
        for dx in 0..size.0 {
            let sx = area[0] + ((dx as u64 * aw as u64) / size.0 as u64) as u32;
            let si = (sy as usize * sw + sx as usize) * 4;
            let di = (dy as usize * size.0 as usize + dx as usize) * 4;
            out[di..di + 4].copy_from_slice(&f.bgra[si..si + 4]);
        }
    }
    let mut g = f.clone();
    g.width = size.0;
    g.height = size.1;
    g.bgra = out;
    Some(g)
}

/// 一轮里主动补看（look）的许可：最多 2 次，第 3 次拒。
#[derive(Default)]
pub struct LookBudget {
    used: usize,
}

impl LookBudget {
    pub fn new() -> Self {
        Self { used: 0 }
    }

    pub fn used(&self) -> usize {
        self.used
    }

    pub fn take(&mut self) -> Result<(), String> {
        if self.used >= MAX_LOOKS {
            return Err(format!("这一轮最多补看 {} 次，已拒绝（要再看请在下一步再说）", MAX_LOOKS));
        }
        self.used += 1;
        Ok(())
    }

    /// 带日志的许可：被拒时在 AI 日志留一行（只记事实）。
    pub fn take_logged(&mut self, log: Option<&Logger>) -> Result<(), String> {
        match self.take() {
            Ok(()) => Ok(()),
            Err(e) => {
                if let Some(l) = log {
                    let _ = l.log(Channel::Ai, "image look rejected: over the per-turn limit");
                }
                Err(e)
            }
        }
    }
}

/// 记一行发送字节（实测留痕用）。
pub fn note_sent(log: Option<&Logger>, what: &str, jpeg_bytes: usize, size: (u32, u32)) {
    if let Some(l) = log {
        let _ = l.log(
            Channel::Ai,
            &format!("image sent {what} {}x{} jpeg_bytes={} b64_bytes={}", size.0, size.1, jpeg_bytes, (jpeg_bytes + 2) / 3 * 4),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::BackendKind;

    fn synth(w: u32, h: u32, seed: u32) -> Frame {
        let mut bgra = vec![0u8; (w as usize) * (h as usize) * 4];
        for y in 0..h {
            for x in 0..w {
                let i = ((y as usize) * w as usize + x as usize) * 4;
                let g = ((x * 255 / w.max(1)) as u8) / 2 + ((y * 255 / h.max(1)) as u8) / 2;
                bgra[i] = g;
                bgra[i + 1] = g.wrapping_add(20);
                bgra[i + 2] = g / 2;
                bgra[i + 3] = 255;
            }
        }
        let mut s = seed.wrapping_mul(2_654_435_761).wrapping_add(12345);
        for _ in 0..24u32 {
            s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let bw = 40 + (s >> 16) % (w / 6).max(1);
            let bh = 12 + (s >> 24) % (h / 8).max(1);
            let bx = (s >> 8) % w;
            let by = (s >> 4) % h;
            let color = [(s & 0xFF) as u8, ((s >> 8) & 0xFF) as u8, ((s >> 16) & 0xFF) as u8];
            for yy in by..(by + bh).min(h) {
                for xx in bx..(bx + bw).min(w) {
                    let i = ((yy as usize) * w as usize + xx as usize) * 4;
                    bgra[i] = color[0];
                    bgra[i + 1] = color[1];
                    bgra[i + 2] = color[2];
                }
            }
        }
        Frame::new(w, h, 0, 0, bgra, 0, BackendKind::Fake)
    }

    #[test]
    fn ten_sizes_stay_under_service_limits_and_ratio_within_half_percent() {
        let cases = [
            (1920, 1080),
            (2560, 1440),
            (3840, 2160),
            (3440, 1440),
            (2560, 1080),
            (5120, 1440),
            (1366, 768),
            (1600, 900),
            (2880, 1620),
            (1080, 1920),
        ];
        let (mut ok_any, mut ok_known) = (0, 0);
        for &(w, h) in cases.iter() {
            let (a, b) = size_for(w, h, 1.0, LimitKind::Anybody, SIDE_LIMIT);
            let within = a.max(b) <= SIDE_LIMIT && a.div_ceil(SIDE) * b.div_ceil(SIDE) <= SIDE_LIMIT;
            let err = ((a as f64 / b as f64) / (w as f64 / h as f64) - 1.0).abs();
            if within && err <= 0.005 {
                ok_any += 1;
            } else {
                println!("Anybody {}x{} -> {}x{} within={} err={:.4}", w, h, a, b, within, err);
            }
            let (a, b) = size_for(w, h, 1.0, LimitKind::Known, SIDE_LIMIT);
            let cols = a.div_ceil(CELL);
            let rows = b.div_ceil(CELL);
            let within = rows * (cols + 1) + 2 <= MOST;
            let err = ((a as f64 / b as f64) / (w as f64 / h as f64) - 1.0).abs();
            if within && err <= 0.005 {
                ok_known += 1;
            } else {
                println!("Known {}x{} -> {}x{} within={} err={:.4}", w, h, a, b, within, err);
            }
        }
        assert_eq!((ok_any, ok_known), (10, 10), "10 组都要不超上限且比例误差 ≤0.5%");
    }

    #[test]
    fn whole_1080p_base64_under_800kb_and_thirty_steps_under_25mb() {
        let f = synth(1920, 1080, 7);
        let (jpeg, size) = whole_jpeg(&f, ImageQuality::Standard, LimitKind::Anybody, SIDE_LIMIT).unwrap();
        let b64 = crate::png::base64(&jpeg);
        let old = crate::png::base64(&crate::png::encode_bgra(1920, 1080, &f.bgra));
        println!(
            "1080p 整图 {}x{}：jpeg {} 字节 / base64 {} 字节（原来 png base64 {} 字节）",
            size.0,
            size.1,
            jpeg.len(),
            b64.len(),
            old.len()
        );
        assert!(b64.len() <= 800 * 1024, "整图 base64 {} 字节超 800KB", b64.len());
        assert!(b64.len() * 10 <= old.len(), "降幅不足 90%：{} vs {}", b64.len(), old.len());

        let w = Whole::new((1920, 1080), 1.0, LimitKind::Anybody, SIDE_LIMIT);
        let v = w.near((960, 540));
        let part = crop(&f, v.area, v.size).unwrap();
        let lj = encode_jpeg(&part, QUALITY).unwrap();
        let lb64 = crate::png::base64(&lj);
        let per_step = b64.len() + lb64.len();
        let total30 = per_step * 30;
        println!(
            "每步（整图+局部）{} 字节，30 步合计 {} 字节（{:.2} MB）",
            per_step,
            total30,
            total30 as f64 / 1048576.0
        );
        assert!(total30 <= 25 * 1024 * 1024, "30 步总发送 {} 字节超 25MB", total30);
    }

    #[test]
    fn coordinates_map_back_within_one_pixel_20_cases() {
        let w = Whole::new((2560, 1440), 1.0, LimitKind::Anybody, SIDE_LIMIT);
        let mut views: Vec<View> = w.halves();
        for p in [(40, 40), (700, 200), (1280, 720), (2500, 1400), (10, 1430), (1900, 300)] {
            views.push(w.near(p));
        }
        for r in [
            [100, 100, 400, 300],
            [600, 200, 900, 700],
            [1200, 500, 1500, 900],
            [2000, 900, 2400, 1300],
            [300, 800, 700, 1200],
            [1500, 100, 1700, 240],
        ] {
            views.push(w.closer(r));
        }
        for t in [
            [500, 300, 520, 320],
            [1000, 600, 1010, 610],
            [30, 30, 60, 60],
            [2400, 1200, 2450, 1250],
            [700, 700, 760, 760],
            [1780, 640, 1830, 690],
        ] {
            if let Some(v) = w.auto_local(t) {
                views.push(v);
            }
        }
        assert!(views.len() >= 20, "视图只有 {} 个", views.len());
        let mut ok = 0;
        for v in views.iter().take(20) {
            let (x0, x1) = (v.area[0] as f64, v.area[2] as f64);
            let (y0, y1) = (v.area[1] as f64, v.area[3] as f64);
            let mut good = true;
            for (fx, fy) in [(0.17, 0.23), (0.61, 0.78), (0.93, 0.44)] {
                let (sx, sy) = (x0 + (x1 - x0) * fx, y0 + (y1 - y0) * fy);
                let u = (sx - x0) * v.size.0 as f64 / (x1 - x0);
                let n = (sy - y0) * v.size.1 as f64 / (y1 - y0);
                let back = on_screen(v, (u, n));
                if (back.0 - sx.round() as i32).abs() > 1 || (back.1 - sy.round() as i32).abs() > 1 {
                    good = false;
                }
            }
            if good {
                ok += 1;
            }
        }
        assert_eq!(ok, 20, "20 组坐标换算误差都要 ≤1px");
    }

    #[test]
    fn crop_matches_source_pixels_10_cases() {
        let f = synth(640, 360, 11);
        let rects: [[u32; 4]; 10] = [
            [0, 0, 640, 360],
            [10, 10, 110, 80],
            [100, 50, 260, 200],
            [300, 100, 500, 260],
            [12, 300, 300, 355],
            [500, 200, 640, 360],
            [50, 50, 51, 51],
            [7, 13, 307, 213],
            [200, 180, 420, 330],
            [320, 20, 639, 120],
        ];
        let mut ok = 0;
        for area in rects.iter() {
            let (w, h) = (area[2] - area[0], area[3] - area[1]);
            let g1 = crop(&f, *area, (w, h)).unwrap();
            let g2 = crop(&f, *area, (w * 2, h * 2)).unwrap();
            let mut same = g1.width == w && g1.height == h;
            for y in 0..h {
                for x in 0..w {
                    let si = (((area[1] + y) as usize) * 640 + (area[0] + x) as usize) * 4;
                    let di = ((y as usize) * w as usize + x as usize) * 4;
                    if f.bgra[si..si + 4] != g1.bgra[di..di + 4] {
                        same = false;
                    }
                }
            }
            for y in 0..h * 2 {
                for x in 0..w * 2 {
                    let si = (((area[1] + y / 2) as usize) * 640 + (area[0] + x / 2) as usize) * 4;
                    let di = ((y as usize) * (w * 2) as usize + x as usize) * 4;
                    if f.bgra[si..si + 4] != g2.bgra[di..di + 4] {
                        same = false;
                    }
                }
            }
            if same {
                ok += 1;
            }
        }
        assert_eq!(ok, 10, "10 组裁块要与原帧逐像素一致（1:1 与 2 倍）");
    }

    #[test]
    fn look_budget_allows_two_and_rejects_the_third_with_log() {
        let dir = std::env::temp_dir().join(format!("handeye_crops_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let logger = Logger::init(&dir).unwrap();
        let mut b = LookBudget::new();
        assert!(b.take_logged(Some(&logger)).is_ok());
        assert!(b.take_logged(Some(&logger)).is_ok());
        let e = b.take_logged(Some(&logger)).unwrap_err();
        assert!(e.contains("最多"), "拒绝文案：{}", e);
        assert_eq!(b.used(), 2);
        let text = std::fs::read_to_string(logger.path(Channel::Ai)).unwrap_or_default();
        assert!(text.contains("look rejected"), "日志没有拒绝记录：{}", text);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn look_round_trip_under_150ms() {
        let f = synth(1920, 1080, 13);
        let w = Whole::new((1920, 1080), 1.0, LimitKind::Anybody, SIDE_LIMIT);
        let mut total = 0.0;
        for k in 0..10u32 {
            let c: [i32; 4] = [200 + (k * 40) as i32, 150 + (k * 30) as i32, 520 + (k * 40) as i32, 420 + (k * 30) as i32];
            let v = w.closer(c);
            let t = std::time::Instant::now();
            let part = crop(&f, v.area, v.size).unwrap();
            let j = encode_jpeg(&part, QUALITY).unwrap();
            total += t.elapsed().as_secs_f64() * 1000.0;
            assert!(!j.is_empty());
        }
        let avg = total / 10.0;
        println!("look 回图（裁块 + 编码）10 次均值 {:.2} ms", avg);
        assert!(avg <= 150.0, "look 回图均值 {:.2} ms 超 150ms", avg);
    }

    #[test]
    fn halves_overlap_six_percent_only_when_worth() {
        let w = Whole::new((2560, 1440), 1.0, LimitKind::Anybody, SIDE_LIMIT);
        let v = w.halves();
        assert_eq!(v.len(), 2);
        assert_eq!((v[0].area[0], v[1].area[2], v[0].area[1], v[0].area[3]), (0, 2560, 0, 1440));
        let overlap = v[0].area[2] - v[1].area[0];
        assert!(overlap as f64 >= 2560.0 * OVERLAP - 1.0, "重叠 {} 像素不足 6%", overlap);
        let gain = (v[0].size.0 as f64 / (v[0].area[2] - v[0].area[0]) as f64).min(1.0) / w.k().0;
        assert!(gain >= WORTH, "放大率 {:.3} 不到 1.25 倍", gain);

        let small = Whole::new((1366, 768), 1.0, LimitKind::Anybody, SIDE_LIMIT);
        assert!(small.halves().is_empty(), "小屏整图本来就够清楚，不发两半");

        let up = Whole::new((1080, 1920), 1.0, LimitKind::Anybody, SIDE_LIMIT);
        let hv = up.halves();
        assert_eq!(hv.len(), 2);
        assert!(hv[0].text.contains("上半") && hv[1].text.contains("下半"), "竖屏按上下分");
    }

    #[test]
    fn small_target_gets_auto_local() {
        let w = Whole::new((1920, 1080), 1.0, LimitKind::Anybody, SIDE_LIMIT);
        let local = w.auto_local([900, 500, 930, 520]).expect("小目标要给局部图");
        let (aw, ah) = (local.area[2] - local.area[0], local.area[3] - local.area[1]);
        assert!(aw <= 480 && ah <= 270, "局部区域 {}x{} 超出 480×270", aw, ah);
        assert_eq!(local.size, (aw * 2, ah * 2), "要放大 2 倍");
        assert!(w.auto_local([400, 300, 900, 700]).is_none(), "大目标不补局部");
    }

    #[test]
    fn three_quality_levels_change_size_and_quality() {
        let f = synth(1920, 1080, 17);
        let (jo, so) = whole_jpeg(&f, ImageQuality::Original, LimitKind::Anybody, SIDE_LIMIT).unwrap();
        let (js, ss) = whole_jpeg(&f, ImageQuality::Standard, LimitKind::Anybody, SIDE_LIMIT).unwrap();
        let (jl, sl) = whole_jpeg(&f, ImageQuality::Low, LimitKind::Anybody, SIDE_LIMIT).unwrap();
        assert_eq!(so, (1920, 1080));
        assert!(ss.0 < so.0 && sl.0 < ss.0);
        assert!(js.len() < jo.len() && jl.len() < js.len());
        println!("原图 {} 字节 / 标准 {} 字节 / 省流 {} 字节", jo.len(), js.len(), jl.len());
    }
}
