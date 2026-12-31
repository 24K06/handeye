//! services.rs — 多服务商配置（T-025，学 SayHand `services.rs` 的做法自研）。
//!
//! 用户自己的服务商，每家一个小节 `[services.<代号>]`：名字、地址、各自的 Key 环境变量名、
//! 操作模型、听写模型。代号只用于小节名与 Key 变量名，永不变化；按地址判断是不是同一家，
//! 同一家的 Key 只去同一家（协议 + 主机 + 端口一致）。

#![allow(dead_code)]

/// 我们自己给 Key 变量名起的前缀；用户自己填的变量名不受此限。
const OURS: &str = "HANDEYE_KEY_";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Service {
    /// 设置里的代号（只含字母数字下划线），同时决定默认 Key 变量名。
    pub id: String,
    /// 给人看的名字。
    pub name: String,
    pub url: String,
    /// Key 的环境变量名。
    pub key_env: String,
    /// 操作模型。
    pub model: String,
    /// 听写模型。
    pub speech_model: String,
}

impl Service {
    /// 给这家服务默认的 Key 变量名。
    pub fn key_name(id: &str) -> String {
        format!("{OURS}{}", id.to_ascii_uppercase())
    }

    /// 代号能不能用（字母、数字、下划线）。
    pub fn may_be(id: &str) -> bool {
        !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    }

    /// 按地址给新服务起个代号；重名就加 _2、_3。
    pub fn id_for(url: &str, taken: impl Fn(&str) -> bool) -> String {
        let h = host(url).to_ascii_lowercase();
        let base: String = h
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        let base = if Self::may_be(&base) && !base.is_empty() {
            base
        } else {
            "own".to_string()
        };
        if !taken(&base) {
            return base;
        }
        (2..).map(|n| format!("{base}_{n}")).find(|id| !taken(id)).unwrap_or(base)
    }

    pub fn host(&self) -> String {
        host(&self.url)
    }

    /// 这个地址是不是同一家的（协议、主机、端口一致；wss 与 https 同家）。
    pub fn is_at(&self, url: &str) -> bool {
        match (place(&self.url), place(url)) {
            (Some(a), Some(b)) => a == b,
            _ => false,
        }
    }
}

/// 拆地址：协议、主机、端口。拿不到（没有协议、带用户信息）返回 None。
fn parse_url(url: &str) -> Option<(String, String, Option<u16>)> {
    let t = url.trim();
    let (scheme, rest) = t.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if !matches!(scheme.as_str(), "https" | "http" | "wss" | "ws") {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
        let (h, after) = stripped.split_once(']')?;
        let port = after.strip_prefix(':').and_then(|p| p.parse::<u16>().ok());
        (h.to_string(), port)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        let port = p.parse::<u16>().ok()?;
        (h.to_string(), Some(port))
    } else {
        (authority.to_string(), None)
    };
    if host.is_empty() {
        return None;
    }
    Some((scheme, host.to_ascii_lowercase(), port))
}

fn norm_scheme(s: &str) -> &str {
    match s {
        "wss" => "https",
        "ws" => "http",
        other => other,
    }
}

/// 地址指向哪一家：`协议://主机[:端口]`，默认端口与 wss/ws 归一。
pub fn place(url: &str) -> Option<String> {
    let (scheme, host, port) = parse_url(url)?;
    let s = norm_scheme(&scheme);
    let default = match s {
        "https" => Some(443),
        "http" => Some(80),
        _ => None,
    };
    let tail = match port {
        Some(p) if Some(p) != default => format!(":{p}"),
        _ => String::new(),
    };
    Some(format!("{s}://{host}{tail}"))
}

/// 主机（带端口，如果有的话）。
pub fn host(url: &str) -> String {
    match parse_url(url) {
        Some((_, h, Some(p))) => format!("{h}:{p}"),
        Some((_, h, None)) => h,
        None => String::new(),
    }
}

