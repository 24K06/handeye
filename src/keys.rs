//! keys.rs — 键名与虚拟键码互转、组合键字符串解析（T-035）。
//!
//! 对照 SayHand `keys.rs` 的做法：一张固定键表（字母、数字、f1–f24、方向、编辑、修饰、
//! 媒体、鼠标侧键、标点…… 共 100+ 个），键名小写、别名归一；`Combo::parse("ctrl+shift+s")`
//! 解析成按下的键码序列（修饰键固定排 Ctrl → Alt → Shift → Win，主键在最后）。
//! 参考说明：只学做法与键名约定，没有复制 SayHand 代码。

#![allow(dead_code)]

pub const CTRL: u16 = 0x11;
pub const ALT: u16 = 0x12;
pub const SHIFT: u16 = 0x10;
pub const WIN: u16 = 0x5B;
pub const ESC: u16 = 0x1B;
pub const ENTER: u16 = 0x0D;
pub const TAB: u16 = 0x09;

/// 规范键名 → 虚拟键码（双向互转的底表）。
const KEYS: &[(&str, u16)] = &[
    // 字母 a–z
    ("a", 0x41), ("b", 0x42), ("c", 0x43), ("d", 0x44), ("e", 0x45), ("f", 0x46),
    ("g", 0x47), ("h", 0x48), ("i", 0x49), ("j", 0x4A), ("k", 0x4B), ("l", 0x4C),
    ("m", 0x4D), ("n", 0x4E), ("o", 0x4F), ("p", 0x50), ("q", 0x51), ("r", 0x52),
    ("s", 0x53), ("t", 0x54), ("u", 0x55), ("v", 0x56), ("w", 0x57), ("x", 0x58),
    ("y", 0x59), ("z", 0x5A),
    // 数字 0–9
    ("0", 0x30), ("1", 0x31), ("2", 0x32), ("3", 0x33), ("4", 0x34),
    ("5", 0x35), ("6", 0x36), ("7", 0x37), ("8", 0x38), ("9", 0x39),
    // 功能键 f1–f24
    ("f1", 0x70), ("f2", 0x71), ("f3", 0x72), ("f4", 0x73), ("f5", 0x74), ("f6", 0x75),
    ("f7", 0x76), ("f8", 0x77), ("f9", 0x78), ("f10", 0x79), ("f11", 0x7A), ("f12", 0x7B),
    ("f13", 0x7C), ("f14", 0x7D), ("f15", 0x7E), ("f16", 0x7F), ("f17", 0x80), ("f18", 0x81),
    ("f19", 0x82), ("f20", 0x83), ("f21", 0x84), ("f22", 0x85), ("f23", 0x86), ("f24", 0x87),
    // 方向
    ("left", 0x25), ("up", 0x26), ("right", 0x27), ("down", 0x28),
    // 编辑
    ("enter", 0x0D), ("esc", 0x1B), ("tab", 0x09), ("space", 0x20), ("backspace", 0x08),
    ("delete", 0x2E), ("insert", 0x2D), ("home", 0x24), ("end", 0x23),
    ("pageup", 0x21), ("pagedown", 0x22),
    // 修饰
    ("ctrl", 0x11), ("alt", 0x12), ("shift", 0x10), ("win", 0x5B),
    // 媒体
    ("volume_mute", 0xAD), ("volume_down", 0xAE), ("volume_up", 0xAF),
    ("media_next", 0xB0), ("media_prev", 0xB1), ("media_stop", 0xB2), ("media_play_pause", 0xB3),
    // 鼠标侧键（Windows 也把它们当虚拟键）
    ("mouse4", 0x05), ("mouse5", 0x06),
    // 其他常用
    ("printscreen", 0x2C), ("pause", 0x13), ("caps_lock", 0x14), ("num_lock", 0x90),
    ("scroll_lock", 0x91), ("menu", 0x5D),
    // 标点
    ("minus", 0xBD), ("equals", 0xBB), ("comma", 0xBC), ("period", 0xBE), ("slash", 0xBF),
    ("backslash", 0xDC), ("semicolon", 0xBA), ("quote", 0xDE),
    ("bracket_left", 0xDB), ("bracket_right", 0xDD), ("backquote", 0xC0),
];

