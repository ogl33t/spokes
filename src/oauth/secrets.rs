//! Random secrets and the hashes stored in their place.

use std::fmt::Write as _;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::digest::{SHA256, digest};
use ring::rand::{SecureRandom, SystemRandom};

/// Bytes of randomness in every secret, code and token Spokes issues.
const SECRET_BYTES: usize = 32;

/// The operating system's random source failed.
#[derive(Debug, thiserror::Error)]
#[error("the operating system's random source failed")]
pub struct SecretError;

/// A fresh 32-byte random secret, base64url without padding (43 characters).
pub fn random_secret() -> Result<String, SecretError> {
    let mut bytes = [0u8; SECRET_BYTES];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| SecretError)?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

/// The sha256 of `bytes`.
pub(super) fn sha256(bytes: &[u8]) -> impl AsRef<[u8]> {
    digest(&SHA256, bytes)
}

/// The lowercase hex sha256 of `secret`: the only form that reaches the database.
pub fn hash_secret(secret: &str) -> String {
    sha256(secret.as_bytes())
        .as_ref()
        .iter()
        .fold(String::with_capacity(64), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

/// Constant-time comparison of a presented secret against a stored hash.
pub fn secret_matches_hash(secret: &str, stored_hash: &str) -> bool {
    crate::auth::constant_time_eq(hash_secret(secret).as_bytes(), stored_hash.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_are_43_base64url_chars_and_differ() {
        let a = random_secret().unwrap();
        let b = random_secret().unwrap();
        assert_eq!(a.len(), 43);
        assert!(
            a.bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
        );
        assert_ne!(a, b);
    }

    #[test]
    fn hash_is_lowercase_hex_sha256() {
        assert_eq!(
            hash_secret("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn matches_only_its_own_hash() {
        let stored = hash_secret("right");
        assert!(secret_matches_hash("right", &stored));
        assert!(!secret_matches_hash("wrong", &stored));
        assert!(!secret_matches_hash("right", ""));
    }
}
