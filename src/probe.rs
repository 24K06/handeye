//! probe.rs — 首配能力探测（T-025，学 SayHand `probe.rs` 的做法自研）。
//!
//! 用户只填了地址、Key、模型名字，先问 5 句话把它摸清楚：
//!   Q1 连通：一句纯文字，看能不能正常回话、有没有带思考内容；
//!   Q2 看图：发一张**自造图**（桌面 + 窗口 + 三个色块），问有哪些颜色的色块——答不出 → 不看图；
//!   Q3 调工具：要求调用 act 点三个色块（带尺寸说明）——不调工具 → 不会操作；
//!   Q4 再点一次（不带尺寸说明），两轮一起判断坐标单位：像素 / 0~1000 / 0~1；
//!   Q5 长思考：问一句算术，看回话里有没有思考字段。
//! 探测图全部由本模块合成（`picture`），**不抓屏、不碰麦克风**，用户屏幕一张都不外发。
//! 结论按“地址 + 模型”记在 `probe.json`，同配置第二次探测 0 请求，换模型自动重探一轮。

#![allow(dead_code)]

use crate::wire::Json;
use std::path::Path;
use std::sync::OnceLock;
use std::time::Instant;

/// 自造探测图的尺寸（与 SayHand 的 1067×600 同量级，不是用户屏幕）。
pub const SIZE: (u32, u32) = (1067, 600);
/// 色块半径。
pub const HALF: i32 = 26;
/// 三个色块：名字、颜色（RGB）、中心点（像素）。
pub const BLOCKS: [(&str, [u8; 3], (i32, i32)); 3] = [
    ("yellow", [250, 205, 0], (212, 118)),
    ("purple", [190, 40, 140], (871, 243)),
    ("black", [20, 20, 20], (498, 507)),
];
/// 工具里 color 字段的可选值。
pub const COLORS: [&str; 7] = ["red", "green", "blue", "yellow", "purple", "orange", "black"];

const RULES: &str = "你坐在用户旁边，替他操作电脑。你能看到屏幕截图；坐标是截图上的像素，原点在左上角。要做的事只用函数 act 来做，不要写字回答。";
const ASK_COLORS: &str = "这是一张屏幕截图：桌面上的窗口里有几个色块。只回答色块的颜色（英文），用逗号隔开。";
const ASK_COLORS_PLAIN: &str = "窗口里有几个色块，它们的颜色分别是什么？只回答颜色（英文），用逗号隔开。";
const ASK_CLICK_SIZED: &str = "Screen now, 1067x600 pixels. 窗口里有三个色块。把每一个都点一下，点在正中间：调用一次 act，steps 里写三步 click，color 写它的颜色，x、y 写像素坐标。";
const ASK_CLICK_AGAIN: &str = "再来一遍，三个色块都点一下。";
const ASK_MATH: &str = "直接回答：1+1 等于几？只写数字。";
const ASK_PING: &str = "只回复一个字：好";

/// 模型的坐标单位。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Units {
    /// 像素（截图上的 x, y）。
    Pixel,
    /// 0~1000（千分比）。
    Per1000,
    /// 0~1（小数）。
    Unit,
}

impl Units {
    pub const ALL: [Units; 3] = [Units::Pixel, Units::Per1000, Units::Unit];

    pub fn key(self) -> &'static str {
        match self {
            Units::Pixel => "pixel",
            Units::Per1000 => "per1000",
            Units::Unit => "unit",
        }
    }

    pub fn from_key(s: &str) -> Option<Units> {
        Units::ALL.into_iter().find(|u| u.key() == s.trim())
    }

    pub fn name(self) -> &'static str {
        match self {
            Units::Pixel => "像素",
            Units::Per1000 => "0~1000",
            Units::Unit => "0~1",
        }
    }

    /// 模型报的坐标 → 图上像素（钳在画面内）。
    pub fn to_pixel(self, at: (f64, f64), size: (u32, u32)) -> (i32, i32) {
        let (px, py) = match self {
            Units::Pixel => at,
            Units::Per1000 => (at.0 * size.0 as f64 / 1000.0, at.1 * size.1 as f64 / 1000.0),
            Units::Unit => (at.0 * size.0 as f64, at.1 * size.1 as f64),
        };
        let clamp = |v: f64, m: u32| v.round().clamp(0.0, m.saturating_sub(1) as f64) as i32;
        (clamp(px, size.0), clamp(py, size.1))
    }

    /// 像素 → 这种单位下模型该报的坐标（自检与测试用）。
    pub fn from_pixel(self, px: (i32, i32), size: (u32, u32)) -> (f64, f64) {
        match self {
            Units::Pixel => (px.0 as f64, px.1 as f64),
            Units::Per1000 => (px.0 as f64 * 1000.0 / size.0 as f64, px.1 as f64 * 1000.0 / size.1 as f64),
            Units::Unit => (px.0 as f64 / size.0 as f64, px.1 as f64 / size.1 as f64),
        }
    }
}

