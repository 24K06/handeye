//! chord.rs — T-024 组合键说话（学 SayHand chord.rs 的做法自研，不抄代码）。
//!
//! 约定按住一组修饰键（默认 Ctrl+Alt，可在设置里关掉）就说活：
//!   * 第一个修饰键按下时照常给前台（那时还看不出要干什么）；
//!   * 第二个修饰键按下、正好凑齐这一组 → 进入「说话中」：告诉前台第一个键已经松了（让系统键盘状态一致），
//!     不是 Ctrl 的组合补一对空键（NOTHING）防它弹出菜单或切输入法；此后这组键的按下/自动重复都拦下，前台一个事件都收不到；
//!   * 其中一个松开 → 「说话结束」；
//!   * 期间按了别的键（如 Ctrl+Alt+A）→ 这是完整快捷键：按原来顺序把 Ctrl、Alt、A 重新按给前台，自己退到一边，
//!     等所有键都松开后才允许下一次；这样既不吞快捷键，也不卡键。
//!
//! 本模块只做决定（`Step`：是否拦下、要代发给系统什么、要不要开始/结束说话），
//! 真正 SendInput 与低级钩子在接入层。

#![allow(dead_code)]

use std::time::{Duration, Instant};

/// 什么都不代表的安全键：Alt / Win / Shift 单独抬起会开菜单、开开始菜单或换输入法。
pub const NOTHING: u16 = 0xE8;
/// 右 Alt 在部分键盘布局是 AltGr，Windows 会替它加一个 Ctrl。
pub const RIGHT_ALT: u16 = 0xA5;
/// 修饰键连按重复的最长间隔；超过这么久没再按，视为「松开了但没人看见」（如锁屏后）。
pub const REPEATS: Duration = Duration::from_millis(1500);

/// 组合键说话默认要的一组：Ctrl+Alt。
pub const CTRL_ALT: u8 = 3;

/// 设置里写的组合名 → 位掩码。`off` 关闭（0）。
pub fn combo_mask(name: &str) -> Option<u8> {
    let mut m = 0u8;
    let mut any = false;
    for w in name.split('+').map(|w| w.trim().to_lowercase()) {
        any = true;
        m |= match w.as_str() {
            "ctrl" | "control" => 1,
            "alt" => 2,
            "shift" => 4,
            "win" => 8,
            "off" | "" | "none" => 0,
            _ => return None,
        };
    }
    if !any {
        return Some(0);
    }
    // 只允许 0（关闭）或至少两个修饰键（单按一个修饰键不能说话，不然 Ctrl+C 都会触发）
    let n = m.count_ones();
    if m == 0 || n >= 2 { Some(m) } else { None }
}

/// 修饰键归类：Ctrl=1，Alt=2，Shift=4，Win=8，其余为 0。
pub fn modifier(vk: u16) -> u8 {
    match vk {
        0x11 | 0xA2 | 0xA3 => 1,
        0x12 | 0xA4 | 0xA5 => 2,
        0x10 | 0xA0 | 0xA1 => 4,
        0x5B | 0x5C => 8,
        _ => 0,
    }
}

/// 给上层的信号。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Talk {
    /// 开始按住说话。
    Began,
    /// 松开了，这一段说完。
    Ended,
    /// 刚才不算：多按了一个键，是快捷键，已经整组还给前台。
    NotTalk,
}

/// 一个按键事件的处理结果。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Step {
    /// 给上层的信号（至多一个）。
    pub talk: Option<Talk>,
    /// 是否拦下这个按键事件（前台看不到）。
    pub hide: bool,
    /// 要代发给系统/前台的事件：键码与是否按下。
    pub tell: Vec<(u16, bool)>,
}

/// 组合键说话的状态机。
pub struct Combo {
    want: u8,
    /// 前台已经知道的修饰键（正常发过去的）。
    seen: Vec<u16>,
    /// 我们从前台那儿接过来的修饰键（按下被拦下，抬起也要拦）。
    own: Vec<u16>,
    talking: bool,
    /// 手滑多按了别的键：在整组松开之前都当快捷键处理。
    spoilt: bool,
    /// 右 Alt 被当成 AltGr 的那一对。
    altgr: bool,
    last: Option<Instant>,
}

