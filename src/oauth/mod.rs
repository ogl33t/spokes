//! OAuth 2.1 authorization server for `/mcp` on the public listener: Spokes issues its own
//! access and refresh tokens to connectors such as claude.ai and ChatGPT, and signs the
//! owner in with Google. Only the allowed email gets a code. The design is recipe-vault's
//! `src/auth`, on SQLite: the state lives in its own file beside the to-do database.

mod client_auth;
pub mod google;
mod google_keys;
pub mod pkce;
pub mod routes;
pub mod secrets;
mod server;
pub mod store;

use std::path::Path;

pub use client_auth::{ClientCredentials, MalformedBasic};
pub use google::{GoogleEndpoints, GoogleError, GoogleSignIn};
pub use secrets::{SecretError, hash_secret, random_secret};
pub use server::{
    ACCESS_TOKEN_TTL, AuthorizationServer, AuthorizeError, AuthorizeParams, CODE_TTL,
    CallbackError, CallbackParams, MAX_CLIENTS, PENDING_TTL, REFRESH_TOKEN_TTL, RegistrationError,
    RegistrationRequest, RegistrationResponse, TokenError, TokenRequest, TokenResponse,
};
pub use store::{AUTH_DB_FILE, OAuthStore, StoreError};

use crate::config::OAuthSettings;

/// Opens the auth file at `auth_db` and builds the authorization server from the settings.
pub fn open(settings: &OAuthSettings, auth_db: &Path) -> anyhow::Result<AuthorizationServer> {
    let store = OAuthStore::open(auth_db)?;
    let google = GoogleSignIn::with_endpoints(
        settings.google_client_id.clone(),
        settings.google_client_secret.clone(),
        settings.google.clone(),
    )?;
    Ok(AuthorizationServer::new(
        store,
        google,
        settings.public_url.clone(),
        settings.allowed_email.clone(),
    ))
}
