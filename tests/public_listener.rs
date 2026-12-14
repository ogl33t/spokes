//! The public listener (SPOKE-899): the same app as the LAN listener, but `/mcp` needs
//! `Authorization: Bearer <SPOKES_MCP_TOKEN>`. Drives both listeners over HTTP in-process,
//! then the real binary for the all-or-none settings and to check the token is never logged.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::{Request, StatusCode};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use serde_json::{Value, json};
use spokes::auth::McpToken;
use spokes::config::{Config, PublicConfig};
use tokio::sync::oneshot;

#[path = "common/running.rs"]
mod running;
use running::{Running, free_addr};

const TOKEN: &str = "test-token-0123456789abcdef0123456789abcdef";

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("spokes-pub-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct Response {
    status: StatusCode,
    www_authenticate: Option<String>,
    body: String,
}

struct Http(Client<HttpConnector, Full<Bytes>>);

impl Http {
    fn new() -> Self {
        Http(Client::builder(TokioExecutor::new()).build_http())
    }

    async fn send(&self, req: Request<Full<Bytes>>) -> Response {
        let res = self.0.request(req).await.unwrap();
        let status = res.status();
        let www_authenticate = res
            .headers()
            .get("www-authenticate")
            .map(|v| v.to_str().unwrap().to_string());
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        Response {
            status,
            www_authenticate,
            body: String::from_utf8(bytes.to_vec()).unwrap(),
        }
    }

    /// A JSON-RPC POST to `/mcp` on the 2025-11-25 protocol, with an optional Authorization.
    async fn mcp(&self, addr: SocketAddr, method: &str, authorization: Option<&str>) -> Response {
        let params = match method {
            "initialize" => json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "public-listener-test", "version": "0"}
            }),
            _ => json!({}),
        };
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        let mut req = Request::post(format!("http://{addr}/mcp"))
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .header("mcp-protocol-version", "2025-11-25");
        if let Some(a) = authorization {
            req = req.header("authorization", a);
        }
        self.send(req.body(Full::new(Bytes::from(body.to_string()))).unwrap())
            .await
    }

    async fn get(&self, addr: SocketAddr, path: &str) -> Response {
        let req = Request::get(format!("http://{addr}{path}"))
            .body(Full::new(Bytes::new()))
            .unwrap();
        self.send(req).await
    }
}

fn tool_names(body: &str) -> Vec<String> {
    let v: Value = serde_json::from_str(body).unwrap_or_else(|e| panic!("{e}: {body}"));
    v["result"]["tools"]
        .as_array()
        .unwrap_or_else(|| panic!("no tools: {body}"))
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect()
}

