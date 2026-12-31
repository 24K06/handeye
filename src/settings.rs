//! settings.rs — settings.toml / prompts handling (T-011).
//!
//! * strict-ish validation that names the offending item and line (startup hint explains what
//!   to fix, and defaults are used instead of crashing);
//! * restore-to-default with timestamped backup of modified files;
//! * prompts live in `prompts/` (one file per scene, see `prompts.rs`): read at startup, missing
//!   files written back from built-in defaults, edits apply after restart;
//! * "let AI help you edit" plain-text export (never includes credential values).

use crate::agent::{DEFAULT_MAX_MS, DEFAULT_MAX_STEPS};
use crate::wire::WireConfig;
use std::fs;
use std::path::Path;

pub const DEFAULT_SETTINGS_TEXT: &str = "\
# HandEye settings（可改，重启生效）
[budget]
max_steps = 20
max_ms = 120000
spend_limit = 0

[log]
pictures = false
pictures_most = 20
text = false
keep_days = 14
max_total_mb = 100

[model]
base = \"https://dashscope.aliyuncs.com/compatible-mode/v1\"
model = \"qwen-vl-max\"
api_key_env = \"HANDEYE_API_KEY\"
service_api = \"auto\"

[voice]
hotkey = \"F8\"
listen = \"hold\"
wake = \"小助手\"
combo = \"off\"

[stt]
base = \"https://api.openai.com/v1\"
model = \"whisper-1\"
api_key_env = \"HANDEYE_STT_API_KEY\"
way = \"auto\"

[net]
proxy = \"\"

[screen]
fps = 30

[image]
quality = \"standard\"
long_side = 1568

[steady]
still_ms = 1500
still_most_ms = 6000
relook_ms = 800
relook_extra = 2
confirm_fresh_ms = 60000
retry_most = 30
retry_window_ms = 60000
quiet_ms = 12000
quiet_think_ms = 60000
earlier_for_ms = 7200000
earlier_most = 8
idle_clear_ms = 180000

# 多服务商（可选）：每家一段 [services.<代号>]，可填 name / url / key_env / model / speech_model
# [services.openrouter]
# name = \"OpenRouter\"
# url = \"https://openrouter.ai/api/v1\"
# key_env = \"OPENROUTER_API_KEY\"
# model = \"qwen/qwen3-vl-30b\"
";

pub const GUIDE_TEXT: &str = "\
HandEye 使用引导（v0.0.1）
1. 对着麦克风说你要做什么，程序读取当前窗口控件树，必要时截图，交给模型规划。
2. 说「不对 / 算了」立即作废还没执行的步骤；连按两次 Esc 或点停止按钮马上停下并松开按住的键。
3. 发送 / 删除 / 付款这类高危动作一定会先问你，确认后才动手。
4. 想先看它打算怎么做：运行 handeye run \"你的话\"（演练，只打印动作，不碰鼠标键盘）；
   加 --execute 才真正操作。
5. 模型 Key 从环境变量读取（见 settings.toml 的 api_key_env），不写进程序与日志。
6. 改乱了配置：运行 handeye restore 恢复默认，改过的文件会先自动备份。
7. 设置窗：右键顶部小球打开；关掉即释放，不留后台。
";

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub max_steps: usize,
    pub max_ms: u64,
    pub base: String,
    pub model: String,
    pub api_key_env: String,
    pub hotkey: String,
    pub listen: String,
    /// 常开麦时的唤醒词（[voice] wake，逗号分隔；空 = 什么都说）。
    pub wake: String,
    /// 组合键说话（[voice] combo：off 默认关闭，或 ctrl+alt / ctrl+shift 等两个及以上修饰键）。
    pub voice_combo: String,
    pub stt_base: String,
    pub stt_model: String,
    pub stt_api_key_env: String,
    /// 听写服务怎么收声音（[stt] way：auto 或 form / message / asked / line / ali_line / qwen_native）。
    pub stt_way: String,
    /// 连续抓屏帧率（[screen] fps，1–60，默认 30）。
    pub fps: u32,
    /// 发图档位（[image] quality：original / standard / low，默认 standard）。
    pub image_quality: crate::crops::ImageQuality,
    /// 通用服务方长边上限（[image] long_side，256–4096，默认 1568）。
    pub image_long_side: u32,
    /// 多服务商（[services.<代号>] 段，可空）。
    pub services: Vec<crate::services::Service>,
    /// 预算上限（[budget] spend_limit，美元；0 = 不限）。
    pub spend_limit_usd: f64,
    /// 代理（[net] proxy：空 = 跟随系统；none = 直连；其余是 HTTP 代理地址）。
    pub proxy: String,
    /// 服务说哪套协议（[model] service_api：auto / responses / chat / messages）。
    pub service_api: String,
    /// 诊断快照开关（[log] pictures，默认关）。
    pub pictures: bool,
    /// 诊断快照最多留几张（[log] pictures_most，1–200，默认 20）。
    pub pictures_most: usize,
    /// 运行日志是否记语音/打字原文（[log] text，默认 false = 只记字数）。
    pub log_text: bool,
    /// 运行日志保留天数（[log] keep_days，0–3650，0 = 不按天删，默认 14）。
    pub log_keep_days: u64,
    /// 运行日志总量上限 MB（[log] max_total_mb，0–100000，0 = 不限，默认 100）。
    pub log_max_total_mb: u64,
    /// 主循环稳态（[steady] 段，T-032）：等稳、重看、确认过期、重试、静默、回看、空闲清场。
    pub steady: crate::steady::SteadyConfig,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            max_steps: DEFAULT_MAX_STEPS,
            max_ms: DEFAULT_MAX_MS,
            base: WireConfig::default().base,
            model: WireConfig::default().model,
            api_key_env: WireConfig::default().api_key_env,
            hotkey: "F8".to_string(),
            listen: "hold".to_string(),
            wake: "小助手".to_string(),
            voice_combo: "off".to_string(),
            stt_base: crate::transcriber::DEFAULT_STT_BASE.to_string(),
            stt_model: crate::transcriber::DEFAULT_STT_MODEL.to_string(),
            stt_api_key_env: crate::transcriber::DEFAULT_STT_KEY_ENV.to_string(),
            stt_way: "auto".to_string(),
            fps: crate::watch::DEFAULT_FPS,
            image_quality: crate::crops::ImageQuality::Standard,
            image_long_side: crate::crops::SIDE_LIMIT,
            services: Vec::new(),
            spend_limit_usd: 0.0,
            proxy: String::new(),
            service_api: "auto".to_string(),
            pictures: false,
            pictures_most: crate::snaps::MOST,
            log_text: false,
            log_keep_days: 14,
            log_max_total_mb: 100,
            steady: crate::steady::SteadyConfig::default(),
        }
    }
}

