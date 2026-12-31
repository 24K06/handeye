//! update.rs — 应用内更新（T-014 B）。
//!
//! 只做一件事：主程序读取发布仓可直读的 `update.json`，内部号只增不减地比对，
//! 有新版本就下载、校验字节数与 SHA-256、核对签名身份（与当前运行程序同一签发者），
//! 然后交给独立的替换步骤完成覆盖并重启（程序不能覆盖正在运行的自己）。
//!
//! 规则：
//!   * 清单与下载地址必须落在白名单前缀内（默认发布仓），http 一律拒绝；
//!   * 内部号相等或更小一律视为“已是最新”，绝不降级、绝不覆盖已发号；
//!   * 校验不通过不落盘、不安装，只在日志里记一条事实（不含内容、不含凭证）；
//!   * 清单里不放任何密钥，下载地址指向的单包是正式签名单包。

#![allow(dead_code)]

use std::path::{Path, PathBuf};

/// 当前显示版与内部号（与 version.json 保持一致）。
pub const CURRENT_DISPLAY: &str = "0.0.1";
pub const CURRENT_BUILD: u32 = 1;

/// 默认清单地址：发布仓可直读处。
pub const DEFAULT_MANIFEST_URL: &str = "https://gitee.com/quartz-lab/B3/raw/master/update.json";
/// 默认白名单前缀：清单与单包都必须以它开头。
pub const ALLOWED_PREFIX: &str = "https://gitee.com/quartz-lab/B3/";

#[derive(Clone, Debug, PartialEq)]
pub struct Manifest {
    pub format: u32,
    pub version: String,
    pub build: u32,
    pub url: String,
    pub sha256: String,
    pub size: u64,
    pub notes: String,
    pub published_at: String,
}

#[derive(Debug, PartialEq)]
pub enum UpdateError {
    BadManifest(String),
    NotAllowed(String),
    Network(String),
    SizeMismatch { expect: u64, got: u64 },
    ShaMismatch { expect: String, got: String },
    Io(String),
    Signature(String),
}

impl std::fmt::Display for UpdateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UpdateError::BadManifest(s) => write!(f, "清单不合格：{}", s),
            UpdateError::NotAllowed(s) => write!(f, "地址不在白名单：{}", s),
            UpdateError::Network(s) => write!(f, "网络失败：{}", s),
            UpdateError::SizeMismatch { expect, got } => {
                write!(f, "字节数不符：清单 {} / 实得 {}", expect, got)
            }
            UpdateError::ShaMismatch { expect, got } => {
                write!(f, "SHA-256 不符：清单 {} / 实得 {}", expect, got)
            }
            UpdateError::Io(s) => write!(f, "读写失败：{}", s),
            UpdateError::Signature(s) => write!(f, "签名身份不符：{}", s),
        }
    }
}

// ---------- 白名单 ----------

/// 运行时用 `HANDEYE_UPDATE_ALLOW`（逗号分隔）追加的前缀，只用于本地自测；正式发版不设。
pub fn env_prefixes() -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(v) = std::env::var("HANDEYE_UPDATE_ALLOW") {
        for p in v.split(',').map(|s| s.trim()).filter(|s| !s.is_empty()) {
            out.push(p.trim_end_matches('/').to_string() + "/");
        }
    }
    out
}

/// 允许的前缀：默认发布仓（必须 https），外加自测前缀。
pub fn allowed_prefixes() -> Vec<String> {
    let mut out = vec![ALLOWED_PREFIX.to_string()];
    out.extend(env_prefixes());
    out
}

pub fn url_allowed(url: &str) -> bool {
    if url.contains("..") {
        return false;
    }
    if url.starts_with("https://") {
        return allowed_prefixes().iter().any(|p| url.starts_with(p.as_str()));
    }
    // http 只放过本地自测显式追加的前缀
    env_prefixes().iter().any(|p| url.starts_with(p.as_str()))
}

// ---------- 清单 ----------

