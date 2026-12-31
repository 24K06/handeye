//! ledger.rs — 花费台账与预算（T-027，学 SayHand `ledger.rs` 的做法自研）。
//!
//! 每次调用模型/听写后往 `costs.jsonl` 落一行：时间、模型、用途、输入/输出 token、单价、金额。
//! 文件里只有这些，**不写 key、不写语音原文、不写用户话**。
//! 可设预算（美元）：花到预算就拒发并给一句人话“已达预算”；预算 = 0 表示不限；追加预算后恢复。
//! 文件按天数 / 条数上限自动裁剪（保留最近的天与最新的行）。
//! 超过预算只在第一次记一条日志（不刷屏），改了预算或新的一天重新计。

#![allow(dead_code)]

use crate::logging::{Channel, Logger};
use crate::wire::Json;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

/// 单价：美元 / 百万 token。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Price {
    pub input_per_m: f64,
    pub output_per_m: f64,
}

/// 内置价目（美元 / 百万 token；输入、输出）。认不出的模型按 `FALLBACK` 估。
const FALLBACK: Price = Price {
    input_per_m: 3.0,
    output_per_m: 15.0,
};

pub fn known_price(model: &str) -> Option<Price> {
    let m = model.to_lowercase();
    Some(match () {
        _ if m.contains("deepseek-reasoner") || m.contains("deepseek-r1") => Price {
            input_per_m: 0.55,
            output_per_m: 2.19,
        },
        _ if m.contains("deepseek") => Price {
            input_per_m: 0.27,
            output_per_m: 1.10,
        },
        _ if m.contains("gpt-4o-mini") => Price {
            input_per_m: 0.15,
            output_per_m: 0.60,
        },
        _ if m.contains("gpt-4o") => Price {
            input_per_m: 2.50,
            output_per_m: 10.0,
        },
        _ if m.contains("qwen-vl-max") => Price {
            input_per_m: 3.0,
            output_per_m: 9.0,
        },
        _ if m.contains("qwen") => Price {
            input_per_m: 0.8,
            output_per_m: 2.0,
        },
        _ if m.contains("whisper") => Price {
            input_per_m: 0.0,
            output_per_m: 0.0,
        },
        _ => return None,
    })
}

/// 单价先看调用方给的，再查内置表，认不出按贵的估。
pub fn price_for(model: &str, custom: Option<Price>) -> Price {
    match custom {
        Some(p) if p.input_per_m > 0.0 || p.output_per_m > 0.0 => p,
        _ => known_price(model).unwrap_or(FALLBACK),
    }
}

/// 一次调用。
#[derive(Clone, Debug, PartialEq)]
pub struct Call {
    pub model: String,
    /// 用途：model（操作）/ vision / transcribe（听写）/ probe（探测）……
    pub purpose: String,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub price: Price,
}

impl Call {
    pub fn usd(&self) -> f64 {
        (self.tokens_in as f64 * self.price.input_per_m + self.tokens_out as f64 * self.price.output_per_m)
            / 1_000_000.0
    }
}

/// 文件裁剪设置。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Limits {
    /// 只留最近这么多天（含今天）。
    pub keep_days: u32,
    /// 最多留这么多行（留最新的）。
    pub keep_lines: usize,
    /// 每记这么多笔检查一次要不要裁剪。
    pub check_every: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            keep_days: 30,
            keep_lines: 5000,
            check_every: 50,
        }
    }
}

// ---------- 时间（UTC，自包含） ----------

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn day_of(secs: u64) -> i64 {
    (secs / 86_400) as i64
}

/// 年-月-日 → 自 1970-01-01 的天数（Howard Hinnant 的算法）。
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 } as i64;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// 现在的时间戳（`YYYY-MM-DDTHH:MM:SSZ`，UTC）。其他模块落盘时间用。
pub fn now_stamp() -> String {
    stamp(now_secs())
}

/// 时间戳的日期部分（自 1970-01-01 的天数）。
pub fn day_of_stamp(s: &str) -> Option<i64> {
    parse_day(s)
}

/// 今天的天数（自 1970-01-01）。
pub fn today_day() -> i64 {
    day_of(now_secs())
}

/// 自 1970-01-01 的天数 → 年、月、日。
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

/// `YYYY-MM-DDTHH:MM:SSZ`。
fn stamp(secs: u64) -> String {
    let days = day_of(secs);
    let (y, m, d) = civil_from_days(days);
    let s = secs % 86_400;
    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z", y, m, d, s / 3600, (s % 3600) / 60, s % 60)
}

