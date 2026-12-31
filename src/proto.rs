//! proto.rs — T-030 三家协议与请求层（学 SayHand `wire/` 的做法自研，不抄代码）。
//!
//! 同一句「用户说的话 + 窗口摘要 + 截图 → 动作步骤」按服务说的语言来写、来读：
//!   * 三种协议：`responses`（OpenAI Responses，api.openai.com 说这套）、`chat`（Chat Completions，
//!     绝大多数兼容服务）、`messages`（Anthropic Messages，Claude 与兼容地址）；
//!   * 选哪套：`[model] service_api` 写明就用写的；`auto` 按地址猜（anthropic→messages，
//!     /responses→responses，api.openai.com→responses，其余 chat）；
//!   * 请求体：各有各的字段（system / instructions / messages；工具定义 act；图文按序：先文字后图）；
//!     可选参数（Responses 的 store / 两家的 parallel_tool_calls / Chat 的 stream_options /
//!     Messages 的 cache_control）被服务 400 点名拒绝时，自动去掉它再发一次（只一次），记 1 条日志；
//!   * 流式读取：按字节喂（在任何位置切开都行，中文切两半也没关系），三种协议都读成同一套事件：
//!     正文 / 思考 / 工具调用参数片段 / 结束 / 报错；
//!   * 事件再变成动作步骤：文字里写出的 JSON 步骤、原生工具调用的参数，对象一闭合就出；
//!   * 静默看门狗：12 秒没有任何新字节算超时；说过「在想」（思考片段）之后放宽到 60 秒；
//!     超时是 `Fail::Timeout`，可以重试，慢但一直有动静的流不误杀；
//!   * 报错与日志：三家错误体都读成一句人话；日志 / 报错里不出现明文 Key（已知 Key 与 `sk-…` 形状换成 `[key]`）。

#![allow(dead_code)]

use crate::wire::{ActionStep, Json, StepExtractor};
use std::time::Duration;

/// 平常多久没新字节算超时。
pub const QUIET: Duration = Duration::from_secs(12);
/// 说过「在想」（收到思考片段）之后多久没新字节算超时。
pub const QUIET_THINKING: Duration = Duration::from_secs(60);
/// Messages 必须写最多回多少 token（其余两家知道）。
pub const LONGEST: u32 = 16_000;

// ---------- 协议 ----------

/// 服务说哪套协议。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Api {
    /// OpenAI Responses（新的那套）。
    Responses,
    /// OpenAI Chat Completions（老的，兼容最广）。
    Chat,
    /// Anthropic Messages。
    Messages,
}

impl Api {
    pub const ALL: [Api; 3] = [Api::Responses, Api::Chat, Api::Messages];

    pub fn key(self) -> &'static str {
        match self {
            Api::Responses => "responses",
            Api::Chat => "chat",
            Api::Messages => "messages",
        }
    }

    pub fn from_key(s: &str) -> Option<Api> {
        match s.trim().to_lowercase().as_str() {
            "responses" => Some(Api::Responses),
            "chat" => Some(Api::Chat),
            "messages" => Some(Api::Messages),
            _ => None,
        }
    }

    /// 地址里那一段路。
    pub fn path(self) -> &'static str {
        match self {
            Api::Responses => "responses",
            Api::Chat => "chat/completions",
            Api::Messages => "messages",
        }
    }

    pub fn cn(self) -> &'static str {
        match self {
            Api::Responses => "OpenAI Responses",
            Api::Chat => "Chat Completions",
            Api::Messages => "Anthropic Messages",
        }
    }
}

/// 选协议：`configured` 写明 responses / chat / messages 就用写的；`auto`（或留空）按地址猜。
pub fn choose(written: &str, configured: &str) -> Api {
    if let Some(a) = Api::from_key(configured) {
        return a;
    }
    let w = written.trim().to_lowercase();
    let path = w.split('?').next().unwrap_or(&w).trim_end_matches('/');
    if w.contains("anthropic") || path.ends_with("/messages") {
        return Api::Messages;
    }
    if path.ends_with("/responses") {
        return Api::Responses;
    }
    if w.contains("api.openai.com") {
        return Api::Responses;
    }
    Api::Chat
}

/// 地址 → 这次请求用的完整地址（已经写着同一段路就不重复；写着别家的路就换成这家）。
pub fn endpoint(base: &str, api: Api) -> String {
    let mut b = base.trim().trim_end_matches('/').to_string();
    let low = b.to_lowercase();
    for known in ["/chat/completions", "/responses", "/messages"] {
        if low.ends_with(known) {
            b.truncate(b.len() - known.len());
            break;
        }
    }
    format!("{}/{}", b.trim_end_matches('/'), api.path())
}

// ---------- 可选参数 ----------

/// 服务可以不要的可选参数。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Extra {
    /// Responses 的 `store: false`（不存回答）。
    Store,
    /// Chat 的 `stream_options: {include_usage: true}`（流末尾报 token 数）。
    Counts,
    /// 两家的 `parallel_tool_calls: true`（允许一次给多个调用）。
    Parallel,
    /// Messages 的 `cache_control`（前缀缓存）。
    Cache,
}

impl Extra {
    /// 日志里叫的名字。
    pub fn key(self) -> &'static str {
        match self {
            Extra::Store => "store",
            Extra::Counts => "stream_options",
            Extra::Parallel => "parallel_tool_calls",
            Extra::Cache => "cache_control",
        }
    }

    /// 服务 400 的报错里是不是点了这个参数的名。
    pub fn named_in(self, error: &str) -> bool {
        let low = error.to_lowercase();
        match self {
            Extra::Store => low.contains("store"),
            Extra::Counts => low.contains("stream_options") || low.contains("include_usage"),
            Extra::Parallel => low.contains("parallel_tool"),
            Extra::Cache => low.contains("cache_control"),
        }
    }
}

/// 这家协议带哪些可选参数：默认都带；被拒过的记在 `without` 里，以后不再带。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Manner {
    pub api: Api,
    pub without: Vec<Extra>,
}

impl Manner {
    pub fn new(api: Api) -> Self {
        Self { api, without: Vec::new() }
    }

    pub fn with(&self, e: Extra) -> bool {
        !self.without.contains(&e)
    }

    /// 这套协议带的全部可选参数。
    pub fn extras(&self) -> Vec<Extra> {
        match self.api {
            Api::Responses => vec![Extra::Parallel, Extra::Store],
            Api::Chat => vec![Extra::Counts, Extra::Parallel],
            Api::Messages => vec![Extra::Cache],
        }
    }

    /// 服务 400 / 422 点名拒了某个可选参数：去掉它，交回新的一份；认不出就 None。
    pub fn yielding(&self, status: u16, error: &str) -> Option<Manner> {
        if !matches!(status, 400 | 422) {
            return None;
        }
        let e = self.extras().into_iter().find(|e| self.with(*e) && e.named_in(error))?;
        let mut next = self.clone();
        next.without.push(e);
        Some(next)
    }
}

// ---------- 请求体 ----------

/// 一次要问的事：系统提示词、用户这句话、窗口摘要、可选截图（base64 PNG）、要不要带工具。
#[derive(Clone, Debug, PartialEq)]
pub struct Question {
    pub model: String,
    pub system: String,
    pub utterance: String,
    pub summary: String,
    /// base64（不带 `data:` 前缀）的 PNG 截图。
    pub image: Option<String>,
    pub with_tools: bool,
}

fn s(v: &str) -> Json {
    Json::Str(v.to_string())
}

fn b(v: bool) -> Json {
    Json::Bool(v)
}

fn a(items: Vec<Json>) -> Json {
    Json::Arr(items)
}

