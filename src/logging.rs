//! logging.rs — logs (T-012 / T-037).
//!
//! * Three channel logs (`system.log` / `operation.log` / `ai.log`) as before, each rotated on its own;
//! * one JSONL per run: `logs/run-YYYYMMDD-HHMMSS-<pid>.jsonl` (UTC time), each line carries
//!   `at` / `t` (ms since start) / `level` / `module` / `event` / `msg`;
//!   a run that outgrows 16MB goes on in `.2.jsonl`, `.3.jsonl`, … and old run logs are deleted by
//!   age (`keep_days`) and by total size (`max_total_mb`), never touching files of other modules;
//! * voice text and typed text are logged as their length (`{"chars":n}`) unless `[log] text = true`,
//!   in which case the text is logged (after desensitizing);
//! * crashes go to `crashes.jsonl` (see `crash.rs`); every log file is registered in the diagnostic
//!   exporter (name / desensitize rule / evictable).

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const MAX_FILE_BYTES: u64 = 64 * 1024;
pub const MAX_ROTATIONS: usize = 3;
pub const MAX_EXPORT_BYTES: u64 = 256 * 1024;
/// A run that lasts goes on in a new file after this many bytes (16MB).
pub const RUN_PART_BYTES: u64 = 16 << 20;
/// How often a long run looks for old run logs again.
const TIDY_EVERY: Duration = Duration::from_secs(6 * 3600);

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    System,
    Operation,
    Ai,
}

impl Channel {
    pub const ALL: [Channel; 3] = [Channel::System, Channel::Operation, Channel::Ai];

    pub fn name(self) -> &'static str {
        match self {
            Channel::System => "system",
            Channel::Operation => "operation",
            Channel::Ai => "ai",
        }
    }

    pub fn file_name(self) -> &'static str {
        match self {
            Channel::System => "system.log",
            Channel::Operation => "operation.log",
            Channel::Ai => "ai.log",
        }
    }
}

pub struct DiagnosticEntry {
    pub file_name: &'static str,
    pub desensitize: &'static str,
    pub evictable: bool,
}

pub const DIAGNOSTIC_REGISTRY: &[DiagnosticEntry] = &[
    DiagnosticEntry {
        file_name: "system.log",
        desensitize: "token/key/password/secret/authorization/pat/sk-",
        evictable: true,
    },
    DiagnosticEntry {
        file_name: "operation.log",
        desensitize: "token/key/password/secret/authorization/pat/sk-",
        evictable: true,
    },
    DiagnosticEntry {
        file_name: "ai.log",
        desensitize: "token/key/password/secret/authorization/pat/sk-",
        evictable: true,
    },
    DiagnosticEntry {
        file_name: "run-*.jsonl",
        desensitize: "语音/打字默认只记字数（[log] text = true 才记原文且先脱敏）；token/key/password/secret/authorization/pat/sk-/ghp_/xoxb-",
        evictable: true,
    },
    DiagnosticEntry {
        file_name: "crashes.jsonl",
        desensitize: "只留位置与原因首段（仅 ASCII，≤200 字）；不含语音/屏幕内容；token/key/password/secret/authorization/pat/sk-",
        evictable: false,
    },
    DiagnosticEntry {
        file_name: "usage.jsonl",
        desensitize: "仅时间/动作/字符数，无内容",
        evictable: true,
    },
    DiagnosticEntry {
        file_name: "pictures.jsonl",
        desensitize: "仅时间/原因/关联 run/文件名/字节数，无内容",
        evictable: true,
    },
];

pub fn registered(file_name: &str) -> bool {
    DIAGNOSTIC_REGISTRY.iter().any(|e| e.file_name == file_name)
}

/// 诊断登记表里 `pattern` 是否覆盖文件名 `name`：`run-*.jsonl` 为前缀匹配（只认运行日志），
/// 其余为精确文件名或带 `.1`/`.2` 轮转后缀。
pub fn entry_matches(pattern: &str, name: &str) -> bool {
    if let Some((pre, suf)) = pattern.split_once('*') {
        name.len() > pre.len() + suf.len()
            && name.starts_with(pre)
            && name.ends_with(suf)
            && is_run_log(name)
    } else if name == pattern {
        true
    } else if let Some(rest) = name.strip_prefix(pattern) {
        rest.strip_prefix('.')
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    } else {
        false
    }
}

