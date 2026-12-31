//! proxy.rs — 代理路由（T-027，学 SayHand `proxy.rs` 的做法自研）。
//!
//! 默认跟随系统代理（Windows 注册表 HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings
//! 的 ProxyEnable / ProxyServer / ProxyOverride），设置里可以把代理关掉（直连）或指定一个 HTTP 代理。
//! * 本地地址（localhost / 127.* / ::1）永远不走代理；
//! * 支持系统代理的 `http=...;https=...` 多段写法与 `ProxyOverride` 绕过规则（`<local>`、通配符 `*`、带端口）；
//! * curl 请求：给出配置行 `proxy = "http://..."` 或 `noproxy = "*"`（彻底不走、连环境变量代理也不走）；
//! * WebSocket：经 HTTP 代理用 `CONNECT host:port` 建隧道，`ws://` 明文 / `wss://` TLS 都在隧道里端到端做。

#![allow(dead_code)]

use std::io::{Read, Write};
use std::net::{IpAddr, TcpStream};
use std::sync::RwLock;
use std::time::Duration;

/// 代理怎么走。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Mode {
    /// 永远不走代理（直连）。
    Direct,
    /// 跟随系统代理（默认）。
    System,
    /// 固定用这个 HTTP 代理（`http://host[:port]`）。
    Fixed(String),
}

/// 系统代理（Windows 注册表里的两份值）。
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Sys {
    /// `ProxyServer`：单个地址，或 `http=a;https=b` 分号分隔。
    pub server: String,
    /// `ProxyOverride`：分号分隔的绕过清单。
    pub bypass: String,
}

static MODE: RwLock<Mode> = RwLock::new(Mode::System);

pub fn set_mode(m: Mode) {
    if let Ok(mut g) = MODE.write() {
        *g = m;
    }
}

pub fn mode() -> Mode {
    MODE.read().map(|g| g.clone()).unwrap_or(Mode::System)
}

/// 设置里怎么写：空 = 跟随系统；`none` = 关闭（直连）；否则是一个 HTTP 代理地址（不带用户名密码）。
pub fn parse(text: &str) -> Result<Mode, String> {
    let v = text.trim();
    if v.is_empty() {
        return Ok(Mode::System);
    }
    if v.eq_ignore_ascii_case("none") || v.eq_ignore_ascii_case("off") || v.eq_ignore_ascii_case("direct") {
        return Ok(Mode::Direct);
    }
    Ok(Mode::Fixed(parse_addr(v)?))
}

const BAD: &str = "代理地址只填 HTTP 代理，例如 http://127.0.0.1:7890（不带用户名、密码或路径）；留空跟随系统代理，填 none 为直连";

/// 校验并规范化代理地址为 `http://host[:port]`。
pub fn parse_addr(value: &str) -> Result<String, String> {
    let v = value.trim();
    let had_scheme = v.starts_with("http://");
    let rest = v.strip_prefix("http://").unwrap_or(v);
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    // 没写 http:// 就必须带端口（免得不小心把一句话当代理地址）
    if !had_scheme && !rest.contains(':') {
        return Err(BAD.to_string());
    }
    if rest.is_empty() || rest.contains(['/', '@', '?', '#', '\\']) || rest.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(BAD.to_string());
    }
    let (host, port) = if let Some(after) = rest.strip_prefix('[') {
        match after.split_once(']') {
            Some((h, tail)) => {
                let p = match tail.strip_prefix(':') {
                    Some(p) => Some(p),
                    None if tail.is_empty() => None,
                    None => return Err(BAD.to_string()),
                };
                (h.to_string(), p)
            }
            None => return Err(BAD.to_string()),
        }
    } else if let Some((h, p)) = rest.rsplit_once(':') {
        (h.to_string(), Some(p))
    } else {
        (rest.to_string(), None)
    };
    if host.is_empty() {
        return Err(BAD.to_string());
    }
    let port: u16 = match port {
        Some(p) => match p.parse::<u16>() {
            Ok(n) if n > 0 => n,
            _ => return Err(BAD.to_string()),
        },
        None => 80,
    };
    let shown = if host.contains(':') { format!("[{host}]") } else { host };
    if port == 80 {
        Ok(format!("http://{shown}"))
    } else {
        Ok(format!("http://{shown}:{port}"))
    }
}

