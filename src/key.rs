//! key.rs — API Key 的四级来源（T-025，学 SayHand `key.rs` 的做法自研）。
//!
//! 按顺序找，谁先有谁算数：
//!   1. 设置窗里填的（存在本机用户目录，只有当前用户能读）
//!   2. 进程环境变量
//!   3. 用户环境（Windows 注册表 HKCU\Environment，改完不用重启也能读到）
//!   4. 设置文件旁边的 `.env` 文件（`KEY=value` 一行一个，支持引号与 export）
//!
//! Key 只在内存里以 `Key` 类型存在：不实现明文 Debug/Display，不序列化、不写日志；
//! 需要打日志或给用户看时走 `redact`（把 Key 本身和 `sk-...` 形状的串换成 `[key]`）。

#![allow(dead_code)]

use std::fmt;
use std::path::Path;

/// 四级来源。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// 设置窗里填的（本地用户目录）。
    Saved,
    /// 当前进程的环境变量。
    Process,
    /// 用户环境（注册表 HKCU\Environment）。
    UserEnv,
    /// 设置文件旁边的 `.env`。
    EnvFile,
}

impl Origin {
    pub const ALL: [Origin; 4] = [Origin::Saved, Origin::Process, Origin::UserEnv, Origin::EnvFile];

    pub fn key(self) -> &'static str {
        match self {
            Origin::Saved => "saved",
            Origin::Process => "process",
            Origin::UserEnv => "user_env",
            Origin::EnvFile => "env_file",
        }
    }

    pub fn cn(self) -> &'static str {
        match self {
            Origin::Saved => "设置里填的",
            Origin::Process => "进程环境变量",
            Origin::UserEnv => "用户环境变量",
            Origin::EnvFile => ".env 文件",
        }
    }
}

/// 只在内存里的 Key。Debug/Display 都不打明文。
#[derive(Clone)]
pub struct Key(String);

impl Key {
    /// 校验并收下：去掉首尾空白，必须非空且全是可见 ASCII 字符（防止把一句话当 Key）。
    pub fn new(raw: &str) -> Option<Key> {
        let s = raw.trim();
        if s.is_empty() || !s.chars().all(|c| c.is_ascii_graphic()) {
            return None;
        }
        Some(Key(s.to_string()))
    }

    /// 发请求时才取明文（请求头用）。
    pub fn value(&self) -> &str {
        &self.0
    }

    pub fn bearer(&self) -> String {
        format!("Bearer {}", self.0)
    }

    /// 末 4 位，给用户认是哪一把；太短的（<12 位）不给。
    pub fn tail(&self) -> &str {
        if self.0.len() < 12 {
            ""
        } else {
            &self.0[self.0.len() - 4..]
        }
    }

    /// 把文本里的 Key 本身和 `sk-...` 形状的串都换成 `[key]`。
    pub fn redact(&self, text: &str) -> String {
        let mut s = text.replace(&self.0, "[key]");
        s = mask_sk(&s);
        s
    }
}

/// 把文本里 `sk-…` 形状的串换成 `[key]`（手里没有具体 Key 时也能脱敏）。
pub fn mask(text: &str) -> String {
    mask_sk(text)
}

/// 扫描 `sk-` 开头的 token（到空白或引号/括号为止），换成 `[key]`。
fn mask_sk(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"sk-") {
            // 前面不能紧挨着字母数字（避免把 task- 当 sk-）
            let boundary = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
            let mut j = i + 3;
            while j < bytes.len()
                && (bytes[j].is_ascii_alphanumeric() || matches!(bytes[j], b'_' | b'-' | b'*' | b'.'))
            {
                j += 1;
            }
            if boundary && j > i + 3 {
                out.push_str("[key]");
                i = j;
                continue;
            }
        }
        // 按 UTF-8 字符推进
        let ch_len = if bytes[i] >= 0xF0 {
            4
        } else if bytes[i] >= 0xE0 {
            3
        } else if bytes[i] >= 0xC0 {
            2
        } else {
            1
        };
        let end = (i + ch_len).min(bytes.len());
        out.push_str(&String::from_utf8_lossy(&bytes[i..end]));
        i = end;
    }
    out
}

impl fmt::Debug for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.tail().is_empty() {
            write!(f, "Key([key])")
        } else {
            write!(f, "Key([key] ..{})", self.tail())
        }
    }
}

impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.tail().is_empty() {
            write!(f, "Key([key])")
        } else {
            write!(f, "Key([key] ..{})", self.tail())
        }
    }
}

/// 找到的那一把，连同它来自哪一级。
#[derive(Clone)]
pub struct Picked {
    pub key: Key,
    pub origin: Origin,
}

impl fmt::Debug for Picked {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Picked({} from {})", self.key, self.origin.key())
    }
}