/// 探测下来的结论。
#[derive(Clone, Debug, PartialEq)]
pub struct Found {
    /// 最终用的请求地址（到 chat/completions）。
    pub address: String,
    /// 能看图。
    pub sees: bool,
    /// 会调工具。
    pub tools: bool,
    /// 坐标单位。
    pub units: Units,
    /// 两轮都点得准。
    pub aims: bool,
    /// 会先长思考。
    pub thinks: bool,
    /// 这一轮探测花的时间（毫秒）。
    pub ms: u64,
    /// 一共问了多少句（5–8 问）。
    pub asked: u32,
}

impl Found {
    /// 给用户看的一句话。
    pub fn text(&self) -> String {
        let s = seconds(self.ms);
        let base = if !self.aims {
            "能用，但点得不准".to_string()
        } else if self.thinks {
            format!("能用，但每步都会先想，约 {s} 秒")
        } else {
            format!("可以用，每步约 {s} 秒")
        };
        format!("{base}（坐标：{}）", self.units.name())
    }
}

fn seconds(ms: u64) -> String {
    let s = ms as f64 / 1000.0;
    if s < 9.95 {
        format!("{s:.1}")
    } else {
        format!("{s:.0}")
    }
}

/// 探测失败的原因（都配一句人话）。
#[derive(Clone, Debug, PartialEq)]
pub enum Refusal {
    /// 地址本身有问题（人话原因）。
    Address(String),
    Key,
    Money,
    Busy,
    NoModel(Vec<String>),
    /// 不看图。
    Blind,
    /// 能回答但不会调用工具。
    NoHands,
    Unreachable,
    /// 地址上没有能用的接口。
    NotAnApi,
    Other(String),
}

impl Refusal {
    pub fn text(&self) -> String {
        match self {
            Refusal::Address(why) => format!("地址有问题：{why}"),
            Refusal::Key => "Key 无效，或没有权限使用这个模型".to_string(),
            Refusal::Money => "账户余额不足".to_string(),
            Refusal::Busy => "服务正忙，或请求太频繁".to_string(),
            Refusal::NoModel(like) if like.is_empty() => "没有这个模型".to_string(),
            Refusal::NoModel(like) => format!("没有这个模型。名字相近的有：{}", like.join("、")),
            Refusal::Blind => "这个模型看不了图，不能用来操作电脑".to_string(),
            Refusal::NoHands => "能回答，但不会按步骤调用工具，不能用来操作电脑".to_string(),
            Refusal::Unreachable => "连不上这个地址".to_string(),
            Refusal::NotAnApi => "这个地址上没有找到能用的模型接口".to_string(),
            Refusal::Other(e) => format!("服务拒绝了请求：{e}"),
        }
    }

    pub fn field(&self) -> &'static str {
        match self {
            Refusal::Address(_) | Refusal::Unreachable | Refusal::NotAnApi => "url",
            Refusal::Key => "key",
            Refusal::NoModel(_) | Refusal::Blind | Refusal::NoHands => "model",
            Refusal::Money | Refusal::Busy | Refusal::Other(_) => "",
        }
    }
}

/// 谁来发这一问（生产走 curl，测试走假服务）。
pub trait Asking {
    fn ask(&mut self, url: &str, model: &str, key: &str, body: &str) -> Result<(u16, String), Refusal>;
}

// ---------- 自造探测图（不抓屏） ----------

/// 自造一张带窗口与三个色块的探测图（JPEG），进程内只生成一次。
pub fn picture() -> &'static [u8] {
    static ONE: OnceLock<Vec<u8>> = OnceLock::new();
    ONE.get_or_init(|| build_picture().unwrap_or_default())
}

fn build_picture() -> Option<Vec<u8>> {
    let (w, h) = SIZE;
    let mut bgra = vec![0u8; (w as usize) * (h as usize) * 4];
    for y in 0..h {
        for x in 0..w {
            let xi = x as i32;
            let yi = y as i32;
            let (r, g, b) = match BLOCKS.iter().find(|blk| (xi - blk.2 .0).abs() <= HALF && (yi - blk.2 .1).abs() <= HALF) {
                Some(blk) => (blk.1[0], blk.1[1], blk.1[2]),
                None if (40..1027).contains(&xi) && (30..570).contains(&yi) && yi < 58 => (225, 220, 215),
                None if (40..1027).contains(&xi) && (30..570).contains(&yi) => (250, 250, 250),
                None => (150, 120, 90),
            };
            let i = ((y * w + x) * 4) as usize;
            bgra[i] = b;
            bgra[i + 1] = g;
            bgra[i + 2] = r;
            bgra[i + 3] = 255;
        }
    }
    let frame = crate::capture::Frame::new(w, h, 0, 0, bgra, 0, crate::capture::BackendKind::Fake);
    crate::frame_history::encode_jpeg(&frame, 85)
}

fn picture_data_url() -> String {
    format!("data:image/jpeg;base64,{}", crate::png::base64(picture()))
}

// ---------- 地址与请求体 ----------

fn s(x: &str) -> Json {
    Json::Str(x.to_string())
}