fn split_addr(proxy: &str) -> Option<(String, u16)> {
    let rest = proxy.trim().strip_prefix("http://").unwrap_or(proxy.trim());
    if let Some(after) = rest.strip_prefix('[') {
        let (h, tail) = after.split_once(']')?;
        let port = tail.strip_prefix(':').and_then(|p| p.parse::<u16>().ok()).unwrap_or(80);
        return Some((h.to_string(), port));
    }
    match rest.rsplit_once(':') {
        Some((h, p)) => Some((h.to_string(), p.parse::<u16>().ok()?)),
        None => Some((rest.to_string(), 80)),
    }
}

/// 是不是本机地址（本地永远不走代理）。
pub fn is_local(host: &str) -> bool {
    let h = host.trim().trim_matches(['[', ']']);
    h.eq_ignore_ascii_case("localhost") || h.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn normalized_scheme(scheme: &str) -> &'static str {
    match scheme.to_ascii_lowercase().as_str() {
        "https" | "wss" => "https",
        _ => "http",
    }
}

/// 从 `ProxyServer` 里按协议挑一个代理：`http=a;https=b` 或单个地址。
pub fn pick_server(server: &str, scheme: &str) -> Option<String> {
    let want = normalized_scheme(scheme);
    let mut matched = None;
    let mut bare = None;
    for part in server.split(';').map(str::trim).filter(|p| !p.is_empty()) {
        if let Some((k, v)) = part.split_once('=') {
            if k.trim().eq_ignore_ascii_case(want) {
                matched = parse_addr(v).ok();
            }
        } else if bare.is_none() {
            bare = parse_addr(part).ok();
        }
    }
    matched.or(bare)
}

/// 大小写不敏感通配：`*` 匹配任意一串。
fn wildcard(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().map(|c| c.to_ascii_lowercase()).collect();
    let t: Vec<char> = text.chars().map(|c| c.to_ascii_lowercase()).collect();
    let (mut pi, mut ti, mut star, mut mark) = (0usize, 0usize, None, 0usize);
    while ti < t.len() {
        if pi < p.len() && p[pi] == t[ti] {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            pi += 1;
            mark = ti;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// 是否命中 `ProxyOverride` 的绕过规则。
pub fn bypassed(list: &str, scheme: &str, host: &str, port: Option<u16>) -> bool {
    let host = host.trim().trim_matches(['[', ']']);
    let want = normalized_scheme(scheme);
    for rule in list.split(';').map(str::trim).filter(|r| !r.is_empty()) {
        if rule.eq_ignore_ascii_case("<local>") {
            if !host.contains('.') && !host.contains(':') {
                return true;
            }
            continue;
        }
        let rest = match rule.split_once("://") {
            Some((s, r)) => {
                if normalized_scheme(s) != want {
                    continue;
                }
                r
            }
            None => rule,
        };
        let rest = rest.split('/').next().unwrap_or(rest);
        let (pattern, rule_port) = if let Some(after) = rest.strip_prefix('[') {
            match after.split_once(']') {
                Some((h, tail)) => (h, tail.strip_prefix(':').and_then(|p| p.parse::<u16>().ok())),
                None => (rest, None),
            }
        } else if rest.matches(':').count() == 1 {
            match rest.rsplit_once(':') {
                Some((h, p)) => match p.parse::<u16>() {
                    Ok(n) => (h, Some(n)),
                    Err(_) => (rest, None),
                },
                None => (rest, None),
            }
        } else {
            (rest, None)
        };
        if let Some(p) = rule_port {
            if port != Some(p) {
                continue;
            }
        }
        if wildcard(pattern, host) {
            return true;
        }
    }
    false
}

/// 这个请求该用哪个代理（纯函数：模式与系统值都传进来）。
pub fn resolve(mode: &Mode, sys: Option<&Sys>, scheme: &str, host: &str, port: Option<u16>) -> Option<String> {
    if is_local(host) {
        return None;
    }
    match mode {
        Mode::Direct => None,
        Mode::Fixed(p) => Some(p.clone()),
        Mode::System => {
            let sys = sys?;
            if bypassed(&sys.bypass, scheme, host, port) {
                return None;
            }
            pick_server(&sys.server, scheme)
        }
    }
}

/// 系统代理（Windows 注册表，改完切换马上能读到）。
#[cfg(windows)]
pub fn system_now() -> Option<Sys> {
    use windows::core::PCWSTR;
    use windows::Win32::System::Registry::{
        RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ,
    };
    fn dword(sub: &[u16], name: &str) -> Option<u32> {
        let n: Vec<u16> = format!("{name}\0").encode_utf16().collect();
        let mut v = 0u32;
        let mut len = std::mem::size_of::<u32>() as u32;
        let rc = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                PCWSTR::from_raw(sub.as_ptr()),
                PCWSTR::from_raw(n.as_ptr()),
                RRF_RT_REG_DWORD,
                None,
                Some((&mut v as *mut u32).cast()),
                Some(&mut len),
            )
        };
        (rc.0 == 0).then_some(v)
    }
    fn text(sub: &[u16], name: &str) -> Option<String> {
        let n: Vec<u16> = format!("{name}\0").encode_utf16().collect();
        let kinds = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ;
        let mut buf = [0u16; 1024];
        let mut len = (buf.len() * 2) as u32;
        let rc = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                PCWSTR::from_raw(sub.as_ptr()),
                PCWSTR::from_raw(n.as_ptr()),
                kinds,
                None,
                Some(buf.as_mut_ptr().cast()),
                Some(&mut len),
            )
        };
        if rc.0 != 0 {
            return None;
        }
        let k = (len as usize / 2).min(buf.len());
        Some(String::from_utf16_lossy(&buf[..k]).trim_end_matches('\0').trim().to_string())
    }
    let sub: Vec<u16> = "Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings\0"
        .encode_utf16()
        .collect();
    if dword(&sub, "ProxyEnable").unwrap_or(0) == 0 {
        return None;
    }
    let server = text(&sub, "ProxyServer")?;
    if server.is_empty() {
        return None;
    }
    let bypass = text(&sub, "ProxyOverride").unwrap_or_default();
    Some(Sys { server, bypass })
}

