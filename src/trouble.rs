//! trouble.rs — T-024 错误人话化（学 SayHand trouble.rs 的思路自研，不抄代码）。
//!
//! 十类常见错误（网络 / Key / 模型 / 音频 / 权限 / 磁盘 / 签名 / 更新 / 解析 / 超时）
//! 各自翻译成「一句人话 + 一个可做动作」。人话里绝不带堆栈或原始报文；
//! 完整原文交给 `explain_logged` 写进日志（由 logging::Logger 统一脱敏）。

#![allow(dead_code)]

use crate::logging::{Channel, Logger};

/// 十类错误（外带一个兜底 Other）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trouble {
    Network,
    Key,
    Model,
    Audio,
    Permission,
    Disk,
    Signature,
    Update,
    Parse,
    Timeout,
    /// T-040：动作路由暂不支持（还没接上的动作 / 认不出的写法），返回 refused 时的人话。
    Unsupported,
    Other,
}

/// 用户接下来能按的一个动作。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Do {
    Retry,
    CheckNet,
    OpenSettings,
    CheckMic,
    AsAdmin,
    FreeDisk,
    Redownload,
    CheckUpdate,
    OpenLog,
}

impl Do {
    /// 按钮上的字（跟在人话后面）。
    pub fn button(self) -> &'static str {
        match self {
            Do::Retry => "重试",
            Do::CheckNet => "检查网络",
            Do::OpenSettings => "打开设置",
            Do::CheckMic => "检查麦克风",
            Do::AsAdmin => "以管理员运行",
            Do::FreeDisk => "清理磁盘",
            Do::Redownload => "重新下载",
            Do::CheckUpdate => "检查更新",
            Do::OpenLog => "打开日志",
        }
    }
}

/// 给用户看的一行：人话 + 按钮字。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Said {
    pub trouble: Trouble,
    pub words: &'static str,
    pub button: &'static str,
}

impl Trouble {
    /// 从一段原始错误文本判断属于哪一类（先具体后笼统）。
    pub fn of(detail: &str) -> Self {
        let low = detail.to_lowercase();
        let has = |words: &[&str]| words.iter().any(|w| low.contains(w));
        // 单独出现的数字错误码，不匹配 id 里夹带的数字
        let code = |n: &str| low.split(|c: char| !c.is_ascii_alphanumeric()).any(|w| w == n);
        if has(&["签名", "signtool", "验证签", "0x800b0100", "0x80096010", "certificate", "证书"]) {
            return Trouble::Signature;
        }
        if has(&["更新失败", "检查更新", "update.json", "下载更新", "更新清单", "update failed"]) {
            return Trouble::Update;
        }
        if has(&["磁盘", "空间不足", "no space", "os error 112", "写不进", "read-only", "只读"])
            || code("112")
        {
            return Trouble::Disk;
        }
        if has(&["拒绝访问", "access denied", "权限不足", "permission denied", "os error 5", "0x80070005", "unauthorized access"])
            || code("5")
        {
            return Trouble::Permission;
        }
        if has(&["invalid_api_key", "incorrect api key", "authentication", "key 无效", "api key", "apikey", "401"])
            || code("401")
        {
            return Trouble::Key;
        }
        if has(&["model not found", "no such model", "模型不存在", "不支持该模型", "invalid model", "model_not_found", "没有这个模型", "模型不可用"]) {
            return Trouble::Model;
        }
        if has(&["麦克风", "mic", "audio", "声音设备", "录音", "音频", "wasapi"]) {
            return Trouble::Audio;
        }
        if has(&["还没接上", "暂不支持", "unsupported", "not_supported"]) {
            return Trouble::Unsupported;
        }
        if has(&["超时", "timed out", "timeout", "deadline"]) {
            return Trouble::Timeout;
        }
        if has(&["dns", "连不上", "无法连接", "connect", "network", "网络", "error sending request", "os error 100"])
            || code("100")
        {
            return Trouble::Network;
        }
        if has(&["解析", "parse", "invalid json", "json", "无法识别的动作", "unexpected token", "反序列化"]) {
            return Trouble::Parse;
        }
        Trouble::Parse
    }

    /// 一句人话：不带句号逗号，不漏原始报文/堆栈，尽量 40 字以内。
    pub fn words(self) -> &'static str {
        match self {
            Trouble::Network => "连不上服务器 网络可能没通",
            Trouble::Key => "Key 不对或已失效",
            Trouble::Model => "这个模型用不了 换个模型试试",
            Trouble::Audio => "麦克风用不了 听不到你说话",
            Trouble::Permission => "没有权限 系统拦住了这一步",
            Trouble::Disk => "磁盘空间不够 写不进去了",
            Trouble::Signature => "签名对不上 这个包不能直接用",
            Trouble::Update => "更新没成功 现在还是原来的版本",
            Trouble::Parse => "收到看不懂的内容 这一步没做成",
            Trouble::Timeout => "等了太久没有回应",
            Trouble::Unsupported => "这个动作还没接上 暂时做不了",
            Trouble::Other => "这一步没做成",
        }
    }

    /// 用户现在能做的一个动作。
    pub fn action(self) -> Do {
        match self {
            Trouble::Network => Do::CheckNet,
            Trouble::Key => Do::OpenSettings,
            Trouble::Model => Do::OpenSettings,
            Trouble::Audio => Do::CheckMic,
            Trouble::Permission => Do::AsAdmin,
            Trouble::Disk => Do::FreeDisk,
            Trouble::Signature => Do::Redownload,
            Trouble::Update => Do::CheckUpdate,
            Trouble::Parse => Do::Retry,
            Trouble::Timeout => Do::Retry,
            Trouble::Unsupported => Do::OpenLog,
            Trouble::Other => Do::OpenLog,
        }
    }
}