/// 按四级顺序挑第一把能用的。`env_file_text` 是 `.env` 文件内容（没有传 None）。
pub fn pick(
    saved: Option<&str>,
    process: Option<&str>,
    user_env: Option<&str>,
    env_file_text: Option<&str>,
    name: &str,
) -> Option<Picked> {
    let at = |v: Option<&str>, origin: Origin| -> Option<Picked> {
        v.and_then(Key::new).map(|key| Picked { key, origin })
    };
    if let Some(p) = at(saved, Origin::Saved) {
        return Some(p);
    }
    if let Some(p) = at(process, Origin::Process) {
        return Some(p);
    }
    if let Some(p) = at(user_env, Origin::UserEnv) {
        return Some(p);
    }
    let from_file = env_file_text.and_then(|t| from_env_file(t, name));
    at(from_file.as_deref(), Origin::EnvFile)
}

/// `.env` 文本里找 `name=value`：跳过 # 开头、允许 `export ` 前缀、允许值带引号；同名的取最后一行。
pub fn from_env_file(text: &str, name: &str) -> Option<String> {
    let mut found = None;
    for raw in text.lines() {
        let l = raw.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        let l = l.strip_prefix("export ").unwrap_or(l);
        let (k, v) = match l.split_once('=') {
            Some(kv) => kv,
            None => continue,
        };
        if k.trim() != name {
            continue;
        }
        let v = v.trim();
        let unq = ['"', '\'']
            .iter()
            .find_map(|q| v.strip_prefix(*q)?.strip_suffix(*q))
            .unwrap_or(v);
        found = Some(unq.to_string());
    }
    found.filter(|v| !v.trim().is_empty())
}

/// 设置窗里填的 Key 存在这里：`<dir>/<NAME>.key`，权限 600（仅当前用户可读）。
pub fn saved_in(dir: &Path, name: &str) -> Option<String> {
    std::fs::read_to_string(dir.join(format!("{name}.key")))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn save_in(dir: &Path, name: &str, key: &str) -> std::io::Result<()> {
    let s = key.trim();
    if Key::new(s).is_none() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "key 不是有效的可见字符",
        ));
    }
    std::fs::create_dir_all(dir)?;
    let part = dir.join(format!("{name}.key.part"));
    std::fs::write(&part, s)?;
    restrict(&part)?;
    std::fs::rename(&part, dir.join(format!("{name}.key")))
}

pub fn clear_in(dir: &Path, name: &str) -> std::io::Result<()> {
    let p = dir.join(format!("{name}.key"));
    if p.exists() {
        std::fs::remove_file(p)
    } else {
        Ok(())
    }
}

#[cfg(unix)]
fn restrict(p: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
fn restrict(_p: &Path) -> std::io::Result<()> {
    Ok(())
}

/// 用户环境变量（Windows 注册表 HKCU\Environment）：改了环境变量不用重启进程也能读到。
#[cfg(windows)]
pub fn from_user_env(name: &str) -> Option<String> {
    use windows::core::PCWSTR;
    use windows::Win32::System::Registry::{
        RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ,
    };
    let sub: Vec<u16> = "Environment\0".encode_utf16().collect();
    let val: Vec<u16> = format!("{name}\0").encode_utf16().collect();
    let mut buf = [0u16; 1024];
    let mut len = (buf.len() * 2) as u32;
    let kinds = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ;
    let rc = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR::from_raw(sub.as_ptr()),
            PCWSTR::from_raw(val.as_ptr()),
            kinds,
            None,
            Some(buf.as_mut_ptr() as *mut core::ffi::c_void),
            Some(&mut len),
        )
    };
    if rc.0 != 0 {
        return None;
    }
    let n = (len as usize / 2).min(buf.len());
    let s = String::from_utf16_lossy(&buf[..n]);
    Some(s.trim_end_matches('\0').trim().to_string()).filter(|s| !s.is_empty())
}

#[cfg(not(windows))]
pub fn from_user_env(_name: &str) -> Option<String> {
    None
}

