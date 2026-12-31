//! usage.rs — minimal usage ledger with 7-day retention (T-013).
//!
//! One line per recorded action in `<root>/usage/usage.jsonl`:
//! `{"ts":<unix>,"kind":"<action>","chars":<n>}` — never any spoken or typed text.
//! Entries older than `RETENTION_DAYS` are removed when `prune` runs (called at startup and
//! available via the CLI), so the file stays small and usage history does not pile up.

#![allow(dead_code)]

use crate::wire::Json;
use std::fs;
use std::path::{Path, PathBuf};

pub const RETENTION_DAYS: u64 = 7;
pub const DAY_SECS: u64 = 86_400;

fn ledger_path(root: &Path) -> PathBuf {
    root.join("usage").join("usage.jsonl")
}

/// Append one usage record (counts/lengths only, no content).
pub fn append(root: &Path, now_unix: u64, kind: &str, chars: usize) -> Result<(), String> {
    let path = ledger_path(root);
    if let Some(p) = path.parent() {
        fs::create_dir_all(p).map_err(|e| format!("usage dir: {e}"))?;
    }
    let line = format!(
        "{{\"ts\":{},\"kind\":{},\"chars\":{}}}\n",
        now_unix,
        Json::Str(kind.to_string()).render(),
        chars
    );
    use std::io::Write;
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|e| format!("open usage: {e}"))?;
    f.write_all(line.as_bytes()).map_err(|e| format!("write usage: {e}"))
}

fn parse_ts(line: &str) -> Option<u64> {
    let j = Json::parse(line.trim()).ok()?;
    j.get("ts").and_then(|v| v.as_f64()).map(|n| n as u64)
}

/// Drop entries older than `days` before `now_unix`; returns how many were removed.
pub fn prune(root: &Path, now_unix: u64, days: u64) -> usize {
    let path = ledger_path(root);
    let text = match fs::read_to_string(&path) {
        Ok(t) => t,
        Err(_) => return 0,
    };
    let cutoff = now_unix.saturating_sub(days * DAY_SECS);
    let mut kept = String::new();
    let mut removed = 0usize;
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        match parse_ts(line) {
            Some(ts) if ts >= cutoff => {
                kept.push_str(line);
                kept.push('\n');
            }
            _ => removed += 1,
        }
    }
    if removed > 0 {
        let _ = fs::write(&path, kept.as_bytes());
    }
    removed
}

/// Number of live entries in the ledger.
pub fn entry_count(root: &Path) -> usize {
    fs::read_to_string(ledger_path(root))
        .map(|t| t.lines().filter(|l| !l.trim().is_empty()).count())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("handeye_usage_{}_{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn entries_older_than_seven_days_are_removed() {
        let root = tmp("prune");
        let now = 2_000_000_000u64;
        let day = DAY_SECS;
        append(&root, now - 8 * day, "utterance", 5).unwrap(); // 8 天前，应删除
        append(&root, now - 7 * day - 1, "utterance", 5).unwrap(); // 刚过 7 天，应删除
        append(&root, now - 6 * day, "utterance", 5).unwrap(); // 6 天前，保留
        append(&root, now - 60, "step", 0).unwrap(); // 刚才，保留
        assert_eq!(entry_count(&root), 4);
        let removed = prune(&root, now, RETENTION_DAYS);
        assert_eq!(removed, 2);
        assert_eq!(entry_count(&root), 2);
        // nothing left to remove on the second run
        assert_eq!(prune(&root, now, RETENTION_DAYS), 0);
    }

    #[test]
    fn ledger_never_stores_content() {
        let root = tmp("nocontent");
        let now = 2_000_000_000u64;
        append(&root, now, "utterance", 7).unwrap();
        let text = fs::read_to_string(ledger_path(&root)).unwrap();
        assert!(text.contains("\"chars\":7"));
        assert!(text.contains("\"kind\":\"utterance\""));
        assert!(!text.contains("语音"));
    }
}