/// A single problem found while reading settings.toml. `item` names the exact field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsIssue {
    pub line: usize,
    pub section: String,
    pub key: String,
    pub detail: String,
}

impl SettingsIssue {
    /// Neutral one-line startup hint, e.g.
    /// `settings.toml 第 3 行 [budget].max_steps 无效：不是正整数；已用默认值 20；运行 handeye restore 可恢复默认`.
    pub fn hint(&self) -> String {
        format!(
            "settings.toml 第 {} 行 [{}].{} 无效：{}；已用默认值；运行 handeye restore 可恢复默认",
            self.line, self.section, self.key, self.detail
        )
    }
}

/// Parse settings.toml. Returns (settings, first issue if any). Unknown sections/keys and
/// malformed values never abort; the first issue is returned for the startup hint.
pub fn parse_settings(text: &str) -> (Settings, Option<SettingsIssue>) {
    let mut s = Settings::default();
    let mut issue: Option<SettingsIssue> = None;
    let mut section = String::new();
    let note_issue = |line: usize, section: &str, key: &str, detail: &str, slot: &mut Option<SettingsIssue>| {
        if slot.is_none() {
            *slot = Some(SettingsIssue {
                line,
                section: section.to_string(),
                key: key.to_string(),
                detail: detail.to_string(),
            });
        }
    };
    let known_sections = ["budget", "log", "model", "voice", "stt", "net", "screen", "image", "steady"];
    let mut svc_text = String::new();
    for (idx, raw) in text.lines().enumerate() {
        let lineno = idx + 1;
        let l = raw.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        if l.starts_with('[') && l.ends_with(']') {
            section = l[1..l.len() - 1].trim().to_string();
            if section.starts_with("services.") {
                // 多服务商段交给 services::parse_services 统一读，不在这里逐项校验
                svc_text.push_str(l);
                svc_text.push('\n');
                continue;
            }
            if !known_sections.contains(&section.as_str()) {
                note_issue(lineno, &section, "", "未知配置段", &mut issue);
            }
            continue;
        }
        if section.starts_with("services.") {
            svc_text.push_str(l);
            svc_text.push('\n');
            continue;
        }
        let (k, v) = match l.split_once('=') {
            Some((k, v)) => (k.trim(), v.trim()),
            None => {
                note_issue(lineno, &section, "?", "不是 键=值 形式", &mut issue);
                continue;
            }
        };
        let unq = v.trim_matches('"').trim_matches('\'');
        match (section.as_str(), k) {
            ("budget", "max_steps") => match unq.parse::<usize>() {
                Ok(n) if n > 0 => s.max_steps = n,
                _ => note_issue(lineno, "budget", k, "不是正整数", &mut issue),
            },
            ("budget", "max_ms") => match unq.parse::<u64>() {
                Ok(n) if n > 0 => s.max_ms = n,
                _ => note_issue(lineno, "budget", k, "不是正整数", &mut issue),
            },
            ("budget", "spend_limit") => match unq.parse::<f64>() {
                Ok(n) if n.is_finite() && n >= 0.0 => s.spend_limit_usd = n,
                _ => note_issue(lineno, "budget", k, "不是非负数（0 表示不限）", &mut issue),
            },
            ("log", "pictures") => match unq {
                "true" => s.pictures = true,
                "false" => s.pictures = false,
                _ => note_issue(lineno, "log", k, "只能是 true 或 false", &mut issue),
            },
            ("log", "pictures_most") => match unq.parse::<usize>() {
                Ok(n) if (1..=200).contains(&n) => s.pictures_most = n,
                _ => note_issue(lineno, "log", k, "取值范围为 1–200", &mut issue),
            },
            ("log", "text") => match unq {
                "true" => s.log_text = true,
                "false" => s.log_text = false,
                _ => note_issue(lineno, "log", k, "只能是 true 或 false", &mut issue),
            },
            ("log", "keep_days") => match unq.parse::<u64>() {
                Ok(n) if n <= 3650 => s.log_keep_days = n,
                _ => note_issue(lineno, "log", k, "取值范围为 0–3650（0 表示不按天删）", &mut issue),
            },
            ("log", "max_total_mb") => match unq.parse::<u64>() {
                Ok(n) if n <= 100_000 => s.log_max_total_mb = n,
                _ => note_issue(lineno, "log", k, "取值范围为 0–100000（0 表示不限）", &mut issue),
            },
            ("net", "proxy") => {
                if crate::proxy::parse(unq).is_ok() {
                    s.proxy = unq.to_string();
                } else {
                    note_issue(
                        lineno,
                        "net",
                        k,
                        "代理写法不对（留空 = 跟随系统，none = 直连，或 http://主机:端口）",
                        &mut issue,
                    );
                }
            }
            ("model", "base") => {
                if unq.starts_with("http://") || unq.starts_with("https://") {
                    s.base = unq.to_string();
                } else {
                    note_issue(lineno, "model", k, "必须以 http:// 或 https:// 开头", &mut issue);
                }
            }
            ("model", "model") => {
                if unq.is_empty() {
                    note_issue(lineno, "model", k, "不能为空", &mut issue);
                } else {
                    s.model = unq.to_string();
                }
            }
            ("model", "api_key_env") => {
                if unq.is_empty() || !unq.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                    note_issue(lineno, "model", k, "只能是环境变量名（字母数字下划线）", &mut issue);
                } else {
                    s.api_key_env = unq.to_string();
                }
            }
            ("model", "service_api") => match unq {
                "auto" | "responses" | "chat" | "messages" => s.service_api = unq.to_string(),
                _ => note_issue(lineno, "model", k, "只能是 auto / responses / chat / messages", &mut issue),
            },
            ("voice", "hotkey") => {
                if crate::listener::HotkeySpec::parse(unq).is_ok() {
                    s.hotkey = unq.to_string();
                } else {
                    note_issue(lineno, "voice", k, "快捷键写法不对（如 F8 / RCtrl / Mouse4 / F8+Ctrl）", &mut issue);
                }
            }
            ("voice", "wake") => {
                s.wake = unq.to_string();
            }
            ("voice", "combo") => {
                if crate::chord::combo_mask(unq).is_some() {
                    s.voice_combo = unq.to_string();
                } else {
                    note_issue(lineno, "voice", k, "只能是 off 或至少两个修饰键（如 ctrl+alt / ctrl+shift）", &mut issue);
                }
            }
            ("voice", "listen") => {
                if unq == "hold" || unq == "always" {
                    s.listen = unq.to_string();
                } else {
                    note_issue(lineno, "voice", k, "只能是 hold（按住说话）或 always（持续聆听）", &mut issue);
                }
            }
            ("stt", "base") => {
                if unq.starts_with("http://") || unq.starts_with("https://") {
                    s.stt_base = unq.to_string();
                } else {
                    note_issue(lineno, "stt", k, "必须以 http:// 或 https:// 开头", &mut issue);
                }
            }
            ("stt", "model") => {
                if unq.is_empty() {
                    note_issue(lineno, "stt", k, "不能为空", &mut issue);
                } else {
                    s.stt_model = unq.to_string();
                }
            }
            ("stt", "api_key_env") => {
                if unq.is_empty() || !unq.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                    note_issue(lineno, "stt", k, "只能是环境变量名（字母数字下划线）", &mut issue);
                } else {
                    s.stt_api_key_env = unq.to_string();
                }
            }
            ("stt", "way") => {
                if unq == "auto" || crate::hearing::Way::from_key(unq).is_some() {
                    s.stt_way = unq.to_string();
                } else {
                    note_issue(lineno, "stt", k, "只能是 auto / form / message / asked / line / ali_line / qwen_native", &mut issue);
                }
            }
            ("screen", "fps") => match unq.parse::<u32>() {
                Ok(n) if (1..=60).contains(&n) => s.fps = n,
                _ => note_issue(lineno, "screen", k, "取值范围为 1–60", &mut issue),
            },
            ("image", "quality") => match crate::crops::ImageQuality::parse(unq) {
                Some(q) => s.image_quality = q,
                None => note_issue(lineno, "image", k, "只能是 original / standard / low", &mut issue),
            },
            ("image", "long_side") => match unq.parse::<u32>() {
                Ok(n) if (256..=4096).contains(&n) => s.image_long_side = n,
                _ => note_issue(lineno, "image", k, "取值范围为 256–4096", &mut issue),
            },
            ("steady", "still_ms") => match unq.parse::<u64>() {
                Ok(n) if (100..=10_000).contains(&n) => s.steady.still_ms = n,
                _ => note_issue(lineno, "steady", k, "取值范围为 100–10000", &mut issue),
            },
            ("steady", "still_most_ms") => match unq.parse::<u64>() {
                Ok(n) if (500..=60_000).contains(&n) => s.steady.still_most_ms = n,
                _ => note_issue(lineno, "steady", k, "取值范围为 500–60000", &mut issue),
            },
            ("steady", "relook_ms") => match unq.parse::<u64>() {
                Ok(n) if (50..=5_000).contains(&n) => s.steady.relook_ms = n,
                _ => note_issue(lineno, "steady", k, "取值范围为 50–5000", &mut issue),
            },
            ("steady", "relook_extra") => match unq.parse::<u32>() {
                Ok(n) if (0..=10).contains(&n) => s.steady.relook_extra = n,
                _ => note_issue(lineno, "steady", k, "取值范围为 0–10", &mut issue),
            },
            ("steady", "confirm_fresh_ms") => match unq.parse::<u64>() {
                Ok(n) if (1_000..=600_000).contains(&n) => s.steady.confirm_fresh_ms = n,
                _ => note_issue(lineno, "steady", k, "取值范围为 1000–600000", &mut issue),
            },
            ("steady", "retry_most") => match unq.parse::<u32>() {
                Ok(n) if (1..=1_000).contains(&n) => s.steady.retry_most = n,
                _ => note_issue(lineno, "steady", k, "取值范围为 1–1000", &mut issue),
            },
            ("steady", "retry_window_ms") => match unq.parse::<u64>() {
                Ok(n) if (1_000..=3_600_000).contains(&n) => s.steady.retry_window_ms = n,
                _ => note_issue(lineno, "steady", k, "取值范围为 1000–3600000", &mut issue),
            },
            ("steady", "quiet_ms") => match unq.parse::<u64>() {
                Ok(n) if (1_000..=120_000).contains(&n) => s.steady.quiet_ms = n,
                _ => note_issue(lineno, "steady", k, "取值范围为 1000–120000", &mut issue),
            },
            ("steady", "quiet_think_ms") => match unq.parse::<u64>() {
                Ok(n) if (1_000..=600_000).contains(&n) => s.steady.quiet_think_ms = n,
                _ => note_issue(lineno, "steady", k, "取值范围为 1000–600000", &mut issue),
            },
            ("steady", "earlier_for_ms") => match unq.parse::<u64>() {
                Ok(n) if (60_000..=86_400_000).contains(&n) => s.steady.earlier_for_ms = n,
                _ => note_issue(lineno, "steady", k, "取值范围为 60000–86400000", &mut issue),
            },
            ("steady", "earlier_most") => match unq.parse::<usize>() {
                Ok(n) if (1..=50).contains(&n) => s.steady.earlier_most = n,
                _ => note_issue(lineno, "steady", k, "取值范围为 1–50", &mut issue),
            },
            ("steady", "idle_clear_ms") => match unq.parse::<u64>() {
                Ok(n) if (1_000..=3_600_000).contains(&n) => s.steady.idle_clear_ms = n,
                _ => note_issue(lineno, "steady", k, "取值范围为 1000–3600000", &mut issue),
            },
            _ => note_issue(lineno, &section, k, "未知配置项", &mut issue),
        }
    }
    s.services = crate::services::parse_services(&svc_text);
    (s, issue)
}

