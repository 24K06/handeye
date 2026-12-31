//! bench.rs — T-029 固定 10 页点击准确率与延迟基准（学 SayHand `bench.rs` 的做法自研，不抄代码）。
//!
//! 用同一套「问模型要坐标 → 看落点在不在目标框里」的口径，在固定的 10 页（含一页副屏）上复跑：
//!   * 每页一个目标框（桌面坐标）与一句用户会说的话；
//!   * 每次跑输出一张表：每页命中与否、首个坐标、毫秒，外加合计命中率与 P50 / P90 延迟；
//!   * 同样的答法两次复跑结果应当一致；两次的命中率与延迟差异超过 2% 算异常（`diff` 给出比例）。
//! 模型怎么答由调用方（`ask` 闭包）决定：离线测试用固定答法，真机可以接真模型。

#![allow(dead_code)]

use crate::sim::Area;
use std::time::Instant;

/// 固定页数。
pub const PAGES: usize = 10;

/// 一页：名字、在第几块屏、用户说的话、要点中的目标框（桌面坐标）。
#[derive(Clone, Debug)]
pub struct BenchPage {
    pub name: &'static str,
    pub screen: usize,
    pub prompt: &'static str,
    pub target: Area,
}

/// 模型答的一次落点与耗时（毫秒）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Aim {
    pub x: i32,
    pub y: i32,
    pub ms: u64,
}

/// 一页的结果。
#[derive(Clone, Debug)]
pub struct Row {
    pub page: String,
    pub hit: bool,
    pub ms: Option<u64>,
    pub point: Option<(i32, i32)>,
}

/// 一轮跑完的结果。
#[derive(Clone, Debug)]
pub struct Report {
    pub rows: Vec<Row>,
    pub hits: usize,
    pub total: usize,
    pub p50_ms: u64,
    pub p90_ms: u64,
}

/// 固定的 10 页：9 页在主屏（0,0 1920×1080），第 10 页在副屏（1920 起）。
pub fn builtin() -> Vec<BenchPage> {
    let prompts = ["打开设置", "打开开始菜单", "看文件", "搜一下", "打开聊天", "看邮件", "看日历", "打开商店", "打开计算器", "副屏的窗口"];
    let names = ["设置", "开始", "文件", "搜索", "聊天", "邮件", "日历", "商店", "计算器", "副屏"];
    let mut out = Vec::with_capacity(PAGES);
    for i in 0..PAGES {
        let (screen, x0) = if i == PAGES - 1 { (1, 1920 + 320) } else { (0, 80 + i as i32 * 150) };
        out.push(BenchPage {
            name: names[i],
            screen,
            prompt: prompts[i],
            target: Area { x0, y0: 300, x1: x0 + 120, y1: 420 },
        });
    }
    out
}

/// 第 p 分位（0–1）：排序后取 `round((n-1)*p)` 那一项；空表给 0。
pub fn percentile(v: &mut [u64], p: f64) -> u64 {
    v.sort_unstable();
    if v.is_empty() {
        0
    } else {
        let i = ((v.len() - 1) as f64 * p).round() as usize;
        v[i.min(v.len() - 1)]
    }
}

/// 用一个「问一页、给一个落点与毫秒」的答法把全部页跑一遍。
pub fn run<F: FnMut(&BenchPage) -> Option<Aim>>(pages: &[BenchPage], ask: &mut F) -> Report {
    let mut rows = Vec::with_capacity(pages.len());
    let mut hits = 0usize;
    let mut times: Vec<u64> = Vec::new();
    for p in pages {
        let aim = ask(p);
        let hit = aim.as_ref().is_some_and(|a| p.target.contains(a.x, a.y));
        if hit {
            hits += 1;
        }
        if let Some(a) = &aim {
            times.push(a.ms);
        }
        rows.push(Row {
            page: p.name.to_string(),
            hit,
            ms: aim.as_ref().map(|a| a.ms),
            point: aim.as_ref().map(|a| (a.x, a.y)),
        });
    }
    let mut t = times.clone();
    let p50 = percentile(&mut t, 0.5);
    let mut t = times.clone();
    let p90 = percentile(&mut t, 0.9);
    Report { rows, hits, total: pages.len(), p50_ms: p50, p90_ms: p90 }
}

/// 真机用：自己掐表（每个落点返回 `(x, y)`，耗时为这次闭包调用的真实毫秒）。
pub fn run_timed<F: FnMut(&BenchPage) -> Option<(i32, i32)>>(pages: &[BenchPage], ask: &mut F) -> Report {
    run(pages, &mut |p| {
        let t0 = Instant::now();
        let pt = ask(p);
        let ms = t0.elapsed().as_millis() as u64;
        pt.map(|(x, y)| Aim { x, y, ms })
    })
}

impl Report {
    /// 命中率（0–1）。
    pub fn hit_rate(&self) -> f64 {
        if self.total == 0 {
            0.0
        } else {
            self.hits as f64 / self.total as f64
        }
    }

    /// 给人看的表：每页一行 + 合计（命中率、P50、P90）。
    pub fn table(&self) -> String {
        let mut out = String::new();
        out.push_str("| 页 | 命中 | 落点 | 毫秒 |\n|---|---|---|---|\n");
        for r in &self.rows {
            let pt = r.point.map(|(x, y)| format!("({x}, {y})")).unwrap_or_else(|| "—".to_string());
            let ms = r.ms.map(|m| m.to_string()).unwrap_or_else(|| "—".to_string());
            out.push_str(&format!("| {} | {} | {} | {} |\n", r.page, if r.hit { "是" } else { "否" }, pt, ms));
        }
        out.push_str(&format!(
            "合计：命中 {}/{}（{:.1}%），P50 {} ms，P90 {} ms\n",
            self.hits,
            self.total,
            self.hit_rate() * 100.0,
            self.p50_ms,
            self.p90_ms
        ));
        out
    }
}

