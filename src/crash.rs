//! crash.rs — crash fallback record (T-010, extended in T-037).
//!
//! Every crash is one JSON object in `<root>/logs/crashes.jsonl`:
//! `at` (UTC with ms), `version`, `thread`, `place` (file:line), `what` (reason).
//! `what` keeps only the part that is the same every time (or numbers), and only ASCII, so an
//! utterance or screen text quoted by a panic never lands in the file; tokens are redacted too.
//! The file is capped at 1MB: once it would grow past that, it starts over with the newest crash.

use crate::logging::{desensitize, json_str, stamp_ms};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::panic::PanicHookInfo;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

pub const CRASH_FILE: &str = "crashes.jsonl";
pub const CRASHES_MOST: u64 = 1 << 20;
pub const VERSION_LINE: &str = "0.0.1 build=1";

static CRASH_ROOT: Mutex<Option<PathBuf>> = Mutex::new(None);

/// `<root>/logs/crashes.jsonl`.
pub fn crashes_path(root: &Path) -> PathBuf {
    root.join("logs").join(CRASH_FILE)
}

/// Install the process panic hook; crashes are appended to `<root>/logs/crashes.jsonl`.
pub fn install_panic_hook(root: &Path) {
    if let Ok(mut g) = CRASH_ROOT.lock() {
        *g = Some(root.to_path_buf());
    }
    let _ = fs::create_dir_all(root.join("logs"));
    std::panic::set_hook(Box::new(|info| {
        let loc = info
            .location()
            .map(|l| format!("{}:{}", l.file(), l.line()))
            .unwrap_or_else(|| "unknown".to_string());
        let reason = panic_payload(info);
        record_here(&loc, &reason);
    }));
}

pub fn uninstall_panic_hook() {
    if let Ok(mut g) = CRASH_ROOT.lock() {
        *g = None;
    }
    let _ = std::panic::take_hook();
}

fn panic_payload(info: &PanicHookInfo<'_>) -> String {
    if let Some(s) = info.payload().downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = info.payload().downcast_ref::<String>() {
        s.clone()
    } else {
        "panic".to_string()
    }
}

/// Append a crash record when a crash root has been installed.
pub fn record_if_installed(location: &str, reason: &str) {
    record_here(location, reason);
}

fn record_here(location: &str, reason: &str) {
    let root = match CRASH_ROOT.lock() {
        Ok(g) => g.clone(),
        Err(p) => p.into_inner().clone(),
    };
    if let Some(root) = root {
        record(&root, location, reason);
    }
}

/// Scrub a reason for a channel log line: desensitize known key patterns, mask token-shaped
/// fragments, cap length, collapse newlines.
pub fn scrub_reason(reason: &str) -> String {
    let mut s = desensitize(reason);
    // Mask token-shaped fragments: sk-xxxx / xoxb-xxxx / long random alnum after '-'.
    let mut out = String::with_capacity(s.len());
    for part in s.split_whitespace() {
        let lower = part.to_lowercase();
        if lower.starts_with("sk-")
            || lower.starts_with("xoxb-")
            || lower.starts_with("ghp_")
            || lower.starts_with("github_pat_")
        {
            out.push_str("[REDACTED]");
        } else {
            out.push_str(part);
        }
        out.push(' ');
    }
    s = out.trim().to_string();
    let mut cut: String = s.chars().take(160).collect();
    cut = cut.replace(['\r', '\n', '\t'], " ");
    cut
}

/// 崩溃原因里只留“每次都一样”的那一段（或纯数字信息），只取 ASCII，最多 200 字，再脱敏：
/// 语音原文、屏幕文字这类夹在 panic 消息里的内容不会落盘。
pub fn crash_what(what: &str) -> String {
    let only_numbers = ["index out of bounds", "range ", "slice index "]
        .iter()
        .any(|p| what.starts_with(p));
    let end = [": ", "; it is inside", " of `", "\n", "\"", "“"]
        .iter()
        .filter(|p| !(only_numbers && **p == ": "))
        .filter_map(|p| what.find(p))
        .min()
        .unwrap_or(what.len());
    let cut: String = what[..end]
        .chars()
        .filter(char::is_ascii)
        .take(200)
        .collect();
    desensitize(&cut)
}

fn clean_place(location: &str) -> String {
    let s: String = location
        .chars()
        .filter(|c| !c.is_control())
        .take(200)
        .collect();
    desensitize(&s)
}

