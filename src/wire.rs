//! wire.rs — OpenAI-compatible vision + tool-call model protocol (T-009).
//!
//! What this module owns:
//!   * a tiny self-contained JSON parser/writer (the project keeps zero third-party crates);
//!   * the action-step schema the model emits (`{"kind":"click","target":{...},"text":null}`);
//!   * request building for an OpenAI-compatible chat-completions endpoint (stream=true),
//!     carrying text summary + screenshot together;
//!   * incremental SSE parsing and step extraction: a complete action is emitted the moment
//!     its JSON object closes, without waiting for the rest of the stream;
//!   * transports: `MockTransport` (scripted chunks, used by offline tests and `run --mock`)
//!     and `CurlTransport` (streams through Windows' bundled curl.exe; the API key is passed
//!     on stdin, never on the command line or in logs).
//!
//! The API key is read from the environment at call time (`api_key()`), never stored in code.

#![allow(dead_code)]

use crate::gate::{is_high_risk_name, ActionKind, TargetQuery};

// ---------- minimal JSON ----------

#[derive(Clone, Debug, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

impl Json {
    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Obj(items) => items.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Json::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Json::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Json::Num(n) => Some(*n),
            _ => None,
        }
    }

    pub fn as_arr(&self) -> Option<&Vec<Json>> {
        match self {
            Json::Arr(a) => Some(a),
            _ => None,
        }
    }

    pub fn parse(src: &str) -> Result<Json, String> {
        let mut p = Parser {
            s: src.as_bytes(),
            i: 0,
        };
        p.skip_ws();
        let v = p.value()?;
        p.skip_ws();
        if p.i != p.s.len() {
            return Err("trailing data".to_string());
        }
        Ok(v)
    }

    pub fn render(&self) -> String {
        let mut out = String::new();
        self.write(&mut out);
        out
    }

    fn write(&self, out: &mut String) {
        match self {
            Json::Null => out.push_str("null"),
            Json::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Json::Num(n) => {
                if n.fract() == 0.0 && *n >= i32::MIN as f64 && *n <= i32::MAX as f64 {
                    out.push_str(&format!("{}", *n as i64));
                } else {
                    out.push_str(&format!("{}", n));
                }
            }
            Json::Str(s) => escape_into(s, out),
            Json::Arr(items) => {
                out.push('[');
                for (i, it) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    it.write(out);
                }
                out.push(']');
            }
            Json::Obj(items) => {
                out.push('{');
                for (i, (k, v)) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    escape_into(k, out);
                    out.push(':');
                    v.write(out);
                }
                out.push('}');
            }
        }
    }
}

fn escape_into(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

struct Parser<'a> {
    s: &'a [u8],
    i: usize,
}

impl<'a> Parser<'a> {
    fn skip_ws(&mut self) {
        while self.i < self.s.len() && matches!(self.s[self.i], b' ' | b'\t' | b'\r' | b'\n') {
            self.i += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }

    fn value(&mut self) -> Result<Json, String> {
        self.skip_ws();
        match self.peek() {
            Some(b'{') => self.object(),
            Some(b'[') => self.array(),
            Some(b'"') => self.string().map(Json::Str),
            Some(b't') => self.literal("true", Json::Bool(true)),
            Some(b'f') => self.literal("false", Json::Bool(false)),
            Some(b'n') => self.literal("null", Json::Null),
            Some(c) if c == b'-' || c.is_ascii_digit() => self.number(),
            _ => Err("unexpected token".to_string()),
        }
    }

    fn literal(&mut self, word: &str, v: Json) -> Result<Json, String> {
        if self.s[self.i..].starts_with(word.as_bytes()) {
            self.i += word.len();
            Ok(v)
        } else {
            Err("bad literal".to_string())
        }
    }

    fn number(&mut self) -> Result<Json, String> {
        let start = self.i;
        if self.peek() == Some(b'-') {
            self.i += 1;
        }
        while let Some(c) = self.peek() {
            if c.is_ascii_digit() || matches!(c, b'.' | b'e' | b'E' | b'+' | b'-') {
                self.i += 1;
            } else {
                break;
            }
        }
        let txt = std::str::from_utf8(&self.s[start..self.i]).map_err(|_| "bad number")?;
        txt.parse::<f64>().map(Json::Num).map_err(|_| "bad number".to_string())
    }

    fn string(&mut self) -> Result<String, String> {
        if self.peek() != Some(b'"') {
            return Err("expected string".to_string());
        }
        self.i += 1;
        let mut out = String::new();
        loop {
            let c = self.s.get(self.i).copied().ok_or("unterminated string")?;
            self.i += 1;
            match c {
                b'"' => return Ok(out),
                b'\\' => {
                    let e = self.s.get(self.i).copied().ok_or("bad escape")?;
                    self.i += 1;
                    match e {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000C}'),
                        b'u' => {
                            let mut code = 0u32;
                            for _ in 0..4 {
                                let h = self.s.get(self.i).copied().ok_or("bad \\u")?;
                                self.i += 1;
                                let d = (h as char).to_digit(16).ok_or("bad \\u")?;
                                code = code * 16 + d;
                            }
                            out.push(char::from_u32(code).unwrap_or('\u{FFFD}'));
                        }
                        _ => return Err("bad escape".to_string()),
                    }
                }
                _ => {
                    // Copy the rest of a UTF-8 sequence byte by byte.
                    if c < 0x80 {
                        out.push(c as char);
                    } else {
                        let start = self.i - 1;
                        let len = utf8_len(c);
                        if start + len > self.s.len() {
                            return Err("bad utf8".to_string());
                        }
                        self.i = start + len;
                        let seg = std::str::from_utf8(&self.s[start..self.i]).map_err(|_| "bad utf8")?;
                        out.push_str(seg);
                    }
                }
            }
        }
    }

