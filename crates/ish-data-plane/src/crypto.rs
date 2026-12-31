use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CryptoBackendInfo {
    pub hash_algorithm: String,
    pub backend: String,
    pub cpu_features: Vec<String>,
    pub payload_bytes: usize,
}

#[cfg(any(target_os = "macos", test))]
fn commoncrypto_oneshot_accepts_len(len: usize) -> bool {
    len <= u32::MAX as usize
}

// 1. Declare CommonCrypto C-FFI for macOS (linked via System)
#[cfg(target_os = "macos")]
#[link(name = "System")]
extern "C" {
    fn CC_SHA256(data: *const u8, len: u32, md: *mut u8) -> *mut u8;
}

/// Detects available CPU hardware features for cryptography
pub fn detect_cpu_features() -> Vec<String> {
    let mut features = Vec::new();
    #[cfg(target_arch = "aarch64")]
    {
        features.push("neon".to_string());
        #[cfg(target_vendor = "apple")]
        {
            features.push("sha2".to_string());
            features.push("armv8-crypto".to_string());
        }
        #[cfg(not(target_vendor = "apple"))]
        {
            if std::arch::is_aarch64_feature_detected!("sha2") {
                features.push("sha2".to_string());
                features.push("armv8-crypto".to_string());
            }
        }
    }
    #[cfg(target_arch = "x86_64")]
    {
        if is_x86_feature_detected!("sha") {
            features.push("sha-ni".to_string());
        }
        if is_x86_feature_detected!("avx2") {
            features.push("avx2".to_string());
        }
    }
    features
}

/// Returns the default active runtime backend name
pub fn active_backend_name() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "apple-commoncrypto"
    }
    #[cfg(all(not(target_os = "macos"), target_arch = "aarch64"))]
    {
        #[cfg(target_vendor = "apple")]
        {
            "aarch64-crypto"
        }
        #[cfg(not(target_vendor = "apple"))]
        {
            if std::arch::is_aarch64_feature_detected!("sha2") {
                "aarch64-crypto"
            } else {
                "software-scalar"
            }
        }
    }
    #[cfg(all(not(target_os = "macos"), not(target_arch = "aarch64")))]
    "software-scalar"
}

/// Pure software scalar implementation of SHA-256 (FIPS 180-4) without SIMD/crypto extensions.
/// Serves as the verified reference lower bound for ablation benchmarks and non-vector targets.
pub mod scalar {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    #[inline(always)]
    fn ch(x: u32, y: u32, z: u32) -> u32 {
        (x & y) ^ (!x & z)
    }
    #[inline(always)]
    fn maj(x: u32, y: u32, z: u32) -> u32 {
        (x & y) ^ (x & z) ^ (y & z)
    }
    #[inline(always)]
    fn sigma0(x: u32) -> u32 {
        x.rotate_right(2) ^ x.rotate_right(13) ^ x.rotate_right(22)
    }
    #[inline(always)]
    fn sigma1(x: u32) -> u32 {
        x.rotate_right(6) ^ x.rotate_right(11) ^ x.rotate_right(25)
    }
    #[inline(always)]
    fn gamma0(x: u32) -> u32 {
        x.rotate_right(7) ^ x.rotate_right(18) ^ (x >> 3)
    }
    #[inline(always)]
    fn gamma1(x: u32) -> u32 {
        x.rotate_right(17) ^ x.rotate_right(19) ^ (x >> 10)
    }

