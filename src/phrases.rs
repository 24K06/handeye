//! phrases.rs — instant voice-phrase checks (T-012), learned from SayHand's approach:
//! small fixed phrase tables so stop / confirm / cancel work at once without a model.
//!
//! The whole utterance decides; anything longer or mixed does not count. Chinese and English
//! are both covered.

#![allow(dead_code)]

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VoiceCommand {
    None,
    Stop,
    Confirm,
    Refuse,
    /// A correction cue: 不对 / 算了 / 不是 — bumps the utterance id immediately.
    Correct,
    /// The task is over (好了 / 行了 / thanks).
    Finished,
}

fn clean(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

fn words(s: &str) -> Vec<String> {
    s.split_whitespace().map(clean).collect()
}

/// Whole utterance is a plain yes.
pub fn is_confirm(utterance: &str) -> bool {
    let c = clean(utterance);
    let c = c.trim_start_matches(['嗯', '对', '我', '是', '的']);
    if c.starts_with("确认") {
        let rest = &c["确认".len()..];
        if matches!(
            rest,
            "" | "确认" | "吧" | "了" | "好了" | "可以" | "没问题" | "发送" | "发吧" | "发" | "删除" | "删吧" | "提交" | "执行" | "操作"
        ) {
            return true;
        }
    }
    matches!(c, "可以" | "好" | "好的" | "行" | "同意" | "对" | "没问题")
        || matches!(
            words(utterance).first().map(|s| s.as_str()),
            Some("yes") | Some("ok") | Some("okay") | Some("confirm") | Some("sure") | Some("yep")
        ) && words(utterance).len() <= 3
}

/// Whole utterance is a refusal / cancel (not a correction).
pub fn is_refuse(utterance: &str) -> bool {
    let c = clean(utterance);
    ["不确认", "不要", "不用", "取消", "不行", "先不", "不发", "不删", "别发", "别删", "不准", "拒绝"].iter().any(|p| c == *p || c == format!("{}吧", p) || c == format!("{}了", p))
        || words(utterance)
            .iter()
            .any(|w| ["no", "nope", "dont", "cancel", "deny", "refuse"].contains(&w.as_str()))
            && words(utterance).len() <= 3
}

/// Whole utterance only says stop.
pub fn is_stop(utterance: &str) -> bool {
    let c = clean(utterance);
    let c = c.trim_end_matches(['吧', '啊', '了', '呀']);
    matches!(
        c,
        "停" | "停停" | "停下" | "停下来" | "停止" | "停一下" | "别动" | "取消" | "快停" | "住手" | "先停" | "先停一下"
    ) || matches!(
        c,
        "stop" | "stopit" | "stopthat" | "stopnow" | "pleasestop" | "stopplease" | "stopstop" | "waitstop" | "halt"
    )
}

/// Correction cue anywhere in a short utterance: 不对 / 不是 / 错了 / 算了 / 别动…
pub fn is_correction(utterance: &str) -> bool {
    const CUES: [&str; 10] = ["不对", "算了", "错了", "别动", "别点", "先别", "等等", "等一下", "取消", "住手"];
    if CUES.iter().any(|c| utterance.contains(c)) {
        return true;
    }
    let w = words(utterance);
    w.iter().any(|x| ["wrong", "cancel", "stop", "wait"].contains(&x.as_str()))
}

pub fn is_finished(utterance: &str) -> bool {
    let c = clean(utterance);
    matches!(
        c.as_str(),
        "好了" | "可以了" | "行了" | "就这样" | "就这样吧" | "没事了" | "谢谢" | "搞定" | "thatsall" | "thatsit" | "thanks" | "thankyou" | "done"
    )
}

/// Classify a spoken utterance into the instant command it is.
pub fn classify(utterance: &str) -> VoiceCommand {
    if utterance.trim().is_empty() {
        return VoiceCommand::None;
    }
    let short = clean(utterance).chars().count() <= 12;
    if short && is_correction(utterance) && !is_stop(utterance) && !is_refuse(utterance) && !is_confirm(utterance) {
        return VoiceCommand::Correct;
    }
    if is_stop(utterance) {
        return VoiceCommand::Stop;
    }
    if is_refuse(utterance) {
        return VoiceCommand::Refuse;
    }
    if is_confirm(utterance) {
        return VoiceCommand::Confirm;
    }
    if is_finished(utterance) {
        return VoiceCommand::Finished;
    }
    VoiceCommand::None
}

/// Whether an utterance in continuous-listening mode seems addressed to the assistant:
/// must contain a wake word, or be very short and clearly an answer to a pending confirm.
pub const WAKE_WORDS: [&str; 4] = ["小眼", "handeye", "海之眼", "助手"];

pub fn addressed(utterance: &str, pending_confirm: bool) -> bool {
    let lower = utterance.to_lowercase();
    if WAKE_WORDS.iter().any(|w| lower.contains(w)) {
        return true;
    }
    // Without a wake word only a bare confirm/refuse/stop during a pending confirmation counts.
    pending_confirm
        && matches!(
            classify(utterance),
            VoiceCommand::Confirm | VoiceCommand::Refuse | VoiceCommand::Stop
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_phrases_chinese_10_of_10() {
        let cases = ["停", "停下", "停止", "停下来", "停一下", "别动", "住手", "先停", "快停", "停停吧"];
        for c in cases {
            assert_eq!(classify(c), VoiceCommand::Stop, "zh stop case: {}", c);
        }
    }

    #[test]
    fn stop_phrases_english_10_of_10() {
        let cases = [
            "stop", "Stop it", "stop that", "stop now", "please stop", "stop please", "stop stop", "wait stop", "halt", "Stop it!",
        ];
        for c in cases {
            assert_eq!(classify(c), VoiceCommand::Stop, "en stop case: {}", c);
        }
    }

    #[test]
    fn confirm_phrases_chinese_10_of_10() {
        let cases = ["确认", "确认发送", "确认删除", "确认吧", "确认了", "好的", "可以", "同意", "嗯确认", "没问题"];
        for c in cases {
            assert_eq!(classify(c), VoiceCommand::Confirm, "zh confirm case: {}", c);
        }
    }

    #[test]
    fn confirm_phrases_english_10_of_10() {
        let cases = ["yes", "Yes", "ok", "OK", "okay", "confirm", "sure", "yep", "yes go", "ok do it"];
        for c in cases {
            assert_eq!(classify(c), VoiceCommand::Confirm, "en confirm case: {}", c);
        }
    }

    #[test]
    fn refuse_and_correct() {
        assert_eq!(classify("不要"), VoiceCommand::Refuse);
        assert_eq!(classify("取消"), VoiceCommand::Stop); // stop subsumes cancel
        assert_eq!(classify("no"), VoiceCommand::Refuse);
        assert_eq!(classify("不对"), VoiceCommand::Correct);
        assert_eq!(classify("算了，别弄了"), VoiceCommand::Correct);
        assert_eq!(classify("打开设置"), VoiceCommand::None);
        assert_eq!(classify("stop the music please now"), VoiceCommand::None); // longer, not a bare command
    }

    #[test]
    fn finished_phrases() {
        for c in ["好了", "谢谢", "搞定", "thanks", "that's it"] {
            assert_eq!(classify(c), VoiceCommand::Finished, "{}", c);
        }
    }

    #[test]
    fn bystander_utterances_are_not_addressed() {
        let bystanders = [
            "今天天气不错",
            "帮我把门关上",
            "这个多少钱",
            "坐地铁去吧",
            "晚上吃什么",
            "把灯开一下",
            "你吃饭了吗",
            "这个文件放哪",
            "明天开会",
            "声音大一点",
        ];
        for b in bystanders {
            assert!(!addressed(b, false), "bystander wrongly addressed: {}", b);
        }
        assert!(addressed("小眼，打开设置", false));
        assert!(addressed("Hey HandEye stop", false));
        assert!(addressed("确认", true));
        assert!(!addressed("确认", false));
    }
}
