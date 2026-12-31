//! transcriber.rs — speech-to-text for push-to-talk / continuous listening (T-012).
//!
//! An OpenAI-compatible `/audio/transcriptions` endpoint (Whisper-style, multipart upload)
//! that may live on a different provider than the action model. The key is read from the
//! environment at call time, never stored or logged. Network failures retry with exponential
//! backoff (bounded attempts, no busy loop, no log flood) and end with a plain message.
//!
//! Also home of the tiny WAV writer (16-bit mono PCM) and the multipart body builder.

#![allow(dead_code)]

use crate::logging::{Channel, Logger};
use std::time::Duration;

pub const DEFAULT_STT_BASE: &str = "https://api.openai.com/v1";
pub const DEFAULT_STT_MODEL: &str = "whisper-1";
pub const DEFAULT_STT_KEY_ENV: &str = "HANDEYE_STT_API_KEY";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SttConfig {
    pub base: String,
    pub model: String,
    pub api_key_env: String,
    pub timeout_secs: u64,
}

impl Default for SttConfig {
    fn default() -> Self {
        Self {
            base: DEFAULT_STT_BASE.to_string(),
            model: DEFAULT_STT_MODEL.to_string(),
            api_key_env: DEFAULT_STT_KEY_ENV.to_string(),
            timeout_secs: 30,
        }
    }
}

impl SttConfig {
    pub fn endpoint(&self) -> String {
        format!("{}/audio/transcriptions", self.base.trim_end_matches('/'))
    }

    /// Runtime-only key lookup.
    pub fn api_key(&self) -> Option<String> {
        std::env::var(&self.api_key_env)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }
}

/// 16-bit mono PCM → minimal RIFF/WAVE container.
pub fn encode_wav(rate: u32, samples: &[i16]) -> Vec<u8> {
    let data_len = (samples.len() * 2) as u32;
    let mut out = Vec::with_capacity(44 + data_len as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * 2).to_le_bytes()); // byte rate
    out.extend_from_slice(&2u16.to_le_bytes()); // block align
    out.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

/// multipart/form-data body for the transcription endpoint.
pub fn multipart_body(boundary: &str, model: &str, wav: &[u8]) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(format!("--{}\r\n", boundary).as_bytes());
    b.extend_from_slice(b"Content-Disposition: form-data; name=\"model\"\r\n\r\n");
    b.extend_from_slice(model.as_bytes());
    b.extend_from_slice(b"\r\n");
    b.extend_from_slice(format!("--{}\r\n", boundary).as_bytes());
    b.extend_from_slice(b"Content-Disposition: form-data; name=\"file\"; filename=\"speech.wav\"\r\n");
    b.extend_from_slice(b"Content-Type: audio/wav\r\n\r\n");
    b.extend_from_slice(wav);
    b.extend_from_slice(b"\r\n");
    b.extend_from_slice(format!("--{}--\r\n", boundary).as_bytes());
    b
}

/// Pull `text` out of the JSON answer `{"text":"..."}`.
pub fn parse_transcript(resp: &str) -> Result<String, String> {
    let j = crate::wire::Json::parse(resp.trim()).map_err(|_| "听写服务返回的不是 JSON".to_string())?;
    if let Some(err) = j.get("error") {
        let msg = err
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("听写服务报错")
            .to_string();
        return Err(msg);
    }
    let text = j
        .get("text")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "听写服务返回缺少 text".to_string())?;
    Ok(text.trim().to_string())
}

/// Exponential backoff schedule: attempt 1 immediate, then `base_ms * factor^(n-1)`, capped.
#[derive(Clone, Debug)]
pub struct RetryPolicy {
    pub max_attempts: u32,
    pub base_ms: u64,
    pub factor: u32,
    pub cap_ms: u64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            base_ms: 500,
            factor: 2,
            cap_ms: 8_000,
        }
    }
}

impl RetryPolicy {
    /// Delay before attempt number `attempt` (2-based: called after attempt 1 failed).
    pub fn delay_before(&self, next_attempt: u32) -> u64 {
        if next_attempt <= 1 {
            return 0;
        }
        let mut d = self.base_ms;
        for _ in 2..next_attempt {
            d = d.saturating_mul(self.factor as u64);
        }
        d.min(self.cap_ms)
    }

    pub fn delays(&self) -> Vec<u64> {
        (2..=self.max_attempts).map(|a| self.delay_before(a)).collect()
    }
}

/// One HTTP POST of the multipart body.
pub trait SttTransport {
    fn post(&mut self, url: &str, key: &str, boundary: &str, body: &[u8]) -> Result<String, String>;
}