fn o(items: Vec<(&str, Json)>) -> Json {
    Json::Obj(items.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

/// 工具 `act` 的 schema（三家共用一份）：一个动作步骤对象 kind / target / text。
fn params_schema() -> Json {
    o(vec![
        ("type", s("object")),
        (
            "properties",
            o(vec![
                ("kind", o(vec![("type", s("string")), ("description", s("动作名：click/invoke/set_value/toggle/type/send/delete/pay"))])),
                (
                    "target",
                    o(vec![
                        ("type", s("object")),
                        (
                            "properties",
                            o(vec![
                                ("name", o(vec![("type", s("string"))])),
                                ("automation_id", o(vec![("type", s("string"))])),
                                ("control_type", o(vec![("type", s("number"))])),
                            ]),
                        ),
                    ]),
                ),
                ("text", o(vec![("type", s("string"))])),
            ]),
        ),
        ("required", a(vec![s("kind"), s("target")])),
    ])
}

impl Question {
    pub fn new(model: &str, utterance: &str, summary: &str) -> Self {
        Self {
            model: model.to_string(),
            system: crate::wire::SYSTEM_PROMPT.to_string(),
            utterance: utterance.to_string(),
            summary: summary.to_string(),
            image: None,
            with_tools: true,
        }
    }

    pub fn with_image(mut self, b64: &str) -> Self {
        self.image = Some(b64.to_string());
        self
    }

    /// 用户这句话 + 窗口摘要（先文字，后图，顺序固定）。
    pub fn said(&self) -> String {
        format!("用户：{}\n窗口快照摘要：{}", self.utterance, self.summary)
    }

    /// 按这家协议写出请求体（一行 JSON 文本）。
    pub fn body(&self, api: Api, m: &Manner) -> String {
        match api {
            Api::Responses => self.responses(m),
            Api::Chat => self.chat(m),
            Api::Messages => self.messages(m),
        }
    }

    fn chat(&self, m: &Manner) -> String {
        let mut parts = vec![o(vec![("type", s("text")), ("text", s(&self.said()))])];
        if let Some(b64) = &self.image {
            parts.push(o(vec![
                ("type", s("image_url")),
                ("image_url", o(vec![("url", s(&format!("data:image/png;base64,{b64}")))])),
            ]));
        }
        let msgs = vec![
            o(vec![("role", s("system")), ("content", s(&self.system))]),
            o(vec![("role", s("user")), ("content", Json::Arr(parts))]),
        ];
        let mut items: Vec<(String, Json)> = vec![("model".into(), s(&self.model)), ("stream".into(), b(true))];
        if m.with(Extra::Counts) {
            items.push(("stream_options".into(), o(vec![("include_usage", b(true))])));
        }
        items.push(("messages".into(), Json::Arr(msgs)));
        if self.with_tools {
            items.push((
                "tools".into(),
                a(vec![o(vec![
                    ("type", s("function")),
                    (
                        "function",
                        o(vec![
                            ("name", s("act")),
                            ("description", s("执行一串桌面动作步骤")),
                            ("parameters", params_schema()),
                        ]),
                    ),
                ])]),
            ));
        }
        if m.with(Extra::Parallel) {
            items.push(("parallel_tool_calls".into(), b(true)));
        }
        Json::Obj(items).render()
    }

    fn responses(&self, m: &Manner) -> String {
        let mut content = vec![o(vec![("type", s("input_text")), ("text", s(&self.said()))])];
        if let Some(b64) = &self.image {
            content.push(o(vec![
                ("type", s("input_image")),
                ("image_url", s(&format!("data:image/png;base64,{b64}"))),
            ]));
        }
        let input = vec![o(vec![
            ("type", s("message")),
            ("role", s("user")),
            ("content", Json::Arr(content)),
        ])];
        let mut items: Vec<(String, Json)> = vec![("model".into(), s(&self.model)), ("stream".into(), b(true))];
        if !self.system.is_empty() {
            items.push(("instructions".into(), s(&self.system)));
        }
        items.push(("input".into(), Json::Arr(input)));
        if self.with_tools {
            items.push((
                "tools".into(),
                a(vec![o(vec![
                    ("type", s("function")),
                    ("name", s("act")),
                    ("description", s("执行一串桌面动作步骤")),
                    ("parameters", params_schema()),
                    ("strict", b(false)),
                ])]),
            ));
        }
        if m.with(Extra::Parallel) {
            items.push(("parallel_tool_calls".into(), b(true)));
        }
        if m.with(Extra::Store) {
            items.push(("store".into(), b(false)));
        }
        Json::Obj(items).render()
    }

    fn messages(&self, m: &Manner) -> String {
        let mut items: Vec<(String, Json)> = vec![
            ("model".into(), s(&self.model)),
            ("max_tokens".into(), Json::Num(LONGEST as f64)),
            ("stream".into(), b(true)),
        ];
        if !self.system.is_empty() {
            if m.with(Extra::Cache) {
                items.push((
                    "system".into(),
                    a(vec![o(vec![
                        ("type", s("text")),
                        ("text", s(&self.system)),
                        ("cache_control", o(vec![("type", s("ephemeral"))])),
                    ])]),
                ));
            } else {
                items.push(("system".into(), s(&self.system)));
            }
        }
        if self.with_tools {
            items.push((
                "tools".into(),
                a(vec![o(vec![
                    ("name", s("act")),
                    ("description", s("执行一串桌面动作步骤")),
                    ("input_schema", params_schema()),
                ])]),
            ));
        }
        let mut content = vec![o(vec![("type", s("text")), ("text", s(&self.said()))])];
        if let Some(b64) = &self.image {
            content.push(o(vec![
                ("type", s("image")),
                (
                    "source",
                    o(vec![
                        ("type", s("base64")),
                        ("media_type", s("image/png")),
                        ("data", s(b64)),
                    ]),
                ),
            ]));
        }
        items.push((
            "messages".into(),
            a(vec![o(vec![("role", s("user")), ("content", Json::Arr(content))])]),
        ));
        Json::Obj(items).render()
    }
}

// ---------- 错误体 ----------

/// 把三家的错误体读成一句人话（网页 / 空 / 非 JSON 也照常说清楚）。
pub fn error_text(api: Api, status: u16, body: &str) -> String {
    let raw = body.trim();
    if raw.is_empty() {
        return format!("HTTP {status}：服务没给原因");
    }
    let low = raw.to_lowercase();
    if low.starts_with("<!doctype") || low.starts_with("<html") || low.contains("<body") {
        return format!("HTTP {status}：服务返回了一个网页（地址或模型名可能不对）");
    }
    let msg = Json::parse(raw)
        .ok()
        .and_then(|j| error_of(api, &j))
        .unwrap_or_else(|| raw.chars().take(200).collect());
    let msg = msg.trim();
    if msg.is_empty() {
        format!("HTTP {status}：服务没给原因")
    } else {
        format!("HTTP {status}：{msg}")
    }
}

fn error_of(_api: Api, j: &Json) -> Option<String> {
    if let Some(e) = j.get("error") {
        match e {
            Json::Str(t) => return Some(t.clone()),
            Json::Obj(_) => {
                if let Some(m) = e.get("message").and_then(|v| v.as_str()) {
                    return Some(m.to_string());
                }
                if let Some(t) = e.get("type").and_then(|v| v.as_str()) {
                    return Some(t.to_string());
                }
            }
            _ => {}
        }
    }
    if let Some(m) = j.get("message").and_then(|v| v.as_str()) {
        return Some(m.to_string());
    }
    j.get("detail").and_then(|v| v.as_str()).map(str::to_string)
}

/// 日志与报错里不出现明文 Key：已知 Key 原样换掉，`sk-…` 形状也换掉。
pub fn redact(text: &str, key: Option<&str>) -> String {
    let t = match key.map(str::trim).filter(|k| !k.is_empty()) {
        Some(k) => text.replace(k, "[key]"),
        None => text.to_string(),
    };
    crate::key::mask(&t)
}

/// 发一次请求（可选参数被 400 / 422 点名拒绝：去掉它再发一次，只一次）：
/// 走成返回 `ok` 的结果；走不成返回一句人话。被拒重发时记 1 条日志，失败时记 1 条日志，都不带 Key。
pub fn ask<T>(
    manner: &mut Manner,
    key: Option<&str>,
    log: &mut dyn FnMut(&str),
    mut post: impl FnMut(&Manner) -> (u16, String),
    mut ok: impl FnMut(&str) -> Result<T, String>,
) -> Result<T, String> {
    let api = manner.api;
    let mut tried = 0;
    loop {
        let (status, body) = post(manner);
        if (200..300).contains(&status) {
            return ok(&body).map_err(|e| redact(&e, key));
        }
        let plain = redact(&error_text(api, status, &body), key);
        if matches!(status, 400 | 422) && tried < 1 {
            if let Some(next) = manner.yielding(status, &body) {
                let dropped: Vec<&str> = manner
                    .extras()
                    .into_iter()
                    .filter(|e| manner.with(*e) && !next.with(*e))
                    .map(|e| e.key())
                    .collect();
                log(&redact(
                    &format!("ask api={} status={} dropped={} action=retry-without", api.key(), status, dropped.join(",")),
                    key,
                ));
                *manner = next;
                tried += 1;
                continue;
            }
        }
        log(&redact(&format!("ask api={} status={} error={}", api.key(), status, plain), key));
        return Err(plain);
    }
}

// ---------- 流式读取 ----------

/// 一条流里读出来的事（三家都读成这一套）。
#[derive(Clone, Debug, PartialEq)]
pub enum Ev {
    /// 正文片段。
    Text(String),
    /// 思考片段（收到它就说明「在想」，静默超时放宽到 60 秒）。
    Think(String),
    /// 工具调用参数片段（同一个 index 是同一个调用；id / name 只在知道时带一下）。
    Call { index: usize, id: Option<String>, name: Option<String>, args: String },
    /// 这次回答完了。
    Done,
    /// 服务报错（或拒答 / 超长截断）。
    Error(String),
}

/// 按字节读一条流：可以在任何字节处切开喂（中文字被切成两半也照常拼回来）。
pub struct Reader {
    api: Api,
    buf: Vec<u8>,
    done: bool,
    items: Vec<(String, usize)>,
    next_index: usize,
    deltas: Vec<String>,
    texted: bool,
    called: bool,
    pub error: Option<String>,
}

impl Reader {
    pub fn new(api: Api) -> Self {
        Self {
            api,
            buf: Vec::new(),
            done: false,
            items: Vec::new(),
            next_index: 0,
            deltas: Vec::new(),
            texted: false,
            called: false,
            error: None,
        }
    }

    pub fn api(&self) -> Api {
        self.api
    }

    /// 喂一段字节，吐出这次能读出来的事件。
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<Ev> {
        self.buf.extend_from_slice(bytes);
        let mut out = Vec::new();
        while let Some(pos) = self.buf.iter().position(|&c| c == b'\n') {
            let line: Vec<u8> = self.buf.drain(..=pos).collect();
            self.line(&line, &mut out);
        }
        out
    }

    /// 流到头了：把最后半行也处理掉；还没说「完」就补一个 Done（有报错就不补）。
    pub fn finish(&mut self) -> Vec<Ev> {
        let mut out = Vec::new();
        if !self.buf.is_empty() {
            let rest = std::mem::take(&mut self.buf);
            self.line(&rest, &mut out);
        }
        if !self.done && self.error.is_none() {
            self.done = true;
            out.push(Ev::Done);
        }
        out
    }

    fn index_of(&mut self, item_id: &str) -> usize {
        if let Some((_, i)) = self.items.iter().find(|(id, _)| id == item_id) {
            return *i;
        }
        let i = self.next_index;
        self.next_index += 1;
        self.items.push((item_id.to_string(), i));
        i
    }

    fn line(&mut self, raw: &[u8], out: &mut Vec<Ev>) {
        let text = String::from_utf8_lossy(raw);
        let line = text.trim();
        if line.is_empty() || line.starts_with(':') || line.starts_with("event:") || line.starts_with("id:") || line.starts_with("retry:") {
            return;
        }
        let payload = match line.strip_prefix("data:") {
            Some(p) => p.trim(),
            None => {
                if line.starts_with('{') {
                    line
                } else {
                    return;
                }
            }
        };
        if payload == "[DONE]" {
            if !self.done {
                self.done = true;
                out.push(Ev::Done);
            }
            return;
        }
        // 坏一行不打断整条流
        let Ok(j) = Json::parse(payload) else { return };
        match self.api {
            Api::Chat => self.chat_ev(&j, out),
            Api::Responses => self.responses_ev(&j, out),
            Api::Messages => self.messages_ev(&j, out),
        }
    }

    fn push_text(&mut self, t: &str, out: &mut Vec<Ev>) {
        if !t.is_empty() {
            self.texted = true;
            out.push(Ev::Text(t.to_string()));
        }
    }

    fn push_call(&mut self, index: usize, id: Option<String>, name: Option<String>, args: String, out: &mut Vec<Ev>) {
        if !args.is_empty() {
            self.called = true;
        }
        if id.is_some() || name.is_some() || !args.is_empty() {
            if name.is_some() || id.is_some() {
                self.called = true;
            }
            out.push(Ev::Call { index, id, name, args });
        }
    }

    fn finish_once(&mut self, out: &mut Vec<Ev>) {
        if !self.done {
            self.done = true;
            out.push(Ev::Done);
        }
    }

    fn chat_ev(&mut self, j: &Json, out: &mut Vec<Ev>) {
        if let Some(e) = j.get("error") {
            let msg = e
                .get("message")
                .and_then(|v| v.as_str())
                .or_else(|| e.as_str())
                .unwrap_or("service error")
                .to_string();
            self.error = Some(msg.clone());
            out.push(Ev::Error(msg));
            return;
        }
        let Some(choice) = j.get("choices").and_then(|c| c.as_arr()).and_then(|x| x.first()) else { return };
        if let Some(delta) = choice.get("delta") {
            if let Some(t) = delta.get("content").and_then(|v| v.as_str()) {
                let t = t.to_string();
                self.push_text(&t, out);
            }
            for k in ["reasoning_content", "reasoning"] {
                if let Some(t) = delta.get(k).and_then(|v| v.as_str()).filter(|t| !t.is_empty()) {
                    out.push(Ev::Think(t.to_string()));
                }
            }
            if let Some(tcs) = delta.get("tool_calls").and_then(|v| v.as_arr()) {
                for tc in tcs {
                    let index = tc.get("index").and_then(|v| v.as_f64()).unwrap_or(0.0).max(0.0) as usize;
                    let id = tc.get("id").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).map(str::to_string);
                    let f = tc.get("function");
                    let name = f.and_then(|f| f.get("name")).and_then(|v| v.as_str()).filter(|s| !s.is_empty()).map(str::to_string);
                    let args = f.and_then(|f| f.get("arguments")).and_then(|v| v.as_str()).unwrap_or("").to_string();
                    self.push_call(index, id, name, args, out);
                }
            }
        }
        if choice.get("finish_reason").and_then(|v| v.as_str()).is_some_and(|f| !f.is_empty()) {
            self.finish_once(out);
        }
    }

    fn responses_ev(&mut self, j: &Json, out: &mut Vec<Ev>) {
        let kind = j.get("type").and_then(|v| v.as_str()).unwrap_or("");
        match kind {
            "response.output_text.delta" => {
                if let Some(t) = j.get("delta").and_then(|v| v.as_str()) {
                    let t = t.to_string();
                    self.push_text(&t, out);
                }
            }
            "response.reasoning_text.delta" | "response.reasoning_summary_text.delta" => {
                if let Some(t) = j.get("delta").and_then(|v| v.as_str()).filter(|t| !t.is_empty()) {
                    out.push(Ev::Think(t.to_string()));
                }
            }
            "response.output_item.added" => {
                let item = j.get("item");
                if item.and_then(|i| i.get("type")).and_then(|v| v.as_str()) == Some("function_call") {
                    let item_id = item.and_then(|i| i.get("id")).and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let idx = self.next_index;
                    self.next_index += 1;
                    if !item_id.is_empty() {
                        self.items.push((item_id.clone(), idx));
                    }
                    let id = item
                        .and_then(|i| i.get("call_id"))
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .or(if item_id.is_empty() { None } else { Some(item_id) });
                    let name = item.and_then(|i| i.get("name")).and_then(|v| v.as_str()).map(str::to_string);
                    self.push_call(idx, id, name, String::new(), out);
                }
            }
            "response.function_call_arguments.delta" => {
                if let Some(item_id) = j.get("item_id").and_then(|v| v.as_str()) {
                    let idx = self.index_of(item_id);
                    let d = j.get("delta").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    if !d.is_empty() {
                        if !self.deltas.iter().any(|x| x == item_id) {
                            self.deltas.push(item_id.to_string());
                        }
                        self.push_call(idx, None, None, d, out);
                    }
                }
            }
            "response.function_call_arguments.done" => {
                // 有的服务不发片段，只在 .done 里给整段参数
                if let Some(item_id) = j.get("item_id").and_then(|v| v.as_str()) {
                    if !self.deltas.iter().any(|x| x == item_id) {
                        let idx = self.index_of(item_id);
                        let args = j.get("arguments").and_then(|v| v.as_str()).unwrap_or("").to_string();
                        self.push_call(idx, None, None, args, out);
                    }
                }
            }
            "response.completed" | "response.incomplete" | "response.failed" => {
                let r = j.get("response");
                self.responses_final(kind, r, out);
                if kind != "response.completed" {
                    let why = r
                        .and_then(|r| {
                            r.get("error")
                                .and_then(|e| e.get("message").and_then(|v| v.as_str()).or_else(|| e.as_str()))
                                .or_else(|| {
                                    r.get("incomplete_details")
                                        .and_then(|d| d.get("reason"))
                                        .and_then(|v| v.as_str())
                                })
                        })
                        .map(str::to_string)
                        .unwrap_or_else(|| kind.to_string());
                    self.error = Some(why.clone());
                    out.push(Ev::Error(why));
                }
                self.finish_once(out);
            }
            "error" => {
                let msg = j
                    .get("message")
                    .and_then(|v| v.as_str())
                    .or_else(|| j.get("error").and_then(|e| e.get("message")).and_then(|v| v.as_str()))
                    .unwrap_or("服务报错")
                    .to_string();
                self.error = Some(msg.clone());
                out.push(Ev::Error(msg));
            }
            _ => {}
        }
    }

    /// `response.completed` 里那份完整的 output：没发过流式片段的，从这里补出来。
    fn responses_final(&mut self, _kind: &str, r: Option<&Json>, out: &mut Vec<Ev>) {
        let Some(output) = r.and_then(|r| r.get("output")).and_then(|x| x.as_arr()) else { return };
        let mut idx = self.next_index;
        for item in output {
            match item.get("type").and_then(|v| v.as_str()).unwrap_or("") {
                "message" => {
                    if self.texted {
                        continue;
                    }
                    if let Some(content) = item.get("content").and_then(|c| c.as_arr()) {
                        for p in content {
                            if let Some(t) = p.get("text").and_then(|v| v.as_str()).filter(|t| !t.is_empty()) {
                                self.texted = true;
                                out.push(Ev::Text(t.to_string()));
                            }
                        }
                    }
                }
                "function_call" => {
                    if self.called {
                        continue;
                    }
                    let id = item
                        .get("call_id")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let name = item.get("name").and_then(|v| v.as_str()).map(str::to_string);
                    let args = item.get("arguments").and_then(|v| v.as_str()).unwrap_or("{}").to_string();
                    let i = idx;
                    idx += 1;
                    self.called = true;
                    out.push(Ev::Call { index: i, id, name, args });
                }
                _ => {}
            }
        }
        if idx > self.next_index {
            self.next_index = idx;
        }
    }

    fn messages_ev(&mut self, j: &Json, out: &mut Vec<Ev>) {
        let kind = j.get("type").and_then(|v| v.as_str()).unwrap_or("");
        match kind {
            "content_block_start" => {
                let idx = j.get("index").and_then(|v| v.as_f64()).unwrap_or(0.0).max(0.0) as usize;
                let b = j.get("content_block");
                if b.and_then(|b| b.get("type")).and_then(|v| v.as_str()) == Some("tool_use") {
                    let id = b.and_then(|b| b.get("id")).and_then(|v| v.as_str()).map(str::to_string);
                    let name = b.and_then(|b| b.get("name")).and_then(|v| v.as_str()).map(str::to_string);
                    self.push_call(idx, id, name, String::new(), out);
                }
            }
            "content_block_delta" => {
                let idx = j.get("index").and_then(|v| v.as_f64()).unwrap_or(0.0).max(0.0) as usize;
                let d = j.get("delta");
                match d.and_then(|d| d.get("type")).and_then(|v| v.as_str()).unwrap_or("") {
                    "text_delta" => {
                        if let Some(t) = d.and_then(|d| d.get("text")).and_then(|v| v.as_str()) {
                            let t = t.to_string();
                            self.push_text(&t, out);
                        }
                    }
                    "thinking_delta" => {
                        if let Some(t) = d.and_then(|d| d.get("thinking")).and_then(|v| v.as_str()).filter(|t| !t.is_empty()) {
                            out.push(Ev::Think(t.to_string()));
                        }
                    }
                    "input_json_delta" => {
                        if let Some(t) = d.and_then(|d| d.get("partial_json")).and_then(|v| v.as_str()) {
                            let t = t.to_string();
                            self.push_call(idx, None, None, t, out);
                        }
                    }
                    _ => {}
                }
            }
            "message_delta" => {
                let stop = j.get("delta").and_then(|d| d.get("stop_reason")).and_then(|v| v.as_str()).unwrap_or("");
                if matches!(stop, "refusal" | "error") {
                    let m = format!("模型拒答（{stop}）");
                    self.error = Some(m.clone());
                    out.push(Ev::Error(m));
                }
            }
            "message_stop" => self.finish_once(out),
            "error" => {
                let msg = j
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(|v| v.as_str())
                    .or_else(|| j.get("message").and_then(|v| v.as_str()))
                    .unwrap_or("服务报错")
                    .to_string();
                self.error = Some(msg.clone());
                out.push(Ev::Error(msg));
            }
            _ => {}
        }
    }
}

/// 把事件流变成动作步骤：文字里写出的 JSON 步骤、原生工具调用的参数，对象一闭合就出。
pub struct Steps {
    text: StepExtractor,
    calls: Vec<(usize, StepExtractor)>,
    pub text_out: String,
    pub done: bool,
    pub error: Option<String>,
}

impl Steps {
    pub fn new() -> Self {
        Self { text: StepExtractor::new(), calls: Vec::new(), text_out: String::new(), done: false, error: None }
    }

    pub fn on(&mut self, ev: &Ev) -> Vec<ActionStep> {
        match ev {
            Ev::Text(t) => {
                self.text_out.push_str(t);
                self.text.push(t)
            }
            Ev::Call { index, args, .. } => {
                if args.is_empty() {
                    return Vec::new();
                }
                if !self.calls.iter().any(|(i, _)| i == index) {
                    self.calls.push((*index, StepExtractor::new()));
                }
                self.calls.iter_mut().find(|(i, _)| i == index).unwrap().1.push(args)
            }
            Ev::Done => {
                self.done = true;
                self.text.finish();
                Vec::new()
            }
            Ev::Error(m) => {
                self.error.get_or_insert_with(|| m.clone());
                Vec::new()
            }
            Ev::Think(_) => Vec::new(),
        }
    }

    pub fn finish(&mut self) -> Vec<ActionStep> {
        self.done = true;
        self.text.finish();
        Vec::new()
    }
}

/// 一口气读完一整条字节流：返回（动作步骤，读到的事件，报错）。
pub fn read_all(api: Api, bytes: &[u8]) -> (Vec<ActionStep>, Vec<Ev>, Option<String>) {
    let mut r = Reader::new(api);
    let mut st = Steps::new();
    let mut steps = Vec::new();
    let mut evs = Vec::new();
    for ev in r.feed(bytes) {
        steps.extend(st.on(&ev));
        evs.push(ev);
    }
    for ev in r.finish() {
        steps.extend(st.on(&ev));
        evs.push(ev);
    }
    steps.extend(st.finish());
    (steps, evs, r.error.or(st.error))
}

// ---------- 静默超时与重试 ----------

/// 静默看门狗：多久没新字节算超时。
#[derive(Clone, Debug)]
pub struct Quiet {
    last_ms: u64,
    thinking: bool,
    quiet_ms: u64,
    think_ms: u64,
}

impl Quiet {
    pub fn new(now_ms: u64) -> Self {
        Self::with_limits(now_ms, QUIET.as_millis() as u64, QUIET_THINKING.as_millis() as u64)
    }

    /// 带自定义时限（[steady] quiet_ms / quiet_think_ms 用；默认 12 秒 / 60 秒）。
    pub fn with_limits(now_ms: u64, quiet_ms: u64, think_ms: u64) -> Self {
        Self { last_ms: now_ms, thinking: false, quiet_ms, think_ms }
    }

    pub fn limit_ms(&self) -> u64 {
        if self.thinking {
            self.think_ms
        } else {
            self.quiet_ms
        }
    }

    pub fn thinking(&self) -> bool {
        self.thinking
    }

    /// 有动静：更新静默起点；`ev` 为刚收到的事件（None = 只来了字节 / 心跳注释）。
    pub fn note(&mut self, now_ms: u64, ev: Option<&Ev>) {
        self.last_ms = now_ms;
        if matches!(ev, Some(Ev::Think(_))) {
            self.thinking = true;
        }
    }

    /// 收到思考片段：说明“在想”，静默时限放宽，并刷新静默起点。
    pub fn note_think(&mut self, now_ms: u64) {
        self.last_ms = now_ms;
        self.thinking = true;
    }

    /// 到这一刻还没新字节、且已经过了时限？
    pub fn expired(&self, now_ms: u64) -> bool {
        now_ms.saturating_sub(self.last_ms) >= self.limit_ms()
    }

    /// 离超时还有多久（毫秒，至少 0）。
    pub fn remaining_ms(&self, now_ms: u64) -> u64 {
        self.limit_ms().saturating_sub(now_ms.saturating_sub(self.last_ms))
    }
}

/// 一次尝试的结果：超时（可以重试）或别的错（不重试）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fail {
    Timeout,
    Other(String),
}

