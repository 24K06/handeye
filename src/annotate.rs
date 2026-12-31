//! annotate.rs — T-021 屏幕标注：5 种标注与擦除（学 SayHand annotate.rs 的做法自研，不抄代码）。
//!
//! * 5 种标注：圈（椭圆）、框（矩形）、箭头、线（穿过若干点）、文字（左上角起）。
//! * `Scene` 存全部标注；`hit` 按几何判断某个点命中哪一条；`erase` 删一条、`clear` 全清。
//! * `paint_over` 把线类标注画进一帧图（文字由窗口层用 GDI 画，测试按文字框算）。
//! * 标注层默认不入截图历史（`for_history` 保持原帧）；明确送模型的那张才带标注（`for_model`）。

#![allow(dead_code)]

use crate::capture::Frame;

pub type Pt = (f32, f32);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rgb(pub u8, pub u8, pub u8);

/// 默认墨色（紫）。
pub const INK: Rgb = Rgb(124, 92, 255);
pub const RED: Rgb = Rgb(230, 32, 32);
pub const WHITE: Rgb = Rgb(255, 255, 255);
pub const BLACK: Rgb = Rgb(0, 0, 0);
/// 线宽（像素）。
pub const WIDTH: f32 = 3.0;
/// 字大。
pub const FONT: f32 = 18.0;
/// 点离线多近算命中（像素）。
pub const HIT: f32 = 8.0;

#[derive(Clone, Debug, PartialEq)]
pub enum Shape {
    /// 外接框 x0, y0, x1, y1。
    Circle([f32; 4]),
    Box([f32; 4]),
    Arrow(Pt, Pt),
    /// 穿过这些点（下划线、勾、随手画）。
    Line(Vec<Pt>),
    /// 文字左上角。
    Text(Pt),
}

impl Shape {
    /// 折线（圈、框、箭头、线）。文字没有折线。
    pub fn strokes(&self) -> Vec<Vec<Pt>> {
        match self {
            Shape::Circle(r) => {
                let [x0, y0, x1, y1] = r;
                let (cx, cy) = ((x0 + x1) / 2.0, (y0 + y1) / 2.0);
                let (rx, ry) = ((x1 - x0).abs() / 2.0, (y1 - y0).abs() / 2.0);
                let n = 72;
                let mut pts = Vec::with_capacity(n + 1);
                for i in 0..=n {
                    let a = i as f32 / n as f32 * std::f32::consts::TAU;
                    pts.push((cx + rx * a.cos(), cy - ry * a.sin()));
                }
                vec![pts]
            }
            Shape::Box(r) => {
                let [x0, y0, x1, y1] = r;
                vec![vec![(*x0, *y0), (*x1, *y0), (*x1, *y1), (*x0, *y1), (*x0, *y0)]]
            }
            Shape::Arrow(a, b) => {
                let (dx, dy) = (b.0 - a.0, b.1 - a.1);
                let l = (dx * dx + dy * dy).sqrt().max(0.001);
                let (ux, uy) = (dx / l, dy / l);
                let head = 16.0_f32.min(l * 0.5);
                let (c, s) = (25.0_f32.to_radians().cos(), 25.0_f32.to_radians().sin());
                let (h1x, h1y) = (ux * c - uy * s, ux * s + uy * c);
                let (h2x, h2y) = (ux * c + uy * s, -ux * s + uy * c);
                vec![
                    vec![*a, *b],
                    vec![(b.0 - h1x * head, b.1 - h1y * head), *b],
                    vec![(b.0 - h2x * head, b.1 - h2y * head), *b],
                ]
            }
            Shape::Line(pts) => {
                if pts.len() < 2 {
                    vec![]
                } else {
                    vec![pts.clone()]
                }
            }
            Shape::Text(_) => vec![],
        }
    }
}

/// 字的宽度（近似，够做命中与文字框）。
pub fn text_width(text: &str) -> f32 {
    text.chars().map(|c| if c.is_ascii() { FONT * 0.55 } else { FONT }).sum::<f32>() + 8.0
}

/// 文字框：左、上、右、下。
pub fn text_box(at: Pt, text: &str) -> [f32; 4] {
    let w = text_width(text).max(FONT);
    let h = FONT * 1.4;
    [at.0, at.1, at.0 + w, at.1 + h]
}

