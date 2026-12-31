//! crash.rs — crash fallback record (T-010).
//!
//! A crash record holds only: time, version, code location, reason. The reason is desensitized
//! and stripped of token-shaped fragments; user utterances and credentials are never written.
//! One line per crash in `<root>/crash.log`.

use crate::logging::desensitize;
use std::fs::OpenOptions;
use std::io::Write;
use std::panic::PanicHookInfo;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

pub const CRASH_FILE: &str = "crash.log";
pub const VERSION_LINE: &str = "0.0.1 build=1";

static CRASH_ROOT: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Install the process panic hook; crashes are appended to `<root>/crash.log`.
pub fn install_panic_hook(root: &Path) {
    *CRASH_ROOT.lock().unwrap() = Some(root.to_path_buf());
    std::panic::set_hook(Box::new(|info| {
        let loc = info
            .location()
            .map(|l| format!("{}:{}", l.file(), l.line()))
            .unwrap_or_else(|| "unknown".to_string());
        let reason = panic_reason(info);
        record_if_installed(&loc, &reason);
    }));
}

pub fn uninstall_panic_hook() {
    *CRASH_ROOT.lock().unwrap() = None;
    let _ = std::panic::take_hook();
}

fn panic_reason(info: &PanicHookInfo<'_>) -> String {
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
    let root = { CRASH_ROOT.lock().unwrap().clone() };
    if let Some(root) = root {
        record(&root, location, reason);
    }
}

/// Scrub a reason: desensitize known key patterns, mask `sk-...`-like tokens, cap length,
/// collapse newlines. Voice utterances are never passed in here.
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

/// Write one crash line: time, version, code location, reason.
pub fn record(root: &Path, location: &str, reason: &str) {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let line = format!(
        "{}\tversion={}\tlocation={}\treason={}\n",
        ts,
        VERSION_LINE,
        location.replace(['\r', '\n', '\t'], " "),
        scrub_reason(reason)
    );
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(root.join(CRASH_FILE))
    {
        let _ = f.write_all(line.as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crash_record_has_only_time_version_location_reason() {
        let dir = std::env::temp_dir().join(format!("handeye_crash_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let tok = ["sk-", "live-", "abcdef123456"].concat();
        record(&dir, "src/agent.rs:42", &format!("boom Authorization: Bearer {}", tok));
        let text = std::fs::read_to_string(dir.join(CRASH_FILE)).unwrap();
        let line = text.lines().next().unwrap();
        let parts: Vec<&str> = line.split('\t').collect();
        assert_eq!(parts.len(), 4, "fields must be exactly 4: {:?}", parts);
        assert!(parts[0].chars().all(|c| c.is_ascii_digit()), "first field is a unix time");
        assert_eq!(parts[1], "version=0.0.1 build=1");
        assert_eq!(parts[2], "location=src/agent.rs:42");
        assert!(parts[3].starts_with("reason="));
        assert!(!text.contains(&tok), "token leaked into crash record");
        assert!(!text.contains("Bearer sk"), "bearer token leaked");
    }

    #[test]
    fn scrub_reason_masks_tokens_and_caps_length() {
        let tok = ["sk-", "abc123"].concat();
        let s = scrub_reason(&format!("{} {}", tok, "x".repeat(400)));
        assert!(!s.contains(&tok));
        assert!(s.chars().count() <= 160);
        assert!(!s.contains('\n'));
    }
}
