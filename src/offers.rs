//! offers.rs — 模型清单（T-025，学 SayHand `offers.rs` 的做法自研）。
//!
//! 从服务商的 `/models` 接口把模型名字拉下来给用户选：只看不改，失败不崩——
//! 清单拉不到时给一句人话提示，名字手动填。能干活（看图、工具）的排前面，
//! 明显是画图 / 嵌入 / 语音 / 审核的排后面或直接不列。

#![allow(dead_code)]

use crate::wire::Json;
use std::collections::HashSet;

/// 拉清单最多等这么久（秒）。
pub const PATIENCE_SECS: u64 = 5;

/// 列表里的一项。`id` 是请求时用的名字，`full` 是服务商展示的全名（没区别就是空）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Offer {
    pub id: String,
    pub full: String,
}

/// 拉清单失败的原因。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OfferError {
    Unreachable,
    Key,
    Busy,
    /// 地址不是模型清单接口（或返回的不是 JSON）。
    NotAnApi,
    /// 拉到了但是空的。
    Empty,
    Other(String),
}

/// 一句人话；都带“可以手填”。
pub fn hint(e: &OfferError) -> String {
    let s = match e {
        OfferError::Unreachable => "连不上，模型清单没拉到；可以直接手填模型名字",
        OfferError::Key => "Key 无效，模型清单没拉到；可以直接手填模型名字",
        OfferError::Busy => "服务正忙，模型清单没拉到；可以直接手填模型名字",
        OfferError::NotAnApi => "这个地址没有模型清单接口，可以直接手填模型名字",
        OfferError::Empty => "模型清单是空的，可以直接手填模型名字",
        OfferError::Other(_) => "模型清单没拉到，可以直接手填模型名字",
    };
    s.to_string()
}

/// 谁来发这个 GET（生产走 curl，测试走假服务）。
pub trait Listing {
    fn get(&mut self, url: &str, key: &str) -> Result<(u16, String), OfferError>;
}

fn s(x: &str) -> Json {
    Json::Str(x.to_string())
}

/// 把用户填的地址化成可能的清单地址（最可能的在前）：都只去用户填的那个服务，Key 不外发到别处。
pub fn places(written: &str) -> Vec<String> {
    let raw = written.trim();
    if raw.is_empty() {
        return Vec::new();
    }
    let normalized = if let Some(r) = raw.strip_prefix("wss://") {
        format!("https://{r}")
    } else if let Some(r) = raw.strip_prefix("ws://") {
        format!("http://{r}")
    } else {
        raw.to_string()
    };
    let noq = normalized.split(['?', '#']).next().unwrap_or("").trim_end_matches('/');
    let (scheme, rest) = match noq.split_once("://") {
        Some(x) => x,
        None => return Vec::new(),
    };
    if !matches!(scheme, "http" | "https") {
        return Vec::new();
    }
    let (host, path) = match rest.split_once('/') {
        Some((h, p)) => (h, format!("/{p}")),
        None => (rest, String::new()),
    };
    if host.is_empty() {
        return Vec::new();
    }
    // 地址写的是功能尾巴（聊天 / 听写 / 实时线），清单不在那条路上
    let mut base = path.clone();
    for tail in ["/chat/completions", "/responses", "/audio/transcriptions", "/realtime"] {
        if let Some(p) = base.strip_suffix(tail) {
            base = p.to_string();
            break;
        }
    }
    let origin = format!("{scheme}://{host}");
    let mut out: Vec<String> = Vec::new();
    let mut push = |u: String| {
        if !out.contains(&u) {
            out.push(u);
        }
    };
    if host.to_ascii_lowercase().ends_with(".aliyuncs.com") {
        push(format!("{origin}/api/v1/models?page_no=1&page_size=100"));
    }
    if base.ends_with("/models") {
        push(format!("{origin}{base}"));
    } else if base.is_empty() || base == "/" {
        push(format!("{origin}/v1/models"));
        push(format!("{origin}/models"));
    } else {
        push(format!("{origin}{base}/models"));
        push(format!("{origin}/v1/models"));
        push(format!("{origin}/models"));
    }
    out
}

