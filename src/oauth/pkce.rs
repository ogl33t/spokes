//! PKCE (RFC 7636), `S256` only.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;

use super::secrets::{SecretError, random_secret, sha256};

/// The only code challenge method Spokes accepts.
pub const S256: &str = "S256";

/// Length of an `S256` challenge: base64url without padding of 32 bytes.
const CHALLENGE_CHARS: usize = 43;

/// A verifier and its `S256` challenge.
pub struct PkcePair {
    pub verifier: String,
    pub challenge: String,
}

impl PkcePair {
    /// A fresh random verifier and its challenge.
    pub fn generate() -> Result<Self, SecretError> {
        let verifier = random_secret()?;
        let challenge = challenge_for(&verifier);
        Ok(Self {
            verifier,
            challenge,
        })
    }
}

/// base64url-nopad(sha256(verifier)).
pub fn challenge_for(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(sha256(verifier.as_bytes()))
}

/// 43..=128 characters of `[A-Za-z0-9-._~]`.
pub fn is_valid_verifier(verifier: &str) -> bool {
    (43..=128).contains(&verifier.len())
        && verifier
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'.' | b'_' | b'~'))
}

/// Whether `challenge` has the shape of an `S256` challenge.
pub fn is_valid_challenge(challenge: &str) -> bool {
    challenge.len() == CHALLENGE_CHARS
        && challenge
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

/// Whether `verifier` is well formed and hashes to `challenge` (constant-time compare).
pub fn verifies(verifier: &str, challenge: &str) -> bool {
    is_valid_verifier(verifier)
        && crate::auth::constant_time_eq(challenge_for(verifier).as_bytes(), challenge.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    const RFC_VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
    const RFC_CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";

    #[test]
    fn rfc_7636_appendix_b_vector() {
        assert_eq!(challenge_for(RFC_VERIFIER), RFC_CHALLENGE);
        assert!(verifies(RFC_VERIFIER, RFC_CHALLENGE));
        assert!(is_valid_challenge(RFC_CHALLENGE));
    }

    #[test]
    fn wrong_verifier_does_not_verify() {
        let other = "eBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert!(!verifies(other, RFC_CHALLENGE));
    }

    #[test]
    fn verifier_length_and_alphabet() {
        assert!(is_valid_verifier(&"a".repeat(43)));
        assert!(is_valid_verifier(&"a".repeat(128)));
        assert!(!is_valid_verifier(&"a".repeat(42)));
        assert!(!is_valid_verifier(&"a".repeat(129)));
        assert!(is_valid_verifier(&format!("{}-._~", "a".repeat(40))));
        assert!(!is_valid_verifier(&format!("{}+", "a".repeat(43))));
        // Too short even though it hashes to something.
        let short = "abc";
        assert!(!verifies(short, &challenge_for(short)));
    }

    #[test]
    fn challenge_shape() {
        assert!(!is_valid_challenge("short"));
        assert!(!is_valid_challenge(&format!("{}=", &RFC_CHALLENGE[..42])));
    }

    #[test]
    fn generated_pairs_verify() {
        let pair = PkcePair::generate().unwrap();
        assert!(verifies(&pair.verifier, &pair.challenge));
    }
}
