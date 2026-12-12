//! OAuth routes: metadata, registration, authorize, the Google callback and the token
//! endpoint. Thin adapters over [`AuthorizationServer`]; mounted on the public listener
//! only, and only when OAuth is configured. Never logs codes, tokens, secrets or the
//! `Authorization` header (the log never holds that word: `scripts/verify` greps for it).

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::rejection::JsonRejection;
use axum::extract::{DefaultBodyLimit, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::json;
use url::Url;

use super::{
    AuthorizationServer, AuthorizeError, AuthorizeParams, CallbackError, CallbackParams,
    ClientCredentials, RegistrationError, RegistrationRequest, TokenError, TokenRequest,
};

type Server = Arc<AuthorizationServer>;

/// The largest registration or token request body read: both are a few hundred bytes, and
/// these routes answer anyone on the internet.
const MAX_BODY_BYTES: usize = 64 * 1024;

/// The OAuth routes, served beside `/mcp` on the public listener.
pub fn router(server: Server) -> Router {
    Router::new()
        .route(
            "/.well-known/oauth-protected-resource",
            get(protected_resource),
        )
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get(protected_resource),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(authorization_server),
        )
        .route(
            "/.well-known/openid-configuration",
            get(authorization_server),
        )
        .route(
            "/oauth/register",
            post(register).layer(DefaultBodyLimit::max(MAX_BODY_BYTES)),
        )
        .route("/oauth/authorize", get(authorize))
        .route("/oauth/google/callback", get(google_callback))
        .route("/oauth/token", post(token))
        .with_state(server)
}

async fn protected_resource(State(server): State<Server>) -> Response {
    Json(server.protected_resource_metadata()).into_response()
}

async fn authorization_server(State(server): State<Server>) -> Response {
    Json(server.authorization_server_metadata()).into_response()
}

/// The body is read by axum's `Json` extractor: `Content-Type: application/json`, as RFC
/// 7591 §3.1 has it, and at most [`MAX_BODY_BYTES`] (the route's body limit).
async fn register(
    State(server): State<Server>,
    request: Result<Json<RegistrationRequest>, JsonRejection>,
) -> Response {
    let request = match request {
        Ok(Json(request)) => request,
        Err(rejection) if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE => {
            return oauth_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "invalid_client_metadata",
                "the registration is too large",
            );
        }
        Err(_) => {
            return oauth_error(
                StatusCode::BAD_REQUEST,
                "invalid_client_metadata",
                "the body is not a JSON client registration sent as application/json",
            );
        }
    };
    match server.register(request).await {
        Ok(registered) => (StatusCode::CREATED, no_store(), Json(registered)).into_response(),
        Err(error) => registration_error(&error),
    }
}

fn registration_error(error: &RegistrationError) -> Response {
    match error {
        RegistrationError::Database(_) | RegistrationError::Random(_) => {
            tracing::error!(%error, "client registration failed");
            oauth_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                error.code(),
                "registration failed",
            )
        }
        _ => {
            tracing::info!(error = error.code(), "client registration refused");
            oauth_error(StatusCode::BAD_REQUEST, error.code(), &error.to_string())
        }
    }
}

async fn authorize(
    State(server): State<Server>,
    Query(params): Query<AuthorizeParams>,
) -> Response {
    match server.begin_authorization(params).await {
        Ok(google) => found(&google),
        Err(AuthorizeError::Redirect { location, error }) => {
            tracing::info!(error, "sign-in request refused");
            found(&location)
        }
        Err(AuthorizeError::BadRequest(problem)) => {
            tracing::info!(problem, "sign-in request rejected");
            page(StatusCode::BAD_REQUEST, problem)
        }
        Err(error) => {
            tracing::error!(%error, "sign-in request failed");
            page(
                StatusCode::INTERNAL_SERVER_ERROR,
                "something went wrong; try again",
            )
        }
    }
}

async fn google_callback(
    State(server): State<Server>,
    Query(params): Query<CallbackParams>,
) -> Response {
    match server.complete_authorization(params).await {
        Ok(location) => found(&location),
        Err(CallbackError::BadRequest(problem)) => {
            tracing::info!(problem, "Google callback rejected");
            page(StatusCode::BAD_REQUEST, problem)
        }
        Err(error) => {
            tracing::error!(%error, "Google callback failed");
            page(
                StatusCode::INTERNAL_SERVER_ERROR,
                "something went wrong; start again from your app",
            )
        }
    }
}

async fn token(State(server): State<Server>, headers: HeaderMap, body: Bytes) -> Response {
    if body.len() > MAX_BODY_BYTES {
        return oauth_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "invalid_request",
            "the token request is too large",
        );
    }
    let basic = match headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(ClientCredentials::from_authorization)
    {
        None => None,
        Some(Ok(credentials)) => Some(credentials),
        Some(Err(_)) => {
            return token_error(&TokenError::InvalidClient {
                basic_challenge: true,
            });
        }
    };
    let result = match TokenRequest::from_form(&body) {
        Ok(request) => server.exchange_token(request, basic).await,
        Err(error) => Err(error),
    };
    match result {
        Ok(tokens) => (StatusCode::OK, no_store(), Json(tokens)).into_response(),
        Err(error) => token_error(&error),
    }
}

fn token_error(error: &TokenError) -> Response {
    let status = match error {
        TokenError::InvalidClient { .. } => StatusCode::UNAUTHORIZED,
        TokenError::Database(_) | TokenError::Random(_) => {
            tracing::error!(%error, "token request failed");
            StatusCode::INTERNAL_SERVER_ERROR
        }
        _ => StatusCode::BAD_REQUEST,
    };
    if status != StatusCode::INTERNAL_SERVER_ERROR {
        tracing::info!(error = error.code(), "token request refused");
    }
    let description = if status == StatusCode::INTERNAL_SERVER_ERROR {
        "the token request failed".to_owned()
    } else {
        error.to_string()
    };
    let mut response = oauth_error(status, error.code(), &description);
    if matches!(
        error,
        TokenError::InvalidClient {
            basic_challenge: true
        }
    ) {
        response.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            HeaderValue::from_static(r#"Basic realm="spokes""#),
        );
    }
    response
}

/// An OAuth JSON error body, never cached.
fn oauth_error(status: StatusCode, code: &str, description: &str) -> Response {
    (
        status,
        no_store(),
        Json(json!({ "error": code, "error_description": description })),
    )
        .into_response()
}

fn no_store() -> [(header::HeaderName, HeaderValue); 2] {
    [
        (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        (header::PRAGMA, HeaderValue::from_static("no-cache")),
    ]
}

/// 302 to `location`.
fn found(location: &Url) -> Response {
    match HeaderValue::from_str(location.as_str()) {
        Ok(value) => (StatusCode::FOUND, no_store(), [(header::LOCATION, value)]).into_response(),
        Err(_) => page(
            StatusCode::INTERNAL_SERVER_ERROR,
            "the redirect could not be built",
        ),
    }
}

/// What the browser shows when the request cannot be sent back to the client: plain text.
fn page(status: StatusCode, problem: &str) -> Response {
    (status, no_store(), format!("Spokes sign-in: {problem}\n")).into_response()
}
