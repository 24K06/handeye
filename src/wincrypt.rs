//! wincrypt.rs — 系统密码学原语（T-035）：SHA-256、随机数、RS256 验签、DPAPI。
//!
//! 全部走 Windows 自带接口（CNG / DPAPI），不引第三方加密库：
//!   * SHA-256：BCryptHash + 系统 SHA256（e3b0c442… 等 known-answer 向量核对，并与旧的自实现互验）；
//!   * 随机数：BCryptGenRandom（系统首选源）；
//!   * RS256：BCryptImportKeyPair（RSAPUBLICBLOB）+ BCryptVerifySignature（PKCS#1 v1.5 + SHA-256）；
//!   * DPAPI：复用 privacy.rs 的 CryptProtectData / CryptUnprotectData（本模块只给统一入口）。
//! 参考说明：做法学自 SayHand `wincrypt.rs`（Windows 自带接口），没有复制其代码。

#![allow(dead_code)]

use windows::Win32::Security::Cryptography::{
    BCryptDestroyKey, BCryptHash, BCryptImportKeyPair, BCryptVerifySignature, BCRYPT_KEY_HANDLE,
    BCRYPT_PKCS1_PADDING_INFO, BCRYPT_PAD_PKCS1, BCRYPT_RSAPUBLIC_BLOB, BCRYPT_RSAPUBLIC_MAGIC,
    BCRYPT_RSA_ALG_HANDLE, BCRYPT_SHA256_ALGORITHM, BCRYPT_SHA256_ALG_HANDLE,
};

/// 一次 SHA-256（系统 CNG）。空输入/长输入都对。
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    let st = unsafe { BCryptHash(BCRYPT_SHA256_ALG_HANDLE, None, data, &mut out) };
    assert!(st.is_ok(), "BCryptHash SHA-256 failed: 0x{:08X}", st.0 as u32);
    out
}

/// SHA-256 的 64 位小写十六进制。
pub fn sha256_hex(data: &[u8]) -> String {
    sha256(data).iter().map(|b| format!("{:02x}", b)).collect()
}

/// 系统随机数：填充 `n` 字节（BCryptGenRandom，系统首选源）。
pub fn random_bytes(n: usize) -> Vec<u8> {
    let mut b = vec![0u8; n];
    if n > 0 {
        let st = unsafe {
            windows::Win32::Security::Cryptography::BCryptGenRandom(
                None,
                &mut b,
                windows::Win32::Security::Cryptography::BCRYPT_USE_SYSTEM_PREFERRED_RNG,
            )
        };
        assert!(st.is_ok(), "BCryptGenRandom failed: 0x{:08X}", st.0 as u32);
    }
    b
}

/// RS256 验签：公钥 = (modulus 大端字节, exponent 大端字节)，数据被 SHA-256 摘要后按 PKCS#1 v1.5 校验。
/// 密钥格式不对、签名长度不对、任何一步失败都返回 false（不 panic）。
pub fn rs256_verify(modulus: &[u8], exponent: &[u8], data: &[u8], sig: &[u8]) -> bool {
    if modulus.len() < 128 || exponent.is_empty() || exponent.len() > 8 || sig.is_empty() {
        return false;
    }
    // BCRYPT_RSAPUBLIC_BLOB：头 6 个 u32 + 指数 + 模数
    let mut blob = Vec::with_capacity(24 + exponent.len() + modulus.len());
    for v in [
        BCRYPT_RSAPUBLIC_MAGIC.0,
        (modulus.len() as u32) * 8,
        exponent.len() as u32,
        modulus.len() as u32,
        0u32,
        0u32,
    ] {
        blob.extend_from_slice(&v.to_le_bytes());
    }
    blob.extend_from_slice(exponent);
    blob.extend_from_slice(modulus);
    let pad = BCRYPT_PKCS1_PADDING_INFO {
        pszAlgId: BCRYPT_SHA256_ALGORITHM,
    };
    let hash = sha256(data);
    let mut key = BCRYPT_KEY_HANDLE::default();
    unsafe {
        if BCryptImportKeyPair(BCRYPT_RSA_ALG_HANDLE, None, BCRYPT_RSAPUBLIC_BLOB, &mut key, &blob, 0)
            .is_err()
        {
            return false;
        }
        let ok = BCryptVerifySignature(
            key,
            Some((&pad as *const BCRYPT_PKCS1_PADDING_INFO).cast()),
            &hash,
            sig,
            BCRYPT_PAD_PKCS1,
        )
        .is_ok();
        let _ = BCryptDestroyKey(key);
        ok
    }
}

