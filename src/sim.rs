//! sim.rs — T-029 假桌面（学 SayHand `sim.rs` 的做法自研，不抄代码）。
//!
//! 给测试与回归用的「假桌面」：几个画面（状态）+ 规则（点这框 → 换那画；打这几个字 → 换那画），
//! 可以有一块副屏；坐标一律是**桌面坐标**（副屏的框从它的 x 起，与真机一致）。
//!
//! 配置是一段纯文本（每行一条，# 开头是注释）：
//! ```text
//! screen 0 0 1920 1080        # 主屏：原点 + 宽高
//! screen 1920 0 1920 1080     # 副屏
//! page home                   # 画面名（以下规则属于它）
//! click 100,100,300,200 -> menu
//! type "记事本" -> menu
//! page menu
//! click 2000,200,2200,400 -> home
//! start home
//! ```
//! 一张画面给模型看的就是一个 64×36 的纯色小图（颜色由画面名决定），换画面 = 换图。

#![allow(dead_code)]

use crate::capture::{BackendKind, Frame};

/// 假图尺寸。
pub const PICTURE: (u32, u32) = (64, 36);

/// 一块屏：桌面坐标里的原点与大小。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Screen {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

/// 一个框（桌面坐标，含边界）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Area {
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
}

impl Area {
    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.x0 && x <= self.x1 && y >= self.y0 && y <= self.y1
    }

    pub fn center(&self) -> (i32, i32) {
        ((self.x0 + self.x1) / 2, (self.y0 + self.y1) / 2)
    }
}

/// 一条规则：做什么（click / type）+ 条件（框 / 文字）→ 换到哪个画面。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rule {
    pub action: String,
    pub area: Option<Area>,
    pub text: Option<String>,
    pub to: String,
}

/// 一张画面。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page {
    pub name: String,
    pub rules: Vec<Rule>,
}

/// 假桌面。
#[derive(Clone, Debug)]
pub struct Desktop {
    screens: Vec<Screen>,
    pages: Vec<Page>,
    current: String,
}

impl Desktop {
    /// 读一段配置文本。
    pub fn parse(text: &str) -> Result<Desktop, String> {
        let mut screens: Vec<Screen> = Vec::new();
        let mut pages: Vec<Page> = Vec::new();
        let mut cur: Option<usize> = None;
        let mut start: Option<String> = None;

        let ints = |s: &str, n: usize| -> Option<Vec<i32>> {
            let v: Vec<i32> = s.split(',').map(|p| p.trim().parse::<i32>().ok()).collect::<Option<Vec<i32>>>()?;
            (v.len() == n).then_some(v)
        };

        for (idx, raw) in text.lines().enumerate() {
            let lineno = idx + 1;
            let line = raw.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            let mut words = line.splitn(2, char::is_whitespace);
            let head = words.next().unwrap_or("");
            let rest = words.next().unwrap_or("").trim();
            match head {
                "screen" => {
                    let nums: Vec<i32> = rest.split_whitespace().filter_map(|p| p.parse().ok()).collect();
                    if nums.len() != 4 || nums[2] <= 0 || nums[3] <= 0 {
                        return Err(format!("第 {lineno} 行：screen 写法应为 screen x y 宽 高"));
                    }
                    screens.push(Screen { x: nums[0], y: nums[1], w: nums[2] as u32, h: nums[3] as u32 });
                }
                "page" => {
                    if rest.is_empty() {
                        return Err(format!("第 {lineno} 行：page 后面要有画面名"));
                    }
                    match pages.iter().position(|p| p.name == rest) {
                        Some(i) => cur = Some(i),
                        None => {
                            pages.push(Page { name: rest.to_string(), rules: Vec::new() });
                            cur = Some(pages.len() - 1);
                        }
                    }
                }
                "start" => {
                    if rest.is_empty() {
                        return Err(format!("第 {lineno} 行：start 后面要有画面名"));
                    }
                    start = Some(rest.to_string());
                }
                "click" | "type" => {
                    let Some(ci) = cur else {
                        return Err(format!("第 {lineno} 行：规则前面要先写 page 画面名"));
                    };
                    let Some((cond, to)) = rest.rsplit_once("->") else {
                        return Err(format!("第 {lineno} 行：缺少 -> 和要换到的画面"));
                    };
                    let to = to.trim().to_string();
                    if to.is_empty() {
                        return Err(format!("第 {lineno} 行：-> 后面要写画面名"));
                    }
                    let cond = cond.trim();
                    let rule = if head == "click" {
                        let Some(v) = ints(cond, 4) else {
                            return Err(format!("第 {lineno} 行：click 后面应写 x0,y0,x1,y1（如 100,100,300,200）"));
                        };
                        if v[2] < v[0] || v[3] < v[1] {
                            return Err(format!("第 {lineno} 行：click 框的右下角要大于左上角"));
                        }
                        Rule { action: "click".into(), area: Some(Area { x0: v[0], y0: v[1], x1: v[2], y1: v[3] }), text: None, to }
                    } else {
                        let t = cond.trim().trim_matches(|c| c == '"' || c == '“' || c == '”');
                        if t.is_empty() {
                            return Err(format!("第 {lineno} 行：type 后面应写带引号的文字"));
                        }
                        Rule { action: "type".into(), area: None, text: Some(t.to_string()), to }
                    };
                    pages[ci].rules.push(rule);
                }
                _ => return Err(format!("第 {lineno} 行：不认识的写法「{head}」")),
            }
        }

        if screens.is_empty() {
            screens.push(Screen { x: 0, y: 0, w: 1920, h: 1080 });
        }
        if pages.is_empty() {
            return Err("没有定义任何画面（page）".into());
        }
        for p in &pages {
            for r in &p.rules {
                if !pages.iter().any(|q| q.name == r.to) {
                    return Err(format!("画面 {} 的规则指向不存在的画面 {}", p.name, r.to));
                }
            }
        }
        let start = start.ok_or_else(|| "缺少 start 行（从哪张画面开始）".to_string())?;
        if !pages.iter().any(|p| p.name == start) {
            return Err(format!("start 指向不存在的画面 {start}"));
        }
        Ok(Self { screens, pages, current: start })
    }