/// Load settings from `<root>/settings.toml`; returns the settings plus an optional issue for
/// the startup hint. Missing file = defaults silently.
pub fn load_settings_checked(root: &Path) -> (Settings, Option<SettingsIssue>) {
    match fs::read_to_string(root.join("settings.toml")) {
        Ok(text) => parse_settings(&text),
        Err(_) => (Settings::default(), None),
    }
}

pub fn load_settings(root: &Path) -> Settings {
    load_settings_checked(root).0
}

/// 运行日志选项（[log] text / keep_days / max_total_mb），给 `logging::Logger` 用。
pub fn log_config(root: &Path) -> crate::logging::LogConfig {
    let s = load_settings(root);
    crate::logging::LogConfig {
        text: s.log_text,
        keep_days: s.log_keep_days,
        max_total_mb: s.log_max_total_mb,
    }
}

/// 主任务提示词：读 `prompts/` 下按场景分好的文件，缺的补写、坏的报行号并用内置默认。
pub fn load_prompt(root: &Path) -> String {
    let (text, issues) = crate::prompts::load_main(root);
    for i in &issues {
        eprintln!("提示词有问题，已退回内置默认：{}", i);
    }
    text
}

/// 主任务提示词的内置默认原文（带 `//` 说明），与仓库 `defaults/prompts/system.txt` 一致。
pub fn default_prompt_text() -> String {
    crate::prompts::default_text("system.txt")
        .unwrap_or(crate::wire::SYSTEM_PROMPT)
        .replace("\r\n", "\n")
}

