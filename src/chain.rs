//! chain.rs — T-042 阶段五D：模型与上下文链接线（协议 / 会话 / 台账 / 记忆 / 先想一步 / 代理）。
//!
//! 只做「从 Agent 到这条链」的接线与开关；三家协议的解析（proto.rs）、会话（conversation.rs）、
//! 台账（ledger.rs）、记忆（memory.rs）、先想一步（forethought.rs）与代理（proxy.rs）都是
//! 前面任务验过的模块，这里只把它们按一次任务的顺序串起来：
//!
//!   预算闸门（ledger.allow）→ 读偏好（memory.preferences → 提示词 {{memory}} 段）→
//!   先想一步（复杂指令 forethought::think_in_background → 挂到提示末尾）→
//!   选协议（proto::choose：service_api 或按地址猜）→ 请求体（Question::body）→
//!   流式解码（Feed → 动作步骤，对象没闭合前不出步）→ 400 去参重发（Manner::yielding）→
//!   记台账（每次任务 1 条）。

#![allow(dead_code)]

use crate::forethought;
use crate::ledger::{Call, Ledger};
use crate::prompts::{Case, Prompts};
use crate::proto::{self, Api, Ev, Manner, Question, Reader, Steps};
use crate::wire::ActionStep;

/// 一次请求要用到的全部（纯数据，离线可测）。
#[derive(Clone, Debug)]
pub struct Ask {
    pub api: Api,
    pub endpoint: String,
    pub model: String,
    pub question: Question,
    pub manner: Manner,
}

/// 按设置选协议：`[model] service_api` 写明就用写的；`auto` / 留空按地址猜。
pub fn api_for(service_api: &str, base: &str) -> Api {
    proto::choose(base, service_api)
}

/// 拼主提示词：偏好放进 `{{memory}}` 段（只在 memory 段出现）；先想一步的那句挂在最后。
pub fn system_for(prompts: &Prompts, prefs: &str, plan: Option<&str>) -> String {
    let mut c = Case {
        streaming: true,
        ..Case::default()
    };
    c.memory = prefs.trim().to_string();
    let base = prompts.main(&c);
    forethought::with_plan(plan, &base)
}

/// 准备一次提问：选协议、带偏好的提示词、先想一步、请求体。
#[allow(clippy::too_many_arguments)]
pub fn prepare(
    base: &str,
    model: &str,
    service_api: &str,
    prompts: &Prompts,
    prefs: &str,
    plan: Option<&str>,
    utterance: &str,
    summary: &str,
    image_b64: Option<&str>,
) -> Ask {
    let api = api_for(service_api, base);
    let system = system_for(prompts, prefs, plan);
    let mut q = Question::new(model, utterance, summary);
    q.system = system;
    if let Some(b64) = image_b64 {
        q = q.with_image(b64);
    }
    Ask {
        api,
        endpoint: proto::endpoint(base, api),
        model: model.to_string(),
        question: q,
        manner: Manner::new(api),
    }
}

impl Ask {
    /// 请求体（按这家协议写）。
    pub fn body(&self) -> String {
        self.question.body(self.api, &self.manner)
    }

    /// 服务报错（400 / 422）点名某个可选参数不行：去掉它，返回这次去掉了哪些；重发只由调用方做一次。
    pub fn retry_without(&mut self, error: &str) -> Option<Vec<&'static str>> {
        let next = self.manner.yielding(400, error)?;
        let dropped: Vec<&'static str> = self
            .manner
            .extras()
            .into_iter()
            .filter(|e| self.manner.with(*e) && !next.with(*e))
            .map(|e| e.key())
            .collect();
        self.manner = next;
        Some(dropped)
    }
}

/// 流式解码：三家协议的事件 → 动作步骤。对象没闭合前绝不出步（半截不误执行）。
pub struct Feed {
    r: Reader,
    st: Steps,
    /// 收到过思考片段（「在想」，静默超时放宽）。
    pub thinking: bool,
    pub done: bool,
}

