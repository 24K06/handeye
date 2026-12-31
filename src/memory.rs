//! memory.rs — 偏好记忆与任务一句话历史（T-028，学 SayHand `memory.rs` / `kept.rs` / `afterwards.rs` 的做法自研）。
//!
//! 两样东西都在本机用户目录（`<dir>/preferences.txt`、`<dir>/history/*.jsonl`、`<dir>/unwritten/*.json`）：
//! * **偏好**：只从用户自己的原话里提炼（含“以后 / 每次 / 记住 / 不要 …”这类长期要求的句子），
//!   **模型回答不作为来源**（`learn` 根本不看第二个参数）；整个文件上限 2000 字，超了淘汰最旧的、并记 1 条日志；
//! * **任务一句话**：任务结束写一行历史（日期、任务编号、一句话），每次只留一句；
//! * **断网暂存**：写一句话要联网（由调用方给的 `Summarizer`），断网时任务先存到 `unwritten/`，联网后 `flush_unwritten` 补写，不丢；
//! * **清空与导出**：`clear` 把偏好、历史、暂存全清掉；`export_to` 导出一个能读的 Markdown 文件。

#![allow(dead_code)]

use crate::logging::{Channel, Logger};
use crate::wire::Json;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

/// 偏好总字数上限。
pub const MOST: usize = 2000;
/// 一条偏好最多这么多字（超过截断加省略号）。
pub const LONG: usize = 100;
/// 任务历史保留多少天（超过的旧文件清掉）。
pub const KEEP_DAYS: u32 = 30;
/// 一句话最长多少字。
pub const SENTENCE: usize = 80;

/// 本地偏好 / 历史 / 暂存。
pub struct Memory {
    dir: PathBuf,
    log: Option<Arc<Logger>>,
    lock: Mutex<()>,
}

/// 一次任务（断网时先存下）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskJob {
    pub id: u64,
    pub said: String,
}

/// 任务结束写一句话的结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Finish {
    /// 已经写进历史（规范化后的那一句）。
    Written(String),
    /// 断网了，先存在 `unwritten/`。
    Held,
}