fn bits(keys: &[u16]) -> u8 {
    keys.iter().fold(0, |m, &k| m | modifier(k))
}

impl Combo {
    pub fn new(want: u8) -> Self {
        Self {
            want,
            seen: Vec::new(),
            own: Vec::new(),
            talking: false,
            spoilt: false,
            altgr: false,
            last: None,
        }
    }

    /// 默认关闭时用的空操作组：want = 0 永远不会进入说话。
    pub fn off() -> Self {
        Self::new(0)
    }

    /// 当前前台知道的修饰键集合。
    pub fn known(&self) -> u8 {
        bits(&self.seen)
    }

    /// 正在按住说话。
    pub fn talking(&self) -> bool {
        self.talking
    }

    /// 长期没有新的按下：认为键其实已经松开（锁屏、切桌面后没收到抬起）。
    fn gone(&mut self, now: Instant) -> Option<Talk> {
        if self.own.is_empty() || self.last.is_some_and(|t| now.saturating_duration_since(t) < REPEATS) {
            return None;
        }
        self.own.clear();
        self.spoilt = false;
        if std::mem::take(&mut self.talking) {
            Some(Talk::Ended)
        } else {
            None
        }
    }

    /// 鼠标键按下：和修饰键一起按不算组合键说话。
    pub fn clicked(&mut self, now: Instant) -> Option<Talk> {
        self.spoilt |= !self.seen.is_empty();
        self.gone(now)
    }

    /// 修饰键的事件。`held`：系统认为还按着的修饰键位（Windows 给钩子的那份）。
    pub fn modifier(&mut self, vk: u16, scan: u32, down: bool, held: u8, now: Instant) -> Step {
        // AltGr 是 Windows 塞给我们的合成 Ctrl，不能当成用户按了 Ctrl
        if vk == 0xA2 && scan == 0x21D {
            self.altgr = down;
            return Step::default();
        }
        if vk == RIGHT_ALT && self.altgr {
            return Step::default();
        }
        // 系统说已经松开、我们却以为按着的，清掉（抬起没人看见）
        self.seen.retain(|&k| k == vk || held & modifier(k) != 0);
        if !down {
            return self.up(vk);
        }
        let mut talk = self.gone(now);
        // 我们接过来的键的自动重复
        if self.own.contains(&vk) {
            self.last = Some(now);
            return Step { talk: talk.take(), hide: true, tell: Vec::new() };
        }
        if self.seen.contains(&vk) {
            // 前台已知键的自动重复：照常放过去
            return Step { talk: talk.take(), ..Step::default() };
        }
        if !self.talking && !self.spoilt && bits(&self.seen) | bits(&self.own) | modifier(vk) == self.want && self.want != 0 {
            let mut tell = Vec::new();
            // 组合里第一个不是 Ctrl 时，补一对空键，防止单独的 Alt/Win/Shift 触发菜单
            if self.seen.iter().any(|&k| modifier(k) != 1) {
                tell.push((NOTHING, true));
                tell.push((NOTHING, false));
            }
            // 告诉前台先前那个键已经松开了
            for &k in self.seen.iter().rev() {
                tell.push((k, false));
            }
            self.own.append(&mut self.seen);
            self.own.push(vk);
            self.talking = true;
            self.last = Some(now);
            if talk.is_none() {
                talk = Some(Talk::Began);
            }
            return Step { talk, hide: true, tell };
        }
        if self.own.is_empty() {
            // 还没凑齐：这一个照常给前台
            self.seen.push(vk);
            return Step { talk: talk.take(), ..Step::default() };
        }
        // 已经接手了修饰键，又按了别的键：这是快捷键，整组还回去
        let s = self.hand_back(vk);
        self.seen.push(vk);
        Step { talk: s.talk.or(talk.take()), hide: s.hide, tell: s.tell }
    }