/// 按四级来源读：`dir` 是设置窗保存 Key 的目录，`env_file` 是 `.env` 路径（可以不存在）。
pub fn load(name: &str, dir: &Path, env_file: &Path) -> Option<Picked> {
    let saved = saved_in(dir, name);
    let process = std::env::var(name).ok();
    let user = from_user_env(name);
    let file = std::fs::read_to_string(env_file).ok();
    pick(
        saved.as_deref(),
        process.as_deref(),
        user.as_deref(),
        file.as_deref(),
        name,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试里造一个像 key 的串（拼出来，源码里不出现连续的 key 形状，免得被凭证扫描误报）。
    fn sk(rest: &str) -> String {
        format!("sk-{rest}")
    }

    #[test]
    fn four_origins_hit_in_order_4_of_4() {
        let dir = std::env::temp_dir().join(format!("handeye_key_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let name = "HANDEYE_TEST_KEY";
        let env_file = dir.join(".env");

        // 1. 设置里填的
        let p = pick(Some(&sk("saved-1234567890")), None, None, None, name).unwrap();
        assert_eq!(p.origin, Origin::Saved);
        // 2. 只有进程环境
        let p = pick(None, Some(&sk("proc-1234567890")), None, None, name).unwrap();
        assert_eq!(p.origin, Origin::Process);
        // 3. 只有用户环境
        let p = pick(None, None, Some(&sk("user-1234567890")), None, name).unwrap();
        assert_eq!(p.origin, Origin::UserEnv);
        // 4. 只有 .env 文件
        let env_file_d = format!("HANDEYE_TEST_KEY={}\n", sk("file-1234567890"));
        let p = pick(None, None, None, Some(&env_file_d), name).unwrap();
        assert_eq!(p.origin, Origin::EnvFile);

        // 都有时命中第 1 级；第 1 级空则落到第 2 级，以此类推（按序）
        let env_d = format!("HANDEYE_TEST_KEY={}", sk("d-1234567890"));
        let p = pick(
            Some(&sk("a-1234567890")),
            Some(&sk("b-1234567890")),
            Some(&sk("c-1234567890")),
            Some(&env_d),
            name,
        )
        .unwrap();
        assert_eq!(p.origin, Origin::Saved);
        let p = pick(
            Some("   "),
            Some(&sk("b-1234567890")),
            Some(&sk("c-1234567890")),
            Some(&env_d),
            name,
        )
        .unwrap();
        assert_eq!(p.origin, Origin::Process);
        let p = pick(None, None, Some(&sk("c-1234567890")), Some(&env_d), name).unwrap();
        assert_eq!(p.origin, Origin::UserEnv);
        // 不合法的值跳过（不是可见 ASCII）
        let p = pick(Some("粘错了"), None, None, Some(&env_d), name).unwrap();
        assert_eq!(p.origin, Origin::EnvFile);

        // 文件读取：.env 支持注释、export、引号，取最后一个
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            &env_file,
            format!("# {name}=no\nOTHER=x\nexport {name} = \"{}\"\n", sk("file-1234567890")),
        )
        .unwrap();
        let got = from_env_file(&std::fs::read_to_string(&env_file).unwrap(), name).unwrap();
        assert_eq!(got, sk("file-1234567890"));

        // 设置里填的能存能读能清
        let saved = sk("saved-1234567890");
        save_in(&dir, name, &format!(" {saved} \r\n")).unwrap();
        assert_eq!(saved_in(&dir, name).as_deref(), Some(saved.as_str()));
        save_in(&dir, name, "").unwrap_err();
        clear_in(&dir, name).unwrap();
        assert_eq!(saved_in(&dir, name), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plain_key_never_shows_up_in_logs_config_or_board() {
        let secret = sk("test-TOPSECRET123456");
        let other = sk("other-999999");
        let key = Key::new(&secret).unwrap();
        // 日志 / 看板：一律走 redact
        let raw_log = format!("request failed: bad key {secret} key={} other={other}", key);
        let log = key.redact(&raw_log);
        let board = key.redact(&format!("看板记录：{secret} / {other}"));
        // 配置：只存环境变量名
        let cfg = "api_key_env = \"HANDEYE_API_KEY\"".to_string();
        assert!(!log.contains("TOPSECRET123456"), "{log}");
        assert!(!log.contains(&other), "{log}");
        assert!(!board.contains("TOPSECRET123456"), "{board}");
        assert!(!board.contains(&other), "{board}");
        assert!(!cfg.contains("TOPSECRET123456"));
        assert!(board.contains("[key]"));
        // Debug / Display 不打明文
        assert!(!format!("{:?}", key).contains("TOPSECRET123456"));
        assert!(!format!("{}", key).contains("TOPSECRET123456"));
        assert!(!format!("{:?}", Picked { key: key.clone(), origin: Origin::Saved }).contains("TOPSECRET123456"));
        // 末 4 位只给够长的
        assert_eq!(Key::new(&sk("0123456789")).unwrap().tail(), "6789");
        assert_eq!(Key::new(&sk("0123456")).unwrap().tail(), "");
        // 合法/非法输入
        assert!(Key::new("").is_none());
        assert!(Key::new("abc def").is_none());
        assert!(Key::new("abc\n123").is_none());
        assert!(Key::new(&format!(" {} ", sk("abc"))).is_some());
        // redact 不误伤普通单词
        assert_eq!(key.redact("task-123 和 desk-9"), "task-123 和 desk-9");
    }
}
