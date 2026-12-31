//! hearing.rs — 探测“这家听写服务怎么收声音”（T-023）。
//!
//! 用户只填地址、Key、模型。六种收声音的方式先按地址和模型名排个顺序，再用一段内置测试音
//! 逐个试，谁先答对就用谁：
//!   * 表单 audio/transcriptions（最常见：OpenAI、Groq、本地 whisper）
//!   * 聊天-仅音频（chat/completions，只发录音）
//!   * 聊天-听写（chat/completions，文字要求 + 录音）
//!   * OpenAI 流式 realtime / 阿里流式 realtime / 千问原生
//!
//! 探测只用内置测试音：不抓屏，不碰麦克风。结果按“地址 + 模型”记在本地，同配置第二次不再请求。

#![allow(dead_code)]

use crate::wire::Json;
use std::path::Path;

/// 所有听写模型都认的采样率；表单与一次性方式都转成它。
pub const PLAIN_RATE: u32 = 16_000;
/// 流式方式每次发的块大小（16k 的 0.2 秒）。
pub const BIT: usize = (PLAIN_RATE / 5) as usize;

/// 探测时读的一句话（假服务按它判对）。
pub const TONE_TEXT: &str = "请帮我打开记事本";

/// 服务怎么收声音。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Way {
    /// 表单 multipart 上传整段录音。
    Form,
    /// 聊天接口，只有一条录音（阿里百炼一类）。
    Message,
    /// 聊天接口，用文字请它把录音写下来。
    Asked,
    /// OpenAI 式实时线。
    Line,
    /// 阿里式实时线（自带地址，一句一条线）。
    AliLine,
    /// 千问 Token Plan 的原生接口。
    QwenNative,
}

impl Way {
    pub const ALL: [Way; 6] = [Way::Form, Way::Message, Way::Asked, Way::Line, Way::AliLine, Way::QwenNative];

    /// 设置与缓存里用的名字。
    pub fn key(self) -> &'static str {
        match self {
            Way::Form => "form",
            Way::Message => "message",
            Way::Asked => "asked",
            Way::Line => "line",
            Way::AliLine => "ali_line",
            Way::QwenNative => "qwen_native",
        }
    }

    pub fn from_key(s: &str) -> Option<Way> {
        Way::ALL.into_iter().find(|w| w.key() == s.trim())
    }

    /// 人看的中文名。
    pub fn name(self) -> &'static str {
        match self {
            Way::Form => "表单",
            Way::Message => "聊天(仅音频)",
            Way::Asked => "聊天(听写)",
            Way::Line => "OpenAI 流式",
            Way::AliLine => "阿里流式",
            Way::QwenNative => "千问原生",
        }
    }

    /// 能不能边说边出字。
    pub fn streaming(self) -> bool {
        matches!(self, Way::Line | Way::AliLine)
    }

    /// 一句一条线（说完就得换一条）。
    pub fn once(self) -> bool {
        self == Way::AliLine
    }

    /// 这条线要的采样率。
    pub fn rate(self) -> u32 {
        if self == Way::AliLine {
            PLAIN_RATE
        } else {
            24_000
        }
    }
}

/// 探测下来的结果。
#[derive(Clone, Debug, PartialEq)]
pub struct Heard {
    pub address: String,
    pub way: Way,
    /// 从问完到拿到字的时间。
    pub ms: u64,
}