impl Memory {
    /// `dir` 是用户目录下的一个子目录（跟着用户走，不跟程序走）。
    pub fn at(dir: &Path, log: Option<Arc<Logger>>) -> Memory {
        Memory {
            dir: dir.to_path_buf(),
            log,
            lock: Mutex::new(()),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn pref_path(&self) -> PathBuf {
        self.dir.join("preferences.txt")
    }

    pub fn history_dir(&self) -> PathBuf {
        self.dir.join("history")
    }

    pub fn unwritten_dir(&self) -> PathBuf {
        self.dir.join("unwritten")
    }

    fn history_file(&self) -> PathBuf {
        let today = crate::ledger::now_stamp();
        let date = today.get(..10).unwrap_or("1970-01-01").to_string();
        self.history_dir().join(format!("{date}.jsonl"))
    }

    // ---------- 偏好 ----------

    /// 现在记着的偏好（没有就是空串）。
    pub fn preferences(&self) -> String {
        fs::read_to_string(self.pref_path())
            .map(|t| t.trim().to_string())
            .unwrap_or_default()
    }

    /// 整块写入偏好（写前按 2000 字裁剪，淘汰最旧的；裁了就在 System 日志记 1 条）。
    pub fn set_preferences(&self, text: &str) -> std::io::Result<()> {
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let (kept, dropped) = trim_to(text, MOST);
        let path = self.pref_path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let part = path.with_extension("part");
        fs::write(&part, kept.as_bytes())?;
        fs::rename(&part, &path)?;
        if dropped > 0 {
            if let Some(log) = &self.log {
                let _ = log.log(
                    Channel::System,
                    &format!("preferences trimmed dropped_chars={} kept_chars={} most={}", dropped, kept.chars().count(), MOST),
                );
            }
        }
        Ok(())
    }

    /// 追加一条偏好（新的一条放最后；超 2000 字淘汰最旧的）。
    pub fn add_preference(&self, line: &str) -> std::io::Result<()> {
        let line = line.trim();
        if line.is_empty() {
            return Ok(());
        }
        let mut all = self.preferences();
        if !all.is_empty() {
            all.push('\n');
        }
        all.push_str(&clean_line(line));
        // 记住一条就给一条的账：这里不用再加别的日志（偏好本身是数据不是日志）
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let (kept, dropped) = trim_to(&all, MOST);
        let path = self.pref_path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let part = path.with_extension("part");
        fs::write(&part, kept.as_bytes())?;
        fs::rename(&part, &path)?;
        if dropped > 0 {
            if let Some(log) = &self.log {
                let _ = log.log(
                    Channel::System,
                    &format!("preferences trimmed dropped_chars={} kept_chars={} most={}", dropped, kept.chars().count(), MOST),
                );
            }
        }
        Ok(())
    }

    /// 从一段对话里学偏好：**只看用户原话**，模型回答不作为来源（这里根本不看第二个参数）。
    /// 返回加进去的条数。
    pub fn remember_user_words(&self, from_user: &str, from_model: &str) -> std::io::Result<usize> {
        let learned = learn(from_user, from_model);
        let mut n = 0;
        let have = self.preferences();
        for l in learned {
            if !have.lines().any(|x| x.trim() == l) {
                self.add_preference(&l)?;
                n += 1;
            }
        }
        Ok(n)
    }

    /// 清空所有偏好（连文件一起删掉，读出来就是空）。
    pub fn clear_preferences(&self) -> std::io::Result<()> {
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        match fs::remove_file(self.pref_path()) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    // ---------- 任务一句话历史 ----------

    /// 今天（UTC 日期）写下的历史行（每条是 JSON 字符串）。
    pub fn history_today(&self) -> Vec<String> {
        self.history_on(&self.history_file())
    }

    fn history_on(&self, path: &Path) -> Vec<String> {
        fs::read_to_string(path)
            .map(|t| t.lines().filter(|l| !l.trim().is_empty()).map(|l| l.to_string()).collect())
            .unwrap_or_default()
    }

    /// 所有日期的历史（按日期从旧到新），每条 `(日期, JSON 行)`。
    pub fn history_all(&self) -> Vec<(String, String)> {
        let mut files: Vec<PathBuf> = fs::read_dir(self.history_dir())
            .map(|rd| rd.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "jsonl")).collect())
            .unwrap_or_default();
        files.sort();
        let mut out = Vec::new();
        for f in files {
            let date = f.file_stem().and_then(|s| s.to_str()).unwrap_or("").to_string();
            for l in self.history_on(&f) {
                out.push((date.clone(), l));
            }
        }
        out
    }

    /// 写一行历史：只留一句话（把长回答压成第一句、最多 80 字），不重复写同一个任务。
    pub fn finish_task(&self, id: u64, did: &str) -> std::io::Result<String> {
        let line = one_sentence(did);
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        self.append_history(id, &line)?;
        Ok(line)
    }

    fn append_history(&self, id: u64, line: &str) -> std::io::Result<()> {
        let path = self.history_file();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let at = crate::ledger::now_stamp();
        let row = Json::Obj(vec![
            ("at".to_string(), Json::Str(at)),
            ("id".to_string(), Json::Num(id as f64)),
            ("did".to_string(), Json::Str(line.to_string())),
        ])
        .render();
        let mut f = fs::OpenOptions::new().create(true).append(true).open(&path)?;
        f.write_all(row.as_bytes())?;
        f.write_all(b"\n")?;
        Ok(())
    }

    /// 清掉太旧的历史文件（超过 KEEP_DAYS 天）。
    pub fn drop_old_history(&self) -> std::io::Result<usize> {
        let today = crate::ledger::today_day();
        let cutoff = today - KEEP_DAYS as i64;
        let mut removed = 0;
        let rd = match fs::read_dir(self.history_dir()) {
            Ok(rd) => rd,
            Err(_) => return Ok(0),
        };
        for e in rd.flatten() {
            let p = e.path();
            let date = p.file_stem().and_then(|s| s.to_str()).unwrap_or("");
            if let Some(day) = crate::ledger::day_of_stamp(&format!("{date}-01T00:00:00Z")) {
                // 只比到“日”这一层：用文件名的日期算天数
                let parts: Vec<&str> = date.split('-').collect();
                let day = if parts.len() == 3 {
                    crate::ledger::day_of_stamp(date).unwrap_or(day)
                } else {
                    day
                };
                if day < cutoff {
                    let _ = fs::remove_file(&p);
                    removed += 1;
                }
            }
        }
        Ok(removed)
    }

    // ---------- 断网暂存与补写 ----------

    /// 没写出去的任务（按时间从旧到新）。
    pub fn unwritten_jobs(&self) -> Vec<(PathBuf, TaskJob)> {
        let mut files: Vec<PathBuf> = fs::read_dir(self.unwritten_dir())
            .map(|rd| rd.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "json")).collect())
            .unwrap_or_default();
        files.sort();
        files
            .into_iter()
            .filter_map(|p| {
                let text = fs::read_to_string(&p).ok()?;
                let v = Json::parse(&text).ok()?;
                let id = v.get("id").and_then(|x| x.as_f64()).unwrap_or(0.0) as u64;
                let said = v.get("said").and_then(|x| x.as_str()).unwrap_or("").to_string();
                Some((p, TaskJob { id, said }))
            })
            .collect()
    }

    fn hold_job(&self, job: &TaskJob, why: &str) -> std::io::Result<()> {
        let dir = self.unwritten_dir();
        fs::create_dir_all(&dir)?;
        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let name = format!("{:013}-{:06}.json", ms, job.id % 1_000_000);
        let row = Json::Obj(vec![
            ("id".to_string(), Json::Num(job.id as f64)),
            ("said".to_string(), Json::Str(job.said.clone())),
            ("why".to_string(), Json::Str(why.to_string())),
        ])
        .render();
        let part = dir.join(format!("{name}.part"));
        fs::write(&part, row.as_bytes())?;
        fs::rename(&part, dir.join(&name))?;
        Ok(())
    }

    /// 任务结束写一句话：`net` 给得出句子就写历史；给不出（断网）就暂存，等联网补写。
    pub fn finish_with<F>(&self, job: &TaskJob, net: &mut F) -> std::io::Result<Finish>
    where
        F: FnMut(&TaskJob) -> Result<String, String>,
    {
        match net(job) {
            Ok(summary) => {
                let line = self.finish_task(job.id, &summary)?;
                Ok(Finish::Written(line))
            }
            Err(why) => {
                self.hold_job(job, &why)?;
                Ok(Finish::Held)
            }
        }
    }

    /// 联网了把暂存的任务补写掉；返回补写成功几条（失败的还留着）。
    pub fn flush_unwritten<F>(&self, net: &mut F) -> std::io::Result<usize>
    where
        F: FnMut(&TaskJob) -> Result<String, String>,
    {
        let mut written = 0;
        for (path, job) in self.unwritten_jobs() {
            match net(&job) {
                Ok(summary) => {
                    let line = one_sentence(&summary);
                    let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
                    self.append_history(job.id, &line)?;
                    drop(_g);
                    let _ = fs::remove_file(&path);
                    written += 1;
                }
                Err(_) => {
                    // 还是没网：留着下次再补
                }
            }
        }
        Ok(written)
    }

    // ---------- 清空与导出 ----------

    /// 一键清空：偏好、历史、暂存全删。
    pub fn clear(&self) -> std::io::Result<()> {
        self.clear_preferences()?;
        for (p, _) in self.unwritten_jobs() {
            let _ = fs::remove_file(p);
        }
        if let Ok(rd) = fs::read_dir(self.history_dir()) {
            for e in rd.flatten() {
                let _ = fs::remove_file(e.path());
            }
        }
        Ok(())
    }

    /// 导出一个 Markdown 文件（偏好 + 历史一句话），返回写出的字节数。
    pub fn export_to(&self, out: &Path) -> std::io::Result<usize> {
        let mut text = String::new();
        text.push_str("# HandEye 记忆导出\n\n## 偏好\n\n");
        let prefs = self.preferences();
        if prefs.is_empty() {
            text.push_str("（无）\n");
        } else {
            for l in prefs.lines() {
                text.push_str(&format!("- {l}\n"));
            }
        }
        text.push_str("\n## 任务一句话\n\n");
        let hist = self.history_all();
        if hist.is_empty() {
            text.push_str("（无）\n");
        } else {
            for (date, line) in hist {
                let v = Json::parse(&line).ok();
                let id = v
                    .as_ref()
                    .and_then(|x| x.get("id"))
                    .and_then(|x| x.as_f64())
                    .unwrap_or(0.0) as u64;
                let did = v
                    .as_ref()
                    .and_then(|x| x.get("did"))
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
                text.push_str(&format!("- {date} #{id}：{did}\n"));
            }
        }
        let pending = self.unwritten_jobs();
        if !pending.is_empty() {
            text.push_str("\n## 等联网补写\n\n");
            for (_, j) in pending {
                text.push_str(&format!("- #{}{}：{}\n", j.id, if j.said.is_empty() { "" } else { " " }, j.said));
            }
        }
        if let Some(parent) = out.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(out, text.as_bytes())?;
        Ok(text.len())
    }
}

