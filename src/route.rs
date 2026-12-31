//! route.rs — T-040 阶段五B：29 个动作的路由引擎（学 SayHand `executor.rs` 里按动作分派的做法自研，不抄代码）。
//!
//! 一个动作（`action::Act`，共 29 种）进、一条去路（`Routed`）出，**每个动作都有明确分支**：
//!   * `Uia`      —— 旧 8 个 UIA 动作（click / invoke / set_value / toggle / type / send / delete / pay），
//!                  走原来的确定性优先路径（gate::decide → executor::execute），一点不变；
//!   * `Gesture`  —— 5 种手势（双击 / 右键 / 拖动快慢两档 / 滚轮上下 / 长按），全部交 `Executor::gesture`，
//!                  时序在 `gesture.rs`。`hold` 按住鼠标左键就是长按（指针当前位置）；
//!   * `Move` / `Hold` / `Release` / `Hotkey` / `OpenApp` / `Pause` / `Done` —— 执行器与外壳能直接做的；
//!   * `Refused`  —— 还没接上的界面 / 上下文类动作（T-041 / T-042 接）：不静默丢，返回 refused + 一句人话（trouble）。
//!
//! 本文件纯逻辑（不碰 Windows），离线可测；真正的执行在 `main.rs` 的 `LiveRunner::execute_act`。

#![allow(dead_code)]

use crate::action::{Act, WaitOn};
use crate::gate::{ActionKind, TargetQuery};
use crate::trouble;

/// 拖动多长算「慢档」（像素）：超过这个距离放慢拖；更短（或正好）用快档。
pub const DRAG_SLOW_PX: f64 = 400.0;
/// `pause` 最长允许多久（毫秒）；再长请用户先说话，不让模型睡死。
pub const PAUSE_MAX_MS: u64 = 60_000;
/// 滚轮一次最多几格。
pub const SCROLL_MAX_NOTCHES: i32 = 30;
/// refused 时小球状态条上给的那句人话（与 trouble::Unsupported 一致）。
pub const REFUSED_WORDS: &str = "这个动作还没接上 暂时做不了";

/// 5 种指针手势（与 `executor::Gesture` 一一对应，Windows 接线层直接翻过去）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GestureKind {
    DoubleClick { x: i32, y: i32 },
    RightClick { x: i32, y: i32 },
    /// `slow`：长距离慢档（`DRAG_SLOW_PX` 起），短距离快档。
    Drag { from: (i32, i32), to: (i32, i32), slow: bool },
    Scroll { x: i32, y: i32, down: bool, notches: u32 },
    /// 长按：`at` 为 None 时按在指针当前位置（`hold` 按住鼠标左键）。
    LongPress { at: Option<(i32, i32)> },
}

/// 一个动作的去路。
#[derive(Clone, Debug, PartialEq)]
pub enum Routed {
    /// 旧 8 个 UIA 动作：原样交给原有确定性优先路径。
    Uia {
        kind: ActionKind,
        target: TargetQuery,
        text: Option<String>,
    },
    /// 指针手势：交 `Executor::gesture`。
    Gesture(GestureKind),
    /// 把指针移到 (x, y)（不点）。
    Move { x: i32, y: i32 },
    /// 按住一组键（不松，等 release）。
    Hold { keys: String },
    /// 松开按住的键（含指针归还）。
    Release,
    /// 按一组组合键（按下 → 弹起 → 逆序松开）。
    Hotkey { keys: String },
    /// 打开程序（按名字）。
    OpenApp { name: String },
    /// 等一会儿（毫秒，≤ PAUSE_MAX_MS）。
    Pause { ms: u64 },
    /// 任务到此为止。
    Done { text: Option<String> },
    /// 在屏幕上画一笔标注（框 + 文字），由标注层窗口显示（T-041）。
    Annotate { text: String, x: i32, y: i32, to_x: i32, to_y: i32 },
    /// 不支持（或参数不行）：refused + 一句人话，不静默丢。
    Refused {
        reason: &'static str,
        words: &'static str,
        detail: String,
    },
}