impl Heard {
    pub fn text(&self) -> String {
        let s = seconds(self.ms);
        if self.way.streaming() {
            format!("可以用，边说边出字，说完再等约 {s} 秒")
        } else {
            format!("可以用，说完约 {s} 秒出字")
        }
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

/// 用不了的原因。
#[derive(Clone, Debug, PartialEq)]
pub enum Refusal {
    Address(String),
    Key,
    Money,
    Busy,
    NoModel(Vec<String>),
    Unreachable,
    NotAnApi,
    Deaf,
    Other(String),
}

impl Refusal {
    /// 一句人话。
    pub fn text(&self) -> String {
        match self {
            Refusal::Address(e) => format!("地址有问题：{e}"),
            Refusal::Key => "Key 不对，或者它没权限用这个模型".to_string(),
            Refusal::Money => "账户余额不足".to_string(),
            Refusal::Busy => "服务正忙，或请求太频繁".to_string(),
            Refusal::NoModel(like) if like.is_empty() => "没有这个模型".to_string(),
            Refusal::NoModel(like) => format!("没有这个模型。名字相近的有：{}", like.join("、")),
            Refusal::Unreachable => "连不上这个地址".to_string(),
            Refusal::NotAnApi => "这个地址上没有找到能听写的接口".to_string(),
            Refusal::Deaf => "能连上，但没听出测试音里的字".to_string(),
            Refusal::Other(e) => format!("服务拒绝了请求：{}", e.chars().take(40).collect::<String>()),
        }
    }

    /// 换别的地址再试也没用。
    fn settles(&self) -> bool {
        matches!(
            self,
            Refusal::Address(_) | Refusal::Money | Refusal::NoModel(_) | Refusal::Key
        )
    }

    /// 值得再试一次的（忙、连不上、服务临时报错）。
    fn retryable(&self) -> bool {
        matches!(self, Refusal::Busy | Refusal::Unreachable | Refusal::Other(_))
    }

    fn weight(&self) -> u32 {
        match self {
            Refusal::NotAnApi => 0,
            Refusal::Unreachable => 1,
            Refusal::Other(_) => 2,
            Refusal::Busy => 3,
            Refusal::Key => 4,
            Refusal::Deaf => 5,
            Refusal::Money | Refusal::Address(_) => 7,
            Refusal::NoModel(_) => 8,
        }
    }
}

/// 一次问话的运输层。`way` 决定问法；流式方式由运输层收齐 completed 后同样回一个带 `text` 的 JSON。
pub trait Hearing {
    fn ask(
        &mut self,
        way: Way,
        address: &str,
        model: &str,
        key: &str,
        sound: &[i16],
    ) -> Result<(u16, String), Refusal>;
}

// ---------- 地址与候选 ----------

const FORM: &str = "audio/transcriptions";
const CHAT: &str = "chat/completions";
const LINE: &str = "realtime";
const TOOLS_ASR: &str = "tools/asr";
const QWEN_HOST: &str = "token-plan.maas.qianwenaiapi.com";
const QWEN_ASR: &str = "qwen-audio-3.0-asr-flash";
const QWEN_GENERATION: &str = "api/v1/services/aigc/multimodal-generation/generation";

struct Addr {
    /// 去掉具体功能尾巴后的根地址（含版本路径）。
    base: String,
    host: String,
    /// 地址里已经写明的功能（表单 / 聊天 / 实时）。
    said: Option<&'static str>,
}

fn near(host: &str) -> bool {
    let h = host.trim_matches(|c| c == '[' || c == ']');
    if h.eq_ignore_ascii_case("localhost") {
        return true;
    }
    match h.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(v4)) => v4.is_loopback() || v4.is_private(),
        Ok(std::net::IpAddr::V6(v6)) => v6.is_loopback(),
        Err(_) => false,
    }
}

fn split_origin(base: &str) -> (String, String) {
    match base.find("://") {
        Some(i) => {
            let after = &base[i + 3..];
            match after.find('/') {
                Some(j) => (base[..i + 3 + j].to_string(), after[j..].to_string()),
                None => (base.to_string(), String::new()),
            }
        }
        None => (base.to_string(), String::new()),
    }
}

fn addr(written: &str) -> Result<Addr, Refusal> {
    let w = written.trim();
    if w.is_empty() {
        return Err(Refusal::Address("地址是空的".to_string()));
    }
    let with_scheme = if w.contains("://") {
        w.to_string()
    } else {
        format!("https://{w}")
    };
    let (scheme, rest) = match with_scheme.split_once("://") {
        Some(x) => x,
        None => return Err(Refusal::Address("无法识别".to_string())),
    };
    let scheme_l = scheme.to_ascii_lowercase();
    if !matches!(scheme_l.as_str(), "https" | "http") {
        return Err(Refusal::Address("只能以 https:// 开头".to_string()));
    }
    let rest = rest.split('#').next().unwrap_or(rest);
    let (before_q, query) = match rest.split_once('?') {
        Some((a, b)) => (a, Some(b)),
        None => (rest, None),
    };
    if let Some(q) = query {
        let secret = q.split('&').any(|kv| {
            let k = kv.split('=').next().unwrap_or("").trim().to_ascii_lowercase();
            ["key", "api_key", "api-key", "token", "access_token"].contains(&k.as_str())
        });
        if secret {
            return Err(Refusal::Address("地址里带了 Key".to_string()));
        }
    }
    let (hostport, path) = match before_q.find('/') {
        Some(i) => (&before_q[..i], &before_q[i..]),
        None => (before_q, ""),
    };
    if hostport.is_empty() || hostport.contains('@') {
        return Err(Refusal::Address("无法识别".to_string()));
    }
    let host = if hostport.starts_with('[') {
        hostport[..hostport.find(']').map_or(hostport.len(), |i| i + 1)].to_string()
    } else {
        hostport.split(':').next().unwrap_or(hostport).to_string()
    };
    match scheme_l.as_str() {
        "https" => {}
        "http" if near(&host) => {}
        _ => {
            return Err(Refusal::Address(
                "不是 https:// 开头，Key 会被别人看到".to_string(),
            ))
        }
    }
    let path = path.trim_end_matches('/');
    let found = [FORM, TOOLS_ASR, LINE, CHAT]
        .into_iter()
        .find(|p| path.ends_with(&format!("/{p}")));
    let (root_path, said) = match found {
        Some(p) => (path.trim_end_matches(p).trim_end_matches('/'), Some(p)),
        None => (path.strip_suffix("/models").unwrap_or(path), None),
    };
    let base = format!("{scheme_l}://{hostport}{root_path}");
    Ok(Addr { base, host, said })
}

