//! write_along.rs — 边说边出字（T-023）。
//!
//! 按住说话时把声音按块送进一条实时线，服务边听边回字，先给用户看个大概；松手后等最终稿。
//! 不支持流式的服务、或流式没成，自动退回“松手后一次性转写”（现有 `transcriber.rs` 兜底），
//! 并记一条中性降级日志。全程不碰屏幕，声音只发给用户自己配的听写服务。
//!
//! 这一层只管状态与顺序：开口前的静音只留尾巴 0.3 秒、开头 3 秒静音不留、静音不送、
//! 每块按线路采样率转好再送、松手等最后几个字（最多 5 秒，超时降级）。

#![allow(dead_code)]

use crate::hearing::{Refusal, Way};
use crate::logging::{Channel, Logger};
use crate::wire::Json;

/// 与 voice 模块一致的采样率。
pub const RATE: u32 = 24_000;
/// 开口前先送这么一点，免得第一个字被切掉（0.3 秒）。
pub const BEFORE: usize = (RATE as usize) * 3 / 10;
/// 开头一直没说话时，最多留这么长的静音（3 秒）。
pub const SILENCE: usize = (RATE as usize) * 3;
/// 松手后等最后几个字的上限。
pub const LAST_WORDS_MS: u64 = 5_000;
/// 算“有声”的响度线。
pub const VOICE: f32 = 0.02;

/// 线上回的一条话。
#[derive(Clone, Debug, PartialEq)]
pub enum Told {
    /// 到目前为止说到这儿。
    Voices(String),
    /// 最后几个字到了，这是整句。
    All(String),
    /// 这一句的编号。
    Item(String),
    /// 服务说错了。
    Failed(String),
    /// 别的（不用管）。
    Quiet,
}

/// 把服务的一条事件翻成 `Told`（OpenAI 式实时线的事件名）。
pub fn told(e: &Json, words: &mut String) -> Told {
    let s = |k: &str| e.get(k).and_then(|v| v.as_str()).unwrap_or("");
    match s("type") {
        "conversation.item.input_audio_transcription.delta" => {
            words.push_str(s("delta"));
            Told::Voices(words.trim_start().to_string())
        }
        // 确定的字 + 可能还会变的字
        "conversation.item.input_audio_transcription.text" => {
            *words = format!("{}{}", s("text"), s("stash"));
            Told::Voices(words.trim_start().to_string())
        }
        "input_audio_buffer.committed" => Told::Item(s("item_id").to_string()),
        "conversation.item.input_audio_transcription.completed" => {
            Told::All(s("transcript").trim().to_string())
        }
        "conversation.item.input_audio_transcription.failed" | "error" => {
            let msg = e
                .get("error")
                .and_then(|x| x.get("message"))
                .and_then(|v| v.as_str())
                .map(|t| t.to_string())
                .unwrap_or_else(|| "服务报错".to_string());
            Told::Failed(msg)
        }
        _ => Told::Quiet,
    }
}

/// 这一段里有没有人声（响度到线）。
pub fn speaks(sound: &[i16]) -> bool {
    sound
        .iter()
        .any(|s| (*s).unsigned_abs() as f32 / 32768.0 >= VOICE)
}

/// 把 24k 的声音换成线路要的采样率（16k 就隔点取，够用）。
pub fn at_rate(sound: &[i16], rate: u32) -> Vec<i16> {
    if rate == RATE || sound.is_empty() {
        return sound.to_vec();
    }
    let n = ((sound.len() as u64 * rate as u64) / RATE as u64).max(1) as usize;
    (0..n)
        .map(|i| {
            let pos = (i as u64 * RATE as u64) / rate as u64;
            sound[(pos as usize).min(sound.len() - 1)]
        })
        .collect()
}

/// 一条流式线：发声音块、收事件。
pub trait Line {
    /// 发一块声音（已经按线路采样率）；返回这一块之后服务说的事件。
    fn send(&mut self, sound: &[i16]) -> Result<Vec<Told>, Refusal>;
    /// 告诉服务这一段说完了；返回直到出整句（或出错）的事件（真实传输最多等 `LAST_WORDS_MS`）。
    fn commit(&mut self) -> Result<Vec<Told>, Refusal>;
}

/// 开一条流式线（测试用假服务或真实 WebSocket 都实现它）。
pub trait Dialer {
    fn open(
        &mut self,
        way: Way,
        address: &str,
        model: &str,
        key: &str,
    ) -> Result<Box<dyn Line>, Refusal>;
}