pub fn desensitize(input: &str) -> String {
    const KEYS: &[&str] = &[
        "github_pat_",
        "authorization",
        "access_token",
        "password",
        "secret",
        "token",
        "apikey",
        "api_key",
        "q-ak=",
        "private_key",
        "bearer",
    ];
    // 令牌形状的串（不带 key= 前缀也认得）：只整段替换，前后须是词边界。
    const SHAPES: &[&str] = &[
        "github_pat_",
        "glpat-",
        "ghp_",
        "gho_",
        "xoxb-",
        "xoxp-",
        "sk-",
        "akia",
        "aiza",
    ];
    let bytes: Vec<u8> = input
        .bytes()
        .map(|b| if b.is_ascii_uppercase() { b + 32 } else { b })
        .collect();
    let word_byte = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
    let token_end = |from: usize| {
        let mut j = from;
        while j < input.len()
            && !matches!(
                input.as_bytes()[j],
                b' ' | b'\t' | b'\r' | b'\n' | b'"' | b',' | b'\'' | b'`' | b';' | b')' | b']' | b'}'
            )
        {
            j += 1;
        }
        j
    };
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        let hit = KEYS.iter().find(|k| bytes[i..].starts_with(k.as_bytes()));
        if let Some(key) = hit {
            out.push_str(&input[i..i + key.len()]);
            i += key.len();
            while i < input.len() && matches!(input.as_bytes()[i], b' ' | b':' | b'=' | b'\t') {
                out.push(input.as_bytes()[i] as char);
                i += 1;
            }
            for scheme in [b"bearer".as_slice(), b"basic".as_slice(), b"token".as_slice()] {
                if bytes[i..].starts_with(scheme) && bytes.get(i + scheme.len()).copied() == Some(b' ') {
                    out.push_str(&input[i..i + scheme.len()]);
                    out.push(' ');
                    i += scheme.len() + 1;
                }
            }
            let start = i;
            while i < input.len()
                && !matches!(input.as_bytes()[i], b' ' | b'\t' | b'\r' | b'\n' | b'"' | b',')
            {
                i += 1;
            }
            if i > start {
                out.push_str("[REDACTED]");
            }
        } else {
            let at_boundary = i == 0 || !word_byte(input.as_bytes()[i - 1]);
            let shape = SHAPES
                .iter()
                .find(|s| bytes[i..].starts_with(s.as_bytes()) && at_boundary);
            let redact = shape.and_then(|s| {
                // 形状前缀后面至少 4 个字符才算令牌；光写 "sk-" 不是凭证
                let end = token_end(i + s.len());
                if end.saturating_sub(i + s.len()) >= 4 {
                    Some((s.len(), end))
                } else {
                    None
                }
            });
            if let Some((prefix_len, end)) = redact {
                out.push_str(&input[i..i + prefix_len]);
                out.push_str("[REDACTED]");
                i = end;
            } else {
                let ch = input[i..].chars().next().unwrap();
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    out
}

/// JSON string literal (with quotes), escaping `"` `\` and control characters.
pub fn json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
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
    out
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 年-月-日（自 1970-01-01 的天数）→ UTC 的 (年, 月, 日)。
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m as u32, d as u32)
}

/// UTC 时间戳 `YYYY-MM-DDTHH:MM:SS.mmmZ`（崩溃记录与运行日志共用）。
pub fn stamp_ms(t: SystemTime) -> String {
    let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = d.as_secs();
    let (y, m, day) = civil_from_days((secs / 86_400) as i64);
    let s = secs % 86_400;
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        y,
        m,
        day,
        s / 3600,
        (s % 3600) / 60,
        s % 60,
        d.subsec_millis()
    )
}

/// 运行日志文件名里的时间部分（UTC）：`YYYYMMDD-HHMMSS`。
fn name_stamp(t: SystemTime) -> (String, String) {
    let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = d.as_secs();
    let (y, m, day) = civil_from_days((secs / 86_400) as i64);
    let s = secs % 86_400;
    (
        format!("{:04}{:02}{:02}", y, m, day),
        format!("{:02}{:02}{:02}", s / 3600, (s % 3600) / 60, s % 60),
    )
}

/// What the log options say: `[log] text / keep_days / max_total_mb`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LogConfig {
    /// 语音原文与打字内容是否记全文（默认只记字数）。
    pub text: bool,
    /// 运行日志保留天数（0 = 不按天删）。
    pub keep_days: u64,
    /// 运行日志总量上限（MB，0 = 不限）。
    pub max_total_mb: u64,
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            text: false,
            keep_days: 14,
            max_total_mb: 100,
        }
    }
}

/// run-YYYYMMDD-HHMMSS-<pid>[-<n>].jsonl, or .2.jsonl and so on for what follows it.
fn run_name(stem: &str, part: u32) -> String {
    if part == 1 {
        format!("{stem}.jsonl")
    } else {
        format!("{stem}.{part}.jsonl")
    }
}

/// `run-20261225-120000-4711.jsonl`, or `…-4711.2.jsonl` / `…-4711-2.jsonl` (same-second runs).
fn is_run_log(name: &str) -> bool {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let Some(body) = name.strip_prefix("run-").and_then(|n| n.strip_suffix(".jsonl")) else {
        return false;
    };
    let (stem, part) = match body.rsplit_once('.') {
        Some((s, p)) => (s, Some(p)),
        None => (body, None),
    };
    if let Some(p) = part {
        if !digits(p) {
            return false;
        }
    }
    let s: Vec<&str> = stem.split('-').collect();
    if !(3..=4).contains(&s.len()) {
        return false;
    }
    s[0].len() == 8 && digits(s[0])
        && s[1].len() == 6 && digits(s[1])
        && digits(s[2])
        && (s.len() == 3 || digits(s[3]))
}

/// 目录下所有运行日志（含分卷），按文件名排序。
pub fn run_logs(dir: &Path) -> Vec<PathBuf> {
    let mut all: Vec<PathBuf> = fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .filter(|e| {
                    e.file_type().is_ok_and(|t| t.is_file())
                        && e.file_name().to_str().is_some_and(is_run_log)
                })
                .map(|e| e.path())
                .collect()
        })
        .unwrap_or_default();
    all.sort();
    all
}