impl Feed {
    pub fn new(api: Api) -> Self {
        Self {
            r: Reader::new(api),
            st: Steps::new(),
            thinking: false,
            done: false,
        }
    }

    /// 喂一段字节（可以切在任何位置），返回这一步能执行的动作。
    pub fn chunk(&mut self, bytes: &[u8]) -> Vec<ActionStep> {
        let mut out = Vec::new();
        for ev in self.r.feed(bytes) {
            if matches!(ev, Ev::Think(_)) {
                self.thinking = true;
            }
            if matches!(ev, Ev::Done) {
                self.done = true;
            }
            out.extend(self.st.on(&ev));
        }
        out
    }

    /// 流结束：把剩下的收干净（不会凭空补出半截对象）。
    pub fn finish(&mut self) -> Vec<ActionStep> {
        self.done = true;
        let mut out = Vec::new();
        for ev in self.r.finish() {
            out.extend(self.st.on(&ev));
        }
        out.extend(self.st.finish());
        out
    }

    pub fn error(&self) -> Option<String> {
        self.r.error.clone().or_else(|| self.st.error.clone())
    }

    pub fn text(&self) -> &str {
        &self.st.text_out
    }
}

/// 预算闸门：已花到预算就返回一句人话（拒绝发请求）。
pub fn budget_ok(ledger: &Ledger) -> Result<(), String> {
    ledger.allow()
}

/// 按字符数估 token（约 3 个字符 1 个 token；只用于台账记账，不参与计费逻辑）。
pub fn est_tokens(chars: usize) -> u64 {
    ((chars as u64) + 2) / 3
}

/// 一次任务记 1 条台账：按提示词与回答的字数估 token，超预算拒记并返回人话。
pub fn record_task(
    ledger: &Ledger,
    model: &str,
    purpose: &str,
    prompt_chars: usize,
    answer_chars: usize,
) -> Result<f64, String> {
    let call = Call {
        model: model.to_string(),
        purpose: purpose.to_string(),
        tokens_in: est_tokens(prompt_chars),
        tokens_out: est_tokens(answer_chars),
        price: crate::ledger::price_for(model, None),
    };
    ledger.charge(&call)
}

/// 会话 previous 链：第一句不带 previous，之后每句只带上一句 id + 新话（3/3 可测；
/// 断线 / 服务不认 previous 时由 conversation 自动降级成完整历史重发）。
pub fn convo_body(model: &str, prev: Option<&str>, text: &str, lane: &str) -> String {
    match prev {
        Some(p) => crate::conversation::body_next(model, p, text, lane),
        None => crate::conversation::body_first(model, text, lane),
    }
}

/// 超时判据：curl 超时退出码 28 / 超时字样（不含 400、鉴权等非超时错误）。
pub fn is_timeout(err: &str) -> bool {
    err.contains("curl exit 28")
        || err.contains("timed out")
        || err.contains("timeout")
        || err.contains("max-time")
}

/// 一次流式请求超时重试（最多 3 次）：只在「还没出过任何动作步骤」时重试，
/// 一旦已经向 Agent 交出步骤就绝不重发（避免同一动作做两遍）。
pub fn stream_with_retry(
    tries: usize,
    note: &mut dyn FnMut(&str),
    emitted: &mut dyn FnMut() -> usize,
    mut one: impl FnMut() -> Result<(), String>,
) -> Result<(), String> {
    let mut attempt = 0usize;
    loop {
        attempt += 1;
        match one() {
            Ok(()) => return Ok(()),
            Err(e) => {
                if attempt < tries && emitted() == 0 && is_timeout(&e) {
                    note(&format!("timeout attempt={} tries={} action=retry", attempt, tries));
                    continue;
                }
                return Err(e);
            }
        }
    }
}

