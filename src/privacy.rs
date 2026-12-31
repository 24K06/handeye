//! privacy.rs — Windows DPAPI key storage (T-013).
//!
//! Keys are encrypted with `CryptProtectData` under the current Windows account (DPAPI) and
//! stored in `<root>/secrets/<name>.dpapi`. Plaintext never touches settings.toml, logs, crash
//! records or the package. Tests use a synthetic token built at runtime, never a real key.

#![allow(dead_code)]

use windows::core::PCWSTR;
use windows::Win32::Foundation::{HLOCAL, LocalFree};
use windows::Win32::Security::Cryptography::{
    CryptProtectData, CryptUnprotectData, CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN,
};
use std::fs;
use std::path::{Path, PathBuf};

fn blob(data: &[u8]) -> CRYPT_INTEGER_BLOB {
    CRYPT_INTEGER_BLOB {
        cbData: data.len() as u32,
        pbData: data.as_ptr() as *mut u8,
    }
}

/// Encrypt bytes for the current Windows account (DPAPI, no UI prompt).
pub fn protect(plain: &[u8]) -> Result<Vec<u8>, String> {
    let input = blob(plain);
    let mut out: CRYPT_INTEGER_BLOB = unsafe { std::mem::zeroed() };
    unsafe {
        CryptProtectData(
            &input,
            PCWSTR::null(),
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out,
        )
        .map_err(|e| format!("dpapi_protect 0x{:08X}", e.code().0 as u32))?;
        let bytes = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        let _ = LocalFree(Some(HLOCAL(out.pbData as *mut _)));
        Ok(bytes)
    }
}

/// Decrypt bytes protected for the current Windows account.
pub fn unprotect(cipher: &[u8]) -> Result<Vec<u8>, String> {
    let input = blob(cipher);
    let mut out: CRYPT_INTEGER_BLOB = unsafe { std::mem::zeroed() };
    unsafe {
        CryptUnprotectData(
            &input,
            None,
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out,
        )
        .map_err(|e| format!("dpapi_unprotect 0x{:08X}", e.code().0 as u32))?;
        let bytes = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        let _ = LocalFree(Some(HLOCAL(out.pbData as *mut _)));
        Ok(bytes)
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Store a secret encrypted with DPAPI.
pub fn save_secret(root: &Path, name: &str, value: &str) -> Result<PathBuf, String> {
    if !valid_name(name) {
        return Err("名称只能用字母数字、下划线或短横线".to_string());
    }
    let dir = root.join("secrets");
    fs::create_dir_all(&dir).map_err(|e| format!("secrets dir: {e}"))?;
    let cipher = protect(value.as_bytes())?;
    let path = dir.join(format!("{}.dpapi", name));
    fs::write(&path, &cipher).map_err(|e| format!("write secret: {e}"))?;
    Ok(path)
}

/// Load and decrypt a stored secret; `Ok(None)` when the file does not exist.
pub fn load_secret(root: &Path, name: &str) -> Result<Option<String>, String> {
    if !valid_name(name) {
        return Err("名称不合法".to_string());
    }
    let path = root.join("secrets").join(format!("{}.dpapi", name));
    match fs::read(&path) {
        Ok(cipher) => {
            let plain = unprotect(&cipher)?;
            String::from_utf8(plain)
                .map(Some)
                .map_err(|_| "secret 不是 UTF-8".to_string())
        }
        Err(_) => Ok(None),
    }
}

/// Names of stored secrets (files only, no decryption).
pub fn list_secrets(root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(rd) = fs::read_dir(root.join("secrets")) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if let Some(stem) = name.strip_suffix(".dpapi") {
                out.push(stem.to_string());
            }
        }
    }
    out.sort();
    out
}

/// Delete a stored secret (used by sign-out / reset).
pub fn remove_secret(root: &Path, name: &str) -> Result<bool, String> {
    if !valid_name(name) {
        return Err("名称不合法".to_string());
    }
    let path = root.join("secrets").join(format!("{}.dpapi", name));
    match fs::remove_file(&path) {
        Ok(_) => Ok(true),
        Err(_) => Ok(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("handeye_privacy_{}_{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn dpapi_roundtrip_and_ciphertext_hides_plaintext() {
        let token = ["sk-", "live-", "abcdef123456"].concat();
        let cipher = protect(token.as_bytes()).expect("protect");
        assert_ne!(cipher, token.as_bytes());
        let text = String::from_utf8_lossy(&cipher);
        assert!(!text.contains(&token));
        let back = unprotect(&cipher).expect("unprotect");
        assert_eq!(String::from_utf8(back).unwrap(), token);
    }

    #[test]
    fn stored_secret_needs_current_user_and_survives_tamper_check() {
        let root = tmp("secret");
        let token = ["sk-", "live-", "zzz999"].concat();
        let path = save_secret(&root, "stt_key", &token).expect("save");
        assert!(path.is_file());
        assert_eq!(load_secret(&root, "stt_key").unwrap().as_deref(), Some(token.as_str()));
        // file on disk contains no plaintext
        let raw = fs::read(&path).unwrap();
        assert!(!String::from_utf8_lossy(&raw).contains(&token));
        // tampered ciphertext must fail to decrypt, not panic
        let mut bad = raw.clone();
        let n = bad.len();
        bad[n / 2] ^= 0xFF;
        fs::write(&path, &bad).unwrap();
        assert!(load_secret(&root, "stt_key").is_err());
        // list + remove
        assert_eq!(list_secrets(&root), vec!["stt_key".to_string()]);
        assert!(remove_secret(&root, "stt_key").unwrap());
        assert!(load_secret(&root, "stt_key").unwrap().is_none());
    }

    #[test]
    fn bad_names_are_rejected() {
        let root = tmp("badname");
        assert!(save_secret(&root, "../evil", "x").is_err());
        assert!(save_secret(&root, "", "x").is_err());
        assert!(load_secret(&root, "a/b").is_err());
    }
}