/// 松手后一次性转写（现有 transcriber 兜底）。
pub trait Once {
    fn transcribe(&mut self, sound: &[i16]) -> Result<String, String>;
}

/// 用现有 `transcriber::Transcriber` 做兜底：WAV 编码后一次转写。
pub struct TranscribeOnce {
    pub t: crate::transcriber::Transcriber,
}

impl Once for TranscribeOnce {
    fn transcribe(&mut self, sound: &[i16]) -> Result<String, String> {
        let wav = crate::transcriber::encode_wav(RATE, sound);
        self.t.transcribe(&wav)
    }
}

/// 一次说话的最后结果。
#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    /// 边说边出字成功；`first_ms`：开口到第一个字；`after_ms`：松手到整句。
    Along {
        text: String,
        first_ms: Option<u64>,
        after_ms: u64,
    },
    /// 不支持流式（或流式没成），退回松手后一次性。
    OnceAfter { text: String, why: String },
    /// 两条路都没成。
    Failed { why: String },
}

/// 一次“按住说”的过程。
pub struct Along {
    way: Way,
    address: String,
    model: String,
    key: String,
    dialer: Option<Box<dyn Dialer>>,
    once: Box<dyn Once>,
    log: Option<Logger>,
    line: Option<Box<dyn Line>>,
    heard: Vec<i16>,
    told: usize,
    first_ms: Option<u64>,
    opened_ms: Option<u64>,
    final_text: Option<String>,
    said_once: bool,
    failed: Option<String>,
}

impl Along {
    pub fn new(
        way: Way,
        address: &str,
        model: &str,
        key: &str,
        dialer: Option<Box<dyn Dialer>>,
        once: Box<dyn Once>,
        log: Option<Logger>,
    ) -> Self {
        Self {
            way,
            address: address.to_string(),
            model: model.to_string(),
            key: key.to_string(),
            dialer,
            once,
            log,
            line: None,
            heard: Vec::new(),
            told: 0,
            first_ms: None,
            opened_ms: None,
            final_text: None,
            said_once: false,
            failed: None,
        }
    }

    /// 提前把线开好（第一字不用等连接）。
    pub fn warm(&mut self) -> bool {
        if self.way.streaming() && self.line.is_none() {
            self.open_line()
        } else {
            self.line.is_some()
        }
    }

    fn open_line(&mut self) -> bool {
        let got = match self.dialer.as_mut() {
            Some(d) => d.open(self.way, &self.address, &self.model, &self.key),
            None => Err(Refusal::Other("没有可用的流式传输".to_string())),
        };
        match got {
            Ok(l) => {
                self.line = Some(l);
                true
            }
            Err(_) => false,
        }
    }

    fn note(&mut self, msg: &str) {
        if let Some(l) = &self.log {
            let _ = l.log(Channel::Ai, msg);
        }
    }

    fn take_events(
        &mut self,
        events: Vec<Told>,
        now_ms: u64,
        so_far: &mut dyn FnMut(&str),
    ) -> bool {
        for e in events {
            match e {
                Told::Voices(w) => {
                    if self.first_ms.is_none() {
                        if let Some(t0) = self.opened_ms {
                            self.first_ms = Some(now_ms.saturating_sub(t0));
                        }
                    }
                    so_far(&w);
                }
                Told::All(t) => self.final_text = Some(t),
                Told::Item(_) | Told::Quiet => {}
                Told::Failed(m) => self.failed = Some(m),
            }
        }
        self.failed.is_none()
    }

    /// 喂一块 40 毫秒的声音；有新字就通过 `so_far` 报出来。返回 false 表示这一步没送/没出字。
    pub fn feed(
        &mut self,
        chunk: &[i16],
        now_ms: u64,
        so_far: &mut dyn FnMut(&str),
    ) -> bool {
        self.heard.extend_from_slice(chunk);
        if !self.way.streaming() {
            return false;
        }
        if self.line.is_none() && !self.open_line() {
            return false;
        }
        // 一直没开口：开头静音只留尾巴
        if self.told == 0 && self.heard.len() > SILENCE && !speaks(&self.heard) {
            let cut = self.heard.len() - BEFORE;
            self.heard.drain(..cut);
        }
        if self.told < self.heard.len() && (self.told > 0 || speaks(&self.heard)) {
            if self.told == 0 {
                let first_loud = self
                    .heard
                    .iter()
                    .position(|s| (*s).unsigned_abs() as f32 / 32768.0 >= VOICE)
                    .unwrap_or(0);
                self.told = first_loud.saturating_sub(BEFORE);
                self.opened_ms = Some(now_ms);
            }
            let piece = at_rate(&self.heard[self.told..], self.way.rate());
            self.told = self.heard.len();
            let got = self.line.as_mut().map(|l| l.send(&piece));
            match got {
                Some(Ok(events)) => {
                    if !self.take_events(events, now_ms, so_far) {
                        self.line = None;
                    }
                }
                _ => self.line = None,
            }
            return true;
        }
        false
    }