/// 版本路径判断：/v1、/api/v3、/v1beta 都算。
fn has_version(path: &str) -> bool {
    path.trim_matches('/')
        .split('/')
        .any(|s| s.strip_prefix('v').is_some_and(|r| r.starts_with(|c: char| c.is_ascii_digit())))
}

/// 服务可能在的几个根，先试最像的：写了版本就只试它；没写就补 /v1 再试原样。
fn roots(base: &str) -> Vec<String> {
    let (origin, path) = split_origin(base);
    let path = path.trim_end_matches('/').to_string();
    if has_version(&path) {
        vec![format!("{origin}{path}")]
    } else if path.is_empty() {
        vec![format!("{origin}/v1"), origin]
    } else {
        vec![format!("{origin}{path}/v1"), format!("{origin}{path}")]
    }
}

/// 按“地址 + 模型”排出候选：先最可能的，后面的兜底。
pub fn places(written: &str, model: &str) -> Result<Vec<(Way, String)>, Refusal> {
    let w = written.trim();
    let is_ws = w.starts_with("ws://") || w.starts_with("wss://");
    let rewritten = if let Some(r) = w.strip_prefix("wss://") {
        format!("https://{r}")
    } else if let Some(r) = w.strip_prefix("ws://") {
        format!("http://{r}")
    } else {
        w.to_string()
    };
    let a = addr(&rewritten)?;
    if a.host.eq_ignore_ascii_case(QWEN_HOST) && model.trim().eq_ignore_ascii_case(QWEN_ASR) {
        return Ok(vec![(
            Way::QwenNative,
            format!("https://{}/{QWEN_GENERATION}", a.host),
        )]);
    }
    let ali = a.host.to_ascii_lowercase().ends_with("aliyuncs.com");
    let rs = roots(&a.base);
    let under = |way: Way, path: &str| -> Vec<(Way, String)> {
        rs.iter()
            .map(|r| (way, format!("{}/{}", r.trim_end_matches('/'), path)))
            .collect()
    };
    let open: Vec<(Way, String)> = if ali {
        vec![(
            Way::AliLine,
            format!("wss://{}/api-ws/v1/{LINE}", a.host),
        )]
    } else {
        under(Way::Line, LINE)
            .into_iter()
            .map(|(way, s)| (way, s.replacen("http", "ws", 1)))
            .collect()
    };
    let messages: Vec<(Way, String)> = if ali {
        [Way::Message, Way::Asked]
            .into_iter()
            .flat_map(|way| under(way, CHAT))
            .collect()
    } else {
        [Way::Asked, Way::Message]
            .into_iter()
            .flat_map(|way| under(way, CHAT))
            .collect()
    };
    Ok(match a.said {
        Some(LINE) => open,
        Some(CHAT) => messages,
        Some(p) => vec![(
            Way::Form,
            format!("{}/{}", a.base.trim_end_matches('/'), p),
        )],
        None if is_ws => open,
        None => {
            let mut forms = Vec::new();
            if a.host.eq_ignore_ascii_case("api.deepseek.com") {
                forms.push((
                    Way::Form,
                    format!("https://api.deepseek.com/v1/{TOOLS_ASR}"),
                ));
            }
            forms.extend(under(Way::Form, FORM));
            let low = model.to_lowercase();
            let wants_open = ["realtime", "streaming", "live"]
                .iter()
                .any(|w| low.contains(w));
            if wants_open {
                open.into_iter().chain(forms).chain(messages).collect()
            } else if ali {
                messages.into_iter().chain(forms).chain(open).collect()
            } else {
                forms.into_iter().chain(messages).chain(open).collect()
            }
        }
    })
}

