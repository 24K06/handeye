//! forethought.rs — 复杂指令先想一句（T-028，学 SayHand `forethought.rs` 的做法自研）。
//!
//! 短的指令（折算不到 12 个字）不值得先想；长的指令在发“第一步”的同时，另起一句“先想怎么做”
//! （不带图，后台线程），**不挡第一步**：想好了就取出来挂进提示，没想好第一步照常走。

#![allow(dead_code)]

use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

/// 折算长度达到这么多就算“复杂”，要先想一句。
pub const LONG: usize = 12;
/// 想的那句最多留多少字。
pub const MOST: usize = 400;

/// 折算长度：中文按字（每个算 1），连续英文/数字按词（每个词算 2）。
pub fn length(words: &str) -> usize {
    let words_en = words
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .count();
    words
        .chars()
        .filter(|c| !c.is_ascii() && c.is_alphanumeric())
        .count()
        + 2 * words_en
}

/// 需不需要先想一句：短的不需要。
pub fn need_plan(words: &str) -> bool {
    length(words) >= LONG
}

/// 后台正在想的那一句（不挡路）。
pub struct Ahead {
    rx: Receiver<String>,
    done: bool,
}

/// 复杂指令：后台另起一句“先想怎么做”，立刻返回（不等它）；短的返回 None。
pub fn think_in_background<F>(words: &str, f: F) -> Option<Ahead>
where
    F: FnOnce() -> String + Send + 'static,
{
    if !need_plan(words) {
        return None;
    }
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    Some(Ahead { rx, done: false })
}

impl Ahead {
    /// 想好了没有（不挡路）：好了就拿出来，没想好返回 None。
    pub fn ready(&mut self) -> Option<String> {
        if self.done {
            return None;
        }
        match self.rx.try_recv() {
            Ok(s) => {
                self.done = true;
                Some(clip(&s))
            }
            Err(_) => None,
        }
    }

    /// 等它想好（最多 `d` 秒的一段）；超时也不挡路，返回 None。
    pub fn wait(&mut self, d: Duration) -> Option<String> {
        if self.done {
            return None;
        }
        match self.rx.recv_timeout(d) {
            Ok(s) => {
                self.done = true;
                Some(clip(&s))
            }
            Err(_) => None,
        }
    }
}

/// 想的那句压一压：空白并成空格，最多 400 字。
pub fn clip(s: &str) -> String {
    let one: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    one.chars().take(MOST).collect()
}

/// 把想好的一句挂进“第一步”的提示（有就用，没有原样）。
pub fn with_plan(hint: Option<&str>, first_step_prompt: &str) -> String {
    match hint.map(str::trim).filter(|h| !h.is_empty()) {
        Some(h) => format!("{first_step_prompt}\n\n先想了一句：{h}"),
        None => first_step_prompt.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn long_request_thinks_in_background_without_waiting() {
        // 长度折算
        assert_eq!(length("打开记事本"), 5);
        assert_eq!(length("open the notepad"), 6);
        assert_eq!(length("用 Excel 做一张表"), 7);
        assert!(!need_plan("打开记事本"));
        assert!(need_plan("查一下明天去上海的高铁，挑最便宜的那班"));
        assert!(need_plan("compare these two laptops and write it down"));

        // 复杂指令：后台想一句，立刻返回，不挡第一步
        let t0 = Instant::now();
        let mut ahead = think_in_background("查一下明天去上海的高铁，挑最便宜的那班", || {
            std::thread::sleep(Duration::from_millis(250));
            "先在 12306 查车次，再按价格排序".to_string()
        })
        .expect("复杂指令要思考");
        assert!(t0.elapsed() < Duration::from_millis(100), "不能等它想好才返回");
        assert!(ahead.ready().is_none(), "还没想好：ready 不挡路返回空");
        // 第一步照常先走，之后想起来再取
        let first = with_plan(None, "第一步：打开浏览器");
        assert_eq!(first, "第一步：打开浏览器");
        let hint = ahead.wait(Duration::from_secs(2)).expect("等一会儿能拿到那一句");
        assert!(hint.contains("12306"));
        let with = with_plan(Some(&hint), "第一步：打开浏览器");
        assert!(with.contains("第一步：打开浏览器") && with.contains("12306"));
        // 已经取过就不重复给
        assert!(ahead.ready().is_none());
        assert!(ahead.wait(Duration::from_millis(10)).is_none());

        // 短指令不思考
        assert!(think_in_background("打开记事本", || "不该被调用".to_string()).is_none());
        // 超时不等（还是没想好就 None，不挡路）
        let mut slow = think_in_background("把这三份表合并成一份，再发到群里", || {
            std::thread::sleep(Duration::from_millis(400));
            "慢慢想".to_string()
        })
        .unwrap();
        assert!(slow.wait(Duration::from_millis(20)).is_none());
        // 之后还能等到（那线程还在跑）
        assert!(slow.wait(Duration::from_secs(2)).is_some());
    }

    #[test]
    fn ready_becomes_some_once_think_finishes() {
        let mut ahead = think_in_background("明天下午三点提醒我开会并准备材料", || "先打开日历再设提醒".into()).unwrap();
        let t0 = Instant::now();
        let mut got = None;
        while t0.elapsed() < Duration::from_secs(2) {
            if let Some(h) = ahead.ready() {
                got = Some(h);
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(got.as_deref(), Some("先打开日历再设提醒"));
        // 空白会压掉，太长的截断
        assert_eq!(clip("  a   b\n c "), "a b c");
        assert_eq!(clip(&"字".repeat(500)).chars().count(), MOST);
    }
}