/// 把一段原始错误翻成给用户的一行。
pub fn explain(detail: &str) -> Said {
    let t = Trouble::of(detail);
    Said {
        trouble: t,
        words: t.words(),
        button: t.action().button(),
    }
}

/// 把一段原始错误翻成给用户的一行，同时把**全文**记进日志（日志内部统一脱敏）。
pub fn explain_logged(detail: &str, log: &Logger) -> Said {
    let s = explain(detail);
    let line = format!(
        "trouble kind={} action={} detail={}",
        kind_name(s.trouble),
        s.button,
        detail.replace(['\r', '\n'], " ")
    );
    let _ = log.log(Channel::System, &line);
    s
}

/// 类别名，写日志用（英文短名，中性）。
pub fn kind_name(t: Trouble) -> &'static str {
    match t {
        Trouble::Network => "network",
        Trouble::Key => "key",
        Trouble::Model => "model",
        Trouble::Audio => "audio",
        Trouble::Permission => "permission",
        Trouble::Disk => "disk",
        Trouble::Signature => "signature",
        Trouble::Update => "update",
        Trouble::Parse => "parse",
        Trouble::Timeout => "timeout",
        Trouble::Unsupported => "unsupported",
        Trouble::Other => "other",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logging::Logger;

    fn samples() -> Vec<(&'static str, Trouble)> {
        vec![
            ("error sending request for url (https://api.example/v1/chat)", Trouble::Network),
            ("HTTP 401 Unauthorized: {\"error\":{\"code\":\"invalid_api_key\"}}", Trouble::Key),
            ("HTTP 404: model_not_found: 没有这个模型 qwen-vl-max", Trouble::Model),
            ("wasapi: 无法打开麦克风 设备被占用", Trouble::Audio),
            ("创建设置文件失败: 拒绝访问 (os error 5)", Trouble::Permission),
            ("写入抓屏缓存失败: No space left on device (os error 112)", Trouble::Disk),
            ("signtool verify 失败 0x800B0100 证书链不对", Trouble::Signature),
            ("检查更新失败: update.json 拉不下来", Trouble::Update),
            ("解析模型返回失败: invalid json at line 1 column 0\npanicked at src/agent.rs:412", Trouble::Parse),
            ("等云端回应 超时: deadline has elapsed", Trouble::Timeout),
        ]
    }

    #[test]
    fn ten_kinds_each_plain_words_plus_one_action_10_of_10() {
        let mut ok = 0;
        for (raw, want) in samples() {
            let s = explain(raw);
            assert_eq!(s.trouble, want, "{raw}");
            assert!(!s.words.is_empty() && s.words.chars().count() < 40, "{raw}: {}", s.words);
            assert!(!s.words.contains(['。', '，', '\n', '\r']), "{}", s.words);
            assert!(!s.button.is_empty());
            assert_eq!(s.button, want.action().button());
            ok += 1;
        }
        assert_eq!(ok, 10, "10 类错误 10/10");
    }

    #[test]
    fn stack_trace_never_shows_up_in_plain_words_10_of_10() {
        for (raw, _) in samples() {
            let s = explain(raw);
            for bad in ["panicked", "stack backtrace", "src/agent.rs", "HTTP 401", "os error", "0x800"] {
                assert!(!s.words.contains(bad), "{} in {}", bad, s.words);
            }
            assert!(!s.words.contains(raw));
        }
    }

    #[test]
    fn full_text_goes_to_log_10_of_10() {
        let dir = std::env::temp_dir().join(format!("handeye_trouble_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let log = Logger::init(&dir).unwrap();
        for (raw, _) in samples() {
            let s = explain_logged(raw, &log);
            assert_eq!(s.trouble, Trouble::of(raw));
        }
        let text = std::fs::read_to_string(log.path(Channel::System)).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 10);
        for (raw, want) in samples() {
            let needle = raw.replace(['\r', '\n'], " ");
            assert!(
                lines.iter().any(|l| l.contains(&needle) && l.contains(kind_name(want))),
                "日志里应有全文: {raw}"
            );
        }
        // 堆栈原文留在日志里，但人话里没有
        assert!(lines.iter().any(|l| l.contains("panicked at src/agent.rs:412")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unknown_error_still_gets_words_and_a_button() {
        let s = explain("something odd happened");
        assert_eq!(s.trouble, Trouble::Parse);
        assert!(!s.words.is_empty() && !s.button.is_empty());
    }
}
