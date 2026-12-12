//! The authorization server: dynamic client registration (RFC 7591), the
//! authorization code flow with PKCE (OAuth 2.1) delegated to Google sign-in,
//! the token endpoint, access-token checks for `/mcp`, and the metadata
//! documents (RFC 8414, RFC 9728).

use std::collections::HashMap;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use url::Url;

use super::client_auth::ClientCredentials;
use super::google::GoogleSignIn;
use super::pkce::{self, PkcePair, S256};
use super::secrets::{SecretError, hash_secret, random_secret, secret_matches_hash};
use super::store::{
    ClientRow, NewClient, NewCode, NewPending, NewTokenPair, OAuthStore, StoreError,
};

/// How long an access token is accepted.
pub const ACCESS_TOKEN_TTL: Duration = Duration::from_secs(60 * 60);
/// How long a refresh token is accepted (it is replaced on every use).
pub const REFRESH_TOKEN_TTL: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// How long an authorization code is accepted.
pub const CODE_TTL: Duration = Duration::from_secs(5 * 60);
/// How long a sign-in may stay at Google.
pub const PENDING_TTL: Duration = Duration::from_secs(10 * 60);
/// Most clients dynamic registration will hold.
pub const MAX_CLIENTS: i64 = 500;

/// Most redirect URIs one client may register.
const MAX_REDIRECT_URIS: usize = 10;
/// Longest redirect URI or client name accepted.
const MAX_FIELD_CHARS: usize = 2000;

const AUTH_NONE: &str = "none";
const AUTH_POST: &str = "client_secret_post";
const AUTH_BASIC: &str = "client_secret_basic";
const GRANT_CODE: &str = "authorization_code";
const GRANT_REFRESH: &str = "refresh_token";

/// The scope Spokes advertises.
const SCOPE: &str = "mcp";

/// What `resource_name` says in the protected-resource metadata.
const RESOURCE_NAME: &str = "Spokes";

/// Spokes as an OAuth 2.1 authorization server for its own `/mcp`.
pub struct AuthorizationServer {
    store: OAuthStore,
    google: GoogleSignIn,
    issuer: String,
    allowed_email: String,
}

// ---------------------------------------------------------------------------
// Registration

/// An RFC 7591 registration request. Fields Spokes does not use are ignored.
#[derive(Default, Deserialize)]
pub struct RegistrationRequest {
    pub redirect_uris: Option<Vec<String>>,
    pub token_endpoint_auth_method: Option<String>,
    pub grant_types: Option<Vec<String>>,
    pub response_types: Option<Vec<String>>,
    pub client_name: Option<String>,
}

/// The registered client. `client_secret` is shown only here, once.
#[derive(Serialize)]
pub struct RegistrationResponse {
    pub client_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    pub client_id_issued_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_secret_expires_at: Option<i64>,
    pub redirect_uris: Vec<String>,
    pub token_endpoint_auth_method: String,
    pub grant_types: Vec<String>,
    pub response_types: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_name: Option<String>,
}