/// 别名 → 规范键名。
const ALIASES: &[(&str, &str)] = &[
    ("control", "ctrl"),
    ("windows", "win"), ("super", "win"), ("meta", "win"), ("cmd", "win"),
    ("return", "enter"), ("escape", "esc"), ("del", "delete"), ("ins", "insert"),
    ("pgup", "pageup"), ("page_up", "pageup"), ("pgdn", "pagedown"), ("page_down", "pagedown"),
    ("spacebar", "space"),
    ("arrowleft", "left"), ("arrow_left", "left"), ("arrowup", "up"), ("arrow_up", "up"),
    ("arrowright", "right"), ("arrow_right", "right"), ("arrowdown", "down"), ("arrow_down", "down"),
    ("prtsc", "printscreen"), ("print_screen", "printscreen"),
    ("apps", "menu"), ("contextmenu", "menu"), ("context_menu", "menu"),
    ("capslock", "caps_lock"), ("numlock", "num_lock"), ("scrolllock", "scroll_lock"),
    ("play_pause", "media_play_pause"), ("media_play", "media_play_pause"),
    ("next_track", "media_next"), ("prev_track", "media_prev"),
    ("vol_up", "volume_up"), ("vol_down", "volume_down"), ("mute", "volume_mute"),
    ("mouse_4", "mouse4"), ("mouse_5", "mouse5"),
    ("left_bracket", "bracket_left"), ("right_bracket", "bracket_right"),
    ("backtick", "backquote"), ("grave", "backquote"),
    ("space_bar", "space"),
];

/// 键名（不分大小写、可带别名）→ 虚拟键码。
pub fn vk(name: &str) -> Option<u16> {
    let raw = name.trim().to_lowercase();
    if raw.is_empty() {
        return None;
    }
    // "ctrl+a" 里混进空格也行；键名内部的连字符/空格按别名规则处理
    let n = raw.replace([' ', '-'], "_");
    let canonical = ALIASES
        .iter()
        .find(|(a, _)| *a == n || *a == raw)
        .map(|(_, c)| *c)
        .unwrap_or(raw.as_str());
    KEYS.iter().find(|(k, _)| *k == canonical).map(|(_, v)| *v)
}

/// 虚拟键码 → 规范键名（`vk(name(v))` 必回原键）。
pub fn name(v: u16) -> Option<&'static str> {
    KEYS.iter().find(|(_, k)| *k == v).map(|(n, _)| *n)
}

/// 这个键是不是修饰键，返回位：1 Ctrl / 2 Alt / 4 Shift / 8 Win（左右两个都算同一个）。
pub fn modifier(v: u16) -> u8 {
    match v {
        0x11 | 0xA2 | 0xA3 => 1,
        0x12 | 0xA4 | 0xA5 => 2,
        0x10 | 0xA0 | 0xA1 => 4,
        0x5B | 0x5C => 8,
        _ => 0,
    }
}

/// 一组修饰键位的中文名。
pub fn modifier_names(m: u8) -> String {
    let all = [(1, "Ctrl"), (2, "Alt"), (4, "Shift"), (8, "Win")];
    all.iter()
        .filter(|(b, _)| m & b != 0)
        .map(|(_, n)| *n)
        .collect::<Vec<_>>()
        .join("+")
}

/// 是否需要扩展键标志（方向键、Home/End、Win 键等）。
pub fn extended(v: u16) -> bool {
    matches!(v, 0x21..=0x28 | 0x2C..=0x2E | 0x5B..=0x5D)
}

/// 解析好的一组组合键。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Combo {
    /// 按下的顺序：修饰键（固定 Ctrl → Alt → Shift → Win）在前，主键在后。
    pub keys: Vec<u16>,
    /// 修饰键位（见 `modifier`）。
    pub mods: u8,
}