    fn up(&mut self, vk: u16) -> Step {
        let ours = self.own.contains(&vk);
        self.own.retain(|&k| k != vk);
        self.seen.retain(|&k| k != vk);
        if self.own.is_empty() && self.seen.is_empty() {
            self.spoilt = false;
        }
        let talk = if ours && std::mem::take(&mut self.talking) {
            Some(Talk::Ended)
        } else {
            None
        };
        Step { talk, hide: ours, tell: Vec::new() }
    }

    /// 其他的普通键按下。
    pub fn other(&mut self, vk: u16, now: Instant) -> Step {
        let talk = self.clicked(now);
        if self.own.is_empty() {
            Step { talk, hide: false, tell: Vec::new() }
        } else {
            let s = self.hand_back(vk);
            Step { talk: s.talk.or(talk), hide: s.hide, tell: s.tell }
        }
    }

    /// 整组还给前台：按按下的先后重新按一遍（先修饰键、后普通键）。
    fn hand_back(&mut self, vk: u16) -> Step {
        let talk = if std::mem::take(&mut self.talking) {
            Some(Talk::NotTalk)
        } else {
            None
        };
        self.seen.append(&mut self.own);
        self.spoilt = true;
        let mut tell: Vec<(u16, bool)> = self.seen.iter().map(|&k| (k, true)).collect();
        tell.push((vk, true));
        Step { talk, hide: true, tell }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const CTRL: u16 = 0xA2;
    const ALT: u16 = 0xA4;
    const SHIFT: u16 = 0xA0;
    const WIN: u16 = 0x5B;
    const A: u16 = 0x41;

    /// 一张假键盘 + 假前台窗口：记录前台实际收到了哪些键事件、哪些键还按着。
    struct Desk {
        c: Combo,
        t: Instant,
        down: Vec<u16>,
        /// 前台收到的事件（键码, 是否按下）；自动重复也记。
        heard: Vec<(u16, bool)>,
        /// `hide` 为真时前台肯定收不到，与 heard 独立核对。
        swallowed: usize,
        talks: Vec<Talk>,
    }

    impl Desk {
        fn new(want: u8) -> Self {
            Self { c: Combo::new(want), t: Instant::now(), down: Vec::new(), heard: Vec::new(), swallowed: 0, talks: Vec::new() }
        }
        fn press(&mut self, vk: u16) -> &mut Self {
            let h = self.held();
            self.key(vk, true, h)
        }
        fn release(&mut self, vk: u16) -> &mut Self {
            self.key(vk, false, 0)
        }
        fn key(&mut self, vk: u16, down: bool, held: u8) -> &mut Self {
            self.t += Duration::from_millis(40);
            let s = if modifier(vk) != 0 {
                self.c.modifier(vk, 0, down, held, self.t)
            } else if down {
                self.c.other(vk, self.t)
            } else {
                Step::default()
            };
            if let Some(t) = s.talk {
                self.talks.push(t);
            }
            if s.hide {
                self.swallowed += 1;
            }
            // 代发的事件 + （没拦下时）这个键本身，都到前台
            let mut events: Vec<(u16, bool)> = s.tell;
            if !s.hide {
                events.push((vk, down));
            }
            for (k, d) in events {
                self.down.retain(|&h| h != k);
                if d {
                    self.down.push(k);
                }
                self.heard.push((k, d));
            }
            self
        }
        /// 系统报告还按着的修饰键位（用来模拟“抬起没人看见”）
        fn held(&self) -> u8 {
            bits(&self.down)
        }
        fn take_talks(&mut self) -> Vec<Talk> {
            std::mem::take(&mut self.talks)
        }
        fn take_heard(&mut self) -> Vec<(u16, bool)> {
            std::mem::take(&mut self.heard)
        }
        /// 前台认为还按着的键（去掉 NOTHING）。
        fn stuck(&self) -> Vec<u16> {
            self.down.iter().copied().filter(|&k| k != NOTHING).collect()
        }
    }

    #[test]
    fn while_both_held_front_hears_neither_key_10_of_10() {
        let cases = [
            (CTRL, ALT, CTRL_ALT, false),
            (ALT, CTRL, CTRL_ALT, true),
            (WIN, CTRL, 9, false),
            (WIN, CTRL, 9, true),
            (SHIFT, ALT, 6, false),
            (ALT, SHIFT, 6, true),
            (CTRL, SHIFT, 5, false),
            (SHIFT, CTRL, 5, true),
            (CTRL, ALT, CTRL_ALT, false),
            (CTRL, ALT, CTRL_ALT, true),
        ];
        for (i, &(a, b, want, swap)) in cases.iter().enumerate() {
            let mut d = Desk::new(want);
            // 第一个键照常给前台（这时还看不出要干嘛）
            d.press(a);
            assert_eq!(d.take_talks(), vec![], "第 {i} 例：单按不能开口");
            assert_eq!(d.down, [a]);
            d.take_heard();
            // 第二个键按下 → 凑齐，进入说话
            d.key(b, true, d.held());
            assert_eq!(d.take_talks(), vec![Talk::Began], "第 {i} 例：凑齐即开口");
            assert!(d.c.talking());
            let heard = d.take_heard();
            // 前台听到的只有：让第一个键松手（平衡之前那次按下）+ 可能的一对空键；两个键的「按下」一个都没有
            assert!(!heard.iter().any(|&(k, dn)| dn && (k == a || k == b)), "第 {i} 例：前台不该收到修饰键按下 {heard:?}");
            assert_eq!(heard.last(), Some(&(a, false)), "第 {i} 例：告诉前台第一个键松了");
            if modifier(a) != 1 {
                assert!(heard.contains(&(NOTHING, true)) && heard.contains(&(NOTHING, false)), "第 {i} 例：非 Ctrl 要多一对空键");
            }
            // 按住期间的自动重复：全部拦下，前台零事件
            for _ in 0..100 {
                d.key(b, true, d.held());
            }
            d.take_heard();
            d.press(a); // 第一个键的重复也一样
            assert!(d.take_heard().is_empty(), "第 {i} 例：按住期间前台零事件");
            assert_eq!(d.stuck(), Vec::<u16>::new(), "第 {i} 例：前台不认为有键按着");
            // 任一个松开 → 结束
            d.release(if swap { b } else { a });
            assert_eq!(d.take_talks(), vec![Talk::Ended], "第 {i} 例：松开任一个都结束");
            assert!(!d.c.talking());
            d.take_heard();
            d.release(if swap { a } else { b });
            assert!(d.take_heard().is_empty(), "第 {i} 例：后松的那个抬起也不给前台");
            assert!(d.stuck().is_empty(), "第 {i} 例：没有卡住的键");
            assert!(d.c.own.is_empty() && d.c.seen.is_empty());
        }
    }

    #[test]
    fn ctrl_alt_a_reaches_front_as_full_shortcut_10_of_10() {
        for i in 0..10 {
            let mut d = Desk::new(CTRL_ALT);
            d.press(CTRL);
            d.key(ALT, true, d.held());
            assert_eq!(d.take_talks(), vec![Talk::Began]);
            d.take_heard();
            // 第三键 A 按下
            d.press(A);
            assert_eq!(d.take_talks(), vec![Talk::NotTalk], "第 {i} 例：刚才不算说话");
            assert!(!d.c.talking());
            // 前台按顺序收齐 Ctrl、Alt、A 的按下
            assert_eq!(d.take_heard(), vec![(CTRL, true), (ALT, true), (A, true)], "第 {i} 例：整组快捷键还给前台");
            assert_eq!(d.stuck(), vec![CTRL, ALT, A], "第 {i} 例：前台认为三个键都按着");
            // 此后按键照常给前台（重复的 A、松手），不被吞
            d.press(A);
            d.release(A);
            assert_eq!(d.take_heard(), vec![(A, true), (A, false)], "第 {i} 例：之后归前台");
            d.release(ALT);
            d.release(CTRL);
            assert_eq!(d.take_heard(), vec![(ALT, false), (CTRL, false)]);
            assert!(d.stuck().is_empty(), "第 {i} 例：松完不卡键");
            // 全部松开之前不能再次开口
            d.press(CTRL);
            d.key(ALT, true, d.held());
            d.take_heard();
            if i % 2 == 0 {
                d.release(ALT);
                d.release(CTRL);
                // 下一轮从头来：按一次完整组合又能说话
                d.take_talks();
                d.press(ALT);
                d.key(CTRL, true, d.held());
                assert!(d.take_talks().contains(&Talk::Began), "第 {i} 例：松开后还能再开口");
                d.release(CTRL);
                d.release(ALT);
            } else {
                // 不松 CTRL 只松 ALT，再按 ALT：spoil 状态还在，需全松才行
                d.release(ALT);
                d.release(CTRL);
                d.take_talks();
            }
            assert!(d.stuck().is_empty(), "第 {i} 例：收尾不卡键");
        }
    }

    #[test]
    fn stray_keys_clicks_and_lost_releases_never_leave_keys_stuck() {
        // Ctrl+C 后才按 Alt：不是组合，全部照常给前台
        let mut d = Desk::new(CTRL_ALT);
        d.press(CTRL).press(A).release(A).press(ALT).release(ALT).release(CTRL);
        assert_eq!(d.take_talks(), vec![]);
        assert!(!d.heard.iter().any(|&(k, _)| k == NOTHING));
        assert!(d.stuck().is_empty());

        // 组合里按鼠标：算手滑，不算说话（ clicked 之后第二个键来了也不开口）
        d.take_heard();
        d.press(CTRL);
        let t = d.t;
        d.c.clicked(t);
        d.press(ALT).release(ALT).release(CTRL);
        assert_eq!(d.take_talks(), vec![], "带鼠标的组合不算说话");
        assert!(d.stuck().is_empty());

        // 按住说话期间抬起事件丢了（如锁屏）：9 秒后一点都没松开又按 Ctrl
        d.take_heard();
        d.press(CTRL);
        d.key(ALT, true, d.held());
        assert_eq!(d.take_talks(), vec![Talk::Began]);
        d.take_heard();
        d.t += Duration::from_secs(9);
        assert!(d.take_talks().is_empty());
        d.press(CTRL); // 旧的 own 还在：先自己清掉并报 Ended，这个 Ctrl 当全新的给前台
        assert_eq!(d.take_talks(), vec![Talk::Ended], "超时没新按键就自己结束");
        assert!(!d.c.talking() && d.c.own.is_empty());
        d.press(ALT); // 重按 Alt 又能开口
        assert_eq!(d.take_talks(), vec![Talk::Began], "清掉旧会话后能重新开口");
        d.release(ALT);
        d.release(CTRL);
        assert!(d.stuck().is_empty(), "收尾不卡键");

        // AltGr（合成的 Ctrl）不参与
        let mut g = Combo::new(CTRL_ALT);
        let s = g.modifier(CTRL, 0x21D, true, 0, Instant::now());
        assert_eq!(s, Step::default());
        let s = g.modifier(RIGHT_ALT, 0, true, 1, Instant::now());
        assert_eq!(s, Step::default());
        let s = g.modifier(CTRL, 0x21D, false, 3, Instant::now());
        assert_eq!(s, Step::default());
        let s = g.modifier(RIGHT_ALT, 0, false, 2, Instant::now());
        assert_eq!(s, Step::default());
        assert!(!g.talking());

        // 设置里的写法
        assert_eq!(combo_mask("off"), Some(0));
        assert_eq!(combo_mask("ctrl+alt"), Some(CTRL_ALT));
        assert_eq!(combo_mask("Alt + Ctrl"), Some(CTRL_ALT));
        assert_eq!(combo_mask("ctrl+shift"), Some(5));
        assert_eq!(combo_mask("win+ctrl"), Some(9));
        assert_eq!(combo_mask("ctrl+alt+shift"), Some(7));
        assert_eq!(combo_mask("ctrl"), None, "单个修饰键不行");
        assert_eq!(combo_mask("ctrl+banana"), None);

        // 关闭（want=0）：按什么都没反应
        let mut desk = Desk { c: Combo::off(), t: d.t, down: vec![], heard: vec![], swallowed: 0, talks: vec![] };
        desk.press(CTRL).press(ALT).release(ALT).release(CTRL);
        assert_eq!(desk.take_talks(), vec![]);
        assert!(desk.c.own.is_empty());
        assert!(desk.stuck().is_empty());
    }
}