/// Registration was refused.
#[derive(Debug, thiserror::Error)]
pub enum RegistrationError {
    #[error("{0}")]
    InvalidRedirectUri(&'static str),
    #[error("{0}")]
    InvalidClientMetadata(&'static str),
    #[error("the client limit ({MAX_CLIENTS}) has been reached")]
    TooManyClients,
    #[error(transparent)]
    Database(#[from] StoreError),
    #[error(transparent)]
    Random(#[from] SecretError),
}

impl RegistrationError {
    /// The RFC 7591 error code.
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidRedirectUri(_) => "invalid_redirect_uri",
            Self::InvalidClientMetadata(_) | Self::TooManyClients => "invalid_client_metadata",
            Self::Database(_) | Self::Random(_) => "server_error",
        }
    }
}

// ---------------------------------------------------------------------------
// Authorization

/// Query parameters of `GET /oauth/authorize`.
#[derive(Default, Deserialize)]
pub struct AuthorizeParams {
    pub response_type: Option<String>,
    pub client_id: Option<String>,
    pub redirect_uri: Option<String>,
    pub code_challenge: Option<String>,
    pub code_challenge_method: Option<String>,
    pub state: Option<String>,
    pub scope: Option<String>,
    pub resource: Option<String>,
}

/// The authorization request cannot go on to Google.
#[derive(Debug, thiserror::Error)]
pub enum AuthorizeError {
    /// The client or redirect URI cannot be trusted: show a page, never redirect.
    #[error("{0}")]
    BadRequest(&'static str),
    /// Send the browser back to the client with an OAuth error.
    #[error("authorization refused with {error}")]
    Redirect { location: Url, error: &'static str },
    #[error(transparent)]
    Database(#[from] StoreError),
    #[error(transparent)]
    Random(#[from] SecretError),
}

/// Query parameters of `GET /oauth/google/callback`.
#[derive(Default, Deserialize)]
pub struct CallbackParams {
    pub state: Option<String>,
    pub code: Option<String>,
    pub error: Option<String>,
}

/// Google's answer cannot be matched to a sign-in in progress.
#[derive(Debug, thiserror::Error)]
pub enum CallbackError {
    #[error("{0}")]
    BadRequest(&'static str),
    #[error(transparent)]
    Database(#[from] StoreError),
    #[error(transparent)]
    Random(#[from] SecretError),
}

// ---------------------------------------------------------------------------
// Token endpoint

/// The form fields of `POST /oauth/token`.
#[derive(Default)]
pub struct TokenRequest {
    pub grant_type: Option<String>,
    pub code: Option<String>,
    pub redirect_uri: Option<String>,
    pub code_verifier: Option<String>,
    pub refresh_token: Option<String>,
    pub client_id: Option<String>,
    pub client_secret: Option<String>,
}

impl TokenRequest {
    /// Reads an `application/x-www-form-urlencoded` body. Unknown fields are
    /// ignored; a repeated field is `invalid_request` (RFC 6749 §3.2).
    pub fn from_form(body: &[u8]) -> Result<Self, TokenError> {
        let mut fields: HashMap<String, String> = HashMap::new();
        for (key, value) in url::form_urlencoded::parse(body) {
            if fields
                .insert(key.into_owned(), value.into_owned())
                .is_some()
            {
                return Err(TokenError::InvalidRequest("a parameter is repeated"));
            }
        }
        let mut take = |key: &str| fields.remove(key).filter(|value| !value.is_empty());
        Ok(Self {
            grant_type: take("grant_type"),
            code: take("code"),
            redirect_uri: take("redirect_uri"),
            code_verifier: take("code_verifier"),
            refresh_token: take("refresh_token"),
            client_id: take("client_id"),
            client_secret: take("client_secret"),
        })
    }
}

/// A successful token response (RFC 6749 §5.1).
#[derive(Serialize)]
pub struct TokenResponse {
    pub access_token: String,
    pub token_type: &'static str,
    pub expires_in: u64,
    pub refresh_token: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
}

/// A token request was refused (RFC 6749 §5.2).
#[derive(Debug, thiserror::Error)]
pub enum TokenError {
    #[error("{0}")]
    InvalidRequest(&'static str),
    /// `basic_challenge`: answer with `WWW-Authenticate: Basic`.
    #[error("client authentication failed")]
    InvalidClient { basic_challenge: bool },
    #[error("{0}")]
    InvalidGrant(&'static str),
    #[error("only authorization_code and refresh_token are supported")]
    UnsupportedGrantType,
    #[error(transparent)]
    Database(#[from] StoreError),
    #[error(transparent)]
    Random(#[from] SecretError),
}

impl TokenError {
    /// The RFC 6749 error code.
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidRequest(_) => "invalid_request",
            Self::InvalidClient { .. } => "invalid_client",
            Self::InvalidGrant(_) => "invalid_grant",
            Self::UnsupportedGrantType => "unsupported_grant_type",
            Self::Database(_) | Self::Random(_) => "server_error",
        }
    }
}

// ---------------------------------------------------------------------------

impl AuthorizationServer {
    /// `issuer` is Spokes' public base URL without a trailing slash; `allowed_email` is
    /// the one Google account that may sign in.
    pub fn new(
        store: OAuthStore,
        google: GoogleSignIn,
        issuer: impl Into<String>,
        allowed_email: impl Into<String>,
    ) -> Self {
        Self {
            store,
            google,
            issuer: issuer.into().trim_end_matches('/').to_owned(),
            allowed_email: allowed_email.into(),
        }
    }

    /// The issuer: Spokes' public base URL.
    pub fn issuer(&self) -> &str {
        &self.issuer
    }

    /// Where `/mcp`'s 401 points clients for the protected-resource metadata.
    pub fn resource_metadata_url(&self) -> String {
        format!("{}/.well-known/oauth-protected-resource/mcp", self.issuer)
    }

    /// RFC 9728 protected-resource metadata for `/mcp`.
    pub fn protected_resource_metadata(&self) -> Value {
        json!({
            "resource": format!("{}/mcp", self.issuer),
            "authorization_servers": [self.issuer],
            "bearer_methods_supported": ["header"],
            "scopes_supported": [SCOPE],
            "resource_name": RESOURCE_NAME,
        })
    }

    /// RFC 8414 authorization-server metadata.
    pub fn authorization_server_metadata(&self) -> Value {
        json!({
            "issuer": self.issuer,
            "authorization_endpoint": format!("{}/oauth/authorize", self.issuer),
            "token_endpoint": format!("{}/oauth/token", self.issuer),
            "registration_endpoint": format!("{}/oauth/register", self.issuer),
            "response_types_supported": ["code"],
            "grant_types_supported": [GRANT_CODE, GRANT_REFRESH],
            "code_challenge_methods_supported": [S256],
            "token_endpoint_auth_methods_supported": [AUTH_NONE, AUTH_POST, AUTH_BASIC],
            "scopes_supported": [SCOPE],
            "authorization_response_iss_parameter_supported": true,
        })
    }

    /// Registers a client (RFC 7591).
    pub async fn register(
        &self,
        request: RegistrationRequest,
    ) -> Result<RegistrationResponse, RegistrationError> {
        let redirect_uris = checked_redirect_uris(request.redirect_uris)?;
        let method = request
            .token_endpoint_auth_method
            .unwrap_or_else(|| AUTH_NONE.to_owned());
        if ![AUTH_NONE, AUTH_POST, AUTH_BASIC].contains(&method.as_str()) {
            return Err(RegistrationError::InvalidClientMetadata(
                "token_endpoint_auth_method must be none, client_secret_post or client_secret_basic",
            ));
        }
        let grant_types = checked_list(
            request.grant_types,
            &[GRANT_CODE, GRANT_REFRESH],
            &[GRANT_CODE, GRANT_REFRESH],
            "grant_types may only hold authorization_code and refresh_token",
        )?;
        let response_types = checked_list(
            request.response_types,
            &["code"],
            &["code"],
            "response_types may only hold code",
        )?;
        let client_name = request.client_name.filter(|name| !name.trim().is_empty());
        if client_name
            .as_ref()
            .is_some_and(|name| name.chars().count() > MAX_FIELD_CHARS)
        {
            return Err(RegistrationError::InvalidClientMetadata(
                "client_name is too long",
            ));
        }
        if self.store.client_count().await? >= MAX_CLIENTS {
            return Err(RegistrationError::TooManyClients);
        }

        let client_id = random_secret()?;
        let client_secret = if method == AUTH_NONE {
            None
        } else {
            Some(random_secret()?)
        };
        self.store
            .insert_client(NewClient {
                client_id: client_id.clone(),
                client_secret_hash: client_secret.as_deref().map(hash_secret),
                token_endpoint_auth_method: method.clone(),
                client_name: client_name.clone(),
                redirect_uris: redirect_uris.clone(),
            })
            .await?;
        tracing::info!(%client_id, method = %method, "OAuth client registered");
        Ok(RegistrationResponse {
            client_id,
            client_secret_expires_at: client_secret.as_ref().map(|_| 0),
            client_secret,
            client_id_issued_at: chrono::Utc::now().timestamp(),
            redirect_uris,
            token_endpoint_auth_method: method,
            grant_types,
            response_types,
            client_name,
        })
    }

    /// Checks an authorization request and returns the Google URL that signs
    /// the owner in.
    pub async fn begin_authorization(
        &self,
        params: AuthorizeParams,
    ) -> Result<Url, AuthorizeError> {
        self.store.purge_expired().await?;
        let client_id = params
            .client_id
            .as_deref()
            .ok_or(AuthorizeError::BadRequest("client_id is missing"))?;
        let client = self
            .store
            .find_client(client_id)
            .await?
            .ok_or(AuthorizeError::BadRequest("unknown client_id"))?;
        let redirect_uri = registered_redirect_uri(&client, params.redirect_uri.as_deref())?;
        let state = params.state.as_deref();
        let refuse = |error, description| {
            self.error_redirect(&redirect_uri, error, Some(description), state)
                .map_or_else(
                    |bad| bad,
                    |location| AuthorizeError::Redirect { location, error },
                )
        };
        match params.response_type.as_deref() {
            Some("code") => {}
            None => return Err(refuse("invalid_request", "response_type is missing")),
            Some(_) => {
                return Err(refuse(
                    "unsupported_response_type",
                    "only response_type=code is supported",
                ));
            }
        }
        let Some(code_challenge) = params.code_challenge.as_deref() else {
            return Err(refuse("invalid_request", "code_challenge is required"));
        };
        if params.code_challenge_method.as_deref() != Some(S256) {
            return Err(refuse(
                "invalid_request",
                "code_challenge_method must be S256",
            ));
        }
        if !pkce::is_valid_challenge(code_challenge) {
            return Err(refuse("invalid_request", "code_challenge is malformed"));
        }

        let handle = random_secret()?;
        let nonce = random_secret()?;
        let google_pkce = PkcePair::generate()?;
        self.store
            .insert_pending(
                NewPending {
                    id_hash: hash_secret(&handle),
                    client_id: client.client_id.clone(),
                    redirect_uri: redirect_uri.clone(),
                    code_challenge: code_challenge.to_owned(),
                    client_state: params.state.clone(),
                    scope: params.scope.clone(),
                    resource: params.resource.clone(),
                    google_nonce: nonce.clone(),
                    google_code_verifier: google_pkce.verifier,
                },
                PENDING_TTL,
            )
            .await?;
        Ok(self.google.authorization_url(
            &self.google_redirect_uri(),
            &handle,
            &nonce,
            &google_pkce.challenge,
        ))
    }

    /// Finishes a sign-in when Google sends the browser back, and returns
    /// where to send it next: the client's redirect URI with a code, or with
    /// an error.
    pub async fn complete_authorization(
        &self,
        params: CallbackParams,
    ) -> Result<Url, CallbackError> {
        let handle = params
            .state
            .as_deref()
            .ok_or(CallbackError::BadRequest("state is missing"))?;
        let pending = self.store.take_pending(hash_secret(handle)).await?.ok_or(
            CallbackError::BadRequest(
                "this sign-in is unknown or was already used; start again from your app",
            ),
        )?;
        if !pending.live {
            return Err(CallbackError::BadRequest(
                "this sign-in took too long; start again from your app",
            ));
        }
        let state = pending.client_state.as_deref();
        let denied = |error| {
            self.error_redirect(&pending.redirect_uri, error, None, state)
                .map_err(|_| CallbackError::BadRequest("the client's redirect URI is unusable"))
        };

        let (Some(google_code), None) = (params.code.as_deref(), params.error.as_deref()) else {
            tracing::info!(client_id = %pending.client_id, "sign-in cancelled or refused at Google");
            return denied("access_denied");
        };
        let email = match self
            .google
            .exchange(
                google_code,
                &pending.google_code_verifier,
                &self.google_redirect_uri(),
                &pending.google_nonce,
            )
            .await
        {
            Ok(email) => email,
            Err(error) => {
                tracing::warn!(client_id = %pending.client_id, %error, "Google sign-in failed");
                return denied(if error.is_unreachable() {
                    "server_error"
                } else {
                    "access_denied"
                });
            }
        };
        if !email.trim().eq_ignore_ascii_case(self.allowed_email.trim()) {
            tracing::info!(client_id = %pending.client_id, "sign-in refused: not the allowed account");
            return denied("access_denied");
        }

        let code = random_secret()?;
        self.store
            .insert_code(
                NewCode {
                    code_hash: hash_secret(&code),
                    client_id: pending.client_id.clone(),
                    redirect_uri: pending.redirect_uri.clone(),
                    code_challenge: pending.code_challenge.clone(),
                    scope: pending.scope.clone(),
                    resource: pending.resource.clone(),
                },
                CODE_TTL,
            )
            .await?;
        tracing::info!(client_id = %pending.client_id, "sign-in succeeded: code issued");
        let mut location = Url::parse(&pending.redirect_uri)
            .map_err(|_| CallbackError::BadRequest("the client's redirect URI is unusable"))?;
        {
            let mut query = location.query_pairs_mut();
            query.append_pair("code", &code);
            if let Some(state) = state {
                query.append_pair("state", state);
            }
            query.append_pair("iss", &self.issuer);
        }
        Ok(location)
    }

    /// The token endpoint: authenticates the client, then trades a code or a
    /// refresh token for a new access and refresh token pair.
    pub async fn exchange_token(
        &self,
        request: TokenRequest,
        basic: Option<ClientCredentials>,
    ) -> Result<TokenResponse, TokenError> {
        let grant_type = request
            .grant_type
            .as_deref()
            .ok_or(TokenError::InvalidRequest("grant_type is missing"))?;
        if grant_type != GRANT_CODE && grant_type != GRANT_REFRESH {
            return Err(TokenError::UnsupportedGrantType);
        }
        let client = self.authenticate_client(&request, basic.as_ref()).await?;
        if grant_type == GRANT_CODE {
            self.redeem_code(&request, &client).await
        } else {
            self.rotate_refresh_token(&request, &client).await
        }
    }

    /// Whether `token` is a live access token Spokes issued.
    pub async fn verify_access_token(&self, token: &str) -> Result<bool, StoreError> {
        self.store.access_token_is_live(hash_secret(token)).await
    }

    fn google_redirect_uri(&self) -> String {
        format!("{}/oauth/google/callback", self.issuer)
    }

    /// The client's redirect URI with an OAuth error, the client's state and `iss`.
    fn error_redirect(
        &self,
        redirect_uri: &str,
        error: &str,
        description: Option<&str>,
        state: Option<&str>,
    ) -> Result<Url, AuthorizeError> {
        let mut location = Url::parse(redirect_uri)
            .map_err(|_| AuthorizeError::BadRequest("the registered redirect_uri is unusable"))?;
        {
            let mut query = location.query_pairs_mut();
            query.append_pair("error", error);
            if let Some(description) = description {
                query.append_pair("error_description", description);
            }
            if let Some(state) = state {
                query.append_pair("state", state);
            }
            query.append_pair("iss", &self.issuer);
        }
        Ok(location)
    }

    /// Client authentication per the client's registered method.
    async fn authenticate_client(
        &self,
        request: &TokenRequest,
        basic: Option<&ClientCredentials>,
    ) -> Result<ClientRow, TokenError> {
        let used_basic = basic.is_some();
        let client_id = match (basic, request.client_id.as_deref()) {
            (Some(basic), Some(form)) if form != basic.client_id => {
                return Err(TokenError::InvalidRequest(
                    "client_id differs between the form and the Authorization header",
                ));
            }
            (Some(basic), _) => basic.client_id.as_str(),
            (None, Some(form)) => form,
            (None, None) => {
                return Err(TokenError::InvalidClient {
                    basic_challenge: false,
                });
            }
        };
        let client = self
            .store
            .find_client(client_id)
            .await?
            .ok_or(TokenError::InvalidClient {
                basic_challenge: used_basic,
            })?;
        let method = client.token_endpoint_auth_method.as_str();
        if method == AUTH_NONE {
            return Ok(client);
        }
        // A confidential client may send its secret either way: some clients
        // register one method and use the other, and both carry the same secret.
        let presented = basic
            .map(|basic| basic.client_secret.as_str())
            .or(request.client_secret.as_deref());
        let authenticated = match (presented, client.client_secret_hash.as_deref()) {
            (Some(secret), Some(stored)) => secret_matches_hash(secret, stored),
            _ => false,
        };
        if authenticated {
            Ok(client)
        } else {
            Err(TokenError::InvalidClient {
                basic_challenge: used_basic || method == AUTH_BASIC,
            })
        }
    }

    async fn redeem_code(
        &self,
        request: &TokenRequest,
        client: &ClientRow,
    ) -> Result<TokenResponse, TokenError> {
        let code = request
            .code
            .as_deref()
            .ok_or(TokenError::InvalidRequest("code is missing"))?;
        let verifier = request
            .code_verifier
            .as_deref()
            .ok_or(TokenError::InvalidRequest("code_verifier is missing"))?;
        let row =
            self.store
                .take_code(hash_secret(code))
                .await?
                .ok_or(TokenError::InvalidGrant(
                    "the code is unknown or already used",
                ))?;
        if !row.live {
            return Err(TokenError::InvalidGrant("the code has expired"));
        }
        if row.client_id != client.client_id {
            return Err(TokenError::InvalidGrant(
                "the code was issued to another client",
            ));
        }
        if request
            .redirect_uri
            .as_deref()
            .is_some_and(|uri| uri != row.redirect_uri)
        {
            return Err(TokenError::InvalidGrant("redirect_uri does not match"));
        }
        if !pkce::verifies(verifier, &row.code_challenge) {
            return Err(TokenError::InvalidGrant("code_verifier does not match"));
        }
        let (access, refresh) = (random_secret()?, random_secret()?);
        self.store
            .insert_token_pair(
                token_pair(&access, &refresh),
                client.client_id.clone(),
                row.scope.clone(),
            )
            .await?;
        tracing::info!(client_id = %client.client_id, "tokens issued for a code");
        Ok(token_response(access, refresh, row.scope))
    }

    async fn rotate_refresh_token(
        &self,
        request: &TokenRequest,
        client: &ClientRow,
    ) -> Result<TokenResponse, TokenError> {
        let presented = request
            .refresh_token
            .as_deref()
            .ok_or(TokenError::InvalidRequest("refresh_token is missing"))?;
        let (access, refresh) = (random_secret()?, random_secret()?);
        let scope = self
            .store
            .rotate_refresh_token(
                hash_secret(presented),
                client.client_id.clone(),
                token_pair(&access, &refresh),
            )
            .await?
            .ok_or(TokenError::InvalidGrant(
                "the refresh token is unknown, revoked or expired",
            ))?;
        tracing::info!(client_id = %client.client_id, "tokens refreshed");
        Ok(token_response(access, refresh, scope))
    }
}

/// The stored form of a new pair: hashes only.
fn token_pair(access: &str, refresh: &str) -> NewTokenPair {
    NewTokenPair {
        access_hash: hash_secret(access),
        refresh_hash: hash_secret(refresh),
        access_ttl: ACCESS_TOKEN_TTL,
        refresh_ttl: REFRESH_TOKEN_TTL,
    }
}

fn token_response(access: String, refresh: String, scope: Option<String>) -> TokenResponse {
    TokenResponse {
        access_token: access,
        token_type: "Bearer",
        expires_in: ACCESS_TOKEN_TTL.as_secs(),
        refresh_token: refresh,
        scope,
    }
}

/// The redirect URI to use: the one given, if registered exactly, or the
/// client's only one when none is given.
fn registered_redirect_uri(
    client: &ClientRow,
    requested: Option<&str>,
) -> Result<String, AuthorizeError> {
    let registered = &client.redirect_uris;
    match requested {
        Some(uri) if registered.iter().any(|known| known == uri) => Ok(uri.to_owned()),
        Some(_) => Err(AuthorizeError::BadRequest(
            "redirect_uri is not registered for this client",
        )),
        None => match registered.as_slice() {
            [only] => Ok(only.clone()),
            _ => Err(AuthorizeError::BadRequest("redirect_uri is missing")),
        },
    }
}

fn checked_redirect_uris(uris: Option<Vec<String>>) -> Result<Vec<String>, RegistrationError> {
    let uris = uris.unwrap_or_default();
    if uris.is_empty() {
        return Err(RegistrationError::InvalidRedirectUri(
            "redirect_uris is required",
        ));
    }
    if uris.len() > MAX_REDIRECT_URIS {
        return Err(RegistrationError::InvalidRedirectUri(
            "too many redirect_uris",
        ));
    }
    if let Some(bad) = uris.iter().find(|uri| !is_allowed_redirect_uri(uri)) {
        tracing::info!(redirect_uri = %bad, "registration refused a redirect URI");
        return Err(RegistrationError::InvalidRedirectUri(
            "redirect URIs must be https, or http on localhost, 127.0.0.1 or [::1], without a fragment",
        ));
    }
    Ok(uris)
}

/// `https`, or `http` on a loopback host; never a fragment.
fn is_allowed_redirect_uri(uri: &str) -> bool {
    if uri.chars().count() > MAX_FIELD_CHARS {
        return false;
    }
    let Ok(url) = Url::parse(uri) else {
        return false;
    };
    if url.fragment().is_some() {
        return false;
    }
    match url.scheme() {
        "https" => url.host_str().is_some_and(|host| !host.is_empty()),
        "http" => matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")),
        _ => false,
    }
}

/// A registration list field: absent means `default`; present must be a
/// subset of `allowed`.
fn checked_list(
    values: Option<Vec<String>>,
    allowed: &[&str],
    default: &[&str],
    problem: &'static str,
) -> Result<Vec<String>, RegistrationError> {
    match values {
        None => Ok(default.iter().map(|&value| value.to_owned()).collect()),
        Some(values) if values.iter().all(|value| allowed.contains(&value.as_str())) => Ok(values),
        Some(_) => Err(RegistrationError::InvalidClientMetadata(problem)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redirect_uri_rules() {
        for good in [
            "https://claude.ai/api/mcp/auth_callback",
            "http://localhost:3000/cb",
            "http://127.0.0.1/cb",
            "http://[::1]:8080/cb",
        ] {
            assert!(is_allowed_redirect_uri(good), "{good}");
        }
        for bad in [
            "http://example.com/cb",
            "https://claude.ai/cb#frag",
            "ftp://example.com/cb",
            "not a url",
            "javascript:alert(1)",
        ] {
            assert!(!is_allowed_redirect_uri(bad), "{bad}");
        }
    }

    #[test]
    fn token_form_rejects_repeats_and_drops_empties() {
        let request = TokenRequest::from_form(b"grant_type=refresh_token&client_id=&code=x")
            .ok()
            .unwrap();
        assert_eq!(request.grant_type.as_deref(), Some("refresh_token"));
        assert!(request.client_id.is_none());
        assert_eq!(request.code.as_deref(), Some("x"));
        assert!(matches!(
            TokenRequest::from_form(b"code=a&code=b"),
            Err(TokenError::InvalidRequest(_))
        ));
    }

    #[test]
    fn list_fields_default_and_subset() {
        let default = checked_list(None, &["a", "b"], &["a"], "bad").ok().unwrap();
        assert_eq!(default, ["a"]);
        assert!(checked_list(Some(vec!["b".into()]), &["a", "b"], &["a"], "bad").is_ok());
        assert!(checked_list(Some(vec!["c".into()]), &["a", "b"], &["a"], "bad").is_err());
    }
}