pub fn parse_manifest(text: &str) -> Result<Manifest, UpdateError> {
    let j = crate::wire::Json::parse(text).map_err(|e| UpdateError::BadManifest(e))?;
    let s = |k: &str| -> Result<String, UpdateError> {
        j.get(k)
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .ok_or_else(|| UpdateError::BadManifest(format!("缺字段 {}", k)))
    };
    let n = |k: &str| -> Result<f64, UpdateError> {
        j.get(k)
            .and_then(|v| v.as_f64())
            .ok_or_else(|| UpdateError::BadManifest(format!("缺字段 {}", k)))
    };
    let format = n("format")? as u32;
    if format != 1 {
        return Err(UpdateError::BadManifest(format!("格式版本不认识 {}", format)));
    }
    let version = s("version")?;
    let parts: Vec<&str> = version.split('.').collect();
    if parts.len() != 3 || parts.iter().any(|p| p.is_empty() || !p.chars().all(|c| c.is_ascii_digit())) {
        return Err(UpdateError::BadManifest(format!("版本号不是三段式 {}", version)));
    }
    let build_f = n("build")?;
    if !(build_f >= 1.0 && build_f <= u32::MAX as f64) {
        return Err(UpdateError::BadManifest("build 越界".to_string()));
    }
    let build = build_f as u32;
    let url = s("url")?;
    let sha256 = s("sha256")?.to_lowercase();
    if sha256.len() != 64 || !sha256.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(UpdateError::BadManifest("sha256 不是 64 位十六进制".to_string()));
    }
    let size_f = n("size")?;
    if !(size_f >= 1.0 && size_f <= (64.0 * 1024.0 * 1024.0)) {
        return Err(UpdateError::BadManifest("size 越界（应 ≤ 64MB）".to_string()));
    }
    let notes = j.get("notes").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let published_at = j.get("published_at").and_then(|v| v.as_str()).unwrap_or("").to_string();
    Ok(Manifest {
        format,
        version,
        build,
        url,
        sha256,
        size: size_f as u64,
        notes,
        published_at,
    })
}

/// 内部号只增不减：只有清单的内部号严格大于当前内部号才算有新版。
pub fn is_newer(current_build: u32, m: &Manifest) -> bool {
    m.build > current_build
}

// ---------- SHA-256 ----------

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// 系统 SHA-256（T-035：迁到 Windows CNG，旧自实现留作互验 `sha256_hex_soft`）。
pub fn sha256_hex(data: &[u8]) -> String {
    crate::wincrypt::sha256_hex(data)
}

