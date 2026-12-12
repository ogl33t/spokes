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

/// Runs the real binary with only the given SPOKES_* settings; returns (exit ok, all output).
fn run_binary(dir: &std::path::Path, env: &[(&str, &str)]) -> (bool, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_spokes"));
    for (k, _) in std::env::vars() {
        if k.starts_with("SPOKES_") {
            cmd.env_remove(k);
        }
    }
    cmd.env("SPOKES_DB_PATH", dir.join("spokes.db"))
        .env("SPOKES_BIND", "127.0.0.1:0");
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.output().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), text)
}

#[test]
fn a_partial_setting_refuses_to_start_naming_what_is_missing() {
    let dir = temp_dir("partial");
    let (ok, out) = run_binary(&dir, &[("SPOKES_PUBLIC_BIND", "127.0.0.1:0")]);
    assert!(!ok, "{out}");
    assert!(
        out.contains("SPOKES_MCP_TOKEN is missing"),
        "names the missing token: {out}"
    );

    let (ok, out) = run_binary(&dir, &[("SPOKES_MCP_TOKEN", TOKEN)]);
    assert!(!ok, "{out}");
    assert!(
        out.contains("SPOKES_PUBLIC_BIND is missing"),
        "names the missing bind: {out}"
    );
    assert!(!out.contains(TOKEN), "the token was printed: {out}");

    let (ok, out) = run_binary(
        &dir,
        &[
            ("SPOKES_PUBLIC_BIND", "127.0.0.1:0"),
            ("SPOKES_MCP_TOKEN", "short"),
        ],
    );
    assert!(!ok, "{out}");
    assert!(
        out.contains("SPOKES_MCP_TOKEN must be at least 32"),
        "{out}"
    );

    let (ok, out) = run_binary(
        &dir,
        &[
            ("SPOKES_PUBLIC_BIND", "not-an-address"),
            ("SPOKES_MCP_TOKEN", TOKEN),
        ],
    );
    assert!(!ok, "{out}");
    assert!(out.contains("SPOKES_PUBLIC_BIND 'not-an-address'"), "{out}");
    assert!(!out.contains(TOKEN), "the token was printed: {out}");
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