/// Files restored by `restore`: settings.toml plus every prompt scene under prompts/.
pub fn restore_defaults(root: &Path, ts: u64) -> Vec<(String, &'static str)> {
    let mut files: Vec<(String, String)> = vec![("settings.toml".to_string(), DEFAULT_SETTINGS_TEXT.to_string())];
    for (name, text) in crate::prompts::SCENES {
        files.push((format!("prompts/{name}"), text.replace("\r\n", "\n")));
    }
    let mut lines = Vec::new();
    for (rel, default_text) in files {
        let path = root.join(&rel);
        let current = fs::read_to_string(&path).ok();
        match current {
            Some(cur) if cur == default_text => lines.push((rel.to_string(), "unchanged")),
            Some(cur) => {
                let bak = root
                    .join("backups")
                    .join(format!("restore_{}", ts))
                    .join(&rel);
                if let Some(parent) = bak.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                if fs::write(&bak, cur.as_bytes()).is_err() {
                    lines.push((rel.to_string(), "error"));
                    continue;
                }
                if let Some(parent) = path.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                if fs::write(&path, default_text.as_bytes()).is_ok() {
                    lines.push((rel.to_string(), "restored"));
                } else {
                    lines.push((rel.to_string(), "error"));
                }
            }
            None => {
                if let Some(parent) = path.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                if fs::write(&path, default_text.as_bytes()).is_ok() {
                    lines.push((rel.to_string(), "created"));
                } else {
                    lines.push((rel.to_string(), "error"));
                }
            }
        }
    }
    lines
}

