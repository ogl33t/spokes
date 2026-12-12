//! Google sign-in for connectors (SPOKE-900): Spokes as its own OAuth 2.1 authorization
//! server on the public listener. Metadata, dynamic registration, the authorization code
//! flow through a fake Google, the token endpoint and `/mcp` with issued access tokens,
//! driven over HTTP against the real app with a temp database. No live network: the fake
//! Google (token endpoint and signing keys) is a small axum app on 127.0.0.1.

mod common;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use common::google::{FakeGoogle, GoogleGrant, IdTokenKind, KeysAnswer, TestKey};
use reqwest::header::{
    ACCEPT, AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, LOCATION, WWW_AUTHENTICATE,
};
use reqwest::{StatusCode, Url, redirect};
use serde_json::{Value, json};
use spokes::auth::McpToken;
use spokes::config::{Config, OAuthSettings, PublicConfig};
use spokes::oauth::pkce::challenge_for;
use spokes::oauth::{AUTH_DB_FILE, GoogleEndpoints, GoogleError, GoogleSignIn, hash_secret};
use tokio::sync::oneshot;
use tracing::subscriber::DefaultGuard;
use tracing_subscriber::fmt::MakeWriter;

const STATIC_TOKEN: &str = "test-token-0123456789abcdef0123456789abcdef";
const PROTOCOL: &str = "2025-11-25";
const GOOGLE_CLIENT_ID: &str = "spokes-test.apps.googleusercontent.com";
const GOOGLE_CLIENT_SECRET: &str = "google-test-secret-hunter2";
const ALLOWED_EMAIL: &str = "Owner@Example.com";
const CLIENT_REDIRECT: &str = "https://client.example/oauth/callback";
const VERIFIER: &str = "test-verifier-0123456789-abcdefghijklmnopqrstuvwxyz";

// ---------------------------------------------------------------------------
// Fixture

static DIRS: AtomicUsize = AtomicUsize::new(0);

fn temp_dir(name: &str) -> PathBuf {
    let n = DIRS.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("spokes-oauth-{name}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A running Spokes with both listeners and, unless `oauth` is off, Google sign-in
/// pointed at a fake Google.
struct Fixture {
    dir: PathBuf,
    /// The public listener's base URL, which is also `SPOKES_PUBLIC_URL`.
    base: String,
    lan: String,
    http: reqwest::Client,
    google: FakeGoogle,
    stop: Option<oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn fixture() -> Fixture {
    start(temp_dir("flow"), true).await
}

async fn start(dir: PathBuf, oauth: bool) -> Fixture {
    let google = FakeGoogle::start(GOOGLE_CLIENT_ID, GOOGLE_CLIENT_SECRET).await;
    start_with(dir, oauth, google).await
}

async fn start_with(dir: PathBuf, oauth: bool, google: FakeGoogle) -> Fixture {
    let lan = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let public = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (lan_addr, public_addr) = (lan.local_addr().unwrap(), public.local_addr().unwrap());
    let base = format!("http://{public_addr}");
    let config = Config {
        bind: lan_addr,
        db_path: dir.join("spokes.db"),
        allowed_hosts: None,
        allowed_origins: Vec::new(),
        tz: chrono_tz::UTC,
        backup: None,
        hints: true,
        public: Some(PublicConfig {
            bind: public_addr,
            token: McpToken::new(STATIC_TOKEN).unwrap(),
            oauth: oauth.then(|| OAuthSettings {
                public_url: base.clone(),
                google_client_id: GOOGLE_CLIENT_ID.to_owned(),
                google_client_secret: GOOGLE_CLIENT_SECRET.to_owned(),
                allowed_email: format!(" {ALLOWED_EMAIL} "),
                google: google.endpoints(),
            }),
        }),
    };
    let (stop, stopped) = oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        spokes::serve(lan, Some(public), &config, async {
            let _ = stopped.await;
        })
        .await
        .unwrap();
    });
    Fixture {
        dir,
        base,
        lan: format!("http://{lan_addr}"),
        http: reqwest::Client::builder()
            .redirect(redirect::Policy::none())
            .build()
            .unwrap(),
        google,
        stop: Some(stop),
        task: Some(task),
    }
}

/// Query parameters of a URL as a map.
fn query(url: &Url) -> HashMap<String, String> {
    url.query_pairs().into_owned().collect()
}

fn location(response: &reqwest::Response) -> Url {
    assert_eq!(response.status(), StatusCode::FOUND);
    Url::parse(response.headers()[LOCATION].to_str().unwrap()).unwrap()
}

fn form(fields: &[(&str, &str)]) -> String {
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    for (key, value) in fields {
        serializer.append_pair(key, value);
    }
    serializer.finish()
}

/// A registered client.
struct Client {
    id: String,
    secret: Option<String>,
}

/// Tokens from the token endpoint.
struct Tokens {
    access: String,
    refresh: String,
}

impl Fixture {
    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    /// Stops the server and waits for it, keeping the data directory.
    async fn shut_down(mut self) -> PathBuf {
        let _ = self.stop.take().unwrap().send(());
        self.task.take().unwrap().await.unwrap();
        std::mem::take(&mut self.dir)
    }

    /// A second connection to the auth file, as an operator's `sqlite3` would open.
    fn auth_db(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self.dir.join(AUTH_DB_FILE)).unwrap()
    }

    fn count(&self, table: &str) -> i64 {
        self.auth_db()
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    }

    async fn get_json(&self, path: &str) -> Value {
        let response = self.http.get(self.url(path)).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        serde_json::from_str(&response.text().await.unwrap()).unwrap()
    }

    async fn register_raw(&self, body: &Value) -> (StatusCode, Value) {
        let response = self
            .http
            .post(self.url("/oauth/register"))
            .header(CONTENT_TYPE, "application/json")
            .body(body.to_string())
            .send()
            .await
            .unwrap();
        let status = response.status();
        (
            status,
            serde_json::from_str(&response.text().await.unwrap()).unwrap(),
        )
    }

    async fn register(&self, method: &str) -> Client {
        let (status, body) = self
            .register_raw(&json!({
                "client_name": "Test client",
                "redirect_uris": [CLIENT_REDIRECT],
                "token_endpoint_auth_method": method,
                "grant_types": ["authorization_code", "refresh_token"],
                "response_types": ["code"]
            }))
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        Client {
            id: body["client_id"].as_str().unwrap().to_owned(),
            secret: body["client_secret"].as_str().map(str::to_owned),
        }
    }

    async fn authorize(&self, client: &Client, redirect_uri: &str) -> reqwest::Response {
        let mut url = Url::parse(&self.url("/oauth/authorize")).unwrap();
        url.query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", &client.id)
            .append_pair("redirect_uri", redirect_uri)
            .append_pair("code_challenge", &challenge_for(VERIFIER))
            .append_pair("code_challenge_method", "S256")
            .append_pair("state", "client-state-42")
            .append_pair("scope", "mcp")
            .append_pair("resource", &self.url("/mcp"));
        self.http.get(url).send().await.unwrap()
    }

    /// Authorize, sign in at the fake Google as `email`, and return where Spokes sends
    /// the browser afterwards.
    async fn sign_in(&self, client: &Client, email: &str) -> Url {
        let google = location(&self.authorize(client, CLIENT_REDIRECT).await);
        assert_eq!(
            google.origin(),
            Url::parse(&format!("http://{}", self.google.addr))
                .unwrap()
                .origin()
        );
        assert_eq!(google.path(), "/authorize");
        let params = query(&google);
        let google_code = format!("google-code-{}", params["state"]);
        self.google.grant(
            &google_code,
            GoogleGrant {
                email: email.to_owned(),
                nonce: params["nonce"].clone(),
                code_challenge: params["code_challenge"].clone(),
                redirect_uri: params["redirect_uri"].clone(),
            },
        );
        let mut callback = Url::parse(&self.url("/oauth/google/callback")).unwrap();
        callback
            .query_pairs_mut()
            .append_pair("state", &params["state"])
            .append_pair("code", &google_code);
        location(&self.http.get(callback).send().await.unwrap())
    }

    /// Signs in as the allowed email and returns the code.
    async fn code(&self, client: &Client) -> String {
        let back = self.sign_in(client, ALLOWED_EMAIL).await;
        query(&back)["code"].clone()
    }

    async fn token_raw(
        &self,
        fields: &[(&str, &str)],
        basic: Option<(&str, &str)>,
    ) -> (StatusCode, reqwest::header::HeaderMap, Value) {
        let mut request = self
            .http
            .post(self.url("/oauth/token"))
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(form(fields));
        if let Some((id, secret)) = basic {
            request = request.header(
                AUTHORIZATION,
                format!("Basic {}", STANDARD.encode(format!("{id}:{secret}"))),
            );
        }
        let response = request.send().await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let body = serde_json::from_str(&response.text().await.unwrap()).unwrap();
        (status, headers, body)
    }

    async fn redeem(&self, client: &Client, code: &str, verifier: &str) -> (StatusCode, Value) {
        let (status, _, body) = self
            .token_raw(
                &[
                    ("grant_type", "authorization_code"),
                    ("code", code),
                    ("redirect_uri", CLIENT_REDIRECT),
                    ("code_verifier", verifier),
                    ("client_id", &client.id),
                ],
                None,
            )
            .await;
        (status, body)
    }

    async fn tokens(&self, client: &Client) -> Tokens {
        let code = self.code(client).await;
        let (status, body) = self.redeem(client, &code, VERIFIER).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        tokens_from(&body)
    }

    async fn refresh(&self, client: &Client, refresh: &str) -> (StatusCode, Value) {
        let (status, _, body) = self
            .token_raw(
                &[
                    ("grant_type", "refresh_token"),
                    ("refresh_token", refresh),
                    ("client_id", &client.id),
                ],
                None,
            )
            .await;
        (status, body)
    }

    /// A JSON-RPC POST to `/mcp` on `base` with `token` as the bearer, if any.
    async fn mcp_at(&self, base: &str, token: Option<&str>, method: &str) -> reqwest::Response {
        mcp(&self.http, base, token, method).await
    }

    async fn mcp(&self, token: Option<&str>, method: &str) -> reqwest::Response {
        self.mcp_at(&self.base, token, method).await
    }

    /// `initialize` then `tools/list` on the public listener with `token`; the sorted
    /// tool names.
    async fn tool_names(&self, token: &str) -> Vec<String> {
        let init = self.mcp(Some(token), "initialize").await;
        assert_eq!(init.status(), StatusCode::OK);
        let init: Value = serde_json::from_str(&init.text().await.unwrap()).unwrap();
        assert!(init["result"]["serverInfo"].is_object(), "{init}");
        let list = self.mcp(Some(token), "tools/list").await;
        assert_eq!(list.status(), StatusCode::OK);
        tool_names(&list.text().await.unwrap())
    }

    /// The tools the open LAN listener lists: what every token must see too.
    async fn lan_tool_names(&self) -> Vec<String> {
        let list = self.mcp_at(&self.lan, None, "tools/list").await;
        assert_eq!(list.status(), StatusCode::OK);
        let names = tool_names(&list.text().await.unwrap());
        assert!(names.iter().any(|name| name == "next"), "{names:?}");
        names
    }

    async fn mcp_status(&self, token: &str) -> StatusCode {
        self.mcp(Some(token), "tools/list").await.status()
    }
}

