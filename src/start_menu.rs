//! start_menu.rs — T-029 开始菜单程序名 → 路径（学 SayHand `start_menu.rs` 的做法自研，不抄代码）。
//!
//! 模型只听到用户说「打开记事本」时，要用本机真正装着的程序名：
//!   * 扫 Windows 开始菜单里两个 Programs 目录（当前用户 + 所有用户）下的 `.lnk`；
//!   * 自己读快捷方式文件（MS-SHLLINK 格式）：取本地路径（LinkInfo 的 LocalBasePath + 公共后缀），
//!     没有本地路径就看环境变量目标块（EnvironmentVariableDataBlock，0xA0000001），`%变量%` 展开；
//!   * 目标是 `explorer.exe` 且参数带 `shell:AppsFolder` 的判为商店应用（只能从开始菜单打开，没有 exe 路径）；
//!   * 读不出路径的照样列出来，`tell()` 明确说「找不到程序路径」及原因（商店应用 / 快捷方式失效）；
//!   * 卸载程序、说明书、网页快捷方式不进列表；名字去重（不分大小写），最多 254 个。
//!
//! 只读文件、不启动任何程序、不联网。

#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};

/// 最多列这么多（选择题最多 255 个选项，留一个给「都不」）。
pub const MOST: usize = 254;

/// 一个装着的程序：名字 + 能不能解析出真实路径。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub name: String,
    /// 解析出的程序路径（已展开 `%变量%`）。
    pub path: Option<String>,
    /// 确认是 Microsoft Store 应用（只能从开始菜单打开）。
    pub shop: bool,
}

impl Found {
    /// 一句人话：有路径报路径，没有就明确说找不到、为什么。
    pub fn tell(&self) -> String {
        if let Some(p) = &self.path {
            format!("{}：{}", self.name, p)
        } else if self.shop {
            format!("{}：找不到程序路径（Microsoft Store 应用，只能从开始菜单打开）", self.name)
        } else {
            format!("{}：找不到程序路径（快捷方式可能已失效，或只是个快捷入口）", self.name)
        }
    }
}

/// 快捷方式指向哪。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// 一个有路径的程序。
    Program(String),
    /// 商店应用（explorer.exe shell:AppsFolder\…）。
    Shop,
    /// 读不出来。
    Unknown,
}

const HEADER_SIZE: u32 = 0x4C;
/// ShellLinkHeader 的固定 CLSID：00021401-0000-0000-C000-000000000046。
const CLSID: [u8; 16] = [0x01, 0x14, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46];

fn u16_at(b: &[u8], i: usize) -> Option<u16> {
    b.get(i..i + 2).map(|s| u16::from_le_bytes([s[0], s[1]]))
}

