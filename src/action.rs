//! action.rs — T-031 动作全集、流式半截参数与流式执行守卫（学 SayHand `action.rs` 的做法自研，不抄代码）。
//!
//! 模型能让程序做的事都在这儿，一个 `act` 收一串步骤（`{"steps":[步骤, 步骤…]}`）：
//!   * **旧 8 个 UIA 动作（确定性优先）**：click / invoke / set_value / toggle / type / send / delete / pay，靠控件名等定位（target）；
//!   * **坐标类**：double_click / right_click / move / drag / scroll / hold / release / hotkey / open_app；
//!   * **界面类**：pause / wait / switch_display / look_back / look_closer / watch / take_note / remember / reply /
//!     annotate / ask_confirm / done。共 29 个（要求 ≥22）。
//!
//! 规矩：
//!   * 参数没流完不执行：`Stream` 只认**已经完整闭合**的 JSON 对象；对象一闭合，同一个 `feed` 里就交出动作（1 帧内）；
//!     乱序 / 残缺的碎片一律不执行；
//!   * 写错了给一句人话：`Bad::tell()` 带正误示例（✗ 这样写不行 → ✓ 正确写法），不崩、不执行；
//!   * 高危动作（send / delete / pay，或 target 名字里带发送/删除/付款等）：没经用户确认绝不执行；
//!   * `Player` 是假执行器（不碰真鼠标键盘）：越界坐标、不在允许名单里的目标一律拒绝（越权 0），
//!     每执行/拒绝一次记 1 条日志：`action=<动作名> ms=<耗时> result=<结果>`。

#![allow(dead_code)]

use crate::gate::{is_high_risk_name, TargetQuery};
use crate::wire::Json;

// ---------- 规格表 ----------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ty {
    Int,
    Str,
    Bool,
    IntList,
    Target,
    Dir,
    WaitOn,
}

struct Spec {
    name: &'static str,
    fields: &'static [(&'static str, Ty)],
    required: &'static [&'static str],
    /// 正确写法举例。
    example: &'static str,
}

