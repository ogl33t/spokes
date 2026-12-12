//! Google sign-in (`OpenID` Connect authorization code flow with PKCE).
//!
//! The ID token's RS256 signature is checked against Google's published keys
//! before its claims are trusted (the keys are in `google_keys`). Only
//! when those keys cannot be fetched and none is cached for the token is it
//! accepted on its claims alone, with a warning in the log: it still came
//! straight from Google's token endpoint over TLS (`OpenID` Connect Core
//! 3.1.3.7). Google's access token is dropped as soon as the response is read.

use std::fmt;
use std::time::Duration;

use reqwest::header::{ACCEPT, CONTENT_TYPE};
use reqwest::{Url, redirect};
use serde::Deserialize;
use serde_json::Value;

use super::google_keys::{SignatureCheck, SigningKeys, decode_segment};

/// Seconds of clock skew allowed when checking `exp`.
const EXP_LEEWAY_SECS: i64 = 60;

/// How long a call to Google's token endpoint may take.
const TOKEN_TIMEOUT: Duration = Duration::from_secs(15);

/// Where Google's endpoints are and which issuers its ID tokens may name.
#[derive(Debug, Clone)]
pub struct GoogleEndpoints {
    pub authorization_endpoint: Url,
    pub token_endpoint: Url,
    /// The keys Google signs ID tokens with, as a JSON Web Key Set.
    pub jwks_uri: Url,
    pub issuers: Vec<String>,
}

impl GoogleEndpoints {
    /// Google's production endpoints.
    pub fn google() -> Self {
        Self {
            authorization_endpoint: Url::parse("https://accounts.google.com/o/oauth2/v2/auth")
                .expect("constant URL"),
            token_endpoint: Url::parse("https://oauth2.googleapis.com/token")
                .expect("constant URL"),
            jwks_uri: Url::parse("https://www.googleapis.com/oauth2/v3/certs")
                .expect("constant URL"),
            issuers: vec![
                "https://accounts.google.com".to_owned(),
                "accounts.google.com".to_owned(),
            ],
        }
    }
}

/// Signing in with Google failed.
#[derive(Debug, thiserror::Error)]
pub enum GoogleError {
    #[error("building the HTTP client for Google failed: {0}")]
    Client(String),
    #[error("Google's token endpoint could not be reached: {0}")]
    Unreachable(String),
    #[error("Google's token endpoint refused the code (HTTP {0})")]
    Rejected(u16),
    #[error("Google's token response is not the expected JSON")]
    MalformedResponse,
    #[error("Google's token response has no id_token")]
    MissingIdToken,
    #[error("the ID token is not a readable JWT")]
    MalformedIdToken,
    #[error("the ID token is not signed with RS256")]
    UnsupportedAlgorithm,
    #[error("the ID token's signing key is not one of Google's")]
    UnknownSigningKey,
    #[error("the ID token's signature does not match Google's key")]
    BadSignature,
    #[error("the ID token names an unexpected issuer")]
    WrongIssuer,
    #[error("the ID token was issued for another client")]
    WrongAudience,
    #[error("the ID token has expired")]
    Expired,
    #[error("the ID token's nonce does not match")]
    NonceMismatch,
    #[error("the ID token's email is not verified")]
    EmailNotVerified,
    #[error("the ID token has no email")]
    MissingEmail,
}

impl GoogleError {
    /// Whether Google could not be reached at all (as opposed to refusing).
    pub fn is_unreachable(&self) -> bool {
        matches!(self, Self::Unreachable(_))
    }
}

/// The Google OAuth client Spokes signs the owner in with. Cheap to clone;
/// Debug output never shows the secret.
#[derive(Clone)]
pub struct GoogleSignIn {
    client_id: String,
    client_secret: String,
    endpoints: GoogleEndpoints,
    http: reqwest::Client,
    keys: SigningKeys,
}

impl fmt::Debug for GoogleSignIn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GoogleSignIn")
            .field("client_id", &self.client_id)
            .field("client_secret", &"<redacted>")
            .field("endpoints", &self.endpoints)
            .finish_non_exhaustive()
    }
}

