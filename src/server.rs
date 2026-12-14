//! HTTP wiring: Streamable HTTP MCP on `/mcp` (stateless), the read-only JSON API on
//! `/api` (see `api.rs`) and a `/health` probe. The same app is served on the LAN listener
//! as it is and, when configured, on the public listener with `/mcp` behind a token; there
//! the OAuth routes (`oauth::routes`) are served too when Google sign-in is configured.

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::http::StatusCode;
use axum::middleware;
use axum::routing::get;
use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};

use crate::config::Config;
use crate::tools::{Db, Spokes};

/// The routers for each listener; both share one database connection and MCP service.
pub struct Apps {
    /// `SPOKES_BIND`: everything open, as it has always been.
    pub lan: Router,
    /// `SPOKES_PUBLIC_BIND`: the same routes, with `/mcp` needing `SPOKES_MCP_TOKEN` or an
    /// access token Spokes issued, plus the OAuth routes when Google sign-in is configured.
    pub public: Option<Router>,
}

/// Opens the database and builds the LAN app router.
pub fn app(config: &Config) -> anyhow::Result<Router> {
    Ok(apps(config)?.lan)
}

/// Opens the database and builds the router for each configured listener.
pub fn apps(config: &Config) -> anyhow::Result<Apps> {
    let conn = crate::db::open(&config.db_path)?;
    let db: Db = Arc::new(Mutex::new(conn));

    let mut mcp_config = StreamableHttpServerConfig::default()
        // Stateless: no protocol sessions, every request is self-contained.
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .with_sse_keep_alive(None);
    mcp_config = match &config.allowed_hosts {
        Some(hosts) => mcp_config.with_allowed_hosts(hosts.clone()),
        None => mcp_config.disable_allowed_hosts(),
    };
    mcp_config = if config.allowed_origins.is_empty() {
        mcp_config.enforce_origin_validation()
    } else {
        mcp_config.with_allowed_origins(config.allowed_origins.clone())
    };

    let router = Spokes::router();
    let mcp_db = db.clone();
    let tz = config.tz;
    let hints = config.hints;
    let mcp = StreamableHttpService::new(
        move || Ok(Spokes::new(mcp_db.clone(), router.clone(), tz, hints)),
        Arc::new(NeverSessionManager::default()),
        mcp_config,
    );

    // Opened after `db::open` has created and migrated the file.
    let api = crate::api::router(config)?;

    let rest = Router::new()
        .nest("/api", api)
        .route("/health", get(move || health(db.clone())));
    let public = config.public.as_ref().and_then(|public| {
        let oauth = public
            .oauth
            .as_ref()
            .map(|settings| {
                let auth_db = config.db_path.with_file_name(crate::oauth::AUTH_DB_FILE);
                crate::oauth::open(settings, &auth_db).map(Arc::new)
            })
            .transpose();
        let oauth = match oauth {
            Ok(oauth) => oauth,
            Err(e) => {
                log_public_listener_off(&format!("{e:#}"));
                return None;
            }
        };
        tracing::info!(bind = %public.bind, "public listener: /mcp needs the bearer token");
        if let Some(settings) = &public.oauth {
            tracing::info!(
                issuer = %settings.public_url,
                "Google sign-in is on: /mcp also accepts access tokens issued at /oauth"
            );
        }
        let auth = crate::auth::McpAuth::new(public.token.clone(), oauth.clone());
        // route_layer guards the /mcp routes only; other paths are left as on the LAN.
        let mut router = Router::new()
            .nest_service("/mcp", mcp.clone())
            .route_layer(middleware::from_fn_with_state(
                auth,
                crate::auth::require_token,
            ))
            .merge(rest.clone());
        if let Some(oauth) = oauth {
            router = router.merge(crate::oauth::routes::router(oauth));
        }
        Some(router)
    });
    let lan = Router::new().nest_service("/mcp", mcp).merge(rest);
    Ok(Apps { lan, public })
}

/// The one way a public listener that cannot be served is reported.
pub fn log_public_listener_off(fault: &str) {
    tracing::error!("public listener is off, serving the LAN listener only: {fault}");
}

/// 200 "ok" when the database answers a trivial query.
async fn health(db: Db) -> (StatusCode, &'static str) {
    let ok = tokio::task::spawn_blocking(move || {
        let conn = db.lock().unwrap_or_else(|p| p.into_inner());
        conn.query_row("SELECT 1", [], |r| r.get::<_, i64>(0))
            .is_ok()
    })
    .await
    .unwrap_or(false);
    if ok {
        (StatusCode::OK, "ok")
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, "database unavailable")
    }
}