/// `YYYY-MM-DD` → 自 1970-01-01 的天数。
fn parse_day(text: &str) -> Option<i64> {
    let date = text.get(..10)?;
    let mut parts = date.split('-');
    let y: i64 = parts.next()?.parse().ok()?;
    let m: u32 = parts.next()?.parse().ok()?;
    let d: u32 = parts.next()?.parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    Some(days_from_civil(y, m, d))
}

// ---------- 台账 ----------

struct State {
    total: f64,
    today: f64,
    day: i64,
    budget_usd: f64,
    denied_logged: bool,
    since_prune: usize,
}

pub struct Ledger {
    path: PathBuf,
    state: Mutex<State>,
    limits: Limits,
    log: Option<Arc<Logger>>,
}

impl Ledger {
    /// 打开台账：读已有累计；预算 0 = 不限。
    pub fn open(path: &Path, budget_usd: f64) -> Ledger {
        Self::open_with(path, budget_usd, Limits::default(), None)
    }

    /// 同上，带裁剪设置与日志。
    pub fn open_with(path: &Path, budget_usd: f64, limits: Limits, log: Option<Arc<Logger>>) -> Ledger {
        let now = now_secs();
        let day = day_of(now);
        let mut total = 0.0f64;
        let mut today = 0.0f64;
        if let Ok(text) = fs::read_to_string(path) {
            for line in text.lines() {
                if let Ok(v) = Json::parse(line) {
                    let usd = v.get("usd").and_then(|x| x.as_f64()).unwrap_or(0.0);
                    total += usd;
                    if v.get("at").and_then(|x| x.as_str()).and_then(parse_day) == Some(day) {
                        today += usd;
                    }
                }
            }
        }
        Ledger {
            path: path.to_path_buf(),
            state: Mutex::new(State {
                total,
                today,
                day,
                budget_usd: budget_usd.max(0.0),
                denied_logged: false,
                since_prune: 0,
            }),
            limits,
            log,
        }
    }

    /// 当前预算（0 = 不限）。
    pub fn budget(&self) -> f64 {
        self.state.lock().map(|s| s.budget_usd).unwrap_or(0.0)
    }

    /// 改预算：追加（调大）、关掉（0 = 不限）都走这里；拒过的记录清掉，恢复正常后还能再拒。
    pub fn set_budget(&self, usd: f64) {
        if let Ok(mut s) = self.state.lock() {
            s.budget_usd = usd.max(0.0);
            s.denied_logged = false;
        }
    }

    fn roll_day(s: &mut State) {
        let day = day_of(now_secs());
        if s.day != day {
            s.day = day;
            s.today = 0.0;
            s.denied_logged = false;
        }
    }

    /// 已花（台账累计）。
    pub fn spent(&self) -> f64 {
        self.state.lock().map(|mut s| {
            Self::roll_day(&mut s);
            s.total
        })
        .unwrap_or(0.0)
    }

    /// 今天已花。
    pub fn today_spent(&self) -> f64 {
        self.state.lock().map(|mut s| {
            Self::roll_day(&mut s);
            s.today
        })
        .unwrap_or(0.0)
    }

    /// 被拒时给一句人话“已达预算”，第一次被拒记 1 条日志（不刷屏）。
    fn deny(&self, total: f64, budget: f64) -> String {
        let logged = self.state.lock().map(|s| s.denied_logged).unwrap_or(true);
        if !logged {
            if let Ok(mut s) = self.state.lock() {
                s.denied_logged = true;
            }
            if let Some(log) = &self.log {
                let _ = log.log(
                    Channel::System,
                    &format!("budget reached spent_usd={:.4} budget_usd={:.4} action=denied", total, budget),
                );
            }
        }
        format!("已达预算：已花 ${:.4}，预算 ${:.4}", total, budget)
    }

    /// 还能不能花（已花的到预算了没有）：超预算返回一句人话。
    pub fn allow(&self) -> Result<(), String> {
        let mut s = match self.state.lock() {
            Ok(s) => s,
            Err(_) => return Ok(()),
        };
        Self::roll_day(&mut s);
        if s.budget_usd > 0.0 && s.total >= s.budget_usd - 1e-12 {
            let (total, budget) = (s.total, s.budget_usd);
            drop(s);
            return Err(self.deny(total, budget));
        }
        Ok(())
    }