fn obj(items: Vec<(&str, Json)>) -> Json {
    Json::Obj(items.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

fn check_address(written: &str) -> Result<String, Refusal> {
    let w = written.trim().trim_end_matches('/');
    if w.is_empty() {
        return Err(Refusal::Address("地址为空".into()));
    }
    let low = w.to_ascii_lowercase();
    let local = low.starts_with("http://127.0.0.1") || low.starts_with("http://localhost") || low.starts_with("http://[::1]");
    if !(low.starts_with("https://") || local) {
        return Err(Refusal::Address(
            "要以 https:// 开头（本地 127.0.0.1 可以用 http://），否则 Key 和截图可能被别人看到".into(),
        ));
    }
    if let Some((_, q)) = w.split_once('?') {
        let ql = q.to_ascii_lowercase();
        if ql.contains("key=") || ql.contains("token=") || ql.contains("secret=") {
            return Err(Refusal::Address("地址里不要带 Key，Key 单独填".into()));
        }
    }
    Ok(w.to_string())
}

fn endpoints(base: &str) -> Vec<String> {
    let b = base.trim_end_matches('/');
    if b.ends_with("/chat/completions") {
        return vec![b.to_string()];
    }
    let has_version = b
        .rsplit('/')
        .next()
        .is_some_and(|seg| seg.len() >= 2 && seg.starts_with('v') && seg[1..].chars().all(|c| c.is_ascii_digit()));
    if has_version {
        vec![format!("{b}/chat/completions")]
    } else {
        vec![format!("{b}/v1/chat/completions"), format!("{b}/chat/completions")]
    }
}

fn content_parts(text: &str, image: Option<&str>) -> Json {
    let mut parts = vec![obj(vec![("type", s("text")), ("text", s(text))])];
    if let Some(data) = image {
        parts.push(obj(vec![
            ("type", s("image_url")),
            ("image_url", obj(vec![("url", s(data))])),
        ]));
    }
    Json::Arr(parts)
}

fn tools_json() -> Json {
    let step = obj(vec![
        ("type", s("object")),
        ("description", s("点一下截图上的某个位置")),
        (
            "properties",
            obj(vec![
                (
                    "do",
                    obj(vec![
                        ("type", s("string")),
                        ("enum", Json::Arr(vec![s("click"), s("wait")])),
                    ]),
                ),
                (
                    "color",
                    obj(vec![
                        ("type", s("string")),
                        ("enum", Json::Arr(COLORS.iter().map(|c| s(c)).collect())),
                    ]),
                ),
                ("x", obj(vec![("type", s("number"))])),
                ("y", obj(vec![("type", s("number"))])),
            ]),
        ),
        (
            "required",
            Json::Arr(vec![s("do"), s("color"), s("x"), s("y")]),
        ),
        ("additionalProperties", Json::Bool(false)),
    ]);
    Json::Arr(vec![obj(vec![
        ("type", s("function")),
        (
            "function",
            obj(vec![
                ("name", s("act")),
                ("description", s("用鼠标操作电脑，几步按顺序做。")),
                (
                    "parameters",
                    obj(vec![
                        ("type", s("object")),
                        (
                            "properties",
                            obj(vec![(
                                "steps",
                                obj(vec![("type", s("array")), ("items", step)]),
                            )]),
                        ),
                        ("required", Json::Arr(vec![s("steps")])),
                    ]),
                ),
            ]),
        ),
    ])])
}

fn body_text(model: &str, prompt: &str) -> String {
    obj(vec![
        ("model", s(model)),
        ("stream", Json::Bool(false)),
        (
            "messages",
            Json::Arr(vec![
                obj(vec![("role", s("system")), ("content", s(RULES))]),
                obj(vec![("role", s("user")), ("content", s(prompt))]),
            ]),
        ),
    ])
    .render()
}

fn body_image(model: &str, prompt: &str, data: &str, with_tools: bool) -> String {
    let mut items = vec![
        ("model".to_string(), s(model)),
        ("stream".to_string(), Json::Bool(false)),
        (
            "messages".to_string(),
            Json::Arr(vec![
                obj(vec![("role", s("system")), ("content", s(RULES))]),
                obj(vec![("role", s("user")), ("content", content_parts(prompt, Some(data)))]),
            ]),
        ),
    ];
    if with_tools {
        items.push(("tools".to_string(), tools_json()));
        items.push(("tool_choice".to_string(), s("required")));
    }
    Json::Obj(items).render()
}

// ---------- 读回话 ----------

#[derive(Clone, Debug, PartialEq)]
struct Step {
    color: String,
    x: f64,
    y: f64,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Answer {
    content: String,
    steps: Vec<Step>,
    thought: bool,
}

fn num(v: Option<&Json>) -> Option<f64> {
    match v? {
        Json::Num(n) => Some(*n),
        Json::Str(t) => t.trim().parse().ok(),
        _ => None,
    }
}

fn color_key(raw: &str) -> Option<&'static str> {
    let low = raw.trim().to_lowercase();
    for (k, _, _) in BLOCKS {
        if low == k || low.contains(k) {
            return Some(k);
        }
    }
    if low.contains('黄') {
        return Some("yellow");
    }
    if low.contains('紫') {
        return Some("purple");
    }
    if low.contains('黑') {
        return Some("black");
    }
    None
}

fn read_answer(body: &str) -> Option<Answer> {
    let v = Json::parse(body).ok()?;
    let msg = v.get("choices")?.as_arr()?.first()?.get("message")?;
    let content = msg
        .get("content")
        .and_then(|c| c.as_str())
        .unwrap_or("")
        .to_string();
    let mut thought = ["reasoning_content", "reasoning"]
        .iter()
        .any(|k| msg.get(k).and_then(|x| x.as_str()).is_some_and(|t| !t.trim().is_empty()));
    if let Some(t) = v
        .get("usage")
        .and_then(|u| u.get("completion_tokens_details"))
        .and_then(|d| d.get("reasoning_tokens"))
        .and_then(|n| n.as_f64())
    {
        if t > 0.0 {
            thought = true;
        }
    }
    let mut steps = Vec::new();
    if let Some(calls) = msg.get("tool_calls").and_then(|c| c.as_arr()) {
        for c in calls {
            let f = match c.get("function") {
                Some(f) => f,
                None => continue,
            };
            let name = f.get("name").and_then(|x| x.as_str()).unwrap_or("");
            if name != "act" {
                continue;
            }
            let args = f.get("arguments").and_then(|x| x.as_str()).unwrap_or("");
            let av = match Json::parse(args) {
                Ok(a) => a,
                Err(_) => continue,
            };
            let list = match av.get("steps").and_then(|x| x.as_arr()) {
                Some(l) => l,
                None => continue,
            };
            for st in list {
                let kind = st
                    .get("do")
                    .or_else(|| st.get("kind"))
                    .or_else(|| st.get("type"))
                    .and_then(|k| k.as_str())
                    .unwrap_or("");
                if kind != "click" {
                    continue;
                }
                let color = st.get("color").and_then(|c| c.as_str()).unwrap_or("");
                let color = match color_key(color) {
                    Some(k) => k.to_string(),
                    None => continue,
                };
                if let (Some(x), Some(y)) = (num(st.get("x")), num(st.get("y"))) {
                    steps.push(Step { color, x, y });
                }
            }
        }
    }
    Some(Answer { content, steps, thought })
}

fn seen_colors(text: &str) -> usize {
    BLOCKS
        .iter()
        .filter(|b| {
            let low = text.to_lowercase();
            low.contains(b.0)
                || (b.0 == "yellow" && low.contains('黄'))
                || (b.0 == "purple" && low.contains('紫'))
                || (b.0 == "black" && low.contains('黑'))
        })
        .count()
}

fn meaning(code: u16, body: &str) -> Refusal {
    let low = body.to_lowercase();
    let has = |ws: &[&str]| ws.iter().any(|w| low.contains(w));
    if has(&[
        "insufficient_quota",
        "insufficient balance",
        "credit balance",
        "余额",
        "欠费",
        "arrearage",
    ]) {
        return Refusal::Money;
    }
    if has(&[
        "model_not_found",
        "model not found",
        "no such model",
        "unknown model",
        "invalid model",
        "not a valid model",
        "模型不存在",
    ]) {
        return Refusal::NoModel(Vec::new());
    }
    match code {
        401 | 403 => Refusal::Key,
        402 => Refusal::Money,
        404 | 405 | 410 | 501 => Refusal::NotAnApi,
        429 => Refusal::Busy,
        300..=399 => Refusal::NotAnApi,
        _ => Refusal::Other(format!("HTTP {code}")),
    }
}

fn ok_status(code: u16, body: &str) -> Result<(), Refusal> {
    if (200..300).contains(&code) {
        Ok(())
    } else if matches!(code, 400 | 422) && {
        let low = body.to_lowercase();
        low.contains("model") && (low.contains("not found") || low.contains("no such") || low.contains("does not exist"))
    } {
        Err(Refusal::NoModel(Vec::new()))
    } else {
        Err(meaning(code, body))
    }
}

// ---------- 坐标单位判定 ----------

fn error_of(units: Units, steps: &[Step]) -> Option<f64> {
    let mut worst: f64 = 0.0;
    for b in BLOCKS {
        let s = steps.iter().find(|s| s.color == b.0)?;
        let p = units.to_pixel((s.x, s.y), SIZE);
        let d = (((p.0 - b.2 .0) as f64).powi(2) + ((p.1 - b.2 .1) as f64).powi(2)).sqrt();
        worst = worst.max(d);
    }
    Some(worst)
}

fn units_of(a: &Answer) -> Option<(Units, f64)> {
    Units::ALL
        .into_iter()
        .filter_map(|u| error_of(u, &a.steps).map(|e| (u, e)))
        .filter(|(_, e)| *e <= HALF as f64)
        .min_by(|x, y| x.1.partial_cmp(&y.1).unwrap_or(std::cmp::Ordering::Equal))
}

fn choose_units(rounds: &[Answer]) -> Option<Units> {
    let got: Vec<Option<Units>> = rounds.iter().map(|a| units_of(a).map(|(u, _)| u)).collect();
    if got.len() >= 2 && got[0].is_some() && got[0] == got[1] {
        return got[0];
    }
    got.into_iter().flatten().next()
}

// ---------- 探测 ----------

struct AskLog<'a> {
    a: &'a mut dyn Asking,
    asked: u32,
}

impl<'a> AskLog<'a> {
    fn ask(
        &mut self,
        address: &str,
        model: &str,
        key: &str,
        body: &str,
    ) -> Result<(u16, String), Refusal> {
        self.asked += 1;
        self.a.ask(address, model, key, body)
    }
}

fn probe_at(a: &mut AskLog<'_>, address: &str, model: &str, key: &str, data: &str) -> Result<Found, Refusal> {
    let t0 = Instant::now();

    // Q1 连通
    let body = body_text(model, ASK_PING);
    let (code, text) = a.ask(address, model, key, &body)?;
    ok_status(code, &text)?;
    let q1 = read_answer(&text).ok_or(Refusal::NotAnApi)?;
    let mut thinks = q1.thought;

    // Q2 看图
    let body = body_image(model, ASK_COLORS, data, false);
    let (code, text) = a.ask(address, model, key, &body)?;
    if !(200..300).contains(&code) {
        // 诊断：去掉图还能答出颜色 → 这个模型不看图
        let plain = body_text(model, ASK_COLORS_PLAIN);
        let (c2, t2) = a.ask(address, model, key, &plain)?;
        if (200..300).contains(&c2) {
            if let Some(ans) = read_answer(&t2) {
                if seen_colors(&ans.content) >= 2 {
                    return Err(Refusal::Blind);
                }
            }
        }
        return Err(meaning(code, &text));
    }
    let mut q2 = read_answer(&text).ok_or(Refusal::NotAnApi)?;
    let mut sees = seen_colors(&q2.content) >= 2;
    if !sees {
        // 再问一次（有的第一句答非所问）
        let (c2, t2) = a.ask(address, model, key, &body)?;
        if (200..300).contains(&c2) {
            if let Some(x) = read_answer(&t2) {
                sees = seen_colors(&x.content) >= 2;
                q2 = x;
            }
        }
    }
    let _ = q2;
    if !sees {
        return Err(Refusal::Blind);
    }

    // Q3/Q4 调工具点色块（先带尺寸说明，再不带）
    let mut rounds: Vec<Answer> = Vec::new();
    let mut retried = false;
    for (i, prompt) in [ASK_CLICK_SIZED, ASK_CLICK_AGAIN].into_iter().enumerate() {
        if i == 1 && rounds.is_empty() {
            break;
        }
        let body = body_image(model, prompt, data, true);
        let (code, text) = a.ask(address, model, key, &body)?;
        if !(200..300).contains(&code) {
            if i == 0 && matches!(code, 400 | 422 | 404) {
                // 诊断：不带工具还能答 → 不会调工具
                let plain = body_image(model, ASK_COLORS, data, false);
                let (c2, _t2) = a.ask(address, model, key, &plain)?;
                if (200..300).contains(&c2) {
                    return Err(Refusal::NoHands);
                }
            }
            return Err(meaning(code, &text));
        }
        let ans = read_answer(&text).ok_or(Refusal::NotAnApi)?;
        if ans.steps.is_empty() && i == 0 && !retried {
            retried = true;
            let (c2, t2) = a.ask(address, model, key, &body)?;
            if (200..300).contains(&c2) {
                if let Some(x) = read_answer(&t2) {
                    if !x.steps.is_empty() {
                        rounds.push(x);
                        continue;
                    }
                }
            }
            // 不带工具还能答 → 不会调工具
            let plain = body_image(model, ASK_COLORS, data, false);
            let (c3, _t3) = a.ask(address, model, key, &plain)?;
            if (200..300).contains(&c3) {
                return Err(Refusal::NoHands);
            }
            return Err(Refusal::NoHands);
        }
        if ans.steps.is_empty() {
            if rounds.is_empty() {
                return Err(Refusal::NoHands);
            }
            break;
        }
        rounds.push(ans);
    }

    let units = choose_units(&rounds);
    let (units, aims) = match units {
        Some(u) => (u, true),
        None => (Units::Pixel, false),
    };

    // Q5 长思考：一句算术，看回话里有没有思考字段
    let body = body_text(model, ASK_MATH);
    if let Ok((c5, t5)) = a.ask(address, model, key, &body) {
        if (200..300).contains(&c5) {
            if let Some(x) = read_answer(&t5) {
                if x.thought {
                    thinks = true;
                }
            }
        }
    }

    Ok(Found {
        address: address.to_string(),
        sees: true,
        tools: true,
        units,
        aims,
        thinks,
        ms: t0.elapsed().as_millis() as u64,
        asked: a.asked,
    })
}

/// 首配探测：地址校验后，按候选接口逐个试（5 问一轮，最多 8 问/轮）。
pub fn probe(a: &mut dyn Asking, url: &str, model: &str, key: &str) -> Result<Found, Refusal> {
    let base = check_address(url)?;
    let data = picture_data_url();
    let mut log = AskLog { a, asked: 0 };
    let mut last = Refusal::NotAnApi;
    for ep in endpoints(&base) {
        let before = log.asked;
        match probe_at(&mut log, &ep, model, key, &data) {
            Ok(found) => return Ok(found),
            Err(Refusal::NotAnApi) if log.asked - before <= 1 => {
                last = Refusal::NotAnApi;
                continue;
            }
            Err(e) => return Err(e),
        }
    }
    Err(last)
}

// ---------- 按“地址 + 模型”记下来 ----------

const FILE: &str = "probe.json";

fn key_of(url: &str, model: &str) -> String {
    format!("model {} {}", url.trim().trim_end_matches('/'), model.trim())
}

fn read_all(path: &Path) -> Vec<(String, Json)> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(_) => return Vec::new(),
    };
    match Json::parse(&text) {
        Ok(Json::Obj(items)) => items,
        _ => Vec::new(),
    }
}

