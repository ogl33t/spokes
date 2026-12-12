//! Google's ID token signing keys (JWKS) and the RS256 signature check
//! (as recipe-vault D-121).
//!
//! The keys are cached in memory by `kid`. They are fetched again when the
//! cache is older than the response's `Cache-Control: max-age`, and when a
//! token names a `kid` the cache does not hold: at most one fetch per token.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use reqwest::Url;
use reqwest::header::{ACCEPT, CACHE_CONTROL, HeaderMap};
use ring::signature::{RSA_PKCS1_2048_8192_SHA256, RsaPublicKeyComponents};
use serde::Deserialize;
use serde_json::Value;

use super::google::GoogleError;

/// The only signing algorithm Google's ID tokens use, and the only one
/// accepted.
const RS256: &str = "RS256";

/// How long a fetch of Google's keys may take. Shorter than the token
/// exchange: it sits inside the sign-in redirect.
const KEYS_TIMEOUT: Duration = Duration::from_secs(5);

/// How long fetched keys count as fresh when the response does not say.
const DEFAULT_MAX_AGE: Duration = Duration::from_secs(60 * 60);

/// The longest fetched keys count as fresh, whatever the response says.
const LONGEST_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// What the signature check found for a token that was not refused.
#[derive(Debug)]
pub(super) enum SignatureCheck {
    /// The signature was made by one of Google's keys.
    Verified,
    /// Google's keys could not be fetched and no cached key has the token's
    /// `kid`, so the signature could not be checked either way.
    KeysUnavailable(KeysUnavailable),
}

/// Why Google's keys could not be fetched.
#[derive(Debug, thiserror::Error)]
pub(super) enum KeysUnavailable {
    #[error("Google's keys endpoint could not be reached: {0}")]
    Unreachable(String),
    #[error("Google's keys endpoint answered HTTP {0}")]
    Status(u16),
    #[error("Google's keys response is not a JSON Web Key Set")]
    Malformed,
}

/// Google's signing keys. Cheap to clone; clones share one cache.
#[derive(Clone)]
pub(super) struct SigningKeys {
    jwks_uri: Url,
    http: reqwest::Client,
    cache: Arc<Mutex<Cache>>,
}

#[derive(Default)]
struct Cache {
    keys: HashMap<String, RsaKey>,
    /// `None` until the first successful fetch.
    fresh_until: Option<Instant>,
}

impl SigningKeys {
    pub(super) fn new(jwks_uri: Url, http: reqwest::Client) -> Self {
        Self {
            jwks_uri,
            http,
            cache: Arc::default(),
        }
    }

    /// Checks the ID token's RS256 signature against Google's keys.
    ///
    /// # Errors
    /// [`GoogleError::MalformedIdToken`] when the token is not a JWT,
    /// [`GoogleError::UnsupportedAlgorithm`] when its `alg` is not RS256,
    /// [`GoogleError::UnknownSigningKey`] when it names no `kid` or one
    /// Google does not publish, and [`GoogleError::BadSignature`] when the
    /// key it names did not sign it.
    pub(super) async fn check_signature(
        &self,
        id_token: &str,
    ) -> Result<SignatureCheck, GoogleError> {
        let token = SignedToken::parse(id_token)?;
        match self.key_for(&token.kid).await {
            Ok(Some(key)) if key.signed(&token) => Ok(SignatureCheck::Verified),
            Ok(Some(_)) => Err(GoogleError::BadSignature),
            Ok(None) => Err(GoogleError::UnknownSigningKey),
            Err(unavailable) => Ok(SignatureCheck::KeysUnavailable(unavailable)),
        }
    }

    /// The key published as `kid`, or `None` when Google publishes no such
    /// key. Fetches the keys at most once: when the cache is stale, or else
    /// when it does not hold `kid`.
    ///
    /// # Errors
    /// [`KeysUnavailable`] when `kid` is not cached and the fetch failed.
    async fn key_for(&self, kid: &str) -> Result<Option<RsaKey>, KeysUnavailable> {
        let refreshed = if self.is_stale() {
            Some(self.refresh().await)
        } else {
            None
        };
        if let Some(key) = self.cached(kid) {
            if let Some(Err(error)) = &refreshed {
                tracing::warn!(%error, "Google's signing keys could not be refreshed; checking against the cached key");
            }
            return Ok(Some(key));
        }
        match refreshed {
            Some(outcome) => outcome?,
            None => self.refresh().await?,
        }
        Ok(self.cached(kid))
    }