async fn mcp(
    http: &reqwest::Client,
    base: &str,
    token: Option<&str>,
    method: &str,
) -> reqwest::Response {
    let params = match method {
        "initialize" => json!({
            "protocolVersion": PROTOCOL,
            "capabilities": {},
            "clientInfo": { "name": "oauth-test", "version": "0" }
        }),
        _ => json!({}),
    };
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
    let mut request = http
        .post(format!("{base}/mcp"))
        .header(ACCEPT, "application/json, text/event-stream")
        .header(CONTENT_TYPE, "application/json")
        .header("MCP-Protocol-Version", PROTOCOL)
        .body(body.to_string());
    if let Some(token) = token {
        request = request.header(AUTHORIZATION, format!("Bearer {token}"));
    }
    request.send().await.unwrap()
}

fn tool_names(body: &str) -> Vec<String> {
    let list: Value = serde_json::from_str(body).unwrap_or_else(|e| panic!("{e}: {body}"));
    let mut names: Vec<String> = list["result"]["tools"]
        .as_array()
        .unwrap_or_else(|| panic!("no tools: {body}"))
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_owned())
        .collect();
    names.sort();
    names
}

fn tokens_from(body: &Value) -> Tokens {
    assert_eq!(body["token_type"], "Bearer", "{body}");
    assert_eq!(body["expires_in"], 3600, "{body}");
    Tokens {
        access: body["access_token"].as_str().unwrap().to_owned(),
        refresh: body["refresh_token"].as_str().unwrap().to_owned(),
    }
}

/// The sign-in was refused: the client gets `access_denied` and no code.
fn assert_sign_in_refused(f: &Fixture, back: &Url) {
    let params = query(back);
    assert_eq!(
        params.get("error").map(String::as_str),
        Some("access_denied"),
        "the sign-in was not refused: {back}"
    );
    assert!(!params.contains_key("code"));
    assert_eq!(f.count("oauth_authorization_codes"), 0);
}

// ---------------------------------------------------------------------------
// The flow

#[tokio::test]
async fn metadata_endpoints_describe_the_server() {
    let f = fixture().await;
    let base = &f.base;

    let resource = json!({
        "resource": format!("{base}/mcp"),
        "authorization_servers": [base],
        "bearer_methods_supported": ["header"],
        "scopes_supported": ["mcp"],
        "resource_name": "Spokes"
    });
    assert_eq!(
        f.get_json("/.well-known/oauth-protected-resource").await,
        resource
    );
    assert_eq!(
        f.get_json("/.well-known/oauth-protected-resource/mcp")
            .await,
        resource
    );

    let server = json!({
        "issuer": base,
        "authorization_endpoint": format!("{base}/oauth/authorize"),
        "token_endpoint": format!("{base}/oauth/token"),
        "registration_endpoint": format!("{base}/oauth/register"),
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none", "client_secret_post", "client_secret_basic"],
        "scopes_supported": ["mcp"],
        "authorization_response_iss_parameter_supported": true
    });
    assert_eq!(
        f.get_json("/.well-known/oauth-authorization-server").await,
        server
    );
    assert_eq!(
        f.get_json("/.well-known/openid-configuration").await,
        server
    );
}