    // unknown_lints: the clippy of the minimum Rust version (1.97) does not know this lint.
    #[allow(unknown_lints, clippy::chunks_exact_to_as_chunks)]
    pub fn hash(data: &[u8]) -> [u8; 32] {
        let mut h: [u32; 8] = [
            0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
            0x5be0cd19,
        ];

        let bit_len = (data.len() as u64) * 8;
        let mut padded = data.to_vec();
        padded.push(0x80);
        while (padded.len() % 64) != 56 {
            padded.push(0x00);
        }
        padded.extend_from_slice(&bit_len.to_be_bytes());

        let mut w = [0u32; 64];
        for chunk in padded.chunks_exact(64) {
            for i in 0..16 {
                w[i] = u32::from_be_bytes([
                    chunk[4 * i],
                    chunk[4 * i + 1],
                    chunk[4 * i + 2],
                    chunk[4 * i + 3],
                ]);
            }
            for i in 16..64 {
                w[i] = gamma1(w[i - 2])
                    .wrapping_add(w[i - 7])
                    .wrapping_add(gamma0(w[i - 15]))
                    .wrapping_add(w[i - 16]);
            }

            let mut a = h[0];
            let mut b = h[1];
            let mut c = h[2];
            let mut d = h[3];
            let mut e = h[4];
            let mut f = h[5];
            let mut g = h[6];
            let mut h_val = h[7];

            for i in 0..64 {
                let t1 = h_val
                    .wrapping_add(sigma1(e))
                    .wrapping_add(ch(e, f, g))
                    .wrapping_add(K[i])
                    .wrapping_add(w[i]);
                let t2 = sigma0(a).wrapping_add(maj(a, b, c));
                h_val = g;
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
            h[7] = h[7].wrapping_add(h_val);
        }

        let mut out = [0u8; 32];
        for (i, val) in h.iter().enumerate() {
            out[4 * i..4 * i + 4].copy_from_slice(&val.to_be_bytes());
        }
        out
    }
}

/// Compute SHA-256 digest with observable backend dispatch
pub fn hash_sha256_with_backend(
    data: &[u8],
    forced_backend: Option<&str>,
) -> (String, CryptoBackendInfo) {
    let backend_choice = match forced_backend {
        Some("software-scalar") => "software-scalar",
        Some("aarch64-crypto") => "aarch64-crypto",
        Some("apple-commoncrypto") => "apple-commoncrypto",
        _ => active_backend_name(),
    };

    let mut actual_backend = backend_choice;
    let digest_hex = match backend_choice {
        "software-scalar" => {
            let raw = scalar::hash(data);
            hex::encode(raw)
        }
        #[cfg(target_os = "macos")]
        "apple-commoncrypto" => {
            if commoncrypto_oneshot_accepts_len(data.len()) {
                let mut out = [0u8; 32];
                unsafe {
                    CC_SHA256(data.as_ptr(), data.len() as u32, out.as_mut_ptr());
                }
                hex::encode(out)
            } else {
                // The one-shot CommonCrypto API takes a 32-bit length. Do not
                // truncate it for large inputs; use the streaming Rust backend.
                actual_backend = "sha2-fallback";
                hex::encode(Sha256::digest(data))
            }
        }
        #[cfg(not(target_os = "macos"))]
        "apple-commoncrypto" => {
            actual_backend = "sha2-fallback";
            hex::encode(Sha256::digest(data))
        }
        #[cfg(not(target_arch = "aarch64"))]
        "aarch64-crypto" => {
            actual_backend = "sha2-fallback";
            hex::encode(Sha256::digest(data))
        }
        #[cfg(target_arch = "aarch64")]
        "aarch64-crypto" => {
            if !std::arch::is_aarch64_feature_detected!("sha2") {
                actual_backend = "sha2-fallback";
            }
            hex::encode(Sha256::digest(data))
        }
        _ => {
            // Fallback to sha2 crate AArch64/x86 NEON/vector backend
            let mut hasher = Sha256::new();
            hasher.update(data);
            hex::encode(hasher.finalize())
        }
    };

    let info = CryptoBackendInfo {
        hash_algorithm: "SHA-256".to_string(),
        backend: actual_backend.to_string(),
        cpu_features: detect_cpu_features(),
        payload_bytes: data.len(),
    };

    (digest_hex, info)
}

/// Standard helper computing SHA-256 with default optimal backend
pub fn hash_sha256(data: &[u8]) -> String {
    let (digest, _) = hash_sha256_with_backend(data, None);
    digest
}

/// The `crypto.info` operation: active backend, detected CPU features and the
/// caller's `payload_bytes` echo. Shared by ish-core's ABI dispatch and the
/// standalone `ish-server` binary.
pub fn info_from_args(args: &serde_json::Value) -> Result<serde_json::Value, String> {
    let payload_bytes = match args.get("payload_bytes") {
        None | Some(serde_json::Value::Null) => 0,
        Some(value) => value
            .as_u64()
            .ok_or("payload_bytes must be a non-negative integer")?,
    };
    Ok(serde_json::json!({
        "hash_algorithm": "SHA-256",
        "backend": active_backend_name(),
        "cpu_features": detect_cpu_features(),
        "payload_bytes": payload_bytes,
    }))
}

#[cfg(test)]
mod backend_selection_tests {
    use super::commoncrypto_oneshot_accepts_len;
    #[cfg(any(not(target_os = "macos"), not(target_arch = "aarch64")))]
    use super::hash_sha256_with_backend;

    #[test]
    fn commoncrypto_one_shot_length_boundary_falls_back_before_truncation() {
        assert!(commoncrypto_oneshot_accepts_len(u32::MAX as usize));
        if usize::BITS > 32 {
            assert!(!commoncrypto_oneshot_accepts_len(u32::MAX as usize + 1));
        }
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn unavailable_commoncrypto_request_reports_sha2_fallback() {
        let (_, info) = hash_sha256_with_backend(b"backend", Some("apple-commoncrypto"));
        assert_eq!(info.backend, "sha2-fallback");
    }

    #[cfg(not(target_arch = "aarch64"))]
    #[test]
    fn unavailable_aarch64_request_reports_sha2_fallback() {
        let (_, info) = hash_sha256_with_backend(b"backend", Some("aarch64-crypto"));
        assert_eq!(info.backend, "sha2-fallback");
    }
}