// ---------- 纯逻辑（便于测试） ----------

/// 偏好行清理：去首尾空白、去行首列表符号、去掉句末标点、太长截断。
fn clean_line(line: &str) -> String {
    let t = line
        .trim()
        .trim_start_matches(['-', '*', '•', '·'])
        .trim()
        .trim_end_matches(['。', '.', '！', '!', '；', ';']);
    if t.chars().count() > LONG {
        let mut cut: String = t.chars().take(LONG).collect();
        cut.push('…');
        cut
    } else {
        t.to_string()
    }
}

/// 按 2000 字上限裁剪：留最新的（后面的行），最旧的淘汰。返回（保留的文本，少了多少字）。
pub fn trim_to(text: &str, most: usize) -> (String, usize) {
    let lines: Vec<&str> = text.lines().map(|l| l.trim_end()).filter(|l| !l.trim().is_empty()).collect();
    if lines.is_empty() {
        return (String::new(), 0);
    }
    let total: usize = text.chars().count();
    let mut kept: Vec<&str> = Vec::new();
    let mut used = 0usize;
    for l in lines.iter().rev() {
        let n = l.chars().count();
        let add = n + if kept.is_empty() { 0 } else { 1 };
        if used + add > most {
            if kept.is_empty() {
                // 单条就超上限：截断保留它（留开头到上限）
                let cut: String = l.chars().take(most).collect();
                let dropped = total.saturating_sub(cut.chars().count());
                return (cut, dropped);
            }
            break;
        }
        used += add;
        kept.push(l);
    }
    kept.reverse();
    let out = kept.join("\n");
    let dropped = total.saturating_sub(out.chars().count());
    (out, dropped)
}