    fn is_stale(&self) -> bool {
        self.cache()
            .fresh_until
            .is_none_or(|fresh_until| Instant::now() >= fresh_until)
    }

    fn cached(&self, kid: &str) -> Option<RsaKey> {
        self.cache().keys.get(kid).cloned()
    }

    /// Fetches Google's keys and replaces the cache with them.
    async fn refresh(&self) -> Result<(), KeysUnavailable> {
        let unreachable =
            |error: reqwest::Error| KeysUnavailable::Unreachable(error.without_url().to_string());
        let response = self
            .http
            .get(self.jwks_uri.clone())
            .header(ACCEPT, "application/json")
            .timeout(KEYS_TIMEOUT)
            .send()
            .await
            .map_err(unreachable)?;
        let status = response.status();
        if !status.is_success() {
            return Err(KeysUnavailable::Status(status.as_u16()));
        }
        let fresh_for = fresh_for(response.headers());
        let body = response.bytes().await.map_err(unreachable)?;
        let keys = parse_jwks(&body).ok_or(KeysUnavailable::Malformed)?;
        let mut cache = self.cache();
        cache.keys = keys;
        cache.fresh_until = Some(Instant::now() + fresh_for);
        Ok(())
    }

    /// The cache holds plain data, so a panic elsewhere cannot leave it
    /// half-written: a poisoned lock is still usable.
    fn cache(&self) -> MutexGuard<'_, Cache> {
        self.cache.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// An RSA public key from a JWK: modulus and exponent, big-endian without
/// leading zeros.
#[derive(Clone)]
struct RsaKey {
    n: Vec<u8>,
    e: Vec<u8>,
}

impl RsaKey {
    /// Whether this key made the token's signature (PKCS#1 v1.5, SHA-256).
    fn signed(&self, token: &SignedToken<'_>) -> bool {
        RsaPublicKeyComponents {
            n: self.n.as_slice(),
            e: self.e.as_slice(),
        }
        .verify(
            &RSA_PKCS1_2048_8192_SHA256,
            token.signing_input.as_bytes(),
            &token.signature,
        )
        .is_ok()
    }
}

/// The parts of an RS256 JWT the signature check needs.
struct SignedToken<'a> {
    /// `header.payload`, exactly as sent: what the signature covers.
    signing_input: &'a str,
    kid: String,
    signature: Vec<u8>,
}

#[derive(Deserialize)]
struct Header {
    alg: Option<String>,
    kid: Option<String>,
}

impl<'a> SignedToken<'a> {
    fn parse(id_token: &'a str) -> Result<Self, GoogleError> {
        let mut parts = id_token.split('.');
        let (Some(header), Some(_payload), Some(signature), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(GoogleError::MalformedIdToken);
        };
        let header: Header = serde_json::from_slice(&decode_segment(header)?)
            .map_err(|_| GoogleError::MalformedIdToken)?;
        if header.alg.as_deref() != Some(RS256) {
            return Err(GoogleError::UnsupportedAlgorithm);
        }
        let kid = header
            .kid
            .filter(|kid| !kid.is_empty())
            .ok_or(GoogleError::UnknownSigningKey)?;
        Ok(Self {
            signing_input: &id_token[..id_token.len() - signature.len() - 1],
            kid,
            signature: decode_segment(signature)?,
        })
    }
}

/// Decodes one base64url segment of a JWT, with or without padding.
pub(super) fn decode_segment(segment: &str) -> Result<Vec<u8>, GoogleError> {
    URL_SAFE_NO_PAD
        .decode(segment.trim_end_matches('='))
        .map_err(|_| GoogleError::MalformedIdToken)
}

/// How long the keys of a response with these headers count as fresh.
fn fresh_for(headers: &HeaderMap) -> Duration {
    max_age(headers)
        .unwrap_or(DEFAULT_MAX_AGE)
        .min(LONGEST_MAX_AGE)
}