#[tokio::test]
async fn mcp_without_a_token_points_at_the_resource_metadata() {
    let f = fixture().await;
    let metadata = format!(
        r#"resource_metadata="{}/.well-known/oauth-protected-resource/mcp""#,
        f.base
    );
    for (token, challenge) in [
        (None, format!(r#"Bearer realm="spokes", {metadata}"#)),
        (
            Some("not-a-real-token"),
            format!(r#"Bearer realm="spokes", error="invalid_token", {metadata}"#),
        ),
    ] {
        let response = f.mcp(token, "tools/list").await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{token:?}");
        assert_eq!(
            response.headers()[WWW_AUTHENTICATE].to_str().unwrap(),
            challenge
        );
        let body: Value = serde_json::from_str(&response.text().await.unwrap()).unwrap();
        assert_eq!(body["error"], "invalid_token");
    }
}

#[tokio::test]
async fn full_flow_issues_tokens_that_open_mcp() {
    let f = fixture().await;
    let client = f.register("none").await;
    assert!(client.secret.is_none());

    let google = location(&f.authorize(&client, CLIENT_REDIRECT).await);
    let params = query(&google);
    for key in ["state", "nonce", "code_challenge"] {
        assert!(params.get(key).is_some_and(|v| !v.is_empty()), "{key}");
    }
    assert_eq!(params["client_id"], GOOGLE_CLIENT_ID);
    assert_eq!(params["code_challenge_method"], "S256");
    assert_eq!(params["scope"], "openid email");
    assert_eq!(
        params["redirect_uri"],
        format!("{}/oauth/google/callback", f.base)
    );

    // The allowed email is compared case-insensitively.
    let back = f.sign_in(&client, "owner@example.com").await;
    assert_eq!(back.as_str().split('?').next().unwrap(), CLIENT_REDIRECT);
    let back = query(&back);
    assert!(back.get("code").is_some_and(|c| !c.is_empty()));
    assert_eq!(back["state"], "client-state-42");
    assert_eq!(back["iss"], f.base);

    let (status, _, body) = f
        .token_raw(
            &[
                ("grant_type", "authorization_code"),
                ("code", &back["code"]),
                ("redirect_uri", CLIENT_REDIRECT),
                ("code_verifier", VERIFIER),
                ("client_id", &client.id),
            ],
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["scope"], "mcp");
    let tokens = tokens_from(&body);

    // The access token opens the whole tree: the same tools the LAN listener lists.
    let all_tools = f.lan_tool_names().await;
    assert_eq!(f.tool_names(&tokens.access).await, all_tools);
    // The static token still works on the same listener.
    assert_eq!(f.tool_names(STATIC_TOKEN).await, all_tools);
    // A refresh token is not an access token, and neither is a code or a client id.
    for not_a_token in [&tokens.refresh, &back["code"], &client.id] {
        assert_eq!(f.mcp_status(not_a_token).await, StatusCode::UNAUTHORIZED);
    }
}

#[tokio::test]
async fn token_responses_are_not_cached() {
    let f = fixture().await;
    let client = f.register("none").await;
    let code = f.code(&client).await;
    let (status, headers, _) = f
        .token_raw(
            &[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("code_verifier", VERIFIER),
                ("client_id", &client.id),
            ],
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[CACHE_CONTROL], "no-store");
}

#[tokio::test]
async fn wrong_email_is_denied() {
    let f = fixture().await;
    let client = f.register("none").await;
    let back = f.sign_in(&client, "someone-else@example.com").await;
    let params = query(&back);
    assert_eq!(params["error"], "access_denied");
    assert_eq!(params["state"], "client-state-42");
    assert_eq!(params["iss"], f.base);
    assert!(!params.contains_key("code"));
    assert_eq!(f.count("oauth_authorization_codes"), 0);
    // An email that merely contains the allowed one is someone else too.
    let back = f.sign_in(&client, "owner@example.com.evil.example").await;
    assert_sign_in_refused(&f, &back);
}

#[tokio::test]
async fn a_token_signed_by_another_key_is_refused() {
    let f = fixture().await;
    let client = f.register("none").await;
    // Key B's signature under key A's id: every claim is right, the signature is not
    // Google's.
    f.google.issue(forged());
    let back = f.sign_in(&client, ALLOWED_EMAIL).await;
    assert_sign_in_refused(&f, &back);
    // So are a changed payload, an unsigned token and an HMAC keyed with the public key.
    for kind in [
        IdTokenKind::TamperedPayload,
        IdTokenKind::AlgNone,
        IdTokenKind::Hs256,
    ] {
        f.google.issue(kind.clone());
        let back = f.sign_in(&client, ALLOWED_EMAIL).await;
        assert_sign_in_refused(&f, &back);
    }
    // The same claims signed by Google's key pass.
    f.google.issue(IdTokenKind::signed_by(TestKey::A));
    let back = f.sign_in(&client, ALLOWED_EMAIL).await;
    assert!(query(&back).contains_key("code"), "{back}");
}

#[tokio::test]
async fn sign_in_survives_a_keys_outage() {
    let f = fixture().await;
    let client = f.register("none").await;
    f.google.publish(KeysAnswer::Status(500));
    let back = f.sign_in(&client, ALLOWED_EMAIL).await;
    assert!(
        query(&back)
            .get("code")
            .is_some_and(|code| !code.is_empty()),
        "{back}"
    );
    assert_eq!(f.google.key_fetches(), 1);
    // The fallback still checks the claims: the wrong account stays out.
    let back = f.sign_in(&client, "someone-else@example.com").await;
    assert_eq!(query(&back)["error"], "access_denied");
}

#[tokio::test]
async fn google_error_is_access_denied_and_the_sign_in_is_single_use() {
    let f = fixture().await;
    let client = f.register("none").await;
    let google = location(&f.authorize(&client, CLIENT_REDIRECT).await);
    let state = query(&google)["state"].clone();
    let mut callback = Url::parse(&f.url("/oauth/google/callback")).unwrap();
    callback
        .query_pairs_mut()
        .append_pair("state", &state)
        .append_pair("error", "access_denied");
    let back = location(&f.http.get(callback.clone()).send().await.unwrap());
    assert_eq!(query(&back)["error"], "access_denied");

    let again = f.http.get(callback).send().await.unwrap();
    assert_eq!(again.status(), StatusCode::BAD_REQUEST);
    assert!(again.headers().get(LOCATION).is_none());
    let page = again.text().await.unwrap();
    assert!(page.contains("unknown or was already used"), "{page}");
}

#[tokio::test]
async fn a_sign_in_that_took_too_long_is_refused() {
    let f = fixture().await;
    let client = f.register("none").await;
    let google = location(&f.authorize(&client, CLIENT_REDIRECT).await);
    let params = query(&google);
    f.auth_db()
        .execute(
            "UPDATE oauth_pending_authorizations SET expires_at = unixepoch() - 60",
            [],
        )
        .unwrap();
    f.google.grant(
        "late-code",
        GoogleGrant {
            email: ALLOWED_EMAIL.to_owned(),
            nonce: params["nonce"].clone(),
            code_challenge: params["code_challenge"].clone(),
            redirect_uri: params["redirect_uri"].clone(),
        },
    );
    let mut callback = Url::parse(&f.url("/oauth/google/callback")).unwrap();
    callback
        .query_pairs_mut()
        .append_pair("state", &params["state"])
        .append_pair("code", "late-code");
    let late = f.http.get(callback).send().await.unwrap();
    assert_eq!(late.status(), StatusCode::BAD_REQUEST);
    assert!(late.headers().get(LOCATION).is_none());
    assert_eq!(f.count("oauth_authorization_codes"), 0);
}

#[tokio::test]
async fn wrong_pkce_verifier_and_code_reuse_are_invalid_grant() {
    let f = fixture().await;
    let client = f.register("none").await;

    let code = f.code(&client).await;
    let wrong = "wrong-verifier-0123456789-abcdefghijklmnopqrstuvwxyz";
    let (status, body) = f.redeem(&client, &code, wrong).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid_grant");
    // The failed attempt used the code up: the right verifier is too late.
    let (status, body) = f.redeem(&client, &code, VERIFIER).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid_grant");

    let code = f.code(&client).await;
    let (status, body) = f.redeem(&client, &code, VERIFIER).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = f.redeem(&client, &code, VERIFIER).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid_grant");
    assert!(body.get("access_token").is_none());
}

#[tokio::test]
async fn a_code_is_for_the_client_and_redirect_it_was_issued_to() {
    let f = fixture().await;
    let client = f.register("none").await;
    let other = f.register("none").await;

    let code = f.code(&client).await;
    let (status, body) = f.redeem(&other, &code, VERIFIER).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid_grant");

    let code = f.code(&client).await;
    let (status, _, body) = f
        .token_raw(
            &[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", "https://client.example/other"),
                ("code_verifier", VERIFIER),
                ("client_id", &client.id),
            ],
            None,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid_grant");

    // An expired code is refused as well.
    let code = f.code(&client).await;
    f.auth_db()
        .execute(
            "UPDATE oauth_authorization_codes SET expires_at = unixepoch() - 60",
            [],
        )
        .unwrap();
    let (status, body) = f.redeem(&client, &code, VERIFIER).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid_grant");
}

#[tokio::test]
async fn refresh_rotates_the_pair() {
    let f = fixture().await;
    let client = f.register("none").await;
    let other = f.register("none").await;
    let first = f.tokens(&client).await;

    // Another client cannot use it, and trying does not burn it.
    let (status, body) = f.refresh(&other, &first.refresh).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid_grant");

    let (status, body) = f.refresh(&client, &first.refresh).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let second = tokens_from(&body);
    assert_ne!(second.access, first.access);
    assert_ne!(second.refresh, first.refresh);

    // The old refresh token is refused.
    let (status, body) = f.refresh(&client, &first.refresh).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid_grant");
    // An access token is not a refresh token.
    let (status, body) = f.refresh(&client, &second.access).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid_grant");

    assert_eq!(f.tool_names(&second.access).await, f.lan_tool_names().await);
    let (status, body) = f.refresh(&client, &second.refresh).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn unknown_redirect_uri_at_authorize_is_a_page_not_a_redirect() {
    let f = fixture().await;
    let client = f.register("none").await;
    let response = f.authorize(&client, "https://evil.example/callback").await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(response.headers().get(LOCATION).is_none());

    let unknown = Client {
        id: "no-such-client".to_owned(),
        secret: None,
    };
    let response = f.authorize(&unknown, CLIENT_REDIRECT).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(response.headers().get(LOCATION).is_none());
    assert_eq!(f.count("oauth_pending_authorizations"), 0);
}

#[tokio::test]
async fn missing_pkce_redirects_with_invalid_request() {
    let f = fixture().await;
    let client = f.register("none").await;
    let authorize = |extra: &[(&str, &str)]| {
        let mut url = Url::parse(&f.url("/oauth/authorize")).unwrap();
        url.query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", &client.id)
            .append_pair("redirect_uri", CLIENT_REDIRECT)
            .append_pair("state", "s1")
            .extend_pairs(extra);
        f.http.get(url).send()
    };
    let back = location(&authorize(&[]).await.unwrap());
    let params = query(&back);
    assert_eq!(params["error"], "invalid_request");
    assert_eq!(params["state"], "s1");
    // The plain method is not accepted: S256 only.
    let challenge = challenge_for(VERIFIER);
    let back = location(
        &authorize(&[
            ("code_challenge", &challenge),
            ("code_challenge_method", "plain"),
        ])
        .await
        .unwrap(),
    );
    assert_eq!(query(&back)["error"], "invalid_request");
    assert_eq!(f.count("oauth_pending_authorizations"), 0);
}

#[tokio::test]
async fn expired_access_token_is_refused() {
    let f = fixture().await;
    let client = f.register("none").await;
    let tokens = f.tokens(&client).await;
    assert_eq!(f.mcp_status(&tokens.access).await, StatusCode::OK);

    let changed = f
        .auth_db()
        .execute(
            "UPDATE oauth_tokens SET expires_at = unixepoch() - 60 WHERE token_hash = ?1",
            [hash_secret(&tokens.access)],
        )
        .unwrap();
    assert_eq!(changed, 1);
    assert_eq!(f.mcp_status(&tokens.access).await, StatusCode::UNAUTHORIZED);
    // An expired refresh token is refused too.
    f.auth_db()
        .execute("UPDATE oauth_tokens SET expires_at = unixepoch() - 60", [])
        .unwrap();
    let (status, body) = f.refresh(&client, &tokens.refresh).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid_grant");
}

#[tokio::test]
async fn token_lifetimes_are_an_hour_and_thirty_days() {
    let f = fixture().await;
    let client = f.register("none").await;
    let tokens = f.tokens(&client).await;
    let lifetime = |token: &str| -> i64 {
        f.auth_db()
            .query_row(
                "SELECT expires_at - created_at FROM oauth_tokens WHERE token_hash = ?1",
                [hash_secret(token)],
                |r| r.get(0),
            )
            .unwrap()
    };
    assert_eq!(lifetime(&tokens.access), 60 * 60);
    assert_eq!(lifetime(&tokens.refresh), 30 * 24 * 60 * 60);
}

#[tokio::test]
async fn only_hashes_are_stored() {
    let f = fixture().await;
    let client = f.register("client_secret_post").await;
    let secret = client.secret.clone().unwrap();
    let strings = |sql: &str| -> Vec<String> {
        let db = f.auth_db();
        let mut statement = db.prepare(sql).unwrap();
        let rows = statement.query_map([], |r| r.get(0)).unwrap();
        rows.map(Result::unwrap).collect()
    };

    let google = location(&f.authorize(&client, CLIENT_REDIRECT).await);
    let handle = query(&google)["state"].clone();
    assert_eq!(
        strings("SELECT id_hash FROM oauth_pending_authorizations"),
        [hash_secret(&handle)]
    );

    let code = f.code(&client).await;
    assert_eq!(
        strings("SELECT code_hash FROM oauth_authorization_codes"),
        [hash_secret(&code)]
    );

    let (status, _, body) = f
        .token_raw(
            &[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("code_verifier", VERIFIER),
                ("client_id", &client.id),
                ("client_secret", &secret),
            ],
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let tokens = tokens_from(&body);

    assert_eq!(
        strings("SELECT token_hash || ' ' || kind FROM oauth_tokens ORDER BY kind"),
        [
            format!("{} access", hash_secret(&tokens.access)),
            format!("{} refresh", hash_secret(&tokens.refresh)),
        ]
    );
    assert_eq!(
        strings("SELECT client_secret_hash FROM oauth_clients"),
        [hash_secret(&secret)]
    );

    // No raw value appears anywhere in the auth file, and none of Google's tokens.
    drop(
        f.auth_db()
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(())),
    );
    let mut bytes = std::fs::read(f.dir.join(AUTH_DB_FILE)).unwrap();
    if let Ok(wal) = std::fs::read(f.dir.join(format!("{AUTH_DB_FILE}-wal"))) {
        bytes.extend(wal);
    }
    let dump = String::from_utf8_lossy(&bytes);
    assert!(dump.contains(&hash_secret(&tokens.access)));
    for (what, raw) in [
        ("the access token", tokens.access.as_str()),
        ("the refresh token", &tokens.refresh),
        ("the code", &code),
        ("the client secret", &secret),
        ("the sign-in handle", &handle),
        ("Google's access token", "ya29."),
        ("the Google client secret", GOOGLE_CLIENT_SECRET),
        ("an email", "xample.com"),
    ] {
        assert!(!dump.contains(raw), "{what} is in the auth file");
    }
}

#[tokio::test]
async fn client_secret_post_needs_the_secret() {
    let f = fixture().await;
    let client = f.register("client_secret_post").await;
    let secret = client.secret.clone().unwrap();
    let code = f.code(&client).await;

    let without = [
        ("grant_type", "authorization_code"),
        ("code", code.as_str()),
        ("code_verifier", VERIFIER),
        ("client_id", client.id.as_str()),
    ];
    let (status, _, body) = f.token_raw(&without, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"], "invalid_client");

    let (status, _, body) = f
        .token_raw(
            &[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("code_verifier", VERIFIER),
                ("client_id", &client.id),
                ("client_secret", "wrong-secret"),
            ],
            None,
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"], "invalid_client");

    let (status, _, body) = f
        .token_raw(
            &[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("code_verifier", VERIFIER),
                ("client_id", &client.id),
                ("client_secret", &secret),
            ],
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn client_secret_basic_uses_the_authorization_header() {
    let f = fixture().await;
    let client = f.register("client_secret_basic").await;
    let secret = client.secret.clone().unwrap();
    let code = f.code(&client).await;
    let fields = [
        ("grant_type", "authorization_code"),
        ("code", code.as_str()),
        ("code_verifier", VERIFIER),
    ];

    let (status, headers, body) = f
        .token_raw(&fields, Some((&client.id, "wrong-secret")))
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"], "invalid_client");
    assert!(
        headers[WWW_AUTHENTICATE]
            .to_str()
            .unwrap()
            .starts_with("Basic")
    );

    let (status, _, body) = f.token_raw(&fields, Some((&client.id, &secret))).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // The same client may also send its secret in the form body.
    let code = f.code(&client).await;
    let (status, _, body) = f
        .token_raw(
            &[
                ("grant_type", "authorization_code"),
                ("code", code.as_str()),
                ("code_verifier", VERIFIER),
                ("client_id", &client.id),
                ("client_secret", &secret),
            ],
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn the_token_endpoint_refuses_what_it_does_not_know() {
    let f = fixture().await;
    let client = f.register("none").await;
    let (status, _, body) = f
        .token_raw(
            &[("grant_type", "password"), ("client_id", &client.id)],
            None,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "unsupported_grant_type");

    let (status, _, body) = f.token_raw(&[("client_id", &client.id)], None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid_request");

    let padding = "x".repeat(70_000);
    let (status, _, body) = f
        .token_raw(
            &[
                ("grant_type", "refresh_token"),
                ("client_id", &client.id),
                ("refresh_token", &padding),
            ],
            None,
        )
        .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(body["error"], "invalid_request");

    let (status, _, body) = f
        .token_raw(
            &[
                ("grant_type", "authorization_code"),
                ("client_id", "no-such"),
            ],
            None,
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"], "invalid_client");
}

#[tokio::test]
async fn registration_refuses_plain_http_redirects_and_bad_methods() {
    let f = fixture().await;
    let (status, body) = f
        .register_raw(&json!({ "redirect_uris": ["http://example.com/callback"] }))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid_redirect_uri");

    let (status, body) = f.register_raw(&json!({})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid_redirect_uri");

    let (status, body) = f
        .register_raw(&json!({
            "redirect_uris": [CLIENT_REDIRECT],
            "token_endpoint_auth_method": "private_key_jwt"
        }))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid_client_metadata");

    let response = f
        .http
        .post(f.url("/oauth/register"))
        .body("not json")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    // A registration is JSON sent as JSON (RFC 7591): the same body as text is refused.
    let response = f
        .http
        .post(f.url("/oauth/register"))
        .header(CONTENT_TYPE, "text/plain")
        .body(json!({ "redirect_uris": [CLIENT_REDIRECT] }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: Value = serde_json::from_str(&response.text().await.unwrap()).unwrap();
    assert_eq!(body["error"], "invalid_client_metadata");
    // So is a field of the wrong shape.
    let (status, body) = f
        .register_raw(&json!({ "redirect_uris": CLIENT_REDIRECT }))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid_client_metadata");
    // A registration is small: a body over 64 KiB is refused before it is parsed.
    let (status, body) = f
        .register_raw(&json!({
            "redirect_uris": [CLIENT_REDIRECT],
            "client_name": "x".repeat(70_000)
        }))
        .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
    assert_eq!(body["error"], "invalid_client_metadata");
    assert_eq!(f.count("oauth_clients"), 0);

    // Absent method defaults to a public client; loopback http is fine.
    let (status, body) = f
        .register_raw(&json!({ "redirect_uris": ["http://localhost:33418/callback"] }))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["token_endpoint_auth_method"], "none");
    assert!(body.get("client_secret").is_none());
}

#[tokio::test]
async fn registration_stops_at_500_clients() {
    let f = fixture().await;
    f.register("none").await;
    f.auth_db()
        .execute(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 499)
             INSERT INTO oauth_clients (client_id, token_endpoint_auth_method, redirect_uris)
             SELECT 'filler-' || i, 'none', '[]' FROM n",
            [],
        )
        .unwrap();
    assert_eq!(f.count("oauth_clients"), 500);
    let (status, body) = f
        .register_raw(&json!({ "redirect_uris": [CLIENT_REDIRECT] }))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "invalid_client_metadata");
    assert_eq!(f.count("oauth_clients"), 500);
}

// ---------------------------------------------------------------------------
// Where the state lives, and what stays as it was

#[tokio::test]
async fn the_state_is_in_its_own_file_and_the_todo_database_is_untouched() {
    let f = fixture().await;
    let client = f.register("none").await;
    let tokens = f.tokens(&client).await;
    assert_eq!(f.mcp_status(&tokens.access).await, StatusCode::OK);

    let todo = rusqlite::Connection::open(f.dir.join("spokes.db")).unwrap();
    let version: i64 = todo
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    // The to-do schema is the one main shipped before this slice: no migration was added.
    assert_eq!(version, 6);
    assert_eq!(version, spokes::db::schema_version());
    let oauth_tables: i64 = todo
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE name LIKE '%oauth%' OR name LIKE '%token%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(oauth_tables, 0);
    assert_eq!(f.count("oauth_tokens"), 2);
}

#[tokio::test]
async fn tokens_and_clients_survive_a_restart() {
    let f = fixture().await;
    let client = f.register("none").await;
    let tokens = f.tokens(&client).await;
    let google = f.google.clone();
    let dir = f.shut_down().await;

    let f = start_with(dir, true, google).await;
    assert_eq!(f.mcp_status(&tokens.access).await, StatusCode::OK);
    let (status, body) = f.refresh(&client, &tokens.refresh).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn deleting_the_auth_file_revokes_every_connector() {
    let f = fixture().await;
    let client = f.register("none").await;
    let tokens = f.tokens(&client).await;
    let google = f.google.clone();
    let dir = f.shut_down().await;
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(dir.join(format!("{AUTH_DB_FILE}{suffix}")));
    }

    let f = start_with(dir, true, google).await;
    assert_eq!(f.mcp_status(&tokens.access).await, StatusCode::UNAUTHORIZED);
    let (status, body) = f.refresh(&client, &tokens.refresh).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    // The static token and the tree are unaffected.
    assert_eq!(f.mcp_status(STATIC_TOKEN).await, StatusCode::OK);
}

#[tokio::test]
async fn without_the_oauth_settings_nothing_changes() {
    let f = start(temp_dir("off"), false).await;
    for path in [
        "/.well-known/oauth-protected-resource",
        "/.well-known/oauth-protected-resource/mcp",
        "/.well-known/oauth-authorization-server",
        "/.well-known/openid-configuration",
        "/oauth/authorize",
        "/oauth/google/callback",
    ] {
        let response = f.http.get(f.url(path)).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
    }
    let response = f.mcp(None, "tools/list").await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        response.headers()[WWW_AUTHENTICATE].to_str().unwrap(),
        r#"Bearer realm="spokes""#
    );
    let response = f.mcp(Some("wrong"), "tools/list").await;
    assert_eq!(
        response.headers()[WWW_AUTHENTICATE].to_str().unwrap(),
        r#"Bearer realm="spokes", error="invalid_token""#
    );
    assert_eq!(f.mcp_status(STATIC_TOKEN).await, StatusCode::OK);
    assert!(!f.dir.join(AUTH_DB_FILE).exists());
}

#[tokio::test]
async fn the_lan_listener_has_no_oauth_routes_and_needs_no_token() {
    let f = fixture().await;
    for path in [
        "/.well-known/oauth-protected-resource",
        "/.well-known/oauth-authorization-server",
        "/oauth/authorize",
    ] {
        let response = f.http.get(format!("{}{path}", f.lan)).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
    }
    let response = f
        .http
        .post(format!("{}/oauth/register", f.lan))
        .body(json!({ "redirect_uris": [CLIENT_REDIRECT] }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    f.lan_tool_names().await;
    // /health and /api stay open on the public listener.
    for path in ["/health", "/api/tree"] {
        let response = f.http.get(f.url(path)).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{path}");
    }
}

// ---------------------------------------------------------------------------
// The Google ID token's signature, on the sign-in client alone

/// What the server logs when it accepts an ID token it could not verify.
const FALLBACK_WARNING: &str = "accepting the ID token without a signature check";

/// What the server logs when a refresh failed and a cached key was used.
const CACHED_KEY_WARNING: &str = "checking against the cached key";

/// The log lines written on this thread while the guard lives. A `#[tokio::test]` runs
/// the code under test on the test's own thread.
#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl Logs {
    fn capture() -> (Self, DefaultGuard) {
        let logs = Self::default();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(logs.clone())
            .finish();
        (logs, tracing::subscriber::set_default(subscriber))
    }

    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

impl std::io::Write for Logs {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for Logs {
    type Writer = Self;

    fn make_writer(&'a self) -> Self {
        self.clone()
    }
}

/// A sign-in client on a fake Google with no Spokes around it: the signature check needs
/// neither the database nor the HTTP app.
struct GoogleOnly {
    google: FakeGoogle,
    sign_in: GoogleSignIn,
    sign_ins: AtomicUsize,
}

impl GoogleOnly {
    async fn start() -> Self {
        let google = FakeGoogle::start(GOOGLE_CLIENT_ID, GOOGLE_CLIENT_SECRET).await;
        let endpoints = google.endpoints();
        Self::with_endpoints(google, endpoints)
    }

    fn with_endpoints(google: FakeGoogle, endpoints: GoogleEndpoints) -> Self {
        let sign_in =
            GoogleSignIn::with_endpoints(GOOGLE_CLIENT_ID, GOOGLE_CLIENT_SECRET, endpoints)
                .unwrap();
        Self {
            google,
            sign_in,
            sign_ins: AtomicUsize::new(0),
        }
    }

    /// One sign-in as the owner: the email, or why Google's answer was refused.
    async fn sign_in(&self) -> Result<String, GoogleError> {
        let n = self.sign_ins.fetch_add(1, Ordering::SeqCst);
        let (code, nonce) = (format!("google-code-{n}"), format!("nonce-{n}"));
        self.google.grant(
            &code,
            GoogleGrant {
                email: ALLOWED_EMAIL.to_owned(),
                nonce: nonce.clone(),
                code_challenge: challenge_for(VERIFIER),
                redirect_uri: CLIENT_REDIRECT.to_owned(),
            },
        );
        self.sign_in
            .exchange(&code, VERIFIER, CLIENT_REDIRECT, &nonce)
            .await
    }

    /// A sign-in that must succeed.
    async fn signs_in(&self) {
        assert_eq!(self.sign_in().await.unwrap(), ALLOWED_EMAIL);
    }
}

/// Key B's signature under key A's id.
fn forged() -> IdTokenKind {
    IdTokenKind::Signed {
        key: TestKey::B,
        kid: TestKey::A.kid().to_owned(),
    }
}

#[tokio::test]
async fn a_correctly_signed_token_signs_in_and_the_keys_are_fetched_once() {
    let g = GoogleOnly::start().await;
    g.signs_in().await;
    assert_eq!(g.google.key_fetches(), 1);
    g.signs_in().await;
    assert_eq!(g.google.key_fetches(), 1);
}

#[tokio::test]
async fn tokens_google_did_not_sign_are_refused() {
    let g = GoogleOnly::start().await;

    g.google.issue(forged());
    assert!(matches!(g.sign_in().await, Err(GoogleError::BadSignature)));
    g.google.issue(IdTokenKind::TamperedPayload);
    assert!(matches!(g.sign_in().await, Err(GoogleError::BadSignature)));
    g.google.issue(IdTokenKind::AlgNone);
    assert!(matches!(
        g.sign_in().await,
        Err(GoogleError::UnsupportedAlgorithm)
    ));
    g.google.issue(IdTokenKind::Hs256);
    assert!(matches!(
        g.sign_in().await,
        Err(GoogleError::UnsupportedAlgorithm)
    ));

    // The same claims signed by Google's key pass.
    g.google.issue(IdTokenKind::signed_by(TestKey::A));
    g.signs_in().await;
}

#[tokio::test]
async fn an_unknown_kid_is_refused_after_exactly_one_refresh() {
    let g = GoogleOnly::start().await;
    g.signs_in().await;
    assert_eq!(g.google.key_fetches(), 1);

    // Key B is not one Google publishes.
    g.google.issue(IdTokenKind::signed_by(TestKey::B));
    assert!(matches!(
        g.sign_in().await,
        Err(GoogleError::UnknownSigningKey)
    ));
    assert_eq!(g.google.key_fetches(), 2);
    // The next sign-in asks again, once.
    assert!(matches!(
        g.sign_in().await,
        Err(GoogleError::UnknownSigningKey)
    ));
    assert_eq!(g.google.key_fetches(), 3);
}

#[tokio::test]
async fn a_kid_miss_refreshes_the_keys_exactly_once() {
    let g = GoogleOnly::start().await;
    g.signs_in().await;
    assert_eq!(g.google.key_fetches(), 1);

    // Google starts signing with a new key.
    g.google
        .publish(KeysAnswer::keys(&[TestKey::A, TestKey::B]));
    g.google.issue(IdTokenKind::signed_by(TestKey::B));
    g.signs_in().await;
    assert_eq!(g.google.key_fetches(), 2);
    g.signs_in().await;
    assert_eq!(g.google.key_fetches(), 2);
    // The older key is still published and still cached.
    g.google.issue(IdTokenKind::signed_by(TestKey::A));
    g.signs_in().await;
    assert_eq!(g.google.key_fetches(), 2);
}

#[tokio::test]
async fn keys_unreachable_and_none_cached_falls_back_with_a_warning() {
    let (logs, _guard) = Logs::capture();
    let g = GoogleOnly::start().await;
    g.google.publish(KeysAnswer::Status(500));
    g.signs_in().await;
    assert_eq!(g.google.key_fetches(), 1);
    let text = logs.text();
    assert!(text.contains("WARN"), "{text}");
    assert!(text.contains(FALLBACK_WARNING), "{text}");
    assert!(
        text.contains("Google's keys endpoint answered HTTP 500"),
        "{text}"
    );

    // The fallback is for missing keys only: a token that could never verify is refused
    // without asking for them.
    g.google.issue(IdTokenKind::AlgNone);
    assert!(matches!(
        g.sign_in().await,
        Err(GoogleError::UnsupportedAlgorithm)
    ));
    g.google.issue(IdTokenKind::Hs256);
    assert!(matches!(
        g.sign_in().await,
        Err(GoogleError::UnsupportedAlgorithm)
    ));
    assert_eq!(g.google.key_fetches(), 1);
}

#[tokio::test]
async fn a_keys_endpoint_that_does_not_answer_falls_back_too() {
    let (logs, _guard) = Logs::capture();
    let google = FakeGoogle::start(GOOGLE_CLIENT_ID, GOOGLE_CLIENT_SECRET).await;
    // A port nothing listens on.
    let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = closed.local_addr().unwrap().port();
    drop(closed);
    let mut endpoints = google.endpoints();
    endpoints.jwks_uri = Url::parse(&format!("http://127.0.0.1:{port}/certs")).unwrap();
    let g = GoogleOnly::with_endpoints(google, endpoints);

    g.signs_in().await;
    assert!(logs.text().contains(FALLBACK_WARNING), "{}", logs.text());

    // So does an answer that is not a key set.
    let (logs, _guard) = Logs::capture();
    let g = GoogleOnly::start().await;
    g.google
        .publish(KeysAnswer::Body("<html>down for maintenance</html>"));
    g.signs_in().await;
    assert!(logs.text().contains(FALLBACK_WARNING), "{}", logs.text());
}

#[tokio::test]
async fn an_empty_key_set_is_an_answer_not_an_outage() {
    let (logs, _guard) = Logs::capture();
    let g = GoogleOnly::start().await;
    g.google.publish(KeysAnswer::Body(r#"{"keys":[]}"#));
    assert!(matches!(
        g.sign_in().await,
        Err(GoogleError::UnknownSigningKey)
    ));
    assert!(!logs.text().contains(FALLBACK_WARNING), "{}", logs.text());
}

#[tokio::test]
async fn a_cached_key_verifies_without_calling_the_endpoint() {
    let (logs, _guard) = Logs::capture();
    let g = GoogleOnly::start().await;
    g.signs_in().await;
    assert_eq!(g.google.key_fetches(), 1);

    g.google.publish(KeysAnswer::Status(500));
    g.signs_in().await;
    assert_eq!(g.google.key_fetches(), 1);
    // The cached key decides: a forged token is refused, not waved through.
    g.google.issue(forged());
    assert!(matches!(g.sign_in().await, Err(GoogleError::BadSignature)));
    assert_eq!(g.google.key_fetches(), 1);
    assert!(!logs.text().contains(FALLBACK_WARNING), "{}", logs.text());
}

#[tokio::test]
async fn keys_are_fetched_again_once_older_than_max_age() {
    let g = GoogleOnly::start().await;
    g.google.publish(KeysAnswer::Keys {
        keys: vec![TestKey::A],
        max_age: Some(0),
    });
    g.signs_in().await;
    g.signs_in().await;
    assert_eq!(g.google.key_fetches(), 2);

    // Without a max-age the keys stay fresh for a while.
    g.google.publish(KeysAnswer::Keys {
        keys: vec![TestKey::A],
        max_age: None,
    });
    g.signs_in().await;
    g.signs_in().await;
    assert_eq!(g.google.key_fetches(), 3);
}

#[tokio::test]
async fn a_failed_refresh_keeps_the_cached_keys() {
    let (logs, _guard) = Logs::capture();
    let g = GoogleOnly::start().await;
    g.google.publish(KeysAnswer::Keys {
        keys: vec![TestKey::A],
        max_age: Some(0),
    });
    g.signs_in().await;
    assert_eq!(g.google.key_fetches(), 1);

    // The keys are stale and Google's endpoint is down: the cached key still checks the
    // signature.
    g.google.publish(KeysAnswer::Status(503));
    g.signs_in().await;
    assert_eq!(g.google.key_fetches(), 2);
    g.google.issue(forged());
    assert!(matches!(g.sign_in().await, Err(GoogleError::BadSignature)));
    let text = logs.text();
    assert!(text.contains(CACHED_KEY_WARNING), "{text}");
    assert!(!text.contains(FALLBACK_WARNING), "{text}");

    // A key the cache does not hold cannot be checked during the outage, after one try.
    g.google.issue(IdTokenKind::signed_by(TestKey::B));
    g.signs_in().await;
    assert_eq!(g.google.key_fetches(), 4);
    assert!(logs.text().contains(FALLBACK_WARNING), "{}", logs.text());
}

// ---------------------------------------------------------------------------
// The real binary: settings, and what reaches the log

/// A spawned `spokes` that is killed when the test ends, pass or fail.
struct Binary(std::process::Child);

impl Drop for Binary {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spokes_command(dir: &Path, env: &[(&str, &str)]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_spokes"));
    for (k, _) in std::env::vars() {
        if k.starts_with("SPOKES_") {
            cmd.env_remove(k);
        }
    }
    cmd.env("SPOKES_DB_PATH", dir.join("spokes.db"));
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd
}

/// Runs the real binary with only the given SPOKES_* settings until it exits; (exit ok,
/// all output). A binary still serving after ten seconds started: it is killed and
/// reported as ok, so a setting that should have refused fails the test instead of
/// hanging it.
fn run_binary(dir: &Path, env: &[(&str, &str)]) -> (bool, String) {
    let log = dir.join(format!("run-{}.log", DIRS.fetch_add(1, Ordering::SeqCst)));
    let output = || {
        Stdio::from(
            std::fs::File::options()
                .create(true)
                .append(true)
                .open(&log)
                .unwrap(),
        )
    };
    let mut child = Binary(
        spokes_command(dir, env)
            .env("SPOKES_BIND", "127.0.0.1:0")
            .stdout(output())
            .stderr(output())
            .spawn()
            .unwrap(),
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let exited_ok = loop {
        match child.0.try_wait().unwrap() {
            Some(status) => break Some(status.success()),
            None if std::time::Instant::now() >= deadline => break None,
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    };
    drop(child);
    let text = std::fs::read_to_string(&log).unwrap();
    match exited_ok {
        Some(ok) => (ok, text),
        None => (
            true,
            format!("still serving after 10 s: it started\n{text}"),
        ),
    }
}

const PUBLIC_URL: (&str, &str) = ("SPOKES_PUBLIC_URL", "https://spokes.example.com");
const CLIENT_ID: (&str, &str) = ("SPOKES_GOOGLE_CLIENT_ID", GOOGLE_CLIENT_ID);
const CLIENT_SECRET: (&str, &str) = ("SPOKES_GOOGLE_CLIENT_SECRET", GOOGLE_CLIENT_SECRET);
const EMAIL: (&str, &str) = ("SPOKES_OAUTH_ALLOWED_EMAIL", ALLOWED_EMAIL);
const PUBLIC_BIND: (&str, &str) = ("SPOKES_PUBLIC_BIND", "127.0.0.1:0");
const MCP_TOKEN: (&str, &str) = ("SPOKES_MCP_TOKEN", STATIC_TOKEN);

#[test]
fn a_partial_oauth_setting_refuses_to_start_naming_what_is_missing() {
    let dir = temp_dir("partial");
    let all = [PUBLIC_URL, CLIENT_ID, CLIENT_SECRET, EMAIL];
    for missing in all {
        let mut env = vec![PUBLIC_BIND, MCP_TOKEN];
        env.extend(all.iter().filter(|setting| **setting != missing));
        let (ok, out) = run_binary(&dir, &env);
        assert!(!ok, "started without {}: {out}", missing.0);
        assert!(
            out.contains(&format!("{} is missing: set all four or none", missing.0)),
            "names {}: {out}",
            missing.0
        );
        for (what, secret) in [
            ("the Google client secret", GOOGLE_CLIENT_SECRET),
            ("the static token", STATIC_TOKEN),
            ("the allowed email", ALLOWED_EMAIL),
        ] {
            assert!(!out.contains(secret), "{what} was printed");
        }
    }

    // One alone names the other three.
    let (ok, out) = run_binary(&dir, &[PUBLIC_BIND, MCP_TOKEN, PUBLIC_URL]);
    assert!(!ok, "{out}");
    assert!(
        out.contains(
            "SPOKES_PUBLIC_URL is set but SPOKES_GOOGLE_CLIENT_ID, SPOKES_GOOGLE_CLIENT_SECRET, SPOKES_OAUTH_ALLOWED_EMAIL are missing"
        ),
        "{out}"
    );

    // All four without the public listener: there is nowhere to serve the sign-in.
    let (ok, out) = run_binary(&dir, &all);
    assert!(!ok, "{out}");
    assert!(
        out.contains("SPOKES_PUBLIC_BIND and SPOKES_MCP_TOKEN are missing"),
        "{out}"
    );
    assert!(
        !out.contains(GOOGLE_CLIENT_SECRET),
        "the Google client secret was printed"
    );

    // A public URL that is not an origin.
    let (ok, out) = run_binary(
        &dir,
        &[
            PUBLIC_BIND,
            MCP_TOKEN,
            ("SPOKES_PUBLIC_URL", "spokes.example.com/mcp"),
            CLIENT_ID,
            CLIENT_SECRET,
            EMAIL,
        ],
    );
    assert!(!ok, "{out}");
    assert!(
        out.contains("SPOKES_PUBLIC_URL 'spokes.example.com/mcp' must be"),
        "{out}"
    );
    // Nothing was created by the refused starts.
    assert!(!dir.join(AUTH_DB_FILE).exists());
    let _ = std::fs::remove_dir_all(&dir);
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

#[tokio::test]
async fn the_binary_serves_the_metadata_and_sends_authorize_to_google() {
    let dir = temp_dir("binary");
    let (lan_port, public_port) = (free_port(), free_port());
    let lan: SocketAddr = format!("127.0.0.1:{lan_port}").parse().unwrap();
    let public: SocketAddr = format!("127.0.0.1:{public_port}").parse().unwrap();
    let log = dir.join("out.log");
    let child = spokes_command(
        &dir,
        &[PUBLIC_URL, CLIENT_ID, CLIENT_SECRET, EMAIL, MCP_TOKEN],
    )
    .env("SPOKES_BIND", lan.to_string())
    .env("SPOKES_PUBLIC_BIND", public.to_string())
    .env("SPOKES_LOG", "trace")
    .stdout(Stdio::from(std::fs::File::create(&log).unwrap()))
    .stderr(Stdio::from(
        std::fs::File::create(dir.join("err.log")).unwrap(),
    ))
    .spawn()
    .unwrap();
    let _child = Binary(child);

    let http = reqwest::Client::builder()
        .redirect(redirect::Policy::none())
        .build()
        .unwrap();
    let base = format!("http://{public}");
    let mut up = false;
    for _ in 0..100 {
        if let Ok(Ok(res)) = tokio::time::timeout(
            Duration::from_millis(500),
            http.get(format!("{base}/health")).send(),
        )
        .await
            && res.status() == StatusCode::OK
        {
            up = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(up, "public listener never answered /health");

    // The issuer is SPOKES_PUBLIC_URL, whatever address the request came in on.
    let metadata: Value = http
        .get(format!("{base}/.well-known/oauth-authorization-server"))
        .send()
        .await
        .unwrap()
        .json_value()
        .await;
    assert_eq!(metadata["issuer"], "https://spokes.example.com");
    assert_eq!(
        metadata["authorization_endpoint"],
        "https://spokes.example.com/oauth/authorize"
    );
    let resource: Value = http
        .get(format!("{base}/.well-known/oauth-protected-resource/mcp"))
        .send()
        .await
        .unwrap()
        .json_value()
        .await;
    assert_eq!(resource["resource"], "https://spokes.example.com/mcp");

    let response = mcp(&http, &base, None, "initialize").await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        response.headers()[WWW_AUTHENTICATE].to_str().unwrap(),
        r#"Bearer realm="spokes", resource_metadata="https://spokes.example.com/.well-known/oauth-protected-resource/mcp""#
    );

    // Register, then authorize: the browser is sent to Google's own sign-in.
    let registered: Value = http
        .post(format!("{base}/oauth/register"))
        .header(CONTENT_TYPE, "application/json")
        .body(
            json!({ "redirect_uris": [CLIENT_REDIRECT], "client_name": "Binary test" }).to_string(),
        )
        .send()
        .await
        .unwrap()
        .json_value()
        .await;
    let mut authorize = Url::parse(&format!("{base}/oauth/authorize")).unwrap();
    authorize
        .query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", registered["client_id"].as_str().unwrap())
        .append_pair("redirect_uri", CLIENT_REDIRECT)
        .append_pair("code_challenge", &challenge_for(VERIFIER))
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", "binary-state");
    let google = location(&http.get(authorize).send().await.unwrap());
    assert_eq!(google.host_str(), Some("accounts.google.com"));
    assert_eq!(google.scheme(), "https");
    assert_eq!(google.path(), "/o/oauth2/v2/auth");
    let params = query(&google);
    assert_eq!(params["client_id"], GOOGLE_CLIENT_ID);
    assert_eq!(
        params["redirect_uri"],
        "https://spokes.example.com/oauth/google/callback"
    );
    let handle = params["state"].clone();

    // The static token still opens /mcp, and the LAN listener needs none.
    let list = mcp(&http, &base, Some(STATIC_TOKEN), "tools/list").await;
    assert_eq!(list.status(), StatusCode::OK);
    let list = mcp(&http, &format!("http://{lan}"), None, "tools/list").await;
    assert_eq!(list.status(), StatusCode::OK);

    drop(_child);
    let out = std::fs::read_to_string(&log).unwrap()
        + &std::fs::read_to_string(dir.join("err.log")).unwrap();
    assert!(out.contains("Google sign-in is on"), "{out}");
    let lowercase_email = ALLOWED_EMAIL.to_lowercase();
    for (what, secret) in [
        ("the Google client secret", GOOGLE_CLIENT_SECRET),
        ("the static token", STATIC_TOKEN),
        ("the allowed email", ALLOWED_EMAIL),
        ("the allowed email", lowercase_email.as_str()),
        ("the sign-in handle", handle.as_str()),
        ("the Google nonce", params["nonce"].as_str()),
    ] {
        assert!(!out.contains(secret), "{what} reached the log");
    }
    assert!(
        !out.to_ascii_lowercase().contains("authorization"),
        "the Authorization header reached the log: {out}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `reqwest` is built without its `json` feature; this reads a JSON body.
trait JsonValue {
    async fn json_value(self) -> Value;
}

impl JsonValue for reqwest::Response {
    async fn json_value(self) -> Value {
        let text = self.text().await.unwrap();
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}"))
    }
}