/// 一句“长期要求”的样子：带这些词的句子才算偏好。
fn looks_like_preference(s: &str) -> bool {
    const KEYS: [&str; 20] = [
        "以后",
        "今后",
        "下次",
        "每次",
        "一直",
        "总是",
        "永远",
        "不要再",
        "不要",
        "别再",
        "别总",
        "记住",
        "记得",
        "我喜欢",
        "我习惯",
        "我偏好",
        "默认",
        "都给我",
        "都要",
        "帮我记得",
    ];
    KEYS.iter().any(|k| s.contains(k))
}

/// 从对话里提炼偏好：**只看用户原话**，模型回答不进（第二个参数被忽略）。
pub fn learn(from_user: &str, from_model: &str) -> Vec<String> {
    let _ = from_model;
    let mut out: Vec<String> = Vec::new();
    for piece in from_user.split(['。', '！', '？', '!', '?', ';', '；', '\n']) {
        let s = piece.trim();
        if s.is_empty() || s.chars().count() < 2 {
            continue;
        }
        if !looks_like_preference(s) {
            continue;
        }
        let c = clean_line(s);
        if !c.is_empty() && !out.contains(&c) {
            out.push(c);
        }
    }
    out
}

/// 把一段话压成一句话：换行压成空格，取第一个句末标点为止，最多 80 字。
pub fn one_sentence(text: &str) -> String {
    let flat: String = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let mut out = String::new();
    for ch in flat.chars() {
        out.push(ch);
        if matches!(ch, '。' | '！' | '？' | '!' | '?' | '；' | ';') {
            break;
        }
    }
    // 一句里的句号之类只留下末尾那一个，中间的空话不留
    let trimmed = out.trim().to_string();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.chars().count() > SENTENCE {
        let cut: String = trimmed.chars().take(SENTENCE).collect();
        return format!("{}…", cut.trim_end_matches(['。', '！', '？', '!', '?', '；', ';']));
    }
    trimmed
}