fn assert_unauthorized(res: &Response, wrong_token: bool) {
    assert_eq!(res.status, StatusCode::UNAUTHORIZED, "{}", res.body);
    let challenge = res.www_authenticate.as_deref().expect("WWW-Authenticate");
    assert!(challenge.starts_with("Bearer "), "{challenge}");
    assert_eq!(
        challenge.contains(r#"error="invalid_token""#),
        wrong_token,
        "{challenge}"
    );
    let v: Value = serde_json::from_str(&res.body).unwrap_or_else(|e| panic!("{e}: {}", res.body));
    assert_eq!(v["error"], "invalid_token", "{}", res.body);
    assert!(!res.body.contains(TOKEN));
}

#[tokio::test]
async fn public_mcp_needs_the_token_and_the_lan_stays_open() {
    let dir = temp_dir("both");
    let lan = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let public = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (lan_addr, public_addr) = (lan.local_addr().unwrap(), public.local_addr().unwrap());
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
            token: McpToken::new(TOKEN).unwrap(),
            oauth: None,
        }),
        public_fault: None,
    };
    let (stop, stopped) = oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        spokes::serve(lan, Some(public), &config, async {
            let _ = stopped.await;
        })
        .await
        .unwrap();
    });
    let http = Http::new();
    let bearer = format!("Bearer {TOKEN}");

    // Public listener: no token, a wrong one, another scheme, a near miss: all 401.
    assert_unauthorized(&http.mcp(public_addr, "initialize", None).await, false);
    assert_unauthorized(&http.mcp(public_addr, "tools/list", None).await, false);
    let wrong = format!("Bearer {}x", &TOKEN[..TOKEN.len() - 1]);
    assert_unauthorized(
        &http.mcp(public_addr, "initialize", Some(&wrong)).await,
        true,
    );
    let longer = format!("Bearer {TOKEN}0");
    assert_unauthorized(
        &http.mcp(public_addr, "initialize", Some(&longer)).await,
        true,
    );
    let basic = format!("Basic {TOKEN}");
    assert_unauthorized(
        &http.mcp(public_addr, "initialize", Some(&basic)).await,
        true,
    );
    assert_unauthorized(
        &http.mcp(public_addr, "initialize", Some("Bearer")).await,
        true,
    );
    // Paths under /mcp are guarded too.
    let res = http.get(public_addr, "/mcp/anything").await;
    assert_eq!(res.status, StatusCode::UNAUTHORIZED, "{}", res.body);

    // With the token: initialize and tools/list work, the scheme in any case.
    let init = http.mcp(public_addr, "initialize", Some(&bearer)).await;
    assert_eq!(init.status, StatusCode::OK, "{}", init.body);
    assert!(init.body.contains("serverInfo"), "{}", init.body);
    let lower = format!("bearer {TOKEN}");
    let list = http.mcp(public_addr, "tools/list", Some(&lower)).await;
    assert_eq!(list.status, StatusCode::OK, "{}", list.body);
    let public_tools = tool_names(&list.body);
    assert!(public_tools.iter().any(|t| t == "next"), "{public_tools:?}");

    // /health and /api behave on the public listener as on the LAN: no token needed.
    for addr in [public_addr, lan_addr] {
        let health = http.get(addr, "/health").await;
        assert_eq!(
            (health.status, health.body.as_str()),
            (StatusCode::OK, "ok")
        );
        let tree = http.get(addr, "/api/tree").await;
        assert_eq!(tree.status, StatusCode::OK, "{}", tree.body);
        assert!(tree.www_authenticate.is_none());
    }
    // Unknown paths are 404 on both, not 401.
    assert_eq!(
        http.get(public_addr, "/nope").await.status,
        StatusCode::NOT_FOUND
    );

    // LAN listener: /mcp with no token, as always, and the same tools.
    let init = http.mcp(lan_addr, "initialize", None).await;
    assert_eq!(init.status, StatusCode::OK, "{}", init.body);
    let list = http.mcp(lan_addr, "tools/list", None).await;
    assert_eq!(list.status, StatusCode::OK, "{}", list.body);
    assert_eq!(tool_names(&list.body), public_tools);
    // A token sent to the LAN listener is simply ignored.
    let list = http
        .mcp(lan_addr, "tools/list", Some("Bearer nonsense"))
        .await;
    assert_eq!(list.status, StatusCode::OK, "{}", list.body);

    let _ = stop.send(());
    task.await.unwrap();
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
async fn the_binary_serves_both_listeners_and_never_logs_the_token() {
    let dir = temp_dir("binary");
    let (lan_port, public_port) = (free_port(), free_port());
    let lan: SocketAddr = format!("127.0.0.1:{lan_port}").parse().unwrap();
    let public: SocketAddr = format!("127.0.0.1:{public_port}").parse().unwrap();
    let log = dir.join("out.log");
    let mut child = Command::new(env!("CARGO_BIN_EXE_spokes"))
        .env("SPOKES_DB_PATH", dir.join("spokes.db"))
        .env("SPOKES_BIND", lan.to_string())
        .env("SPOKES_PUBLIC_BIND", public.to_string())
        .env("SPOKES_MCP_TOKEN", TOKEN)
        .env("SPOKES_LOG", "trace")
        .env_remove("SPOKES_BACKUP_DIR")
        .stdout(Stdio::from(std::fs::File::create(&log).unwrap()))
        .stderr(Stdio::from(
            std::fs::File::create(dir.join("err.log")).unwrap(),
        ))
        .spawn()
        .unwrap();

    let http = Http::new();
    let mut up = false;
    for _ in 0..100 {
        if let Ok(Ok(res)) = tokio::time::timeout(
            Duration::from_millis(500),
            http.0.request(
                Request::get(format!("http://{public}/health"))
                    .body(Full::new(Bytes::new()))
                    .unwrap(),
            ),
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

    let bearer = format!("Bearer {TOKEN}");
    assert_unauthorized(&http.mcp(public, "initialize", None).await, false);
    let wrong = format!("Bearer {TOKEN}{TOKEN}");
    assert_unauthorized(&http.mcp(public, "initialize", Some(&wrong)).await, true);
    let list = http.mcp(public, "tools/list", Some(&bearer)).await;
    assert_eq!(list.status, StatusCode::OK, "{}", list.body);
    assert!(!tool_names(&list.body).is_empty());
    let list = http.mcp(lan, "tools/list", None).await;
    assert_eq!(list.status, StatusCode::OK, "{}", list.body);

    child.kill().unwrap();
    child.wait().unwrap();
    let out = std::fs::read_to_string(&log).unwrap()
        + &std::fs::read_to_string(dir.join("err.log")).unwrap();
    assert!(out.contains("public listener"), "{out}");
    assert!(!out.contains(TOKEN), "the token reached the log: {out}");
    assert!(
        !out.to_ascii_lowercase().contains("authorization"),
        "the Authorization header reached the log: {out}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Starts the real binary with a fault in the public listener's settings and checks what it
/// must do anyway: serve the LAN (`/health`, `/mcp`, the container's healthcheck), say why
/// in one error, and print no secret. Returns that error line.
async fn lan_only(dir: &std::path::Path, env: &[(&str, &str)]) -> String {
    let running = Running::start(dir, env);
    let http = Http::new();
    assert_eq!(
        http.get(running.lan, "/health").await.status,
        StatusCode::OK
    );
    let init = http.mcp(running.lan, "initialize", None).await;
    assert_eq!(init.status, StatusCode::OK, "{}", init.body);
    assert!(running.healthcheck_passes(), "{}", running.output());
    let out = running.output();
    for secret in [TOKEN, "hunter2", "owner@"] {
        assert!(!out.contains(secret), "a secret was printed: {out}");
    }
    assert!(!out.contains("public listener: /mcp"), "{out}");
    running.error_line()
}

const GOOGLE: [(&str, &str); 4] = [
    ("SPOKES_PUBLIC_URL", "https://spokes.example.com"),
    ("SPOKES_GOOGLE_CLIENT_ID", "id.apps.googleusercontent.com"),
    ("SPOKES_GOOGLE_CLIENT_SECRET", "hunter2-google-secret"),
    ("SPOKES_OAUTH_ALLOWED_EMAIL", "owner@example.com"),
];

/// The outage of 2026-12-14: the Google sign-in values reached the container, the token did not.
#[tokio::test]
async fn google_values_without_the_token_leave_the_lan_serving() {
    let dir = temp_dir("no-token");
    let error = lan_only(&dir, &GOOGLE).await;
    assert!(
        error.contains("SPOKES_PUBLIC_BIND, SPOKES_MCP_TOKEN are missing"),
        "{error}"
    );
    // Every missing variable is named at once, whichever group it belongs to.
    let error = lan_only(&dir, &GOOGLE[1..]).await;
    assert!(
        error.contains("SPOKES_PUBLIC_URL, SPOKES_PUBLIC_BIND, SPOKES_MCP_TOKEN are missing"),
        "{error}"
    );
    assert!(!dir.join("auth.db").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_bad_public_setting_turns_the_public_listener_off_and_names_it() {
    let dir = temp_dir("bad-setting");
    let free = free_addr().to_string();
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let taken_addr = taken.local_addr().unwrap().to_string();
    let bind = ("SPOKES_PUBLIC_BIND", free.as_str());
    let token = ("SPOKES_MCP_TOKEN", TOKEN);
    let cases: [(&[(&str, &str)], &str); 5] = [
        (&[bind], "SPOKES_MCP_TOKEN is missing"),
        (&[token], "SPOKES_PUBLIC_BIND is missing"),
        (
            &[bind, ("SPOKES_MCP_TOKEN", "short")],
            "SPOKES_MCP_TOKEN must be at least 32",
        ),
        (
            &[("SPOKES_PUBLIC_BIND", "not-an-address"), token],
            "SPOKES_PUBLIC_BIND 'not-an-address'",
        ),
        (
            &[("SPOKES_PUBLIC_BIND", taken_addr.as_str()), token],
            "cannot listen on",
        ),
    ];
    for (env, expected) in cases {
        let error = lan_only(&dir, env).await;
        assert!(error.contains(expected), "{expected}: {error}");
        assert!(
            std::net::TcpStream::connect(&free).is_err(),
            "the public listener is up with {env:?}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn an_auth_file_that_will_not_open_turns_the_public_listener_off() {
    let dir = temp_dir("bad-auth-db");
    std::fs::create_dir_all(dir.join("auth.db")).unwrap();
    let free = free_addr().to_string();
    let mut env = GOOGLE.to_vec();
    env.push(("SPOKES_PUBLIC_BIND", &free));
    env.push(("SPOKES_MCP_TOKEN", TOKEN));
    let error = lan_only(&dir, &env).await;
    assert!(error.contains("auth.db"), "{error}");
    assert!(std::net::TcpStream::connect(&free).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}