/// Write one crash line (JSON) to `<root>/logs/crashes.jsonl`, capped at 1MB.
pub fn record(root: &Path, location: &str, reason: &str) {
    let thread = std::thread::current()
        .name()
        .unwrap_or("unnamed")
        .to_string();
    let line = format!(
        "{{\"at\":{},\"version\":{},\"thread\":{},\"place\":{},\"what\":{}}}\n",
        json_str(&stamp_ms(SystemTime::now())),
        json_str(VERSION_LINE),
        json_str(&thread),
        json_str(&clean_place(location)),
        json_str(&crash_what(reason))
    );
    let path = crashes_path(root);
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let full = fs::metadata(&path).map(|m| m.len() > CRASHES_MOST).unwrap_or(false);
    let mut opts = OpenOptions::new();
    opts.create(true).write(true);
    if full {
        opts.truncate(true);
    } else {
        opts.append(true);
    }
    if let Ok(mut f) = opts.open(&path) {
        let _ = f.write_all(line.as_bytes()).and_then(|()| f.sync_all());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "handeye_crash_{}_{}",
            name,
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn crash_record_has_time_version_thread_place_reason() {
        let dir = folder("record");
        let tok = ["sk-", "live-", "abcdef123456"].concat();
        record(
            &dir,
            "src/agent.rs:42",
            &format!("boom Authorization: Bearer {}", tok),
        );
        let text = fs::read_to_string(crashes_path(&dir)).unwrap();
        let line = text.lines().next().unwrap();
        for key in ["\"at\":", "\"version\":", "\"thread\":", "\"place\":", "\"what\":"] {
            assert!(line.contains(key), "缺字段 {key}：{line}");
        }
        assert!(line.contains("\"version\":\"0.0.1 build=1\""), "{line}");
        assert!(line.contains("\"place\":\"src/agent.rs:42\""), "{line}");
        assert!(line.contains("\"what\":\"boom Authorization\""), "{line}");
        assert!(!text.contains(&tok), "token leaked into crash record");
        assert!(!text.contains("Bearer sk"), "bearer token leaked");
        assert_eq!(text.lines().count(), 1);
    }

    #[test]
    fn scrub_reason_masks_tokens_and_caps_length() {
        let tok = ["sk-", "abc123"].concat();
        let s = scrub_reason(&format!("{} {}", tok, "x".repeat(400)));
        assert!(!s.contains(&tok));
        assert!(s.chars().count() <= 160);
        assert!(!s.contains('\n'));
    }

    #[test]
    fn crash_what_drops_content_and_keeps_shape() {
        let spoken = "打开记事本";
        assert_eq!(crash_what("said here"), "said here");
        assert_eq!(crash_what(&format!("cannot do “{spoken}”")), "cannot do ");
        assert_eq!(
            crash_what("index out of bounds: the len is 15 but the index is 100"),
            "index out of bounds: the len is 15 but the index is 100"
        );
        let leaked = crash_what(&format!("不能操作 “{spoken}” 的窗口"));
        assert!(
            !leaked.contains("记事本") && !leaked.contains('“'),
            "{leaked}"
        );
        let tok = ["sk-", "abcdef123456"].concat();
        assert!(crash_what(&format!("{} x", tok)).contains("[REDACTED]"));
    }

    #[test]
    fn five_injected_crashes_are_recorded_redacted_and_exportable_5_of_5() {
        let dir = folder("five");
        install_panic_hook(&dir);
        let spoken = "语音原文-银行卡密码123456";
        let tok = ["sk-", "live-", "abcdef123456"].concat();
        let cases: [(&'static str, fn(&str, &str)); 5] = [
            ("t1", |_s, _t| panic!("said here")),
            ("t2", |s, _t| {
                println!("{}", &s[1..]);
            }),
            ("t3", |s, t| panic!("boom Authorization: Bearer {t} {s}")),
            ("t4", |s, _t| panic!("cannot do “{s}”")),
            ("t5", |s, _t| {
                let _ = s.as_bytes()[s.len() + 85];
            }),
        ];
        for (name, f) in cases {
            let s = spoken.to_string();
            let t = tok.clone();
            let _ = std::thread::Builder::new()
                .name(name.to_string())
                .spawn(move || f(&s, &t))
                .unwrap()
                .join();
        }
        uninstall_panic_hook();
        let text = fs::read_to_string(crashes_path(&dir)).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        // 同一个进程里别的测试也可能故意 panic（被 catch_unwind 接住），所以只按线程名认这 5 条
        let mut ok = 0;
        for name in ["t1", "t2", "t3", "t4", "t5"] {
            let line = lines
                .iter()
                .find(|l| l.contains(&format!("\"thread\":\"{name}\"")))
                .unwrap_or_else(|| panic!("缺少线程 {name} 的记录：{text}"));
            if line.contains("\"at\":\"20")
                && line.contains("\"version\":\"0.0.1 build=1\"")
                && line.contains("\"place\":\"")
                && line.contains("\"what\":\"")
            {
                ok += 1;
            }
        }
        assert_eq!(ok, 5, "5 条都要字段齐：{text}");
        assert!(lines.len() >= 5, "至少 5 条：{text}");
        assert!(!text.contains("银行卡密码"), "语音原文进了崩溃记录：{text}");
        assert!(!text.contains(&tok), "令牌进了崩溃记录：{text}");
        // 可导出：诊断导出器带出 crashes.jsonl，且登记表里有它
        let logger = crate::logging::Logger::init(&dir).unwrap();
        let out = dir.join("export");
        let n = logger.export(&out).unwrap();
        assert!(n >= 1, "导出数 {}", n);
        let exported = fs::read_to_string(out.join(CRASH_FILE)).unwrap_or_default();
        for name in ["t1", "t2", "t3", "t4", "t5"] {
            assert!(
                exported.contains(&format!("\"thread\":\"{name}\"")),
                "导出的崩溃记录缺 {name}"
            );
        }
        let reg = fs::read_to_string(out.join("_registry.txt")).unwrap();
        assert!(reg.contains("crashes.jsonl"), "登记表缺 crashes.jsonl");
        // 封顶 1MB：写满后再崩一次就从新的开始
        fs::write(crashes_path(&dir), vec![b'x'; CRASHES_MOST as usize + 1]).unwrap();
        record(&dir, "src/crash.rs:1", "once more");
        let size = fs::metadata(crashes_path(&dir)).unwrap().len();
        assert!(size < 10_000, "封顶后应从头写：{}", size);
        let _ = fs::remove_dir_all(&dir);
    }
}
