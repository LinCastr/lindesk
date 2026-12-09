//! Salted, key-stretched password hashing for optional unattended access.
//!
//! Passwords are only ever transmitted inside the Noise XX encrypted session
//! (`Msg::Auth`), never in plaintext, and only the salted hash is persisted in
//! `config.json` (0600).

use rand::RngCore;
use sha2::{Digest, Sha256};

const ITERATIONS: u32 = 100_000;
const SALT_LEN: usize = 16;

fn stretch(salt: &[u8], password: &str) -> [u8; 32] {
    let mut state: [u8; 32] = {
        let mut h = Sha256::new();
        h.update(b"lindesk-unattended-v1");
        h.update(salt);
        h.update(password.as_bytes());
        h.finalize().into()
    };
    for _ in 1..ITERATIONS {
        let mut h = Sha256::new();
        h.update(salt);
        h.update(state);
        state = h.finalize().into();
    }
    state
}

fn to_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

fn from_hex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect()
}

/// Generates a random salt and returns a storable `v1$<salt>$<digest>` string.
pub fn hash_password(password: &str) -> String {
    let mut salt = [0u8; SALT_LEN];
    rand::rngs::OsRng.fill_bytes(&mut salt);
    let digest = stretch(&salt, password);
    format!("v1${}${}", to_hex(&salt), to_hex(&digest))
}

/// Constant-time verification of `candidate` against a stored `v1$<salt>$<digest>`.
pub fn verify_password(stored: &str, candidate: &str) -> bool {
    let mut parts = stored.split('$');
    if parts.next() != Some("v1") {
        return false;
    }
    let (Some(salt_hex), Some(digest_hex), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    let (Some(salt), Some(expected)) = (from_hex(salt_hex), from_hex(digest_hex)) else {
        return false;
    };
    if salt.len() != SALT_LEN || expected.len() != 32 {
        return false;
    }
    let got = stretch(&salt, candidate);
    let mut diff = 0u8;
    for (a, b) in got.iter().zip(expected.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_and_verify_roundtrip() {
        let h1 = hash_password("correct horse battery staple");
        let h2 = hash_password("correct horse battery staple");
        assert_ne!(h1, h2); // random salt
        assert!(verify_password(&h1, "correct horse battery staple"));
        assert!(verify_password(&h2, "correct horse battery staple"));
        assert!(!verify_password(&h1, "wrong password"));
        assert!(!verify_password("malformed", "anything"));
    }
}