/// Scripted transport for offline tests and dry-run demos.
pub struct MockSttTransport {
    /// Answers in order; Err entries are failures (e.g. "timeout").
    pub script: Vec<Result<String, String>>,
    pub calls: usize,
}

impl MockSttTransport {
    pub fn new(script: Vec<Result<String, String>>) -> Self {
        Self { script, calls: 0 }
    }
}

impl SttTransport for MockSttTransport {
    fn post(&mut self, _url: &str, _key: &str, _boundary: &str, _body: &[u8]) -> Result<String, String> {
        let idx = self.calls.min(self.script.len().saturating_sub(1));
        self.calls += 1;
        self.script
            .get(idx)
            .cloned()
            .unwrap_or_else(|| Err("timeout".to_string()))
    }
}

/// Real transport: bundled curl.exe lets the model write the multipart body straight from a
/// file; key is passed via curl config on stdin (never argv, never disk plaintext header).
pub struct CurlSttTransport {
    pub timeout_secs: u64,
}

impl SttTransport for CurlSttTransport {
    fn post(&mut self, url: &str, key: &str, boundary: &str, body: &[u8]) -> Result<String, String> {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let dir = std::env::temp_dir().join(format!("handeye_stt_{}", std::process::id()));
        std::fs::create_dir_all(&dir).map_err(|e| format!("tempdir {e}"))?;
        let body_path = dir.join("body.bin");
        std::fs::write(&body_path, body).map_err(|e| format!("write body {e}"))?;
        let cfg = format!(
            "url = {:?}\nrequest = \"POST\"\nheader = \"Content-Type: multipart/form-data; boundary={}\"\nheader = {:?}\ndata-binary = \"@{}\"\nmax-time = {}\n",
            url,
            boundary,
            format!("Authorization: Bearer {}", key),
            body_path.display().to_string().replace('\\', "\\\\"),
            self.timeout_secs
        );
        let mut child = Command::new("curl")
            .args(["-sS", "-K", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("spawn curl {e}"))?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(cfg.as_bytes());
        }
        let out = child.wait_with_output().map_err(|e| format!("wait {e}"))?;
        let _ = std::fs::remove_dir_all(&dir);
        if !out.status.success() {
            return Err(format!("curl exit {:?}", out.status.code()));
        }
        String::from_utf8(out.stdout).map_err(|_| "non-utf8 response".to_string())
    }
}

/// Transcription runner: config + transport + retry policy + logger.
pub struct Transcriber {
    pub cfg: SttConfig,
    pub transport: Box<dyn SttTransport>,
    pub policy: RetryPolicy,
    pub log: Option<Logger>,
    /// Test hook: skip real sleeps (still follows the schedule).
    pub sleep_enabled: bool,
}

impl Transcriber {
    pub fn new(cfg: SttConfig, transport: Box<dyn SttTransport>, log: Option<Logger>) -> Self {
        Self {
            cfg,
            transport,
            policy: RetryPolicy::default(),
            log,
            sleep_enabled: true,
        }
    }

    pub fn no_sleep(mut self) -> Self {
        self.sleep_enabled = false;
        self
    }

    fn log_line(&self, ch: Channel, msg: &str) {
        if let Some(l) = &self.log {
            let _ = l.log(ch, msg);
        }
    }

    /// 听写出来的原文：默认只给字数，开 log.text 才给全文。
    fn private(&self, s: &str) -> String {
        match &self.log {
            Some(l) => l.private(s),
            None => format!("{{\"chars\":{}}}", s.chars().count()),
        }
    }

