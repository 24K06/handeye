//! snaps.rs — T-029 诊断快照（学 SayHand `snaps.rs` 的做法自研，不抄代码）。
//!
//! 事后想知道「模型当时看到什么、为什么放弃」时留的证据图：
//!   * **默认关**：关着的时候一张都不写，连 `pictures` 目录都不建；
//!   * 打开后：留「模型当时看到的那张（asked）」与「放弃时的现在（now）」，以及原因
//!     （voided 改口作废 / blocked 高危被拦 / early 看太早）；
//!   * 每张缩到高 ≤540、JPEG 质量 70，超 120KB 再降质量或缩小，直到 ≤120KB；
//!   * 最多留 N 张（默认 20，可配）：每写完一张按时间删最旧的，只删本模块自己命名的文件；
//!   * 每张配 1 条记录，追加到日志目录的 `pictures.jsonl`（时间 / 关联 run / 原因 / 文件名），
//!     无凭证、无语音原文；
//!   * 写盘放在后台线程，队列最多积压 4 张；来不及就丢并返回 false，绝不拖慢主流程。

#![allow(dead_code)]

use crate::capture::Frame;
use crate::frame::downsample;
use crate::frame_history::encode_jpeg;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// 快照目录（在日志目录下）。
pub const FOLDER: &str = "pictures";
/// 每张配的记录文件（在日志目录下）。
pub const RECORDS: &str = "pictures.jsonl";
/// 快照高度上限。
pub const HEIGHT: u32 = 540;
/// JPEG 质量。
pub const QUALITY: u8 = 70;
/// 单张大小上限（120KB）。
pub const MAX_BYTES: usize = 120 * 1024;
/// 默认最多留这么多张。
pub const MOST: usize = 20;
/// 后台最多排队等这么多张。
pub const WAITING: usize = 4;

/// 为什么留这张。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// 模型的话被改口作废。
    Voided,
    /// 高危动作被拦下。
    Blocked,
    /// 看屏幕看太早。
    Early,
}

impl Why {
    pub const ALL: [Why; 3] = [Why::Voided, Why::Blocked, Why::Early];

    pub fn key(self) -> &'static str {
        match self {
            Why::Voided => "voided",
            Why::Blocked => "blocked",
            Why::Early => "early",
        }
    }
}

struct Job {
    name: String,
    run: u64,
    why: &'static str,
    at: String,
    frame: Arc<Frame>,
}

pub struct Snaps {
    out: Option<SyncSender<Job>>,
    stem: String,
    count: u32,
    log_dir: PathBuf,
    most: usize,
}

impl Snaps {
    /// 建一个快照器：`on` 为 false 时什么都不做；`most` 为最多留几张（0 = 不限）。
    pub fn start(log_dir: &Path, on: bool, most: usize) -> Self {
        let stamp: String = crate::ledger::now_stamp().chars().filter(|c| c.is_ascii_digit()).collect();
        let stem = format!("pic-{}-{}", if stamp.len() == 14 { stamp } else { "00000000000000".into() }, std::process::id());
        let out = on.then(|| {
            let (tx, rx) = sync_channel::<Job>(WAITING);
            let dir = log_dir.join(FOLDER);
            let records = log_dir.join(RECORDS);
            std::thread::spawn(move || {
                let _ = fs::create_dir_all(&dir);
                for job in rx {
                    let small = if job.frame.height > HEIGHT {
                        let k = HEIGHT as f64 / job.frame.height as f64;
                        let tw = ((job.frame.width as f64 * k).round() as u32).max(1);
                        Some(downsample(&job.frame, tw, HEIGHT))
                    } else {
                        None
                    };
                    let base: &Frame = small.as_ref().unwrap_or(&job.frame);
                    let Some(jpeg) = shrink_to_fit(base, QUALITY, MAX_BYTES) else { continue };
                    if fs::write(dir.join(&job.name), &jpeg).is_err() {
                        continue;
                    }
                    if most > 0 {
                        trim(&dir, most);
                    }
                    let line = format!(
                        "{{\"at\":\"{}\",\"run\":{},\"why\":\"{}\",\"file\":\"{}\",\"bytes\":{}}}\n",
                        job.at, job.run, job.why, job.name, jpeg.len()
                    );
                    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&records) {
                        let _ = f.write_all(line.as_bytes());
                    }
                }
            });
            tx
        });
        Self {
            out,
            stem,
            count: 0,
            log_dir: log_dir.to_path_buf(),
            most,
        }
    }

    /// 是不是开着。
    pub fn is_on(&self) -> bool {
        self.out.is_some()
    }

    /// 留一张：`run` 关联的任务编号，`why` 原因，`which` 哪张（asked 模型当时看到的 / now 放弃时的现在）。
    /// 返回 true 表示已交给后台写盘；关着、没图、队列满了都返回 false。
    pub fn keep(&mut self, run: u64, why: Why, which: &str, frame: Option<Arc<Frame>>) -> bool {
        let Some(out) = &self.out else { return false };
        let Some(frame) = frame else { return false };
        self.count += 1;
        let name = format!("{}-{}-{}-{}.jpg", self.stem, self.count, why.key(), clean_word(which));
        let job = Job {
            name,
            run,
            why: why.key(),
            at: crate::ledger::now_stamp(),
            frame,
        };
        out.try_send(job).is_ok()
    }

    /// 最多留几张（0 = 不限）。
    pub fn most(&self) -> usize {
        self.most
    }

    /// 日志目录。
    pub fn log_dir(&self) -> &Path {
        &self.log_dir
    }
}