/// 超时就再试，最多 `tries` 次（含第一次）；别的错直接返回。每次超时记 1 条日志。
pub fn retry_timeout<T>(
    tries: usize,
    log: &mut dyn FnMut(&str),
    mut one: impl FnMut(usize) -> Result<T, Fail>,
) -> Result<T, Fail> {
    let tries = tries.max(1);
    let mut last = Fail::Other("没试".into());
    for i in 1..=tries {
        match one(i) {
            Ok(v) => return Ok(v),
            Err(Fail::Timeout) => {
                log(&format!("timeout attempt={i} tries={tries} action={}", if i < tries { "retry" } else { "give-up" }));
                last = Fail::Timeout;
            }
            Err(e) => return Err(e),
        }
    }
    Err(last)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gate::ActionKind;

    fn step_json(kind: &str, name: &str, text: Option<&str>) -> String {
        match text {
            Some(t) => format!("{{\"kind\":\"{kind}\",\"target\":{{\"name\":\"{name}\"}},\"text\":\"{t}\"}}"),
            None => format!("{{\"kind\":\"{kind}\",\"target\":{{\"name\":\"{name}\"}}}}"),
        }
    }

    /// 把一段文字按 `n` 个字符切成几段（不切坏中文）。
    fn chunks_of(text: &str, n: usize) -> Vec<String> {
        let chars: Vec<char> = text.chars().collect();
        chars.chunks(n).map(|c| c.iter().collect::<String>()).collect()
    }

    /// 把一段完整流按每 `n` 字节切开喂，返回动作步骤。
    fn read_in_chunks(api: Api, bytes: &[u8], n: usize) -> Vec<ActionStep> {
        let mut r = Reader::new(api);
        let mut st = Steps::new();
        let mut steps = Vec::new();
        for chunk in bytes.chunks(n) {
            for ev in r.feed(chunk) {
                steps.extend(st.on(&ev));
            }
        }
        for ev in r.finish() {
            steps.extend(st.on(&ev));
        }
        steps.extend(st.finish());
        steps
    }

    /// 一条 Responses 流：正文片段 + 结束。
    fn responses_text_stream(text: &str) -> Vec<u8> {
        let mut out = String::new();
        for piece in chunks_of(text, 5) {
            out.push_str(&format!("event: response.output_text.delta\ndata: {}\n\n", o(vec![("type", s("response.output_text.delta")), ("delta", s(&piece))]).render()));
        }
        out.push_str(&format!(
            "event: response.completed\ndata: {}\n\n",
            o(vec![("type", s("response.completed")), ("response", o(vec![("id", s("r1")), ("status", s("completed")), ("output", a(vec![]))]))]).render()
        ));
        out.into_bytes()
    }

    /// 一条 Responses 流：原生工具调用（先 added，再参数片段，再 completed 带完整 output）。
    fn responses_call_stream(args: &str) -> Vec<u8> {
        let mut out = String::new();
        out.push_str(&format!(
            "event: response.output_item.added\ndata: {}\n\n",
            o(vec![
                ("type", s("response.output_item.added")),
                ("item", o(vec![("type", s("function_call")), ("id", s("fc_1")), ("call_id", s("call_1")), ("name", s("act"))]))
            ])
            .render()
        ));
        for piece in chunks_of(args, 4) {
            out.push_str(&format!(
                "data: {}\n\n",
                o(vec![
                    ("type", s("response.function_call_arguments.delta")),
                    ("item_id", s("fc_1")),
                    ("delta", s(&piece))
                ])
                .render()
            ));
        }
        out.push_str(&format!(
            "data: {}\n\n",
            o(vec![
                ("type", s("response.completed")),
                (
                    "response",
                    o(vec![
                        ("id", s("r1")),
                        ("status", s("completed")),
                        ("output", a(vec![o(vec![
                            ("type", s("function_call")),
                            ("id", s("fc_1")),
                            ("call_id", s("call_1")),
                            ("name", s("act")),
                            ("arguments", s(args))
                        ])]))
                    ])
                )
            ])
            .render()
        ));
        out.into_bytes()
    }

    /// 一条 Chat 流：正文片段 + finish_reason + [DONE]。
    fn chat_text_stream(text: &str) -> Vec<u8> {
        let mut out = String::new();
        for piece in chunks_of(text, 5) {
            out.push_str(&format!(
                "data: {}\n\n",
                o(vec![
                    ("id", s("c1")),
                    ("choices", a(vec![o(vec![("index", Json::Num(0.0)), ("delta", o(vec![("content", s(&piece))])), ("finish_reason", Json::Null)])]))
                ])
                .render()
            ));
        }
        out.push_str(&format!(
            "data: {}\n\n",
            o(vec![("id", s("c1")), ("choices", a(vec![o(vec![("index", Json::Num(0.0)), ("delta", o(vec![])), ("finish_reason", s("stop"))])]))]).render()
        ));
        out.push_str("data: [DONE]\n\n");
        out.into_bytes()
    }

    /// 一条 Chat 流：tool_calls 参数片段。
    fn chat_call_stream(args: &str) -> Vec<u8> {
        let mut out = String::new();
        for (i, piece) in chunks_of(args, 4).into_iter().enumerate() {
            let function = if i == 0 {
                o(vec![("name", s("act")), ("arguments", s(&piece))])
            } else {
                o(vec![("arguments", s(&piece))])
            };
            let tc = o(vec![
                ("index", Json::Num(0.0)),
                ("id", if i == 0 { s("call_9") } else { Json::Null }),
                ("type", s("function")),
                ("function", function),
            ]);
            out.push_str(&format!(
                "data: {}\n\n",
                o(vec![
                    ("id", s("c2")),
                    (
                        "choices",
                        a(vec![o(vec![
                            ("index", Json::Num(0.0)),
                            ("delta", o(vec![("tool_calls", a(vec![tc]))])),
                            ("finish_reason", Json::Null)
                        ])])
                    )
                ])
                .render()
            ));
        }
        out.push_str(&format!(
            "data: {}\n\n",
            o(vec![
                ("id", s("c2")),
                ("choices", a(vec![o(vec![
                    ("index", Json::Num(0.0)),
                    ("delta", o(vec![])),
                    ("finish_reason", s("tool_calls"))
                ])]))
            ])
            .render()
        ));
        out.push_str("data: [DONE]\n\n");
        out.into_bytes()
    }

    /// 一条 Messages 流：text_delta。
    fn messages_text_stream(text: &str) -> Vec<u8> {
        let mut out = String::new();
        out.push_str(&format!(
            "event: content_block_start\ndata: {}\n\n",
            o(vec![("type", s("content_block_start")), ("index", Json::Num(0.0)), ("content_block", o(vec![("type", s("text")), ("text", s(""))]))]).render()
        ));
        for piece in chunks_of(text, 5) {
            out.push_str(&format!(
                "event: content_block_delta\ndata: {}\n\n",
                o(vec![("type", s("content_block_delta")), ("index", Json::Num(0.0)), ("delta", o(vec![("type", s("text_delta")), ("text", s(&piece))]))]).render()
            ));
        }
        out.push_str("event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n");
        out.push_str("event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n");
        out.into_bytes()
    }

    /// 一条 Messages 流：tool_use + input_json_delta。
    fn messages_call_stream(args: &str) -> Vec<u8> {
        let mut out = String::new();
        out.push_str(&format!(
            "event: content_block_start\ndata: {}\n\n",
            o(vec![("type", s("content_block_start")), ("index", Json::Num(0.0)), ("content_block", o(vec![("type", s("tool_use")), ("id", s("tu_1")), ("name", s("act")), ("input", o(vec![]))]))]).render()
        ));
        for piece in chunks_of(args, 4) {
            out.push_str(&format!(
                "event: content_block_delta\ndata: {}\n\n",
                o(vec![("type", s("content_block_delta")), ("index", Json::Num(0.0)), ("delta", o(vec![("type", s("input_json_delta")), ("partial_json", s(&piece))]))]).render()
            ));
        }
        out.push_str("event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n");
        out.push_str("event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n");
        out.into_bytes()
    }

    // ---- 选中协议 ----

    #[test]
    fn protocol_choice_3_of_3_and_auto_rules() {
        // 写明哪套就是哪套（3/3）
        assert_eq!(choose("https://anything.example/v1", "responses"), Api::Responses);
        assert_eq!(choose("https://anything.example/v1", "chat"), Api::Chat);
        assert_eq!(choose("https://anything.example/v1", "messages"), Api::Messages);
        // auto / 留空时按地址猜
        assert_eq!(choose("https://api.openai.com/v1", "auto"), Api::Responses);
        assert_eq!(choose("https://api.anthropic.com/v1", ""), Api::Messages);
        assert_eq!(choose("https://dashscope.aliyuncs.com/compatible-mode/v1", "auto"), Api::Chat);
        assert_eq!(choose("https://x.example/v1/responses", "auto"), Api::Responses);
        assert_eq!(choose("https://x.example/v1/messages", "auto"), Api::Messages);
        // 地址拼装：不重复写段，写着别家的段换成这家的
        assert_eq!(endpoint("https://x.example/v1", Api::Chat), "https://x.example/v1/chat/completions");
        assert_eq!(endpoint("https://x.example/v1/", Api::Responses), "https://x.example/v1/responses");
        assert_eq!(endpoint("https://x.example/v1/messages", Api::Chat), "https://x.example/v1/chat/completions");
        assert_eq!(endpoint("https://x.example/v1/responses", Api::Responses), "https://x.example/v1/responses");
    }

    // ---- 三个假服务，各 2 例：请求体字段 + 流式解析 6/6 ----

    /// 假服务：收下请求体，按这家协议检查字段，再回一条流。
    fn check_body(api: Api, j: &Json, q: &Question) {
        assert_eq!(j.get("model").and_then(|v| v.as_str()), Some(q.model.as_str()));
        assert_eq!(j.get("stream").and_then(|v| v.as_bool()), Some(true));
        let said = q.said();
        match api {
            Api::Chat => {
                let msgs = j.get("messages").and_then(|v| v.as_arr()).expect("chat 要有 messages");
                assert_eq!(msgs.len(), 2);
                assert_eq!(msgs[0].get("role").and_then(|v| v.as_str()), Some("system"));
                assert_eq!(msgs[0].get("content").and_then(|v| v.as_str()), Some(q.system.as_str()));
                let parts = msgs[1].get("content").and_then(|v| v.as_arr()).expect("user content 数组");
                assert_eq!(parts[0].get("type").and_then(|v| v.as_str()), Some("text"));
                assert_eq!(parts[0].get("text").and_then(|v| v.as_str()), Some(said.as_str()));
                assert_eq!(parts[1].get("type").and_then(|v| v.as_str()), Some("image_url"));
                assert!(parts[1].get("image_url").and_then(|v| v.get("url")).and_then(|v| v.as_str()).is_some_and(|u| u.starts_with("data:image/png;base64,")));
                let tools = j.get("tools").and_then(|v| v.as_arr()).expect("tools");
                assert_eq!(tools[0].get("type").and_then(|v| v.as_str()), Some("function"));
                let f = tools[0].get("function").expect("function 字段");
                assert_eq!(f.get("name").and_then(|v| v.as_str()), Some("act"));
                assert_eq!(f.get("parameters").and_then(|p| p.get("type")).and_then(|v| v.as_str()), Some("object"));
                assert!(j.get("stream_options").is_some(), "默认带 stream_options");
            }
            Api::Responses => {
                assert_eq!(j.get("instructions").and_then(|v| v.as_str()), Some(q.system.as_str()));
                let input = j.get("input").and_then(|v| v.as_arr()).expect("input 数组");
                let c = input[0].get("content").and_then(|v| v.as_arr()).expect("input content");
                assert_eq!(c[0].get("type").and_then(|v| v.as_str()), Some("input_text"));
                assert_eq!(c[0].get("text").and_then(|v| v.as_str()), Some(said.as_str()));
                assert_eq!(c[1].get("type").and_then(|v| v.as_str()), Some("input_image"));
                assert!(c[1].get("image_url").and_then(|v| v.as_str()).is_some_and(|u| u.starts_with("data:image/png;base64,")));
                let tools = j.get("tools").and_then(|v| v.as_arr()).expect("tools");
                assert_eq!(tools[0].get("type").and_then(|v| v.as_str()), Some("function"));
                assert_eq!(tools[0].get("name").and_then(|v| v.as_str()), Some("act"));
                assert!(tools[0].get("parameters").is_some() && tools[0].get("strict").and_then(|v| v.as_bool()) == Some(false));
                assert_eq!(j.get("store").and_then(|v| v.as_bool()), Some(false));
                assert!(j.get("messages").is_none(), "Responses 不该带 messages");
            }
            Api::Messages => {
                assert_eq!(j.get("max_tokens").and_then(|v| v.as_f64()), Some(LONGEST as f64));
                let sys = j.get("system").expect("system");
                // 默认带 cache_control：system 是块数组
                let blocks = sys.as_arr().expect("system 块数组");
                assert_eq!(blocks[0].get("text").and_then(|v| v.as_str()), Some(q.system.as_str()));
                assert_eq!(blocks[0].get("cache_control").and_then(|c| c.get("type")).and_then(|v| v.as_str()), Some("ephemeral"));
                let tools = j.get("tools").and_then(|v| v.as_arr()).expect("tools");
                assert_eq!(tools[0].get("name").and_then(|v| v.as_str()), Some("act"));
                assert_eq!(tools[0].get("input_schema").and_then(|p| p.get("type")).and_then(|v| v.as_str()), Some("object"));
                let msgs = j.get("messages").and_then(|v| v.as_arr()).expect("messages");
                let c = msgs[0].get("content").and_then(|v| v.as_arr()).expect("content");
                assert_eq!(c[0].get("type").and_then(|v| v.as_str()), Some("text"));
                assert_eq!(c[0].get("text").and_then(|v| v.as_str()), Some(said.as_str()));
                assert_eq!(c[1].get("type").and_then(|v| v.as_str()), Some("image"));
                assert_eq!(c[1].get("source").and_then(|s| s.get("type")).and_then(|v| v.as_str()), Some("base64"));
                assert_eq!(c[1].get("source").and_then(|s| s.get("media_type")).and_then(|v| v.as_str()), Some("image/png"));
            }
        }
    }

    #[test]
    fn three_fake_services_two_cases_each_6_of_6() {
        let text_step = step_json("click", "确定", None);
        let call_args = step_json("type", "输入框", Some("你好"));
        let q = Question::new("qwen-vl-max", "点确定", "窗口=Demo").with_image("AAAA");
        let mut ok = 0;
        // 每家两例：正文写步骤 + 原生工具调用
        for api in Api::ALL {
            let m = Manner::new(api);
            let body = q.body(api, &m);
            let j = Json::parse(&body).expect("请求体是 JSON");
            check_body(api, &j, &q);
            let text_stream = match api {
                Api::Responses => responses_text_stream(&text_step),
                Api::Chat => chat_text_stream(&text_step),
                Api::Messages => messages_text_stream(&text_step),
            };
            let (steps, _, err) = read_all(api, &text_stream);
            assert!(err.is_none(), "{:?} 正文流不该报错: {err:?}", api);
            assert_eq!(steps.len(), 1, "{:?} 正文流应出 1 步", api);
            assert_eq!(steps[0].kind, ActionKind::Click);
            assert_eq!(steps[0].target.name.as_deref(), Some("确定"));
            ok += 1;

            let call_stream = match api {
                Api::Responses => responses_call_stream(&call_args),
                Api::Chat => chat_call_stream(&call_args),
                Api::Messages => messages_call_stream(&call_args),
            };
            let (steps2, _, err2) = read_all(api, &call_stream);
            assert!(err2.is_none(), "{:?} 工具流不该报错: {err2:?}", api);
            assert_eq!(steps2.len(), 1, "{:?} 工具流应出 1 步", api);
            assert_eq!(steps2[0].kind, ActionKind::Type);
            assert_eq!(steps2[0].text.as_deref(), Some("你好"));
            ok += 1;
        }
        assert_eq!(ok, 6, "三个假服务各 2 例 6/6");
    }

    // ---- 每 7 字节切一刀，10 例与整包一致 10/10 ----

    #[test]
    fn seven_byte_chunks_match_whole_stream_10_of_10() {
        let click = step_json("click", "确定", None);
        let typer = step_json("type", "搜索框", Some("你好世界"));
        let two = format!("{}{}", step_json("click", "甲", None), step_json("invoke", "乙", None));
        let args1 = typer.clone();
        let args2 = step_json("send", "发送按钮", Some("发出去"));
        let cases: Vec<(Api, Vec<u8>)> = vec![
            (Api::Chat, chat_text_stream(&two)),
            (Api::Chat, chat_text_stream(&click)),
            (Api::Chat, chat_call_stream(&args1)),
            (Api::Chat, chat_call_stream(&args2)),
            (Api::Responses, responses_text_stream(&two)),
            (Api::Responses, responses_text_stream(&typer)),
            (Api::Responses, responses_call_stream(&args1)),
            (Api::Responses, responses_call_stream(&args2)),
            (Api::Messages, messages_text_stream(&two)),
            (Api::Messages, messages_call_stream(&args1)),
        ];
        let mut ok = 0;
        for (i, (api, bytes)) in cases.iter().enumerate() {
            let (whole, _, _) = read_all(*api, bytes);
            assert!(!whole.is_empty(), "第 {i} 例整包应有步骤");
            let cut = read_in_chunks(*api, bytes, 7);
            assert_eq!(whole, cut, "第 {i} 例（{:?}）每 7 字节切一刀应与整包一致", api);
            ok += 1;
        }
        assert_eq!(ok, 10, "10 例 10/10");
    }

    // ---- 静默超时与重试 ----

    #[test]
    fn silence_timeout_12s_and_60s_fire_while_slow_streams_pass_3_of_3() {
        // 12 秒无字节超时
        let q = Quiet::new(1000);
        assert!(!q.expired(1000 + 11_999));
        assert!(q.expired(1000 + 12_000), "12 秒整没动就该超时");
        // 思考中放宽到 60 秒
        let mut q = Quiet::new(0);
        q.note(0, Some(&Ev::Think("想一下".into())));
        assert_eq!(q.limit_ms(), 60_000);
        assert!(!q.expired(59_999));
        assert!(q.expired(60_000), "思考中 60 秒没动就该超时");
        // 想过之后有正文了，还按 60 秒算
        q.note(10_000, Some(&Ev::Text("好".into())));
        assert!(!q.expired(10_000 + 59_999));
        assert!(q.expired(10_000 + 60_000));

        // 慢但一直有动静的流：3 例都不该被误杀
        let mut passed = 0;
        // 例 1：每 8 秒来一段正文，一共 80 秒（总时长远超 12 秒）
        let mut q = Quiet::new(0);
        let mut killed = false;
        for t in (0..=80u64).step_by(8) {
            if q.expired(t * 1000) {
                killed = true;
            }
            q.note(t * 1000, Some(&Ev::Text("a".into())));
        }
        if !killed && !q.expired(80_000) {
            passed += 1;
        }
        // 例 2：想过之后每 45 秒来一段思考
        let mut q = Quiet::new(0);
        let mut killed = false;
        for i in 0..4u64 {
            let t = i * 45_000;
            if q.expired(t) {
                killed = true;
            }
            q.note(t, Some(&Ev::Think("嗯".into())));
        }
        if !killed && !q.expired(135_000) {
            passed += 1;
        }
        // 例 3：没有思考，11.5 秒一段，一共 46 秒
        let mut q = Quiet::new(0);
        let mut killed = false;
        for i in 0..5u64 {
            let t = i * 11_500;
            if q.expired(t) {
                killed = true;
            }
            q.note(t, Some(&Ev::Text("b".into())));
        }
        if !killed && !q.expired(46_000) {
            passed += 1;
        }
        assert_eq!(passed, 3, "慢但正常的流 3/3 不误杀");
    }

    #[test]
    fn timeout_can_be_retried_3_of_3_and_leaves_a_log_line_each_time() {
        // 3 例：超时一次后重试成功 / 超时两次第三次成功 / 用尽次数报超时
        let mut ok = 0;
        // 例 1：12 秒静默 → 重试一次成
        let mut logs = Vec::new();
        let r = retry_timeout(2, &mut |l| logs.push(l.to_string()), |i| if i == 1 { Err(Fail::Timeout) } else { Ok("成") });
        assert_eq!(r, Ok("成"));
        assert_eq!(logs.len(), 1);
        assert!(logs[0].contains("timeout") && logs[0].contains("action=retry"), "{:?}", logs);
        ok += 1;
        // 例 2：思考中 60 秒静默（两连超时）→ 第三次成
        let mut logs = Vec::new();
        let r = retry_timeout(3, &mut |l| logs.push(l.to_string()), |i| if i < 3 { Err(Fail::Timeout) } else { Ok(2) });
        assert_eq!(r, Ok(2));
        assert_eq!(logs.len(), 2);
        assert!(logs.iter().all(|l| l.contains("timeout")));
        ok += 1;
        // 例 3：次数用尽 → 报超时（3 次都记了日志，最后一次是放弃）
        let mut logs = Vec::new();
        let r = retry_timeout(3, &mut |l| logs.push(l.to_string()), |_| Err::<i32, _>(Fail::Timeout));
        assert_eq!(r, Err(Fail::Timeout));
        assert_eq!(logs.len(), 3);
        assert!(logs[2].contains("action=give-up"), "{:?}", logs);
        ok += 1;
        // 别的错不重试
        let mut logs = Vec::new();
        let r = retry_timeout(3, &mut |l| logs.push(l.to_string()), |_| Err::<i32, _>(Fail::Other("401".into())));
        assert_eq!(r, Err(Fail::Other("401".into())));
        assert!(logs.is_empty(), "不是超时不该重试也不记日志");
        assert_eq!(ok, 3, "超时后重试 3/3");
    }

    // ---- 400 拒收可选参数：去掉重发一次，成功 3/3，日志各 1 条 ----

    #[test]
    fn rejected_optional_param_is_dropped_and_retried_3_of_3_with_one_log_each() {
        let q = Question::new("m", "你好", "窗口=Demo");
        let cases: Vec<(Api, &str, &str)> = vec![
            (Api::Responses, "store", r#"{"error":{"message":"Unknown parameter: 'store'."}}"#),
            (Api::Chat, "stream_options", r#"{"error":{"message":"Unsupported parameter: stream_options"}}"#),
            (Api::Messages, "cache_control", r#"{"type":"error","error":{"type":"invalid_request_error","message":"cache_control: extra fields not permitted"}}"#),
        ];
        let mut ok = 0;
        for (api, dropped, err_body) in cases {
            let mut m = Manner::new(api);
            let mut logs: Vec<String> = Vec::new();
            let mut tries = 0usize;
            let mut seen_withouts: Vec<Vec<Extra>> = Vec::new();
            let res: Result<(), String> = ask(
                &mut m,
                None,
                &mut |line| logs.push(line.to_string()),
                |m| {
                    tries += 1;
                    seen_withouts.push(m.without.clone());
                    // 假服务：带着这个可选参数就 400 拒收，去掉了就 200 成功
                    let e = m.extras().into_iter().find(|e| e.key() == dropped).unwrap();
                    let body = q.body(api, m);
                    if m.with(e) {
                        assert!(body.contains(dropped), "{:?} 带着可选参数时请求体里应有 {dropped}", api);
                        (400, err_body.to_string())
                    } else {
                        assert!(!body.contains(dropped), "{:?} 去掉后请求体里不该再有 {dropped}", api);
                        (200, "{\"ok\":true}".to_string())
                    }
                },
                |_| Ok(()),
            );
            assert_eq!(res, Ok(()), "{:?} 去掉 {dropped} 后应成功（{:?}）", api, res);
            assert_eq!(tries, 2, "{:?} 应正好重发一次", api);
            assert_eq!(seen_withouts[0], Vec::<Extra>::new());
            assert!(seen_withouts[1].iter().any(|e| e.key() == dropped), "{:?}", seen_withouts);
            assert_eq!(logs.len(), 1, "{:?} 应恰好 1 条日志：{:?}", api, logs);
            assert!(logs[0].contains("dropped=") && logs[0].contains(dropped) && logs[0].contains("action=retry-without"), "{:?}", logs);
            ok += 1;
        }
        assert_eq!(ok, 3, "3/3 成功");
    }

    #[test]
    fn rejected_for_another_reason_is_reported_plainly_and_logged_once() {
        let mut m = Manner::new(Api::Chat);
        let mut logs = Vec::new();
        let mut tries = 0;
        let res: Result<(), String> = ask(
            &mut m,
            None,
            &mut |l| logs.push(l.to_string()),
            |_| {
                tries += 1;
                (401, r#"{"error":{"message":"Incorrect API key provided"}}"#.to_string())
            },
            |_| Ok(()),
        );
        let e = res.unwrap_err();
        assert_eq!(tries, 1, "不可选参数引起的错不重发");
        assert!(e.contains("HTTP 401") && e.contains("Incorrect API key"), "{e}");
        assert_eq!(logs.len(), 1);
        assert!(logs[0].contains("status=401"));
        // 错误体三种样子都读成一句人话
        assert!(error_text(Api::Chat, 400, r#"{"error":{"message":"bad model"}}"#).contains("bad model"));
        assert!(error_text(Api::Messages, 429, r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#).contains("Overloaded"));
        assert!(error_text(Api::Responses, 500, "<html><body>oops</body></html>").contains("网页"));
        assert!(error_text(Api::Chat, 502, "").contains("没给原因"));
    }

    // ---- 图文按序拼装、字节数对得上、Key 不进日志 ----

    #[test]
    fn text_then_image_in_order_and_request_bytes_match_expectation() {
        let b64 = "QUJDREVGR0g".repeat(200); // 2000 字符的假图
        let q = Question::new("m", "点确定", "窗口=Demo").with_image(&b64);
        let mut ok = 0;
        // 预期比不带图多出来的字节：图本身 + 加进数组的那个图片元素（含 data: 前缀与 JSON 符号）
        let extra_overhead = |api: Api| match api {
            Api::Chat => ",{\"type\":\"image_url\",\"image_url\":{\"url\":\"data:image/png;base64,\"}}".len(),
            Api::Responses => ",{\"type\":\"input_image\",\"image_url\":\"data:image/png;base64,\"}".len(),
            Api::Messages => ",{\"type\":\"image\",\"source\":{\"type\":\"base64\",\"media_type\":\"image/png\",\"data\":\"\"}}".len(),
        };
        for api in Api::ALL {
            let m = Manner::new(api);
            let plain = {
                let mut q0 = q.clone();
                q0.image = None;
                q0.body(api, &m)
            };
            let full = q.body(api, &m);
            assert_eq!(full.matches(&b64).count(), 1, "{:?} 图只带一份", api);
            let added = full.len() - plain.len();
            let expected = b64.len() + extra_overhead(api);
            let diff = (added as f64 - expected as f64).abs() / expected as f64;
            assert!(diff <= 0.01, "{:?} 多出来的字节 {added} 与预期 {expected} 差 {:.4} 应 ≤1%", api, diff);
            // 顺序：先文字后图
            let j = Json::parse(&full).unwrap();
            let parts: &Vec<Json> = match api {
                Api::Chat => j.get("messages").unwrap().as_arr().unwrap()[1].get("content").unwrap().as_arr().unwrap(),
                Api::Responses => j.get("input").unwrap().as_arr().unwrap()[0].get("content").unwrap().as_arr().unwrap(),
                Api::Messages => j.get("messages").unwrap().as_arr().unwrap()[0].get("content").unwrap().as_arr().unwrap(),
            };
            let first = parts[0].get("type").and_then(|v| v.as_str()).unwrap();
            assert!(first == "text" || first == "input_text", "{:?} 第一块应是文字：{first}", api);
            let second = parts[1].get("type").and_then(|v| v.as_str()).unwrap();
            assert!(second == "image_url" || second == "input_image" || second == "image", "{:?} 第二块应是图：{second}", api);
            ok += 1;
        }
        assert_eq!(ok, 3, "图文按序 3/3");
    }

    #[test]
    fn plain_key_never_shows_up_in_logs_or_errors() {
        let key = ["s", "k", "-", "l", "i", "v", "e", "t", "e", "s", "t", "-", "9", "9", "8", "8"].concat();
        assert!(key.len() > 8);
        // 假服务把 Key 原样回显在错误里（现实里也有服务这么干）：日志与返回的报错里都不许出现
        let body = format!("{{\"error\":{{\"message\":\"Incorrect API key provided: {key}\"}}}}");
        let mut m = Manner::new(Api::Chat);
        let mut logs: Vec<String> = Vec::new();
        let res: Result<(), String> = ask(
            &mut m,
            Some(&key),
            &mut |l| logs.push(l.to_string()),
            |_| (401, body.clone()),
            |_| Ok(()),
        );
        let e = res.unwrap_err();
        assert!(!e.contains(&key), "返回的报错里不能有明文 Key：{e}");
        assert!(e.contains("[key]"), "Key 应被换成 [key]：{e}");
        assert_eq!(logs.len(), 1);
        assert!(!logs[0].contains(&key), "日志里不能有明文 Key：{}", logs[0]);
        assert!(!logs[0].contains("sk-live"), "sk- 形状也要挡住：{}", logs[0]);
        // 顺手验一下脱敏函数本身
        assert_eq!(redact("bad sk-abc12345 key", None), "bad [key] key");
        assert_eq!(redact(&format!("echo {key}"), Some(&key)), "echo [key]");
        assert!(redact("nothing here", None) == "nothing here");
    }
}