impl Routed {
    /// 路由名（日志 `route=<名>` 用）。
    pub fn name(&self) -> &'static str {
        match self {
            Routed::Uia { .. } => "uia",
            Routed::Gesture(_) => "gesture",
            Routed::Move { .. } => "move",
            Routed::Hold { .. } => "hold",
            Routed::Release => "release",
            Routed::Hotkey { .. } => "hotkey",
            Routed::OpenApp { .. } => "open_app",
            Routed::Pause { .. } => "pause",
            Routed::Done { .. } => "done",
            Routed::Annotate { .. } => "annotate",
            Routed::Refused { .. } => "refused",
        }
    }

    pub fn is_refused(&self) -> bool {
        matches!(self, Routed::Refused { .. })
    }

    /// 路由失败时的那句人话（支持的路由返回 None）。
    pub fn refused_words(&self) -> Option<&'static str> {
        match self {
            Routed::Refused { words, .. } => Some(words),
            _ => None,
        }
    }
}

fn refused(reason: &'static str, detail: String) -> Routed {
    let said = trouble::explain(&detail);
    Routed::Refused {
        reason,
        words: said.words,
        detail,
    }
}

fn uia(kind: ActionKind, target: &TargetQuery, text: Option<String>) -> Routed {
    Routed::Uia {
        kind,
        target: target.clone(),
        text,
    }
}

/// 这串键是不是「按住鼠标左键」（长按）。
fn is_left_mouse(keys: &str) -> bool {
    matches!(
        keys.trim().to_lowercase().as_str(),
        "left" | "mouse_left" | "左键" | "鼠标左键"
    )
}

/// 是不是在说某个鼠标键（长按以外的鼠标键暂不支持按着不放）。
fn mouse_word(keys: &str) -> bool {
    let k = keys.trim().to_lowercase();
    k.starts_with("mouse_") || k.starts_with("鼠标") || matches!(k.as_str(), "right" | "middle" | "左键" | "右键" | "中键")
}

/// 拖动快慢：距离 ≥ `DRAG_SLOW_PX` 用慢档，更短用快档。
pub fn drag_slow(from: (i32, i32), to: (i32, i32)) -> bool {
    let dx = (to.0 - from.0) as f64;
    let dy = (to.1 - from.1) as f64;
    (dx * dx + dy * dy).sqrt() > DRAG_SLOW_PX
}