    /// 当前画面名。
    pub fn current(&self) -> &str {
        &self.current
    }

    /// 有几块屏、每块屏的位置。
    pub fn screens(&self) -> &[Screen] {
        &self.screens
    }

    /// 所有画面名。
    pub fn page_names(&self) -> Vec<&str> {
        self.pages.iter().map(|p| p.name.as_str()).collect()
    }

    /// 直接切到某个画面（测试复位用）。
    pub fn go(&mut self, name: &str) -> bool {
        if self.pages.iter().any(|p| p.name == name) {
            self.current = name.to_string();
            true
        } else {
            false
        }
    }

    /// 桌面坐标落在哪块屏、换算成那块屏自己的坐标（左上角为 0,0）。
    pub fn locate(&self, x: i32, y: i32) -> Option<(usize, i32, i32)> {
        for (i, s) in self.screens.iter().enumerate() {
            if x >= s.x && x < s.x + s.w as i32 && y >= s.y && y < s.y + s.h as i32 {
                return Some((i, x - s.x, y - s.y));
            }
        }
        None
    }

    /// 某块屏上的本屏坐标 → 桌面坐标；越界或屏号不对返回 None。
    pub fn to_desktop(&self, screen: usize, local_x: i32, local_y: i32) -> Option<(i32, i32)> {
        let s = self.screens.get(screen)?;
        if local_x < 0 || local_y < 0 || local_x >= s.w as i32 || local_y >= s.h as i32 {
            return None;
        }
        Some((s.x + local_x, s.y + local_y))
    }

    /// 点一下（桌面坐标）：命中规则就换画面并返回新画面名。
    pub fn click(&mut self, x: i32, y: i32) -> Option<String> {
        let cur = self.current.clone();
        let page = self.pages.iter().find(|p| p.name == cur)?;
        let hit = page
            .rules
            .iter()
            .find(|r| r.action == "click" && r.area.is_some_and(|a| a.contains(x, y)) && r.text.is_none())
            .cloned()?;
        self.current = hit.to.clone();
        Some(hit.to)
    }

    /// 打了一段字：命中规则就换画面并返回新画面名。
    pub fn type_text(&mut self, text: &str) -> Option<String> {
        let cur = self.current.clone();
        let page = self.pages.iter().find(|p| p.name == cur)?;
        let want = text.trim().to_lowercase();
        let hit = page
            .rules
            .iter()
            .find(|r| r.action == "type" && r.text.as_ref().is_some_and(|t| t.trim().to_lowercase() == want))
            .cloned()?;
        self.current = hit.to.clone();
        Some(hit.to)
    }