/// 解析清单回话：认 `{"data":[...]}` / `{"models":[...]}` / `{"output":{"models":[...]}}` / 直接数组。
pub fn parse_list(body: &str) -> Option<Vec<Offer>> {
    let v = Json::parse(body).ok()?;
    let arr: &Vec<Json> = match &v {
        Json::Arr(a) => a,
        Json::Obj(_) => v
            .get("data")
            .or_else(|| v.get("models"))
            .or_else(|| v.get("output").and_then(|o| o.get("models")))
            .and_then(|x| x.as_arr())?,
        _ => return None,
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for m in arr {
        let id = match m {
            Json::Str(t) => t.trim().to_string(),
            _ => m
                .get("id")
                .or_else(|| m.get("model"))
                .or_else(|| m.get("name"))
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim()
                .to_string(),
        };
        if id.is_empty() || !seen.insert(id.clone()) {
            continue;
        }
        let full = match m {
            Json::Obj(_) => ["display_name", "name"]
                .iter()
                .find_map(|k| m.get(k).and_then(|x| x.as_str()))
                .unwrap_or("")
                .trim()
                .to_string(),
            _ => String::new(),
        };
        let full = if full.is_empty() || full.eq_ignore_ascii_case(&id) {
            String::new()
        } else {
            full
        };
        out.push(Offer { id, full });
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// 明显不是用来操作电脑的（这类不列）。
const NO_WORKER: [&str; 11] = [
    "image",
    "embedding",
    "embeddings",
    "rerank",
    "moderation",
    "video",
    "transcribe",
    "transcription",
    "audio",
    "tts",
    "speech",
];
/// 名字里带这些词的排后面。
const ELSE: [&str; 14] = [
    "embed", "embedding", "rerank", "moderation", "tts", "image", "images", "dall", "flux", "video", "whisper", "asr", "audio", "speech",
];

fn named(id: &str, words: &[&str]) -> bool {
    id.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .any(|w| words.contains(&w))
}

/// 能拿来操作电脑的模型，可能的排前面（其余保持服务商给的顺序）。
pub fn for_work(list: &[Offer]) -> Vec<Offer> {
    let kept: Vec<&Offer> = list.iter().filter(|o| !named(&o.id, &NO_WORKER)).collect();
    let mut first: Vec<Offer> = kept
        .iter()
        .filter(|o| !named(&o.id, &ELSE))
        .map(|o| (*o).clone())
        .collect();
    let rest: Vec<Offer> = kept
        .iter()
        .filter(|o| named(&o.id, &ELSE))
        .map(|o| (*o).clone())
        .collect();
    first.extend(rest);
    first
}

fn status_error(code: u16, body: &str) -> OfferError {
    let low = body.to_lowercase();
    let has = |ws: &[&str]| ws.iter().any(|w| low.contains(w));
    if has(&["insufficient_quota", "insufficient balance", "余额", "欠费"]) {
        return OfferError::Other("账户余额不足".into());
    }
    match code {
        401 | 403 => OfferError::Key,
        429 => OfferError::Busy,
        300..=399 | 404 | 405 | 410 | 501 => OfferError::NotAnApi,
        _ => OfferError::Other(format!("HTTP {code}")),
    }
}

/// 拉清单：依次试候选地址，拿到能给用户看的列表就停。
pub fn fetch(l: &mut dyn Listing, written: &str, key: &str) -> Result<Vec<Offer>, OfferError> {
    let urls = places(written);
    if urls.is_empty() {
        return Err(OfferError::NotAnApi);
    }
    let mut last = OfferError::NotAnApi;
    for url in urls {
        match l.get(&url, key) {
            Ok((code, body)) => {
                if (200..300).contains(&code) {
                    if let Some(list) = parse_list(&body) {
                        let list = for_work(&list);
                        if !list.is_empty() {
                            return Ok(list);
                        }
                    }
                    last = OfferError::NotAnApi;
                } else {
                    let e = status_error(code, &body);
                    if matches!(e, OfferError::Key | OfferError::Busy) {
                        return Err(e);
                    }
                    last = e;
                }
            }
            Err(e) => {
                if matches!(e, OfferError::Key | OfferError::Unreachable) {
                    return Err(e);
                }
                last = e;
            }
        }
    }
    Err(last)
}

/// 手填的名字也算一项。
pub fn typed_offer(model: &str) -> Vec<Offer> {
    let t = model.trim();
    if t.is_empty() {
        Vec::new()
    } else {
        vec![Offer {
            id: t.to_string(),
            full: String::new(),
        }]
    }
}

/// 拉清单的结果：成功给列表；失败给空列表 + 一句提示（手填的名字放进列表里，保证有得选）。
#[derive(Clone, Debug, PartialEq)]
pub struct Listed {
    pub offers: Vec<Offer>,
    pub note: Option<String>,
}

pub fn fetch_or_typed(l: &mut dyn Listing, written: &str, key: &str, typed: &str) -> Listed {
    match fetch(l, written, key) {
        Ok(list) if !list.is_empty() => Listed { offers: list, note: None },
        Ok(_) => Listed {
            offers: typed_offer(typed),
            note: Some(hint(&OfferError::Empty)),
        },
        Err(e) => Listed {
            offers: typed_offer(typed),
            note: Some(hint(&e)),
        },
    }
}

// ---------- 真实运输（curl GET） ----------

pub struct CurlListing {
    pub timeout_secs: u64,
}

impl Listing for CurlListing {
    fn get(&mut self, url: &str, key: &str) -> Result<(u16, String), OfferError> {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let mut cfg = format!("url = {:?}\nmax-time = {}\n", url, self.timeout_secs);
        let k = key.trim();
        if !k.is_empty() {
            cfg.push_str(&format!("header = {:?}\n", format!("Authorization: Bearer {k}")));
        }
        cfg.push_str(&crate::proxy::curl_for(url));
        let mut child = Command::new("curl")
            .args(["-sS", "-K", "-", "-w", "\\n%{http_code}"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|_| OfferError::Unreachable)?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(cfg.as_bytes());
        }
        let out = child.wait_with_output().map_err(|_| OfferError::Unreachable)?;
        if !out.status.success() {
            return Err(OfferError::Unreachable);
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

    struct Fake {
        mode: &'static str,
        urls: Vec<String>,
    }

    impl Listing for Fake {
        fn get(&mut self, url: &str, _key: &str) -> Result<(u16, String), OfferError> {
            self.urls.push(url.to_string());
            match self.mode {
                "ok" => Ok((
                    200,
                    r#"{"data":[{"id":"text-embedding-3"},{"id":"whisper-1"},{"id":"qwen-vl-max"},{"id":"qwen-max"}]}"#.to_string(),
                )),
                "array" => Ok((200, r#"["model-a","model-b"]"#.to_string())),
                "html" => Ok((200, "<html><body>welcome</body></html>".to_string())),
                "401" => Ok((401, r#"{"error":{"message":"invalid api key"}}"#.to_string())),
                "busy" => Ok((429, "slow down".to_string())),
                _ => Err(OfferError::Unreachable),
            }
        }
    }

    #[test]
    fn places_try_the_service_itself_first() {
        assert_eq!(
            places("https://api.example.com/v1"),
            vec!["https://api.example.com/v1/models", "https://api.example.com/models"]
        );
        assert_eq!(
            places("https://api.example.com/v1/chat/completions"),
            vec!["https://api.example.com/v1/models", "https://api.example.com/models"]
        );
        assert_eq!(
            places("https://api.example.com"),
            vec!["https://api.example.com/v1/models", "https://api.example.com/models"]
        );
        let ali = places("https://dashscope.aliyuncs.com/compatible-mode/v1");
        assert_eq!(ali[0], "https://dashscope.aliyuncs.com/api/v1/models?page_no=1&page_size=100");
        assert!(ali.contains(&"https://dashscope.aliyuncs.com/compatible-mode/v1/models".to_string()));
        // 实时线地址也认得
        assert_eq!(
            places("wss://api.example.com/v1/realtime?model=m"),
            vec!["https://api.example.com/v1/models", "https://api.example.com/models"]
        );
        assert!(places("").is_empty());
        assert!(places("not a url").is_empty());
    }

    #[test]
    fn lists_are_read_and_work_models_come_first() {
        let body = r#"{"data":[{"id":"text-embedding-3"},{"id":"whisper-1"},{"id":"qwen-vl-max"},{"id":"qwen-max"},{"id":"qwen-vl-max"}]}"#;
        let list = parse_list(body).unwrap();
        assert_eq!(list.len(), 4, "重复的去重");
        let work = for_work(&list);
        let ids: Vec<&str> = work.iter().map(|o| o.id.as_str()).collect();
        assert_eq!(ids, vec!["qwen-vl-max", "qwen-max", "whisper-1"], "嵌入模型不列，语音类排后");
        assert!(parse_list(r#"{"models":[{"name":"m1","display_name":"Model One"}]}"#).is_some());
        assert!(parse_list(r#"{"output":{"models":[{"id":"a"}]}}"#).is_some());
        assert_eq!(parse_list(r#"["a","b"]"#).unwrap().len(), 2);
        assert!(parse_list("<html>no</html>").is_none());
        // 假服务走整条链路
        let mut f = Fake { mode: "ok", urls: vec![] };
        let got = fetch(&mut f, "https://api.example.com/v1", "k").unwrap();
        assert_eq!(got[0].id, "qwen-vl-max");
        assert!(f.urls[0].ends_with("/v1/models"));
    }

    #[test]
    fn failed_list_never_crashes_and_always_leaves_a_typed_way_3_of_3() {
        for mode in ["down", "401", "html"] {
            let mut f = Fake { mode, urls: vec![] };
            let r = fetch_or_typed(&mut f, "https://api.example.com/v1", "sk-1234567890", "my-model");
            assert_eq!(r.offers, vec![Offer { id: "my-model".into(), full: String::new() }], "{mode} 可手填");
            let note = r.note.expect("要有 1 条提示");
            assert_eq!(note.lines().count(), 1, "恰好 1 行提示: {note}");
            assert!(note.contains("手填"), "{note}");
            assert!(!note.contains("sk-1234567890"));
        }
        // 成功时不打扰（提示 0 条）
        let mut ok = Fake { mode: "array", urls: vec![] };
        let r = fetch_or_typed(&mut ok, "https://api.example.com/v1", "k", "my-model");
        assert!(r.note.is_none());
        assert_eq!(r.offers.len(), 2);
    }
}