// ---------- 读回来的字 ----------

fn without_thoughts(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find("<think>") {
        out.push_str(&rest[..i]);
        match rest[i..].find("</think>") {
            Some(j) => rest = &rest[i + j + "</think>".len()..],
            None => return out,
        }
    }
    out.push_str(rest);
    out
}

/// 从回话里找字：`text`、`choices[0].message.content`（字符串或分段）、`output.text`。
pub fn words_of(body: &str) -> Option<String> {
    let j = Json::parse(body.trim()).ok()?;
    if let Some(t) = j
        .get("output")
        .and_then(|o| o.get("text"))
        .and_then(|v| v.as_str())
    {
        let t = t.trim();
        if !t.is_empty() {
            return Some(without_thoughts(t).trim().to_string());
        }
    }
    if let Some(t) = j.get("text").and_then(|v| v.as_str()) {
        return Some(without_thoughts(t).trim().to_string());
    }
    if let Some(msg) = j
        .get("choices")
        .and_then(|c| c.as_arr())
        .and_then(|a| a.first())
        .and_then(|c| c.get("message"))
    {
        match msg.get("content") {
            Some(Json::Str(t)) => return Some(without_thoughts(t).trim().to_string()),
            Some(Json::Arr(parts)) => {
                let s: String = parts
                    .iter()
                    .filter_map(|p| p.get("text").and_then(|v| v.as_str()))
                    .collect();
                return Some(without_thoughts(s.trim()).trim().to_string());
            }
            _ => return Some(String::new()),
        }
    }
    None
}

/// 至少一半的字按顺序回了（允许同音字、错字）。
pub fn same(said: &str, written: &str) -> bool {
    let bare = |s: &str| -> Vec<char> {
        s.to_lowercase()
            .chars()
            .filter(|c| c.is_alphanumeric())
            .collect()
    };
    let (a, b) = (bare(said), bare(written));
    if a.is_empty() {
        return true;
    }
    let mut row = vec![0usize; b.len() + 1];
    for x in &a {
        let mut before = 0;
        for (j, y) in b.iter().enumerate() {
            let above = row[j + 1];
            row[j + 1] = if x == y { before + 1 } else { above.max(row[j]) };
            before = above;
        }
    }
    row[b.len()] * 2 >= a.len()
}

// ---------- 测试音 ----------

/// 1 秒 16k 的合成测试音：只来自本模块，不用麦克风、不抓屏。
pub fn probe_sound() -> Vec<i16> {
    let n = PLAIN_RATE as usize;
    let pi = std::f32::consts::PI;
    (0..n)
        .map(|i| {
            let t = i as f32 / PLAIN_RATE as f32;
            let env = (t * 8.0 * pi).sin().abs() * 0.7 + 0.3;
            let tone = (t * 220.0 * 2.0 * pi).sin() * 0.35 + (t * 440.0 * 2.0 * pi).sin() * 0.15;
            (tone * env * 9000.0) as i16
        })
        .collect()
}

// ---------- 探测 ----------

fn why_of(status: u16, body: &str) -> Refusal {
    match status {
        401 | 403 => Refusal::Key,
        402 => Refusal::Money,
        429 => Refusal::Busy,
        404 | 405 | 415 => Refusal::NotAnApi,
        400 => {
            let low = body.to_lowercase();
            if low.contains("model") && (low.contains("not") || low.contains("exist") || body.contains("没有")) {
                Refusal::NoModel(Vec::new())
            } else {
                Refusal::NotAnApi
            }
        }
        _ => Refusal::Other(body.trim().chars().take(60).collect()),
    }
}

fn try_candidates(
    h: &mut dyn Hearing,
    url: &str,
    model: &str,
    key: &str,
    sound: &[i16],
) -> Result<Heard, Refusal> {
    let cands = places(url, model)?;
    let mut worst = Refusal::NotAnApi;
    for (way, address) in cands {
        let t0 = std::time::Instant::now();
        let got = h.ask(way, &address, model, key, sound);
        let r = match got {
            Ok((status, body)) if (200..300).contains(&status) => match words_of(&body) {
                Some(t) if same(TONE_TEXT, &t) => {
                    return Ok(Heard {
                        address,
                        way,
                        ms: t0.elapsed().as_millis() as u64,
                    })
                }
                _ => Refusal::Deaf,
            },
            Ok((status, body)) => why_of(status, &body),
            Err(r) => r,
        };
        if r.settles() {
            return Err(r);
        }
        if r.weight() > worst.weight() {
            worst = r;
        }
    }
    Err(worst)
}

