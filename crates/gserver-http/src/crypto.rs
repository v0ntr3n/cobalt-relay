//! Pure-Rust FIPS 180-4 SHA-256, RFC 2104 HMAC-SHA-256, and salted iterated
//! credential hashing (`PBKDF2-HMAC-SHA256`) for `gserver-http`.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::md5::{bytes_to_hex_lower, constant_time_eq_hex};

const SHA256_H0: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
    0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// Streaming FIPS 180-4 SHA-256 hasher.
#[derive(Clone, Debug)]
pub struct Sha256 {
    state: [u32; 8],
    buffer: [u8; 64],
    total_bytes: u64,
}

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha256 {
    pub fn new() -> Self {
        Self {
            state: SHA256_H0,
            buffer: [0u8; 64],
            total_bytes: 0,
        }
    }

    pub fn update(&mut self, input: &[u8]) {
        let mut offset = (self.total_bytes as usize) & 0x3F;
        self.total_bytes = self.total_bytes.wrapping_add(input.len() as u64);

        let mut pos = 0usize;
        if offset > 0 && offset + input.len() >= 64 {
            let needed = 64 - offset;
            self.buffer[offset..64].copy_from_slice(&input[..needed]);
            let block = self.buffer;
            self.compress(&block);
            pos = needed;
            offset = 0;
        }

        while pos + 64 <= input.len() {
            let mut block = [0u8; 64];
            block.copy_from_slice(&input[pos..pos + 64]);
            self.compress(&block);
            pos += 64;
        }

        let rem = input.len() - pos;
        if rem > 0 {
            self.buffer[offset..offset + rem].copy_from_slice(&input[pos..]);
        }
    }

    pub fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_bytes.wrapping_mul(8);
        let index = (self.total_bytes as usize) & 0x3F;
        let pad_len = if index < 56 { 56 - index } else { 120 - index };

        let mut padding = [0u8; 64];
        padding[0] = 0x80;
        self.update(&padding[..pad_len]);
        self.update(&bit_len.to_be_bytes());

        let mut out = [0u8; 32];
        for (i, &word) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (i, slot) in w.iter_mut().enumerate().take(16) {
            let j = i * 4;
            *slot = u32::from_be_bytes([block[j], block[j + 1], block[j + 2], block[j + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }
}

pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize()
}

pub fn sha256_hex(data: impl AsRef<[u8]>) -> String {
    bytes_to_hex_lower(&sha256(data.as_ref()))
}

pub fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut key_block = [0u8; 64];
    if key.len() > 64 {
        let hashed = sha256(key);
        key_block[..32].copy_from_slice(&hashed);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }

    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= key_block[i];
        opad[i] ^= key_block[i];
    }

    let mut inner = Sha256::new();
    inner.update(&ipad);
    inner.update(message);
    let inner_digest = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(&opad);
    outer.update(&inner_digest);
    outer.finalize()
}

const PASSWORD_KDF_ROUNDS: u32 = 1_000;
static SALT_SEQ: AtomicU64 = AtomicU64::new(1);

/// Generates a unique 32-hex-char per-account salt.
pub fn generate_password_salt(seed: &str, now_secs: i64, nonce: u64) -> String {
    let seq = SALT_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let material = format!(
        "gserver_salt:{seed}:{now_secs}:{nonce}:{seq}:{}:{nanos}",
        std::process::id()
    );
    let digest = sha256(material.as_bytes());
    bytes_to_hex_lower(&digest[..16])
}

/// Derives a salted PBKDF2-HMAC-SHA256 (1,000 rounds) hex digest from `salt` and `pass_md5`.
pub fn hash_password_salted(salt: &str, pass_md5: &str) -> String {
    let norm_md5 = pass_md5.trim().to_ascii_lowercase();
    let mut msg = Vec::with_capacity(salt.len() + 4);
    msg.extend_from_slice(salt.as_bytes());
    msg.extend_from_slice(&1u32.to_be_bytes());

    let mut u = hmac_sha256(norm_md5.as_bytes(), &msg);
    let mut acc = u;
    for _ in 1..PASSWORD_KDF_ROUNDS {
        u = hmac_sha256(norm_md5.as_bytes(), &u);
        for (dst, &src) in acc.iter_mut().zip(u.iter()) {
            *dst ^= src;
        }
    }
    format!("pbkdf2_sha256${PASSWORD_KDF_ROUNDS}${}", bytes_to_hex_lower(&acc))
}

/// Constant-time verification of a client `pass_md5` against `(salt, stored_hash)`.
pub fn verify_password_salted(salt: &str, stored_hash: &str, pass_md5: &str) -> bool {
    if salt.is_empty() || stored_hash.is_empty() || pass_md5.is_empty() {
        return false;
    }
    let computed = hash_password_salted(salt, pass_md5);
    constant_time_eq_hex(&computed, stored_hash)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_and_hmac_sha256_match_nist_and_rfc4231_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            bytes_to_hex_lower(&hmac_sha256(&[0x0bu8; 20], b"Hi There")),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
    }

    #[test]
    fn salted_password_hash_verifies_case_insensitive_md5_and_rejects_wrong() {
        let salt = "a1b2c3d4e5f60718293a4b5c6d7e8f90";
        let pw_md5 = "e10adc3949ba59abbe56e057f20f883e";
        let hashed = hash_password_salted(salt, pw_md5);
        assert!(hashed.starts_with("pbkdf2_sha256$1000$"));
        assert!(verify_password_salted(salt, &hashed, pw_md5));
        assert!(verify_password_salted(salt, &hashed, &pw_md5.to_ascii_uppercase()));
        assert!(!verify_password_salted(salt, &hashed, "00000000000000000000000000000000"));
        assert!(!verify_password_salted("other_salt", &hashed, pw_md5));
    }
}