    /// Transcribe one WAV clip. On success returns the text; on failure returns a plain
    /// Chinese message that is safe to show to the user and to log.
    pub fn transcribe(&mut self, wav: &[u8]) -> Result<String, String> {
        let key = match self.cfg.api_key() {
            Some(k) => k,
            None => {
                return Err(format!(
                    "未配置听写 Key（环境变量 {}）",
                    self.cfg.api_key_env
                ))
            }
        };
        let boundary = format!("----handeye{}", std::process::id());
        let body = multipart_body(&boundary, &self.cfg.model, wav);
        let url = self.cfg.endpoint();
        let mut last_err = String::new();
        for attempt in 1..=self.policy.max_attempts {
            if attempt > 1 {
                let delay = self.policy.delay_before(attempt);
                self.log_line(
                    Channel::System,
                    &format!("stt retry attempt={} delay_ms={}", attempt, delay),
                );
                if self.sleep_enabled {
                    std::thread::sleep(Duration::from_millis(delay));
                }
            }
            match self.transport.post(&url, &key, &boundary, &body) {
                Ok(resp) => match parse_transcript(&resp) {
                    Ok(text) => {
                        self.log_line(
                            Channel::Ai,
                            &format!(
                                "stt ok attempt={} chars={} text={}",
                                attempt,
                                text.chars().count(),
                                self.private(&text)
                            ),
                        );
                        return Ok(text);
                    }
                    Err(e) => {
                        last_err = e;
                    }
                },
                Err(e) => {
                    self.log_line(
                        Channel::System,
                        &format!("stt error attempt={} detail={}", attempt, e),
                    );
                    last_err = e;
                }
            }
        }
        Err(format!(
            "听写失败（已重试 {} 次）：{}",
            self.policy.max_attempts, last_err
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_logger(name: &str) -> (Logger, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("handeye_stt_{}_{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        (Logger::init(&dir).unwrap(), dir)
    }

    #[test]
    fn wav_header_is_valid() {
        let wav = encode_wav(16_000, &[1, -2, 3]);
        assert_eq!(&wav[..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(u32::from_le_bytes([wav[24], wav[25], wav[26], wav[27]]), 16_000);
        assert_eq!(&wav[36..40], b"data");
        let len = u32::from_le_bytes([wav[40], wav[41], wav[42], wav[43]]);
        assert_eq!(len, 6);
        assert_eq!(wav.len(), 44 + 6);
    }

    #[test]
    fn multipart_contains_model_and_file() {
        let wav = encode_wav(8000, &[0]);
        let body = multipart_body("BOUND", "whisper-1", &wav);
        let text = String::from_utf8_lossy(&body[..120]).to_string();
        assert!(text.contains("name=\"model\""));
        let all = String::from_utf8_lossy(&body);
        assert!(all.contains("whisper-1"));
        assert!(all.contains("filename=\"speech.wav\""));
        assert!(all.contains("--BOUND--"));
    }

    #[test]
    fn parse_transcript_reads_text_and_errors() {
        assert_eq!(parse_transcript(r#"{"text":" 打开设置 "}"#).unwrap(), "打开设置");
        assert!(parse_transcript(r#"{"error":{"message":"bad key"}}"#).is_err());
        assert!(parse_transcript("not json").is_err());
    }

    #[test]
    fn retry_schedule_is_exponential_and_capped() {
        let p = RetryPolicy::default();
        assert_eq!(p.delays(), vec![500, 1000]);
        let mut q = RetryPolicy::default();
        q.max_attempts = 5;
        assert_eq!(q.delays(), vec![500, 1000, 2000, 4000]);
        q.max_attempts = 8;
        assert_eq!(q.delays(), vec![500, 1000, 2000, 4000, 8000, 8000, 8000]);
        assert_eq!(p.delay_before(1), 0);
    }

    #[test]
    fn network_timeout_three_injections_gives_plain_message_and_logs() {
        for round in 0..3 {
            let (log, dir) = tmp_logger(&format!("timeout{}", round));
            let mut t = Transcriber::new(
                SttConfig::default(),
                Box::new(MockSttTransport::new(vec![Err("timeout".into()), Err("timeout".into()), Err("timeout".into())])),
                Some(log),
            )
            .no_sleep();
            std::env::set_var("HANDEYE_STT_API_KEY", "test-key-value");
            let r = t.transcribe(&encode_wav(16000, &[0; 100]));
            let err = r.unwrap_err();
            assert!(err.contains("听写失败"), "{}", err);
            assert!(err.contains("重试 3 次"), "{}", err);
            let sys = std::fs::read_to_string(dir.join("logs").join("system.log")).unwrap();
            assert!(sys.contains("stt retry attempt=2"));
            assert!(sys.contains("stt retry attempt=3"));
            assert!(!sys.contains("test-key-value"), "key leaked into log");
        }
    }

    #[test]
    fn success_after_retry_returns_text() {
        let (log, _dir) = tmp_logger("success");
        let mut t = Transcriber::new(
            SttConfig::default(),
            Box::new(MockSttTransport::new(vec![
                Err("timeout".into()),
                Ok("{\"text\":\"打开设置\"}".into()),
            ])),
            Some(log),
        )
        .no_sleep();
        std::env::set_var("HANDEYE_STT_API_KEY", "test-key-value");
        let text = t.transcribe(&encode_wav(16000, &[0; 10])).unwrap();
        assert_eq!(text, "打开设置");
    }

    #[test]
    fn missing_key_gives_clear_message_without_panic() {
        std::env::remove_var("HANDEYE_STT_API_KEY");
        let mut t = Transcriber::new(
            SttConfig::default(),
            Box::new(MockSttTransport::new(vec![Ok("{\"text\":\"x\"}".into())])),
            None,
        )
        .no_sleep();
        let e = t.transcribe(&[]).unwrap_err();
        assert!(e.contains("未配置听写 Key"), "{}", e);
        assert!(e.contains("HANDEYE_STT_API_KEY"));
    }
}