/// Plain-text block the user can copy to an AI to edit settings: current settings, prompt scenes,
/// guidance, and an explicit reminder that credential *values* are not in the file (env name only).
pub fn export_ai_text(root: &Path) -> String {
    let (s, issue) = load_settings_checked(root);
    let mut out = String::new();
    out.push_str("# HandEye 配置导出（让 AI 帮你改）\n\n");
    out.push_str("请帮我修改下面的配置，只改 settings.toml 与 prompts/ 下的场景文件，不要写任何密钥值。\n\n");
    out.push_str("## settings.toml 当前内容\n");
    match fs::read_to_string(root.join("settings.toml")) {
        Ok(t) => out.push_str(&t),
        Err(_) => out.push_str(&format!("(缺失，使用默认)\n{}", DEFAULT_SETTINGS_TEXT)),
    }
    out.push_str("\n## 生效值（校验后）\n");
    out.push_str(&format!(
        "max_steps={} max_ms={} base={} model={} api_key_env={}\n",
        s.max_steps, s.max_ms, s.base, s.model, s.api_key_env
    ));
    if let Some(i) = &issue {
        out.push_str(&format!("## 当前校验提示\n{}\n", i.hint()));
    }
    out.push_str("\n## 提示词（prompts/ 目录，改后重启生效）\n");
    out.push_str("- 以 // 开头的行是写给人看的说明，不会发给模型；{{名字}} … {{/名字}} 是条件片段，只在对应情形带上。\n");
    for (name, default) in crate::prompts::SCENES {
        out.push_str(&format!("\n### prompts/{}\n", name));
        let path = root.join("prompts").join(name);
        let body = match fs::read_to_string(&path) {
            Ok(t) if !t.trim().is_empty() => t.replace("\r\n", "\n"),
            _ => default.replace("\r\n", "\n"),
        };
        out.push_str(&body);
        if !out.ends_with('\n') {
            out.push('\n');
        }
    }
    out.push_str("\n## 说明\n- 修改 settings.toml 重启生效；修改 prompts/ 下的文件重启生效。\n- api_key_env 只写环境变量名，不要写 Key 值。\n- 改坏了运行 handeye restore 恢复默认（改过的文件会先备份）。\n");
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn repo_defaults_templates_match_builtin_defaults() {
        // 仓库里的模板就是“恢复默认”写出来的内容，两处不一致 CI 会直接红
        let norm = |s: &str| s.replace("\r\n", "\n");
        assert_eq!(norm(include_str!("../defaults/settings.toml")), norm(super::DEFAULT_SETTINGS_TEXT));
        assert_eq!(norm(include_str!("../defaults/prompts/system.txt")), norm(&super::default_prompt_text()));
    }

    use super::*;
    use std::path::PathBuf;

    #[test]
    fn image_section_is_parsed_and_validated() {
        let (s, issue) = parse_settings("[image]\nquality = \"low\"\nlong_side = 1024\n");
        assert!(issue.is_none(), "{:?}", issue);
        assert_eq!(s.image_quality, crate::crops::ImageQuality::Low);
        assert_eq!(s.image_long_side, 1024);
        let (s, issue) = parse_settings("[image]\nquality = \"weird\"\n");
        let issue = issue.expect("quality 非法要报");
        assert_eq!((issue.section.as_str(), issue.key.as_str()), ("image", "quality"));
        assert_eq!(s.image_quality, crate::crops::ImageQuality::Standard);
        let (_, issue) = parse_settings("[image]\nlong_side = 5\n");
        assert_eq!(issue.expect("long_side 越界要报").key, "long_side");
        let (s, issue) = parse_settings("[image]\nquality = \"original\"\n");
        assert!(issue.is_none());
        assert_eq!(s.image_quality, crate::crops::ImageQuality::Original);
    }

    #[test]
    fn spend_limit_and_proxy_are_parsed_and_validated() {
        let (s, issue) = parse_settings("[budget]\nspend_limit = 0.5\n[net]\nproxy = \"http://127.0.0.1:7890\"\n");
        assert!(issue.is_none(), "{:?}", issue);
        assert_eq!(s.spend_limit_usd, 0.5);
        assert_eq!(s.proxy, "http://127.0.0.1:7890");
        let (s, issue) = parse_settings("[budget]\nspend_limit = -1\n");
        let issue = issue.expect("负数要报");
        assert_eq!((issue.section.as_str(), issue.key.as_str()), ("budget", "spend_limit"));
        assert_eq!(s.spend_limit_usd, 0.0);
        let (s, issue) = parse_settings("[net]\nproxy = \"none\"\n");
        assert!(issue.is_none());
        assert_eq!(s.proxy, "none");
        let (s, issue) = parse_settings("[net]\nproxy = \"socks5://x\"\n");
        let issue = issue.expect("不支持的代理写法要报");
        assert_eq!((issue.section.as_str(), issue.key.as_str()), ("net", "proxy"));
        assert_eq!(s.proxy, "");
    }

    #[test]
    fn service_api_is_parsed_and_validated() {
        let (s, issue) = parse_settings("[model]\nservice_api = \"responses\"\n");
        assert!(issue.is_none(), "{:?}", issue);
        assert_eq!(s.service_api, "responses");
        for v in ["chat", "messages", "auto"] {
            let (s, issue) = parse_settings(&format!("[model]\nservice_api = \"{v}\"\n"));
            assert!(issue.is_none(), "{v}: {:?}", issue);
            assert_eq!(s.service_api, v);
        }
        let (s, issue) = parse_settings("[model]\nservice_api = \"grpc\"\n");
        let issue = issue.expect("不认识的协议要报");
        assert_eq!((issue.section.as_str(), issue.key.as_str()), ("model", "service_api"));
        assert_eq!(s.service_api, "auto");
    }

    #[test]
    fn snapshot_switch_and_limit_are_parsed_and_validated() {
        let (s, issue) = parse_settings("[log]\npictures = true\npictures_most = 30\n");
        assert!(issue.is_none(), "{:?}", issue);
        assert!(s.pictures);
        assert_eq!(s.pictures_most, 30);
        let (s, issue) = parse_settings("[log]\npictures = maybe\n");
        let issue = issue.expect("非 true/false 要报");
        assert_eq!((issue.section.as_str(), issue.key.as_str()), ("log", "pictures"));
        assert!(!s.pictures);
        let (s, issue) = parse_settings("[log]\npictures_most = 0\n");
        let issue = issue.expect("0 张要报");
        assert_eq!((issue.section.as_str(), issue.key.as_str()), ("log", "pictures_most"));
        assert_eq!(s.pictures_most, 20);
        let (s, issue) = parse_settings("[log]\npictures_most = 999\n");
        assert!(issue.is_some());
        assert_eq!(s.pictures_most, 20);
    }

    #[test]
    fn log_text_and_retention_defaults_and_bounds() {
        let d = Settings::default();
        assert_eq!((d.log_text, d.log_keep_days, d.log_max_total_mb), (false, 14, 100));
        let (s, issue) = parse_settings("[log]\ntext = true\nkeep_days = 0\nmax_total_mb = 0\n");
        assert!(issue.is_none(), "{:?}", issue);
        assert!(s.log_text);
        assert_eq!((s.log_keep_days, s.log_max_total_mb), (0, 0));
        let (_, issue) = parse_settings("[log]\ntext = maybe\n");
        assert_eq!(issue.expect("非 true/false 要报").key, "text");
        let (_, issue) = parse_settings("[log]\nkeep_days = 9999\n");
        assert_eq!(issue.expect("超过 3650 要报").key, "keep_days");
        let (_, issue) = parse_settings("[log]\nmax_total_mb = 999999\n");
        assert_eq!(issue.expect("超过 100000 要报").key, "max_total_mb");
        // 没写 [log] 新键时取默认值
        let (s, issue) = parse_settings("[log]\npictures = false\n");
        assert!(issue.is_none());
        assert_eq!((s.log_text, s.log_keep_days, s.log_max_total_mb), (false, 14, 100));
    }

    #[test]
    fn steady_section_defaults_and_bounds() {
        let d = Settings::default().steady;
        assert_eq!((d.still_ms, d.still_most_ms, d.relook_ms, d.relook_extra), (1500, 6000, 800, 2));
        assert_eq!((d.confirm_fresh_ms, d.retry_most, d.retry_window_ms), (60_000, 30, 60_000));
        assert_eq!((d.quiet_ms, d.quiet_think_ms), (12_000, 60_000));
        assert_eq!((d.earlier_for_ms, d.earlier_most, d.idle_clear_ms), (7_200_000, 8, 180_000));

        let (s, issue) = parse_settings(
            "[steady]\nstill_ms = 2000\nrelook_extra = 3\nearlier_most = 12\nidle_clear_ms = 100\n",
        );
        let issue = issue.expect("越界的 idle_clear_ms 要报");
        assert_eq!((issue.section.as_str(), issue.key.as_str()), ("steady", "idle_clear_ms"));
        assert_eq!(s.steady.still_ms, 2000);
        assert_eq!(s.steady.relook_extra, 3);
        assert_eq!(s.steady.earlier_most, 12);
        assert_eq!(s.steady.idle_clear_ms, 180_000);

        // An older settings file without [steady] keeps the built-in defaults silently.
        let (s, issue) = parse_settings("[budget]\nmax_steps = 10\n");
        assert!(issue.is_none(), "{:?}", issue);
        assert_eq!(s.steady, Settings::default().steady);
    }

    #[test]
    fn services_sections_are_parsed_from_settings() {
        let (s, issue) = parse_settings(
            "[services.openrouter]\nname = \"OpenRouter\"\nurl = \"https://openrouter.ai/api/v1\"\nmodel = \"qwen/qwen3-vl\"\n",
        );
        assert!(issue.is_none(), "{:?}", issue);
        assert_eq!(s.services.len(), 1);
        assert_eq!(s.services[0].id, "openrouter");
        assert_eq!(s.services[0].name, "OpenRouter");
        assert_eq!(s.services[0].url, "https://openrouter.ai/api/v1");
        assert_eq!(s.services[0].key_env, "HANDEYE_KEY_OPENROUTER");
        assert_eq!(s.services[0].model, "qwen/qwen3-vl");
        // 没有 services 段时为空
        let (s, _) = parse_settings("[budget]\nmax_steps = 5\n");
        assert!(s.services.is_empty());
    }

    #[test]
    fn voice_combo_defaults_off_and_validates() {
        let s = Settings::default();
        assert_eq!(s.voice_combo, "off");
        let (s, issue) = parse_settings("[voice]\ncombo = \"ctrl+alt\"\n");
        assert!(issue.is_none(), "{:?}", issue);
        assert_eq!(s.voice_combo, "ctrl+alt");
        let (s, issue) = parse_settings("[voice]\ncombo = \"ctrl\"\n");
        let issue = issue.expect("单个修饰键要报");
        assert_eq!((issue.section.as_str(), issue.key.as_str()), ("voice", "combo"));
        assert_eq!(s.voice_combo, "off");
        let (s, issue) = parse_settings("[voice]\ncombo = \"off\"\n");
        assert!(issue.is_none());
        assert_eq!(s.voice_combo, "off");
    }

    #[test]
    fn stt_way_is_parsed_and_validated() {
        let (s, issue) = parse_settings("[stt]\nway = \"line\"\n");
        assert!(issue.is_none(), "{:?}", issue);
        assert_eq!(s.stt_way, "line");
        let (s, issue) = parse_settings("[stt]\nway = \"nope\"\n");
        let issue = issue.expect("way 非法要报");
        assert_eq!((issue.section.as_str(), issue.key.as_str()), ("stt", "way"));
        assert_eq!(s.stt_way, "auto");
        let (s, issue) = parse_settings("[stt]\nway = \"auto\"\n");
        assert!(issue.is_none());
        assert_eq!(s.stt_way, "auto");
    }

    #[test]
    fn screen_fps_is_validated_1_to_60() {
        let (s, issue) = parse_settings("[screen]\nfps = 45\n");
        assert_eq!(s.fps, 45);
        assert!(issue.is_none());
        let (s, issue) = parse_settings("[screen]\nfps = 61\n");
        assert_eq!(s.fps, crate::watch::DEFAULT_FPS, "越界回落默认 30");
        let issue = issue.expect("issue expected");
        assert_eq!((issue.section.as_str(), issue.key.as_str()), ("screen", "fps"));
        assert!(issue.hint().contains("1–60"));
        let (s, issue) = parse_settings("[screen]\nfps = 0\n");
        assert_eq!(s.fps, crate::watch::DEFAULT_FPS);
        assert!(issue.is_some());
    }

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("handeye_settings_{}_{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn bad_setting_names_exact_item_and_restore_recovers() {
        let root = tmp("bad");
        fs::write(
            root.join("settings.toml"),
            "# c\n[budget]\nmax_steps = abc\nmax_ms = 5000\n",
        )
        .unwrap();
        let (_s, issue) = load_settings_checked(&root);
        let issue = issue.expect("issue expected");
        assert_eq!(issue.section, "budget");
        assert_eq!(issue.key, "max_steps");
        assert_eq!(issue.line, 3);
        let hint = issue.hint();
        assert!(hint.contains("max_steps") && hint.contains("第 3 行"), "{}", hint);
        // defaults still usable
        assert_eq!(load_settings(&root).max_steps, 20);
        // restore
        let lines = restore_defaults(&root, 123);
        assert!(lines.iter().any(|(f, a)| f == "settings.toml" && *a == "restored"));
        let (_s, issue2) = load_settings_checked(&root);
        assert!(issue2.is_none());
    }

    #[test]
    fn unknown_key_and_bad_url_are_reported() {
        let (_, issue) = parse_settings("[model]\nbase = http://ok\nbogus = 1\n");
        let i = issue.unwrap();
        assert_eq!(i.key, "bogus");
        assert!(i.hint().contains("未知配置项"));
        let (_, issue) = parse_settings("[model]\nbase = ftp://x\n");
        assert!(issue.unwrap().hint().contains("http"));
        let (_, issue) = parse_settings("[budget]\nmax_ms = 0\n");
        assert_eq!(issue.unwrap().key, "max_ms");
    }

    #[test]
    fn prompt_edit_applies_after_reload() {
        let root = tmp("prompt");
        fs::create_dir_all(root.join("prompts")).unwrap();
        fs::write(root.join("prompts").join("system.txt"), "PROMPT_A\n").unwrap();
        assert_eq!(load_prompt(&root), "PROMPT_A");
        fs::write(root.join("prompts").join("system.txt"), "PROMPT_B\n").unwrap();
        assert_eq!(load_prompt(&root), "PROMPT_B");
        // 其它场景文件缺失时自动补写，不崩
        assert!(root.join("prompts").join("relook.txt").is_file());
        assert!(root.join("prompts").join("annotate.txt").is_file());
        assert!(root.join("prompts").join("notes.txt").is_file());
    }

    #[test]
    fn ai_export_has_no_credential_value() {
        let root = tmp("export");
        fs::write(
            root.join("settings.toml"),
            "[budget]\nmax_steps = 5\nmax_ms = 5000\n[model]\nbase = \"http://x\"\nmodel = \"m\"\napi_key_env = \"MY_KEY\"\n",
        )
        .unwrap();
        let text = export_ai_text(&root);
        assert!(text.contains("max_steps=5"));
        assert!(text.contains("api_key_env=MY_KEY"));
        assert!(!text.contains("sk-"));
        assert_eq!(crate::scan_text_for_credentials(&text), 0);
    }
}