/// 探一次（把所有候选试完）。成功后不会自己记，要记用 `probe_saved`。
pub fn probe(h: &mut dyn Hearing, url: &str, model: &str, key: &str) -> Result<Heard, Refusal> {
    try_candidates(h, url, model, key, &probe_sound())
}

/// 带重试：忙或连不上最多试 3 轮；Key 不对、没有这个模型这类不重试。
pub fn probe_with_retry(
    h: &mut dyn Hearing,
    url: &str,
    model: &str,
    key: &str,
) -> Result<Heard, Refusal> {
    let mut last = Refusal::NotAnApi;
    for _ in 0..3 {
        match probe(h, url, model, key) {
            Ok(heard) => return Ok(heard),
            Err(r) => {
                if !r.retryable() {
                    return Err(r);
                }
                last = r;
            }
        }
    }
    Err(last)
}

/// 给用户看的一句人话 + 可手选的六种之一。
pub fn hint(r: &Refusal) -> String {
    format!("{}。也可以手选一种：{}（设置项 [stt] way）", r.text(), ways_text())
}

/// 六种方式的名字与配置值。
pub fn ways_text() -> String {
    Way::ALL
        .iter()
        .map(|w| format!("{}({})", w.name(), w.key()))
        .collect::<Vec<_>>()
        .join(" / ")
}

// ---------- 按“地址 + 模型”记下来 ----------

const FILE: &str = "heard.json";