fn u32_at(b: &[u8], i: usize) -> Option<u32> {
    b.get(i..i + 4).map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

/// 到 NUL 为止的单字节串（ANSI 路径）。
fn cstr(b: &[u8]) -> Option<String> {
    let end = b.iter().position(|&c| c == 0)?;
    Some(String::from_utf8_lossy(&b[..end]).into_owned())
}

/// 固定长度的 UTF-16LE 缓冲（到 NUL 为止）。
fn utf16_until_nul(b: &[u8]) -> String {
    let mut units = Vec::new();
    for chunk in b.chunks_exact(2) {
        let u = u16::from_le_bytes([chunk[0], chunk[1]]);
        if u == 0 {
            break;
        }
        units.push(u);
    }
    String::from_utf16_lossy(&units)
}

/// UTF-16 计数字符串（StringData 里的）。
fn utf16_counted(b: &[u8]) -> String {
    utf16_until_nul(b)
}

/// 把一个快捷方式文件的字节读成「指向什么」。
pub fn target_of(bytes: &[u8]) -> Target {
    if bytes.len() < HEADER_SIZE as usize || u32_at(bytes, 0) != Some(HEADER_SIZE) {
        return Target::Unknown;
    }
    if bytes[4..20] != CLSID {
        return Target::Unknown;
    }
    let flags = u32_at(bytes, 0x14).unwrap_or(0);
    let mut pos = HEADER_SIZE as usize;

    // LinkTargetIDList（0x01）
    if flags & 0x01 != 0 {
        let Some(n) = u16_at(bytes, pos) else { return Target::Unknown };
        pos += 2 + n as usize;
    }

    let mut local: Option<String> = None;
    let mut suffix = String::new();
    if flags & 0x02 != 0 {
        // LinkInfo
        let Some(size) = u32_at(bytes, pos) else { return Target::Unknown };
        let header = u32_at(bytes, pos + 4).unwrap_or(0);
        let lflags = u32_at(bytes, pos + 8).unwrap_or(0);
        if lflags & 0x01 != 0 {
            // VolumeIDAndLocalBasePath
            let base_off = u32_at(bytes, pos + 16).unwrap_or(0) as usize;
            let suffix_off = u32_at(bytes, pos + 24).unwrap_or(0) as usize;
            if base_off != 0 {
                if let Some(s) = bytes.get(pos + base_off..).and_then(cstr) {
                    if !s.is_empty() {
                        local = Some(s);
                    }
                }
            }
            if suffix_off != 0 {
                if let Some(s) = bytes.get(pos + suffix_off..).and_then(cstr) {
                    suffix = s;
                }
            }
            // 新格式（头 ≥ 0x24）带 Unicode 路径偏移
            if header >= 0x24 {
                let unicode_off = u32_at(bytes, pos + 28).unwrap_or(0) as usize;
                if unicode_off != 0 {
                    if let Some(rest) = bytes.get(pos + unicode_off..) {
                        let s = utf16_until_nul(rest);
                        if !s.is_empty() {
                            local = Some(s);
                        }
                    }
                }
            }
        }
        if size == 0 {
            return Target::Unknown;
        }
        pos += size as usize;
    }

    // StringData：每条是「u16 字符数（含结尾 0）+ UTF-16」，按标志位依次出现
    let mut args = String::new();
    for (bit, is_args) in [(0x04u32, false), (0x08, false), (0x10, false), (0x20, true), (0x40, false)] {
        if flags & bit == 0 {
            continue;
        }
        let Some(n) = u16_at(bytes, pos) else { return Target::Unknown };
        pos += 2;
        let end = pos + n as usize * 2;
        if end > bytes.len() {
            return Target::Unknown;
        }
        if is_args {
            args = utf16_counted(&bytes[pos..end]);
        }
        pos = end;
    }

    // ExtraData：环境变量目标块（0xA0000001：BlockSize + Sig + TargetAnsi[260] + TargetUnicode[520]）
    let mut env_target: Option<String> = None;
    while pos + 8 <= bytes.len() {
        let Some(size) = u32_at(bytes, pos) else { break };
        if size < 8 {
            break;
        }
        let sig = u32_at(bytes, pos + 4).unwrap_or(0);
        if sig == 0xA000_0001 && pos + 8 + 260 + 520 <= bytes.len() {
            let s = utf16_until_nul(&bytes[pos + 8 + 260..pos + 8 + 260 + 520]);
            if !s.is_empty() {
                env_target = Some(s);
            }
        }
        pos += size as usize;
    }

    let path = match local {
        Some(mut p) => {
            if !suffix.is_empty() {
                p.push_str(&suffix);
            }
            Some(expand(&p, &env_get))
        }
        None => env_target.filter(|t| !t.trim().is_empty()).map(|t| expand(&t, &env_get)),
    };

    // 商店应用：目标 explorer.exe + 参数 shell:AppsFolder\…
    if let Some(p) = &path {
        if p.trim().is_empty() {
            return Target::Unknown;
        }
        let low = p.to_ascii_lowercase();
        if low.ends_with("explorer.exe") && args.to_ascii_lowercase().contains("shell:appsfolder") {
            return Target::Shop;
        }
        return Target::Program(p.clone());
    }
    Target::Unknown
}

fn env_get(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// 展开 `%变量%`：认识就换值，不认识原样留着。
pub fn expand(text: &str, get: &dyn Fn(&str) -> Option<String>) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(a) = rest.find('%') {
        out.push_str(&rest[..a]);
        let after = &rest[a + 1..];
        match after.find('%') {
            Some(b) => {
                let name = &after[..b];
                if name.is_empty() {
                    out.push('%');
                    rest = after;
                } else {
                    match get(name) {
                        Some(v) => out.push_str(&v),
                        None => {
                            out.push('%');
                            out.push_str(name);
                            out.push('%');
                        }
                    }
                    rest = &after[b + 1..];
                }
            }
            None => {
                out.push_str(&rest[a..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

/// 不该当成程序的名字（卸载、说明、网页等）。
const SKIP_WORDS: [&str; 11] = [
    "uninstall",
    "卸载",
    "documentation",
    "readme",
    "release notes",
    "faq",
    "website",
    "manual",
    " docs",
    "用户手册",
    "帮助文档",
];

/// 这个名字像不像一个能打开的程序。
pub fn is_program_name(name: &str) -> bool {
    let n = name.trim().to_lowercase();
    !n.is_empty() && !SKIP_WORDS.iter().any(|w| n.contains(w))
}

fn walk(dir: &Path, depth: usize, out: &mut Vec<(String, PathBuf)>) {
    if depth > 6 {
        return;
    }
    let Ok(all) = fs::read_dir(dir) else { return };
    for e in all.flatten() {
        let path = e.path();
        let ft = match e.file_type() {
            Ok(t) => t,
            Err(_) => continue,
        };
        if ft.is_dir() {
            walk(&path, depth + 1, out);
        } else if ft.is_file() && path.extension().and_then(|s| s.to_str()).is_some_and(|s| s.eq_ignore_ascii_case("lnk")) {
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                out.push((stem.trim().to_string(), path));
            }
        }
    }
}

/// 扫这些目录（含子目录）里的快捷方式，名字去重后按名字排序，最多 [`MOST`] 个。
pub fn scan(dirs: &[PathBuf]) -> Vec<Found> {
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    for d in dirs {
        walk(d, 0, &mut files);
    }
    files.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()).then(a.0.cmp(&b.0)));
    let mut out: Vec<Found> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for (name, path) in files {
        if !is_program_name(&name) {
            continue;
        }
        let key = name.to_lowercase();
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        let bytes = fs::read(&path).unwrap_or_default();
        let found = match target_of(&bytes) {
            Target::Program(p) => Found { name, path: Some(p), shop: false },
            Target::Shop => Found { name, path: None, shop: true },
            Target::Unknown => Found { name, path: None, shop: false },
        };
        out.push(found);
        if out.len() >= MOST {
            break;
        }
    }
    out
}

/// 本机已安装程序（当前用户 + 所有用户的开始菜单）。非 Windows 上两个变量通常没有，返回空。
pub fn installed() -> Vec<Found> {
    let mut dirs = Vec::new();
    if let Ok(a) = std::env::var("APPDATA") {
        dirs.push(PathBuf::from(a).join("Microsoft").join("Windows").join("Start Menu").join("Programs"));
    }
    if let Ok(p) = std::env::var("ProgramData") {
        dirs.push(PathBuf::from(p).join("Microsoft").join("Windows").join("Start Menu").join("Programs"));
    }
    scan(&dirs)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 造一个合法的 .lnk：local 走 LinkInfo（LocalBasePath），env 走环境变量目标块，args 放参数。
    fn make_lnk(local: Option<&str>, env: Option<&str>, args: Option<&str>) -> Vec<u8> {
        let mut flags = 0u32;
        if local.is_some() {
            flags |= 0x02;
        }
        if args.is_some() {
            flags |= 0x20;
        }
        let mut body: Vec<u8> = Vec::new();
        if let Some(l) = local {
            // VolumeID：17 字节（头 16 + 一个结尾 0）
            let mut vol: Vec<u8> = Vec::new();
            vol.extend(17u32.to_le_bytes());
            vol.extend(3u32.to_le_bytes());
            vol.extend(0u32.to_le_bytes());
            vol.extend(16u32.to_le_bytes());
            vol.push(0);
            let header_len = 0x1Cusize;
            let vol_off = header_len;
            let base_off = vol_off + vol.len();
            let mut base = l.as_bytes().to_vec();
            base.push(0);
            let suffix_off = base_off + base.len();
            let suffix = vec![0u8];
            let total = suffix_off + suffix.len();
            let mut li: Vec<u8> = Vec::new();
            li.extend((total as u32).to_le_bytes());
            li.extend((header_len as u32).to_le_bytes());
            li.extend(1u32.to_le_bytes()); // VolumeIDAndLocalBasePath
            li.extend((vol_off as u32).to_le_bytes());
            li.extend((base_off as u32).to_le_bytes());
            li.extend(0u32.to_le_bytes()); // CommonNetworkRelativeLinkOffset
            li.extend((suffix_off as u32).to_le_bytes());
            li.extend(vol);
            li.extend(base);
            li.extend(suffix);
            assert_eq!(li.len(), total);
            body.extend(li);
        }
        if let Some(a) = args {
            // StringData：u16 字符数（含结尾 0）+ UTF-16LE
            let units: Vec<u16> = a.encode_utf16().chain(std::iter::once(0)).collect();
            body.extend((units.len() as u16).to_le_bytes());
            for u in units {
                body.extend(u.to_le_bytes());
            }
        }
        if let Some(e) = env {
            // EnvironmentVariableDataBlock：BlockSize(788) + Sig + TargetAnsi[260] + TargetUnicode[520]
            let mut blk: Vec<u8> = Vec::new();
            blk.extend(788u32.to_le_bytes());
            blk.extend(0xA000_0001u32.to_le_bytes());
            let mut ansi = vec![0u8; 260];
            let ab = e.as_bytes();
            let n = ab.len().min(259);
            ansi[..n].copy_from_slice(&ab[..n]);
            blk.extend(ansi);
            let mut uni = vec![0u8; 520];
            let units: Vec<u16> = e.encode_utf16().chain(std::iter::once(0)).collect();
            for (i, u) in units.iter().take(260).enumerate() {
                uni[i * 2..i * 2 + 2].copy_from_slice(&u.to_le_bytes());
            }
            blk.extend(uni);
            body.extend(blk);
        }
        body.extend(4u32.to_le_bytes()); // ExtraData 结束块（size < 8）

        let mut out = vec![0u8; 76];
        out[0..4].copy_from_slice(&HEADER_SIZE.to_le_bytes());
        out[4..20].copy_from_slice(&CLSID);
        out[20..24].copy_from_slice(&flags.to_le_bytes());
        out.extend(body);
        out
    }

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("handeye_startmenu_{}_{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn twenty_installed_programs_resolve_at_least_18_of_20() {
        let root = tmp("scan");
        let mut dirs = vec![root.join("user").join("Programs")];
        let other = root.join("all").join("Programs");
        dirs.push(other.clone());
        fs::create_dir_all(&dirs[0]).unwrap();
        fs::create_dir_all(other.join("子目录")).unwrap();

        // 20 个程序：12 个本地路径 + 6 个环境变量目标 + 1 个商店应用 + 1 个坏文件
        let mut expected = Vec::new();
        for i in 0..12 {
            let exe = format!("C:\\Program Files\\App{}\\app{}.exe", i, i);
            fs::write(dirs[0].join(format!("App{}.lnk", i)), make_lnk(Some(&exe), None, None)).unwrap();
            expected.push(exe);
        }
        for i in 0..6 {
            let exe = format!("C:\\Tools\\Tool{}\\tool{}.exe", i, i);
            let p = if i % 2 == 0 { other.clone() } else { other.join("子目录") };
            fs::write(p.join(format!("Tool{}.lnk", i)), make_lnk(None, Some(&exe), None)).unwrap();
            expected.push(exe);
        }
        fs::write(
            dirs[0].join("记事本.lnk"),
            make_lnk(Some("C:\\Windows\\explorer.exe"), None, Some("shell:AppsFolder\\Microsoft.WindowsNotepad_8wekyb3d8bbwe!App")),
        )
        .unwrap();
        fs::write(dirs[0].join("坏快捷方式.lnk"), b"not a shortcut at all").unwrap();
        // 不该进列表的：卸载程序、说明书、网页
        fs::write(dirs[0].join("卸载某输入法.lnk"), make_lnk(Some("C:\\x\\unins000.exe"), None, None)).unwrap();
        fs::write(dirs[0].join("ReadMe.lnk"), make_lnk(Some("C:\\x\\readme.exe"), None, None)).unwrap();
        // 同名（大小写不同）只留一个
        fs::write(other.join("app0.lnk"), make_lnk(Some("C:\\other\\app0.exe"), None, None)).unwrap();

        let all = scan(&dirs);
        assert_eq!(all.len(), 20, "应恰好 20 个程序：{:?}", all.iter().map(|f| &f.name).collect::<Vec<_>>());
        assert!(!all.iter().any(|f| f.name.contains("卸载") || f.name.eq_ignore_ascii_case("readme")), "卸载/说明书不进列表");
        let resolved: Vec<&Found> = all.iter().filter(|f| f.path.is_some()).collect();
        assert!(resolved.len() >= 18, "解析出真实路径 {}/20（要求 ≥18）", resolved.len());
        for e in &expected {
            assert!(all.iter().any(|f| f.path.as_deref() == Some(e.as_str())), "缺路径 {e}");
        }
        let shop: Vec<&Found> = all.iter().filter(|f| f.shop).collect();
        assert_eq!(shop.len(), 1);
        assert!(shop[0].tell().contains("找不到程序路径（Microsoft Store 应用"));
        let broken: Vec<&Found> = all.iter().filter(|f| f.path.is_none() && !f.shop).collect();
        assert_eq!(broken.len(), 1);
        assert!(broken[0].name.contains("坏快捷方式"));
        assert!(broken[0].tell().contains("找不到程序路径"));
        assert_eq!(all.iter().filter(|f| f.name.eq_ignore_ascii_case("app0")).count(), 1, "同名去重");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_target_is_told_clearly_1_of_1() {
        let f = Found { name: "某程序".into(), path: None, shop: false };
        let t = f.tell();
        assert!(t.contains("某程序") && t.contains("找不到程序路径"), "{t}");
        let s = Found { name: "某商店应用".into(), path: None, shop: true };
        assert!(s.tell().contains("找不到程序路径（Microsoft Store 应用"), "{}", s.tell());
        let ok = Found { name: "记事本".into(), path: Some("C:\\Windows\\notepad.exe".into()), shop: false };
        assert_eq!(ok.tell(), "记事本：C:\\Windows\\notepad.exe");
    }

    #[test]
    fn expand_handles_known_unknown_and_stray_percent() {
        let get = |n: &str| match n {
            "ProgramFiles" => Some("D:\\PF".to_string()),
            _ => None,
        };
        assert_eq!(expand("%ProgramFiles%\\App\\a.exe", &get), "D:\\PF\\App\\a.exe");
        assert_eq!(expand("%NOPE%\\a.exe", &get), "%NOPE%\\a.exe");
        assert_eq!(expand("100% done", &get), "100% done");
        assert_eq!(expand("C:\\plain\\a.exe", &get), "C:\\plain\\a.exe");
    }

    #[test]
    fn only_real_program_names_pass_and_count_is_capped() {
        for ok in ["记事本", "Google Chrome", "Counter-Strike 2", "微信", "获取帮助"] {
            assert!(is_program_name(ok), "{ok}");
        }
        for no in ["", "  ", "Uninstall Telegram", "卸载某输入法", "ReadMe", "Node.js website", "用户手册 (PDF, English)", "Release Notes", "帮助文档"] {
            assert!(!is_program_name(no), "{no}");
        }
        // 400 个程序 → 最多 MOST 个
        let root = tmp("cap");
        for i in 0..(MOST + 60) {
            fs::write(root.join(format!("程序 {i}.lnk")), make_lnk(Some(&format!("C:\\p\\p{i}.exe")), None, None)).unwrap();
        }
        let all = scan(&[root.clone()]);
        assert_eq!(all.len(), MOST);
        let _ = fs::remove_dir_all(&root);
    }
}
