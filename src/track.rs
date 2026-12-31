//! track.rs — T-021 内容跟踪与走丢报告（学 SayHand track.rs 的做法自研，不抄代码）。
//!
//! * 每条标注记下它指向的那块画面（灰度底图，四周带 28 像素余量）。
//! * 比对用去均值归一化相关（-1..1，1 一样、0 不像）：原位置还像（≥ STAYS）就不动；
//!   不像就整屏找（先 4×4 缩图粗找，再在原分辨率细找），最像的 ≥ FOUND 且比第二像的高出 CLEAR 才跟着挪。
//! * 找不到持续 GONE（500ms）就报告走丢、不挪动；找回来了报 Back。
//! * 只比图，不出网、不落盘。

#![allow(dead_code)]

use crate::capture::Frame;
use std::time::{Duration, Instant};

/// 多久看一次。
pub const EVERY: Duration = Duration::from_millis(50);
/// 画面还在动时，两次整屏搜索至少隔这么久。
pub const SEARCHES: Duration = Duration::from_millis(100);
/// 找不到满这么久就报走丢。
pub const GONE: Duration = Duration::from_millis(500);
/// 原位置相似度 ≥ 它算还在。
pub const STAYS: f32 = 0.8;
/// 找到的相似度 ≥ 它才算找到。
pub const FOUND: f32 = 0.85;
/// 最像的要比第二像的高出这么多，否则分不清、按没找到算。
pub const CLEAR: f32 = 0.08;
/// 目标四周带多大余量（像素）。
pub const ROOM: f32 = 28.0;

#[derive(Clone, Debug, PartialEq)]
pub enum News {
    Moved { id: String, by: (i32, i32) },
    Lost { id: String },
    Back { id: String },
}

#[derive(Clone, Debug)]
struct Patch {
    w: u32,
    h: u32,
    gray: Vec<u8>,
    /// 4×4 块平均后的小图（粗找用）。
    sw: u32,
    sh: u32,
    small: Vec<u8>,
    /// 块左上角相对 area 左上角的偏移（帧内像素）。
    ox: i32,
    oy: i32,
}

fn luma(p: &[u8]) -> u8 {
    ((p[0] as u32 * 29 + p[1] as u32 * 150 + p[2] as u32 * 77) >> 8) as u8
}

fn gray_of(f: &Frame) -> Vec<u8> {
    f.bgra.chunks_exact(4).map(luma).collect()
}

/// 4×4 块平均（去噪 + 缩图）。
fn down4(g: &[u8], w: u32, h: u32) -> (Vec<u8>, u32, u32) {
    let (sw, sh) = (w / 4, h / 4);
    let mut out = vec![0u8; (sw * sh) as usize];
    for y in 0..sh {
        for x in 0..sw {
            let mut sum = 0u32;
            for dy in 0..4u32 {
                let row = ((y * 4 + dy) * w) as usize;
                for dx in 0..4u32 {
                    sum += g[row + (x * 4 + dx) as usize] as u32;
                }
            }
            out[(y * sw + x) as usize] = (sum / 16) as u8;
        }
    }
    (out, sw, sh)
}

/// 去均值归一化相关：p 是小图（pw × ph），在大图 g（gw × gh）的 (x, y) 处比。
fn corr_at(p: &[u8], pw: usize, ph: usize, g: &[u8], gw: usize, x: usize, y: usize, step: usize) -> f32 {
    let (mut sp, mut sw, mut spp, mut sww, mut spw, mut n) = (0f64, 0f64, 0f64, 0f64, 0f64, 0f64);
    let mut py = 0usize;
    while py < ph {
        let prow = py * pw;
        let grow = (y + py) * gw + x;
        let mut px = 0usize;
        while px < pw {
            let a = p[prow + px] as f64;
            let b = g[grow + px] as f64;
            sp += a;
            sw += b;
            spp += a * a;
            sww += b * b;
            spw += a * b;
            n += 1.0;
            px += step;
        }
        py += step;
    }
    if n <= 0.0 {
        return 0.0;
    }
    let cov = spw - sp * sw / n;
    let vp = spp - sp * sp / n;
    let vw = sww - sw * sw / n;
    if vp <= 1e-6 || vw <= 1e-6 {
        return 0.0;
    }
    (cov / (vp * vw).sqrt()) as f32
}