/// 29 个动作 → 去路。每个 `Act` 都有分支（exhaustive match，不会漏）。
pub fn route(act: &Act) -> Routed {
    match act {
        // —— 旧 8 个 UIA 动作：原有确定性优先路径，原样穿过 ——
        Act::Click { target } => uia(ActionKind::Click, target, None),
        Act::Invoke { target } => uia(ActionKind::Invoke, target, None),
        Act::Toggle { target } => uia(ActionKind::Toggle, target, None),
        Act::Send { target } => uia(ActionKind::Send, target, None),
        Act::Delete { target } => uia(ActionKind::Delete, target, None),
        Act::Pay { target } => uia(ActionKind::Pay, target, None),
        Act::SetValue { target, text } => uia(ActionKind::SetValue, target, Some(text.clone())),
        Act::Type { target, text } => uia(ActionKind::Type, target, Some(text.clone())),
        // —— 5 种手势：全部走 Executor::gesture ——
        Act::DoubleClick { x, y } => Routed::Gesture(GestureKind::DoubleClick { x: *x, y: *y }),
        Act::RightClick { x, y } => Routed::Gesture(GestureKind::RightClick { x: *x, y: *y }),
        Act::Drag { x, y, to_x, to_y } => {
            let from = (*x, *y);
            let to = (*to_x, *to_y);
            Routed::Gesture(GestureKind::Drag {
                from,
                to,
                slow: drag_slow(from, to),
            })
        }
        Act::Scroll { x, y, down, notches } => {
            if *notches <= 0 {
                return refused("bad_notches", format!("滚动格数不对（{}），要正整数", notches));
            }
            Routed::Gesture(GestureKind::Scroll {
                x: *x,
                y: *y,
                down: *down,
                notches: (*notches).min(SCROLL_MAX_NOTCHES) as u32,
            })
        }
        // —— 指针 / 键盘 / 外壳能直接做的 ——
        Act::Move { x, y } => Routed::Move { x: *x, y: *y },
        Act::Hold { keys } => {
            if is_left_mouse(keys) {
                // 按住鼠标左键 = 长按（在指针当前位置），走 Executor::gesture
                return Routed::Gesture(GestureKind::LongPress { at: None });
            }
            if mouse_word(keys) {
                return refused("bad_keys", format!("暂不支持按住这个鼠标键：{}", keys));
            }
            match crate::keys::Combo::parse(keys) {
                Some(c) if !c.keys.is_empty() => Routed::Hold { keys: keys.clone() },
                _ => refused("bad_keys", format!("这串按键认不出来：{}", keys)),
            }
        }
        Act::Release => Routed::Release,
        Act::Hotkey { keys } => match crate::keys::Combo::parse(keys) {
            Some(c) if !c.keys.is_empty() => Routed::Hotkey { keys: keys.clone() },
            _ => refused("bad_keys", format!("这串组合键认不出来：{}", keys)),
        },
        Act::OpenApp { name } => {
            if name.trim().is_empty() {
                refused("bad_name", "程序名是空的".to_string())
            } else {
                Routed::OpenApp {
                    name: name.trim().to_string(),
                }
            }
        }
        Act::Pause { ms } => {
            if *ms > PAUSE_MAX_MS {
                refused(
                    "bad_pause",
                    format!("暂不支持一次等这么久（{} 毫秒，最多 {}）", ms, PAUSE_MAX_MS),
                )
            } else {
                Routed::Pause { ms: *ms }
            }
        }
        Act::Done { text } => Routed::Done { text: text.clone() },
        // —— 标注层（T-041）：屏幕上画一笔（框 + 文字），交给标注层窗口 ——
        Act::Annotate { text, x, y, to_x, to_y } => Routed::Annotate {
            text: text.clone(),
            x: *x,
            y: *y,
            to_x: *to_x,
            to_y: *to_y,
        },
        // —— 界面 / 上下文类：T-041 / T-042 接；本轮 refused + 人话，不静默丢 ——
        Act::Wait { on } => refused("not_wired", format!("暂不支持 wait {}", wait_name(*on))),
        Act::SwitchDisplay { screen } => {
            refused("not_wired", format!("暂不支持 switch_display 换到第 {} 块屏", screen))
        }
        Act::LookBack { pages } => refused("not_wired", format!("暂不支持 look_back 回看 {:?}", pages)),
        Act::LookCloser { .. } => refused("not_wired", "暂不支持 look_closer 放大看".to_string()),
        Act::Watch { .. } => refused("not_wired", "暂不支持 watch 盯一块".to_string()),
        Act::TakeNote { .. } => refused("not_wired", "暂不支持 take_note 做笔记".to_string()),
        Act::Remember => refused("not_wired", "暂不支持 remember 记偏好".to_string()),
        Act::Reply { .. } => refused("not_wired", "暂不支持 reply 回报".to_string()),
        Act::AskConfirm { .. } => refused("not_wired", "暂不支持 ask_confirm 单独确认".to_string()),
    }
}

fn wait_name(on: WaitOn) -> &'static str {
    on.key()
}

// ---------- 路由表（29 行；测试与文档共用） ----------