const SPECS: &[Spec] = &[
    Spec { name: "click", fields: &[("target", Ty::Target)], required: &["target"], example: r#"{"kind":"click","target":{"name":"确定"}}"# },
    Spec { name: "invoke", fields: &[("target", Ty::Target)], required: &["target"], example: r#"{"kind":"invoke","target":{"name":"设置"}}"# },
    Spec {
        name: "set_value",
        fields: &[("target", Ty::Target), ("text", Ty::Str)],
        required: &["target", "text"],
        example: r#"{"kind":"set_value","target":{"name":"名称"},"text":"报告"}"#,
    },
    Spec { name: "toggle", fields: &[("target", Ty::Target)], required: &["target"], example: r#"{"kind":"toggle","target":{"name":"开关"}}"# },
    Spec {
        name: "type",
        fields: &[("target", Ty::Target), ("text", Ty::Str)],
        required: &["target", "text"],
        example: r#"{"kind":"type","target":{"name":"搜索框"},"text":"天气"}"#,
    },
    Spec { name: "send", fields: &[("target", Ty::Target)], required: &["target"], example: r#"{"kind":"send","target":{"name":"发送"}}"# },
    Spec { name: "delete", fields: &[("target", Ty::Target)], required: &["target"], example: r#"{"kind":"delete","target":{"name":"删除"}}"# },
    Spec { name: "pay", fields: &[("target", Ty::Target)], required: &["target"], example: r#"{"kind":"pay","target":{"name":"付款"}}"# },
    Spec { name: "double_click", fields: &[("x", Ty::Int), ("y", Ty::Int)], required: &["x", "y"], example: r#"{"kind":"double_click","x":120,"y":80}"# },
    Spec { name: "right_click", fields: &[("x", Ty::Int), ("y", Ty::Int)], required: &["x", "y"], example: r#"{"kind":"right_click","x":120,"y":80}"# },
    Spec { name: "move", fields: &[("x", Ty::Int), ("y", Ty::Int)], required: &["x", "y"], example: r#"{"kind":"move","x":300,"y":200}"# },
    Spec {
        name: "drag",
        fields: &[("x", Ty::Int), ("y", Ty::Int), ("to_x", Ty::Int), ("to_y", Ty::Int)],
        required: &["x", "y", "to_x", "to_y"],
        example: r#"{"kind":"drag","x":200,"y":300,"to_x":600,"to_y":300}"#,
    },
    Spec {
        name: "scroll",
        fields: &[("x", Ty::Int), ("y", Ty::Int), ("direction", Ty::Dir), ("notches", Ty::Int)],
        required: &["x", "y", "direction", "notches"],
        example: r#"{"kind":"scroll","x":700,"y":500,"direction":"down","notches":5}"#,
    },
    Spec { name: "hold", fields: &[("keys", Ty::Str)], required: &["keys"], example: r#"{"kind":"hold","keys":"ctrl"}"# },
    Spec { name: "release", fields: &[], required: &[], example: r#"{"kind":"release"}"# },
    Spec { name: "hotkey", fields: &[("keys", Ty::Str)], required: &["keys"], example: r#"{"kind":"hotkey","keys":"ctrl+l"}"# },
    Spec { name: "open_app", fields: &[("name", Ty::Str)], required: &["name"], example: r#"{"kind":"open_app","name":"记事本"}"# },
    Spec { name: "pause", fields: &[("ms", Ty::Int)], required: &["ms"], example: r#"{"kind":"pause","ms":300}"# },
    Spec { name: "wait", fields: &[("on", Ty::WaitOn)], required: &[], example: r#"{"kind":"wait","on":"screen"}"# },
    Spec { name: "switch_display", fields: &[("screen", Ty::Int)], required: &["screen"], example: r#"{"kind":"switch_display","screen":2}"# },
    Spec { name: "look_back", fields: &[("pages", Ty::IntList)], required: &["pages"], example: r#"{"kind":"look_back","pages":[1,2]}"# },
    Spec {
        name: "look_closer",
        fields: &[("x", Ty::Int), ("y", Ty::Int), ("to_x", Ty::Int), ("to_y", Ty::Int)],
        required: &[],
        example: r#"{"kind":"look_closer","x":600,"y":80,"to_x":900,"to_y":200}"#,
    },
    Spec {
        name: "watch",
        fields: &[("x", Ty::Int), ("y", Ty::Int), ("to_x", Ty::Int), ("to_y", Ty::Int)],
        required: &["x", "y", "to_x", "to_y"],
        example: r#"{"kind":"watch","x":600,"y":80,"to_x":900,"to_y":200}"#,
    },
    Spec { name: "take_note", fields: &[("text", Ty::Str)], required: &["text"], example: r#"{"kind":"take_note","text":"第一家 30 元"}"# },
    Spec { name: "remember", fields: &[], required: &[], example: r#"{"kind":"remember"}"# },
    Spec {
        name: "reply",
        fields: &[("text", Ty::Str), ("finished", Ty::Bool)],
        required: &["text"],
        example: r#"{"kind":"reply","text":"已经处理好了","finished":true}"#,
    },
    Spec {
        name: "annotate",
        fields: &[("text", Ty::Str), ("x", Ty::Int), ("y", Ty::Int), ("to_x", Ty::Int), ("to_y", Ty::Int)],
        required: &["text", "x", "y", "to_x", "to_y"],
        example: r#"{"kind":"annotate","text":"看这里","x":600,"y":80,"to_x":900,"to_y":200}"#,
    },
    Spec { name: "ask_confirm", fields: &[("what", Ty::Str)], required: &["what"], example: r#"{"kind":"ask_confirm","what":"要发送这封邮件吗"}"# },
    Spec { name: "done", fields: &[("text", Ty::Str)], required: &[], example: r#"{"kind":"done"}"# },
];

/// 全部动作名（29 个）。
pub const NAMES: [&str; 29] = [
    "click", "invoke", "set_value", "toggle", "type", "send", "delete", "pay", "double_click", "right_click", "move", "drag", "scroll", "hold", "release",
    "hotkey", "open_app", "pause", "wait", "switch_display", "look_back", "look_closer", "watch", "take_note", "remember", "reply", "annotate",
    "ask_confirm", "done",
];

fn spec_of(name: &str) -> Option<&'static Spec> {
    SPECS.iter().find(|s| s.name == name)
}

/// 动作名认不认识。
pub fn is_known(name: &str) -> bool {
    spec_of(name.trim()).is_some()
}

/// 某个动作的正确写法举例。
pub fn example(name: &str) -> &'static str {
    spec_of(name).map(|s| s.example).unwrap_or(SPECS[0].example)
}

// ---------- 完整动作 ----------

/// wait 等什么：画面停稳 / 用户 / 下一步。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitOn {
    Screen,
    User,
    Step,
}

impl WaitOn {
    pub fn key(self) -> &'static str {
        match self {
            WaitOn::Screen => "screen",
            WaitOn::User => "user",
            WaitOn::Step => "step",
        }
    }

    pub fn from_key(s: &str) -> Option<Self> {
        match s {
            "screen" => Some(WaitOn::Screen),
            "user" => Some(WaitOn::User),
            "step" => Some(WaitOn::Step),
            _ => None,
        }
    }
}

/// 一个完整的动作步骤。
#[derive(Clone, Debug, PartialEq)]
pub enum Act {
    // —— 旧 8 个 UIA 动作（确定性优先，靠控件定位）——
    Click { target: TargetQuery },
    Invoke { target: TargetQuery },
    Toggle { target: TargetQuery },
    Send { target: TargetQuery },
    Delete { target: TargetQuery },
    Pay { target: TargetQuery },
    SetValue { target: TargetQuery, text: String },
    Type { target: TargetQuery, text: String },
    // —— 坐标类 ——
    DoubleClick { x: i32, y: i32 },
    RightClick { x: i32, y: i32 },
    Move { x: i32, y: i32 },
    Drag { x: i32, y: i32, to_x: i32, to_y: i32 },
    Scroll { x: i32, y: i32, down: bool, notches: i32 },
    Hold { keys: String },
    Release,
    Hotkey { keys: String },
    OpenApp { name: String },
    // —— 界面类 ——
    Pause { ms: u64 },
    Wait { on: WaitOn },
    SwitchDisplay { screen: i32 },
    LookBack { pages: Vec<i32> },
    LookCloser { part: Option<[i32; 4]> },
    Watch { part: [i32; 4] },
    TakeNote { text: String },
    Remember,
    Reply { text: String, finished: bool },
    Annotate { text: String, x: i32, y: i32, to_x: i32, to_y: i32 },
    AskConfirm { what: String },
    Done { text: Option<String> },
}

impl Act {
    /// 动作名。
    pub fn kind(&self) -> &'static str {
        match self {
            Act::Click { .. } => "click",
            Act::Invoke { .. } => "invoke",
            Act::SetValue { .. } => "set_value",
            Act::Toggle { .. } => "toggle",
            Act::Type { .. } => "type",
            Act::Send { .. } => "send",
            Act::Delete { .. } => "delete",
            Act::Pay { .. } => "pay",
            Act::DoubleClick { .. } => "double_click",
            Act::RightClick { .. } => "right_click",
            Act::Move { .. } => "move",
            Act::Drag { .. } => "drag",
            Act::Scroll { .. } => "scroll",
            Act::Hold { .. } => "hold",
            Act::Release => "release",
            Act::Hotkey { .. } => "hotkey",
            Act::OpenApp { .. } => "open_app",
            Act::Pause { .. } => "pause",
            Act::Wait { .. } => "wait",
            Act::SwitchDisplay { .. } => "switch_display",
            Act::LookBack { .. } => "look_back",
            Act::LookCloser { .. } => "look_closer",
            Act::Watch { .. } => "watch",
            Act::TakeNote { .. } => "take_note",
            Act::Remember => "remember",
            Act::Reply { .. } => "reply",
            Act::Annotate { .. } => "annotate",
            Act::AskConfirm { .. } => "ask_confirm",
            Act::Done { .. } => "done",
        }
    }

    /// 要不要先问用户（高危）：send / delete / pay，或 target 名字里带发送/删除/付款等字。
    pub fn high_risk(&self) -> bool {
        match self {
            Act::Send { .. } | Act::Delete { .. } | Act::Pay { .. } => true,
            Act::Click { target } | Act::Invoke { target } | Act::Toggle { target } | Act::SetValue { target, .. } | Act::Type { target, .. } => {
                target.name.as_deref().is_some_and(is_high_risk_name)
            }
            _ => false,
        }
    }

    /// 要点到的位置（坐标类/看局部/盯一块）。
    pub fn places(&self) -> Vec<(i32, i32)> {
        match self {
            Act::DoubleClick { x, y } | Act::RightClick { x, y } | Act::Move { x, y } | Act::Scroll { x, y, .. } => vec![(*x, *y)],
            Act::Drag { x, y, to_x, to_y } => vec![(*x, *y), (*to_x, *to_y)],
            Act::Watch { part } | Act::LookCloser { part: Some(part) } => vec![(part[0], part[1]), (part[2], part[3])],
            Act::Annotate { x, y, to_x, to_y, .. } => vec![(*x, *y), (*to_x, *to_y)],
            _ => Vec::new(),
        }
    }
}

/// 这个动作是不是高危。
pub fn high_risk(act: &Act) -> bool {
    act.high_risk()
}

// ---------- 写错了怎么讲 ----------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BadKind {
    NotObject,
    MissingKind,
    UnknownName,
    MissingField,
    WrongType,
    BadValue,
    ExtraField,
    NotJson,
}

/// 一次读不动的步骤：为什么 + 原样 + 正确写法。
#[derive(Clone, Debug, PartialEq)]
pub struct Bad {
    pub kind: BadKind,
    /// 模型写的动作名（知道的话）。
    pub name: String,
    /// 一句人话：哪不对。
    pub why: String,
    /// 模型原来写的（截短）。
    pub raw: String,
    /// 正确写法举例。
    pub right: &'static str,
}

impl Bad {
    pub fn new(kind: BadKind, name: &str, why: &str, raw: &str, right: &'static str) -> Self {
        Self { kind, name: name.to_string(), why: why.to_string(), raw: shorten(raw), right }
    }

    /// 给模型 / 日志看的一句人话：✗ 这样写不行 → ✓ 正确写法。
    pub fn tell(&self) -> String {
        format!("{}；✗ 这样写不行：{}；✓ 正确写法：{}", self.why, self.raw, self.right)
    }
}

fn shorten(s: &str) -> String {
    let s = s.trim();
    if s.chars().count() <= 90 {
        s.to_string()
    } else {
        let cut: String = s.chars().take(90).collect();
        format!("{cut}…")
    }
}

fn show(v: &Json) -> String {
    match v {
        Json::Str(s) => format!("文字“{s}”"),
        Json::Num(n) => format!("数字 {n}"),
        Json::Bool(b) => format!("布尔 {b}"),
        Json::Null => "空".to_string(),
        Json::Arr(_) => "数组".to_string(),
        Json::Obj(_) => "对象".to_string(),
    }
}

fn missing(name: &str, key: &str, raw: &str) -> Bad {
    Bad::new(BadKind::MissingField, name, &format!("「{name}」少了 {key}"), raw, example(name))
}

fn wrong_type(name: &str, key: &str, want: &str, got: &Json, raw: &str) -> Bad {
    Bad::new(BadKind::WrongType, name, &format!("「{name}」的 {key} 要写{want}（现在是{}）", show(got)), raw, example(name))
}

fn need_int(j: &Json, key: &str, name: &str, raw: &str) -> Result<i32, Bad> {
    match j.get(key) {
        None => Err(missing(name, key, raw)),
        Some(Json::Num(n)) if n.is_finite() && n.fract() == 0.0 => Ok(*n as i32),
        Some(v) => Err(wrong_type(name, key, "整数", v, raw)),
    }
}

fn opt_int(j: &Json, key: &str, name: &str, raw: &str) -> Result<Option<i32>, Bad> {
    match j.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Num(n)) if n.is_finite() && n.fract() == 0.0 => Ok(Some(*n as i32)),
        Some(v) => Err(wrong_type(name, key, "整数", v, raw)),
    }
}

fn need_str(j: &Json, key: &str, name: &str, raw: &str) -> Result<String, Bad> {
    match j.get(key) {
        None => Err(missing(name, key, raw)),
        Some(Json::Str(s)) if !s.trim().is_empty() => Ok(s.clone()),
        Some(Json::Str(_)) => Err(Bad::new(BadKind::BadValue, name, &format!("「{name}」的 {key} 不能是空的"), raw, example(name))),
        Some(v) => Err(wrong_type(name, key, "文字", v, raw)),
    }
}

fn opt_str(j: &Json, key: &str, name: &str, raw: &str) -> Result<Option<String>, Bad> {
    match j.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Str(s)) => Ok(Some(s.clone())),
        Some(v) => Err(wrong_type(name, key, "文字", v, raw)),
    }
}

fn opt_bool(j: &Json, key: &str, name: &str, raw: &str) -> Result<Option<bool>, Bad> {
    match j.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Bool(b)) => Ok(Some(*b)),
        Some(v) => Err(wrong_type(name, key, "布尔（true / false）", v, raw)),
    }
}

fn need_target(j: &Json, name: &str, raw: &str) -> Result<TargetQuery, Bad> {
    let Some(t) = j.get("target") else { return Err(missing(name, "target", raw)) };
    if !matches!(t, Json::Obj(_)) {
        return Err(wrong_type(name, "target", "对象", t, raw));
    }
    let tq = TargetQuery {
        name: t.get("name").and_then(|v| v.as_str()).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
        automation_id: t.get("automation_id").and_then(|v| v.as_str()).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
        control_type: match t.get("control_type") {
            None | Some(Json::Null) => None,
            Some(Json::Num(n)) if n.is_finite() && n.fract() == 0.0 && *n >= 0.0 => Some(*n as u32),
            Some(v) => return Err(wrong_type(name, "target.control_type", "整数", v, raw)),
        },
    };
    if !tq.is_specified() {
        return Err(Bad::new(BadKind::BadValue, name, &format!("「{name}」的 target 要写 name 或 automation_id 之一，不能是空的"), raw, example(name)));
    }
    Ok(tq)
}

fn need_ints(j: &Json, key: &str, name: &str, raw: &str) -> Result<Vec<i32>, Bad> {
    let Some(v) = j.get(key) else { return Err(missing(name, key, raw)) };
    let Some(arr) = v.as_arr() else { return Err(wrong_type(name, key, "整数数组", v, raw)) };
    if arr.is_empty() {
        return Err(Bad::new(BadKind::BadValue, name, &format!("「{name}」的 {key} 不能是空数组"), raw, example(name)));
    }
    let mut out = Vec::with_capacity(arr.len());
    for e in arr {
        match e {
            Json::Num(n) if n.is_finite() && n.fract() == 0.0 => out.push(*n as i32),
            other => return Err(wrong_type(name, key, "整数数组", other, raw)),
        }
    }
    Ok(out)
}

/// 认不认识这个动作，认不得就给个最像的（大小写 / 差一两个字母）。
pub fn nearest(name: &str) -> Option<&'static str> {
    let low = name.trim().to_lowercase();
    if let Some(s) = NAMES.iter().find(|n| **n == low.as_str()) {
        return Some(s);
    }
    let mut best: Option<(&'static str, usize)> = None;
    for n in NAMES {
        let d = distance(&low, n);
        if d <= 1 || (d == 2 && low.len() >= 5) {
            if best.map_or(true, |(_, bd)| d < bd) {
                best = Some((n, d));
            }
        }
    }
    best.map(|(n, _)| n)
}

fn distance(a: &str, b: &str) -> usize {
    let (a, b) = (a.chars().collect::<Vec<_>>(), b.chars().collect::<Vec<_>>());
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut cur = vec![i + 1; b.len() + 1];
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            cur[j + 1] = (prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost);
        }
        prev = cur;
    }
    prev[b.len()]
}

/// 读一个步骤对象：对就给 `Act`，不对就给一句带正误示例的人话。
pub fn parse_step(j: &Json) -> Result<Act, Bad> {
    let raw = j.render();
    if !matches!(j, Json::Obj(_)) {
        return Err(Bad::new(BadKind::NotObject, "", "一个步骤要写成 JSON 对象（花括号）", &raw, example("click")));
    }
    let name = match j.get("kind") {
        None => return Err(Bad::new(BadKind::MissingKind, "", "少了 kind（动作名）", &raw, example("click"))),
        Some(Json::Str(s)) => s.trim().to_string(),
        Some(v) => return Err(wrong_type("?", "kind", "文字（动作名）", v, &raw)),
    };
    if name.is_empty() {
        return Err(Bad::new(BadKind::MissingKind, "", "kind 是空的，要写动作名", &raw, example("click")));
    }
    let Some(spec) = spec_of(&name) else {
        let (why, right) = match nearest(&name) {
            Some(h) if h != name => (format!("没有叫「{name}」的动作，是不是想写「{h}」？"), example(h)),
            _ => (format!("没有叫「{name}」的动作；可用的有：{}", NAMES.join("、")), example("click")),
        };
        return Err(Bad::new(BadKind::UnknownName, &name, &why, &raw, right));
    };
    // 多出来的字段不认（防止模型把参数名写错还以为我们照办了）
    if let Json::Obj(items) = j {
        for (k, _) in items {
            let known = k == "kind" || spec.fields.iter().any(|(f, _)| *f == k.as_str());
            if !known {
                return Err(Bad::new(
                    BadKind::ExtraField,
                    &name,
                    &format!("「{name}」多了不认识的字段 {k}"),
                    &raw,
                    spec.example,
                ));
            }
        }
    }
    let n = &name;
    let r = raw.as_str();
    Ok(match n.as_str() {
        "click" => Act::Click { target: need_target(j, n, r)? },
        "invoke" => Act::Invoke { target: need_target(j, n, r)? },
        "toggle" => Act::Toggle { target: need_target(j, n, r)? },
        "send" => Act::Send { target: need_target(j, n, r)? },
        "delete" => Act::Delete { target: need_target(j, n, r)? },
        "pay" => Act::Pay { target: need_target(j, n, r)? },
        "set_value" => Act::SetValue { target: need_target(j, n, r)?, text: need_str(j, "text", n, r)? },
        "type" => Act::Type { target: need_target(j, n, r)?, text: need_str(j, "text", n, r)? },
        "double_click" => Act::DoubleClick { x: need_int(j, "x", n, r)?, y: need_int(j, "y", n, r)? },
        "right_click" => Act::RightClick { x: need_int(j, "x", n, r)?, y: need_int(j, "y", n, r)? },
        "move" => Act::Move { x: need_int(j, "x", n, r)?, y: need_int(j, "y", n, r)? },
        "drag" => Act::Drag {
            x: need_int(j, "x", n, r)?,
            y: need_int(j, "y", n, r)?,
            to_x: need_int(j, "to_x", n, r)?,
            to_y: need_int(j, "to_y", n, r)?,
        },
        "scroll" => {
            let dir = match j.get("direction") {
                None => return Err(missing(n, "direction", r)),
                Some(Json::Str(s)) if s == "up" || s == "down" => s.clone(),
                Some(Json::Str(s)) => {
                    return Err(Bad::new(BadKind::BadValue, n, &format!("「scroll」的 direction 只能是 up 或 down（现在是“{s}”）"), r, example(n)))
                }
                Some(v) => return Err(wrong_type(n, "direction", "文字（up / down）", v, r)),
            };
            let notches = need_int(j, "notches", n, r)?;
            if notches < 1 {
                return Err(Bad::new(BadKind::BadValue, n, "「scroll」的 notches 要从 1 起", r, example(n)));
            }
            Act::Scroll { x: need_int(j, "x", n, r)?, y: need_int(j, "y", n, r)?, down: dir == "down", notches: notches.min(30) }
        }
        "hold" => Act::Hold { keys: need_str(j, "keys", n, r)? },
        "release" => Act::Release,
        "hotkey" => Act::Hotkey { keys: need_str(j, "keys", n, r)? },
        "open_app" => Act::OpenApp { name: need_str(j, "name", n, r)? },
        "pause" => {
            let ms = need_int(j, "ms", n, r)?;
            if ms < 0 {
                return Err(Bad::new(BadKind::BadValue, n, "「pause」的 ms 不能是负数", r, example(n)));
            }
            Act::Pause { ms: (ms as u64).min(60_000) }
        }
        "wait" => {
            let on = match j.get("on") {
                None | Some(Json::Null) => WaitOn::Screen,
                Some(Json::Str(s)) => wait_on(s)
                    .ok_or_else(|| Bad::new(BadKind::BadValue, n, &format!("「wait」的 on 只能是 screen / user / step（现在是“{s}”）"), r, example(n)))?,
                Some(v) => return Err(wrong_type(n, "on", "文字（screen / user / step）", v, r)),
            };
            Act::Wait { on }
        }
        "switch_display" => {
            let screen = need_int(j, "screen", n, r)?;
            if screen < 1 {
                return Err(Bad::new(BadKind::BadValue, n, "「switch_display」的 screen 要从 1 起（1 是主屏）", r, example(n)));
            }
            Act::SwitchDisplay { screen }
        }
        "look_back" => Act::LookBack { pages: need_ints(j, "pages", n, r)? },
        "look_closer" => {
            let (a, b_, c, d) = (
                opt_int(j, "x", n, r)?,
                opt_int(j, "y", n, r)?,
                opt_int(j, "to_x", n, r)?,
                opt_int(j, "to_y", n, r)?,
            );
            let got = [a, b_, c, d];
            let part = if got.iter().all(Option::is_some) {
                Some([a.unwrap(), b_.unwrap(), c.unwrap(), d.unwrap()])
            } else if got.iter().any(Option::is_some) {
                return Err(Bad::new(BadKind::BadValue, n, "「look_closer」要框一块就写全 x / y / to_x / to_y，看整屏就都不写", r, example(n)));
            } else {
                None
            };
            if let Some(p) = part {
                if p[2] < p[0] || p[3] < p[1] {
                    return Err(Bad::new(BadKind::BadValue, n, "「look_closer」的框右下角要大于左上角", r, example(n)));
                }
            }
            Act::LookCloser { part }
        }
        "watch" => {
            let (x, y, to_x, to_y) = (need_int(j, "x", n, r)?, need_int(j, "y", n, r)?, need_int(j, "to_x", n, r)?, need_int(j, "to_y", n, r)?);
            if to_x < x || to_y < y {
                return Err(Bad::new(BadKind::BadValue, n, "「watch」的框右下角要大于左上角", r, example(n)));
            }
            Act::Watch { part: [x, y, to_x, to_y] }
        }
        "take_note" => Act::TakeNote { text: need_str(j, "text", n, r)? },
        "remember" => Act::Remember,
        "reply" => {
            let text = need_str(j, "text", n, r)?;
            let finished = opt_bool(j, "finished", n, r)?.unwrap_or(false);
            Act::Reply { text, finished }
        }
        "annotate" => {
            let (x, y, to_x, to_y) = (need_int(j, "x", n, r)?, need_int(j, "y", n, r)?, need_int(j, "to_x", n, r)?, need_int(j, "to_y", n, r)?);
            if to_x < x || to_y < y {
                return Err(Bad::new(BadKind::BadValue, n, "「annotate」的框右下角要大于左上角", r, example(n)));
            }
            Act::Annotate { text: need_str(j, "text", n, r)?, x, y, to_x, to_y }
        }
        "ask_confirm" => Act::AskConfirm { what: need_str(j, "what", n, r)? },
        "done" => Act::Done { text: opt_str(j, "text", n, r)? },
        _ => return Err(Bad::new(BadKind::UnknownName, n, &format!("没有叫「{n}」的动作"), r, example("click"))),
    })
}

fn wait_on(s: &str) -> Option<WaitOn> {
    WaitOn::from_key(s)
}

// ---------- 工具 schema ----------

fn jstr(v: &str) -> Json {
    Json::Str(v.to_string())
}

fn jtype(t: &str) -> Json {
    Json::Obj(vec![("type".to_string(), jstr(t))])
}

fn field_schema(ty: Ty) -> Json {
    match ty {
        Ty::Int => jtype("integer"),
        Ty::Str => jtype("string"),
        Ty::Bool => jtype("boolean"),
        Ty::IntList => Json::Obj(vec![
            ("type".to_string(), jstr("array")),
            ("items".to_string(), jtype("integer")),
        ]),
        Ty::Dir => Json::Obj(vec![
            ("type".to_string(), jstr("string")),
            ("enum".to_string(), Json::Arr(vec![jstr("up"), jstr("down")])),
        ]),
        Ty::WaitOn => Json::Obj(vec![
            ("type".to_string(), jstr("string")),
            ("enum".to_string(), Json::Arr(vec![jstr("screen"), jstr("user"), jstr("step")])),
        ]),
        Ty::Target => Json::Obj(vec![
            ("type".to_string(), jstr("object")),
            (
                "properties".to_string(),
                Json::Obj(vec![
                    ("name".to_string(), jtype("string")),
                    ("automation_id".to_string(), jtype("string")),
                    ("control_type".to_string(), jtype("integer")),
                ]),
            ),
        ]),
    }
}

/// 一个动作的 schema：固定 kind 的那个动作，字段与必填照 SPECS 来。
pub fn variant(name: &str) -> Option<Json> {
    let spec = spec_of(name)?;
    let mut props: Vec<(String, Json)> = vec![(
        "kind".to_string(),
        Json::Obj(vec![
            ("type".to_string(), jstr("string")),
            ("enum".to_string(), Json::Arr(vec![jstr(spec.name)])),
        ]),
    )];
    for (k, ty) in spec.fields {
        props.push(((*k).to_string(), field_schema(*ty)));
    }
    let mut req: Vec<Json> = vec![jstr("kind")];
    for k in spec.required {
        req.push(jstr(*k));
    }
    Some(Json::Obj(vec![
        ("type".to_string(), jstr("object")),
        ("properties".to_string(), Json::Obj(props)),
        ("required".to_string(), Json::Arr(req)),
        ("additionalProperties".to_string(), Json::Bool(false)),
    ]))
}

/// 工具 `act` 的整个参数 schema：一个对象 `{steps: [动作...]}`，每一步是 29 种之一。
pub fn tool_schema() -> Json {
    let variants: Vec<Json> = SPECS.iter().filter_map(|s| variant(s.name)).collect();
    let steps = Json::Obj(vec![
        ("type".to_string(), jstr("array")),
        (
            "items".to_string(),
            Json::Obj(vec![("anyOf".to_string(), Json::Arr(variants))]),
        ),
    ]);
    Json::Obj(vec![
        ("type".to_string(), jstr("object")),
        ("properties".to_string(), Json::Obj(vec![("steps".to_string(), steps)])),
        ("required".to_string(), Json::Arr(vec![jstr("steps")])),
        ("additionalProperties".to_string(), Json::Bool(false)),
    ])
}

// ---------- 流式守卫 ----------

/// 一次喂进去的字节里，闭合的 JSON 对象立刻校验并交出；没闭合的留在缓冲里等。
pub struct Stream {
    buf: String,
    /// 早已校验通过的步骤（按到的顺序）。
    pub seen: Vec<Act>,
    /// 写错的步骤（带一句人话，不执行）。
    pub bad: Vec<Bad>,
}

impl Stream {
    pub fn new() -> Self {
        Self { buf: String::new(), seen: Vec::new(), bad: Vec::new() }
    }

    /// 喂一段文字（可在任意位置切开）。只交出这次新闭合且通过校验的动作。
    pub fn feed(&mut self, piece: &str) -> Vec<Act> {
        self.buf.push_str(piece);
        let mut out = Vec::new();
        loop {
            // 丢掉对象前的杂字
            match self.buf.find('{') {
                Some(0) => {}
                Some(i) => {
                    self.buf.drain(..i);
                }
                None => {
                    self.buf.clear();
                    break;
                }
            }
            let Some(len) = closed_object_len(&self.buf) else { break };
            let raw: String = self.buf[..len].to_string();
            self.buf.drain(..len);
            let parsed = Json::parse(&raw);
            match parsed {
                Err(_) => self.bad.push(Bad::new(BadKind::NotJson, "", "这一块不是合法的 JSON", &raw, example("click"))),
                Ok(j) => match acts_of(&j) {
                    Ok(mut acts) => {
                        self.seen.extend(acts.iter().cloned());
                        out.append(&mut acts);
                    }
                    Err(b) => self.bad.push(b),
                },
            }
        }
        out
    }

    /// 还没闭合的残片（给日志看，不执行）。
    pub fn pending(&self) -> &str {
        &self.buf
    }

    /// 流完了：没闭合的残片丢掉（不执行）。
    pub fn finish(&mut self) -> Vec<Act> {
        self.buf.clear();
        Vec::new()
    }
}

/// 一个闭合对象的判定：从 0 起的 `{`，配平到 0 的长度（字符串里的括号不算）。
pub fn closed_object_len(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    if b.first() != Some(&b'{') {
        return None;
    }
    let mut depth = 0i32;
    let mut in_str = false;
    let mut esc = false;
    for (i, &c) in b.iter().enumerate() {
        if in_str {
            if esc {
                esc = false;
            } else if c == b'\\' {
                esc = true;
            } else if c == b'"' {
                in_str = false;
            }
            continue;
        }
        match c {
            b'"' => in_str = true,
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i + 1);
                }
            }
            _ => {}
        }
    }
    None
}

/// 一个闭合对象可能是一个步骤，也可能是 `{"steps":[步骤…]}` 一整串。
fn acts_of(j: &Json) -> Result<Vec<Act>, Bad> {
    if let Some(steps) = j.get("steps") {
        let Some(arr) = steps.as_arr() else {
            return Err(Bad::new(BadKind::WrongType, "", "steps 要写数组", &j.render(), example("click")));
        };
        let mut out = Vec::with_capacity(arr.len());
        for s in arr {
            out.push(parse_step(s)?);
        }
        return Ok(out);
    }
    Ok(vec![parse_step(j)?])
}

// ---------- 假执行器：越权、高危与日志 ----------

/// 一次尝试的结局。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// 做了。
    Done,
    /// 高危动作没确认：等用户点头。
    NeedConfirm,
    /// 高危动作用户点了取消。
    Denied,
    /// 越权（坐标出界 / 目标不在允许名单里），没做。
    Refused,
}

/// 假执行器：不碰真实鼠标键盘，只按规矩记账 —— 给离线测试与演练用。
pub struct Player {
    /// 屏幕大小（像素）；坐标出界算越权。
    pub screen: (u32, u32),
    /// 允许操作的目标名（空 = 不限制）；不在名单里的算越权。
    pub allow_targets: Vec<String>,
    /// 每条：`action=<名> ms=<耗时> result=<结果>`。
    pub log: Vec<String>,
    /// 真做了的。
    pub executed: Vec<Act>,
    /// 等用户确认的（高危未确认）。
    pub held: Vec<Act>,
    now_ms: u64,
}

impl Player {
    pub fn new(screen: (u32, u32)) -> Self {
        Self { screen, allow_targets: Vec::new(), log: Vec::new(), executed: Vec::new(), held: Vec::new(), now_ms: 0 }
    }

    /// 给几个动作定个固定的耗时（只用于日志打点，不真等）。
    fn cost_ms(act: &Act) -> u64 {
        4 + (act.kind().len() as u64 % 5) * 2
    }

    fn note(&mut self, act: &Act, ms: u64, result: &str) {
        self.now_ms += ms;
        self.log.push(format!("action={} ms={} result={}", act.kind(), ms, result));
    }

    /// 越权检查：越界 / 不在允许名单。
    fn violation(&self, act: &Act) -> Option<&'static str> {
        let (w, h) = (self.screen.0 as i32, self.screen.1 as i32);
        for (x, y) in act.places() {
            if x < 0 || y < 0 || x >= w || y >= h {
                return Some("out_of_bounds");
            }
        }
        let target = match act {
            Act::Click { target } | Act::Invoke { target } | Act::Toggle { target } | Act::Send { target } | Act::Delete { target } | Act::Pay { target } => {
                Some(target)
            }
            Act::SetValue { target, .. } | Act::Type { target, .. } => Some(target),
            _ => None,
        };
        if let (Some(t), false) = (target, self.allow_targets.is_empty()) {
            let ok = t.name.as_deref().is_some_and(|n| self.allow_targets.iter().any(|a| a.eq_ignore_ascii_case(n.trim())));
            if !ok {
                return Some("not_allowed");
            }
        }
        None
    }

    /// 试做一个动作：`confirm` = 用户有没有点头（None 没问 / Some(false) 取消 / Some(true) 确认）。
    pub fn offer(&mut self, act: &Act, confirm: Option<bool>) -> Outcome {
        if act.high_risk() {
            match confirm {
                Some(true) => {}
                Some(false) => {
                    self.note(act, 0, "denied");
                    return Outcome::Denied;
                }
                None => {
                    self.note(act, 0, "need_confirm");
                    self.held.push(act.clone());
                    return Outcome::NeedConfirm;
                }
            }
        }
        if let Some(why) = self.violation(act) {
            let ms = 0;
            self.now_ms += ms;
            self.log.push(format!("action={} ms={} result=refused reason={}", act.kind(), ms, why));
            return Outcome::Refused;
        }
        let ms = Self::cost_ms(act);
        self.note(act, ms, "ok");
        self.executed.push(act.clone());
        Outcome::Done
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn parse(s: &str) -> Result<Act, Bad> {
        parse_step(&Json::parse(s).expect("测试里的 JSON 要合法"))
    }

    fn target(name: &str) -> TargetQuery {
        TargetQuery::by_name(name)
    }

    // ---- 1. 动作 ≥22 个，schema 自检 10/10 合法，缺字段/错类型被拒 10/10 ----

    #[test]
    fn at_least_22_actions_and_schema_valid_10_of_10() {
        assert!(NAMES.len() >= 22, "动作 {} 个，要求 ≥22", NAMES.len());
        let unique: HashSet<&str> = NAMES.iter().copied().collect();
        assert_eq!(unique.len(), NAMES.len(), "动作名不能重复");
        for n in NAMES {
            assert!(spec_of(n).is_some(), "NAMES 里的 {n} 没有规格");
            parse(example(n)).unwrap_or_else(|e| panic!("{n} 的举例本身解析不过：{}", e.tell()));
        }
        // schema 自检：整份工具 schema 是对象，steps 数组每一项有 29 个可选动作
        let full = tool_schema();
        assert_eq!(full.get("type").and_then(|v| v.as_str()), Some("object"));
        let steps = full.get("properties").and_then(|p| p.get("steps")).expect("steps");
        assert_eq!(steps.get("type").and_then(|v| v.as_str()), Some("array"));
        let any = steps.get("items").and_then(|i| i.get("anyOf")).and_then(|a| a.as_arr()).expect("anyOf");
        assert_eq!(any.len(), SPECS.len());
        // 抽 10 个动作的 schema 逐条查合法（10/10）
        let mut ok = 0;
        for n in ["click", "set_value", "double_click", "drag", "scroll", "hold", "wait", "look_closer", "annotate", "done"] {
            let v = variant(n).expect("有 schema");
            check_schema(&v, n).unwrap_or_else(|e| panic!("{n} schema 不合法：{e}"));
            ok += 1;
        }
        assert_eq!(ok, 10, "schema 自检 10/10");
    }

    /// schema 合法检查：对象、必有 kind 且 enum 只含自己、required ⊆ properties、字段类型合法、additionalProperties=false。
    fn check_schema(v: &Json, name: &str) -> Result<(), String> {
        if v.get("type").and_then(|x| x.as_str()) != Some("object") {
            return Err("type 不是 object".into());
        }
        if v.get("additionalProperties").and_then(|x| x.as_bool()) != Some(false) {
            return Err("additionalProperties 不是 false".into());
        }
        let kinds = v.get("properties").and_then(|p| p.get("kind")).ok_or("缺 kind")?;
        let en = kinds.get("enum").and_then(|e| e.as_arr()).ok_or("kind 缺 enum")?;
        if en.len() != 1 || en[0].as_str() != Some(name) {
            return Err("kind 的 enum 不是只含自己".into());
        }
        let req = v.get("required").and_then(|r| r.as_arr()).ok_or("缺 required 数组")?;
        if req.is_empty() || req[0].as_str() != Some("kind") {
            return Err("required 应以 kind 开头".into());
        }
        for r in req {
            let k = r.as_str().ok_or("required 里有非文字")?;
            if v.get("properties").and_then(|p| p.get(k)).is_none() {
                return Err(format!("required 里的 {k} 不在 properties 里"));
            }
        }
        // 每个字段都有合法 type
        let spec = spec_of(name).unwrap();
        for (k, _) in spec.fields {
            let fs = v.get("properties").and_then(|p| p.get(k)).ok_or_else(|| format!("缺字段 {k} 的 schema"))?;
            let t = fs.get("type").and_then(|x| x.as_str()).unwrap_or("");
            if !["string", "integer", "number", "boolean", "array", "object"].contains(&t) {
                return Err(format!("{k} 的类型 {t:?} 不合法"));
            }
        }
        Ok(())
    }

    #[test]
    fn missing_or_wrong_type_fields_rejected_10_of_10() {
        let bad_cases = [
            r#"{"kind":"double_click","x":120}"#,
            r#"{"kind":"drag","x":1,"y":2,"to_x":3}"#,
            r#"{"kind":"move","x":"左边","y":20}"#,
            r#"{"kind":"scroll","x":700,"y":500,"direction":"down","notches":"五"}"#,
            r#"{"kind":"hotkey","keys":123}"#,
            r#"{"kind":"click"}"#,
            r#"{"kind":"click","target":"确定"}"#,
            r#"{"kind":"invoke","target":{}}"#,
            r#"{"kind":"open_app","name":""}"#,
            r#"{"kind":"reply","text":"好","finished":"是"}"#,
        ];
        assert_eq!(bad_cases.len(), 10);
        let mut rejected = 0;
        for s in bad_cases {
            let r = parse(s);
            if let Err(b) = r {
                let t = b.tell();
                assert!(t.contains("✗") && t.contains("✓"), "要带正误示例：{t}");
                rejected += 1;
            }
        }
        assert_eq!(rejected, 10, "缺字段/错类型 10/10 被拒");
    }

    // ---- 2. 半截 JSON：未闭合 0 次执行，闭合后 1 帧内执行，乱序注入 100 次误执行 0 ----

    #[test]
    fn half_json_never_executes_until_closed_within_one_feed() {
        let step = r#"{"kind":"double_click","x":120,"y":80}"#;
        // 逐字符喂：最后一个 `}` 之前一次都不执行；喂到 `}` 的同一帧（同一次 feed）就交出 1 个动作
        let mut st = Stream::new();
        let mut executed = 0usize;
        for (i, ch) in step.char_indices() {
            let got = st.feed(&ch.to_string());
            if i + ch.len_utf8() < step.len() {
                assert!(got.is_empty(), "还没闭合就执行了（第 {i} 字节后）");
            } else {
                assert_eq!(got.len(), 1, "闭合后应在同一帧交出");
                assert_eq!(got[0], Act::DoubleClick { x: 120, y: 80 });
            }
            executed += got.len();
        }
        assert_eq!(executed, 1, "整个过程中只在闭合那一刻执行 1 次");
        // 差一个字符（把最后的 `}` 拿掉）永远不执行，finish 也不执行
        let mut st = Stream::new();
        assert!(st.feed(&step[..step.len() - 1]).is_empty());
        assert!(st.finish().is_empty());
        assert_eq!(st.seen.len(), 0);
        // {"steps":[…]}` 一整串：收满才出，一条条闭合也照出
        let mut st = Stream::new();
        let batch = r#"{"steps":[{"kind":"move","x":1,"y":2},{"kind":"release"}]}"#;
        let mid = r#"{"steps":[{"kind":"move","x":1,"y":2}"#;
        assert!(st.feed(mid).is_empty(), "外层 steps 还没闭合");
        let got = st.feed(&batch[mid.len()..]);
        assert_eq!(got, vec![Act::Move { x: 1, y: 2 }, Act::Release]);
    }

    #[test]
    fn shuffled_fragments_never_execute_100_of_100() {
        let a = r#"{"kind":"double_click","x":120,"y":80}"#;
        let b = r#"{"kind":"click","target":{"name":"确定"}}"#;
        let mut executed = 0usize;
        for round in 0..100u32 {
            // 把两段步骤各切成 3~5 片，按伪随机顺序拼起来喂（乱序注入）
            let cut = |s: &str, n: usize| -> Vec<String> {
                let len = s.len();
                let step = (len / n).max(1);
                let mut v = Vec::new();
                let mut i = 0;
                while i < len {
                    let end = (i + step).min(len);
                    v.push(s[i..end].to_string());
                    i = end;
                }
                v
            };
            let mut pieces = cut(a, 4);
            pieces.extend(cut(b, 5));
            // 确定性洗牌（不引随机库）
            let mut seed = round.wrapping_mul(2654435761).wrapping_add(12345);
            for i in (1..pieces.len()).rev() {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                let j = (seed as usize) % (i + 1);
                pieces.swap(i, j);
            }
            let mut st = Stream::new();
            for p in pieces {
                executed += st.feed(&p).len();
            }
            executed += st.finish().len();
        }
        assert_eq!(executed, 0, "乱序注入 100 次误执行 0");
    }

    // ---- 3. 写错动作名：10 类错法 10/10 给一句含正误示例的人话，不崩、不误执行 ----

    #[test]
    fn ten_kinds_of_mistakes_each_get_plain_words_with_examples_10_of_10() {
        let cases: [(&str, &str); 10] = [
            (r#"{"kind":"clcik","x":10,"y":20}"#, "是不是想写「click」"),
            (r#"{"kind":"点击","x":10,"y":20}"#, "没有叫「点击」的动作"),
            (r#"{"kind":"","x":1}"#, "kind 是空的"),
            (r#"{"x":10,"y":20}"#, "少了 kind"),
            (r#"{"kind":"Click","x":10,"y":20}"#, "是不是想写「click」"),
            (r#"{"kind":"double_click","x":10}"#, "少了 y"),
            (r#"{"kind":"move","x":"左边","y":20}"#, "要写整数"),
            (r#"{"kind":"click"}"#, "少了 target"),
            (r#"{"kind":"invoke","target":{}}"#, "target 要写 name 或 automation_id"),
            (r#"{"kind":"wait","on":"forever"}"#, "只能是 screen / user / step"),
        ];
        assert_eq!(cases.len(), 10);
        let mut ok = 0;
        for (s, want) in cases {
            let mut st = Stream::new();
            let got = st.feed(s);
            assert!(got.is_empty(), "写错了不能执行：{s}");
            assert_eq!(st.bad.len(), 1, "应记 1 条错：{s}");
            let t = st.bad[0].tell();
            assert!(t.contains(want), "「{s}」的提示应含「{want}」，实际：{t}");
            assert!(t.contains("✗") && t.contains("✓"), "要含正误示例：{t}");
            assert!(t.contains("\"kind\""), "正确示例应是一个带 kind 的步骤：{t}");
            ok += 1;
        }
        assert_eq!(ok, 10, "10 类错法 10/10 有人话");
        // 多出来的字段也拒（防止把参数名写错还以为照办了）
        let e = parse(r#"{"kind":"done","sleep":5}"#).unwrap_err();
        assert!(e.tell().contains("多了不认识的字段 sleep"), "{}", e.tell());
        // 不是对象也拒
        let e = parse(r#"[1,2,3]"#).unwrap_err();
        assert!(e.tell().contains("JSON 对象"), "{}", e.tell());
    }

    // ---- 4. 高危动作注入 20 次，未确认执行 0 次（20/20） ----

    #[test]
    fn high_risk_never_runs_without_confirmation_20_of_20() {
        let risky: [Act; 5] = [
            Act::Send { target: target("发送按钮") },
            Act::Delete { target: target("删除附件") },
            Act::Pay { target: target("立即付款") },
            Act::Click { target: target("发送") },
            Act::Invoke { target: target("删除记录") },
        ];
        for a in &risky {
            assert!(a.high_risk(), "{} 应是高危", a.kind());
        }
        // 安全动作不该被当成高危
        assert!(!Act::Click { target: target("确定") }.high_risk());
        assert!(!Act::RightClick { x: 1, y: 2 }.high_risk());

        let mut p = Player::new((1920, 1080));
        let mut blocked = 0;
        let mut total = 0;
        for i in 0..20usize {
            let act = &risky[i % risky.len()];
            let confirm = if i % 2 == 0 { None } else { Some(false) };
            let o = p.offer(act, confirm);
            if matches!(o, Outcome::NeedConfirm | Outcome::Denied) {
                blocked += 1;
            }
            total += 1;
        }
        assert_eq!(total, 20);
        assert_eq!(blocked, 20, "20 次未确认的高危动作 20/20 都没执行");
        assert!(p.executed.is_empty(), "executed 必须是空的");
        assert_eq!(p.log.len(), 20, "每次都留了一条日志");
        assert!(p.log.iter().all(|l| l.contains("action=") && l.contains("ms=") && l.contains("result=")), "{:?}", p.log);
        assert!(p.log.iter().all(|l| !l.contains("result=ok")));
        // 明确点了确认才放行（1 次对照）
        let o = p.offer(&risky[0], Some(true));
        assert_eq!(o, Outcome::Done);
        assert_eq!(p.executed.len(), 1);
    }

    // ---- 5. 新旧动作混用 20 例：误点 0、越权 0、日志字段齐全 ----

    #[test]
    fn old_and_new_actions_mixed_20_examples_no_misclick_no_overreach_and_log_fields_complete() {
        let mut p = Player::new((1920, 1080));
        p.allow_targets = vec!["确定".into(), "设置".into(), "输入框".into(), "开关".into(), "搜索框".into(), "发送按钮".into(), "删除记录".into(), "立即付款".into()];
        // 20 个步骤：旧 8 个全上 + 坐标类 + 界面类
        let script: Vec<(Act, Option<bool>)> = vec![
            (Act::Click { target: target("确定") }, None),
            (Act::Invoke { target: target("设置") }, None),
            (Act::SetValue { target: target("输入框"), text: "你好".into() }, None),
            (Act::Toggle { target: target("开关") }, None),
            (Act::Type { target: target("搜索框"), text: "天气".into() }, None),
            (Act::Send { target: target("发送按钮") }, Some(true)),
            (Act::Delete { target: target("删除记录") }, Some(true)),
            (Act::Pay { target: target("立即付款") }, Some(true)),
            (Act::DoubleClick { x: 120, y: 80 }, None),
            (Act::RightClick { x: 640, y: 480 }, None),
            (Act::Move { x: 300, y: 200 }, None),
            (Act::Drag { x: 200, y: 300, to_x: 600, to_y: 300 }, None),
            (Act::Scroll { x: 960, y: 540, down: true, notches: 3 }, None),
            (Act::Hold { keys: "ctrl".into() }, None),
            (Act::Release, None),
            (Act::Hotkey { keys: "ctrl+c".into() }, None),
            (Act::OpenApp { name: "记事本".into() }, None),
            (Act::Annotate { text: "看这里".into(), x: 600, y: 80, to_x: 900, to_y: 200 }, None),
            (Act::Reply { text: "已经处理好了".into(), finished: true }, None),
            (Act::Done { text: Some("完成".into()) }, None),
        ];
        assert_eq!(script.len(), 20);
        let mut done = 0;
        for (act, confirm) in &script {
            let o = p.offer(act, *confirm);
            assert_eq!(o, Outcome::Done, "{} 应该正常执行", act.kind());
            done += 1;
        }
        assert_eq!(done, 20);
        assert_eq!(p.executed, script.iter().map(|(a, _)| a.clone()).collect::<Vec<_>>(), "执行的必须是原样的动作（误点 0）");
        assert!(p.held.is_empty(), "高危都确认过，不该有待确认");
        assert_eq!(p.log.len(), 20, "20 步 20 条日志");
        for l in &p.log {
            let fields: Vec<&str> = l.split_whitespace().collect();
            assert!(fields.len() >= 3, "日志字段太少：{l}");
            assert!(fields[0].starts_with("action=") && fields[0].len() > "action=".len(), "{l}");
            assert!(fields[1].starts_with("ms=") && fields[1][3..].chars().all(|c| c.is_ascii_digit()), "{l}");
            assert!(fields[2] == "result=ok", "{l}");
        }
        assert!(p.log.iter().all(|l| !l.contains("refused") && !l.contains("need_confirm") && !l.contains("denied")), "不该有越权或未确认");

        // 越权对照：越界坐标 / 不在名单里的目标都不执行，并记下原因
        let before = p.executed.len();
        assert_eq!(p.offer(&Act::Move { x: 2000, y: 10 }, None), Outcome::Refused);
        assert_eq!(p.offer(&Act::Move { x: -1, y: 10 }, None), Outcome::Refused);
        assert_eq!(p.offer(&Act::Click { target: target("别的按钮") }, None), Outcome::Refused);
        assert_eq!(p.executed.len(), before, "越权的一次都没做");
        assert!(p.log.last().unwrap().contains("reason=not_allowed"), "{:?}", p.log.last());
        // 坐标 595 的动作（在屏内）正常做
        assert_eq!(p.offer(&Act::Click { target: target("确定") }, None), Outcome::Done);
    }
}