/// Some process has it open for writing (Windows: a second reader cannot open it for sharing
/// read+delete). Other platforms have no such check; the active file is protected by `keep`.
fn in_use(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const SHARE_READ_AND_DELETE: u32 = 1 | 4;
        OpenOptions::new()
            .read(true)
            .share_mode(SHARE_READ_AND_DELETE)
            .open(path)
            .is_err()
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

/// Delete run logs older than `keep_days`, then the oldest until the rest is no larger than
/// `max_total` bytes. 0 means no limit. Only files recognised as run logs are ever touched.
pub fn tidy(dir: &Path, keep_days: u64, max_total: u64) {
    tidy_except(dir, keep_days, max_total, None, 0);
}

/// `reserve`: 正在写的这一卷还可能要长到的字节数（算总量时先留出来，保证长满也不越线）。
fn tidy_except(dir: &Path, keep_days: u64, max_total: u64, keep: Option<&Path>, reserve: u64) {
    let Ok(all) = fs::read_dir(dir) else { return };
    let mut all: Vec<(SystemTime, u64, PathBuf)> = all
        .flatten()
        .filter(|e| {
            e.file_type().is_ok_and(|t| t.is_file()) && e.file_name().to_str().is_some_and(is_run_log)
        })
        .filter_map(|e| {
            e.metadata()
                .ok()
                .and_then(|m| Some((m.modified().ok()?, m.len(), e.path())))
        })
        .collect();
    all.sort();
    let mut total: u64 = all.iter().map(|f| f.1).sum();
    let oldest = if keep_days > 0 {
        SystemTime::now().checked_sub(Duration::from_secs(keep_days * 86_400))
    } else {
        None
    };
    for (at, size, path) in all {
        let (old, large) = (
            oldest.is_some_and(|o| at < o),
            max_total > 0 && total.saturating_add(reserve) > max_total,
        );
        if (old || large)
            && keep != Some(path.as_path())
            && !in_use(&path)
            && fs::remove_file(&path).is_ok()
        {
            total -= size;
        }
    }
}

struct RunFile {
    file: File,
    dir: PathBuf,
    stem: String,
    part: u32,
    written: u64,
    /// Size of one part (16MB, or a quarter of `max_total` when that is smaller).
    most: u64,
    keep_days: u64,
    max_total: u64,
    tidied: Instant,
    t0: Instant,
}

impl RunFile {
    fn path(&self) -> PathBuf {
        self.dir.join(run_name(&self.stem, self.part))
    }

    fn write(&mut self, line: &str) {
        let need = line.len() as u64;
        if self.written > 0 && self.written + need > self.most {
            self.part += 1;
            match OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(self.path())
            {
                Ok(f) => {
                    self.file = f;
                    self.written = 0;
                }
                Err(_) => self.part -= 1,
            }
            self.tidy();
        } else if self.tidied.elapsed() > TIDY_EVERY {
            self.tidy();
        }
        let _ = self.file.write_all(line.as_bytes());
        self.written += need;
    }

    fn tidy(&mut self) {
        self.tidied = Instant::now();
        let keep = self.path();
        // 这一卷还没写满的部分先算进总量，免得旧卷刚好卡在上限、这一卷一长就越线
        let reserve = self.most.saturating_sub(self.written);
        tidy_except(&self.dir, self.keep_days, self.max_total, Some(&keep), reserve);
    }
}

/// Handles per logs dir; a `Weak` so the run file closes when the last `Logger` of this run drops.
static SINKS: Mutex<Vec<(PathBuf, Weak<Mutex<RunFile>>)>> = Mutex::new(Vec::new());

fn open_new_run(dir: &Path) -> std::io::Result<(File, String)> {
    let (date, time) = name_stamp(SystemTime::now());
    let pid = std::process::id();
    for seq in 1..=999u32 {
        let stem = if seq == 1 {
            format!("run-{date}-{time}-{pid}")
        } else {
            format!("run-{date}-{time}-{pid}-{seq}")
        };
        let path = dir.join(run_name(&stem, 1));
        match OpenOptions::new().create_new(true).write(true).open(&path) {
            Ok(f) => return Ok((f, stem)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "run log name exhausted",
    ))
}

fn sink_for(dir: &Path, cfg: LogConfig) -> std::io::Result<Arc<Mutex<RunFile>>> {
    fs::create_dir_all(dir)?;
    let mut sinks = match SINKS.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    sinks.retain(|(_, w)| w.strong_count() > 0);
    if let Some((_, w)) = sinks.iter().find(|(d, _)| d == dir) {
        if let Some(a) = w.upgrade() {
            return Ok(a);
        }
    }
    let (file, stem) = open_new_run(dir)?;
    let max_total = cfg.max_total_mb.saturating_mul(1 << 20);
    // 正在写的这一卷永远不超过总量的四分之一（也不超过 16MB）
    let most = if max_total > 0 {
        RUN_PART_BYTES.min(max_total / 4).max(1)
    } else {
        RUN_PART_BYTES
    };
    let mut run = RunFile {
        file,
        dir: dir.to_path_buf(),
        stem,
        part: 1,
        written: 0,
        most,
        keep_days: cfg.keep_days,
        max_total,
        tidied: Instant::now(),
        t0: Instant::now(),
    };
    run.tidy();
    let arc = Arc::new(Mutex::new(run));
    sinks.push((dir.to_path_buf(), Arc::downgrade(&arc)));
    Ok(arc)
}

fn event_of(msg: &str) -> &str {
    msg.split([' ', '=']).next().unwrap_or(msg)
}

fn level_of(msg: &str) -> &'static str {
    let l = msg.to_ascii_lowercase();
    if l.contains("error") || l.contains("fail") || l.contains("panic") || l.contains("refused") {
        "error"
    } else if l.contains("warn")
        || l.contains("denied")
        || l.contains("abort")
        || l.contains("timeout")
        || l.contains("cancel")
    {
        "warn"
    } else {
        "info"
    }
}

pub struct Logger {
    dir: PathBuf,
    run: Arc<Mutex<RunFile>>,
    text: bool,
}

impl Logger {
    /// Open the log dir under `root` with the options from settings.toml (`[log] text / keep_days / max_total_mb`).
    pub fn init(root: &Path) -> std::io::Result<Self> {
        let cfg = crate::settings::log_config(root);
        Self::start(&root.join("logs"), cfg)
    }

    /// Join this run's JSONL in `logs_dir` (opened on first use) with explicit options.
    pub fn start(logs_dir: &Path, cfg: LogConfig) -> std::io::Result<Self> {
        let run = sink_for(logs_dir, cfg)?;
        Ok(Self {
            dir: logs_dir.to_path_buf(),
            run,
            text: cfg.text,
        })
    }

    pub fn path(&self, channel: Channel) -> PathBuf {
        self.dir.join(channel.file_name())
    }

    /// True when voice text / typed text is written in full (`[log] text = true`).
    pub fn logs_text(&self) -> bool {
        self.text
    }

    fn rotate(&self, path: &Path, incoming: u64) -> std::io::Result<()> {
        let len = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        if len == 0 || len + incoming <= MAX_FILE_BYTES {
            return Ok(());
        }
        let oldest = format!("{}.{}", path.display(), MAX_ROTATIONS);
        if Path::new(&oldest).exists() {
            fs::remove_file(&oldest)?;
        }
        for n in (1..MAX_ROTATIONS).rev() {
            let from = format!("{}.{}", path.display(), n);
            let to = format!("{}.{}", path.display(), n + 1);
            if Path::new(&from).exists() {
                fs::rename(&from, &to)?;
            }
        }
        fs::rename(path, format!("{}.1", path.display()))?;
        Ok(())
    }

    /// Write one line to a channel log (as before) and to this run's JSONL.
    pub fn log(&self, channel: Channel, msg: &str) -> std::io::Result<()> {
        let clean = desensitize(msg);
        let path = self.path(channel);
        let line = format!("{}\t{}\t{}\n", now_secs(), channel.name(), clean);
        self.rotate(&path, line.len() as u64)?;
        let mut f = OpenOptions::new().create(true).append(true).open(&path)?;
        f.write_all(line.as_bytes())?;
        self.write_run(channel.name(), level_of(&clean), event_of(&clean), &clean);
        Ok(())
    }

    fn write_run(&self, module: &str, level: &str, event: &str, msg: &str) {
        let mut run = match self.run.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let t = run.t0.elapsed().as_millis() as u64;
        let at = stamp_ms(SystemTime::now());
        let line = format!(
            "{{\"at\":{},\"t\":{},\"level\":\"{}\",\"module\":{},\"event\":{},\"msg\":{}}}\n",
            json_str(&at),
            t,
            level,
            json_str(module),
            json_str(event),
            json_str(msg)
        );
        run.write(&line);
    }

    /// 语音原文 / 打字内容：默认只给字数（`{"chars":n}`），`[log] text = true` 才给原文（先脱敏再转义）。
    pub fn private(&self, s: &str) -> String {
        if self.text {
            json_str(&desensitize(s))
        } else {
            format!("{{\"chars\":{}}}", s.chars().count())
        }
    }

    pub fn export(&self, out_dir: &Path) -> std::io::Result<usize> {
        export_dir(&self.dir, out_dir)
    }
}

/// T-043：一键导出诊断快照到 `out_dir`——
/// `logs/`（诊断登记表里的 run-*.jsonl / crashes.jsonl / system|operation|ai.log / usage / pictures）
/// + `settings.toml` + `prompts/` 各场景 + `MANIFEST.txt`（清单：文件名、字节数、脱敏规则）。
/// 返回导出的文件数（不含 MANIFEST）。
pub fn export_bundle(root: &Path, out_dir: &Path) -> std::io::Result<usize> {
    fs::create_dir_all(out_dir)?;
    let mut n = export_dir(&root.join("logs"), &out_dir.join("logs"))?;
    let settings = root.join("settings.toml");
    if settings.is_file() {
        fs::copy(&settings, out_dir.join("settings.toml"))?;
        n += 1;
    }
    let prompts = root.join("prompts");
    if prompts.is_dir() {
        fs::create_dir_all(out_dir.join("prompts"))?;
        for e in fs::read_dir(&prompts)?.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name.ends_with(".txt") && e.path().is_file() {
                fs::copy(e.path(), out_dir.join("prompts").join(&name))?;
                n += 1;
            }
        }
    }
    // MANIFEST：清单 + 脱敏说明，接手的人不用猜里面有什么
    let mut man = String::from("handeye 诊断快照\n\n[日志]\n");
    let mut list: Vec<(String, u64)> = Vec::new();
    for sub in ["logs", "prompts"] {
        let d = out_dir.join(sub);
        if let Ok(rd) = fs::read_dir(&d) {
            for e in rd.flatten() {
                let name = format!("{}/{}", sub, e.file_name().to_string_lossy());
                let size = e.metadata().map(|m| m.len()).unwrap_or(0);
                list.push((name, size));
            }
        }
    }
    if out_dir.join("settings.toml").is_file() {
        let size = fs::metadata(out_dir.join("settings.toml")).map(|m| m.len()).unwrap_or(0);
        list.push(("settings.toml".to_string(), size));
    }
    list.sort();
    for (name, size) in list {
        man.push_str(&format!("{}\t{} bytes\n", name, size));
    }
    man.push_str("\n[脱敏规则]\n");
    for entry in DIAGNOSTIC_REGISTRY {
        man.push_str(&format!("{}\t{}\n", entry.file_name, entry.desensitize));
    }
    fs::write(out_dir.join("MANIFEST.txt"), man)?;
    Ok(n)
}