#[derive(Clone, Debug, PartialEq)]
pub struct Mark {
    pub id: String,
    pub shape: Shape,
    pub text: String,
    pub color: Rgb,
    pub width: f32,
}

/// 一屏标注。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Scene {
    pub marks: Vec<Mark>,
}

impl Scene {
    pub fn add(&mut self, id: &str, shape: Shape, text: &str, color: Rgb) -> String {
        self.marks.push(Mark {
            id: id.to_string(),
            shape,
            text: text.to_string(),
            color,
            width: WIDTH,
        });
        id.to_string()
    }

    pub fn len(&self) -> usize {
        self.marks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.marks.is_empty()
    }

    pub fn erase(&mut self, id: &str) -> bool {
        let before = self.marks.len();
        self.marks.retain(|m| m.id != id);
        self.marks.len() != before
    }

    pub fn clear(&mut self) {
        self.marks.clear();
    }

    pub fn get(&self, id: &str) -> Option<&Mark> {
        self.marks.iter().find(|m| m.id == id)
    }

    /// 点落到哪条标注上（文字按文字框算，线类按离折线 ≤ HIT 像素算）。
    pub fn hit(&self, p: Pt) -> Option<&str> {
        let mut best: Option<(&str, f32)> = None;
        for m in &self.marks {
            let d = match &m.shape {
                Shape::Text(at) => {
                    let [x0, y0, x1, y1] = text_box(*at, &m.text);
                    if p.0 >= x0 - 2.0 && p.0 <= x1 + 2.0 && p.1 >= y0 - 2.0 && p.1 <= y1 + 2.0 {
                        0.0
                    } else {
                        f32::MAX
                    }
                }
                s => {
                    let mut d = f32::MAX;
                    for line in s.strokes() {
                        for seg in line.windows(2) {
                            d = d.min(seg_dist(p, seg[0], seg[1]));
                        }
                    }
                    d
                }
            };
            if d <= HIT && best.map_or(true, |(_, bd)| d < bd) {
                best = Some((&m.id, d));
            }
        }
        best.map(|(id, _)| id)
    }

    /// 所有要画的折线（连颜色、线宽）。
    pub fn strokes(&self) -> Vec<(Vec<Vec<Pt>>, Rgb, f32)> {
        self.marks.iter().map(|m| (m.shape.strokes(), m.color, m.width)).collect()
    }
}

fn seg_dist(p: Pt, a: Pt, b: Pt) -> f32 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let l2 = dx * dx + dy * dy;
    if l2 <= 1e-6 {
        return ((p.0 - a.0).powi(2) + (p.1 - a.1).powi(2)).sqrt();
    }
    let t = (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / l2).clamp(0.0, 1.0);
    let (qx, qy) = (a.0 + t * dx, a.1 + t * dy);
    ((p.0 - qx).powi(2) + (p.1 - qy).powi(2)).sqrt()
}

/// 把一条折线画进一帧（画在副本上，不改原帧）。
fn draw_line(g: &mut Frame, pts: &[Pt], c: Rgb, width: f32) {
    let (fw, fh) = (g.width as i32, g.height as i32);
    let reach = width / 2.0 + 0.5;
    let r = reach.ceil() as i32;
    for seg in pts.windows(2) {
        let (a, b) = (seg[0], seg[1]);
        let x0 = (a.0.min(b.0).floor() as i32 - r).clamp(0, fw - 1);
        let x1 = (a.0.max(b.0).ceil() as i32 + r).clamp(0, fw - 1);
        let y0 = (a.1.min(b.1).floor() as i32 - r).clamp(0, fh - 1);
        let y1 = (a.1.max(b.1).ceil() as i32 + r).clamp(0, fh - 1);
        if x1 < x0 || y1 < y0 {
            continue;
        }
        for y in y0..=y1 {
            for x in x0..=x1 {
                let p = (x as f32 + 0.5, y as f32 + 0.5);
                if seg_dist(p, a, b) <= reach {
                    let i = ((y as usize) * g.width as usize + x as usize) * 4;
                    g.bgra[i] = c.2;
                    g.bgra[i + 1] = c.1;
                    g.bgra[i + 2] = c.0;
                    g.bgra[i + 3] = 255;
                }
            }
        }
    }
}