    fn object(&mut self) -> Result<Json, String> {
        self.i += 1; // {
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.i += 1;
            return Ok(Json::Obj(items));
        }
        loop {
            self.skip_ws();
            let k = self.string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err("expected ':'".to_string());
            }
            self.i += 1;
            let v = self.value()?;
            items.push((k, v));
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.i += 1,
                Some(b'}') => {
                    self.i += 1;
                    return Ok(Json::Obj(items));
                }
                _ => return Err("expected ',' or '}'".to_string()),
            }
        }
    }

    fn array(&mut self) -> Result<Json, String> {
        self.i += 1; // [
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.i += 1;
            return Ok(Json::Arr(items));
        }
        loop {
            let v = self.value()?;
            items.push(v);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.i += 1,
                Some(b']') => {
                    self.i += 1;
                    return Ok(Json::Arr(items));
                }
                _ => return Err("expected ',' or ']'".to_string()),
            }
        }
    }
}

fn utf8_len(b: u8) -> usize {
    if b >= 0xF0 {
        4
    } else if b >= 0xE0 {
        3
    } else if b >= 0xC0 {
        2
    } else {
        1
    }
}

// ---------- action steps ----------

/// One model-proposed action. Mirrors `gate::ActionRequest` plus an optional text payload.
/// T-040: `act` carries any of the 29 action kinds (`action::Act`); the old 8 UIA kinds stay
/// `act: None` so the deterministic path is byte-for-byte the same as before.
#[derive(Clone, Debug, PartialEq)]
pub struct ActionStep {
    pub kind: ActionKind,
    pub target: TargetQuery,
    pub text: Option<String>,
    pub act: Option<crate::action::Act>,
}

impl ActionStep {
    pub fn new(kind: ActionKind, target: TargetQuery, text: Option<String>) -> Self {
        Self {
            kind,
            target,
            text,
            act: None,
        }
    }