/// 两次复跑的差异（比例，0 = 完全一致）：取命中率差、P50、P90 相对差里最大的那个。
/// 两次之间任一指标差超过 0.02（2%）就算不稳定。
pub fn diff(a: &Report, b: &Report) -> f64 {
    let hit = (a.hit_rate() - b.hit_rate()).abs();
    let rel = |x: u64, y: u64| {
        let m = x.max(y) as f64;
        if m == 0.0 {
            0.0
        } else {
            x.abs_diff(y) as f64 / m
        }
    };
    hit.max(rel(a.p50_ms, b.p50_ms)).max(rel(a.p90_ms, b.p90_ms))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 固定答法：前 9 页点框中心偏一点，最后一页故意点偏（用来算命中率 9/10）。
    fn fixed_beat(pages: &[BenchPage]) -> impl FnMut(&BenchPage) -> Option<Aim> + '_ {
        let mut i = 0usize;
        move |p: &BenchPage| {
            let (cx, cy) = p.target.center();
            let off = (i as i32 % 5) - 2;
            let aim = if i == pages.len() - 1 {
                Aim { x: p.target.x1 + 40, y: cy, ms: 600 }
            } else {
                Aim { x: cx + off, y: cy - off, ms: 100 + (i as u64) * 7 }
            };
            i += 1;
            Some(aim)
        }
    }

    #[test]
    fn ten_fixed_pages_are_rerunnable_and_rerun_diff_at_most_2_percent() {
        let pages = builtin();
        assert_eq!(pages.len(), PAGES, "固定 10 页");
        // 每页目标框都在它标的那块屏里；名字不重复
        for (i, p) in pages.iter().enumerate() {
            assert!(pages.iter().enumerate().all(|(j, q)| j == i || q.name != p.name), "第 {i} 页重名");
            let (sx, ex, ey) = if p.screen == 0 { (0, 1920, 1080) } else { (1920, 3840, 1080) };
            assert!(p.target.x0 >= sx && p.target.x1 < ex && p.target.y1 < ey, "{} 越屏", p.name);
        }
        let a = run(&pages, &mut fixed_beat(&pages));
        let b = run(&pages, &mut fixed_beat(&pages));
        assert_eq!(a.hits, 9, "9/10 命中");
        assert_eq!(a.total, 10);
        assert!((a.hit_rate() - 0.9).abs() < 1e-9);
        let d = diff(&a, &b);
        assert!(d <= 0.02, "两次复跑差异 {:.4} 应 ≤0.02", d);
        let table = a.table();
        assert!(table.contains("命中 9/10（90.0%）"), "{table}");
        assert!(table.contains("P50") && table.contains("P90"), "{table}");
        for p in &pages {
            assert!(table.contains(p.name), "表里缺页 {}", p.name);
        }
        assert_eq!(table.lines().count(), pages.len() + 3, "表头 2 行 + 10 页 + 合计 1 行");
    }

    #[test]
    fn no_answer_or_off_target_counts_as_miss() {
        let pages = builtin();
        let mut i = 0usize;
        let mut ask = |p: &BenchPage| {
            i += 1;
            match i {
                1 => None, // 没答
                2 => Some(Aim { x: p.target.x0 - 5, y: p.target.y0, ms: 50 }), // 点偏
                _ => {
                    let (x, y) = p.target.center();
                    Some(Aim { x, y, ms: 80 })
                }
            }
        };
        let r = run(&pages, &mut ask);
        assert_eq!(r.hits, 8);
        assert_eq!(r.rows[0].hit, false);
        assert!(r.rows[0].ms.is_none() && r.rows[0].point.is_none());
        assert_eq!(r.rows[1].hit, false);
        assert!(r.rows[1].ms == Some(50));
        assert!(r.rows[2].hit);
        // 耗时只按答了的 9 页算
        assert_eq!(r.p50_ms, 80);
    }

    #[test]
    fn percentile_works_and_diff_reports_instability() {
        let mut empty: Vec<u64> = vec![];
        assert_eq!(percentile(&mut empty, 0.5), 0);
        let mut one = vec![42u64];
        assert_eq!(percentile(&mut one, 0.5), 42);
        assert_eq!(percentile(&mut one, 0.9), 42);
        let mut ten: Vec<u64> = (1..=10).collect();
        assert_eq!(percentile(&mut ten, 0.5), 6);
        let mut ten: Vec<u64> = (1..=10).collect();
        assert_eq!(percentile(&mut ten, 0.9), 9);

        let pages = builtin();
        let a = run(&pages, &mut fixed_beat(&pages));
        // 第二次答得更差：一半点偏、耗时翻倍
        let mut j = 0usize;
        let b = run(&pages, &mut |p: &BenchPage| {
            j += 1;
            let (x, y) = p.target.center();
            if j % 2 == 0 {
                Some(Aim { x: p.target.x1 + 100, y, ms: 400 })
            } else {
                Some(Aim { x, y, ms: 400 })
            }
        });
        assert!(diff(&a, &b) > 0.02, "明显不一样的两次要报出来");

        // 真机掐表的入口也能跑（不卡时间，只看结果结构）
        let fast = run_timed(&pages, &mut |p: &BenchPage| Some(p.target.center()));
        assert_eq!(fast.total, PAGES);
        assert_eq!(fast.hits, PAGES);
    }
}
