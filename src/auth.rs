//! Access to `/mcp` on the public listener: the static bearer token (`SPOKES_MCP_TOKEN`)
//! or, when OAuth is configured, an access token Spokes issued (`crate::oauth`).
//! The LAN listener stays open; only the public router wraps `/mcp` in [`require_token`].

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use crate::oauth::AuthorizationServer;

/// The shortest token accepted: the public listener faces the internet.
pub const MIN_TOKEN_LEN: usize = 32;

/// The static bearer token. Its `Debug` never shows the value, so no log line can carry it.
#[derive(Clone)]
pub struct McpToken(Arc<str>);

impl McpToken {
    /// Refuses a token shorter than [`MIN_TOKEN_LEN`] (surrounding whitespace is dropped).
    pub fn new(token: impl AsRef<str>) -> anyhow::Result<Self> {
        let token = token.as_ref().trim();
        if token.chars().count() < MIN_TOKEN_LEN {
            anyhow::bail!(
                "SPOKES_MCP_TOKEN must be at least {MIN_TOKEN_LEN} characters (e.g. `openssl rand -hex 32`)"
            );
        }
        Ok(McpToken(token.into()))
    }

    /// True when `presented` is this token, in time that does not depend on where they differ.
    pub fn matches(&self, presented: &str) -> bool {
        constant_time_eq(self.0.as_bytes(), presented.as_bytes())
    }
}

impl std::fmt::Debug for McpToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("McpToken(<redacted>)")
    }
}

/// Compares every byte of the longer input, so the time taken reveals only the lengths.
pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let len = a.len().max(b.len());
    let mut diff = u8::from(a.len() != b.len());
    for i in 0..len {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= std::hint::black_box(x ^ y);
    }
    diff == 0
}

/// What the request carried in `Authorization`.
enum Presented<'a> {
    Nothing,
    Bearer(&'a str),
}

fn presented(req: &Request) -> Presented<'_> {
    let Some(value) = req.headers().get(header::AUTHORIZATION) else {
        return Presented::Nothing;
    };
    let value = value.to_str().unwrap_or_default();
    match value.split_once(' ') {
        Some((scheme, token)) if scheme.eq_ignore_ascii_case("bearer") => {
            Presented::Bearer(token.trim())
        }
        // Another scheme, or garbage: treated as a wrong token.
        _ => Presented::Bearer(""),
    }
}

/// What the public `/mcp` guard checks a bearer token against.
#[derive(Clone)]
pub struct McpAuth {
    token: McpToken,
    oauth: Option<Arc<AuthorizationServer>>,
    /// `, resource_metadata="..."` for the challenge when OAuth is on, else empty.
    resource_metadata: Arc<str>,
}

impl McpAuth {
    /// With `oauth`, an issued access token opens `/mcp` too and every 401 points clients
    /// at the protected-resource metadata.
    pub fn new(token: McpToken, oauth: Option<Arc<AuthorizationServer>>) -> Self {
        let resource_metadata = oauth
            .as_ref()
            .map(|server| {
                format!(
                    r#", resource_metadata="{}""#,
                    server.resource_metadata_url()
                )
            })
            .unwrap_or_default();
        McpAuth {
            token,
            oauth,
            resource_metadata: resource_metadata.into(),
        }
    }

    /// Whether `presented` is the static token or a live access token Spokes issued.
    async fn accepts(&self, presented: &str) -> Result<bool, crate::oauth::StoreError> {
        if self.token.matches(presented) {
            return Ok(true);
        }
        match &self.oauth {
            // An empty bearer can never be a token; skip the lookup.
            Some(server) if !presented.is_empty() => server.verify_access_token(presented).await,
            _ => Ok(false),
        }
    }
}

/// Middleware: passes the request on only with `Authorization: Bearer <token>`, where the
/// token is `SPOKES_MCP_TOKEN` or a live access token. Never logs the header or the token.
pub async fn require_token(State(auth): State<McpAuth>, req: Request, next: Next) -> Response {
    let presented = match presented(&req) {
        Presented::Nothing => return unauthorized(&auth, false),
        Presented::Bearer(token) => token.to_owned(),
    };
    match auth.accepts(&presented).await {
        Ok(true) => next.run(req).await,
        Ok(false) => unauthorized(&auth, true),
        Err(error) => {
            tracing::error!(%error, "checking an access token failed");
            let body = serde_json::json!({
                "error": "temporarily_unavailable",
                "error_description": "the token could not be checked; try again",
            });
            (StatusCode::SERVICE_UNAVAILABLE, axum::Json(body)).into_response()
        }
    }
}

/// 401 with a JSON body and a `WWW-Authenticate: Bearer` challenge (RFC 6750), which names
/// the protected-resource metadata (RFC 9728) when OAuth is on.
fn unauthorized(auth: &McpAuth, wrong_token: bool) -> Response {
    let (error, description) = if wrong_token {
        (
            r#", error="invalid_token""#,
            "the bearer token is not valid",
        )
    } else {
        ("", "a bearer token is required")
    };
    let challenge = format!(r#"Bearer realm="spokes"{error}{}"#, auth.resource_metadata);
    let body = serde_json::json!({"error": "invalid_token", "error_description": description});
    let mut res = (StatusCode::UNAUTHORIZED, axum::Json(body)).into_response();
    if let Ok(challenge) = HeaderValue::from_str(&challenge) {
        res.headers_mut()
            .insert(header::WWW_AUTHENTICATE, challenge);
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    #[test]
    fn equal_only_when_every_byte_and_the_length_match() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
        assert!(!constant_time_eq(b"abc", b""));
        assert!(!constant_time_eq(b"", b"a"));
        assert!(constant_time_eq(b"", b""));
    }

    #[test]
    fn token_matches_only_itself() {
        let token = McpToken::new(TOKEN).unwrap();
        assert!(token.matches(TOKEN));
        assert!(!token.matches(&TOKEN[1..]));
        assert!(!token.matches(&format!("{TOKEN}x")));
        assert!(!token.matches(""));
    }

    #[test]
    fn surrounding_whitespace_is_dropped() {
        let token = McpToken::new(format!(" {TOKEN}\n")).unwrap();
        assert!(token.matches(TOKEN));
    }

    #[test]
    fn short_token_is_refused_by_name() {
        let err = McpToken::new("short").unwrap_err().to_string();
        assert!(err.contains("SPOKES_MCP_TOKEN"), "{err}");
        assert!(err.contains("32"), "{err}");
    }

    #[test]
    fn debug_never_shows_the_token() {
        let token = McpToken::new(TOKEN).unwrap();
        let shown = format!("{token:?}");
        assert!(!shown.contains(TOKEN), "{shown}");
        assert!(shown.contains("redacted"), "{shown}");
    }
}