/// The ID token claims Spokes checks.
#[derive(Deserialize)]
struct Claims {
    iss: Option<String>,
    aud: Option<Value>,
    exp: Option<i64>,
    nonce: Option<String>,
    email: Option<String>,
    email_verified: Option<Value>,
}

#[derive(Deserialize)]
struct TokenResponse {
    id_token: Option<String>,
}

impl GoogleSignIn {
    /// A sign-in client for Google's production endpoints.
    pub fn new(
        client_id: impl Into<String>,
        client_secret: impl Into<String>,
    ) -> Result<Self, GoogleError> {
        Self::with_endpoints(client_id, client_secret, GoogleEndpoints::google())
    }

    /// A sign-in client for other endpoints (tests run a fake Google).
    pub fn with_endpoints(
        client_id: impl Into<String>,
        client_secret: impl Into<String>,
        endpoints: GoogleEndpoints,
    ) -> Result<Self, GoogleError> {
        let http = reqwest::Client::builder()
            .timeout(TOKEN_TIMEOUT)
            .redirect(redirect::Policy::none())
            .build()
            .map_err(|error| GoogleError::Client(error.without_url().to_string()))?;
        let keys = SigningKeys::new(endpoints.jwks_uri.clone(), http.clone());
        Ok(Self {
            client_id: client_id.into(),
            client_secret: client_secret.into(),
            endpoints,
            http,
            keys,
        })
    }

    /// The Google URL that starts a sign-in.
    pub fn authorization_url(
        &self,
        redirect_uri: &str,
        state: &str,
        nonce: &str,
        code_challenge: &str,
    ) -> Url {
        let mut url = self.endpoints.authorization_endpoint.clone();
        url.query_pairs_mut()
            .append_pair("client_id", &self.client_id)
            .append_pair("redirect_uri", redirect_uri)
            .append_pair("response_type", "code")
            .append_pair("scope", "openid email")
            .append_pair("state", state)
            .append_pair("nonce", nonce)
            .append_pair("code_challenge", code_challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("prompt", "select_account");
        url
    }

    /// Trades Google's code for an ID token, checks its signature and its
    /// claims and returns the verified email.
    pub async fn exchange(
        &self,
        code: &str,
        code_verifier: &str,
        redirect_uri: &str,
        expected_nonce: &str,
    ) -> Result<String, GoogleError> {
        let body = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("grant_type", "authorization_code")
            .append_pair("code", code)
            .append_pair("code_verifier", code_verifier)
            .append_pair("redirect_uri", redirect_uri)
            .append_pair("client_id", &self.client_id)
            .append_pair("client_secret", &self.client_secret)
            .finish();
        let response = self
            .http
            .post(self.endpoints.token_endpoint.clone())
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(ACCEPT, "application/json")
            .body(body)
            .send()
            .await
            .map_err(|error| GoogleError::Unreachable(error.without_url().to_string()))?;
        let status = response.status();
        if !status.is_success() {
            return Err(GoogleError::Rejected(status.as_u16()));
        }
        let bytes = response
            .bytes()
            .await
            .map_err(|error| GoogleError::Unreachable(error.without_url().to_string()))?;
        let token: TokenResponse =
            serde_json::from_slice(&bytes).map_err(|_| GoogleError::MalformedResponse)?;
        let id_token = token.id_token.ok_or(GoogleError::MissingIdToken)?;
        self.check_signature(&id_token).await?;
        let expected = Expected {
            issuers: &self.endpoints.issuers,
            client_id: &self.client_id,
            nonce: expected_nonce,
            now: chrono::Utc::now().timestamp(),
        };
        check_id_token(&id_token, &expected)
    }

    /// Refuses an ID token that Google's keys did not sign. When the keys
    /// cannot be fetched and none is cached for the token, the token passes
    /// on to the claim checks unverified, with a warning.
    async fn check_signature(&self, id_token: &str) -> Result<(), GoogleError> {
        match self.keys.check_signature(id_token).await? {
            SignatureCheck::Verified => {}
            SignatureCheck::KeysUnavailable(reason) => {
                tracing::warn!(
                    %reason,
                    "Google's signing keys are unavailable: accepting the ID token without a signature check, on its claims and the TLS connection to Google's token endpoint"
                );
            }
        }
        Ok(())
    }
}

/// What a valid ID token must say.
struct Expected<'a> {
    issuers: &'a [String],
    client_id: &'a str,
    nonce: &'a str,
    now: i64,
}