/// DPAPI 加密（只有当前 Windows 用户能解开）。
pub fn seal(plain: &[u8]) -> Result<Vec<u8>, String> {
    crate::privacy::protect(plain)
}

/// DPAPI 解密。
pub fn unseal(cipher: &[u8]) -> Result<Vec<u8>, String> {
    crate::privacy::unprotect(cipher)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 自测用的公开模数（2048 位，私钥只在生成测试向量时用过一次、不在这里）与 5 份 RS256 签名。
    const TEST_MODULUS_HEX: &str = "a8362d37621b828ddcded14ed12a31a5a4fac9e81e6e6d845e19f74de76a1238da32176b38ef0646f3c8f17a20ff89edc119f02bb325d9006c88d7a95ff7cc4c1f6fb4c37169bb2755281570a55ff42ff4efbac7b1f93c0ff121343154c936b5a86ded610400e0a6533c5d47f075ea0a9c91d98731eb0a3182abf4bc188f07184041ebe0f91775c2a9dfb6fbae8aad7bf58308085da780eb574a9196c9e6ce9f0e64f15c07b214132ae7320668d417a3b0bc4c59640cd8416d60dc827b885ef46aec4f1b96f29a39ee33a12535cbc4c6923926268fc344e7629abb39aaf89f6805cd31096c846834cd97a5b8bc88ef1abe80db1e6403fb3c9388c4924d56f493";
    const TEST_EXPONENT: [u8; 3] = [0x01, 0x00, 0x01];
    const TEST_VECTORS: [(&str, &str); 5] = [
    ("handeye-update-manifest-1", "289aa883289067ea0d3109237b3b2e77358a7e45a4596ecebb27628ddfef1454f6a4c12f918a3c214bc39f67b2d13a2aabb144458b1c88628e7239516033ff10d9e38dacfc37552d3d3bd5cbbbdf941668ec7d4b97483d7770b0bbe23fb148a21445653bf65cb6a2d111a507eaab38da94f7573caae149e0bc9324f7ab8a8ba6865380803e01402b2e3c58fd0175fd241440922f1b86c875bbd9dd66631ad3f0d78e24a9b7b1c5fc9ddf22db9895b51bccc81fece1b3af7769942671b165b088ba2619eb03e630f1d9d8eafdaa9b2ed2228383cf25708200727c7e35b66aca5f5c7aacfcacb1a79cd684604a6b7fc9dfe187d4ae787a9bc56d35e5b10a502d76"),
    ("handeye-update-manifest-2", "0ac710db13bc8ef48ea5549e1b3dfdff79e8c6126d2be100068a71896befca4f9b8188cbe17193b8436f3148c0789aecc17ea074b9942d2abf140479882da10b7790341f6a64b3a85b9fb578bb8efd8de99f8e37c06980a064e928fbaa47b958e1fdc63470fb9478f6605a8a7a3bb239dadf74812ed3f3b1196c4b414c414971c09bdcd3b41312b0dd6deceeb8be900df98f6e99ade75186afa3bedf145c061cbef842eb68fc33e52f2751bff139c7d523c801f7c7ece50876fc9f9d1731fd79b3a55b09df7516480cf14ae995e68fbcd583ffb4338d5ae577d335e7b8c16fd49f137bb7f5632a97deb66be321eadc9e35cc80f2219f2e474506c68a3a9751ca"),
    ("handeye-update-manifest-3", "7c049c399117dd44321dfe6dc721e6588640c78ad7f22b7c693af58823140bd8a456615c0a75331a87bc30699ab591f0f6d488f92c701e496b9788ce434e4525e465afb3c01b21f17fc4fd9cc9a5ce3452d2af087abb534012d108b01ca561edc732144394155936426a8a53d6100ba4e8156433c86cbc2144b1b8a9b49da08cb277da3dc87df81192f1a25adba8c0efdb4895c6807e81d2846ddb92586eb8cbbe3c072d457b5c969250d52a450a7e94f9cf72d953b206ed1c0552b934a679dbf54e0bfe4a37c5b71025bb7cbe5fac57d7af7cddb638bf000e6aaebfb0de255f4bbcdbdb7ec914a6d4102d5a44048feafce6513975bbbbb7007fd317303c74cd"),
    ("handeye-update-manifest-4", "7d116c2d117ce5f6bee29629f70c33693de85556898aed82860d7da511be6668b6009258d59ad6e80512714f0bf24cea008961656e83737964efedcf99de2ee9924a6b2a737892349b9b5c67a3f64be10a0c499d5727eefc321e3f32ea5d26c950fde3a2386c2ebb87308ab0d60c93e616fa1dc4b296f7422499b7345503c9fe2af7813981e67f800bae193412677af2f02d686c2a9b45ffdf1fd9ab1765c0835af4f860e22d11b23e88f3834339e5e4baa88d215a04601bfd7ccf9c5f2e9cede8dbd95fadbcc9baa8963fadecc0bd46d412f5555bafa429b689f3fd5c9cc9b78e84ba126618aff33f43f1c137bcf7036eb6e07ed7247df197e57a19b19a7af6"),
    ("handeye-update-manifest-5", "18b5b6e1e27ea6173a894bcf2ec3ceda8961cb2658268915509fe877e9f4032e71e219a83b0cab035f63080499cc55b0b03f932919cb3875074497d3fb1984cf1d748e0ee4a940eaa26a9a440fe8bb9345073fd9e2afde32b31743a9d692b07a55917285fbdf92caa34d022e6a641e35ff74d2ce11572a8b0dc84c53fccc2af865136e41879ac3435c29af0c2967834b02d0034b6018aa69fe4c4ea6c7cd2ad4bd1c52f654426d87965a901ce43c174fd81dd3e0c09527a3c9e7cae781016413b1509ca54453f1fee601f919063d22061383a12022ff1e03808b4f949f6073e208e83dd8af28a6cdd7486b756e671cc62bd16a046f5374c58ccf0fc7c898f37a")
    ];

    fn hex_to_bytes(hex: &str) -> Vec<u8> {
        (0..hex.len() / 2)
            .map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn sha256_matches_known_vectors_and_self_impl_100_percent() {
        // 标准 known-answer 向量
        let kat: [(&str, &str); 3] = [
            ("", "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"),
            ("abc", "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"),
            (
                "abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq",
                "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1",
            ),
        ];
        let mut total = 0usize;
        let mut matched = 0usize;
        for (msg, want) in kat {
            let got = sha256_hex(msg.as_bytes());
            total += 1;
            if got == want {
                matched += 1;
            }
            assert_eq!(got, want, "KAT for {:?}", msg);
        }
        // 多种长度（0 / 1 / 3 / 55 / 56 / 64 / 1000 / 1 万字）系统接口与旧自实现逐字节一致
        let mut inputs: Vec<Vec<u8>> = vec![
            vec![],
            vec![b'a'],
            b"abc".to_vec(),
            vec![0x5Au8; 55],
            vec![0xA5u8; 56],
            vec![0x00u8; 64],
            (0..1000u32).map(|i| (i % 251) as u8).collect(),
            "中文字符串".as_bytes().to_vec(),
        ];
        let mut seed = 0x12345678u32;
        for _ in 0..40 {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let len = (seed % 300) as usize;
            inputs.push((0..len).map(|i| ((seed >> (i % 24)) & 0xFF) as u8).collect());
        }
        for input in &inputs {
            let sys = sha256_hex(input);
            let soft = crate::update::sha256_hex_soft(input);
            total += 1;
            if sys == soft && sys.len() == 64 {
                matched += 1;
            } else {
                panic!("mismatch on {} bytes: sys={} soft={}", input.len(), sys, soft);
            }
        }
        assert_eq!(matched, total, "SHA-256 matches 100%");
        assert!(total >= 50);
    }

    #[test]
    fn ten_thousand_random_values_are_all_different() {
        let mut seen = std::collections::HashSet::new();
        for _ in 0..10_000 {
            let b = random_bytes(8);
            let v = u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
            seen.insert(v);
        }
        assert_eq!(seen.len(), 10_000, "10,000 random values must be all distinct");
        assert_eq!(random_bytes(0).len(), 0);
        assert_eq!(random_bytes(16).len(), 16);
        assert_ne!(random_bytes(16), random_bytes(16));
    }

    #[test]
    fn dpapi_roundtrip_twenty_of_twenty_and_on_disk_is_ciphertext() {
        let dir = std::env::temp_dir().join(format!("handeye_wincrypt_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut ok = 0usize;
        for i in 0..20u32 {
            let plain = format!("handeye-secret-{}-{:x}", i, i * 7919);
            let cipher = match crate::privacy::protect(plain.as_bytes()) {
                Ok(c) => c,
                Err(e) => panic!("protect failed: {}", e),
            };
            // 密文里不能出现明文片段
            assert!(
                !cipher.windows(plain.len()).any(|w| w == plain.as_bytes()),
                "ciphertext must not contain the plaintext"
            );
            let back = crate::privacy::unprotect(&cipher).expect("unprotect");
            if back == plain.as_bytes() {
                ok += 1;
            }
            // 落盘为密文：存进 secrets/<name>.dpapi 的文件里也找不到明文
            let name = format!("tok{}", i);
            let path = crate::privacy::save_secret(&dir, &name, &plain).expect("save_secret");
            let bytes = std::fs::read(&path).unwrap();
            assert!(
                !bytes.windows(plain.len()).any(|w| w == plain.as_bytes()),
                "file {} must be ciphertext",
                path.display()
            );
            assert_eq!(crate::privacy::load_secret(&dir, &name).unwrap().as_deref(), Some(plain.as_str()));
        }
        assert_eq!(ok, 20, "DPAPI roundtrip 20/20");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rs256_accepts_real_signatures_and_rejects_one_byte_change_5_of_5() {
        let modulus = hex_to_bytes(TEST_MODULUS_HEX);
        let mut pass = 0usize;
        let mut reject = 0usize;
        for (msg, sig_hex) in TEST_VECTORS {
            let sig = hex_to_bytes(sig_hex);
            if rs256_verify(&modulus, &TEST_EXPONENT, msg.as_bytes(), &sig) {
                pass += 1;
            } else {
                panic!("valid signature rejected for {}", msg);
            }
            // 改消息 1 个字节 → 必须失败
            let mut bad_msg = msg.as_bytes().to_vec();
            bad_msg[0] ^= 0x01;
            if !rs256_verify(&modulus, &TEST_EXPONENT, &bad_msg, &sig) {
                reject += 1;
            }
            // 改签名 1 个字节 → 必须失败
            let mut bad_sig = sig.clone();
            let mid = bad_sig.len() / 2;
            bad_sig[mid] ^= 0x80;
            assert!(!rs256_verify(&modulus, &TEST_EXPONENT, msg.as_bytes(), &bad_sig));
        }
        assert_eq!(pass, 5, "valid RS256 signatures pass 5/5");
        assert_eq!(reject, 5, "one-byte-changed message rejected 5/5");
        // 乱填的公钥/短签名不 panic，直接 false
        assert!(!rs256_verify(b"", &TEST_EXPONENT, b"x", b"y"));
        assert!(!rs256_verify(&modulus, &[], b"x", b"y"));
        assert!(!rs256_verify(&modulus, &TEST_EXPONENT, b"x", b"short"));
    }
}