/// 旧的自实现 SHA-256（只用于和系统接口互验，不再对外当唯一口径）。
pub(crate) fn sha256_hex_soft(data: &[u8]) -> String {
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let mut msg = data.to_vec();
    let bits = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bits.to_be_bytes());
    for chunk in msg.chunks(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([chunk[i * 4], chunk[i * 4 + 1], chunk[i * 4 + 2], chunk[i * 4 + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh) =
            (h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]);
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    let mut out = String::with_capacity(64);
    for v in h.iter() {
        out.push_str(&format!("{:08x}", v));
    }
    out
}

// ---------- 取数 ----------

pub trait Fetcher {
    fn get(&mut self, url: &str) -> Result<Vec<u8>, String>;
}

/// 用系统自带 curl.exe 取内容；只做 GET，不带任何凭证。
pub struct CurlFetcher {
    pub timeout_secs: u64,
}

impl Fetcher for CurlFetcher {
    fn get(&mut self, url: &str) -> Result<Vec<u8>, String> {
        let out = std::process::Command::new("curl")
            .args([
                "-sS",
                "-L",
                "--fail",
                "-X",
                "GET",
                "--max-time",
                &self.timeout_secs.to_string(),
                "--",
                url,
            ])
            .output()
            .map_err(|e| format!("spawn curl {e}"))?;
        if !out.status.success() {
            return Err(format!("curl exit {:?}", out.status.code()));
        }
        Ok(out.stdout)
    }
}

/// 离线测试用：按 URL 返回预置内容。
pub struct MockFetcher {
    pub pages: Vec<(String, Vec<u8>)>,
}

impl Fetcher for MockFetcher {
    fn get(&mut self, url: &str) -> Result<Vec<u8>, String> {
        self.pages
            .iter()
            .find(|(u, _)| u == url)
            .map(|(_, b)| b.clone())
            .ok_or_else(|| "no mock reply".to_string())
    }
}

// ---------- 检查与下载 ----------

#[derive(Debug, PartialEq)]
pub enum Check {
    UpToDate,
    Available(Manifest),
}

pub fn check<F: Fetcher>(f: &mut F, manifest_url: &str, current_build: u32) -> Result<Check, UpdateError> {
    if !url_allowed(manifest_url) {
        return Err(UpdateError::NotAllowed(manifest_url.to_string()));
    }
    let body = f.get(manifest_url).map_err(UpdateError::Network)?;
    let text = String::from_utf8(body).map_err(|_| UpdateError::BadManifest("不是 UTF-8".to_string()))?;
    let m = parse_manifest(&text)?;
    if !url_allowed(&m.url) {
        return Err(UpdateError::NotAllowed(m.url.clone()));
    }
    if is_newer(current_build, &m) {
        Ok(Check::Available(m))
    } else {
        Ok(Check::UpToDate)
    }
}

/// 先把字节数对齐，再算 SHA-256；任一不符都拒绝，不落盘。
pub fn verify_bytes(m: &Manifest, bytes: &[u8]) -> Result<(), UpdateError> {
    if bytes.len() as u64 != m.size {
        return Err(UpdateError::SizeMismatch {
            expect: m.size,
            got: bytes.len() as u64,
        });
    }
    let got = sha256_hex(bytes);
    if got != m.sha256 {
        return Err(UpdateError::ShaMismatch {
            expect: m.sha256.clone(),
            got,
        });
    }
    Ok(())
}

/// 下载并校验，通过后才写进 `dir/handeye-<显示版>.exe`；失败不留文件。
pub fn download<F: Fetcher>(f: &mut F, m: &Manifest, dir: &Path) -> Result<PathBuf, UpdateError> {
    if !url_allowed(&m.url) {
        return Err(UpdateError::NotAllowed(m.url.clone()));
    }
    let bytes = f.get(&m.url).map_err(UpdateError::Network)?;
    verify_bytes(m, &bytes)?;
    std::fs::create_dir_all(dir).map_err(|e| UpdateError::Io(e.to_string()))?;
    let dst = dir.join(format!("handeye-v{}.exe", m.version));
    let tmp = dir.join(format!("handeye-v{}.part", m.version));
    std::fs::write(&tmp, &bytes).map_err(|e| UpdateError::Io(e.to_string()))?;
    std::fs::rename(&tmp, &dst).map_err(|e| UpdateError::Io(e.to_string()))?;
    Ok(dst)
}

// ---------- 签名身份 ----------

/// 用系统自带 PowerShell 取签名状态与签发者（与仓库里的验签脚本同一口径）：
/// 状态必须是 Valid 或 UnknownError（自签根未装进受信任根时是这个），且指纹与当前程序一致。
#[cfg(windows)]
pub fn signer_of(path: &Path) -> Result<(String, String, String), String> {
    const RAW: &str = "$s = Get-AuthenticodeSignature -LiteralPath 'PATH'; if ($s.SignerCertificate) { 'S=' + $s.Status.ToString() + '|' + $s.SignerCertificate.Subject + '|' + $s.SignerCertificate.Thumbprint } else { 'NONE|' + $s.Status.ToString() }";
    let escaped = path.display().to_string().replace('\'', "''");
    let script = RAW.replace("PATH", &escaped);
    let out = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .output()
        .map_err(|e| format!("spawn powershell {e}"))?;
    if !out.status.success() {
        return Err("powershell 退出异常".to_string());
    }
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let mut it = text.split('|');
    let head = it.next().unwrap_or("").trim().to_string();
    if !head.starts_with("S=") {
        return Err(format!("未签名 {}", head));
    }
    let status = head.trim_start_matches("S=").to_string();
    let subject = it.next().unwrap_or("").trim().to_string();
    let thumb = it.next().unwrap_or("").trim().to_string();
    if subject.is_empty() || thumb.is_empty() {
        return Err(format!("签名信息不全 {}", status));
    }
    Ok((status, subject, thumb))
}

/// 升级包必须与当前程序同一签发者；任一为空或状态不对即拒绝。
#[cfg(windows)]
pub fn verify_same_signer(current: &Path, candidate: &Path) -> Result<String, UpdateError> {
    let (cs, _cs_sub, ct) = signer_of(current).map_err(UpdateError::Signature)?;
    let (ns, _ns_sub, nt) = signer_of(candidate).map_err(UpdateError::Signature)?;
    if cs != "Valid" && cs != "UnknownError" {
        return Err(UpdateError::Signature(format!("当前程序签名状态 {}", cs)));
    }
    if ns != "Valid" && ns != "UnknownError" {
        return Err(UpdateError::Signature(format!("升级包签名状态 {}", ns)));
    }
    if ct.to_uppercase() != nt.to_uppercase() {
        return Err(UpdateError::Signature("签发者指纹不一致".to_string()));
    }
    Ok(nt)
}

// ---------- 覆盖安装（程序不能覆盖自己） ----------

/// 替换步骤的参数：`handeye update apply --to <目标 exe> --wait <旧进程号>`。
pub fn apply_args(to: &Path, wait_pid: u32) -> Vec<String> {
    vec![
        "update".to_string(),
        "apply".to_string(),
        "--to".to_string(),
        to.display().to_string(),
        "--wait".to_string(),
        wait_pid.to_string(),
    ]
}

pub fn parse_apply_args(args: &[String]) -> Result<(PathBuf, u32), String> {
    let mut to: Option<PathBuf> = None;
    let mut wait: Option<u32> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--to" => {
                to = args.get(i + 1).map(PathBuf::from);
                i += 2;
            }
            "--wait" => {
                wait = args.get(i + 1).and_then(|s| s.parse::<u32>().ok());
                i += 2;
            }
            other => return Err(format!("不认识的参数 {}", other)),
        }
    }
    match (to, wait) {
        (Some(t), Some(w)) => Ok((t, w)),
        _ => Err("用法：update apply --to <目标 exe> --wait <旧进程号>".to_string()),
    }
}