#[cfg(not(windows))]
pub fn system_now() -> Option<Sys> {
    None
}

/// 从 URL 里拆出（协议、主机、端口）。
fn url_parts(url: &str) -> Option<(String, String, Option<u16>)> {
    let (scheme, rest) = url.trim().split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    if let Some(after) = authority.strip_prefix('[') {
        let (h, tail) = after.split_once(']')?;
        let port = tail.strip_prefix(':').and_then(|p| p.parse::<u16>().ok());
        return Some((scheme.to_ascii_lowercase(), h.to_string(), port));
    }
    match authority.rsplit_once(':') {
        Some((h, p)) => match p.parse::<u16>() {
            Ok(n) => Some((scheme.to_ascii_lowercase(), h.to_string(), Some(n))),
            Err(_) => Some((scheme.to_ascii_lowercase(), authority.to_string(), None)),
        },
        None => Some((scheme.to_ascii_lowercase(), authority.to_string(), None)),
    }
}

/// 给 curl 的配置行：走代理就 `proxy = "..."`，不走就 `noproxy = "*"`（把环境变量里的代理也关掉）。
pub fn curl_extra(mode: &Mode, sys: Option<&Sys>, url: &str) -> String {
    let Some((scheme, host, port)) = url_parts(url) else {
        return "noproxy = \"*\"\n".to_string();
    };
    match resolve(mode, sys, &scheme, &host, port) {
        Some(p) => format!("proxy = {:?}\n", p),
        None => "noproxy = \"*\"\n".to_string(),
    }
}

/// 按当前设置给这个 URL 生成 curl 配置行。
pub fn curl_for(url: &str) -> String {
    curl_extra(&mode(), system_now().as_ref(), url)
}

/// 经（或不经过）代理连 WebSocket：`ws://` 明文 / `wss://` TLS 都在隧道里做。
pub fn connect_ws(
    req: tungstenite::http::Request<()>,
) -> Result<tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>, String> {
    connect_ws_with(req, &mode(), system_now().as_ref())
}