fn write_all(path: &Path, items: Vec<(String, Json)>) -> std::io::Result<()> {
    let part = path.with_extension("part");
    std::fs::write(&part, Json::Obj(items).render())?;
    std::fs::rename(&part, path)
}

/// 记住这个地址 + 这个模型探出来的结论。
pub fn keep_in(dir: &Path, url: &str, model: &str, found: &Found) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join(FILE);
    let mut items = read_all(&path);
    let val = Json::Obj(vec![
        ("address".to_string(), Json::Str(found.address.clone())),
        ("sees".to_string(), Json::Bool(found.sees)),
        ("tools".to_string(), Json::Bool(found.tools)),
        ("units".to_string(), Json::Str(found.units.key().to_string())),
        ("aims".to_string(), Json::Bool(found.aims)),
        ("thinks".to_string(), Json::Bool(found.thinks)),
        ("ms".to_string(), Json::Num(found.ms as f64)),
        ("asked".to_string(), Json::Num(found.asked as f64)),
    ]);
    let k = key_of(url, model);
    if let Some(slot) = items.iter_mut().find(|(kk, _)| *kk == k) {
        slot.1 = val;
    } else {
        items.push((k, val));
    }
    write_all(&path, items)
}

/// 之前记下的（没有就是还没探过）。
pub fn kept_in(dir: &Path, url: &str, model: &str) -> Option<Found> {
    let items = read_all(&dir.join(FILE));
    let (_, v) = items.into_iter().find(|(k, _)| *k == key_of(url, model))?;
    Some(Found {
        address: v.get("address")?.as_str()?.to_string(),
        sees: v.get("sees").and_then(|x| x.as_bool()).unwrap_or(true),
        tools: v.get("tools").and_then(|x| x.as_bool()).unwrap_or(true),
        units: Units::from_key(v.get("units")?.as_str()?)?,
        aims: v.get("aims").and_then(|x| x.as_bool()).unwrap_or(true),
        thinks: v.get("thinks").and_then(|x| x.as_bool()).unwrap_or(false),
        ms: v.get("ms").and_then(|x| x.as_f64()).unwrap_or(0.0) as u64,
        asked: v.get("asked").and_then(|x| x.as_f64()).unwrap_or(0.0) as u32,
    })
}