/// Decodes the JWT payload and checks `iss`, `aud`, `exp`, `nonce` and
/// `email_verified`; returns the email. The signature is checked before this.
fn check_id_token(id_token: &str, expected: &Expected<'_>) -> Result<String, GoogleError> {
    let claims = decode_payload(id_token)?;
    let issuer_ok = claims
        .iss
        .as_deref()
        .is_some_and(|iss| expected.issuers.iter().any(|known| known == iss));
    if !issuer_ok {
        return Err(GoogleError::WrongIssuer);
    }
    if !audience_contains(claims.aud.as_ref(), expected.client_id) {
        return Err(GoogleError::WrongAudience);
    }
    match claims.exp {
        Some(exp) if exp + EXP_LEEWAY_SECS > expected.now => {}
        _ => return Err(GoogleError::Expired),
    }
    if claims.nonce.as_deref() != Some(expected.nonce) {
        return Err(GoogleError::NonceMismatch);
    }
    if !is_true(claims.email_verified.as_ref()) {
        return Err(GoogleError::EmailNotVerified);
    }
    claims
        .email
        .filter(|email| !email.trim().is_empty())
        .ok_or(GoogleError::MissingEmail)
}

fn decode_payload(id_token: &str) -> Result<Claims, GoogleError> {
    let mut parts = id_token.split('.');
    let (Some(_header), Some(payload), Some(_signature), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(GoogleError::MalformedIdToken);
    };
    serde_json::from_slice(&decode_segment(payload)?).map_err(|_| GoogleError::MalformedIdToken)
}

/// `aud` is a string or an array of strings.
fn audience_contains(aud: Option<&Value>, client_id: &str) -> bool {
    match aud {
        Some(Value::String(aud)) => aud == client_id,
        Some(Value::Array(auds)) => auds.iter().any(|aud| aud.as_str() == Some(client_id)),
        _ => false,
    }
}