/// 同上，但模式与系统值由调用方给（测试用）。
pub fn connect_ws_with(
    req: tungstenite::http::Request<()>,
    mode: &Mode,
    sys: Option<&Sys>,
) -> Result<tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>, String> {
    let uri = req.uri().clone();
    let scheme = uri.scheme_str().unwrap_or("wss").to_string();
    let host = uri
        .host()
        .ok_or("缺少主机名")?
        .trim_matches(['[', ']'])
        .to_string();
    let port = uri
        .port_u16()
        .unwrap_or(if scheme == "wss" { 443 } else { 80 });
    match resolve(mode, sys, &scheme, &host, Some(port)) {
        None => tungstenite::connect(req)
            .map(|(ws, _resp)| ws)
            .map_err(|e| format!("连不上：{e}")),
        Some(proxy) => {
            let (ph, pp) = split_addr(&proxy).ok_or("代理地址不对")?;
            let mut s = TcpStream::connect((ph.as_str(), pp)).map_err(|e| format!("连不上代理：{e}"))?;
            let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
            let target = format!("{host}:{port}");
            s.write_all(format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n").as_bytes())
                .map_err(|e| format!("代理写不进：{e}"))?;
            let mut head = Vec::new();
            let mut b = [0u8; 1];
            loop {
                match s.read(&mut b) {
                    Ok(0) => return Err("代理断开了".to_string()),
                    Ok(_) => {
                        head.push(b[0]);
                        if head.ends_with(b"\r\n\r\n") {
                            break;
                        }
                        if head.len() > 16384 {
                            return Err("代理回应太长".to_string());
                        }
                    }
                    Err(e) => return Err(format!("代理没回话：{e}")),
                }
            }
            let text = String::from_utf8_lossy(&head);
            let first = text.lines().next().unwrap_or("");
            let code: u16 = first
                .split_whitespace()
                .nth(1)
                .and_then(|x| x.parse().ok())
                .unwrap_or(0);
            if !(200..300).contains(&code) {
                return Err(format!("代理拒绝连接（{code}）"));
            }
            let _ = s.set_read_timeout(None);
            let (ws, _resp) = tungstenite::client_tls_with_config(req, s, None, None)
                .map_err(|e| format!("代理隧道上握手失败：{e}"))?;
            Ok(ws)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::thread;

    fn sys(server: &str, bypass: &str) -> Sys {
        Sys {
            server: server.to_string(),
            bypass: bypass.to_string(),
        }
    }

    #[test]
    fn parse_and_resolve_modes_3_of_3() {
        assert_eq!(parse("").unwrap(), Mode::System);
        assert_eq!(parse("  ").unwrap(), Mode::System);
        assert_eq!(parse("none").unwrap(), Mode::Direct);
        assert_eq!(parse(" NONE ").unwrap(), Mode::Direct);
        assert_eq!(parse("127.0.0.1:7890").unwrap(), Mode::Fixed("http://127.0.0.1:7890".into()));
        assert_eq!(parse("http://localhost/").unwrap(), Mode::Fixed("http://localhost".into()));
        assert_eq!(parse("http://[::1]:8080").unwrap(), Mode::Fixed("http://[::1]:8080".into()));
        for bad in ["invalid", "http://", "socks5://localhost", "http://a:b@host", "http://host:0", "http://host:65536", "http://host/x", "http://host?q", "http://host#x"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        assert!(is_local("localhost") && is_local("127.0.0.2") && is_local("[::1]"));
        assert!(!is_local("localhost.example.com"));

        // 系统代理：按协议挑，绕过规则生效，本地地址不走
        let s = sys(
            "http=127.0.0.1:7890;https=127.0.0.1:7891;socks=127.0.0.1:7892",
            "localhost;127.*;*.local;api.deepseek.com;https://direct.example:8443;<local>",
        );
        assert_eq!(resolve(&Mode::System, Some(&s), "https", "api.openai.com", Some(443)).unwrap(), "http://127.0.0.1:7891");
        assert_eq!(resolve(&Mode::System, Some(&s), "wss", "api.openai.com", Some(443)).unwrap(), "http://127.0.0.1:7891");
        assert_eq!(resolve(&Mode::System, Some(&s), "http", "api.openai.com", Some(80)).unwrap(), "http://127.0.0.1:7890");
        assert_eq!(resolve(&Mode::System, Some(&s), "ws", "api.openai.com", Some(80)).unwrap(), "http://127.0.0.1:7890");
        // 只写一个地址时所有协议都用它
        let bare = sys("127.0.0.1:7897", "");
        assert_eq!(resolve(&Mode::System, Some(&bare), "https", "api.openai.com", Some(443)).unwrap(), "http://127.0.0.1:7897");
        // 只有 socks 的算没有 HTTP 代理
        let socks = sys("socks=127.0.0.1:1080", "");
        assert_eq!(resolve(&Mode::System, Some(&socks), "https", "api.openai.com", Some(443)), None);
        for (scheme, host, port) in [
            ("https", "localhost", Some(443)),
            ("https", "127.0.0.1", Some(443)),
            ("https", "api.deepseek.com", Some(443)),
            ("https", "printer.local", Some(443)),
            ("https", "intranet", Some(443)),
            ("https", "direct.example", Some(8443)),
        ] {
            assert_eq!(resolve(&Mode::System, Some(&s), scheme, host, port), None, "{scheme}://{host}:{port:?}");
        }
        assert!(resolve(&Mode::System, Some(&s), "https", "direct.example", Some(443)).is_some());
        assert!(resolve(&Mode::System, Some(&s), "http", "direct.example", Some(8443)).is_some());
        // 指定代理压过系统代理；直连彻底关闭；本地仍然不走
        let fixed = Mode::Fixed("http://127.0.0.1:9000".into());
        assert_eq!(resolve(&fixed, Some(&s), "https", "api.deepseek.com", Some(443)).unwrap(), "http://127.0.0.1:9000");
        assert_eq!(resolve(&fixed, Some(&s), "https", "127.0.0.1", Some(443)), None);
        assert_eq!(resolve(&Mode::Direct, Some(&s), "https", "api.openai.com", Some(443)), None);
        // curl 配置行
        assert_eq!(curl_extra(&Mode::Direct, Some(&s), "https://api.openai.com/v1").trim(), "noproxy = \"*\"");
        assert_eq!(curl_extra(&Mode::System, Some(&s), "https://api.openai.com/v1").trim(), "proxy = \"http://127.0.0.1:7891\"");
        assert_eq!(curl_extra(&Mode::System, Some(&s), "https://api.deepseek.com/v1").trim(), "noproxy = \"*\"");
        assert_eq!(curl_extra(&fixed, None, "https://api.openai.com/v1").trim(), "proxy = \"http://127.0.0.1:9000\"");
    }

    /// 用 curl 发一个 GET（配置行走 stdin，不上命令行），返回 HTTP 状态码（0 = 请求没成）。
    fn curl_get(url: &str, extra: &str) -> u16 {
        use std::process::{Command, Stdio};
        let cfg = format!("url = {:?}\nmax-time = 8\nsilent\n{}", url, extra);
        let mut child = match Command::new("curl").args(["-sS", "-K", "-", "-o", if cfg!(windows) { "NUL" } else { "/dev/null" }, "-w", "%{http_code}"]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn() {
            Ok(c) => c,
            Err(_) => return 0,
        };
        if let Some(mut sin) = child.stdin.take() {
            let _ = sin.write_all(cfg.as_bytes());
        }
        match child.wait_with_output() {
            Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().parse::<u16>().unwrap_or(0),
            _ => 0,
        }
    }

    /// 假代理：收下 HTTP 代理请求（`GET http://...`），记下首行，回 204。
    fn fake_proxy() -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen2 = seen.clone();
        thread::spawn(move || {
            for s in l.incoming() {
                let mut sock = match s {
                    Ok(s) => s,
                    Err(_) => break,
                };
                let seen3 = seen2.clone();
                thread::spawn(move || {
                    let mut buf = [0u8; 2048];
                    let n = match sock.read(&mut buf) {
                        Ok(n) if n > 0 => n,
                        _ => return,
                    };
                    let text = String::from_utf8_lossy(&buf[..n]).to_string();
                    if let Some(first) = text.lines().next() {
                        seen3.lock().unwrap().push(first.to_string());
                    }
                    let _ = sock.write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                });
            }
        });
        (format!("http://{}", addr), seen)
    }

    #[test]
    fn http_requests_actually_go_through_proxy_3_of_3() {
        let (proxy, seen) = fake_proxy();
        let proxy_sys = sys(&proxy.replace("http://", ""), "");
        let target = "http://example.invalid/v1/models";

        // 1) 系统代理：请求经代理出去
        let extra = curl_extra(&Mode::System, Some(&proxy_sys), target);
        assert!(extra.contains("proxy ="), "{extra}");
        assert_eq!(curl_get(target, &extra), 204, "系统代理这一情形要经代理收到 204");
        assert_eq!(seen.lock().unwrap().len(), 1);
        assert!(seen.lock().unwrap()[0].contains("GET http://example.invalid/v1/models"), "{:?}", seen.lock().unwrap());

        // 2) 关闭：直连（不走代理）。请求一个本地目标成交，代理没收到新请求；不可达域名直接失败
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let taddr = l.local_addr().unwrap();
        thread::spawn(move || {
            for s in l.incoming() {
                let mut sock = match s {
                    Ok(s) => s,
                    Err(_) => break,
                };
                thread::spawn(move || {
                    let mut buf = [0u8; 1024];
                    let _ = sock.read(&mut buf);
                    let _ = sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK");
                });
            }
        });
        let local = format!("http://{taddr}/ok");
        let extra = curl_extra(&Mode::Direct, Some(&proxy_sys), &local);
        assert_eq!(extra.trim(), "noproxy = \"*\"");
        assert_eq!(curl_get(&local, &extra), 200, "直连模式请求本地目标要成");
        assert_eq!(seen.lock().unwrap().len(), 1, "直连模式代理不该收到请求");
        let extra = curl_extra(&Mode::Direct, Some(&proxy_sys), target);
        assert_eq!(curl_get(target, &extra), 0, "直连模式连不上 example.invalid（没走代理）");
        assert_eq!(seen.lock().unwrap().len(), 1, "直连模式代理仍然没收到");

        // 3) 指定代理：请求经指定的代理出去
        let fixed = Mode::Fixed(proxy.clone());
        let extra = curl_extra(&fixed, None, target);
        assert!(extra.contains(&proxy), "{extra}");
        assert_eq!(curl_get(target, &extra), 204);
        assert_eq!(seen.lock().unwrap().len(), 2);
        assert!(seen.lock().unwrap()[1].contains("GET http://example.invalid/v1/models"));
    }

    #[test]
    fn websocket_goes_through_the_proxy_tunnel() {
        use tungstenite::client::IntoClientRequest;
        // 目标：本地 ws 服务（回显）
        let wl = TcpListener::bind("127.0.0.1:0").unwrap();
        let waddr = wl.local_addr().unwrap();
        thread::spawn(move || {
            for s in wl.incoming() {
                let s = match s {
                    Ok(s) => s,
                    Err(_) => break,
                };
                thread::spawn(move || {
                    let mut ws = match tungstenite::accept(s) {
                        Ok(w) => w,
                        Err(_) => return,
                    };
                    if let Ok(tungstenite::Message::Text(t)) = ws.read() {
                        let _ = ws.send(tungstenite::Message::Text(format!("经隧道:{t}").into()));
                    }
                });
            }
        });
        // 假代理：收 CONNECT，回 200，然后把两条 TCP 对接（转到本机 ws 服务）
        let pl = TcpListener::bind("127.0.0.1:0").unwrap();
        let paddr = pl.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits2 = hits.clone();
        thread::spawn(move || {
            for s in pl.incoming() {
                let mut client = match s {
                    Ok(s) => s,
                    Err(_) => break,
                };
                let hits3 = hits2.clone();
                thread::spawn(move || {
                    let mut buf = [0u8; 2048];
                    let n = match client.read(&mut buf) {
                        Ok(n) if n > 0 => n,
                        _ => return,
                    };
                    let head = String::from_utf8_lossy(&buf[..n]).to_string();
                    if !head.starts_with("CONNECT ") {
                        return;
                    }
                    hits3.fetch_add(1, Ordering::SeqCst);
                    let _ = client.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n");
                    let mut server = match TcpStream::connect(waddr) {
                        Ok(s) => s,
                        Err(_) => return,
                    };
                    let mut c2 = match client.try_clone() {
                        Ok(c) => c,
                        Err(_) => return,
                    };
                    let mut s2 = match server.try_clone() {
                        Ok(s) => s,
                        Err(_) => return,
                    };
                    thread::spawn(move || {
                        let _ = std::io::copy(&mut c2, &mut s2);
                    });
                    let _ = std::io::copy(&mut server, &mut client);
                });
            }
        });
        // 目标写成非本地域名（不然本地地址会刻意绕过代理）；代理负责把它转到真的 ws 服务
        let url = format!("ws://ws.example.invalid:{}/v1", waddr.port());
        let req = url.as_str().into_client_request().unwrap();
        let mode = Mode::Fixed(format!("http://{paddr}"));
        let mut ws = connect_ws_with(req, &mode, None).expect("经代理隧道连上");
        ws.send(tungstenite::Message::Text("你好".into())).unwrap();
        match ws.read().unwrap() {
            tungstenite::Message::Text(t) => assert_eq!(t.as_str(), "经隧道:你好"),
            other => panic!("意外的消息 {other:?}"),
        }
        assert_eq!(hits.load(Ordering::SeqCst), 1, "代理收到一次 CONNECT");
    }
}