    /// 日志 / 小球上用的动作名：29 个新动作报自己的名字（double_click / drag…），旧 8 个报 kind.code()。
    pub fn kind_label(&self) -> &'static str {
        match &self.act {
            Some(a) => a.kind(),
            None => self.kind.code(),
        }
    }

    pub fn high_risk(&self) -> bool {
        self.kind.is_high_risk()
            || self.act.as_ref().map(|a| a.high_risk()).unwrap_or(false)
            || self
                .target
                .name
                .as_deref()
                .map(is_high_risk_name)
                .unwrap_or(false)
    }

    pub fn kind_from_str(s: &str) -> Option<ActionKind> {
        match s.trim().to_ascii_lowercase().as_str() {
            "click" => Some(ActionKind::Click),
            "invoke" => Some(ActionKind::Invoke),
            "set_value" | "setvalue" => Some(ActionKind::SetValue),
            "toggle" => Some(ActionKind::Toggle),
            "type" => Some(ActionKind::Type),
            "send" => Some(ActionKind::Send),
            "delete" => Some(ActionKind::Delete),
            "pay" => Some(ActionKind::Pay),
            _ => None,
        }
    }

    pub fn from_json(j: &Json) -> Result<Self, String> {
        let kind_s = j
            .get("kind")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "missing kind".to_string())?;
        // T-040: 29 个动作全集。旧 8 个 UIA 动作走原来的解析（act=None，路径不变）；
        // 其余 21 个（手势 / 移动 / 按键 / 暂停 / 界面类…）交给 action::parse_step，不再静默丢。
        let kind = match Self::kind_from_str(kind_s) {
            Some(k) => k,
            None => {
                let act = crate::action::parse_step(j).map_err(|bad| bad.tell())?;
                let (kind, target, text) = match &act {
                    crate::action::Act::Click { target } => (ActionKind::Click, target.clone(), None),
                    crate::action::Act::Invoke { target } => (ActionKind::Invoke, target.clone(), None),
                    crate::action::Act::Toggle { target } => (ActionKind::Toggle, target.clone(), None),
                    crate::action::Act::Send { target } => (ActionKind::Send, target.clone(), None),
                    crate::action::Act::Delete { target } => (ActionKind::Delete, target.clone(), None),
                    crate::action::Act::Pay { target } => (ActionKind::Pay, target.clone(), None),
                    crate::action::Act::SetValue { target, text } => {
                        (ActionKind::SetValue, target.clone(), Some(text.clone()))
                    }
                    crate::action::Act::Type { target, text } => {
                        (ActionKind::Type, target.clone(), Some(text.clone()))
                    }
                    _ => (ActionKind::Unknown, TargetQuery::default(), None),
                };
                return Ok(Self {
                    kind,
                    target,
                    text,
                    act: Some(act),
                });
            }
        };
        let mut target = TargetQuery::default();
        if let Some(t) = j.get("target") {
            if let Some(n) = t.get("name").and_then(|v| v.as_str()) {
                if !n.trim().is_empty() {
                    target.name = Some(n.trim().to_string());
                }
            }
            if let Some(id) = t.get("automation_id").and_then(|v| v.as_str()) {
                if !id.trim().is_empty() {
                    target.automation_id = Some(id.trim().to_string());
                }
            }
            if let Some(ct) = t.get("control_type").and_then(|v| v.as_f64()) {
                if ct >= 0.0 {
                    target.control_type = Some(ct as u32);
                }
            }
        }
        if !target.is_specified() {
            return Err("target is empty".to_string());
        }
        let text = j
            .get("text")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        Ok(Self {
            kind,
            target,
            text,
            act: None,
        })
    }

    pub fn from_json_str(src: &str) -> Result<Self, String> {
        let j = Json::parse(src)?;
        Self::from_json(&j)
    }

    pub fn to_json(&self) -> String {
        let mut items: Vec<(String, Json)> = Vec::new();
        items.push(("kind".to_string(), Json::Str(self.kind.code().to_string())));
        let mut t: Vec<(String, Json)> = Vec::new();
        if let Some(n) = &self.target.name {
            t.push(("name".to_string(), Json::Str(n.clone())));
        }
        if let Some(a) = &self.target.automation_id {
            t.push(("automation_id".to_string(), Json::Str(a.clone())));
        }
        if let Some(c) = self.target.control_type {
            t.push(("control_type".to_string(), Json::Num(c as f64)));
        }
        items.push(("target".to_string(), Json::Obj(t)));
        match &self.text {
            Some(s) => items.push(("text".to_string(), Json::Str(s.clone()))),
            None => items.push(("text".to_string(), Json::Null)),
        }
        Json::Obj(items).render()
    }

    /// Neutral one-line form for CLI dry-run output and logs (no window title, no secrets).
    pub fn one_line(&self) -> String {
        let mut t = String::new();
        if let Some(n) = &self.target.name {
            t.push_str(&format!("name={:?}", n));
        }
        if let Some(a) = &self.target.automation_id {
            t.push_str(&format!(" automation_id={:?}", a));
        }
        if let Some(c) = self.target.control_type {
            t.push_str(&format!(" control_type={}", c));
        }
        format!(
            "kind={} target({}) text_len={}",
            self.kind_label(),
            t,
            self.text.as_ref().map(|s| s.chars().count()).unwrap_or(0)
        )
    }
}

// ---------- streaming ----------

/// One parsed SSE event from the model service.
#[derive(Clone, Debug, PartialEq)]
pub enum WireEvent {
    Content(String),
    ToolArgs { index: usize, args: String },
    Finish(String),
    Error(String),
}

/// Splits raw SSE text into lines and turns `data:` payloads into `WireEvent`s.
pub struct SseParser {
    line: String,
}

impl SseParser {
    pub fn new() -> Self {
        Self { line: String::new() }
    }

    pub fn feed(&mut self, chunk: &str) -> Vec<WireEvent> {
        let mut events = Vec::new();
        for ch in chunk.chars() {
            if ch == '\n' {
                let line = std::mem::take(&mut self.line);
                self.parse_line(line.trim_end_matches('\r').trim_end_matches('\n'), &mut events);
            } else {
                self.line.push(ch);
            }
        }
        events
    }

    pub fn flush(&mut self) -> Vec<WireEvent> {
        let mut events = Vec::new();
        if !self.line.trim().is_empty() {
            let line = std::mem::take(&mut self.line);
            self.parse_line(line.trim(), &mut events);
        }
        events
    }