/// 从设置文本里读 `[services.<代号>]` 段。
pub fn parse_services(text: &str) -> Vec<Service> {
    let mut out: Vec<Service> = Vec::new();
    let mut cur: Option<usize> = None;
    for raw in text.lines() {
        let l = raw.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        if l.starts_with('[') && l.ends_with(']') {
            let sec = l[1..l.len() - 1].trim();
            if let Some(rest) = sec.strip_prefix("services.") {
                let id = rest.trim().to_string();
                if Service::may_be(&id) && !out.iter().any(|s| s.id == id) {
                    out.push(Service {
                        name: id.clone(),
                        key_env: Service::key_name(&id),
                        id,
                        url: String::new(),
                        model: String::new(),
                        speech_model: String::new(),
                    });
                    cur = Some(out.len() - 1);
                } else {
                    cur = None;
                }
            } else {
                cur = None;
            }
            continue;
        }
        let i = match cur {
            Some(i) => i,
            None => continue,
        };
        let (k, v) = match l.split_once('=') {
            Some(kv) => kv,
            None => continue,
        };
        let unq = v.trim().trim_matches('"').trim_matches('\'');
        match k.trim() {
            "name" => out[i].name = unq.to_string(),
            "url" => out[i].url = unq.to_string(),
            "key_env" => {
                if !unq.is_empty() {
                    out[i].key_env = unq.to_string();
                }
            }
            "model" => out[i].model = unq.to_string(),
            "speech_model" => out[i].speech_model = unq.to_string(),
            _ => {}
        }
    }
    out
}

fn quoted(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// 把服务商列表写回设置文本（每段一个小节）。
pub fn render_services(list: &[Service]) -> String {
    let mut out = String::new();
    for s in list {
        if !Service::may_be(&s.id) {
            continue;
        }
        out.push_str(&format!("[services.{}]\n", s.id));
        out.push_str(&format!("name = {}\n", quoted(&s.name)));
        out.push_str(&format!("url = {}\n", quoted(&s.url)));
        out.push_str(&format!("key_env = {}\n", quoted(&s.key_env)));
        out.push_str(&format!("model = {}\n", quoted(&s.model)));
        out.push_str(&format!("speech_model = {}\n\n", quoted(&s.speech_model)));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_goes_nowhere_else() {
        let own = Service {
            url: "https://a.example/v1".into(),
            ..Service::default()
        };
        for same in ["https://A.example/v2/ ", "https://a.example:443", "wss://a.example/v1/realtime"] {
            assert!(own.is_at(same), "{same}");
        }
        for other in [
            "https://b.example/v1",
            "http://a.example/v1",
            "ws://a.example/v1",
            "https://a.example:8443/v1",
            "https://a.example.b.example",
            "https://a.example@b.example/",
            "a.example",
            "",
        ] {
            assert!(!own.is_at(other), "{other}");
        }
        assert!(!Service::default().is_at(""), "啥都没有不算同一家");
        assert_eq!(place("wss://a.example:443/x"), Some("https://a.example".into()));
        assert_eq!(place("http://127.0.0.1:11434/v1"), Some("http://127.0.0.1:11434".into()));
    }

    #[test]
    fn a_new_one_is_called_after_its_address() {
        let of = |url: &str, there: &[&str]| Service::id_for(url, |id| there.contains(&id));
        assert_eq!(of("https://OpenRouter.ai/api/v1", &[]), "openrouter_ai");
        assert_eq!(of("https://openrouter.ai/api/v1", &["openrouter_ai", "openrouter_ai_2"]), "openrouter_ai_3");
        assert_eq!(of("http://127.0.0.1:11434/v1", &[]), "127_0_0_1_11434");
        assert_eq!(of("", &[]), "own");
        assert_eq!(Service::key_name("openrouter_ai_3"), "HANDEYE_KEY_OPENROUTER_AI_3");
        assert!(["", "a.b", "a-b", "千问", "a b"].iter().all(|id| !Service::may_be(id)));
        assert!(Service::may_be("openrouter_ai_3"));
    }

    #[test]
    fn services_are_parsed_and_rendered() {
        let text = "\
[model]
model = \"m\"

[services.openrouter]
name = \"OpenRouter\"
url = \"https://openrouter.ai/api/v1\"
model = \"qwen/qwen3-vl\"

[services.local]
url = \"http://127.0.0.1:11434/v1\"
key_env = \"MY_LOCAL_KEY\"
model = \"qwen2.5vl\"
speech_model = \"whisper\"
";
        let list = parse_services(text);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, "openrouter");
        assert_eq!(list[0].name, "OpenRouter");
        assert_eq!(list[0].key_env, "HANDEYE_KEY_OPENROUTER", "没写 key_env 用默认名");
        assert_eq!(list[0].url, "https://openrouter.ai/api/v1");
        assert_eq!(list[1].key_env, "MY_LOCAL_KEY");
        assert_eq!(list[1].speech_model, "whisper");
        // 写回再读，内容不变
        let again = parse_services(&render_services(&list));
        assert_eq!(again, list);
        // 坏代号跳过
        let bad = parse_services("[services.a.b]\nurl = \"https://x\"\n");
        assert!(bad.is_empty());
    }
}