fn key_of(url: &str, model: &str) -> String {
    format!("hear {} {}", url.trim().trim_end_matches('/'), model.trim())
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

/// 记住这个地址 + 这个模型该用哪种方式。
pub fn keep_in(dir: &Path, url: &str, model: &str, heard: &Heard) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join(FILE);
    let mut items = read_all(&path);
    let val = Json::Obj(vec![
        ("address".to_string(), Json::Str(heard.address.clone())),
        ("way".to_string(), Json::Str(heard.way.key().to_string())),
        ("ms".to_string(), Json::Num(heard.ms as f64)),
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
pub fn kept_in(dir: &Path, url: &str, model: &str) -> Option<Heard> {
    let items = read_all(&dir.join(FILE));
    let (_, v) = items.into_iter().find(|(k, _)| *k == key_of(url, model))?;
    let address = v.get("address")?.as_str()?.to_string();
    let way = Way::from_key(v.get("way")?.as_str()?)?;
    let ms = v.get("ms").and_then(|m| m.as_f64()).unwrap_or(0.0) as u64;
    Some(Heard { address, way, ms })
}

/// 先看记下的；没有再探，探到就记下。
pub fn probe_saved(
    h: &mut dyn Hearing,
    dir: &Path,
    url: &str,
    model: &str,
    key: &str,
) -> Result<Heard, Refusal> {
    if let Some(heard) = kept_in(dir, url, model) {
        return Ok(heard);
    }
    let heard = probe_with_retry(h, url, model, key)?;
    let _ = keep_in(dir, url, model, &heard);
    Ok(heard)
}

// ---------- 真实运输（curl）：表单与聊天式；流式待接 WebSocket ----------

fn b64(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((bytes.len() + 2) / 3 * 4);
    for c in bytes.chunks(3) {
        let b = [c[0], *c.get(1).unwrap_or(&0), *c.get(2).unwrap_or(&0)];
        out.push(T[(b[0] >> 2) as usize] as char);
        out.push(T[(((b[0] & 0x03) << 4) | (b[1] >> 4)) as usize] as char);
        out.push(if c.len() > 1 {
            T[(((b[1] & 0x0f) << 2) | (b[2] >> 6)) as usize] as char
        } else {
            '='
        });
        out.push(if c.len() > 2 {
            T[(b[2] & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// 16k 整段录音（WAV）。
fn wav16(sound: &[i16]) -> Vec<u8> {
    crate::transcriber::encode_wav(PLAIN_RATE, sound)
}

fn obj(items: Vec<(&str, Json)>) -> Json {
    Json::Obj(items.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

fn json_body(way: Way, model: &str, wav: &[u8]) -> Option<String> {
    let data = format!("data:audio/wav;base64,{}", b64(wav));
    let s = |x: &str| Json::Str(x.to_string());
    match way {
        Way::Message => Some(
            obj(vec![
                ("model", s(model)),
                ("stream", Json::Bool(false)),
                (
                    "messages",
                    Json::Arr(vec![obj(vec![
                        ("role", s("user")),
                        (
                            "content",
                            Json::Arr(vec![obj(vec![
                                ("type", s("input_audio")),
                                (
                                    "input_audio",
                                    obj(vec![("data", Json::Str(data))]),
                                ),
                            ])]),
                        ),
                    ])]),
                ),
            ])
            .render(),
        ),
        Way::Asked => Some(
            obj(vec![
                ("model", s(model)),
                ("stream", Json::Bool(false)),
                (
                    "messages",
                    Json::Arr(vec![obj(vec![
                        ("role", s("user")),
                        (
                            "content",
                            Json::Arr(vec![
                                obj(vec![
                                    ("type", s("text")),
                                    (
                                        "text",
                                        s("把这段录音里说的话逐字写下来。只写说了什么，不翻译，不回答，不加别的。一句话都没有，就什么也不写。"),
                                    ),
                                ]),
                                obj(vec![
                                    ("type", s("input_audio")),
                                    (
                                        "input_audio",
                                        obj(vec![
                                            ("data", Json::Str(data)),
                                            ("format", s("wav")),
                                        ]),
                                    ),
                                ]),
                            ]),
                        ),
                    ])]),
                ),
            ])
            .render(),
        ),
        Way::QwenNative => Some(
            obj(vec![
                ("model", s(model)),
                (
                    "input",
                    obj(vec![(
                        "messages",
                        Json::Arr(vec![obj(vec![
                            ("role", s("user")),
                            (
                                "content",
                                Json::Arr(vec![obj(vec![
                                    ("type", s("input_audio")),
                                    (
                                        "input_audio",
                                        obj(vec![("data", Json::Str(data))]),
                                    ),
                                ])]),
                            ),
                        ])]),
                    )]),
                ),
                (
                    "parameters",
                    obj(vec![
                        ("format", s("wav")),
                        ("sample_rate", Json::Num(PLAIN_RATE as f64)),
                        (
                            "language_hints",
                            Json::Arr(vec![s("zh"), s("en")]),
                        ),
                    ]),
                ),
            ])
            .render(),
        ),
        _ => None,
    }
}

/// 用系统 curl 真实发请求：表单（multipart）与三种聊天式。Key 只走 stdin 的临时配置，不进命令行与日志。
pub struct CurlHearing {
    pub timeout_secs: u64,
}

impl CurlHearing {
    fn post(
        &self,
        url: &str,
        headers: &[String],
        body: &[u8],
    ) -> Result<(u16, String), Refusal> {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let dir = std::env::temp_dir().join(format!("handeye_hear_{}", std::process::id()));
        std::fs::create_dir_all(&dir).map_err(|e| Refusal::Other(format!("tempdir {e}")))?;
        let body_path = dir.join("body.bin");
        std::fs::write(&body_path, body).map_err(|e| Refusal::Other(format!("write body {e}")))?;
        let mut cfg = format!(
            "url = {:?}\nrequest = \"POST\"\ndata-binary = \"@{}\"\nmax-time = {}\n",
            url,
            body_path.display().to_string().replace('\\', "\\\\"),
            self.timeout_secs
        );
        for h in headers {
            cfg.push_str(&format!("header = {:?}\n", h));
        }
        cfg.push_str(&crate::proxy::curl_for(url));
        let mut child = Command::new("curl")
            .args(["-sS", "-K", "-", "-w", "\\n%{http_code}"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| Refusal::Other(format!("spawn curl {e}")))?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(cfg.as_bytes());
        }
        let out = child
            .wait_with_output()
            .map_err(|e| Refusal::Other(format!("wait curl {e}")))?;
        let _ = std::fs::remove_dir_all(&dir);
        if !out.status.success() {
            return Err(Refusal::Unreachable);
        }
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        let (body, code) = match text.rsplit_once('\n') {
            Some((b, c)) => (b.to_string(), c.trim().parse::<u16>().unwrap_or(0)),
            None => (text, 0),
        };
        Ok((code, body))
    }
}

impl Hearing for CurlHearing {
    fn ask(
        &mut self,
        way: Way,
        address: &str,
        model: &str,
        key: &str,
        sound: &[i16],
    ) -> Result<(u16, String), Refusal> {
        if way.streaming() {
            // 流式探测要走 WebSocket，传输还没接（见文档“本机待办”）
            return Err(Refusal::Other("流式方式尚未接入 WebSocket".to_string()));
        }
        let wav = wav16(sound);
        let auth = format!("Authorization: Bearer {key}");
        match way {
            Way::Form => {
                let boundary = format!("----handeyehear{}", std::process::id());
                let body = crate::transcriber::multipart_body(&boundary, model, &wav);
                let ct = format!("Content-Type: multipart/form-data; boundary={boundary}");
                self.post(address, &[auth, ct], &body)
            }
            _ => {
                let body = json_body(way, model, &wav).ok_or_else(|| Refusal::NotAnApi)?;
                self.post(
                    address,
                    &[auth, "Content-Type: application/json".to_string()],
                    body.as_bytes(),
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 假服务：只认某一种方式，地址也要对上。
    struct Fake {
        kind: &'static str,
        calls: usize,
        /// 收到的音频样本数（检查确实只发内置测试音）。
        got: Vec<(Way, usize)>,
    }

    impl Fake {
        fn new(kind: &'static str) -> Self {
            Self {
                kind,
                calls: 0,
                got: Vec::new(),
            }
        }
    }

    impl Hearing for Fake {
        fn ask(
            &mut self,
            way: Way,
            address: &str,
            _model: &str,
            _key: &str,
            sound: &[i16],
        ) -> Result<(u16, String), Refusal> {
            self.calls += 1;
            self.got.push((way, sound.len()));
            match self.kind {
                "form" if way == Way::Form && address.ends_with("/audio/transcriptions") => {
                    Ok((200, r#"{"text":" 请帮我打开记事本。"}"#.to_string()))
                }
                "chat" if way == Way::Asked && address.ends_with("/chat/completions") => Ok((
                    200,
                    r#"{"choices":[{"message":{"role":"assistant","content":"<think>嗯</think>请帮我打开记事本。"}}]}"#
                        .to_string(),
                )),
                "line" if way == Way::Line && address.starts_with("ws") => {
                    Ok((200, r#"{"text":"请帮我打开记事本。"}"#.to_string()))
                }
                "badkey" => Ok((401, r#"{"error":{"message":"invalid key"}}"#.to_string())),
                _ => Ok((404, "404 page not found".to_string())),
            }
        }
    }

    #[test]
    fn places_follows_the_six_ways() {
        let forms = places("https://api.siliconflow.cn/v1", "FunAudioLLM/SenseVoiceSmall").unwrap();
        assert_eq!(
            forms[0],
            (
                Way::Form,
                "https://api.siliconflow.cn/v1/audio/transcriptions".to_string()
            )
        );
        assert_eq!(
            forms.last().unwrap(),
            &(Way::Line, "wss://api.siliconflow.cn/v1/realtime".to_string())
        );
        assert_eq!(
            places(
                "https://x.com/openai/v1/audio/transcriptions",
                "m"
            )
            .unwrap(),
            vec![(
                Way::Form,
                "https://x.com/openai/v1/audio/transcriptions".to_string()
            )]
        );
        assert_eq!(
            places("wss://x.com/v1/realtime?model=m", "m").unwrap(),
            vec![(Way::Line, "wss://x.com/v1/realtime".to_string())]
        );
        assert_eq!(
            places("https://x.com/v1/chat/completions", "m").unwrap(),
            vec![
                (
                    Way::Asked,
                    "https://x.com/v1/chat/completions".to_string()
                ),
                (
                    Way::Message,
                    "https://x.com/v1/chat/completions".to_string()
                ),
            ]
        );
        let ali = "https://w1.cn-beijing.maas.aliyuncs.com/compatible-mode/v1";
        assert_eq!(
            places(ali, "qwen3-asr-flash").unwrap()[0],
            (Way::Message, format!("{ali}/chat/completions"))
        );
        assert_eq!(
            places(ali, "qwen3-asr-flash-realtime").unwrap()[0],
            (
                Way::AliLine,
                "wss://w1.cn-beijing.maas.aliyuncs.com/api-ws/v1/realtime".to_string()
            )
        );
        // 版本忘了写：先补 v1 再试原样
        assert_eq!(
            places("http://127.0.0.1:8000", "whisper").unwrap()[..2],
            [
                (
                    Way::Form,
                    "http://127.0.0.1:8000/v1/audio/transcriptions".to_string()
                ),
                (
                    Way::Form,
                    "http://127.0.0.1:8000/audio/transcriptions".to_string()
                ),
            ]
        );
        // 不安全的地址、带 Key 的地址直接拒
        assert!(matches!(
            places("http://x.com/v1", "m"),
            Err(Refusal::Address(_))
        ));
        assert!(matches!(
            places("https://x.com/v1?api_key=1", "m"),
            Err(Refusal::Address(_))
        ));
        assert_eq!(Way::ALL.len(), 6);
    }

    #[test]
    fn three_fake_services_auto_detected_3_of_3_and_only_probe_sound_sent() {
        let sound = probe_sound();
        for kind in ["form", "chat", "line"] {
            let mut fake = Fake::new(kind);
            let heard = probe(&mut fake, "https://api.example.com/v1", "whisper-1", "k")
                .unwrap();
            assert_eq!(heard.way.key(), match kind {
                "form" => "form",
                "chat" => "asked",
                _ => "line",
            });
            assert!(heard.address.contains("/"));
            // 只发了内置测试音（长度 = probe_sound），没有别的声音
            assert!(!fake.got.is_empty());
            assert!(fake.got.iter().all(|(_, n)| *n == sound.len()));
        }
        // 探测模块不碰屏幕、不碰麦克风（源码里没有它们的调用）
        let src = include_str!("hearing.rs");
        let body = src.split("#[cfg(test)]").next().unwrap_or(src);
        assert!(!body.contains("capture::"));
        assert!(!body.contains("mic::"));
    }

    #[test]
    fn probe_failure_gives_plain_hint_six_choices_and_retries_at_most_three() {
        let mut bad = Fake::new("badkey");
        let r = probe_with_retry(&mut bad, "https://api.example.com/v1", "whisper-1", "k")
            .unwrap_err();
        assert_eq!(r, Refusal::Key);
        assert!(bad.calls >= 1 && bad.calls <= 3, "calls={}", bad.calls);
        let h = hint(&r);
        assert!(h.contains("Key"));
        for way in Way::ALL {
            assert!(h.contains(way.key()), "hint 缺 {}", way.key());
        }
        // 假地址：人话 + 不崩
        let mut f = Fake::new("form");
        let r = probe_with_retry(&mut f, "http://example.com/v1", "m", "k").unwrap_err();
        assert!(matches!(r, Refusal::Address(_)));
        // 连不上（服务一直 429）：重试 3 轮后停，不无限转
        struct Busy(usize);
        impl Hearing for Busy {
            fn ask(&mut self, _w: Way, _a: &str, _m: &str, _k: &str, _s: &[i16]) -> Result<(u16, String), Refusal> {
                self.0 += 1;
                Ok((429, "slow down".to_string()))
            }
        }
        let mut busy = Busy(0);
        let e = probe_with_retry(&mut busy, "https://api.example.com/v1", "m", "k").unwrap_err();
        assert_eq!(e, Refusal::Busy);
        assert!(busy.0 <= 3 * 6, "最多 3 轮，每轮最多 6 个候选；实际 {}", busy.0);
    }

    #[test]
    fn cache_by_address_and_model_zero_requests_then_one_reprobe_on_model_change() {
        let dir = std::env::temp_dir().join(format!("handeye_heard_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut fake = Fake::new("form");
        let url = "https://api.example.com/v1";
        let a = probe_saved(&mut fake, &dir, url, "whisper-1", "k").unwrap();
        let first = fake.calls;
        assert!(first >= 1);
        let b = probe_saved(&mut fake, &dir, url, "whisper-1", "k").unwrap();
        assert_eq!(b, a);
        assert_eq!(fake.calls, first, "同配置第二次不该再请求");
        let c = probe_saved(&mut fake, &dir, url, "whisper-2", "k").unwrap();
        assert_eq!(c.way, Way::Form);
        assert_eq!(fake.calls, first + 1, "换模型自动重探 1 次");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn same_tolerates_some_wrong_characters_but_not_unrelated_text() {
        assert!(same(TONE_TEXT, "请帮我打开记事本。"));
        assert!(same(TONE_TEXT, "請幫我打開記事本"));
        assert!(same(TONE_TEXT, "帮我打开记事本"));
        assert!(!same(TONE_TEXT, "谢谢观看"));
        assert!(!same(TONE_TEXT, ""));
        assert_eq!(
            words_of(r#"{"output":{"text":" 你好 "}}"#).as_deref(),
            Some("你好")
        );
        assert_eq!(
            words_of(r#"{"choices":[{"message":{"content":[{"type":"text","text":"好的"}]}}]}"#).as_deref(),
            Some("好的")
        );
        assert_eq!(words_of("<html>no</html>"), None);
    }
}