/// 先看记下的；没有再探，探到就记下。
pub fn probe_saved(
    a: &mut dyn Asking,
    dir: &Path,
    url: &str,
    model: &str,
    key: &str,
) -> Result<Found, Refusal> {
    if let Some(found) = kept_in(dir, url, model) {
        return Ok(found);
    }
    let found = probe(a, url, model, key)?;
    let _ = keep_in(dir, url, model, &found);
    Ok(found)
}

// ---------- 真实运输（curl） ----------

pub struct CurlAsking {
    pub timeout_secs: u64,
}

impl Asking for CurlAsking {
    fn ask(&mut self, url: &str, _model: &str, key: &str, body: &str) -> Result<(u16, String), Refusal> {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let dir = std::env::temp_dir().join(format!("handeye_probe_{}", std::process::id()));
        std::fs::create_dir_all(&dir).map_err(|e| Refusal::Other(format!("tempdir {e}")))?;
        let body_path = dir.join("body.json");
        std::fs::write(&body_path, body).map_err(|e| Refusal::Other(format!("write body {e}")))?;
        let mut cfg = format!(
            "url = {:?}\nrequest = \"POST\"\ndata-binary = \"@{}\"\nmax-time = {}\nheader = {:?}\nheader = \"Content-Type: application/json\"\n",
            url,
            body_path.display().to_string().replace('\\', "\\\\"),
            self.timeout_secs,
            format!("Authorization: Bearer {key}")
        );
        cfg.push_str(&crate::proxy::curl_for(url));
        let mut child = Command::new("curl")
            .args(["-sS", "-K", "-", "-w", "\\n%{http_code}"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|_| Refusal::Unreachable)?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(cfg.as_bytes());
        }
        let out = child.wait_with_output().map_err(|_| Refusal::Unreachable)?;
        let _ = std::fs::remove_dir_all(&dir);
        if !out.status.success() {
            return Err(Refusal::Unreachable);
        }
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        let (b, c) = match text.rsplit_once('\n') {
            Some((b, c)) => (b.to_string(), c.trim().parse::<u16>().unwrap_or(0)),
            None => (text, 0),
        };
        Ok((c, b))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 假服务：只认自己的那几种回答。
    struct Fake {
        kind: &'static str,
        calls: usize,
        /// 每次带图请求的 image_url。
        pictures: Vec<String>,
    }

    impl Fake {
        fn new(kind: &'static str) -> Self {
            Self {
                kind,
                calls: 0,
                pictures: Vec::new(),
            }
        }
    }

    fn clicks_json(units: Units) -> String {
        let mut steps = Vec::new();
        for (name, _, (bx, by)) in BLOCKS {
            let (x, y) = units.from_pixel((bx, by), SIZE);
            steps.push(obj(vec![
                ("do", s("click")),
                ("color", s(name)),
                ("x", Json::Num(x)),
                ("y", Json::Num(y)),
            ]));
        }
        let args = obj(vec![("steps", Json::Arr(steps))]).render();
        obj(vec![(
            "choices",
            Json::Arr(vec![obj(vec![(
                "message",
                obj(vec![
                    ("role", s("assistant")),
                    (
                        "tool_calls",
                        Json::Arr(vec![obj(vec![
                            ("id", s("call_1")),
                            ("type", s("function")),
                            (
                                "function",
                                obj(vec![("name", s("act")), ("arguments", Json::Str(args))]),
                            ),
                        ])]),
                    ),
                ]),
            )])]),
        )])
        .render()
    }

    fn answer_text(text: &str) -> String {
        obj(vec![(
            "choices",
            Json::Arr(vec![obj(vec![(
                "message",
                obj(vec![("role", s("assistant")), ("content", s(text))]),
            )])]),
        )])
        .render()
    }

    impl Asking for Fake {
        fn ask(
            &mut self,
            _url: &str,
            _model: &str,
            _key: &str,
            body: &str,
        ) -> Result<(u16, String), Refusal> {
            self.calls += 1;
            if let Some(v) = Json::parse(body).ok() {
                if let Some(msgs) = v.get("messages").and_then(|m| m.as_arr()) {
                    for m in msgs {
                        if let Some(parts) = m.get("content").and_then(|c| c.as_arr()) {
                            for p in parts {
                                if let Some(url) = p
                                    .get("image_url")
                                    .and_then(|i| i.get("url"))
                                    .and_then(|u| u.as_str())
                                {
                                    self.pictures.push(url.to_string());
                                }
                            }
                        }
                    }
                }
            }
            let has_image = body.contains("\"image_url\"");
            let has_tools = body.contains("\"tools\"");
            match self.kind {
                "good" => {
                    if has_image && has_tools {
                        Ok((200, clicks_json(Units::Pixel)))
                    } else if has_image {
                        Ok((200, answer_text("yellow, purple, black")))
                    } else {
                        Ok((200, answer_text("好")))
                    }
                }
                "unit" => {
                    if has_image && has_tools {
                        Ok((200, clicks_json(Units::Unit)))
                    } else if has_image {
                        Ok((200, answer_text("yellow, purple, black")))
                    } else {
                        Ok((200, answer_text("好")))
                    }
                }
                "blind" => {
                    if has_image {
                        Ok((400, r#"{"error":{"message":"image input is not supported"}}"#.to_string()))
                    } else {
                        Ok((200, answer_text("yellow, purple, black")))
                    }
                }
                "badkey" => Ok((401, r#"{"error":{"message":"invalid api key"}}"#.to_string())),
                _ => Ok((404, "not found".to_string())),
            }
        }
    }

    #[test]
    fn three_fake_services_3_of_3_and_only_self_made_pictures() {
        // 1. 能看图 + 工具（像素坐标）
        let mut good = Fake::new("good");
        let f = probe(&mut good, "https://api.example.com/v1", "vl-1", "sk-1234567890").unwrap();
        assert!(f.sees && f.tools && f.aims);
        assert_eq!(f.units, Units::Pixel);
        assert!((5..=8).contains(&f.asked), "5–8 问，实际 {}", f.asked);
        assert!(f.address.ends_with("/chat/completions"));

        // 2. 不看图
        let mut blind = Fake::new("blind");
        let r = probe(&mut blind, "https://api.example.com/v1", "text-1", "sk-1234567890").unwrap_err();
        assert_eq!(r, Refusal::Blind);
        assert!(r.text().contains("看不了图"));

        // 3. 坐标 0~1
        let mut unit = Fake::new("unit");
        let u = probe(&mut unit, "https://api.example.com/v1", "vl-2", "sk-1234567890").unwrap();
        assert!(u.sees && u.tools && u.aims);
        assert_eq!(u.units, Units::Unit);

        // 探测图全是自造图（同一张），没有用户屏幕
        let want = format!("data:image/jpeg;base64,{}", crate::png::base64(picture()));
        for fake in [&good, &blind, &unit] {
            assert!(!fake.pictures.is_empty());
            assert!(fake.pictures.iter().all(|p| *p == want), "只发自造图");
        }
        // 模块正文不碰屏幕与麦克风（没有抓屏类型/抓屏模块的调用）
        let src = include_str!("probe.rs");
        let body = src.split("#[cfg(test)]").next().unwrap_or(src);
        assert!(!body.contains("Capture::new"));
        assert!(!body.contains("watch::"));
        assert!(!body.contains("mic::"));
    }

    #[test]
    fn cache_by_address_and_model_zero_requests_then_one_reprobe_on_model_change() {
        let dir = std::env::temp_dir().join(format!("handeye_probe_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut fake = Fake::new("good");
        let url = "https://api.example.com/v1";
        let a = probe_saved(&mut fake, &dir, url, "vl-1", "sk-1234567890").unwrap();
        let first = fake.calls;
        assert!((5..=8).contains(&first), "first={first}");

        let b = probe_saved(&mut fake, &dir, url, "vl-1", "sk-1234567890").unwrap();
        assert_eq!(b, a);
        assert_eq!(fake.calls, first, "同配置第二次探测请求数要为 0");

        let c = probe_saved(&mut fake, &dir, url, "vl-2", "sk-1234567890").unwrap();
        assert_eq!(c.units, a.units);
        assert_eq!(fake.calls - first, first, "换模型自动重探一轮");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn units_map_pixel_unit_and_per1000_models_within_2px_10_of_10_each() {
        let targets = [
            (100, 50),
            (212, 118),
            (500, 300),
            (871, 243),
            (498, 507),
            (900, 550),
            (30, 20),
            (640, 360),
            (1000, 590),
            (250, 480),
        ];
        let round3 = |v: f64| (v * 1000.0).round() / 1000.0;
        let mut ok_pixel = 0;
        let mut ok_unit = 0;
        let mut ok_1000 = 0;
        for &(x, y) in &targets {
            // 像素模型（带 ≤0.4 小数误差）
            let p = Units::Pixel.to_pixel((x as f64 + 0.3, y as f64 - 0.3), SIZE);
            if (p.0 - x).abs() <= 2 && (p.1 - y).abs() <= 2 {
                ok_pixel += 1;
            }
            // 0~1 模型（三位小数，像真模型那样四舍五入）
            let raw = (round3(x as f64 / SIZE.0 as f64), round3(y as f64 / SIZE.1 as f64));
            let p = Units::Unit.to_pixel(raw, SIZE);
            if (p.0 - x).abs() <= 2 && (p.1 - y).abs() <= 2 {
                ok_unit += 1;
            }
            // 0~1000 模型（三位小数）
            let raw = (
                round3(x as f64 * 1000.0 / SIZE.0 as f64),
                round3(y as f64 * 1000.0 / SIZE.1 as f64),
            );
            let p = Units::Per1000.to_pixel(raw, SIZE);
            if (p.0 - x).abs() <= 2 && (p.1 - y).abs() <= 2 {
                ok_1000 += 1;
            }
        }
        assert_eq!(ok_pixel, 10, "像素模型 10 例都要 ≤2px");
        assert_eq!(ok_unit, 10, "0~1 模型 10 例都要 ≤2px");
        assert_eq!(ok_1000, 10, "0~1000 模型 10 例都要 ≤2px");
        // 单位判定的自检：0~1 坐标不会被认成像素
        let mut a = Answer::default();
        for (name, _, (bx, by)) in BLOCKS {
            let (x, y) = Units::Unit.from_pixel((bx, by), SIZE);
            a.steps.push(Step {
                color: name.to_string(),
                x,
                y,
            });
        }
        assert_eq!(units_of(&a).map(|x| x.0), Some(Units::Unit));
        let mut b = Answer::default();
        for (name, _, (bx, by)) in BLOCKS {
            b.steps.push(Step {
                color: name.to_string(),
                x: bx as f64,
                y: by as f64,
            });
        }
        assert_eq!(units_of(&b).map(|x| x.0), Some(Units::Pixel));
    }

    #[test]
    fn bad_key_and_bad_address_give_plain_words() {
        let mut bad = Fake::new("badkey");
        let r = probe(&mut bad, "https://api.example.com/v1", "vl-1", "sk-1234567890").unwrap_err();
        assert_eq!(r, Refusal::Key);
        assert!(r.text().contains("Key"));
        assert_eq!(r.field(), "key");

        let mut f = Fake::new("good");
        let r = probe(&mut f, "http://api.example.com/v1", "vl-1", "sk-1234567890").unwrap_err();
        assert!(matches!(r, Refusal::Address(_)));
        let r = probe(&mut f, "https://api.example.com/v1?api_key=sk-1234567890", "vl-1", "sk-1234567890").unwrap_err();
        assert!(matches!(r, Refusal::Address(_)));
    }

    #[test]
    fn not_tool_capable_model_is_reported_as_no_hands() {
        // 能看图答颜色，但从来只回文字、不调工具
        struct TalkOnly(Fake);
        impl Asking for TalkOnly {
            fn ask(&mut self, url: &str, model: &str, key: &str, body: &str) -> Result<(u16, String), Refusal> {
                let has_image = body.contains("\"image_url\"");
                self.0.calls += 1;
                if has_image {
                    Ok((200, answer_text("yellow, purple, black")))
                } else {
                    self.0.ask(url, model, key, body)
                }
            }
        }
        let mut t = TalkOnly(Fake::new("good"));
        let r = probe(&mut t, "https://api.example.com/v1", "vl-1", "sk-1234567890").unwrap_err();
        assert_eq!(r, Refusal::NoHands);
        assert!(r.text().contains("工具"));
    }
}