/// Validate + save settings sent by the settings window (JSON object). Returns a JSON reply
/// `{"ok":true,...}` or `{"ok":false,"error":"..."}`. Old file is backed up first.
pub fn apply_settings_json(root: &Path, j: &crate::wire::Json) -> String {
    let reply = |ok: bool, msg: &str| -> String {
        let obj = crate::wire::Json::Obj(vec![
            ("ok".to_string(), crate::wire::Json::Bool(ok)),
            ("message".to_string(), crate::wire::Json::Str(msg.to_string())),
        ]);
        obj.render()
    };
    let num = |key: &str| j.get(key).and_then(|v| v.as_f64());
    let txt = |key: &str| j.get(key).and_then(|v| v.as_str()).map(|s| s.to_string());
    let max_steps = match num("max_steps") {
        Some(n) if n.is_finite() && n >= 1.0 && n <= 1000.0 => n as usize,
        _ => return reply(false, "[budget].max_steps 必须是 1~1000 的整数"),
    };
    let max_ms = match num("max_ms") {
        Some(n) if n.is_finite() && n >= 100.0 && n <= 3_600_000.0 => n as u64,
        _ => return reply(false, "[budget].max_ms 必须是 100~3600000 的整数"),
    };
    let base = match txt("base") {
        Some(b) if b.starts_with("http://") || b.starts_with("https://") => b,
        _ => return reply(false, "[model].base 必须以 http:// 或 https:// 开头"),
    };
    let model = match txt("model") {
        Some(m) if !m.trim().is_empty() => m.trim().to_string(),
        _ => return reply(false, "[model].model 不能为空"),
    };
    let api_key_env = match txt("api_key_env") {
        Some(e) if !e.is_empty() && e.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') => e,
        _ => return reply(false, "[model].api_key_env 只能是环境变量名（字母数字下划线）"),
    };
    let (old, _) = load_settings_checked(root);
    let text = format!(
        "# HandEye settings（可改，重启生效）\n[budget]\nmax_steps = {}\nmax_ms = {}\n\n[model]\nbase = \"{}\"\nmodel = \"{}\"\napi_key_env = \"{}\"\n\n[voice]\nhotkey = \"{}\"\nlisten = \"{}\"\n\n[stt]\nbase = \"{}\"\nmodel = \"{}\"\napi_key_env = \"{}\"\n\n[screen]\nfps = {}\n",
        max_steps, max_ms, base, model, api_key_env, old.hotkey, old.listen, old.stt_base, old.stt_model, old.stt_api_key_env, old.fps
    );
    let path = root.join("settings.toml");
    if let Ok(old) = fs::read_to_string(&path) {
        if old != text {
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let bak = root.join("backups").join(format!("settings_{}", ts)).join("settings.toml");
            if let Some(p) = bak.parent() {
                let _ = fs::create_dir_all(p);
            }
            let _ = fs::write(&bak, old.as_bytes());
        }
    }
    match fs::write(&path, text.as_bytes()) {
        Ok(_) => reply(true, "已保存，重启后生效"),
        Err(e) => reply(false, &format!("保存失败：{}", e)),
    }
}