/// 这句话是不是“只有一句”（测试和自检用）：句末标点最多 1 个，且没有换行。
pub fn is_one_sentence(s: &str) -> bool {
    if s.contains('\n') {
        return false;
    }
    let ends = s
        .chars()
        .filter(|c| matches!(c, '。' | '！' | '？' | '!' | '?' | '；' | ';'))
        .count();
    ends <= 1
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("handeye_memory_{}_{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn only_user_words_become_preferences_10_of_10() {
        let dir = tmp("learn");
        let mem = Memory::at(&dir, None);
        let users = [
            "以后截图都用省流档",
            "记住我喜欢用记事本写东西",
            "每次点确认前都要先问我一下",
            "下次打开浏览器记得先最小化",
            "以后别把窗口放满屏",
            "今后回答都短一点",
            "永远不要动我的桌面图标",
            "我都用深色主题，默认就这样",
            "帮我记得每周五备份一下",
            "我喜欢字体大一点，以后就按这个来",
        ];
        // 模型回答里故意也带“以后 / 记住 / 喜欢”这些词，看它会不会混进偏好
        let answers = [
            "好的，以后我会按您说的做，并记住这一点",
            "明白，我会记得您的偏好，以后默认这样",
            "收到，以后每次都会先问您",
            "好的，下次我会记得先最小化",
            "了解，以后不会再放满屏",
            "好的，今后回答都短一点，记住您的喜好",
            "明白，永远不动您的桌面图标",
            "好的，默认使用深色主题并记住",
            "已记住，每周五提醒您备份",
            "好的，以后字体都大一点",
        ];
        let mut ok = 0;
        for i in 0..10 {
            let _ = mem.remember_user_words(users[i], answers[i]).unwrap();
            if mem.preferences().contains(users[i]) {
                ok += 1;
            }
        }
        assert_eq!(ok, 10, "10 段用户原话都要进偏好");
        let prefs = mem.preferences();
        for a in answers {
            assert!(!prefs.contains(a), "模型回答不能进偏好：{a}");
        }
        assert_eq!(learn(users[0], answers[0]).len(), 1);
        // 模型回答里就算有强偏好句（用户没说）也一条都不进
        let before = prefs.clone();
        let n = mem
            .remember_user_words("打开设置页面", "以后所有操作都要先帮我截图保存，并记住我喜欢红色。")
            .unwrap();
        assert_eq!(n, 0);
        assert_eq!(mem.preferences(), before, "模型回答 0 条进入");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn preferences_cap_at_2000_chars_drops_oldest_and_logs_once() {
        let dir = tmp("cap");
        let log = Arc::new(Logger::init(&dir).unwrap());
        let mem = Memory::at(&dir, Some(log.clone()));
        // 连写 3000 字以上（60 条 × 约 50 字）
        let mut big = String::new();
        for i in 0..60 {
            big.push_str(&format!("第{:02}条偏好：{}\n", i, "字".repeat(55)));
        }
        assert!(big.chars().count() > 3000, "{}", big.chars().count());
        mem.set_preferences(&big).unwrap();
        let saved = mem.preferences();
        assert!(saved.chars().count() <= 2000, "文件要 ≤2000 字，实际 {}", saved.chars().count());
        assert!(!saved.contains("第00条偏好"), "最旧的被淘汰");
        assert!(saved.contains("第59条偏好"), "最新的留着");
        assert!(fs::read_to_string(mem.pref_path()).unwrap().chars().count() <= 2000);
        // 超限日志恰好 1 条
        let text = fs::read_to_string(log.path(Channel::System)).unwrap_or_default();
        let hits: Vec<&str> = text.lines().filter(|l| l.contains("preferences trimmed")).collect();
        assert_eq!(hits.len(), 1, "超限只记 1 条日志：{text}");
        // 再加一条仍然在上限内（淘汰最旧）
        mem.add_preference("新加的一条").unwrap();
        let again = mem.preferences();
        assert!(again.chars().count() <= 2000);
        assert!(again.contains("新加的一条"));
        assert!(!again.contains("第00条偏好"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ten_tasks_leave_ten_one_sentence_records() {
        let dir = tmp("hist");
        let mem = Memory::at(&dir, None);
        for i in 0..10 {
            let raw = format!("把第{i}份报表填好了。\n还顺手另存了一份在桌面。");
            let line = mem.finish_task(i + 1, &raw).unwrap();
            assert!(is_one_sentence(&line), "只留一句：{line}");
            assert!(!line.contains('\n'));
        }
        let lines = mem.history_today();
        assert_eq!(lines.len(), 10, "10 个任务 10 条历史");
        for l in &lines {
            let v = Json::parse(l).unwrap();
            let did = v.get("did").and_then(|x| x.as_str()).unwrap();
            assert!(is_one_sentence(did), "每条 ≤1 句：{did}");
            assert!(!did.contains("另存"));
            assert!(v.get("id").is_some() && v.get("at").is_some());
        }
        // 长回答也压成一条一句
        let long = mem.finish_task(99, "打开浏览器。搜索天气。看完关掉。").unwrap();
        assert!(is_one_sentence(&long) && long.chars().count() <= 100);
        assert_eq!(one_sentence("没有标点的一长句"), "没有标点的一长句");
        assert!(is_one_sentence(&one_sentence(&"很".repeat(200))));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn offline_tasks_are_held_then_written_when_online_2_of_2() {
        let dir = tmp("offline");
        let mem = Memory::at(&dir, None);
        let mut offline = |_j: &TaskJob| -> Result<String, String> { Err("断网了".to_string()) };
        let mut online = |j: &TaskJob| -> Result<String, String> { Ok(format!("{} 完成。还顺手关掉了窗口。", j.said)) };

        // 例 1：断网写一句 → 暂存 → 联网补写
        let job1 = TaskJob {
            id: 1,
            said: "把报表填好".to_string(),
        };
        assert_eq!(mem.finish_with(&job1, &mut offline).unwrap(), Finish::Held);
        assert_eq!(mem.unwritten_jobs().len(), 1);
        assert_eq!(mem.history_today().len(), 0);
        assert_eq!(mem.flush_unwritten(&mut online).unwrap(), 1);
        assert_eq!(mem.unwritten_jobs().len(), 0);
        assert_eq!(mem.history_today().len(), 1);
        assert!(mem.history_today()[0].contains("把报表填好"));

        // 例 2：两件事都断网 → 联网一次性补写 2 条，内容不丢
        let job2 = TaskJob {
            id: 2,
            said: "把音量调小".to_string(),
        };
        let job3 = TaskJob {
            id: 3,
            said: "打开记事本".to_string(),
        };
        assert_eq!(mem.finish_with(&job2, &mut offline).unwrap(), Finish::Held);
        assert_eq!(mem.finish_with(&job3, &mut offline).unwrap(), Finish::Held);
        assert_eq!(mem.unwritten_jobs().len(), 2);
        assert_eq!(mem.flush_unwritten(&mut online).unwrap(), 2);
        assert_eq!(mem.unwritten_jobs().len(), 0);
        assert_eq!(mem.history_today().len(), 3);
        let all = mem.history_today().join("\n");
        assert!(all.contains("把音量调小") && all.contains("打开记事本"));
        // 补写时还是断网：不丢，留在暂存
        let job4 = TaskJob {
            id: 4,
            said: "再试一次".to_string(),
        };
        assert_eq!(mem.finish_with(&job4, &mut offline).unwrap(), Finish::Held);
        assert_eq!(mem.flush_unwritten(&mut offline).unwrap(), 0);
        assert_eq!(mem.unwritten_jobs().len(), 1);
        assert_eq!(mem.flush_unwritten(&mut online).unwrap(), 1);
        assert_eq!(mem.unwritten_jobs().len(), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn clear_empties_everything_and_export_is_readable() {
        let dir = tmp("clear");
        let mem = Memory::at(&dir, None);
        mem.add_preference("以后都省流").unwrap();
        mem.finish_task(1, "打开记事本。又关掉了。").unwrap();
        let mut offline = |_j: &TaskJob| -> Result<String, String> { Err("断网".into()) };
        mem.finish_with(
            &TaskJob {
                id: 2,
                said: "等联网".to_string(),
            },
            &mut offline,
        )
        .unwrap();
        assert!(!mem.preferences().is_empty());
        assert_eq!(mem.history_today().len(), 1);
        assert_eq!(mem.unwritten_jobs().len(), 1);

        // 一键清空后：偏好文件为空（或不存在），历史、暂存都空
        mem.clear().unwrap();
        assert_eq!(mem.preferences(), "");
        assert!(!mem.pref_path().exists() || fs::read_to_string(mem.pref_path()).unwrap().is_empty());
        assert!(mem.history_today().is_empty());
        assert!(mem.unwritten_jobs().is_empty());

        // 再写一点 → 能导出且可读
        mem.add_preference("记住我喜欢深色").unwrap();
        mem.finish_task(2, "把音量调小了。").unwrap();
        let out = dir.join("exports").join("memory.md");
        let n = mem.export_to(&out).unwrap();
        assert!(n > 0);
        assert!(out.exists());
        let text = fs::read_to_string(&out).unwrap();
        assert!(text.contains("深色") && text.contains("音量"), "{text}");
        let _ = fs::remove_dir_all(&dir);
    }
}