impl Patch {
    fn take(f: &Frame, area: [f32; 4]) -> Option<Self> {
        let (fw, fh) = (f.width as i32, f.height as i32);
        let ax = (area[0] - f.origin_x as f32).round() as i32;
        let ay = (area[1] - f.origin_y as f32).round() as i32;
        let x0 = ((ax as f32 - ROOM).floor() as i32).clamp(0, fw - 1);
        let y0 = ((ay as f32 - ROOM).floor() as i32).clamp(0, fh - 1);
        let x1 = ((area[2] - f.origin_x as f32 + ROOM).ceil() as i32).clamp(0, fw);
        let y1 = ((area[3] - f.origin_y as f32 + ROOM).ceil() as i32).clamp(0, fh);
        let (w, h) = (x1 - x0, y1 - y0);
        if w < 16 || h < 16 {
            return None;
        }
        let g = gray_of(f);
        let mut px = Vec::with_capacity((w * h) as usize);
        for y in y0..y1 {
            let base = (y as usize) * fw as usize;
            px.extend_from_slice(&g[base + x0 as usize..base + x1 as usize]);
        }
        let (small, sw, sh) = down4(&px, w as u32, h as u32);
        Some(Patch {
            w: w as u32,
            h: h as u32,
            gray: px,
            sw,
            sh,
            small,
            ox: x0 - ax,
            oy: y0 - ay,
        })
    }

    /// 在 (px, py)（帧内像素）处像不像。
    fn sim(&self, g: &[u8], fw: u32, fh: u32, px: i32, py: i32) -> f32 {
        let (pw, ph) = (self.w as i32, self.h as i32);
        if px < 0 || py < 0 || px + pw > fw as i32 || py + ph > fh as i32 {
            return 0.0;
        }
        corr_at(&self.gray, self.w as usize, self.h as usize, g, fw as usize, px as usize, py as usize, 1)
    }

    /// 整屏找：返回（最像的位置、相似度、第二像的相似度）。
    fn find(&self, g: &[u8], g4: &[u8], g4w: u32, g4h: u32, fw: u32, fh: u32) -> (i32, i32, f32, f32) {
        let (pw, ph) = (self.w as i32, self.h as i32);
        let (mx, my) = (fw as i32 - pw, fh as i32 - ph);
        if mx < 0 || my < 0 {
            return (0, 0, 0.0, 0.0);
        }
        let (sw, sh) = (self.sw as i32, self.sh as i32);
        let (smx, smy) = (g4w as i32 - sw, g4h as i32 - sh);
        let (mut bx, mut by, mut best, mut second) = (0, 0, -1.0_f32, -1.0_f32);
        if smx >= 0 && smy >= 0 {
            for y in 0..=smy {
                for x in 0..=smx {
                    let s = corr_at(&self.small, sw as usize, sh as usize, g4, g4w as usize, x as usize, y as usize, 1);
                    if s > best {
                        if best < 0.0 || (x - bx).abs() > 3 || (y - by).abs() > 3 {
                            second = second.max(best);
                        }
                        best = s;
                        bx = x;
                        by = y;
                    } else if s > second && ((x - bx).abs() > 3 || (y - by).abs() > 3) {
                        second = s;
                    }
                }
            }
        }
        // 粗找位置回到原分辨率，在 ±5 像素内细找
        let (c0x, c0y) = (bx * 4, by * 4);
        let (mut fx, mut fy, mut fbest, mut fsecond2) = (c0x, c0y, -1.0_f32, second);
        for dy in -5..=5 {
            for dx in -5..=5 {
                let (x, y) = (c0x + dx, c0y + dy);
                if x < 0 || y < 0 || x > mx || y > my {
                    continue;
                }
                let s = self.sim(g, fw, fh, x, y);
                if s > fbest {
                    if fbest < 0.0 || (x - fx).abs() > 4 || (y - fy).abs() > 4 {
                        fsecond2 = fsecond2.max(fbest);
                    }
                    fbest = s;
                    fx = x;
                    fy = y;
                } else if s > fsecond2 && ((x - fx).abs() > 4 || (y - fy).abs() > 4) {
                    fsecond2 = s;
                }
            }
        }
        (fx, fy, fbest.max(0.0), fsecond2.max(0.0))
    }
}

