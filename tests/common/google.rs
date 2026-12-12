//! A fake Google for the sign-in tests: its token endpoint, which signs ID
//! tokens, and its signing keys (JWKS). The two RSA keys in
//! `tests/fixtures/oauth/` were generated for these tests and sign nothing else.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::http::header::CACHE_CONTROL;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use reqwest::Url;
use ring::rand::SystemRandom;
use ring::signature::{RSA_PKCS1_SHA256, RsaKeyPair, RsaPublicKeyComponents};
use serde_json::{Value, json};
use spokes::oauth::GoogleEndpoints;
use spokes::oauth::pkce::challenge_for;

/// A throwaway RSA key the fake Google can sign with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestKey {
    A,
    B,
}

impl TestKey {
    /// The key id this key is published under.
    pub fn kid(self) -> &'static str {
        match self {
            Self::A => "test-key-a",
            Self::B => "test-key-b",
        }
    }

    fn pair(self) -> RsaKeyPair {
        let pkcs8: &[u8] = match self {
            Self::A => include_bytes!("../fixtures/oauth/test-signing-key-a.pk8"),
            Self::B => include_bytes!("../fixtures/oauth/test-signing-key-b.pk8"),
        };
        RsaKeyPair::from_pkcs8(pkcs8).expect("test key is PKCS#8 RSA")
    }

    fn public(self) -> RsaPublicKeyComponents<Vec<u8>> {
        RsaPublicKeyComponents::from(self.pair().public())
    }

    /// The public key as Google publishes one (a JWK).
    pub fn jwk(self) -> Value {
        let public = self.public();
        json!({
            "kty": "RSA",
            "alg": "RS256",
            "use": "sig",
            "kid": self.kid(),
            "n": URL_SAFE_NO_PAD.encode(public.n),
            "e": URL_SAFE_NO_PAD.encode(public.e)
        })
    }

    /// The RS256 (PKCS#1 v1.5, SHA-256) signature of `message`.
    fn sign(self, message: &[u8]) -> Vec<u8> {
        let pair = self.pair();
        let mut signature = vec![0; pair.public().modulus_len()];
        pair.sign(
            &RSA_PKCS1_SHA256,
            &SystemRandom::new(),
            message,
            &mut signature,
        )
        .expect("sign with the test key");
        signature
    }
}

/// How the fake Google makes its ID tokens. Every kind carries claims that
/// pass the claim checks, so only the signature check can refuse one.
#[derive(Debug, Clone)]
pub enum IdTokenKind {
    /// RS256, signed by `key`, with `kid` in the header.
    Signed { key: TestKey, kid: String },
    /// Signed by key A, then the payload replaced by one naming another `sub`.
    TamperedPayload,
    /// `alg: none` with an empty signature.
    AlgNone,
    /// `alg: HS256`, an HMAC keyed with key A's public modulus.
    Hs256,
}

impl IdTokenKind {
    /// A token signed by `key` under its own key id.
    pub fn signed_by(key: TestKey) -> Self {
        Self::Signed {
            key,
            kid: key.kid().to_owned(),
        }
    }

    fn token(&self, claims: &Value) -> String {
        let encode = |json: &Value| URL_SAFE_NO_PAD.encode(json.to_string());
        let jwt = |header: &Value, payload: &Value, signature: &[u8]| {
            format!(
                "{}.{}.{}",
                encode(header),
                encode(payload),
                URL_SAFE_NO_PAD.encode(signature)
            )
        };
        let rs256 = |key: TestKey, kid: &str| {
            let header = json!({ "alg": "RS256", "kid": kid, "typ": "JWT" });
            let signing_input = format!("{}.{}", encode(&header), encode(claims));
            (header, key.sign(signing_input.as_bytes()))
        };
        match self {
            Self::Signed { key, kid } => {
                let (header, signature) = rs256(*key, kid);
                jwt(&header, claims, &signature)
            }
            Self::TamperedPayload => {
                let (header, signature) = rs256(TestKey::A, TestKey::A.kid());
                let mut tampered = claims.clone();
                tampered["sub"] = json!("someone-else");
                jwt(&header, &tampered, &signature)
            }
            Self::AlgNone => {
                let header = json!({ "alg": "none", "kid": TestKey::A.kid(), "typ": "JWT" });
                jwt(&header, claims, b"")
            }
            Self::Hs256 => {
                let header = json!({ "alg": "HS256", "kid": TestKey::A.kid(), "typ": "JWT" });
                let signing_input = format!("{}.{}", encode(&header), encode(claims));
                let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &TestKey::A.public().n);
                let mac = ring::hmac::sign(&key, signing_input.as_bytes());
                jwt(&header, claims, mac.as_ref())
            }
        }
    }
}

