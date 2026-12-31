use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const MAX_FILE_BYTES: u64 = 64 * 1024;
pub const MAX_ROTATIONS: usize = 3;
pub const MAX_EXPORT_BYTES: u64 = 256 * 1024;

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
        desensitize: "token/key/password/secret/authorization/pat",
        evictable: true,
    },
    DiagnosticEntry {
        file_name: "operation.log",
        desensitize: "token/key/password/secret/authorization/pat",
        evictable: true,
    },
    DiagnosticEntry {
        file_name: "ai.log",
        desensitize: "token/key/password/secret/authorization/pat",
        evictable: true,
    },
    DiagnosticEntry {
        file_name: "crash.log",
        desensitize: "token/key/password/secret/authorization/pat/sk-",
        evictable: true,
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
    ];
    let bytes: Vec<u8> = input
        .bytes()
        .map(|b| if b.is_ascii_uppercase() { b + 32 } else { b })
        .collect();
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
            let ch = input[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub struct Logger {
    dir: PathBuf,
}

impl Logger {
    pub fn init(root: &Path) -> std::io::Result<Self> {
        let dir = root.join("logs");
        fs::create_dir_all(&dir)?;
        Ok(Self { dir })
    }

    pub fn path(&self, channel: Channel) -> PathBuf {
        self.dir.join(channel.file_name())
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

    pub fn log(&self, channel: Channel, msg: &str) -> std::io::Result<()> {
        let path = self.path(channel);
        let line = format!("{}\t{}\t{}\n", now_secs(), channel.name(), desensitize(msg));
        self.rotate(&path, line.len() as u64)?;
        let mut f = OpenOptions::new().create(true).append(true).open(&path)?;
        f.write_all(line.as_bytes())
    }

    pub fn export(&self, out_dir: &Path) -> std::io::Result<usize> {
        fs::create_dir_all(out_dir)?;
        let mut files: Vec<PathBuf> = Vec::new();
        for entry in DIAGNOSTIC_REGISTRY {
            if !registered(entry.file_name) {
                continue;
            }
            for suffix in ["", ".1", ".2", ".3"] {
                let name = format!("{}{}", entry.file_name, suffix);
                let src = self.dir.join(&name);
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
                .find(|e| name.starts_with(e.file_name))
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

    #[test]
    fn rotation_keeps_at_most_three_old_files() {
        let dir = std::env::temp_dir().join(format!("handeye_rot_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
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
        for name in ["system.log", "operation.log", "ai.log", "crash.log", "usage.jsonl", "pictures.jsonl"] {
            assert!(registered(name), "{} not registered", name);
        }
    }
}