struct Anchor {
    id: String,
    /// 现在的位置（全屏坐标）。
    area: [f32; 4],
    patch: Patch,
    lost_since: Option<Instant>,
    reported_lost: bool,
}

/// 内容跟踪器。
pub struct Tracker {
    anchors: Vec<Anchor>,
    last_search: Option<Instant>,
}

impl Default for Tracker {
    fn default() -> Self {
        Self::new()
    }
}

impl Tracker {
    pub fn new() -> Self {
        Self { anchors: Vec::new(), last_search: None }
    }

    /// 记下一条标注指向的区域（拿当前帧当底图）。
    pub fn add(&mut self, id: &str, frame: &Frame, area: [f32; 4]) -> bool {
        let Some(patch) = Patch::take(frame, area) else {
            return false;
        };
        self.anchors.push(Anchor {
            id: id.to_string(),
            area,
            patch,
            lost_since: None,
            reported_lost: false,
        });
        true
    }

    pub fn remove(&mut self, id: &str) -> bool {
        let n = self.anchors.len();
        self.anchors.retain(|a| a.id != id);
        self.anchors.len() != n
    }

    pub fn len(&self) -> usize {
        self.anchors.len()
    }

    pub fn area_of(&self, id: &str) -> Option<[f32; 4]> {
        self.anchors.iter().find(|a| a.id == id).map(|a| a.area)
    }