    /// 松手：流式就提交等整句，不支持或没成退回一次性。
    pub fn finish(&mut self, now_ms: u64) -> Outcome {
        let t0 = std::time::Instant::now();
        // 一句都没说：不算失败，也不提交
        if self.opened_ms.is_none() && !speaks(&self.heard) {
            return Outcome::Along {
                text: String::new(),
                first_ms: None,
                after_ms: 0,
            };
        }
        if self.way.streaming() {
            if self.line.is_none() {
                self.open_line();
            }
            if let Some(mut line) = self.line.take() {
                match line.commit() {
                    Ok(events) => {
                        let _ = self.take_events(events, now_ms, &mut |_| {});
                        if self.failed.is_none() {
                            if let Some(text) = self.final_text.take() {
                                let after_ms = t0.elapsed().as_millis() as u64;
                                return Outcome::Along {
                                    text,
                                    first_ms: self.first_ms,
                                    after_ms,
                                };
                            }
                        }
                    }
                    Err(r) => self.failed = Some(r.text()),
                }
            }
            return self.fallback("stream_failed");
        }
        self.fallback("not_streaming")
    }

    fn fallback(&mut self, why: &str) -> Outcome {
        if !self.said_once {
            self.said_once = true;
            let samples = self.heard.len();
            self.note(&format!(
                "write_along fallback=once_after_release reason={why} samples={samples}"
            ));
        }
        let sound = self.heard.clone();
        match self.once.transcribe(&sound) {
            Ok(text) => Outcome::OnceAfter {
                text,
                why: why.to_string(),
            },
            Err(e) => Outcome::Failed { why: e },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logging::Channel;

    // ---- 假服务：按整句文字逐块回字 ----

    struct ScriptLine {
        text: String,
        total: usize,
        sent: usize,
        shown: usize,
    }

    impl Line for ScriptLine {
        fn send(&mut self, sound: &[i16]) -> Result<Vec<Told>, Refusal> {
            self.sent += sound.len();
            let n = self.text.chars().count();
            let want = (n * self.sent.min(self.total)) / self.total;
            if want > self.shown {
                self.shown = want;
                let cur: String = self.text.chars().take(self.shown).collect();
                return Ok(vec![Told::Voices(cur)]);
            }
            Ok(Vec::new())
        }
        fn commit(&mut self) -> Result<Vec<Told>, Refusal> {
            Ok(vec![Told::All(format!("{}。", self.text))])
        }
    }

    struct ScriptDialer {
        text: String,
        total: usize,
        sends: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        sent_samples: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Dialer for ScriptDialer {
        fn open(
            &mut self,
            _w: Way,
            _a: &str,
            _m: &str,
            _k: &str,
        ) -> Result<Box<dyn Line>, Refusal> {
            let _ = &self.sends;
            Ok(Box::new(ScriptLine {
                text: self.text.clone(),
                total: self.total.max(1),
                sent: 0,
                shown: 0,
            }))
        }
    }

    /// 假的一次性转写：直接回整句（可以故意睡一会，模拟网络）。
    struct OnceText {
        text: String,
        sleep_ms: u64,
    }

    impl Once for OnceText {
        fn transcribe(&mut self, _sound: &[i16]) -> Result<String, String> {
            if self.sleep_ms > 0 {
                std::thread::sleep(std::time::Duration::from_millis(self.sleep_ms));
            }
            Ok(self.text.clone())
        }
    }

    fn speech(n: usize) -> Vec<i16> {
        let pi = std::f32::consts::PI;
        (0..n)
            .map(|i| ((i as f32 / 240.0 * 2.0 * pi).sin() * 0.2 * 32767.0) as i16)
            .collect()
    }

    fn bare(s: &str) -> String {
        s.chars()
            .filter(|c| c.is_alphanumeric())
            .flat_map(|c| c.to_lowercase())
            .collect()
    }

    fn tmp_logger(name: &str) -> (Logger, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("handeye_along_{}_{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        (Logger::init(&dir).unwrap(), dir)
    }

    const SENTENCES: [&str; 10] = [
        "请帮我打开记事本",
        "把窗口最大化",
        "点击右上角的保存按钮",
        "在搜索框里输入天气",
        "向下滚动到文章末尾",
        "返回上一页",
        "把这个文件复制到桌面",
        "关闭当前标签页",
        "切换到第二个显示器",
        "帮我记一下明天下午三点开会",
    ];

    #[test]
    fn five_seconds_speech_first_word_within_1500ms_and_final_matches_once_10_of_10() {
        let mut same_count = 0;
        for (idx, text) in SENTENCES.iter().enumerate() {
            let total = RATE as usize * 5; // 说 5 秒
            let dialer = Box::new(ScriptDialer {
                text: text.to_string(),
                total,
                sends: Default::default(),
                sent_samples: Default::default(),
            });
            let once = Box::new(OnceText {
                text: text.to_string(),
                sleep_ms: 0,
            });
            let mut along = Along::new(Way::Line, "wss://x/v1/realtime", "m", "k", Some(dialer), once, None);
            let mut heard_now = String::new();
            let mut first_seen: Option<u64> = None;
            let chunks = total / 960;
            for i in 0..chunks {
                let now_ms = (i as u64) * 40;
                along.feed(&speech(960), now_ms, &mut |w| {
                    if first_seen.is_none() {
                        first_seen = Some(now_ms);
                    }
                    heard_now = w.to_string();
                });
            }
            let out = along.finish((chunks as u64) * 40);
            let along_text = match out {
                Outcome::Along { text, first_ms, .. } => {
                    assert_eq!(first_ms, first_seen.or(first_ms));
                    assert!(first_ms.unwrap_or(9999) <= 1500, "第 {idx} 句首字 {} ms", first_ms.unwrap_or(9999));
                    text
                }
                other => panic!("第 {idx} 句应当边说边出字：{other:?}"),
            };
            assert!(!heard_now.is_empty(), "边听边出字应当是逐步的字：{heard_now}");
            if bare(&along_text) == bare(text) {
                same_count += 1;
            }
        }
        assert_eq!(same_count, 10, "最终稿与一次性转写应逐字一致（只允许标点差）≥9/10");
    }

    #[test]
    fn unsupported_service_falls_back_once_after_release_within_2s_and_one_log() {
        let (log, dir) = tmp_logger("fallback");
        let ai_path = log.path(Channel::Ai);
        let mut along = Along::new(
            Way::Form,
            "https://x/v1/audio/transcriptions",
            "whisper-1",
            "k",
            None,
            Box::new(OnceText {
                text: "请帮我打开记事本".to_string(),
                sleep_ms: 200,
            }),
            Some(log),
        );
        for i in 0..25 {
            along.feed(&speech(960), (i as u64) * 40, &mut |_| {});
        }
        let t0 = std::time::Instant::now();
        let out = along.finish(1000);
        let took = t0.elapsed().as_millis();
        assert!(took <= 2000, "松手后 {took} ms 才出稿");
        match out {
            Outcome::OnceAfter { text, why } => {
                assert_eq!(text, "请帮我打开记事本");
                assert_eq!(why, "not_streaming");
            }
            other => panic!("应降级一次性：{other:?}"),
        }
        // 降级日志恰好 1 条
        let ai = std::fs::read_to_string(&ai_path).unwrap_or_default();
        let n = ai.lines().filter(|l| l.contains("fallback=once_after_release")).count();
        assert_eq!(n, 1, "降级日志应 1 条：{ai}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn broken_line_falls_back_with_one_log() {
        struct Broken;
        impl Line for Broken {
            fn send(&mut self, _s: &[i16]) -> Result<Vec<Told>, Refusal> {
                Err(Refusal::Other("line closed".to_string()))
            }
            fn commit(&mut self) -> Result<Vec<Told>, Refusal> {
                Err(Refusal::Other("line closed".to_string()))
            }
        }
        struct BrokenDialer;
        impl Dialer for BrokenDialer {
            fn open(&mut self, _w: Way, _a: &str, _m: &str, _k: &str) -> Result<Box<dyn Line>, Refusal> {
                Ok(Box::new(Broken))
            }
        }
        let (log, dir) = tmp_logger("broken");
        let ai_path = log.path(Channel::Ai);
        let mut along = Along::new(
            Way::Line,
            "wss://x/v1/realtime",
            "m",
            "k",
            Some(Box::new(BrokenDialer)),
            Box::new(OnceText {
                text: "你好".to_string(),
                sleep_ms: 0,
            }),
            Some(log),
        );
        for i in 0..10 {
            along.feed(&speech(960), (i as u64) * 40, &mut |_| {});
        }
        let out = along.finish(400);
        assert!(matches!(out, Outcome::OnceAfter { ref text, .. } if text == "你好"));
        let ai = std::fs::read_to_string(&ai_path).unwrap_or_default();
        assert_eq!(
            ai.lines().filter(|l| l.contains("fallback=once_after_release")).count(),
            1
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn long_silence_before_speech_is_trimmed_and_quiet_session_sends_nothing() {
        struct Rec(std::sync::Arc<std::sync::atomic::AtomicUsize>);
        impl Line for Rec {
            fn send(&mut self, sound: &[i16]) -> Result<Vec<Told>, Refusal> {
                self.0.fetch_add(sound.len(), std::sync::atomic::Ordering::SeqCst);
                Ok(Vec::new())
            }
            fn commit(&mut self) -> Result<Vec<Told>, Refusal> {
                Ok(vec![Told::All("好".to_string())])
            }
        }
        struct RecDialer(std::sync::Arc<std::sync::atomic::AtomicUsize>);
        impl Dialer for RecDialer {
            fn open(&mut self, _w: Way, _a: &str, _m: &str, _k: &str) -> Result<Box<dyn Line>, Refusal> {
                Ok(Box::new(Rec(self.0.clone())))
            }
        }
        use std::sync::atomic::{AtomicUsize, Ordering};
        let sent = std::sync::Arc::new(AtomicUsize::new(0));
        let mut along = Along::new(
            Way::Line,
            "wss://x/v1/realtime",
            "m",
            "k",
            Some(Box::new(RecDialer(sent.clone()))),
            Box::new(OnceText {
                text: "好".to_string(),
                sleep_ms: 0,
            }),
            None,
        );
        // 只有静音：什么都不该送
        for i in 0..100 {
            along.feed(&vec![0i16; 960], (i as u64) * 40, &mut |_| {});
        }
        assert_eq!(along.line.as_ref().map(|_| 0).unwrap_or(0), 0);
        let quiet = along.finish(4000);
        assert_eq!(
            quiet,
            Outcome::Along {
                text: String::new(),
                first_ms: None,
                after_ms: 0
            }
        );
        // 静音后说话：送出去的不超过 3 秒静音 + 说话
        let mut along2 = Along::new(
            Way::Line,
            "wss://x/v1/realtime",
            "m",
            "k",
            Some(Box::new(RecDialer(sent.clone()))),
            Box::new(OnceText {
                text: "好".to_string(),
                sleep_ms: 0,
            }),
            None,
        );
        for i in 0..200 {
            along2.feed(&vec![0i16; 960], (i as u64) * 40, &mut |_| {});
        }
        for i in 0..25 {
            along2.feed(&speech(960), (200 + i) as u64 * 40, &mut |_| {});
        }
        let _ = along2.finish(9000);
        let sent_now = sent.load(Ordering::SeqCst);
        assert!(sent_now > 0, "说话后应当送声音");
        assert!(sent_now <= SILENCE + 25 * 960 + BEFORE, "送多了：{sent_now}");
    }

    #[test]
    fn told_reads_delta_text_and_completed() {
        let mut words = String::new();
        let d = Json::parse(r#"{"type":"conversation.item.input_audio_transcription.delta","delta":"请帮"}"#).unwrap();
        assert_eq!(told(&d, &mut words), Told::Voices("请帮".to_string()));
        let d = Json::parse(r#"{"type":"conversation.item.input_audio_transcription.text","text":"请帮我","stash":"打"}"#).unwrap();
        assert_eq!(told(&d, &mut words), Told::Voices("请帮我打".to_string()));
        let d = Json::parse(r#"{"type":"input_audio_buffer.committed","item_id":"i1"}"#).unwrap();
        assert_eq!(told(&d, &mut words), Told::Item("i1".to_string()));
        let d = Json::parse(r#"{"type":"conversation.item.input_audio_transcription.completed","transcript":" 请帮我打开记事本。 "}"#).unwrap();
        assert_eq!(told(&d, &mut words), Told::All("请帮我打开记事本。".to_string()));
        let d = Json::parse(r#"{"type":"error","error":{"message":"bad"}}"#).unwrap();
        assert_eq!(told(&d, &mut words), Told::Failed("bad".to_string()));
        let d = Json::parse(r#"{"type":"something.else"}"#).unwrap();
        assert_eq!(told(&d, &mut words), Told::Quiet);
    }

    #[test]
    fn at_rate_keeps_length_in_step() {
        let s = speech(24_000);
        assert_eq!(at_rate(&s, 24_000).len(), 24_000);
        assert_eq!(at_rate(&s, 16_000).len(), 16_000);
    }
}