#[cfg(windows)]
pub fn wait_pid_exit(pid: u32, timeout_ms: u64) -> bool {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_ACCESS_RIGHTS};
    unsafe {
        let h = match OpenProcess(PROCESS_ACCESS_RIGHTS(0x0010_0000), false, pid) {
            Ok(h) => h,
            Err(_) => return true, // 已经退出了
        };
        let mut waited = 0u64;
        loop {
            let r = WaitForSingleObject(h, 500);
            if r.0 == 0 {
                let _ = CloseHandle(h);
                return true;
            }
            waited += 500;
            if waited >= timeout_ms {
                let _ = CloseHandle(h);
                return false;
            }
        }
    }
}

/// 替换：等旧进程退出（等不到就请它退出）→ 把新包拷到目标路径 → 启动目标 → 自己退出。
#[cfg(windows)]
pub fn run_apply(new_exe: &Path, to: &Path, wait_pid: u32) -> Result<(), String> {
    if !wait_pid_exit(wait_pid, 2_500) {
        terminate_pid(wait_pid);
        if !wait_pid_exit(wait_pid, 3_000) {
            return Err("旧进程没退出，放弃替换".to_string());
        }
    }
    let backup = to.with_extension("exe.bak");
    if to.exists() {
        let _ = std::fs::copy(to, &backup);
    }
    std::fs::copy(new_exe, to).map_err(|e| format!("覆盖失败 {e}"))?;
    std::process::Command::new(to)
        .spawn()
        .map_err(|e| format!("启动新版失败 {e}"))?;
    Ok(())
}

#[cfg(windows)]
fn terminate_pid(pid: u32) {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{OpenProcess, TerminateProcess, PROCESS_TERMINATE};
    unsafe {
        if let Ok(h) = OpenProcess(PROCESS_TERMINATE, false, pid) {
            let _ = TerminateProcess(h, 1);
            let _ = CloseHandle(h);
        }
    }
}