/// The `max-age` of a response's `Cache-Control`, when it has one.
fn max_age(headers: &HeaderMap) -> Option<Duration> {
    headers
        .get_all(CACHE_CONTROL)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .find_map(|directive| {
            let (name, seconds) = directive.split_once('=')?;
            if !name.trim().eq_ignore_ascii_case("max-age") {
                return None;
            }
            seconds.trim().parse().ok().map(Duration::from_secs)
        })
}

#[derive(Deserialize)]
struct Jwks {
    keys: Vec<Value>,
}

#[derive(Deserialize)]
struct Jwk {
    kty: Option<String>,
    kid: Option<String>,
    alg: Option<String>,
    #[serde(rename = "use")]
    usage: Option<String>,
    n: Option<String>,
    e: Option<String>,
}

/// The RS256 signing keys of a JSON Web Key Set, by `kid`; `None` when the
/// body is not a key set. An entry that is not a usable RS256 signing key is
/// left out.
fn parse_jwks(body: &[u8]) -> Option<HashMap<String, RsaKey>> {
    let jwks: Jwks = serde_json::from_slice(body).ok()?;
    let keys = jwks
        .keys
        .into_iter()
        .filter_map(|entry| serde_json::from_value::<Jwk>(entry).ok())
        .filter_map(signing_key)
        .collect();
    Some(keys)
}

fn signing_key(jwk: Jwk) -> Option<(String, RsaKey)> {
    let is_rsa = jwk.kty.as_deref() == Some("RSA");
    let signs = jwk.usage.as_deref().is_none_or(|usage| usage == "sig");
    let is_rs256 = jwk.alg.as_deref().is_none_or(|alg| alg == RS256);
    if !(is_rsa && signs && is_rs256) {
        return None;
    }
    let kid = jwk.kid.filter(|kid| !kid.is_empty())?;
    let n = big_endian(&jwk.n?)?;
    let e = big_endian(&jwk.e?)?;
    Some((kid, RsaKey { n, e }))
}

