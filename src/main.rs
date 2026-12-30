mod logging;

use logging::{Channel, Logger, MAX_FILE_BYTES};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

fn selftest(base: &Path) -> i32 {
    let root = base.join("handeye_selftest_logs");
    let _ = fs::remove_dir_all(&root);
    for ch in Channel::ALL {
        if !logging::registered(ch.file_name()) {
            println!("SELFTEST_FAIL unregistered channel={}", ch.name());
            return 1;
        }
    }
    let logger = match Logger::init(&root) {
        Ok(l) => l,
        Err(e) => {
            println!("SELFTEST_FAIL init={}", e);
            return 1;
        }
    };
    let pad = "x".repeat(200);
    for i in 0..1200 {
        let msg = format!("tick={} detail={}", i, pad);
        if logger.log(Channel::System, &msg).is_err() {
            println!("SELFTEST_FAIL write_system at={}", i);
            return 1;
        }
    }
    logger
        .log(Channel::Operation, "click target=button token=SECRET123456")
        .expect("operation log");
    logger
        .log(Channel::Ai, "request model=local Authorization: Bearer abcdef123456")
        .expect("ai log");

    let system_path = logger.path(Channel::System);
    let rotated1 = PathBuf::from(format!("{}.1", system_path.display()));
    let size = fs::metadata(&system_path).map(|m| m.len()).unwrap_or(u64::MAX);
    if size > MAX_FILE_BYTES || !rotated1.is_file() {
        println!("SELFTEST_FAIL rotate size={} rotated={}", size, rotated1.is_file());
        return 1;
    }

    let op_text = fs::read_to_string(logger.path(Channel::Operation)).unwrap_or_default();
    if !op_text.contains("[REDACTED]") || op_text.contains("SECRET123456") {
        println!("SELFTEST_FAIL desensitize operation");
        return 1;
    }
    let ai_text = fs::read_to_string(logger.path(Channel::Ai)).unwrap_or_default();
    if !ai_text.contains("[REDACTED]") || ai_text.contains("abcdef123456") {
        println!("SELFTEST_FAIL desensitize ai");
        return 1;
    }

    let export_dir = root.join("diagnostic_export");
    let exported = logger.export(&export_dir).unwrap_or(0);
    if exported < 3 {
        println!("SELFTEST_FAIL export count={}", exported);
        return 1;
    }
    let mut files = Vec::new();
    if let Ok(rd) = fs::read_dir(&export_dir) {
        for e in rd.flatten() {
            files.push(e.file_name().to_string_lossy().to_string());
        }
    }
    files.sort();
    println!(
        "SELFTEST_OK rotations_present=true last_size={} exported={} files={}",
        size,
        exported,
        files.join(",")
    );
    0
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.iter().any(|a| a == "--selftest") {
        let base = env::temp_dir();
        std::process::exit(selftest(&base));
    }
    let root = env::var("HANDEYE_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|_| env::current_dir().unwrap_or_default());
    let logger = Logger::init(&root).expect("init logger");
    logger
        .log(Channel::System, "startup display=0.0.1 build=1")
        .expect("system log");
    logger
        .log(Channel::Operation, "session entered")
        .expect("operation log");
    logger.log(Channel::Ai, "ai flow idle").expect("ai log");
    println!("HandEye 0.0.1 (build 1)");
}