/// What the fake Google answers at its keys (JWKS) endpoint.
#[derive(Debug, Clone)]
pub enum KeysAnswer {
    /// These keys, with `Cache-Control: max-age` when given.
    Keys {
        keys: Vec<TestKey>,
        max_age: Option<u32>,
    },
    /// An error status with no keys.
    Status(u16),
    /// A 200 with this body.
    Body(&'static str),
}

impl KeysAnswer {
    /// These keys, fresh for an hour.
    pub fn keys(keys: &[TestKey]) -> Self {
        Self::Keys {
            keys: keys.to_vec(),
            max_age: Some(3600),
        }
    }
}

/// What the fake Google remembers about a code it handed out.
#[derive(Debug, Clone)]
pub struct GoogleGrant {
    pub email: String,
    pub nonce: String,
    pub code_challenge: String,
    pub redirect_uri: String,
}

struct FakeState {
    client_id: String,
    client_secret: String,
    grants: Mutex<HashMap<String, GoogleGrant>>,
    id_tokens: Mutex<IdTokenKind>,
    keys: Mutex<KeysAnswer>,
    key_fetches: AtomicUsize,
}

/// A running fake Google. It starts out signing with key A and publishing
/// key A.
#[derive(Clone)]
pub struct FakeGoogle {
    pub addr: SocketAddr,
    state: Arc<FakeState>,
}

impl FakeGoogle {
    /// Starts the fake for one OAuth client.
    pub async fn start(client_id: &str, client_secret: &str) -> Self {
        let state = Arc::new(FakeState {
            client_id: client_id.to_owned(),
            client_secret: client_secret.to_owned(),
            grants: Mutex::default(),
            id_tokens: Mutex::new(IdTokenKind::signed_by(TestKey::A)),
            keys: Mutex::new(KeysAnswer::keys(&[TestKey::A])),
            key_fetches: AtomicUsize::new(0),
        });
        let app = Router::new()
            .route("/token", post(token))
            .route("/certs", get(certs))
            .with_state(Arc::clone(&state));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { addr, state }
    }

    /// Where a sign-in client finds this fake.
    pub fn endpoints(&self) -> GoogleEndpoints {
        let url = |path: &str| Url::parse(&format!("http://{}{path}", self.addr)).unwrap();
        GoogleEndpoints {
            authorization_endpoint: url("/authorize"),
            token_endpoint: url("/token"),
            jwks_uri: url("/certs"),
            issuers: GoogleEndpoints::google().issuers,
        }
    }

    /// Hands out `code`: the token endpoint will redeem it once.
    pub fn grant(&self, code: &str, grant: GoogleGrant) {
        self.state
            .grants
            .lock()
            .unwrap()
            .insert(code.to_owned(), grant);
    }

    /// Changes how ID tokens are made from now on.
    pub fn issue(&self, kind: IdTokenKind) {
        *self.state.id_tokens.lock().unwrap() = kind;
    }

    /// Changes what the keys endpoint answers from now on.
    pub fn publish(&self, answer: KeysAnswer) {
        *self.state.keys.lock().unwrap() = answer;
    }

    /// How many times the keys endpoint has been asked.
    pub fn key_fetches(&self) -> usize {
        self.state.key_fetches.load(Ordering::SeqCst)
    }
}

/// Google's token endpoint: checks the client, the code and the PKCE
/// verifier, then answers with an ID token.
async fn token(State(state): State<Arc<FakeState>>, body: Bytes) -> (StatusCode, String) {
    let form: HashMap<String, String> = url::form_urlencoded::parse(&body).into_owned().collect();
    let refuse = || {
        (
            StatusCode::BAD_REQUEST,
            json!({ "error": "invalid_grant" }).to_string(),
        )
    };
    let field = |key: &str| form.get(key).map(String::as_str).unwrap_or_default();
    if field("grant_type") != "authorization_code"
        || field("client_id") != state.client_id
        || field("client_secret") != state.client_secret
    {
        return refuse();
    }
    let Some(grant) = state.grants.lock().unwrap().remove(field("code")) else {
        return refuse();
    };
    if challenge_for(field("code_verifier")) != grant.code_challenge
        || field("redirect_uri") != grant.redirect_uri
    {
        return refuse();
    }
    let now = chrono::Utc::now().timestamp();
    let claims = json!({
        "iss": "https://accounts.google.com",
        "aud": state.client_id,
        "sub": "1234567890",
        "iat": now,
        "exp": now + 3600,
        "nonce": grant.nonce,
        "email": grant.email,
        "email_verified": true
    });
    let id_token = state.id_tokens.lock().unwrap().token(&claims);
    let response = json!({
        "access_token": "ya29.google-access-token-that-spokes-drops",
        "expires_in": 3599,
        "token_type": "Bearer",
        "scope": "openid email",
        "id_token": id_token
    });
    (StatusCode::OK, response.to_string())
}

/// Google's keys endpoint (JWKS).
async fn certs(State(state): State<Arc<FakeState>>) -> Response {
    state.key_fetches.fetch_add(1, Ordering::SeqCst);
    match state.keys.lock().unwrap().clone() {
        KeysAnswer::Status(status) => StatusCode::from_u16(status).unwrap().into_response(),
        KeysAnswer::Body(body) => body.into_response(),
        KeysAnswer::Keys { keys, max_age } => {
            let jwks: Vec<Value> = keys.into_iter().map(TestKey::jwk).collect();
            let body = json!({ "keys": jwks }).to_string();
            match max_age {
                Some(seconds) => (
                    [(
                        CACHE_CONTROL,
                        format!("public, max-age={seconds}, must-revalidate, no-transform"),
                    )],
                    body,
                )
                    .into_response(),
                None => body.into_response(),
            }
        }
    }
}