// ---------- 设置页里的一键检查 / 安装 ----------

fn reply(ok: bool, message: &str) -> String {
    crate::wire::Json::Obj(vec![
        ("ok".to_string(), crate::wire::Json::Bool(ok)),
        ("message".to_string(), crate::wire::Json::Str(message.to_string())),
    ])
    .render()
}

fn manifest_url() -> String {
    std::env::var("HANDEYE_UPDATE_URL").unwrap_or_else(|_| DEFAULT_MANIFEST_URL.to_string())
}

fn pending_path(root: &Path) -> PathBuf {
    root.join("updates").join("pending.json")
}

fn log(root: &Path, msg: &str) {
    if let Ok(l) = crate::logging::Logger::init(root) {
        let _ = l.log(crate::logging::Channel::System, msg);
    }
}

/// 设置页「检查更新」：读清单、比内部号，有新版就把清单原文留档供“下载并安装”用。
pub fn ui_check(root: &Path) -> String {
    let url = manifest_url();
    if !url_allowed(&url) {
        return reply(false, "清单地址不在白名单");
    }
    let mut f = CurlFetcher { timeout_secs: 20 };
    let text = match f.get(&url) {
        Ok(b) => match String::from_utf8(b) {
            Ok(t) => t,
            Err(_) => {
                log(root, "update check failed kind=bad_manifest");
                return reply(false, "清单不是 UTF-8 文本");
            }
        },
        Err(_) => {
            log(root, "update check failed kind=network");
            return reply(false, "检查更新失败：网络取不到清单");
        }
    };
    let m = match parse_manifest(&text) {
        Ok(m) => m,
        Err(e) => {
            log(root, &format!("update check failed kind={}", err_kind(&e)));
            return reply(false, &format!("检查更新失败：{}", e));
        }
    };
    if !url_allowed(&m.url) {
        log(root, "update check failed kind=not_allowed");
        return reply(false, "检查更新失败：下载地址不在白名单");
    }
    if !is_newer(CURRENT_BUILD, &m) {
        log(root, &format!("update check up_to_date build={}", CURRENT_BUILD));
        let _ = std::fs::remove_file(pending_path(root));
        return reply(true, &format!("已是最新版 {}（内部号 {}）", CURRENT_DISPLAY, CURRENT_BUILD));
    }
    log(root, &format!("update check available build={}", m.build));
    let _ = std::fs::create_dir_all(root.join("updates"));
    let _ = std::fs::write(pending_path(root), &text);
    reply(
        true,
        &format!(
            "发现新版 {}（内部号 {}），当前 {}（内部号 {}）。点“下载并安装”开始升级。",
            m.version, m.build, CURRENT_DISPLAY, CURRENT_BUILD
        ),
    )
}

fn err_kind(e: &UpdateError) -> &'static str {
    match e {
        UpdateError::BadManifest(_) => "bad_manifest",
        UpdateError::NotAllowed(_) => "not_allowed",
        UpdateError::Network(_) => "network",
        UpdateError::SizeMismatch { .. } => "size_mismatch",
        UpdateError::ShaMismatch { .. } => "sha_mismatch",
        UpdateError::Io(_) => "io",
        UpdateError::Signature(_) => "signature",
    }
}