/// 只留小写字母（文件名里用的词）。
fn clean_word(s: &str) -> String {
    let out: String = s.chars().filter(|c| c.is_ascii_lowercase()).collect();
    if out.is_empty() {
        "shot".to_string()
    } else {
        out
    }
}

/// `pic-20261231190000-4711-3-voided-asked.jpg`：本模块自己起的名字才认（别的文件一律不碰）。
pub fn is_ours(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("pic-").and_then(|n| n.strip_suffix(".jpg")) else { return false };
    let parts: Vec<&str> = rest.split('-').collect();
    if parts.len() != 5 {
        return false;
    }
    let digits = |s: &str, n: usize| (if n == 0 { !s.is_empty() } else { s.len() == n }) && s.bytes().all(|b| b.is_ascii_digit());
    let word = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_lowercase());
    digits(parts[0], 14) && digits(parts[1], 0) && digits(parts[2], 0) && word(parts[3]) && word(parts[4])
}

/// 快照目录。
pub fn pictures_dir(log_dir: &Path) -> PathBuf {
    log_dir.join(FOLDER)
}

/// 记录文件。
pub fn records_path(log_dir: &Path) -> PathBuf {
    log_dir.join(RECORDS)
}

/// 现在留着多少张（只数本模块的文件）。
pub fn count(log_dir: &Path) -> usize {
    count_in(&pictures_dir(log_dir))
}

fn count_in(dir: &Path) -> usize {
    let Ok(all) = fs::read_dir(dir) else { return 0 };
    all.flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter(|e| e.file_name().to_str().is_some_and(is_ours))
        .count()
}

/// 读记录（每张 1 条）。
pub fn record_lines(log_dir: &Path) -> Vec<String> {
    fs::read_to_string(records_path(log_dir))
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(str::to_string)
        .collect()
}

/// 超过 `most` 张就删最旧的（按修改时间，其次按文件名里的序号）。
fn trim(dir: &Path, most: usize) {
    let Ok(all) = fs::read_dir(dir) else { return };
    let mut mine: Vec<(SystemTime, String, PathBuf)> = all
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter_map(|e| {
            let name = e.file_name().to_str()?.to_string();
            if !is_ours(&name) {
                return None;
            }
            let at = e.metadata().ok()?.modified().unwrap_or(UNIX_EPOCH);
            Some((at, name, e.path()))
        })
        .collect();
    if mine.len() <= most {
        return;
    }
    mine.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
    let drop_n = mine.len() - most;
    for (_, _, path) in mine.into_iter().take(drop_n) {
        let _ = fs::remove_file(path);
    }
}