    /// 当前画面给模型看的那张假图（64×36 纯色，画面名一变颜色就变）。
    pub fn picture(&self) -> Frame {
        let (w, h) = PICTURE;
        let mut hash: u32 = 5381;
        for b in self.current.bytes() {
            hash = hash.wrapping_mul(33) ^ b as u32;
        }
        let b = (hash & 0xff) as u8;
        let g = ((hash >> 8) & 0xff) as u8;
        let r = ((hash >> 16) & 0xff) as u8;
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        for px in bgra.chunks_mut(4) {
            px[0] = b;
            px[1] = g;
            px[2] = r;
            px[3] = 255;
        }
        Frame::new(w, h, 0, 0, bgra, 0, BackendKind::Fake)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TWO_SCREENS: &str = "\
# 双屏假桌面
screen 0 0 1920 1080
screen 1920 0 1920 1080

page home
click 100,100,300,200 -> menu
type \"记事本\" -> opened

page menu
click 2000,200,2200,400 -> home

page opened
click 0,0,10,10 -> home
start home
";

    #[test]
    fn dual_screen_coordinates_10_of_10() {
        let d = Desktop::parse(TWO_SCREENS).unwrap();
        assert_eq!(d.screens().len(), 2);
        // 10 个桌面坐标点：主屏 4、副屏 4、两块屏的右下角 2
        let cases: [(i32, i32, usize, i32, i32); 10] = [
            (0, 0, 0, 0, 0),
            (1, 1, 0, 1, 1),
            (960, 540, 0, 960, 540),
            (1919, 1079, 0, 1919, 1079),
            (1920, 0, 1, 0, 0),
            (1921, 1, 1, 1, 1),
            (2880, 540, 1, 960, 540),
            (3839, 1079, 1, 1919, 1079),
            (0, 1079, 0, 0, 1079),
            (3839, 0, 1, 1919, 0),
        ];
        let mut ok = 0;
        for (x, y, si, lx, ly) in cases {
            if d.locate(x, y) == Some((si, lx, ly)) {
                ok += 1;
            }
            assert_eq!(d.to_desktop(si, lx, ly), Some((x, y)), "本屏({si},{lx},{ly}) 换算回桌面坐标");
        }
        assert_eq!(ok, 10, "双屏坐标 10/10");
        // 桌面外：左边、右边、下边
        for (x, y) in [(-1, 0), (3840, 0), (0, 1080), (100, -1)] {
            assert_eq!(d.locate(x, y), None, "({x},{y}) 不在任何屏上");
        }
        assert_eq!(d.to_desktop(0, 1920, 0), None, "本屏坐标越界");
        assert_eq!(d.to_desktop(2, 0, 0), None, "没有这块屏");
    }

    #[test]
    fn click_box_switches_picture_10_of_10() {
        let mut d = Desktop::parse(TWO_SCREENS).unwrap();
        let mut hits = 0;
        let mut misses = 0;
        let mut back = 0;
        for round in 0..10 {
            assert!(d.go("home"));
            let (bx, by) = (100 + round * 20, 100 + round * 8); // 框内 10 个不同点
            let before = d.picture();
            let got = d.click(bx, by);
            if got.as_deref() == Some("menu") && d.current() == "menu" && d.picture().bgra != before.bgra {
                hits += 1;
            }
            // 副屏上的框（桌面坐标 2000..2200）点回去
            let (bx, by) = (2000 + round * 15, 200 + round * 15);
            if d.click(bx, by).as_deref() == Some("home") && d.current() == "home" {
                back += 1;
            }
            // 框外点一下：不该换画面
            assert!(d.go("home"));
            if d.click(500, 500).is_none() && d.current() == "home" {
                misses += 1;
            }
        }
        assert_eq!(hits, 10, "规则「点这框→换那图」10/10 触发，图也换了");
        assert_eq!(back, 10, "副屏上的框 10/10 生效");
        assert_eq!(misses, 10, "框外 10/10 不乱换");
    }

    #[test]
    fn type_rule_works_and_bad_specs_explain_the_line() {
        let mut d = Desktop::parse(TWO_SCREENS).unwrap();
        assert_eq!(d.type_text("  记事本 ").as_deref(), Some("opened"));
        assert_eq!(d.current(), "opened");
        assert_eq!(d.type_text("记事本1"), None);

        let e = Desktop::parse("page a\nclick 0,0,10,10 -> nowhere\nstart a").unwrap_err();
        assert!(e.contains("不存在的画面 nowhere"), "{e}");
        let e = Desktop::parse("page a\nclick 1,2 -> a\nstart a").unwrap_err();
        assert!(e.contains("第 2 行"), "{e}");
        let e = Desktop::parse("page a\nfoo bar\nstart a").unwrap_err();
        assert!(e.contains("第 2 行") && e.contains("foo"), "{e}");
        let e = Desktop::parse("page a\nstart b").unwrap_err();
        assert!(e.contains("不存在的画面 b"), "{e}");
        let e = Desktop::parse("page a").unwrap_err();
        assert!(e.contains("start"), "{e}");
        let e = Desktop::parse("start a").unwrap_err();
        assert!(e.contains("画面"), "{e}");
    }

    #[test]
    fn one_screen_is_the_default_when_none_declared() {
        let mut d = Desktop::parse("page only\nclick 10,10,20,20 -> only\nstart only").unwrap();
        assert_eq!(d.screens().len(), 1);
        assert_eq!(d.locate(100, 100), Some((0, 100, 100)));
        assert_eq!(d.click(15, 15).as_deref(), Some("only"));
        assert_eq!(d.locate(1920, 0), None);
    }
}