/// 复杂指令先想一句（后台线程；返回 None = 短的，不用想）。
pub fn plan_in_background(
    utterance: &str,
    f: impl FnOnce() -> String + Send + 'static,
) -> Option<forethought::Ahead> {
    forethought::think_in_background(utterance, f)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::Ledger;
    use crate::memory::Memory;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("handeye_chain_{}_{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn builtin() -> Prompts {
        let d = tmp("prompts");
        crate::prompts::load(&d).prompts
    }

    // ---- 1. 三家协议：按设置选协议 3/3；流式半截不误执行 3/3 ----

    #[test]
    fn three_protocols_chosen_from_settings_and_half_streams_never_execute_3_of_3() {
        // 选协议：service_api 写明照写；auto 按地址猜
        assert_eq!(api_for("responses", "https://x.example/v1"), Api::Responses);
        assert_eq!(api_for("chat", "https://api.openai.com/v1"), Api::Chat);
        assert_eq!(api_for("messages", "https://x.example/v1"), Api::Messages);
        assert_eq!(api_for("auto", "https://api.anthropic.com/v1"), Api::Messages);
        assert_eq!(api_for("auto", "https://dashscope.aliyuncs.com/compatible-mode/v1"), Api::Chat);
        assert_eq!(api_for("", "https://api.openai.com/v1"), Api::Responses);
        // 请求体三家各写各的、地址各是各的路
        for (api, base) in [
            (Api::Responses, "https://api.openai.com/v1"),
            (Api::Chat, "https://dashscope.aliyuncs.com/compatible-mode/v1"),
            (Api::Messages, "https://api.anthropic.com/v1"),
        ] {
            let ask = prepare(base, "m", api.key(), &builtin(), "", None, "打开记事本", "窗口=记事本", None);
            assert_eq!(ask.api, api);
            assert!(ask.endpoint.ends_with(api.path()), "{}", ask.endpoint);
            assert!(ask.body().contains("\"stream\":true"));
        }

        // 流式半截不误执行：三家各把一句"双击"流从中间切开喂，闭合前 0 步、闭合当帧 1 步
        let step = r#"{"kind":"double_click","x":120,"y":80}"#;
        let cases: [(Api, String, String); 3] = [
            (
                Api::Chat,
                format!(
                    "data: {{\"choices\":[{{\"delta\":{{\"content\":{}}}}}]}}\n\n",
                    crate::wire::Json::Str(step.to_string()).render()
                ),
                "data: [DONE]\n\n".to_string(),
            ),
            (
                Api::Responses,
                format!(
                    "data: {{\"type\":\"response.output_text.delta\",\"delta\":{}}}\n\n",
                    crate::wire::Json::Str(step.to_string()).render()
                ),
                "data: {\"type\":\"response.completed\",\"response\":{}}\n\n".to_string(),
            ),
            (
                Api::Messages,
                format!(
                    "data: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"text_delta\",\"text\":{}}}}}\n\n",
                    crate::wire::Json::Str(step.to_string()).render()
                ),
                "data: {\"type\":\"message_stop\"}\n\n".to_string(),
            ),
        ];
        let mut ok = 0;
        for (api, whole, tail) in cases {
            let all = format!("{whole}{tail}");
            let b = all.as_bytes();
            let cut = b.len() / 2; // 正切在 JSON 中间
            let mut feed = Feed::new(api);
            let early = feed.chunk(&b[..cut]);
            assert!(early.is_empty(), "{:?}: 半截就出步了", api);
            let rest = feed.chunk(&b[cut..]);
            let mut steps = early;
            steps.extend(rest);
            steps.extend(feed.finish());
            if steps.len() == 1 && steps[0].kind_label() == "double_click" {
                ok += 1;
            } else {
                println!("{:?} steps={:?} err={:?}", api, steps, feed.error());
            }
        }
        assert_eq!(ok, 3, "三家协议流式半截不误执行 3/3");
    }

    // ---- 2. 超时重试 3/3；服务 400 自动去参重发 1/1 ----

    #[test]
    fn timeout_retries_three_of_three_and_400_drops_extra_once() {
        // 超时重试：前两次超时、第三次成功（三家各一遍）
        let mut ok = 0;
        for api in Api::ALL {
            let mut tries = 0;
            let mut logs = Vec::new();
            let r = proto::retry_timeout::<String>(
                3,
                &mut |m| logs.push(m.to_string()),
                |_| {
                    tries += 1;
                    if tries < 3 {
                        Err(proto::Fail::Timeout)
                    } else {
                        Ok(format!("{} ok", api.key()))
                    }
                },
            );
            if r.is_ok() && tries == 3 && logs.iter().filter(|l| l.contains("retry")).count() >= 1 {
                ok += 1;
            }
        }
        assert_eq!(ok, 3, "超时重试 3/3");

        // 服务 400 点名 stream_options 不行（Chat）：去掉它重发一次成功，只去一次
        let mut ask = prepare(
            "https://dashscope.aliyuncs.com/compatible-mode/v1",
            "m",
            "chat",
            &builtin(),
            "",
            None,
            "打开记事本",
            "窗口=记事本",
            None,
        );
        assert!(ask.body().contains("stream_options"));
        let dropped = ask
            .retry_without("Unrecognized request argument supplied: stream_options")
            .expect("400 点名可选参数要去掉");
        assert_eq!(dropped, vec!["stream_options"]);
        assert!(!ask.body().contains("stream_options"), "{}", ask.body());
        // 再去一次：同样的问题不再去参（只一次）
        assert!(ask
            .retry_without("Unrecognized request argument supplied: stream_options")
            .is_none());
        // 别的 400（不点名可选参数）不去参
        let mut a2 = prepare("https://x.example/v1", "m", "chat", &builtin(), "", None, "x", "y", None);
        assert!(a2.retry_without("invalid api key").is_none());
    }

    // ---- 3. 偏好记忆：说一次 3 句都带上；2000 字裁剪 1/1 ----

    #[test]
    fn preference_said_once_rides_three_sentences_and_long_text_is_trimmed_1_of_1() {
        let d = tmp("memory");
        let mem = Memory::at(&d, None);
        let learned = mem
            .remember_user_words("以后都用简体回答", "")
            .unwrap();
        assert_eq!(learned, 1, "用户原话学进偏好");
        let prefs = mem.preferences();
        assert!(prefs.contains("简体"), "{}", prefs);
        let prompts = builtin();
        let mut ok = 0;
        for said in ["打开记事本", "点确定按钮", "把窗口关掉"] {
            let ask = prepare(
                "https://dashscope.aliyuncs.com/compatible-mode/v1",
                "m",
                "chat",
                &prompts,
                &prefs,
                None,
                said,
                "窗口",
                None,
            );
            let sys = &ask.question.system;
            if sys.contains(&prefs) && sys.contains("简体") {
                ok += 1;
            }
        }
        assert_eq!(ok, 3, "说一次偏好后 3 句 3/3 带上偏好");

        // 2000 字裁剪：写 5000 字偏好 → 只剩 ≤2000 字（淘汰最旧的）
        let big: String = (0..500)
            .map(|i| format!("规则{:04} 每次都这样做", i))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(big.chars().count() > 4000);
        mem.set_preferences(&big).unwrap();
        let kept = mem.preferences();
        assert!(kept.chars().count() <= crate::memory::MOST, "{} > {}", kept.chars().count(), crate::memory::MOST);
        assert!(!kept.starts_with("规则0000"), "最旧的应被淘汰");
        assert!(kept.contains("规则0499"), "最新的要留着");
        // 拼进提示词也不超
        let sys = system_for(&prompts, &kept, None);
        assert!(sys.contains(&kept) || sys.len() < 20000);
    }

    // ---- 4. 台账每次任务 1 条、超预算拒发 5/5；先想一步 3/3 ----

    #[test]
    fn ledger_one_line_per_task_and_over_budget_refused_5_of_5() {
        let d = tmp("ledger");
        let path = d.join("costs.jsonl");
        let ledger = Ledger::open(&path, 0.0);
        // 每次任务记 1 条
        for i in 0..3u32 {
            let usd = record_task(&ledger, "gpt-4o-mini", "model", 300 + i as usize * 100, 90).unwrap();
            assert!(usd > 0.0);
        }
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 3, "3 次任务 3 条台账：{}", text);
        for line in text.lines() {
            assert!(line.contains("\"purpose\":\"model\""));
            assert!(line.contains("\"tokens_in\":"));
            assert!(line.contains("\"tokens_out\":"));
            assert!(line.contains("\"usd\":"));
        }

        // 超预算拒发 5/5：预算极小时 allow / record_task 都返回人话、拒绝且不超支
        let mut refused = 0;
        for round in 0..5u32 {
            let dir = tmp(&format!("budget{}", round));
            let led = Ledger::open(&dir.join("costs.jsonl"), 0.000001);
            // 先花掉一点点把预算顶满
            let _ = record_task(&led, "gpt-4o", "model", 1000, 1000);
            let spent = led.spent();
            let gate = budget_ok(&led);
            let charge = record_task(&led, "gpt-4o", "model", 10_000, 10_000);
            if gate.is_err() && charge.is_err() && led.spent() == spent {
                let msg = gate.unwrap_err();
                if msg.contains("已达预算") && charge.unwrap_err().contains("预算") {
                    refused += 1;
                }
            }
        }
        assert_eq!(refused, 5, "超预算拒发 5/5（拒发不再记账、不再超支）");
    }

    #[test]
    fn forethought_plan_rides_three_complex_requests_3_of_3() {
        let prompts = builtin();
        let complex = [
            "查一下明天去上海的高铁，挑最便宜的那班",
            "把这三份表合并成一份，再发到群里",
            "看看系统里哪个程序最占内存，顺便把不用的关掉",
        ];
        let mut ok = 0;
        for said in complex {
            let (tx, rx) = mpsc::channel::<String>();
            let mut ahead = plan_in_background(said, move || {
                let plan = "先看清楚窗口，再一步步点".to_string();
                let _ = tx.send(plan.clone());
                plan
            })
            .expect("复杂指令要先想一句");
            let got = ahead.wait(Duration::from_secs(2));
            assert!(rx.recv_timeout(Duration::from_secs(1)).is_ok());
            let hint = got.unwrap_or_default();
            let sys = system_for(&prompts, "", Some(&hint));
            if sys.contains("先想了一句：") && sys.contains("先看清楚窗口") {
                ok += 1;
            }
        }
        assert_eq!(ok, 3, "复杂指令先想一步 3/3 挂进提示");
        // 短指令不想
        assert!(plan_in_background("打开记事本", || "不该调用".to_string()).is_none());
        // 提示词本身不因思考卡住：不等它也是正常提示
        let t0 = Instant::now();
        let mut slow = plan_in_background("查一下明天去上海的高铁，挑最便宜的那班", || {
            std::thread::sleep(Duration::from_millis(200));
            "慢计划".to_string()
        })
        .unwrap();
        assert!(slow.wait(Duration::from_millis(10)).is_none());
        assert!(t0.elapsed() < Duration::from_millis(150));
    }

    // ---- 5. 代理：设置生效（直连 / 指定代理），本地地址绕过 ----

    #[test]
    fn proxy_mode_from_settings_applies_and_local_bypasses_1_of_1() {
        // 设置解析：空 = 跟随系统；none = 直连；写地址 = 固定代理
        assert_eq!(crate::proxy::parse("").unwrap(), crate::proxy::Mode::System);
        assert_eq!(crate::proxy::parse("none").unwrap(), crate::proxy::Mode::Direct);
        let m = crate::proxy::parse("http://127.0.0.1:7890").unwrap();
        assert_eq!(m, crate::proxy::Mode::Fixed("http://127.0.0.1:7890".to_string()));
        // 指定代理生效：发给别家的地址走代理；本地地址不走
        assert_eq!(
            crate::proxy::resolve(&m, None, "https", "api.example.com", Some(443)),
            Some("http://127.0.0.1:7890".to_string())
        );
        assert_eq!(crate::proxy::resolve(&m, None, "https", "127.0.0.1", Some(8443)), None);
        assert_eq!(crate::proxy::resolve(&m, None, "http", "localhost", Some(80)), None);
        // none 直连
        assert_eq!(
            crate::proxy::resolve(&crate::proxy::Mode::Direct, None, "https", "api.example.com", None),
            None
        );
        // 设置一写就生效（读设置 → set_mode → curl 配置带上代理；本地地址 noproxy）
        crate::proxy::set_mode(m);
        let c = crate::proxy::curl_for("https://api.example.com/v1/chat");
        assert!(c.contains("proxy") && c.contains("127.0.0.1:7890"), "{}", c);
        let local = crate::proxy::curl_for("http://127.0.0.1:9000/x");
        assert!(local.contains("noproxy"), "本地地址应直连：{}", local);
        crate::proxy::set_mode(crate::proxy::Mode::System);
    }
    // ---- 6. 会话 previous 链 3/3（第一句不带；第二三句只带上一句 id 与新话） ----

    #[test]
    fn conversation_previous_chain_three_turns_3_of_3() {
        let mut prev: Option<String> = None;
        let mut ok = 0;
        for (i, said) in ["打开记事本", "点确定", "关掉窗口"].iter().enumerate() {
            let lane = format!("lane-{}", i + 1);
            let body = convo_body("m", prev.as_deref(), said, &lane);
            let j = crate::wire::Json::parse(&body).unwrap();
            let got_prev = j.get("previous_response_id").and_then(|v| v.as_str()).map(String::from);
            assert_eq!(got_prev, prev, "第 {} 句的锚点", i + 1);
            let inp = j.get("input").and_then(|v| v.as_arr()).cloned().unwrap_or_default();
            assert_eq!(inp.len(), 1, "只带当前这一句，不重发历史");
            assert!(!body.contains("打开记事本") || i == 0, "第 {} 句不该重发第一句", i + 1);
            if i > 0 {
                assert!(got_prev.is_some(), "第 {} 句应带 previous", i + 1);
            }
            ok += 1;
            prev = Some(format!("resp-{}", i + 1));
        }
        assert_eq!(ok, 3, "会话 previous 链 3/3");
    }

    // ---- 7. 超时重试接线：超时重试 3 次；非超时 / 已出步不重发 ----

    #[test]
    fn stream_retry_only_on_timeout_and_never_repeats_emitted_steps() {
        let mut notes = Vec::new();
        let mut tries = 0;
        let r = stream_with_retry(3, &mut |m| notes.push(m.to_string()), &mut || 0, || {
            tries += 1;
            if tries < 3 {
                Err("curl exit 28".to_string())
            } else {
                Ok(())
            }
        });
        assert!(r.is_ok() && tries == 3 && notes.len() == 2, "{:?} {}", notes, tries);
        assert!(is_timeout("curl exit 28") && is_timeout("request timed out"));
        assert!(!is_timeout("invalid api key") && !is_timeout("curl exit 22"));

        // 非超时错误一次就停
        let mut tries2 = 0;
        let r2 = stream_with_retry(3, &mut |_| {}, &mut || 0, || {
            tries2 += 1;
            Err("invalid api key".to_string())
        });
        assert!(r2.is_err() && tries2 == 1);
        // 已出步：由调用方决定不重试（这里模拟一次超时后不进 retry）
        let steps_emitted = std::cell::Cell::new(0usize);
        let mut tries3 = 0;
        let r3 = stream_with_retry(3, &mut |_| {}, &mut || steps_emitted.get(), || {
            tries3 += 1;
            steps_emitted.set(steps_emitted.get() + 1);
            Err("curl exit 28".to_string())
        });
        assert!(r3.is_err() && steps_emitted.get() == 1 && tries3 == 1, "已出步后不该自动重发");
    }
}