/// 把场景里的线类标注画到一帧的副本上（原帧不动）；文字不在这里画（窗口层走 GDI）。
pub fn paint_over(f: &Frame, scene: &Scene) -> Frame {
    let mut g = f.clone();
    for m in &scene.marks {
        for line in m.shape.strokes() {
            draw_line(&mut g, &line, m.color, m.width);
        }
    }
    g
}

/// 进截图历史的那张：一律用干净帧（不带标注）。
pub fn for_history(f: &Frame) -> Frame {
    f.clone()
}

/// 明确送模型的那张：可带标注。
pub fn for_model(f: &Frame, scene: &Scene) -> Frame {
    paint_over(f, scene)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::BackendKind;

    fn flat(w: u32, h: u32) -> Frame {
        Frame::new(w, h, 0, 0, vec![40u8; (w * h * 4) as usize], 0, BackendKind::Fake)
    }

    #[test]
    fn five_shapes_hit_the_point_5_of_5() {
        let mut s = Scene::default();
        s.add("圈", Shape::Circle([100.0, 100.0, 200.0, 180.0]), "", INK);
        s.add("框", Shape::Box([300.0, 100.0, 420.0, 220.0]), "", RED);
        s.add("箭头", Shape::Arrow((100.0, 400.0), (300.0, 300.0)), "", WHITE);
        s.add("线", Shape::Line(vec![(500.0, 120.0), (520.0, 200.0), (560.0, 240.0)]), "", INK);
        s.add("字", Shape::Text((700.0, 300.0)), "点这里", BLACK);
        let probes: [(Pt, &str); 5] = [
            ((150.0, 100.0), "圈"),     // 椭圆最上沿
            ((300.0, 150.0), "框"),     // 框左边
            ((200.0, 350.0), "箭头"),   // 箭杆中点
            ((510.0, 160.0), "线"),     // 线第一段中点
            ((705.0, 310.0), "字"),     // 文字框内
        ];
        let mut ok = 0;
        for (p, want) in probes {
            if s.hit(p) == Some(want) {
                ok += 1;
            } else {
                println!("{} 没命中：{:?}", want, s.hit(p));
            }
        }
        assert_eq!(ok, 5, "5 种标注都要命中 5/5");
        assert!(s.hit((50.0, 50.0)).is_none(), "空白处不命中");
    }

    #[test]
    fn clear_restores_pixels_10_of_10() {
        let shapes: [Shape; 4] = [
            Shape::Circle([20.0, 20.0, 120.0, 90.0]),
            Shape::Box([40.0, 50.0, 150.0, 130.0]),
            Shape::Arrow((10.0, 200.0), (140.0, 150.0)),
            Shape::Line(vec![(20.0, 30.0), (90.0, 80.0), (160.0, 60.0)]),
        ];
        let mut ok = 0;
        for round in 0..10usize {
            let f = flat(200, 160);
            let mut s = Scene::default();
            let id = format!("m{}", round);
            s.add(&id, shapes[round % 4].clone(), "", INK);
            let painted = paint_over(&f, &s);
            let changed = painted.bgra != f.bgra;
            assert!(s.erase(&id), "第 {} 轮删得掉", round);
            let after = paint_over(&f, &s);
            if changed && after.bgra == f.bgra {
                ok += 1;
            }
        }
        assert_eq!(ok, 10, "擦掉后像素要回到原样 10/10");
    }

    #[test]
    fn history_has_no_marks_but_model_frame_has_10_of_10() {
        let f = flat(200, 160);
        let mut ok = 0;
        for round in 0..10usize {
            let mut s = Scene::default();
            let shape = match round % 3 {
                0 => Shape::Box([30.0, 30.0, 120.0, 90.0]),
                1 => Shape::Circle([40.0, 40.0, 130.0, 110.0]),
                _ => Shape::Line(vec![(10.0, 10.0), (150.0, 120.0)]),
            };
            s.add("m", shape, "", INK);
            let hist = for_history(&f);
            let model = for_model(&f, &s);
            if hist.bgra == f.bgra && model.bgra != f.bgra {
                ok += 1;
            }
        }
        assert_eq!(ok, 10, "历史帧 10/10 不带标注、送模型那张 10/10 带标注");
    }
}