/// A base64url big-endian integer without its leading zero bytes; `None`
/// when it is not base64url or is zero.
fn big_endian(encoded: &str) -> Option<Vec<u8>> {
    let bytes = URL_SAFE_NO_PAD.decode(encoded.trim_end_matches('=')).ok()?;
    let first = bytes.iter().position(|byte| *byte != 0)?;
    Some(bytes[first..].to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::HeaderValue;
    use serde_json::json;

    fn encode(json: &Value) -> String {
        URL_SAFE_NO_PAD.encode(json.to_string())
    }

    fn token_with_header(header: &Value) -> String {
        format!("{}.{}.c2ln", encode(header), encode(&json!({})))
    }

    #[test]
    fn a_signed_token_keeps_what_the_signature_covers() {
        let token = token_with_header(&json!({ "alg": "RS256", "kid": "k1", "typ": "JWT" }));
        let parsed = SignedToken::parse(&token).unwrap();
        assert_eq!(parsed.kid, "k1");
        assert_eq!(parsed.signature, b"sig");
        assert_eq!(parsed.signing_input, token.rsplit_once('.').unwrap().0);
    }

    #[test]
    fn only_rs256_is_accepted() {
        for alg in [
            json!("none"),
            json!("HS256"),
            json!("rs256"),
            json!("ES256"),
            Value::Null,
        ] {
            let token = token_with_header(&json!({ "alg": alg, "kid": "k1" }));
            assert!(
                matches!(
                    SignedToken::parse(&token),
                    Err(GoogleError::UnsupportedAlgorithm)
                ),
                "{alg}"
            );
        }
    }

    #[test]
    fn a_token_must_name_its_key() {
        for header in [
            json!({ "alg": "RS256" }),
            json!({ "alg": "RS256", "kid": "" }),
        ] {
            assert!(
                matches!(
                    SignedToken::parse(&token_with_header(&header)),
                    Err(GoogleError::UnknownSigningKey)
                ),
                "{header}"
            );
        }
    }

    #[test]
    fn tokens_that_are_not_jwts_are_malformed() {
        let good_header = encode(&json!({ "alg": "RS256", "kid": "k1" }));
        for bad in [
            String::new(),
            "a.b".to_owned(),
            "a.b.c.d".to_owned(),
            "!!!.e30.c2ln".to_owned(),
            "bm90LWpzb24.e30.c2ln".to_owned(),
            format!("{good_header}.e30.!!!"),
        ] {
            assert!(
                matches!(SignedToken::parse(&bad), Err(GoogleError::MalformedIdToken)),
                "{bad}"
            );
        }
    }

    #[test]
    fn max_age_is_read_from_cache_control() {
        let headers = |value: &'static str| {
            let mut headers = HeaderMap::new();
            headers.insert(CACHE_CONTROL, HeaderValue::from_static(value));
            headers
        };
        assert_eq!(
            max_age(&headers(
                "public, max-age=21901, must-revalidate, no-transform"
            )),
            Some(Duration::from_secs(21901))
        );
        assert_eq!(
            max_age(&headers("Max-Age = 5")),
            Some(Duration::from_secs(5))
        );
        assert_eq!(max_age(&headers("no-store")), None);
        assert_eq!(max_age(&headers("max-age=soon")), None);
        assert_eq!(max_age(&HeaderMap::new()), None);
    }

    #[test]
    fn keys_are_fresh_for_max_age_an_hour_without_one_and_a_day_at_most() {
        let headers = |value: &'static str| {
            let mut headers = HeaderMap::new();
            headers.insert(CACHE_CONTROL, HeaderValue::from_static(value));
            headers
        };
        assert_eq!(
            fresh_for(&headers("public, max-age=21901")),
            Duration::from_secs(21901)
        );
        assert_eq!(fresh_for(&headers("max-age=0")), Duration::ZERO);
        assert_eq!(fresh_for(&HeaderMap::new()), DEFAULT_MAX_AGE);
        assert_eq!(fresh_for(&headers("max-age=31536000")), LONGEST_MAX_AGE);
        assert_eq!(
            fresh_for(&headers("max-age=18446744073709551615")),
            LONGEST_MAX_AGE
        );
    }

    #[test]
    fn a_key_set_keeps_only_rs256_signing_keys() {
        let body = json!({ "keys": [
            { "kty": "RSA", "alg": "RS256", "use": "sig", "kid": "full", "n": "AQAB", "e": "AQAB" },
            { "kty": "RSA", "kid": "bare", "n": "AAEAAQ", "e": "AQAB==" },
            { "kty": "EC", "kid": "curve", "n": "AQAB", "e": "AQAB" },
            { "kty": "RSA", "use": "enc", "kid": "encrypts", "n": "AQAB", "e": "AQAB" },
            { "kty": "RSA", "alg": "RS512", "kid": "other-alg", "n": "AQAB", "e": "AQAB" },
            { "kty": "RSA", "n": "AQAB", "e": "AQAB" },
            { "kty": "RSA", "kid": "no-modulus", "e": "AQAB" },
            { "kty": "RSA", "kid": "not-base64", "n": "!!!", "e": "AQAB" },
            { "kty": "RSA", "kid": "zero", "n": "AAAA", "e": "AQAB" },
            { "kty": "RSA", "kid": 7, "n": "AQAB", "e": "AQAB" },
            "not an object"
        ] })
        .to_string();
        let keys = parse_jwks(body.as_bytes()).unwrap();
        let mut kids: Vec<_> = keys.keys().map(String::as_str).collect();
        kids.sort_unstable();
        assert_eq!(kids, ["bare", "full"]);
        // Leading zero bytes and padding are dropped.
        assert_eq!(keys["bare"].n, [1, 0, 1]);
        assert_eq!(keys["bare"].e, [1, 0, 1]);
    }

    /// A token signed outside this code base, by the `openssl` command with
    /// `tests/fixtures/oauth/test-signing-key-a.pk8`, so the check is not only
    /// held against ring's own signer:
    /// `printf '%s' "$header.$payload" | openssl dgst -sha256 -sign <key>`.
    const OPENSSL_HEADER: &str = "eyJhbGciOiJSUzI1NiIsImtpZCI6InRlc3Qta2V5LWEiLCJ0eXAiOiJKV1QifQ";
    const OPENSSL_PAYLOAD: &str = "eyJpc3MiOiJodHRwczovL2FjY291bnRzLmdvb2dsZS5jb20iLCJzdWIiOiIxMjM0NTY3ODkwIiwiZW1haWwiOiJvd25lckBleGFtcGxlLmNvbSJ9";
    const OPENSSL_SIGNATURE: &str = "aOsidHPEB0MDSYj4OwInM6Nx1kj4DINCiLQNxj3KiWHIwrv3ez8NojhHFD2E9egzrbgPCy228wiRNXZG62DXciej_siQizHl9rlH7sgHW1nq18a6T8wsJacXSgYtpa19cmTVmOZccuzd2Lbexj5TbrMVsQQMajBHR_aYNwZyRerzik7ANyIuVlkmKdlrpD32UfAFxxSUNX1NOJqwSK7_1xfdv7Psz853KAdFfv3K7jylwiBcWJy9hSi9dfRWrjNwxQuIwCxFXIgoYoRmSRVz1QudCBdg2HuuGuIKBwsU5qnQ6ycdnMrcI3l7IH13MDzVV_j6ve9ESYafQjDitXF7uw";
    /// That key's public modulus, as a JWK carries it.
    const OPENSSL_KEY_N: &str = "hNlrO6trj-QbTzf1BVUDG3BOY2VVFLBCOPugWosQnpMYMcQTskKAb71AbxeX3CvrKIirdY2fuJ0CUo-rI2accnxRfptsdpvKZEwwxK5dUuHsrbj7gGOXloMga_BKDjOYOXVRq_eWCtCrXQ8tY3BAwU4p0aQHwUM50jcC8XV4Km0zVHv2jVDxDQgZyuUqC4xchdwUtCLVTXBLVPV8NOrh-yL7Qt1AGLA07SHLRk1jrOOjJArhj7sLdkUffHfzmqXuZCFcm8ShglOZzxzxP-HEoMjXG_550yirvpiBBBDVFn5kq1SjXTHpAXnyZ8HjqMd15VQTB347Pl5gncxnwNMrmQ";

    #[test]
    fn a_signature_made_by_openssl_verifies_and_a_changed_token_does_not() {
        let jwks = json!({ "keys": [
            { "kty": "RSA", "alg": "RS256", "use": "sig", "kid": "test-key-a", "n": OPENSSL_KEY_N, "e": "AQAB" }
        ] })
        .to_string();
        let key = parse_jwks(jwks.as_bytes())
            .unwrap()
            .remove("test-key-a")
            .unwrap();

        let token = format!("{OPENSSL_HEADER}.{OPENSSL_PAYLOAD}.{OPENSSL_SIGNATURE}");
        assert!(key.signed(&SignedToken::parse(&token).unwrap()));

        // Another payload under the same signature.
        let other_payload = encode(&json!({ "email": "someone-else@example.com" }));
        let token = format!("{OPENSSL_HEADER}.{other_payload}.{OPENSSL_SIGNATURE}");
        assert!(!key.signed(&SignedToken::parse(&token).unwrap()));

        // Another header under the same signature: the header is signed too.
        let other_header = encode(&json!({ "alg": "RS256", "kid": "test-key-a" }));
        let token = format!("{other_header}.{OPENSSL_PAYLOAD}.{OPENSSL_SIGNATURE}");
        assert!(!key.signed(&SignedToken::parse(&token).unwrap()));

        // A signature cut short.
        let token = format!(
            "{OPENSSL_HEADER}.{OPENSSL_PAYLOAD}.{}",
            &OPENSSL_SIGNATURE[..40]
        );
        assert!(!key.signed(&SignedToken::parse(&token).unwrap()));
    }

    #[test]
    fn a_body_that_is_not_a_key_set_is_refused_and_an_empty_set_is_not() {
        assert!(parse_jwks(b"<html>").is_none());
        assert!(parse_jwks(b"{}").is_none());
        assert!(parse_jwks(br#"{"keys":"none"}"#).is_none());
        assert!(parse_jwks(br#"{"keys":[]}"#).unwrap().is_empty());
    }
}