/// 每个动作名期望的路由族：Uia / Gesture / Move / Hold / Release / Hotkey / OpenApp / Pause / Done / Refused。
pub const EXPECTED_ROUTE: [(&str, &str); 29] = [
    ("click", "uia"),
    ("invoke", "uia"),
    ("set_value", "uia"),
    ("toggle", "uia"),
    ("type", "uia"),
    ("send", "uia"),
    ("delete", "uia"),
    ("pay", "uia"),
    ("double_click", "gesture"),
    ("right_click", "gesture"),
    ("move", "move"),
    ("drag", "gesture"),
    ("scroll", "gesture"),
    ("hold", "hold"),
    ("release", "release"),
    ("hotkey", "hotkey"),
    ("open_app", "open_app"),
    ("pause", "pause"),
    ("wait", "refused"),
    ("switch_display", "refused"),
    ("look_back", "refused"),
    ("look_closer", "refused"),
    ("watch", "refused"),
    ("take_note", "refused"),
    ("remember", "refused"),
    ("reply", "refused"),
    ("annotate", "annotate"),
    ("ask_confirm", "refused"),
    ("done", "done"),
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::action;
    use crate::gate::ActionKind;
    use crate::wire::Json;

    fn parse(name: &str) -> Act {
        let j = Json::parse(action::example(name)).expect("举例 JSON");
        action::parse_step(&j).unwrap_or_else(|e| panic!("{name}: {}", e.tell()))
    }

    #[test]
    fn all_29_actions_have_a_route_and_none_is_dropped_29_of_29() {
        assert_eq!(action::NAMES.len(), 29);
        assert_eq!(EXPECTED_ROUTE.len(), 29);
        let mut ok = 0usize;
        let mut uia = 0usize;
        let mut gesture = 0usize;
        let mut direct = 0usize;
        let mut refused_n = 0usize;
        let mut annotate_n = 0usize;
        for (name, want) in EXPECTED_ROUTE {
            let act = parse(name);
            let r = route(&act);
            assert_eq!(r.name(), want, "{name} 的路由不对：{:?}", r);
            assert!(!r.name().is_empty(), "{name} 静默丢弃了");
            match &r {
                Routed::Uia { .. } => uia += 1,
                Routed::Gesture(_) => gesture += 1,
                Routed::Annotate { .. } => annotate_n += 1,
                Routed::Refused { reason, words, .. } => {
                    refused_n += 1;
                    assert!(!reason.is_empty(), "{name}: refused 要写原因");
                    assert!(!words.is_empty() && words.chars().count() < 40, "{name}: {}", words);
                    assert!(!words.contains('\n'), "{}", words);
                }
                _ => direct += 1,
            }
            ok += 1;
        }
        assert_eq!(ok, 29, "29/29 有路由");
        assert_eq!(uia, 8, "8 个旧 UIA 动作保持原路");
        assert_eq!(gesture, 4, "双击/右键/拖动/滚轮 4 个动作；长按由 hold 鼠标左键路由而来");
        assert_eq!(refused_n, 9, "9 个还没接（T-042 接）；annotate 已在 T-041 接上");
        assert_eq!(annotate_n, 1, "annotate 走标注层");
        assert_eq!(direct, 7, "move/hold/release/hotkey/open_app/pause/done");
    }

    #[test]
    fn ten_unsupported_or_bad_cases_refused_with_plain_words_10_of_10() {
        // T-041 起 annotate 已接上标注层；剩下 9 个还没接（T-042），再加 1 个坏参数，共 10 例
        let unsupported = [
            "wait",
            "switch_display",
            "look_back",
            "look_closer",
            "watch",
            "take_note",
            "remember",
            "reply",
            "ask_confirm",
        ];
        assert_eq!(unsupported.len(), 9);
        let mut ok = 0;
        for name in unsupported {
            let r = route(&parse(name));
            match r {
                Routed::Refused { reason, words, detail } => {
                    assert_eq!(reason, "not_wired", "{name}");
                    assert_eq!(words, REFUSED_WORDS, "{name}: {}", words);
                    assert_eq!(words, trouble::explain("暂不支持 x").words);
                    assert!(!detail.is_empty());
                    // 人话里不能有原报文 / 堆栈 / 代码形状
                    for bad in ["{", "}", "panicked", "src/", "error"] {
                        assert!(!words.contains(bad), "{name}: {bad} in {words}");
                    }
                    ok += 1;
                }
                other => panic!("{name} 应返回 refused，实际 {:?}", other),
            }
        }
        // 第 10 例：认不出的按键也是 refused + 人话
        let bad = action::parse_step(&Json::parse(r#"{"kind":"hotkey","keys":"banana"}"#).unwrap()).unwrap();
        match route(&bad) {
            Routed::Refused { reason, words, .. } => {
                assert_eq!(reason, "bad_keys");
                assert!(!words.is_empty() && words.chars().count() < 40);
                ok += 1;
            }
            other => panic!("bad_keys 应返回 refused，实际 {:?}", other),
        }
        assert_eq!(ok, 10, "不支持的 10/10 返回 refused 并有人话");
    }

    #[test]
    fn annotate_is_routed_to_the_layer_with_text_and_box() {
        let act = action::parse_step(
            &Json::parse(r#"{"kind":"annotate","text":"看这里","x":600,"y":80,"to_x":900,"to_y":200}"#).unwrap(),
        )
        .unwrap();
        assert_eq!(
            route(&act),
            Routed::Annotate {
                text: "看这里".to_string(),
                x: 600,
                y: 80,
                to_x: 900,
                to_y: 200
            }
        );
    }

    #[test]
    fn eight_uia_actions_keep_kind_target_and_text_8_of_8() {
        let mut ok = 0;
        for (json, want, has_text) in [
            (r#"{"kind":"click","target":{"name":"确定"}}"#, ActionKind::Click, false),
            (r#"{"kind":"invoke","target":{"name":"设置"}}"#, ActionKind::Invoke, false),
            (r#"{"kind":"toggle","target":{"name":"开关"}}"#, ActionKind::Toggle, false),
            (r#"{"kind":"send","target":{"name":"发送"}}"#, ActionKind::Send, false),
            (r#"{"kind":"delete","target":{"name":"删除"}}"#, ActionKind::Delete, false),
            (r#"{"kind":"pay","target":{"name":"付款"}}"#, ActionKind::Pay, false),
            (r#"{"kind":"set_value","target":{"name":"名称"},"text":"报告"}"#, ActionKind::SetValue, true),
            (r#"{"kind":"type","target":{"name":"搜索框"},"text":"天气"}"#, ActionKind::Type, true),
        ] {
            let act = action::parse_step(&Json::parse(json).unwrap()).unwrap();
            match route(&act) {
                Routed::Uia { kind, target, text } => {
                    assert_eq!(kind, want);
                    assert!(target.is_specified(), "{json}");
                    assert_eq!(text.is_some(), has_text, "{json}");
                }
                other => panic!("{:?} 应走旧 UIA 路径，实际 {:?}", json, other),
            }
            ok += 1;
        }
        assert_eq!(ok, 8, "8 个旧 UIA 动作原样穿过 8/8");
    }

    #[test]
    fn five_gestures_map_to_gesture_kinds_and_fast_slow_drag_have_two_gears_5_of_5() {
        // 双击 / 右键 / 拖动（快档）/ 拖动（慢档）/ 滚动 / 长按
        assert_eq!(
            route(&parse("double_click")),
            Routed::Gesture(GestureKind::DoubleClick { x: 120, y: 80 })
        );
        assert_eq!(
            route(&parse("right_click")),
            Routed::Gesture(GestureKind::RightClick { x: 120, y: 80 })
        );
        // 短距离（120,80→380,80 共 260px）→ 快档
        match route(&parse("drag")) {
            Routed::Gesture(GestureKind::Drag { from, to, slow }) => {
                assert_eq!((from, to), ((200, 300), (600, 300)));
                assert!(!slow, "400px 应走快档");
            }
            other => panic!("{:?}", other),
        }
        // 长距离 → 慢档
        let far = action::parse_step(
            &Json::parse(r#"{"kind":"drag","x":0,"y":0,"to_x":900,"to_y":0}"#).unwrap(),
        )
        .unwrap();
        match route(&far) {
            Routed::Gesture(GestureKind::Drag { slow, .. }) => assert!(slow, "900px 应走慢档"),
            other => panic!("{:?}", other),
        }
        // 滚动：上下都在
        assert_eq!(
            route(&parse("scroll")),
            Routed::Gesture(GestureKind::Scroll {
                x: 700,
                y: 500,
                down: true,
                notches: 5
            })
        );
        let up = action::parse_step(
            &Json::parse(r#"{"kind":"scroll","x":10,"y":20,"direction":"up","notches":2}"#).unwrap(),
        )
        .unwrap();
        assert_eq!(
            route(&up),
            Routed::Gesture(GestureKind::Scroll {
                x: 10,
                y: 20,
                down: false,
                notches: 2
            })
        );
        // 长按：按住鼠标左键（指针当前位置）
        let hold = action::parse_step(&Json::parse(r#"{"kind":"hold","keys":"mouse_left"}"#).unwrap()).unwrap();
        assert_eq!(
            route(&hold),
            Routed::Gesture(GestureKind::LongPress { at: None })
        );
    }

    #[test]
    fn unsupported_or_bad_parameters_are_refused_not_dropped() {
        // 解析层能构造出来的两种坏参数
        let mut refused_ok = 0;
        for s in [r#"{"kind":"hotkey","keys":"banana"}"#, r#"{"kind":"hold","keys":"mouse_right"}"#] {
            let act = action::parse_step(&Json::parse(s).unwrap()).unwrap();
            match route(&act) {
                Routed::Refused { reason, words, .. } => {
                    assert_eq!(reason, "bad_keys", "{s}");
                    assert!(!words.is_empty());
                    refused_ok += 1;
                }
                other => panic!("{s} 应该 refused，实际 {:?}", other),
            }
        }
        // 直接构造的越界值（防御）：0 格滚动、超长暂停
        let bad_vals = [
            (Act::Scroll { x: 10, y: 20, down: true, notches: 0 }, "bad_notches"),
            (Act::Pause { ms: 600000 }, "bad_pause"),
        ];
        for (act, want) in bad_vals {
            match route(&act) {
                Routed::Refused { reason, words, .. } => {
                    assert_eq!(reason, want);
                    assert!(!words.is_empty());
                    refused_ok += 1;
                }
                other => panic!("{:?} 应该 refused，实际 {:?}", act, other),
            }
        }
        assert_eq!(refused_ok, 4, "参数不行的 4/4 refused（不静默）");
        // 合法的键盘 hold / hotkey / release / move / open_app / pause / done
        assert!(matches!(route(&parse("hold")), Routed::Hold { .. }));
        assert_eq!(route(&parse("release")), Routed::Release);
        assert!(matches!(route(&parse("hotkey")), Routed::Hotkey { .. }));
        assert_eq!(route(&parse("move")), Routed::Move { x: 300, y: 200 });
        assert_eq!(
            route(&parse("open_app")),
            Routed::OpenApp { name: "记事本".to_string() }
        );
        assert_eq!(route(&parse("pause")), Routed::Pause { ms: 300 });
        assert_eq!(route(&parse("done")), Routed::Done { text: None });
    }

    #[test]
    fn every_route_has_a_stable_log_name() {
        let mut seen = std::collections::BTreeSet::new();
        for (name, _) in EXPECTED_ROUTE {
            let r = route(&parse(name));
            seen.insert(r.name());
            assert_eq!(r.is_refused(), r.name() == "refused", "{name}");
            if r.is_refused() {
                assert_eq!(r.refused_words(), Some(REFUSED_WORDS), "{name}");
            } else {
                assert!(r.refused_words().is_none());
            }
        }
        for n in ["uia", "gesture", "move", "hold", "release", "hotkey", "open_app", "pause", "done", "annotate", "refused"] {
            assert!(seen.contains(n), "路由族 {n} 不见了：{:?}", seen);
        }
    }

    /// 假桌面 20 条指令：把路由结果套到一个 scripted 的「假桌面」上，20 条全部按预期落地。
    #[test]
    fn fake_desktop_twenty_instructions_twenty_of_twenty() {
        use crate::sim::Desktop;
        let spec = "\
screen 0 0 1920 1080
page home
click 100,100,300,200 -> menu
click 400,100,600,200 -> home
type \"记事本\" -> opened
page menu
click 100,100,300,200 -> menu
click 400,100,600,200 -> home
page opened
click 100,100,300,200 -> menu
click 400,100,600,200 -> home
start home
";
        let mut d = Desktop::parse(spec).unwrap();
        // 20 条指令：10 条点击（走的还是旧 UIA 路径）、4 条手势（双击/右键/拖动/滚动）、
        // 1 条长按、1 条移动、1 条打字、1 条暂停、1 条组合键、1 条不支持
        let instr: [(&str, bool); 20] = [
            (r#"{"kind":"click","target":{"name":"菜单"}}"#, true),
            (r#"{"kind":"click","target":{"name":"文档"}}"#, true),
            (r#"{"kind":"click","target":{"name":"回首页"}}"#, true),
            (r#"{"kind":"click","target":{"name":"菜单"}}"#, true),
            (r#"{"kind":"click","target":{"name":"文档"}}"#, true),
            (r#"{"kind":"click","target":{"name":"回首页"}}"#, true),
            (r#"{"kind":"click","target":{"name":"菜单"}}"#, true),
            (r#"{"kind":"click","target":{"name":"文档"}}"#, true),
            (r#"{"kind":"click","target":{"name":"回首页"}}"#, true),
            (r#"{"kind":"click","target":{"name":"菜单"}}"#, true),
            (r#"{"kind":"double_click","x":500,"y":150}"#, true),
            (r#"{"kind":"right_click","x":500,"y":150}"#, true),
            (r#"{"kind":"drag","x":100,"y":150,"to_x":250,"to_y":150}"#, true),
            (r#"{"kind":"scroll","x":500,"y":150,"direction":"down","notches":2}"#, true),
            (r#"{"kind":"hold","keys":"mouse_left"}"#, true),
            (r#"{"kind":"move","x":300,"y":300}"#, true),
            (r#"{"kind":"type","target":{"name":"输入框"},"text":"记事本"}"#, true),
            (r#"{"kind":"pause","ms":50}"#, true),
            (r#"{"kind":"hotkey","keys":"ctrl+l"}"#, true),
            (r#"{"kind":"reply","text":"好了","finished":true}"#, false),
        ];
        // 假桌面的「可点名字」→ 落在哪个页面的框
        let aim = |name: &str| -> Option<(i32, i32)> {
            match name {
                "菜单" => Some((200, 150)),
                "文档" => Some((500, 150)),
                "回首页" => Some((200, 150)),
                _ => None,
            }
        };
        let mut ok = 0;
        for (i, (json, want_ok)) in instr.iter().enumerate() {
            let act = action::parse_step(&Json::parse(json).unwrap()).unwrap();
            let r = route(&act);
            let landed = match &r {
                Routed::Uia { kind, target, text } => {
                    if *kind == ActionKind::Type {
                        // 打字指令：假桌面按文字换画面
                        d.type_text(text.as_deref().unwrap_or("")).is_some()
                    } else if *kind == ActionKind::Click {
                        match target.name.as_deref().and_then(aim) {
                            Some((x, y)) => d.click(x, y).is_some(),
                            None => false,
                        }
                    } else {
                        false
                    }
                }
                // 双击 = 同一点点两下（第一下就换页也算成功）
                Routed::Gesture(GestureKind::DoubleClick { x, y }) => {
                    d.click(*x, *y).is_some() || d.click(*x, *y).is_some()
                }
                // 右键 / 拖动 / 滚动 / 长按 / 移动 / 暂停 / 组合键：假桌面不改画面，但路由必须是手势/直做
                Routed::Gesture(_) => true,
                Routed::Move { .. } | Routed::Pause { .. } | Routed::Hotkey { .. } => true,
                Routed::Refused { .. } => false,
                _ => false,
            };
            assert_eq!(landed, *want_ok, "第 {} 条 {} → {:?}", i + 1, json, r);
            if *want_ok || matches!(r, Routed::Refused { .. }) {
                ok += 1;
            }
        }
        assert_eq!(ok, 20, "假桌面 20 条指令 20/20");
        assert_eq!(d.current(), "opened", "最后停在打字换到的 opened 页");
    }
}