/// `email_verified` is `true`, or the string `"true"` as Google once sent it.
fn is_true(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(flag)) => flag == "true",
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use serde_json::json;

    const CLIENT: &str = "client-123.apps.googleusercontent.com";
    const NONCE: &str = "nonce-abc";
    const NOW: i64 = 1_800_000_000;

    fn token(claims: &Value) -> String {
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
        let payload = URL_SAFE_NO_PAD.encode(claims.to_string());
        format!("{header}.{payload}.not-a-real-signature")
    }

    fn good() -> Value {
        json!({
            "iss": "https://accounts.google.com",
            "aud": CLIENT,
            "exp": NOW + 300,
            "nonce": NONCE,
            "email": "owner@example.com",
            "email_verified": true
        })
    }

    fn check(claims: &Value) -> Result<String, GoogleError> {
        let issuers = GoogleEndpoints::google().issuers;
        let expected = Expected {
            issuers: &issuers,
            client_id: CLIENT,
            nonce: NONCE,
            now: NOW,
        };
        check_id_token(&token(claims), &expected)
    }

    fn with(key: &str, value: Value) -> Value {
        let mut claims = good();
        claims[key] = value;
        claims
    }

    fn without(key: &str) -> Value {
        let mut claims = good();
        claims.as_object_mut().unwrap().remove(key);
        claims
    }

    #[test]
    fn good_token_yields_the_email() {
        assert_eq!(check(&good()).unwrap(), "owner@example.com");
    }

    #[test]
    fn issuer_without_scheme_is_accepted_and_others_refused() {
        assert!(check(&with("iss", json!("accounts.google.com"))).is_ok());
        assert!(matches!(
            check(&with("iss", json!("https://evil.example"))),
            Err(GoogleError::WrongIssuer)
        ));
        assert!(matches!(
            check(&without("iss")),
            Err(GoogleError::WrongIssuer)
        ));
    }

    #[test]
    fn audience_string_or_array() {
        assert!(check(&with("aud", json!(["other", CLIENT]))).is_ok());
        assert!(matches!(
            check(&with("aud", json!("other"))),
            Err(GoogleError::WrongAudience)
        ));
        assert!(matches!(
            check(&with("aud", json!(["other"]))),
            Err(GoogleError::WrongAudience)
        ));
        assert!(matches!(
            check(&without("aud")),
            Err(GoogleError::WrongAudience)
        ));
    }

    #[test]
    fn expiry_has_leeway() {
        assert!(check(&with("exp", json!(NOW - 30))).is_ok());
        assert!(matches!(
            check(&with("exp", json!(NOW - 61))),
            Err(GoogleError::Expired)
        ));
        assert!(matches!(check(&without("exp")), Err(GoogleError::Expired)));
    }

    #[test]
    fn nonce_must_match() {
        assert!(matches!(
            check(&with("nonce", json!("other"))),
            Err(GoogleError::NonceMismatch)
        ));
        assert!(matches!(
            check(&without("nonce")),
            Err(GoogleError::NonceMismatch)
        ));
    }

    #[test]
    fn email_must_be_verified_and_present() {
        assert!(check(&with("email_verified", json!("true"))).is_ok());
        assert!(matches!(
            check(&with("email_verified", json!(false))),
            Err(GoogleError::EmailNotVerified)
        ));
        assert!(matches!(
            check(&without("email_verified")),
            Err(GoogleError::EmailNotVerified)
        ));
        assert!(matches!(
            check(&without("email")),
            Err(GoogleError::MissingEmail)
        ));
    }

    #[test]
    fn malformed_tokens_are_refused() {
        let issuers = GoogleEndpoints::google().issuers;
        let expected = Expected {
            issuers: &issuers,
            client_id: CLIENT,
            nonce: NONCE,
            now: NOW,
        };
        for bad in ["", "a.b", "a.b.c.d", "a.!!!.c", "a.bm90LWpzb24.c"] {
            assert!(
                matches!(
                    check_id_token(bad, &expected),
                    Err(GoogleError::MalformedIdToken)
                ),
                "{bad}"
            );
        }
    }

    #[test]
    fn authorization_url_asks_for_code_with_pkce() {
        let google = GoogleSignIn::new(CLIENT, "secret").unwrap();
        let (state, nonce, challenge) = (
            crate::oauth::random_secret().unwrap(),
            crate::oauth::random_secret().unwrap(),
            crate::oauth::random_secret().unwrap(),
        );
        let url = google.authorization_url(
            "https://spokes.example/oauth/google/callback",
            &state,
            &nonce,
            &challenge,
        );
        assert!(
            url.as_str()
                .starts_with("https://accounts.google.com/o/oauth2/v2/auth?")
        );
        let pairs: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(pairs["response_type"], "code");
        assert_eq!(pairs["scope"], "openid email");
        assert_eq!(pairs["code_challenge_method"], "S256");
        assert_eq!(pairs["prompt"], "select_account");
        assert_eq!(pairs["state"], state);
        assert_eq!(pairs["nonce"], nonce);
        assert_eq!(pairs["code_challenge"], challenge);
        assert_eq!(pairs["client_id"], CLIENT);
        assert_eq!(
            pairs["redirect_uri"],
            "https://spokes.example/oauth/google/callback"
        );
    }

    #[test]
    fn debug_redacts_the_secret() {
        let google = GoogleSignIn::new(CLIENT, "hunter2-secret").unwrap();
        assert!(!format!("{google:?}").contains("hunter2-secret"));
    }
}