    fn parse_line(&mut self, line: &str, out: &mut Vec<WireEvent>) {
        let line = line.trim();
        if line.is_empty() || line.starts_with(':') {
            return;
        }
        let payload = if let Some(rest) = line.strip_prefix("data:") {
            rest.trim()
        } else {
            // Some compatible services answer with a bare JSON body (stream error page).
            line
        };
        if payload == "[DONE]" {
            out.push(WireEvent::Finish("done".to_string()));
            return;
        }
        if !payload.starts_with('{') {
            return;
        }
        let j = match Json::parse(payload) {
            Ok(v) => v,
            Err(_) => {
                out.push(WireEvent::Error("bad_json".to_string()));
                return;
            }
        };
        if let Some(err) = j.get("error") {
            let msg = err
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("service_error")
                .to_string();
            out.push(WireEvent::Error(msg));
            return;
        }
        let choice = j
            .get("choices")
            .and_then(|c| c.as_arr())
            .and_then(|a| a.first());
        let choice = match choice {
            Some(c) => c,
            None => return,
        };
        if let Some(delta) = choice.get("delta") {
            if let Some(c) = delta.get("content").and_then(|v| v.as_str()) {
                if !c.is_empty() {
                    out.push(WireEvent::Content(c.to_string()));
                }
            }
            if let Some(tcs) = delta.get("tool_calls").and_then(|v| v.as_arr()) {
                for tc in tcs {
                    let idx = tc.get("index").and_then(|v| v.as_f64()).unwrap_or(0.0) as usize;
                    let args = tc
                        .get("function")
                        .and_then(|f| f.get("arguments"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    if !args.is_empty() {
                        out.push(WireEvent::ToolArgs { index: idx, args });
                    }
                }
            }
        }
        if let Some(fr) = choice.get("finish_reason").and_then(|v| v.as_str()) {
            if !fr.is_empty() {
                out.push(WireEvent::Finish(fr.to_string()));
            }
        }
    }
}

/// Extracts complete JSON objects from a stream of content text. A step is emitted the moment
/// its closing brace arrives, so step 1 runs while step 2 is still streaming.
pub struct StepExtractor {
    buf: String,
}

impl StepExtractor {
    pub fn new() -> Self {
        Self { buf: String::new() }
    }

    pub fn push(&mut self, text: &str) -> Vec<ActionStep> {
        self.buf.push_str(text);
        let mut out = Vec::new();
        loop {
            let start = match self.buf.find('{') {
                Some(i) => i,
                None => {
                    self.buf.clear();
                    break;
                }
            };
            if start > 0 {
                self.buf.drain(..start);
            }
            match complete_object_len(&self.buf) {
                Some(len) => {
                    let obj: String = self.buf[..len].to_string();
                    self.buf.drain(..len);
                    if let Ok(step) = ActionStep::from_json_str(&obj) {
                        out.push(step);
                    }
                }
                None => break,
            }
        }
        out
    }

    pub fn finish(&mut self) -> Vec<ActionStep> {
        self.buf.clear();
        Vec::new()
    }
}

/// Length of the complete JSON object starting at byte 0, or None if it is still incomplete.
fn complete_object_len(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut depth = 0i32;
    let mut in_str = false;
    let mut esc = false;
    for (i, &b) in bytes.iter().enumerate() {
        if in_str {
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == b'"' {
                in_str = false;
            }
            continue;
        }
        match b {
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

/// A full streaming session: raw chunk in → completed steps out. Also collects tool-call
/// argument fragments (OpenAI function calling) and flushes them at finish_reason / [DONE].
pub struct StreamState {
    sse: SseParser,
    extractor: StepExtractor,
    tool_args: Vec<String>,
    pub finished: bool,
    pub error: Option<String>,
    pub content_chars: usize,
}

impl StreamState {
    pub fn new() -> Self {
        Self {
            sse: SseParser::new(),
            extractor: StepExtractor::new(),
            tool_args: Vec::new(),
            finished: false,
            error: None,
            content_chars: 0,
        }
    }

    pub fn push_chunk(&mut self, chunk: &str) -> Vec<ActionStep> {
        let events = self.sse.feed(chunk);
        self.apply(events)
    }

    pub fn finish(&mut self) -> Vec<ActionStep> {
        let events = self.sse.flush();
        let mut steps = self.apply(events);
        if !self.finished {
            steps.extend(self.flush_tools());
            steps.extend(self.extractor.finish());
            self.finished = true;
        }
        steps
    }

    fn apply(&mut self, events: Vec<WireEvent>) -> Vec<ActionStep> {
        let mut steps = Vec::new();
        for ev in events {
            match ev {
                WireEvent::Content(text) => {
                    self.content_chars += text.chars().count();
                    steps.extend(self.extractor.push(&text));
                }
                WireEvent::ToolArgs { index, args } => {
                    while self.tool_args.len() <= index {
                        self.tool_args.push(String::new());
                    }
                    self.tool_args[index].push_str(&args);
                }
                WireEvent::Finish(_) => {
                    steps.extend(self.flush_tools());
                    if !self.finished {
                        steps.extend(self.extractor.finish());
                        self.finished = true;
                    }
                }
                WireEvent::Error(msg) => {
                    self.error = Some(msg);
                }
            }
        }
        steps
    }

    fn flush_tools(&mut self) -> Vec<ActionStep> {
        let mut steps = Vec::new();
        for args in self.tool_args.drain(..) {
            if let Ok(step) = ActionStep::from_json_str(args.trim()) {
                if step.kind.is_known() {
                    steps.push(step);
                }
            }
        }
        steps
    }
}

// ---------- transport ----------

/// Streams the request body and hands raw response chunks to the callback.
pub trait Transport {
    fn stream(&mut self, body: &str, on_chunk: &mut dyn FnMut(&str)) -> Result<(), String>;
}

/// Scripted chunks for offline tests and `run --mock <file>.sse`.
pub struct MockTransport {
    pub chunks: Vec<String>,
    pub fail_at: Option<usize>,
}

impl MockTransport {
    pub fn new(chunks: Vec<String>) -> Self {
        Self {
            chunks,
            fail_at: None,
        }
    }
}

impl Transport for MockTransport {
    fn stream(&mut self, _body: &str, on_chunk: &mut dyn FnMut(&str)) -> Result<(), String> {
        for (i, c) in self.chunks.iter().enumerate() {
            if self.fail_at == Some(i) {
                return Err("mock transport failure".to_string());
            }
            on_chunk(c);
        }
        Ok(())
    }
}

/// Real transport: Windows' bundled curl.exe in streaming mode. The config (including the
/// Authorization header) is written to curl's stdin, so the key never appears in argv,
/// files, or logs.
pub struct CurlTransport {
    pub endpoint: String,
    pub api_key: String,
    pub timeout_secs: u64,
}

impl Transport for CurlTransport {
    fn stream(&mut self, body: &str, on_chunk: &mut dyn FnMut(&str)) -> Result<(), String> {
        use std::io::{Read, Write};
        use std::process::{Command, Stdio};
        let dir = std::env::temp_dir().join(format!("handeye_wire_{}", std::process::id()));
        std::fs::create_dir_all(&dir).map_err(|e| format!("tempdir {e}"))?;
        let body_path = dir.join("body.json");
        std::fs::write(&body_path, body).map_err(|e| format!("write body {e}"))?;
        let mut cfg = format!(
            "url = {:?}\nrequest = \"POST\"\nheader = \"Content-Type: application/json\"\nheader = {:?}\ndata-binary = \"@{}\"\nmax-time = {}\n",
            self.endpoint,
            format!("Authorization: Bearer {}", self.api_key),
            body_path.display().to_string().replace('\\', "\\\\"),
            self.timeout_secs
        );
        // T-042：代理设置（系统 / 直连 / 固定代理；本地地址直连）
        cfg.push_str(&crate::proxy::curl_for(&self.endpoint));
        let mut child = Command::new("curl")
            .args(["-sS", "-N", "-K", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("spawn curl {e}"))?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(cfg.as_bytes());
        }
        let mut stdout = child.stdout.take().ok_or("no stdout")?;
        let mut buf = [0u8; 4096];
        loop {
            match stdout.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let s = String::from_utf8_lossy(&buf[..n]);
                    on_chunk(&s);
                }
                Err(e) => {
                    let _ = child.kill();
                    let _ = std::fs::remove_dir_all(&dir);
                    return Err(format!("read {e}"));
                }
            }
        }
        let status = child.wait().map_err(|e| format!("wait {e}"))?;
        let mut err = String::new();
        if let Some(mut se) = child.stderr.take() {
            let _ = se.read_to_string(&mut err);
        }
        let _ = std::fs::remove_dir_all(&dir);
        if !status.success() {
            return Err(format!("curl exit {:?}", status.code()));
        }
        Ok(())
    }
}

/// T-042：三家协议的流式请求（curl）。Responses / Chat 用 `Authorization: Bearer`；
/// Messages 用 `x-api-key` + `anthropic-version`；同样走 proxy 设置（`proxy::curl_for`）。
pub struct ProtoCurl {
    pub endpoint: String,
    pub api: crate::proto::Api,
    pub api_key: String,
    pub timeout_secs: u64,
}

impl ProtoCurl {
    pub fn stream(&mut self, body: &str, on_chunk: &mut dyn FnMut(&str)) -> Result<(), String> {
        use std::io::{Read, Write};
        use std::process::{Command, Stdio};
        let dir = std::env::temp_dir().join(format!("handeye_proto_{}", std::process::id()));
        std::fs::create_dir_all(&dir).map_err(|e| format!("tempdir {e}"))?;
        let body_path = dir.join("body.json");
        std::fs::write(&body_path, body).map_err(|e| format!("write body {e}"))?;
        let mut cfg = format!(
            "url = {:?}\nrequest = \"POST\"\nheader = \"Content-Type: application/json\"\n",
            self.endpoint
        );
        match self.api {
            crate::proto::Api::Messages => {
                cfg.push_str(&format!(
                    "header = {:?}\nheader = \"anthropic-version: 2023-06-01\"\n",
                    format!("x-api-key: {}", self.api_key)
                ));
            }
            _ => {
                cfg.push_str(&format!(
                    "header = {:?}\n",
                    format!("Authorization: Bearer {}", self.api_key)
                ));
            }
        }
        cfg.push_str(&format!(
            "data-binary = \"@{}\"\nmax-time = {}\n",
            body_path.display().to_string().replace('\\', "\\\\"),
            self.timeout_secs
        ));
        cfg.push_str(&crate::proxy::curl_for(&self.endpoint));
        let mut child = Command::new("curl")
            .args(["-sS", "-N", "-K", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("spawn curl {e}"))?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(cfg.as_bytes());
        }
        let mut stdout = child.stdout.take().ok_or("no stdout")?;
        let mut buf = [0u8; 4096];
        loop {
            match stdout.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let s = String::from_utf8_lossy(&buf[..n]);
                    on_chunk(&s);
                }
                Err(e) => {
                    let _ = child.kill();
                    let _ = std::fs::remove_dir_all(&dir);
                    return Err(format!("read {e}"));
                }
            }
        }
        let status = child.wait().map_err(|e| format!("wait {e}"))?;
        let mut err = String::new();
        if let Some(mut se) = child.stderr.take() {
            let _ = se.read_to_string(&mut err);
        }
        let _ = std::fs::remove_dir_all(&dir);
        if !status.success() {
            return Err(format!("curl exit {:?}", status.code()));
        }
        Ok(())
    }
}

// ---------- request building ----------

#[derive(Clone, Debug)]
pub struct WireConfig {
    pub base: String,
    pub model: String,
    pub api_key_env: String,
    pub timeout_secs: u64,
}

impl Default for WireConfig {
    fn default() -> Self {
        Self {
            // OpenAI-compatible endpoint; switch by env HANDEYE_API_BASE / HANDEYE_MODEL.
            base: "https://dashscope.aliyuncs.com/compatible-mode/v1".to_string(),
            model: "qwen-vl-max".to_string(),
            api_key_env: "HANDEYE_API_KEY".to_string(),
            timeout_secs: 60,
        }
    }
}

impl WireConfig {
    pub fn from_env() -> Self {
        let mut c = Self::default();
        if let Ok(b) = std::env::var("HANDEYE_API_BASE") {
            if !b.trim().is_empty() {
                c.base = b.trim().to_string();
            }
        }
        if let Ok(m) = std::env::var("HANDEYE_MODEL") {
            if !m.trim().is_empty() {
                c.model = m.trim().to_string();
            }
        }
        if let Ok(e) = std::env::var("HANDEYE_API_KEY_ENV") {
            if !e.trim().is_empty() {
                c.api_key_env = e.trim().to_string();
            }
        }
        c
    }