impl Combo {
    /// "ctrl+shift+s" / "Ctrl + Shift + S" / "win" / "f8" / "ctrl++"（= ctrl 加号）。
    /// 认不出任何一个键名、或空串 → None。
    pub fn parse(s: &str) -> Option<Combo> {
        let t = s.trim().to_lowercase();
        if t.is_empty() {
            return None;
        }
        let t = if t == "+" || t == "plus" {
            "plus".to_string()
        } else if let Some(p) = t.strip_suffix("++") {
            format!("{p}+plus")
        } else {
            t
        };
        let mut keys: Vec<u16> = Vec::new();
        for part in t.split('+').map(str::trim) {
            // "plus" 是 = 键（0xBB）的同义写法（"ctrl++" 会切成 "ctrl" 和 "plus"）
            let k = match vk(part) {
                Some(k) => k,
                None if part == "plus" => vk("equals")?,
                None => return None,
            };
            if !keys.contains(&k) {
                keys.push(k);
            }
        }
        if keys.is_empty() {
            return None;
        }
        let mut mods = 0u8;
        for &k in &keys {
            mods |= modifier(k);
        }
        // 固定顺序：修饰键按 Ctrl/Alt/Shift/Win，其余键保持原顺序放最后
        let mut ordered: Vec<u16> = Vec::new();
        for slot in [1u8, 2, 4, 8] {
            if keys.iter().any(|&k| modifier(k) == slot) {
                let k = match slot {
                    1 => CTRL,
                    2 => ALT,
                    4 => SHIFT,
                    _ => WIN,
                };
                ordered.push(k);
            }
        }
        for &k in &keys {
            if modifier(k) == 0 {
                ordered.push(k);
            }
        }
        Some(Combo { keys: ordered, mods })
    }

    /// 唯一的非修饰键（组合键的主键），没有或不止一个 → None。
    pub fn main(&self) -> Option<u16> {
        let mut it = self.keys.iter().filter(|&&k| modifier(k) == 0);
        it.next().copied().filter(|_| it.next().is_none())
    }