/// 编到 ≤`max` 字节：先逐级降质量（70 → 60 … 30），还超就把尺寸缩 0.75 倍再来。
pub fn shrink_to_fit(f: &Frame, quality: u8, max: usize) -> Option<Vec<u8>> {
    let mut cur = f.clone();
    let top = quality.clamp(1, 100);
    loop {
        let mut q = top;
        loop {
            let bytes = encode_jpeg(&cur, q)?;
            if bytes.len() <= max {
                return Some(bytes);
            }
            if q <= 30 {
                break;
            }
            q = q.saturating_sub(10).max(30);
        }
        if cur.width <= 160 || cur.height <= 90 {
            return encode_jpeg(&cur, 20);
        }
        let tw = ((cur.width as f64 * 0.75) as u32).max(1);
        let th = ((cur.height as f64 * 0.75) as u32).max(1);
        cur = downsample(&cur, tw, th);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::BackendKind;
    use std::time::Duration;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("handeye_snaps_{}_{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 平滑的一帧（纯色，JPEG 很小）。
    fn flat(w: u32, h: u32) -> Arc<Frame> {
        Arc::new(Frame::new(w, h, 0, 0, vec![120u8; (w * h * 4) as usize], 0, BackendKind::Fake))
    }

    /// 噪声一帧（JPEG 很大，逼它降质量/缩小）。
    fn noisy(w: u32, h: u32) -> Arc<Frame> {
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        let mut x: u32 = 0x1234_5678;
        for px in bgra.chunks_mut(4) {
            x = x.wrapping_mul(1664525).wrapping_add(1013904223);
            px[0] = (x >> 24) as u8;
            px[1] = (x >> 16) as u8;
            px[2] = (x >> 8) as u8;
            px[3] = 255;
        }
        Arc::new(Frame::new(w, h, 0, 0, bgra, 0, BackendKind::Fake))
    }

    fn wait_records(dir: &Path, n: usize) {
        for _ in 0..500 {
            if record_lines(dir).len() >= n {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("records never reached {n}");
    }

    #[test]
    fn default_off_ten_tasks_leave_zero_pictures() {
        let dir = tmp("off");
        let mut snaps = Snaps::start(&dir, false, MOST);
        assert!(!snaps.is_on());
        for run in 1..=10u64 {
            assert!(!snaps.keep(run, Why::Voided, "asked", Some(flat(320, 180))));
            assert!(!snaps.keep(run, Why::Blocked, "now", Some(flat(320, 180))));
        }
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(count(&dir), 0);
        assert!(!pictures_dir(&dir).exists(), "关着时连 pictures 目录都不该建");
        assert!(!records_path(&dir).exists());
    }

    #[test]
    fn twenty_keeps_never_exceed_limit_10_of_10() {
        let dir = tmp("limit");
        let most = 5usize;
        let mut snaps = Snaps::start(&dir, true, most);
        assert!(snaps.is_on());
        let mut sent = 0usize;
        let mut ok = 0usize;
        for round in 1..=10u64 {
            for k in 0..3u32 {
                let w = if k % 2 == 0 { "asked" } else { "now" };
                let why = Why::ALL[(k as usize) % 3];
                assert!(snaps.keep(round, why, w, Some(flat(160, 90))));
                sent += 1;
            }
            wait_records(&dir, sent);
            let now = count(&dir);
            if now <= most && now == sent.min(most) {
                ok += 1;
            }
        }
        assert_eq!(ok, 10, "10 轮每次都不越界且满额保留");
        assert_eq!(record_lines(&dir).len(), sent, "每张配 1 条记录");
    }

    #[test]
    fn each_picture_fits_height_and_bytes_and_carries_one_record() {
        let dir = tmp("fit");
        let mut snaps = Snaps::start(&dir, true, MOST);
        assert!(snaps.keep(7, Why::Voided, "asked", Some(noisy(1920, 1080))));
        assert!(snaps.keep(7, Why::Blocked, "now", Some(flat(1920, 1080))));
        wait_records(&dir, 2);
        // 等两张都落盘
        for _ in 0..500 {
            if count(&dir) == 2 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let dir_pics = pictures_dir(&dir);
        let mut names: Vec<String> = fs::read_dir(&dir_pics)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names.len(), 2);
        for name in &names {
            assert!(is_ours(name), "{name}");
            let bytes = fs::read(dir_pics.join(name)).unwrap();
            assert!(bytes.starts_with(&[0xff, 0xd8]), "JPEG 头");
            assert!(bytes.len() <= MAX_BYTES, "{name} 大小 {}", bytes.len());
            // 高 ≤540：从 JPEG 的 SOF 段读出高度
            let (_, h) = jpeg_size(&bytes).expect("JPEG 尺寸");
            assert!(h <= HEIGHT as u16, "{name} 高 {h}");
        }
        // 每张 1 条记录：时间 / 关联 run / 原因 / 文件名，无凭证无语音原文
        let lines = record_lines(&dir);
        assert_eq!(lines.len(), 2);
        for (line, name) in lines.iter().zip(names.iter()) {
            assert!(line.contains("\"run\":7"), "{line}");
            assert!(line.contains("\"at\":\"20"), "{line}");
            assert!(line.contains("\"why\":\"voided\"") || line.contains("\"why\":\"blocked\""), "{line}");
            assert!(line.contains(&format!("\"file\":\"{name}\"")), "{line}");
            assert!(!line.contains("sk-"), "不能有凭证形状：{line}");
            assert!(!line.contains("语音"), "不能有语音原文：{line}");
        }
        let all = fs::read_to_string(records_path(&dir)).unwrap();
        assert!(!all.contains("sk-"));
    }

    #[test]
    fn foreign_files_left_alone_and_oldest_ours_removed() {
        let dir = tmp("trim");
        let pics = pictures_dir(&dir);
        fs::create_dir_all(&pics).unwrap();
        fs::write(pics.join("holiday.jpg"), vec![9u8; 5000]).unwrap();
        // 三张旧快照（时间往前挪），一张比一张老
        for (i, days) in [(1u32, 3u64), (2, 5), (3, 8)] {
            let p = pics.join(format!("pic-20260101000000-1-{i}-early-asked.jpg"));
            fs::write(&p, vec![1u8; 100]).unwrap();
            let old = SystemTime::now() - Duration::from_secs(days * 86_400);
            let f = OpenOptions::new().write(true).open(&p).unwrap();
            f.set_modified(old).unwrap();
        }
        let mut snaps = Snaps::start(&dir, true, 4);
        assert!(snaps.keep(1, Why::Voided, "asked", Some(flat(160, 90))));
        wait_records(&dir, 1);
        // 现在总共 3 旧 + 1 新 = 4 张，正好上限
        assert_eq!(count(&dir), 4);
        assert!(pics.join("holiday.jpg").exists(), "别人的文件不能动");
        // 再来一张 → 最旧的（8 天前那张）被删
        assert!(snaps.keep(2, Why::Voided, "asked", Some(flat(160, 90))));
        wait_records(&dir, 2);
        assert_eq!(count(&dir), 4);
        assert!(!pics.join("pic-20260101000000-1-3-early-asked.jpg").exists(), "最旧的被删");
        assert!(pics.join("pic-20260101000000-1-2-early-asked.jpg").exists());
        assert!(pics.join("holiday.jpg").exists());
    }

    #[test]
    fn only_our_pictures_are_recognised() {
        assert!(is_ours("pic-20261231190000-4711-12-blocked-now.jpg"));
        for bad in [
            "pic-1.jpg",
            "pic-20261231190000-4711-12-blocked.jpg",
            "pic-20261231190000-4711-12-Blocked-now.jpg",
            "my-pic-20261231190000-4711-12-blocked-now.jpg",
            "pic-20261231190000-4711-12-blocked-now.png",
            "pic-20261231190000--12-blocked-now.jpg",
            "pic-2026123119000-4711-12-blocked-now.jpg",
        ] {
            assert!(!is_ours(bad), "{bad}");
        }
    }

    /// 从 JPEG 的 SOF 段读宽高。
    fn jpeg_size(b: &[u8]) -> Option<(u16, u16)> {
        let mut i = 2usize;
        while i + 4 <= b.len() {
            if b[i] != 0xff {
                i += 1;
                continue;
            }
            let mark = b[i + 1];
            if mark == 0xd8 || mark == 0x01 || (0xd0..=0xd7).contains(&mark) {
                i += 2;
                continue;
            }
            let len = u16::from_be_bytes([b[i + 2], b[i + 3]]) as usize;
            if (0xc0..=0xc3).contains(&mark) && i + 9 <= b.len() {
                let h = u16::from_be_bytes([b[i + 5], b[i + 6]]);
                let w = u16::from_be_bytes([b[i + 7], b[i + 8]]);
                return Some((w, h));
            }
            i += 2 + len;
        }
        None
    }
}