    pub fn endpoint(&self) -> String {
        format!("{}/chat/completions", self.base.trim_end_matches('/'))
    }

    /// Read the key at call time; never stored, never logged.
    pub fn api_key(&self) -> Option<String> {
        std::env::var(&self.api_key_env)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }
}

pub const SYSTEM_PROMPT: &str = concat!(
    "你是 HandEye，一个桌面操作助手。根据用户的话和当前窗口快照，输出要执行的动作步骤。\n",
    "输出要求：每一步输出一个单行 JSON 对象，流式输出，不要输出解释文字、不要 Markdown 代码块：\n",
    "{\"kind\":\"click|invoke|set_value|toggle|type|send|delete|pay\",\"target\":{\"name\":\"控件名\",\"automation_id\":\"可选\",\"control_type\":可选数字},\"text\":\"可选文本\"}\n",
    "没有可做动作时输出空。高危动作（发送/删除/付款）会由程序请求人工确认。"
);

/// Request body for an OpenAI-compatible vision model: text + summary + optional PNG image.
pub fn build_request_body(
    cfg: &WireConfig,
    utterance: &str,
    summary: &str,
    image_b64: Option<&str>,
) -> String {
    build_request_body_with(cfg, utterance, summary, image_b64, SYSTEM_PROMPT)
}

/// Same, with the system prompt the caller picked (scenario prompt from `prompts/`).
pub fn build_request_body_with(
    cfg: &WireConfig,
    utterance: &str,
    summary: &str,
    image_b64: Option<&str>,
    system_prompt: &str,
) -> String {
    let system = Json::Obj(vec![
        (
            "role".to_string(),
            Json::Str("system".to_string()),
        ),
        (
            "content".to_string(),
            Json::Str(system_prompt.to_string()),
        ),
    ]);
    let mut user_parts: Vec<Json> = Vec::new();
    let text = format!("用户：{}\n窗口快照摘要：{}", utterance, summary);
    user_parts.push(Json::Obj(vec![
        ("type".to_string(), Json::Str("text".to_string())),
        ("text".to_string(), Json::Str(text)),
    ]));
    if let Some(b64) = image_b64 {
        user_parts.push(Json::Obj(vec![
            ("type".to_string(), Json::Str("image_url".to_string())),
            (
                "image_url".to_string(),
                Json::Obj(vec![(
                    "url".to_string(),
                    Json::Str(format!("data:image/png;base64,{}", b64)),
                )]),
            ),
        ]));
    }
    let user = Json::Obj(vec![
        ("role".to_string(), Json::Str("user".to_string())),
        ("content".to_string(), Json::Arr(user_parts)),
    ]);
    let body = Json::Obj(vec![
        ("model".to_string(), Json::Str(cfg.model.clone())),
        ("stream".to_string(), Json::Bool(true)),
        ("messages".to_string(), Json::Arr(vec![system, user])),
    ]);
    body.render()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_roundtrip_and_parse() {
        let j = Json::parse(r#"{"a":1,"b":"x\ny","c":[true,null]}"#).unwrap();
        assert_eq!(j.get("b").and_then(|v| v.as_str()), Some("x\ny"));
        assert_eq!(j.get("c").and_then(|v| v.as_arr()).map(|a| a.len()), Some(2));
        let step = ActionStep::new(ActionKind::Click, TargetQuery::by_name("OK"), None);
        let again = ActionStep::from_json_str(&step.to_json()).unwrap();
        assert_eq!(step, again);
    }

    #[test]
    fn stream_extracts_step_before_stream_ends() {
        let mut st = StreamState::new();
        let step1 = r#"{"kind":"click","target":{"name":"OK"}}"#;
        let step2 = r#"{"kind":"invoke","target":{"name":"Next"}}"#;
        let c1 = format!("data: {{\"choices\":[{{\"delta\":{{\"content\":{}}}}}]}}\n\n", Json::Str(step1.to_string()).render());
        let steps = st.push_chunk(&c1);
        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0].kind, ActionKind::Click);
        assert!(!st.finished);
        let c2 = format!("data: {{\"choices\":[{{\"delta\":{{\"content\":{}}}}}]}}\n\n", Json::Str(step2.to_string()).render());
        let steps = st.push_chunk(&c2);
        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0].kind, ActionKind::Invoke);
        let done = st.push_chunk("data: [DONE]\n\n");
        assert!(done.is_empty());
        assert!(st.finished);
    }

    #[test]
    fn stream_step_split_across_chunks() {
        let mut st = StreamState::new();
        let full = format!(
            "data: {{\"choices\":[{{\"delta\":{{\"content\":\"{{\\\"kind\\\":\\\"type\\\",\\\"target\\\":{{\\\"name\\\":\\\"框\\\"}},\\\"text\\\":\\\"你好\\\"}}\"}}}}]}}\n\n"
        );
        let cut = full.len() / 2;
        let a = st.push_chunk(&full[..cut]);
        let b = st.push_chunk(&full[cut..]);
        assert_eq!(a.len() + b.len(), 1);
        let step = a.into_iter().chain(b.into_iter()).next().unwrap();
        assert_eq!(step.kind, ActionKind::Type);
        assert_eq!(step.text.as_deref(), Some("你好"));
    }

    #[test]
    fn stream_error_event_is_surfaced() {
        let mut st = StreamState::new();
        let chunks = st.push_chunk("data: {\"error\":{\"message\":\"rate limited\"}}\n\n");
        assert!(chunks.is_empty());
        assert_eq!(st.error.as_deref(), Some("rate limited"));
    }

    #[test]
    fn tool_call_arguments_are_flushed_on_finish() {
        fn choice_chunk(delta: Json, finish: Option<&str>) -> String {
            let mut choice: Vec<(String, Json)> = vec![("delta".to_string(), delta)];
            if let Some(f) = finish {
                choice.push(("finish_reason".to_string(), Json::Str(f.to_string())));
            }
            let root = Json::Obj(vec![(
                "choices".to_string(),
                Json::Arr(vec![Json::Obj(choice)]),
            )]);
            format!("data: {}\n\n", root.render())
        }
        let tc = |args: &str| -> Json {
            Json::Obj(vec![
                ("index".to_string(), Json::Num(0.0)),
                (
                    "function".to_string(),
                    Json::Obj(vec![(
                        "arguments".to_string(),
                        Json::Str(args.to_string()),
                    )]),
                ),
            ])
        };
        let mut st = StreamState::new();
        let delta = |a: &str| {
            Json::Obj(vec![(
                "tool_calls".to_string(),
                Json::Arr(vec![tc(a)]),
            )])
        };
        let c1 = choice_chunk(delta("{\"kind\":\"click\","), None);
        let _ = st.push_chunk(&c1);
        let c2 = choice_chunk(delta("\"target\":{\"name\":\"OK\"}}"), Some("tool_calls"));
        let steps = st.push_chunk(&c2);
        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0].kind, ActionKind::Click);
        assert_eq!(steps[0].target.name.as_deref(), Some("OK"));
    }

    #[test]
    fn request_body_carries_text_and_image() {
        let cfg = WireConfig::default();
        let body = build_request_body(&cfg, "点确定", "窗口=Demo", Some("AAAA"));
        let j = Json::parse(&body).unwrap();
        assert_eq!(j.get("stream").and_then(|v| v.as_bool()), Some(true));
        let msgs = j.get("messages").and_then(|v| v.as_arr()).unwrap();
        assert_eq!(msgs.len(), 2);
        let user = &msgs[1];
        let parts = user.get("content").and_then(|v| v.as_arr()).unwrap();
        assert_eq!(parts.len(), 2);
        let url = parts[1]
            .get("image_url")
            .and_then(|v| v.get("url"))
            .and_then(|v| v.as_str())
            .unwrap();
        assert!(url.starts_with("data:image/png;base64,AAAA"));
    }

    #[test]
    fn mock_transport_streams_chunks_in_order() {
        let chunks = vec!["a".to_string(), "b".to_string()];
        let mut t = MockTransport::new(chunks);
        let mut got = String::new();
        let r = t.stream("{}", &mut |c| got.push_str(c));
        assert!(r.is_ok());
        assert_eq!(got, "ab");
    }

    #[test]
    fn action_step_takes_the_other_21_kinds_and_never_drops_them() {
        // 旧 8 个 UIA 动作：走原解析，act 为空，kind 不变
        let old = ActionStep::from_json_str(r#"{"kind":"click","target":{"name":"OK"}}"#).unwrap();
        assert_eq!(old.kind, ActionKind::Click);
        assert!(old.act.is_none());
        assert_eq!(old.kind_label(), "click");
        // 手势：ActionStep 接住（不再 unknown kind 被 StepExtractor 静默丢掉）
        let dc = ActionStep::from_json_str(r#"{"kind":"double_click","x":120,"y":80}"#).unwrap();
        assert!(dc.act.is_some());
        assert_eq!(dc.kind_label(), "double_click");
        assert!(!dc.high_risk());
        // 流里来一个手势步骤：同一帧就交出，不丢
        let mut st = StreamState::new();
        let step = r#"{"kind":"drag","x":1,"y":2,"to_x":300,"to_y":4}"#;
        let chunk = format!(
            "data: {{\"choices\":[{{\"delta\":{{\"content\":{}}}}}]}}\n\n",
            Json::Str(step.to_string()).render()
        );
        let got = st.push_chunk(&chunk);
        assert_eq!(got.len(), 1, "手势步骤不能被静默丢掉");
        assert_eq!(got[0].kind_label(), "drag");
        // 认不出来的动作名：带正误示例的报错（还是 ActionStep 层的人话）
        let err = ActionStep::from_json_str(r#"{"kind":"banana"}"#).unwrap_err();
        assert!(err.contains("✗") || err.contains("banana"), "{}", err);
        // 29 个动作全都能从 JSON 进 ActionStep
        let mut ok = 0;
        for n in crate::action::NAMES {
            let ex = crate::action::example(n);
            match ActionStep::from_json_str(ex) {
                Ok(s) => {
                    assert_eq!(s.kind_label(), n, "{}", ex);
                    ok += 1;
                }
                Err(e) => panic!("{n} 解析不过：{e}"),
            }
        }
        assert_eq!(ok, 29, "29/29 动作都能进 ActionStep");
    }
}