/// 设置页「下载并安装」：重新读清单 → 下载 → 校验字节数与 SHA-256 → 核对签名身份 →
/// 起替换进程；起好之后自己退出，由替换进程等本进程结束再覆盖并重启。
pub fn ui_install(root: &Path) -> String {
    let pending = match std::fs::read_to_string(pending_path(root)) {
        Ok(t) => t,
        Err(_) => return reply(false, "请先点“检查更新”"),
    };
    let m = match parse_manifest(&pending) {
        Ok(m) => m,
        Err(e) => {
            log(root, &format!("update install rejected kind={}", err_kind(&e)));
            return reply(false, &format!("清单不合格：{}", e));
        }
    };
    if !url_allowed(&m.url) {
        log(root, "update install rejected kind=not_allowed");
        return reply(false, "下载地址不在白名单");
    }
    let mut f = CurlFetcher { timeout_secs: 120 };
    let dir = root.join("updates");
    let pkg = match download(&mut f, &m, &dir) {
        Ok(p) => p,
        Err(e) => {
            log(root, &format!("update download failed kind={}", err_kind(&e)));
            return reply(false, &format!("下载校验失败：{}", e));
        }
    };
    #[cfg(windows)]
    {
        let cur = match std::env::current_exe() {
            Ok(p) => p,
            Err(e) => return reply(false, &format!("找不到当前程序路径：{}", e)),
        };
        if let Err(e) = verify_same_signer(&cur, &pkg) {
            log(root, &format!("update install rejected kind={}", err_kind(&e)));
            return reply(false, &format!("{}", e));
        }
        let mut cmd = std::process::Command::new(&pkg);
        cmd.args(apply_args(&cur, std::process::id()));
        if let Err(e) = cmd.spawn() {
            log(root, "update apply spawn failed");
            return reply(false, &format!("启动替换进程失败：{}", e));
        }
        log(root, &format!("update install started build={}", m.build));
        // 让回复先发出去，再退出自己，替换进程会接着覆盖并重启
        std::thread::sleep(std::time::Duration::from_millis(600));
        std::process::exit(0);
    }
    #[cfg(not(windows))]
    {
        let _ = pkg;
        reply(false, "当前系统不支持安装")
    }
}