    /// 看一帧，给出该报的消息。
    pub fn tick(&mut self, frame: &Frame, now: Instant) -> Vec<News> {
        let g = gray_of(frame);
        let (fw, fh) = (frame.width, frame.height);
        let (g4, g4w, g4h) = down4(&g, fw, fh);
        let mut news = Vec::new();
        let can_search = self.last_search.map_or(true, |t| now.duration_since(t) >= SEARCHES);
        let mut searched = false;
        for a in self.anchors.iter_mut() {
            let px = (a.area[0] - frame.origin_x as f32).round() as i32 + a.patch.ox;
            let py = (a.area[1] - frame.origin_y as f32).round() as i32 + a.patch.oy;
            let here = a.patch.sim(&g, fw, fh, px, py);
            if here >= STAYS {
                if a.reported_lost {
                    a.reported_lost = false;
                    news.push(News::Back { id: a.id.clone() });
                }
                a.lost_since = None;
                continue;
            }
            if !can_search {
                continue;
            }
            searched = true;
            let (bx, by, best, second) = a.patch.find(&g, &g4, g4w, g4h, fw, fh);
            let sure = best >= FOUND && best - second >= CLEAR;
            if sure {
                let (dx, dy) = (bx - px, by - py);
                if dx != 0 || dy != 0 {
                    a.area[0] += dx as f32;
                    a.area[1] += dy as f32;
                    a.area[2] += dx as f32;
                    a.area[3] += dy as f32;
                    if a.reported_lost {
                        a.reported_lost = false;
                        news.push(News::Back { id: a.id.clone() });
                    }
                    a.lost_since = None;
                    news.push(News::Moved { id: a.id.clone(), by: (dx, dy) });
                }
            } else {
                match a.lost_since {
                    None => a.lost_since = Some(now),
                    Some(t) if !a.reported_lost && now.duration_since(t) >= GONE => {
                        a.reported_lost = true;
                        news.push(News::Lost { id: a.id.clone() });
                    }
                    _ => {}
                }
            }
        }
        if searched {
            self.last_search = Some(now);
        }
        news
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::BackendKind;

    /// 一张有纹理的"页面"（随机明暗块，保证每块长得不一样）。
    fn page(w: u32, h: u32, seed: u32) -> Frame {
        let mut bgra = vec![0u8; (w as usize) * (h as usize) * 4];
        let mut s = seed.wrapping_mul(2_654_435_761).wrapping_add(7);
        for y in 0..h {
            for x in 0..w {
                s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let v = (s >> 24) as u8;
                let i = ((y as usize) * w as usize + x as usize) * 4;
                bgra[i] = v;
                bgra[i + 1] = v.wrapping_mul(3).wrapping_add(17);
                bgra[i + 2] = v.wrapping_add(60);
                bgra[i + 3] = 255;
            }
        }
        Frame::new(w, h, 0, 0, bgra, 0, BackendKind::Fake)
    }

    /// 把画面内容整体平移 (dx, dy)，移出去的地方填灰。
    fn moved(f: &Frame, dx: i32, dy: i32) -> Frame {
        let (w, h) = (f.width as i32, f.height as i32);
        let mut out = vec![128u8; (w as usize) * (h as usize) * 4];
        for y in 0..h {
            for x in 0..w {
                let (sx, sy) = (x - dx, y - dy);
                if sx < 0 || sy < 0 || sx >= w || sy >= h {
                    continue;
                }
                let si = ((sy as usize) * w as usize + sx as usize) * 4;
                let di = ((y as usize) * w as usize + x as usize) * 4;
                out[di..di + 4].copy_from_slice(&f.bgra[si..si + 4]);
            }
        }
        Frame::new(f.width, f.height, 0, 0, out, 0, BackendKind::Fake)
    }

    fn fill_rect(f: &mut Frame, x0: i32, y0: i32, x1: i32, y1: i32, v: u8) {
        for y in y0.max(0)..y1.min(f.height as i32) {
            for x in x0.max(0)..x1.min(f.width as i32) {
                let i = ((y as usize) * f.width as usize + x as usize) * 4;
                f.bgra[i] = v;
                f.bgra[i + 1] = v;
                f.bgra[i + 2] = v;
                f.bgra[i + 3] = 255;
            }
        }
    }

    #[test]
    fn ten_scroll_and_drag_cases_follow_within_two_pixels() {
        let base = page(400, 300, 5);
        let moves: [(i32, i32); 10] = [
            (0, 20),
            (0, -24),
            (14, -18),
            (-16, 12),
            (22, 0),
            (33, 17),
            (-25, 40),
            (60, -30),
            (-44, -20),
            (25, 25),
        ];
        let (mut correct, mut wrong) = (0, 0);
        for (i, &(dx, dy)) in moves.iter().enumerate() {
            let mut t = Tracker::new();
            assert!(t.add("m", &base, [150.0, 110.0, 230.0, 180.0]));
            let next = moved(&base, dx, dy);
            let now = Instant::now();
            let news = t.tick(&next, now);
            if let Some(News::Moved { by, .. }) = news.first() {
                if (by.0 - dx).abs() <= 2 && (by.1 - dy).abs() <= 2 {
                    correct += 1;
                } else {
                    wrong += 1;
                    println!("第 {} 例跟错：要 ({}, {}) 实际 ({}, {})", i, dx, dy, by.0, by.1);
                }
            } else {
                println!("第 {} 例没跟：{:?}", i, news);
            }
        }
        assert!(correct >= 9, "10 例里要 ≥9 跟对，实际 {}", correct);
        assert_eq!(wrong, 0, "不能有错跟");
    }

    #[test]
    fn ten_lost_cases_report_within_one_second_without_moving() {
        let base = page(320, 240, 9);
        let mut ok = 0;
        for _ in 0..10 {
            let mut t = Tracker::new();
            assert!(t.add("m", &base, [120.0, 90.0, 200.0, 160.0]));
            let before = t.area_of("m").unwrap();
            let mut f = base.clone();
            // 遮挡 / 换页：把这一块和周围全抹平
            fill_rect(&mut f, 60, 30, 260, 210, 128);
            let t0 = Instant::now();
            let mut lost_at: Option<Instant> = None;
            let mut moved_flag = false;
            for step in 1..=20u32 {
                let now = t0 + Duration::from_millis(step as u64 * 50);
                for n in t.tick(&f, now) {
                    match n {
                        News::Lost { .. } if lost_at.is_none() => lost_at = Some(now),
                        News::Moved { .. } => moved_flag = true,
                        _ => {}
                    }
                }
            }
            let in_time = lost_at.is_some_and(|at| at.duration_since(t0) <= Duration::from_secs(1));
            if in_time && !moved_flag && t.area_of("m") == Some(before) {
                ok += 1;
            } else {
                println!(
                    "lost case: in_time={} moved={} area={:?}",
                    in_time,
                    moved_flag,
                    t.area_of("m")
                );
            }
        }
        assert_eq!(ok, 10, "10 例走丢都要 1 秒内报告且不挪动");
    }
}