    /// 打印成 "Ctrl+Shift+S" 这种人看的样子。
    pub fn pretty(&self) -> String {
        self.keys
            .iter()
            .filter_map(|&k| {
                let n = name(k)?;
                let mut cs = n.chars();
                let up = match cs.next() {
                    Some(c) => c.to_uppercase().collect::<String>() + cs.as_str(),
                    None => String::new(),
                };
                Some(up)
            })
            .collect::<Vec<_>>()
            .join("+")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sixty_common_keys_roundtrip_60_of_60() {
        // 清点 60 个常用键：字母/数字/功能键/方向/编辑/修饰/媒体/鼠标侧键/标点都要有
        assert!(KEYS.len() >= 60);
        // 1) 表里每个键：vk(name(v)) == v，name(vk(n)) == n，键码不重复
        let mut codes: Vec<u16> = KEYS.iter().map(|(_, v)| *v).collect();
        codes.sort();
        codes.dedup();
        assert_eq!(codes.len(), KEYS.len(), "duplicate vk in table");
        for (n, v) in KEYS {
            assert_eq!(vk(n), Some(*v), "vk({}) wrong", n);
            assert_eq!(name(*v), Some(*n), "name({:#x}) wrong", v);
        }
        // 2) 抽查 60 个常见键：大小写不敏感、别名可认、双向一致
        let mut samples: Vec<(&str, u16)> = vec![
            ("a", 0x41), ("z", 0x5A), ("0", 0x30), ("9", 0x39),
            ("f1", 0x70), ("f2", 0x71), ("f3", 0x72), ("f4", 0x73),
            ("f5", 0x74), ("f6", 0x75), ("f7", 0x76), ("f8", 0x77),
            ("f9", 0x78), ("f10", 0x79), ("f11", 0x7A), ("f12", 0x7B),
            ("f13", 0x7C), ("f14", 0x7D), ("f15", 0x7E), ("f16", 0x7F),
            ("f17", 0x80), ("f18", 0x81), ("f19", 0x82), ("f20", 0x83),
            ("f21", 0x84), ("f22", 0x85), ("f23", 0x86), ("f24", 0x87),
            ("left", 0x25), ("up", 0x26), ("right", 0x27), ("down", 0x28),
            ("enter", 0x0D), ("esc", 0x1B), ("tab", 0x09), ("space", 0x20),
            ("backspace", 0x08), ("delete", 0x2E), ("insert", 0x2D), ("home", 0x24),
            ("end", 0x23), ("pageup", 0x21), ("pagedown", 0x22),
            ("ctrl", 0x11), ("alt", 0x12), ("shift", 0x10), ("win", 0x5B),
            ("volume_mute", 0xAD), ("volume_down", 0xAE), ("volume_up", 0xAF),
            ("media_next", 0xB0), ("media_prev", 0xB1), ("media_stop", 0xB2),
            ("media_play_pause", 0xB3), ("mouse4", 0x05), ("mouse5", 0x06),
            ("printscreen", 0x2C), ("pause", 0x13), ("caps_lock", 0x14), ("menu", 0x5D),
        ];
        assert_eq!(samples.len(), 60);
        let mut ok = 0usize;
        for (n, v) in samples.drain(..) {
            let up = n.to_uppercase();
            if vk(n) == Some(v) && vk(&up) == Some(v) && name(v) == Some(n) && vk(name(v).unwrap()) == Some(v) {
                ok += 1;
            }
        }
        assert_eq!(ok, 60, "60 common keys bidirectional 60/60");
        // 3) 别名、错误键名、越界功能键
        assert_eq!(vk("escape"), Some(0x1B));
        assert_eq!(vk("Control"), Some(0x11));
        assert_eq!(vk("Windows"), Some(0x5B));
        assert_eq!(vk("del"), Some(0x2E));
        assert_eq!(vk("arrow_left"), Some(0x25));
        assert_eq!(vk("page_up"), Some(0x21));
        assert_eq!(vk("mouse4"), Some(0x05));
        assert_eq!(vk("mouse_5"), Some(0x06));
        assert_eq!(vk("f25"), None);
        assert_eq!(vk("banana"), None);
        assert_eq!(vk(""), None);
        assert_eq!(name(0x00), None);
    }

    #[test]
    fn combos_parse_in_canonical_order() {
        let c = Combo::parse("Ctrl + Shift + s").unwrap();
        assert_eq!(c.keys, vec![CTRL, SHIFT, 0x53]);
        assert_eq!(c.mods, 1 | 4);
        assert_eq!(c.main(), Some(0x53));
        assert_eq!(c.pretty(), "Ctrl+Shift+S");
        // 顺序无关
        assert_eq!(Combo::parse("shift+alt+ctrl+f9").unwrap(), Combo::parse("ctrl+alt+shift+f9").unwrap());
        assert_eq!(Combo::parse("shift+alt+ctrl+f9").unwrap().keys, vec![CTRL, ALT, SHIFT, 0x78]);
        assert_eq!(Combo::parse("win+r").unwrap().keys, vec![WIN, 0x52]);
        assert_eq!(Combo::parse("win").unwrap().keys, vec![WIN]);
        assert_eq!(Combo::parse("f12").unwrap().keys, vec![0x7B]);
        assert_eq!(Combo::parse("ctrl++").unwrap().keys, vec![CTRL, 0xBB]);
        assert_eq!(Combo::parse("ctrl+ctrl+a").unwrap().keys, vec![CTRL, 0x41]);
        assert_eq!(Combo::parse("ctrl+banana"), None);
        assert_eq!(Combo::parse(""), None);
        assert_eq!(Combo::parse("ctrl+"), None);
    }
}