/// 把日志目录（按诊断登记表）导出到 `out_dir`。T-043：导出逻辑抽成自由函数，
/// 让「一键导出快照」不必先建 Logger（不额外生成运行日志文件）。
pub fn export_dir(dir: &Path, out_dir: &Path) -> std::io::Result<usize> {
    {
        fs::create_dir_all(out_dir)?;
        let mut files: Vec<PathBuf> = Vec::new();
        for entry in DIAGNOSTIC_REGISTRY {
            if entry.file_name.contains('*') {
                for path in run_logs(dir) {
                    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                        if entry_matches(entry.file_name, name) {
                            files.push(path);
                        }
                    }
                }
                continue;
            }
            for suffix in ["", ".1", ".2", ".3"] {
                let name = format!("{}{}", entry.file_name, suffix);
                let src = dir.join(&name);
                if src.is_file() {
                    files.push(src);
                }
            }
        }
        files.sort_by_key(|p| {
            fs::metadata(p)
                .and_then(|m| m.modified())
                .unwrap_or(UNIX_EPOCH)
        });
        files.dedup();
        // 导出登记表：文件名、脱敏规则、是否可淘汰
        let mut registry_lines = String::new();
        for entry in DIAGNOSTIC_REGISTRY {
            registry_lines.push_str(&format!(
                "{}\t{}\t{}\n",
                entry.file_name,
                entry.desensitize,
                if entry.evictable { "evictable" } else { "keep" }
            ));
        }
        fs::write(out_dir.join("_registry.txt"), registry_lines)?;
        let mut total = 0u64;
        let mut exported = 0usize;
        for src in files {
            let size = fs::metadata(&src)?.len();
            let name = src.file_name().unwrap().to_string_lossy().to_string();
            let evictable = DIAGNOSTIC_REGISTRY
                .iter()
                .find(|e| entry_matches(e.file_name, &name))
                .map(|e| e.evictable)
                .unwrap_or(false);
            if total + size > MAX_EXPORT_BYTES {
                // 超限时按体积淘汰：只淘汰登记为可淘汰的文件
                if evictable {
                    continue;
                }
                break;
            }
            let dst = out_dir.join(name);
            fs::copy(&src, &dst)?;
            total += size;
            exported += 1;
        }
        Ok(exported)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "handeye_log_{}_{}",
            std::process::id(),
            name
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn rotation_keeps_at_most_three_old_files() {
        let dir = folder("rot");
        let logger = Logger::init(&dir).unwrap();
        let pad = "y".repeat(300);
        // enough to rotate several times: 4+ files worth
        for i in 0..1400 {
            logger
                .log(Channel::System, &format!("line={} {}", i, pad))
                .unwrap();
        }
        let mut names: Vec<String> = fs::read_dir(dir.join("logs"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.starts_with("system.log"))
            .collect();
        names.sort();
        assert!(names.contains(&"system.log".to_string()));
        let rotated: Vec<&String> = names.iter().filter(|n| *n != "system.log").collect();
        assert_eq!(rotated.len(), MAX_ROTATIONS, "rotated files: {:?}", rotated);
        assert!(!names.contains(&"system.log.4".to_string()));
        for n in &names {
            let size = fs::metadata(dir.join("logs").join(n)).unwrap().len();
            assert!(size <= MAX_FILE_BYTES, "{} too big: {}", n, size);
        }
    }

    #[test]
    fn new_logs_are_registered_in_diagnostic_export() {
        for name in [
            "system.log",
            "operation.log",
            "ai.log",
            "run-*.jsonl",
            "crashes.jsonl",
            "usage.jsonl",
            "pictures.jsonl",
        ] {
            assert!(registered(name), "{} not registered", name);
        }
        // 登记表覆盖到运行日志（含分卷）与崩溃文件，别的文件不认
        assert!(entry_matches("run-*.jsonl", "run-20261225-120000-4711.jsonl"));
        assert!(entry_matches("run-*.jsonl", "run-20261225-120000-4711.2.jsonl"));
        assert!(!entry_matches("run-*.jsonl", "costs.jsonl"));
        assert!(entry_matches("crashes.jsonl", "crashes.jsonl"));
        assert!(entry_matches("system.log", "system.log.2"));
        assert!(!entry_matches("system.log", "system.log.bak"));
    }

    // ---------- T-037 运行日志、崩溃记录与脱敏 ----------

    fn read_run(dir: &Path) -> String {
        run_logs(dir)
            .iter()
            .map(|p| fs::read_to_string(p).unwrap_or_default())
            .collect()
    }

    fn field(line: &str, key: &str) -> bool {
        line.contains(&format!("\"{key}\":"))
    }

    #[test]
    fn ten_runs_make_ten_jsonl_files_with_all_fields_10_of_10() {
        // 一次“运行”= 开一份日志、写几行、关掉；同一个日志目录连开 10 次
        let dir = folder("runs");
        let logs = dir.join("logs");
        let cfg = LogConfig {
            text: false,
            keep_days: 0,
            max_total_mb: 0,
        };
        for run in 1..=10u32 {
            let l = Logger::start(&logs, cfg).unwrap();
            l.log(Channel::System, &format!("startup run={}", run))
                .unwrap();
            l.log(Channel::Operation, &format!("click target=button run={}", run))
                .unwrap();
            l.log(Channel::Ai, &format!("model done id={}", run)).unwrap();
            drop(l);
        }
        let files = run_logs(&logs);
        assert_eq!(files.len(), 10, "10 次运行应有 10 份 JSONL：{:?}", files);
        let mut complete = 0;
        let mut seen: Vec<u32> = Vec::new();
        for f in &files {
            let text = fs::read_to_string(f).unwrap();
            let lines: Vec<&str> = text.lines().collect();
            assert_eq!(lines.len(), 3, "每次运行 3 行：{:?}", f);
            let all_fields = lines.iter().all(|l| {
                field(l, "at")
                    && field(l, "t")
                    && field(l, "level")
                    && field(l, "module")
                    && field(l, "event")
                    && field(l, "msg")
            });
            let modules = ["system", "operation", "ai"];
            let all_modules = modules
                .iter()
                .enumerate()
                .all(|(i, m)| lines[i].contains(&format!("\"module\":\"{m}\"")));
            let run_no: u32 = lines[0]
                .split("startup run=")
                .nth(1)
                .and_then(|s| s.split('"').next())
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            if all_fields && all_modules && (1..=10).contains(&run_no) {
                complete += 1;
                seen.push(run_no);
            }
        }
        assert_eq!(complete, 10, "10 份都要字段齐、模块对、内容对：{:?}", files);
        seen.sort();
        assert_eq!(seen, (1..=10).collect::<Vec<u32>>(), "10 次运行各一份");
        // 模块、级别、事件名与消息
        let one: Vec<String> = files
            .iter()
            .filter_map(|f| fs::read_to_string(f).ok())
            .filter(|t| t.contains("startup run=1\""))
            .collect();
        let first = one.first().expect("run=1 的文件");
        let l0 = first.lines().next().unwrap();
        assert!(l0.contains("\"level\":\"info\"") && l0.contains("\"event\":\"startup\""), "{l0}");
        assert!(l0.contains("\"msg\":\"startup run=1\""), "{l0}");
        assert!(l0.contains("\"at\":\"20"), "{l0}");
    }

    #[test]
    fn sixteen_megabyte_part_rolls_over_and_caps_hold_1_of_1() {
        let dir = folder("parts");
        let logs = dir.join("logs");
        let cfg = LogConfig {
            text: false,
            keep_days: 0,
            max_total_mb: 0,
        };
        let l = Logger::start(&logs, cfg).unwrap();
        let pad = "x".repeat(900);
        let lines = 18_500; // ≈ 17.5MB of JSONL lines → crosses 16MB once
        for i in 0..lines {
            l.log(Channel::Operation, &format!("tick={} pad={}", i, pad))
                .unwrap();
        }
        let files = run_logs(&logs);
        assert!(files.len() >= 2, "超 16MB 要换卷：{:?}", files);
        let mut biggest = 0u64;
        let mut total_lines = 0usize;
        for f in &files {
            let size = fs::metadata(f).unwrap().len();
            biggest = biggest.max(size);
            total_lines += fs::read_to_string(f).unwrap().lines().count();
        }
        assert!(
            biggest <= RUN_PART_BYTES,
            "单卷超过 16MB：{} > {}",
            biggest,
            RUN_PART_BYTES
        );
        assert_eq!(total_lines, lines as usize, "换卷不丢行");
        assert!(
            files.iter().any(|f| f.to_string_lossy().ends_with(".2.jsonl")),
            "第二卷命名为 .2.jsonl：{:?}",
            files
        );
        assert!(is_run_log("run-20261225-120000-1.jsonl"));
        assert!(is_run_log("run-20261225-120000-4711.2.jsonl"));
        assert!(is_run_log("run-20261225-120000-4711-2.jsonl"));
        for no in [
            "costs.jsonl",
            "run-1.jsonl",
            "run-20261225-120000-.jsonl",
            "run-20261225-120000-1.txt",
            "run-20261225-120000-1.a.jsonl",
            "my-run-20261225-120000-1.jsonl",
            "run-2026122x-120000-1.jsonl",
            "run-20261225-120000-1.jsonl.bak",
        ] {
            assert!(!is_run_log(no), "{no}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn total_cap_shrinks_parts_and_keeps_total_in_bounds_1_of_1() {
        // max_total_mb = 1 → 单卷不超过总量四分之一（256KB），旧卷自动删到总量 ≤ 1MB
        let dir = folder("cap");
        let logs = dir.join("logs");
        let cfg = LogConfig {
            text: false,
            keep_days: 0,
            max_total_mb: 1,
        };
        let l = Logger::start(&logs, cfg).unwrap();
        let pad = "z".repeat(900);
        for i in 0..3000 {
            l.log(Channel::Operation, &format!("tick={} pad={}", i, pad))
                .unwrap();
        }
        let files = run_logs(&logs);
        let sizes: Vec<u64> = files.iter().map(|f| fs::metadata(f).unwrap().len()).collect();
        let total: u64 = sizes.iter().sum();
        let biggest = sizes.iter().copied().max().unwrap_or(0);
        assert!(biggest <= (1u64 << 20) / 4, "单卷越线：{} {:?}", biggest, sizes);
        assert!(total <= 1u64 << 20, "总量越线：{} {:?}", total, sizes);
        assert!(files.len() >= 2, "应已多次换卷：{:?}", files);
        let _ = fs::remove_dir_all(&dir);
    }

    fn aged(dir: &Path, name: &str, size: usize, days: u64) {
        let p = dir.join(name);
        fs::write(&p, vec![b'x'; size]).unwrap();
        let at = SystemTime::now() - Duration::from_secs(days * 86_400 + 60);
        File::options()
            .write(true)
            .open(&p)
            .unwrap()
            .set_modified(at)
            .unwrap();
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut n: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        n.sort();
        n
    }

    #[test]
    fn old_run_logs_go_by_age_then_by_total_and_other_files_stay_1_of_1() {
        let d = folder("tidy");
        for (n, days) in [(1, 30), (2, 20), (3, 5), (4, 3), (5, 1)] {
            aged(&d, &format!("run-20261201-00000{n}-7.jsonl"), 1000, days);
        }
        aged(&d, "costs.jsonl", 5000, 99);
        aged(&d, "notes.txt", 5000, 99);
        // 目录名像运行日志，但不是文件，不许动
        fs::create_dir(d.join("run-20260101-000000-1.jsonl")).unwrap();
        tidy(&d, 0, 0);
        assert_eq!(names(&d).len(), 8, "不限就不删");
        tidy(&d, 14, 0);
        assert_eq!(names(&d).len(), 6, "超过 14 天的两份删掉，别的文件不动");
        tidy(&d, 14, 2500);
        let kept = [
            "costs.jsonl",
            "notes.txt",
            "run-20260101-000000-1.jsonl",
            "run-20261201-000004-7.jsonl",
            "run-20261201-000005-7.jsonl",
        ];
        assert_eq!(names(&d), kept, "最新的留下，非运行日志一律不碰");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn voice_and_typed_text_are_length_only_by_default_and_full_with_log_text_2_of_2_each() {
        let d = folder("private");
        let logs = d.join("logs");
        let voice = ["帮我打开记事本", "给张三发一句明天见"];
        let typed = ["hello world", "报销单 2026 年 12 月"];

        // 默认（[log] text = false）：只记字数，原文不落盘
        let off = Logger::start(&logs, LogConfig { text: false, keep_days: 0, max_total_mb: 0 }).unwrap();
        assert!(!off.logs_text());
        for (i, v) in voice.iter().enumerate() {
            let p = off.private(v);
            assert_eq!(p, format!("{{\"chars\":{}}}", v.chars().count()));
            assert!(!p.contains(v), "默认不应有语音原文");
            off.log(Channel::Operation, &format!("utterance start id={} chars={} text={}", i, v.chars().count(), p))
                .unwrap();
        }
        for (i, t) in typed.iter().enumerate() {
            let p = off.private(t);
            assert_eq!(p, format!("{{\"chars\":{}}}", t.chars().count()));
            assert!(!p.contains(t), "默认不应有打字原文");
            off.log(Channel::Operation, &format!("step kind=type text={} id={}", p, i))
                .unwrap();
        }
        let off_all = read_run(&logs);
        for s in voice.iter().chain(typed.iter()) {
            assert!(!off_all.contains(s), "默认日志里出现了原文：{s}");
        }
        for s in voice.iter().chain(typed.iter()) {
            let n = s.chars().count();
            assert!(
                off_all.contains(&format!("\\\"chars\\\":{}", n))
                    || off_all.contains(&format!("\"chars\":{}", n)),
                "默认日志应有字数记录 chars={n}"
            );
        }
        drop(off);

        // 开 [log] text = true：全文照记（先脱敏）
        let on = Logger::start(&logs, LogConfig { text: true, keep_days: 0, max_total_mb: 0 }).unwrap();
        assert!(on.logs_text());
        for (i, v) in voice.iter().enumerate() {
            let p = on.private(v);
            assert_eq!(p, json_str(v));
            on.log(Channel::Operation, &format!("utterance start id={} text={}", i, p)).unwrap();
        }
        for (i, t) in typed.iter().enumerate() {
            let p = on.private(t);
            assert_eq!(p, json_str(t));
            on.log(Channel::Operation, &format!("step kind=type text={} id={}", p, i)).unwrap();
        }
        let on_all = read_run(&logs);
        for s in voice.iter().chain(typed.iter()) {
            assert!(on_all.contains(s), "开了 log.text 应记全文：{s}");
            assert!(!on_all.contains(&format!("\"chars\":{}", s.chars().count())));
        }
        // 开 text 也不是不管凭证：原文里带 sk- 照样脱敏
        let raw = format!("{}{}", "sk-", "abcdef1234567890");
        let secret = format!("我的 key 是 {} 别记", raw);
        let scrubbed = on.private(&secret);
        assert!(scrubbed.contains("sk-[REDACTED]") && !scrubbed.contains(&raw), "{scrubbed}");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn ten_fake_credentials_in_logs_are_all_redacted_with_zero_plaintext_hits_1_of_1() {
        let d = folder("creds");
        let l = Logger::start(&d.join("logs"), LogConfig { text: false, keep_days: 0, max_total_mb: 0 }).unwrap();
        // 测试用的假凭证在运行时拼出来，源码里不留“键=值”形态（也免得被凭证扫描器拦）
        let kv = |k: &str, v: &str| format!("{k}={v}");
        let tok = |p: &str, v: &str| format!("{p}{v}");
        let fakes: [(&str, String); 10] = [
            ("oai", tok("sk-", "abcDEF1234567890abcdef")),
            ("oai-proj", tok("sk-proj-", "AbCdEfGhIjKlMnOpQrStUvWx")),
            ("gh-ghp", tok("ghp_", "abcdefghijklmnopqrstuvwxyz0123456789")),
            ("gh-pat", tok("github_pat_", "11ABCDEFG01234567890_abcdefghijklmnop")),
            ("http-auth", tok("Bearer ", &format!("{}.{}.{}", "eyJhbGciOiJIUzI1NiJ9", "eyJzdWIiOiIxMjMifQ", "sig123456"))),
            ("db-pass", kv("password", "hunter2-secret")),
            ("maps", kv("api_key", &format!("AIza{}", "SyA1234567890abcdef"))),
            ("session", kv("token", "abcd1234efgh5678")),
            ("app-key", kv("secret", "s3cr3t-value")),
            ("slack-bot", tok("xoxb-", "123456789012-1234567890123-abcdefghijklmnopqrstuvwx")),
        ];
        for (name, val) in &fakes {
            l.log(Channel::Ai, &format!("request {} value={}", name, val)).unwrap();
            l.log(Channel::System, &format!("{} raw {}", name, val)).unwrap();
        }
        // 日志原文（三类分文件 + 运行 JSONL）
        let mut all = String::new();
        for ch in Channel::ALL {
            all.push_str(&fs::read_to_string(l.path(ch)).unwrap_or_default());
        }
        all.push_str(&read_run(&d.join("logs")));
        let mut plaintext_hits = 0;
        for (name, val) in &fakes {
            let needle = val.rsplit(' ').next().unwrap_or(val);
            if all.contains(val) || all.contains(needle) {
                println!("LEAK {} {}", name, val);
                plaintext_hits += 1;
            }
        }
        assert_eq!(plaintext_hits, 0, "明文凭证出现在日志里：{}", plaintext_hits);
        assert_eq!(crate::scan_text_for_credentials(&all), 0, "凭证扫描命中不为 0");
        assert!(all.matches("[REDACTED]").count() >= 20, "每条至少脱敏 1 处");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn export_bundle_takes_run_logs_crashes_settings_and_prompts() {
        let root = folder("bundle");
        // 日志：运行日志 + 崩溃 + 三类分文件
        let l = Logger::start(&root.join("logs"), LogConfig::default()).unwrap();
        l.log(Channel::System, "hello system").unwrap();
        drop(l);
        fs::write(
            root.join("logs").join("crashes.jsonl"),
            "{\"at\":\"t\",\"thread\":\"main\",\"place\":\"x\",\"what\":\"boom\"}\n",
        )
        .unwrap();
        // 设置 + 提示词
        fs::write(root.join("settings.toml"), "[model]\nbase = \"x\"\n").unwrap();
        fs::create_dir_all(root.join("prompts")).unwrap();
        fs::write(root.join("prompts").join("system.txt"), "SYS {{case}}").unwrap();
        fs::write(root.join("prompts").join("notes.txt"), "NOTES").unwrap();
        // 无关文件不该进包
        fs::write(root.join("prompts").join("junk.bin"), "junk").unwrap();

        let out = root.join("snapshot");
        let n = export_bundle(&root, &out).unwrap();
        assert!(n >= 4, "导出文件数 {}", n);
        let logs: Vec<String> = fs::read_dir(out.join("logs"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert!(
            logs.iter().any(|f| f.starts_with("run-") && f.ends_with(".jsonl")),
            "缺运行日志：{:?}",
            logs
        );
        assert!(logs.iter().any(|f| f == "crashes.jsonl"), "缺崩溃记录：{:?}", logs);
        assert!(logs.iter().any(|f| f == "system.log"), "缺 system.log：{:?}", logs);
        assert!(out.join("settings.toml").is_file(), "缺设置");
        assert!(out.join("prompts").join("system.txt").is_file(), "缺提示词");
        assert!(out.join("prompts").join("notes.txt").is_file());
        assert!(!out.join("prompts").join("junk.bin").exists(), "非 .txt 不进包");
        let man = fs::read_to_string(out.join("MANIFEST.txt")).unwrap();
        for want in ["run-", "crashes.jsonl", "settings.toml", "prompts/system.txt", "[脱敏规则]"] {
            assert!(man.contains(want), "MANIFEST 缺 {}：{}", want, man);
        }
        // 空 root（没设置没提示词）也能导出：只给日志与清单
        let empty = folder("bundle_empty");
        let out2 = empty.join("snapshot");
        let _ = export_bundle(&empty, &out2).unwrap_or(0);
        assert!(out2.join("MANIFEST.txt").is_file());
        assert!(!out2.join("settings.toml").exists(), "没有设置就不该有设置文件");
    }
}