// ---------- 测试 ----------

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest_text(build: u32, sha: &str, size: u64) -> String {
        format!(
            r#"{{"format":1,"version":"0.0.2","build":{},"url":"{}handeye-v0.0.2.exe","sha256":"{}","size":{},"notes":"修了几处","published_at":"2026-12-31T00:00:00Z"}}"#,
            build, ALLOWED_PREFIX, sha, size
        )
    }

    #[test]
    fn sha256_matches_standard_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn manifest_parses_and_rejects_missing_fields() {
        let m = parse_manifest(&manifest_text(2, &"a".repeat(64), 100)).unwrap();
        assert_eq!(m.build, 2);
        assert_eq!(m.version, "0.0.2");
        assert_eq!(m.notes, "修了几处");
        assert_eq!(m.published_at, "2026-12-31T00:00:00Z");

        let bad = r#"{"format":1,"version":"0.0.2"}"#;
        assert!(matches!(parse_manifest(bad), Err(UpdateError::BadManifest(_))));
        let bad_ver = manifest_text(2, &"a".repeat(64), 100).replace("0.0.2", "0.2");
        assert!(matches!(parse_manifest(&bad_ver), Err(UpdateError::BadManifest(_))));
        let bad_sha = manifest_text(2, "zz", 100);
        assert!(matches!(parse_manifest(&bad_sha), Err(UpdateError::BadManifest(_))));
        let bad_fmt = manifest_text(2, &"a".repeat(64), 100).replace("\"format\":1", "\"format\":9");
        assert!(matches!(parse_manifest(&bad_fmt), Err(UpdateError::BadManifest(_))));
    }

    #[test]
    fn build_number_never_goes_backwards() {
        let m2 = parse_manifest(&manifest_text(2, &"a".repeat(64), 100)).unwrap();
        let m9 = parse_manifest(&manifest_text(9, &"a".repeat(64), 100)).unwrap();
        let m1 = parse_manifest(&manifest_text(1, &"a".repeat(64), 100)).unwrap();
        assert!(is_newer(1, &m2));
        assert!(!is_newer(9, &m2));
        assert!(!is_newer(1, &m1));
        assert!(is_newer(1, &m9));
    }

    #[test]
    fn only_https_on_the_release_repo_is_allowed() {
        assert!(url_allowed(&format!("{}update.json", ALLOWED_PREFIX)));
        assert!(!url_allowed("http://gitee.com/quartz-lab/B3/raw/master/update.json"));
        assert!(!url_allowed("https://evil.example/update.json"));
        assert!(!url_allowed(&format!("{}../x", ALLOWED_PREFIX)));
    }

    #[test]
    fn check_reports_available_then_up_to_date() {
        let sha = sha256_hex(b"payload");
        let body = manifest_text(2, &sha, 7).into_bytes();
        let mut f = MockFetcher {
            pages: vec![(format!("{}update.json", ALLOWED_PREFIX), body.clone())],
        };
        let got = check(&mut f, &format!("{}update.json", ALLOWED_PREFIX), 1).unwrap();
        match got {
            Check::Available(m) => {
                assert_eq!(m.build, 2);
                assert_eq!(m.size, 7);
            }
            _ => panic!("应该有新版"),
        }
        // 当前内部号已经等于清单内部号：视为最新，不降级
        let mut f2 = MockFetcher {
            pages: vec![(format!("{}update.json", ALLOWED_PREFIX), body)],
        };
        assert_eq!(check(&mut f2, &format!("{}update.json", ALLOWED_PREFIX), 2).unwrap(), Check::UpToDate);
    }

    #[test]
    fn bad_manifest_and_foreign_url_are_refused() {
        let mut f = MockFetcher {
            pages: vec![(format!("{}update.json", ALLOWED_PREFIX), b"{\"format\":1}".to_vec())],
        };
        assert!(matches!(
            check(&mut f, &format!("{}update.json", ALLOWED_PREFIX), 1),
            Err(UpdateError::BadManifest(_))
        ));
        let mut f2 = MockFetcher { pages: vec![] };
        assert!(matches!(check(&mut f2, "https://evil.example/update.json", 1), Err(UpdateError::NotAllowed(_))));
    }

    #[test]
    fn download_rejects_wrong_size_and_wrong_hash() {
        let dir = std::env::temp_dir().join(format!("handeye_upd_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let url = format!("{}handeye-v0.0.2.exe", ALLOWED_PREFIX);
        // 字节数不对
        let m = parse_manifest(&manifest_text(2, &"a".repeat(64), 99)).unwrap();
        let mut f = MockFetcher { pages: vec![(url.clone(), b"payload".to_vec())] };
        match download(&mut f, &m, &dir) {
            Err(UpdateError::SizeMismatch { expect, got }) => {
                assert_eq!((expect, got), (99, 7));
            }
            other => panic!("应因字节数被拒 {:?}", other),
        }
        assert!(!dir.exists(), "校验不过不应留目录");
        // 哈希不对
        let m2 = parse_manifest(&manifest_text(2, &"b".repeat(64), 7)).unwrap();
        let mut f2 = MockFetcher { pages: vec![(url.clone(), b"payload".to_vec())] };
        match download(&mut f2, &m2, &dir) {
            Err(UpdateError::ShaMismatch { .. }) => {}
            other => panic!("应因哈希被拒 {:?}", other),
        }
        assert!(!dir.exists());
        // 都对才落盘
        let m3 = parse_manifest(&manifest_text(2, &sha256_hex(b"payload"), 7)).unwrap();
        let mut f3 = MockFetcher { pages: vec![(url, b"payload".to_vec())] };
        let p = download(&mut f3, &m3, &dir).unwrap();
        assert!(p.ends_with("handeye-v0.0.2.exe"));
        assert_eq!(std::fs::read(&p).unwrap(), b"payload");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn example_manifest_in_repo_is_valid() {
        let text = include_str!("../update.example.json");
        let m = parse_manifest(text).unwrap();
        assert_eq!(m.format, 1);
        assert!(url_allowed(&m.url));
        assert!(is_newer(CURRENT_BUILD, &m));
    }

    #[test]
    fn apply_args_round_trip() {
        let to = PathBuf::from(r"C:\Users\x\HandEye\handeye.exe");
        let args = apply_args(&to, 4321);
        assert_eq!(args[0], "update");
        assert_eq!(args[1], "apply");
        let (t, w) = parse_apply_args(&args[2..]).unwrap();
        assert_eq!(t, to);
        assert_eq!(w, 4321);
        assert!(parse_apply_args(&["--to".to_string()]).is_err());
        assert!(parse_apply_args(&["--bogus".to_string()]).is_err());
    }
}