    /// 要花 `usd` 美元：花了会不会超预算？会就拒（不花超）。
    pub fn can_spend(&self, usd: f64) -> Result<(), String> {
        let mut s = match self.state.lock() {
            Ok(s) => s,
            Err(_) => return Ok(()),
        };
        Self::roll_day(&mut s);
        if s.budget_usd > 0.0 && s.total > 0.0 && s.budget_usd > 0.0 && s.total + usd > s.budget_usd + 1e-12 {
            let (total, budget) = (s.total, s.budget_usd);
            drop(s);
            return Err(self.deny(total, budget));
        }
        Ok(())
    }

    /// 记一笔：落一行 costs.jsonl（只有数字、模型名、用途，没有 key 与语音原文）。
    pub fn record(&self, call: &Call) -> std::io::Result<f64> {
        let usd = call.usd();
        let at = stamp(now_secs());
        let line = Json::Obj(vec![
            ("at".to_string(), Json::Str(at)),
            ("model".to_string(), Json::Str(call.model.clone())),
            ("purpose".to_string(), Json::Str(call.purpose.clone())),
            ("tokens_in".to_string(), Json::Num(call.tokens_in as f64)),
            ("tokens_out".to_string(), Json::Num(call.tokens_out as f64)),
            ("price_in".to_string(), Json::Num(call.price.input_per_m)),
            ("price_out".to_string(), Json::Num(call.price.output_per_m)),
            ("usd".to_string(), Json::Num(usd)),
        ])
        .render();
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        {
            use std::io::Write;
            let mut f = fs::OpenOptions::new().create(true).append(true).open(&self.path)?;
            f.write_all(line.as_bytes())?;
            f.write_all(b"\n")?;
        }
        let need_prune = {
            if let Ok(mut s) = self.state.lock() {
                Self::roll_day(&mut s);
                s.total += usd;
                s.today += usd;
                s.since_prune += 1;
                if s.budget_usd <= 0.0 || s.total < s.budget_usd {
                    s.denied_logged = false;
                }
                if s.since_prune >= self.limits.check_every.max(1) {
                    s.since_prune = 0;
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if need_prune {
            let _ = self.prune();
        }
        Ok(usd)
    }

    /// 允许就记一笔，不允许就拒（不记账、不超支）。
    pub fn charge(&self, call: &Call) -> Result<f64, String> {
        self.can_spend(call.usd())?;
        self.record(call).map_err(|e| format!("台账写不进去：{e}"))
    }

    /// 裁剪：只留最近 `keep_days` 天（含今天）、最多 `keep_lines` 行（留最新的）。返回删了几行。
    pub fn prune(&self) -> std::io::Result<usize> {
        let text = match fs::read_to_string(&self.path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e),
        };
        let today = day_of(now_secs());
        let cutoff = today - (self.limits.keep_days.max(1) as i64 - 1);
        let mut kept: Vec<&str> = Vec::new();
        for line in text.lines() {
            if line.trim().is_empty() {
                continue;
            }
            let day = Json::parse(line)
                .ok()
                .and_then(|v| v.get("at").and_then(|x| x.as_str()).map(|s| s.to_string()))
                .and_then(|s| parse_day(&s));
            // 日期认不出来的行保守留着
            if let Some(d) = day {
                if d < cutoff {
                    continue;
                }
            }
            kept.push(line);
        }
        let before = text.lines().filter(|l| !l.trim().is_empty()).count();
        if kept.len() > self.limits.keep_lines {
            let start = kept.len() - self.limits.keep_lines;
            kept = kept[start..].to_vec();
        }
        let removed = before.saturating_sub(kept.len());
        if removed == 0 {
            return Ok(0);
        }
        let mut out = String::new();
        for l in &kept {
            out.push_str(l);
            out.push('\n');
        }
        let part = self.path.with_extension("part");
        fs::write(&part, out)?;
        fs::rename(&part, &self.path)?;
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("handeye_ledger_{}_{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn call_at(model: &str, tokens_in: u64, tokens_out: u64) -> Call {
        Call {
            model: model.to_string(),
            purpose: "model".to_string(),
            tokens_in,
            tokens_out,
            price: price_for(model, None),
        }
    }

    #[test]
    fn cost_is_tokens_times_price_within_a_milli_dollar() {
        // 内置价目：gpt-4o-mini 0.15 / 0.60 美元每百万 token
        let p = known_price("gpt-4o-mini").unwrap();
        assert_eq!((p.input_per_m, p.output_per_m), (0.15, 0.60));
        let c = call_at("gpt-4o-mini", 12_345, 6_789);
        let want = (12_345.0 * 0.15 + 6_789.0 * 0.60) / 1_000_000.0;
        assert!((c.usd() - want).abs() <= 0.001, "{} vs {}", c.usd(), want);
        assert!((c.usd() - 0.00592515).abs() < 1e-9);
        // 认不出的模型按 fallback 估；自己给的价优先
        let unknown = call_at("某个没听过的模型", 1_000_000, 1_000_000);
        assert_eq!(unknown.price, FALLBACK);
        let own = Call {
            model: "x".into(),
            purpose: "model".into(),
            tokens_in: 1_000_000,
            tokens_out: 1_000_000,
            price: Price {
                input_per_m: 2.0,
                output_per_m: 8.0,
            },
        };
        assert!((own.usd() - 10.0).abs() < 1e-9);
        // 日期换算自检
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(civil_from_days(days_from_civil(2026, 12, 31)), (2026, 12, 31));
        assert_eq!(parse_day("2026-12-31T10:00:00Z"), Some(days_from_civil(2026, 12, 31)));
    }

    #[test]
    fn ten_fake_calls_write_ten_lines_with_all_fields_and_exact_cost() {
        let dir = tmp("ten");
        let path = dir.join("costs.jsonl");
        let ledger = Ledger::open(&path, 0.0);
        let call = call_at("gpt-4o-mini", 8_000, 2_000);
        let unit = call.usd();
        assert!(unit > 0.0);
        let mut ok = 0;
        for _ in 0..10 {
            let usd = ledger.charge(&call).expect("预算不限，要能记");
            if (usd - unit).abs() <= 0.001 {
                ok += 1;
            }
        }
        assert_eq!(ok, 10, "10 次金额都要等于 token×单价（误差 ≤0.001）");
        let text = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
        assert_eq!(lines.len(), 10, "恰好 10 行");
        let mut fields_ok = 0;
        for line in &lines {
            let v = Json::parse(line).expect("每行都要是 JSON");
            let need = ["at", "model", "purpose", "tokens_in", "tokens_out", "price_in", "price_out", "usd"];
            if need.iter().all(|k| v.get(k).is_some()) {
                fields_ok += 1;
            }
            let tin = v.get("tokens_in").unwrap().as_f64().unwrap();
            let tout = v.get("tokens_out").unwrap().as_f64().unwrap();
            let pin = v.get("price_in").unwrap().as_f64().unwrap();
            let pout = v.get("price_out").unwrap().as_f64().unwrap();
            let usd = v.get("usd").unwrap().as_f64().unwrap();
            let expect = (tin * pin + tout * pout) / 1_000_000.0;
            assert!((usd - expect).abs() <= 0.001, "行内金额与 token×单价对不上：{usd} vs {expect}");
        }
        assert_eq!(fields_ok, 10, "字段齐 10/10");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn budget_reaches_then_denies_10_of_10_with_one_log_and_plain_message() {
        let dir = tmp("budget");
        let log = Arc::new(Logger::init(&dir).unwrap());
        let path = dir.join("costs.jsonl");
        // 每次 0.004 美元：预算 0.01 → 花 2 次（0.008）后拒
        let cost = Call {
            model: "gpt-4o-mini".into(),
            purpose: "model".into(),
            tokens_in: 1_000,
            tokens_out: 0,
            price: Price {
                input_per_m: 4.0,
                output_per_m: 0.0,
            },
        };
        assert!((cost.usd() - 0.004).abs() < 1e-9);
        let ledger = Ledger::open_with(&path, 0.01, Limits::default(), Some(log.clone()));
        ledger.charge(&cost).unwrap();
        ledger.charge(&cost).unwrap();
        assert!((ledger.spent() - 0.008).abs() < 1e-9);
        let mut denied = 0;
        let mut plain = 0;
        for _ in 0..10 {
            match ledger.charge(&cost) {
                Err(e) => {
                    denied += 1;
                    if e.contains("已达预算") {
                        plain += 1;
                    }
                }
                Ok(_) => {}
            }
        }
        assert_eq!(denied, 10, "到额即拒 10/10");
        assert_eq!(plain, 10, "10 次都要看到“已达预算”");
        assert!((ledger.spent() - 0.008).abs() < 1e-9, "被拒的不记账");
        assert_eq!(fs::read_to_string(&path).unwrap().lines().count(), 2, "只有成过的 2 行");
        // 日志恰好 1 条（不刷屏）
        let logtext = fs::read_to_string(log.path(Channel::System)).unwrap_or_default();
        let hits: Vec<&str> = logtext.lines().filter(|l| l.contains("budget reached")).collect();
        assert_eq!(hits.len(), 1, "一次超预算只记 1 条日志：{logtext}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn zero_budget_is_unlimited_and_adding_budget_recovers() {
        let dir = tmp("recover");
        let path = dir.join("costs.jsonl");
        let cost = Call {
            model: "gpt-4o-mini".into(),
            purpose: "model".into(),
            tokens_in: 1_000,
            tokens_out: 0,
            price: Price {
                input_per_m: 4.0,
                output_per_m: 0.0,
            },
        };
        let ledger = Ledger::open(&path, 0.01);
        ledger.charge(&cost).unwrap();
        ledger.charge(&cost).unwrap();
        assert!(ledger.charge(&cost).is_err(), "0.008+0.004 > 0.01，要拒");
        // 预算 = 0 → 不限
        ledger.set_budget(0.0);
        assert!(ledger.allow().is_ok());
        for _ in 0..20 {
            ledger.charge(&cost).expect("不限时都能记");
        }
        assert!((ledger.spent() - 0.088).abs() < 1e-9);
        // 再设上限 → 又拒；追加预算 → 恢复
        ledger.set_budget(0.085);
        assert!(ledger.allow().is_err(), "0.088 已到 0.085，要拒");
        ledger.set_budget(0.10);
        assert!(ledger.allow().is_ok(), "追加到 0.10 → 0.088 < 0.10，恢复");
        ledger.charge(&cost).expect("恢复后能继续记");
        assert!((ledger.spent() - 0.092).abs() < 1e-9);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn costs_file_has_no_key_no_speech_and_is_pruned_by_days_and_lines() {
        let dir = tmp("prune");
        let path = dir.join("costs.jsonl");
        // 先放 40 行 100 天前的旧账 + 5 行今天的账
        let today = day_of(now_secs());
        let old_day = today - 100;
        let (oy, om, od) = civil_from_days(old_day);
        let mut text = String::new();
        for i in 0..40 {
            text.push_str(&format!(
                "{{\"at\":\"{:04}-{:02}-{:02}T01:00:{:02}Z\",\"model\":\"m\",\"purpose\":\"model\",\"tokens_in\":1,\"tokens_out\":1,\"price_in\":1,\"price_out\":1,\"usd\":0.0001}}\n",
                oy, om, od, i
            ));
        }
        for _ in 0..5 {
            text.push_str("{\"at\":\"2099-01-01T00:00:00Z\",\"model\":\"m\",\"purpose\":\"model\",\"tokens_in\":1,\"tokens_out\":1,\"price_in\":1,\"price_out\":1,\"usd\":0.0001}\n");
        }
        fs::write(&path, &text).unwrap();
        let limits = Limits {
            keep_days: 30,
            keep_lines: 6,
            check_every: 1,
        };
        let ledger = Ledger::open_with(&path, 0.0, limits, None);
        // 记一笔就触发裁剪：100 天前的 40 行删掉；条数上限 6 行留最新
        ledger.charge(&call_at("gpt-4o-mini", 1_000, 100)).unwrap();
        let after = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = after.lines().filter(|l| !l.trim().is_empty()).collect();
        assert!(lines.len() <= 6, "条数上限生效：剩 {} 行", lines.len());
        assert!(!after.contains(&format!("{:04}-{:02}-{:02}", oy, om, od)), "100 天前的旧账被裁掉");
        // 最新一笔（今天的）留着
        let today_s = stamp(now_secs());
        assert!(after.contains(&today_s[..10]), "今天的账留着");
        // 再裁一次不再变（稳定）
        assert_eq!(ledger.prune().unwrap(), 0);

        // 文件里没有 key、没有语音原文：只有 8 个字段，字符串字段只有 at / model / purpose
        for line in lines {
            let v = Json::parse(line).unwrap();
            if let Json::Obj(items) = &v {
                let keys: Vec<&str> = items.iter().map(|(k, _)| k.as_str()).collect();
                let mut sorted = keys.clone();
                sorted.sort();
                assert_eq!(
                    sorted,
                    vec!["at", "model", "price_in", "price_out", "purpose", "tokens_in", "tokens_out", "usd"],
                    "只允许这 8 个字段"
                );
                for (k, val) in items {
                    if let Json::Str(x) = val {
                        assert!(!x.contains("sk-"), "不能有 key：{k}={x}");
                        assert!(!x.contains("请帮我") && !x.contains("语音"), "不能有语音原文：{k}={x}");
                    }
                }
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