#[cfg(test)]
mod apply_tests {
    use super::*;
    use crate::wire::Json;

    #[test]
    fn settings_window_save_validates_and_writes() {
        let root = std::env::temp_dir().join(format!("handeye_apply_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let bad = Json::parse(r#"{"max_steps":0,"max_ms":1000,"base":"http://x","model":"m","api_key_env":"K"}"#).unwrap();
        let r = apply_settings_json(&root, &bad);
        assert!(r.contains("\"ok\":false"), "{}", r);
        assert!(r.contains("max_steps"));
        let good = Json::parse(r#"{"max_steps":9,"max_ms":9000,"base":"http://x","model":"m","api_key_env":"K"}"#).unwrap();
        let r = apply_settings_json(&root, &good);
        assert!(r.contains("\"ok\":true"), "{}", r);
        let s = load_settings(&root);
        assert_eq!(s.max_steps, 9);
        assert_eq!(s.max_ms, 9000);
        // saving again with different value leaves a backup of the old file
        let good2 = Json::parse(r#"{"max_steps":10,"max_ms":9000,"base":"http://x","model":"m","api_key_env":"K"}"#).unwrap();
        assert!(apply_settings_json(&root, &good2).contains("\"ok\":true"));
        let backups = root.join("backups");
        let mut found = false;
        for e in fs::read_dir(&backups).unwrap().flatten() {
            let p = e.path().join("settings.toml");
            if let Ok(t) = fs::read_to_string(p) {
                if t.contains("max_steps = 9") {
                    found = true;
                }
            }
        }
        assert!(found, "backup before overwrite missing");
    }
}
