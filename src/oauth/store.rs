//! SQLite storage for clients, pending sign-ins, codes and tokens, in its own file beside
//! the to-do database (never in it: the to-do schema and its `user_version` stay untouched).
//! Every secret arrives here already hashed; expiry is judged by SQLite's clock.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context;
use rusqlite::{Connection, OptionalExtension, params};

/// The name of the auth file, in the directory of the to-do database.
pub const AUTH_DB_FILE: &str = "auth.db";

/// The schema this build writes (`PRAGMA user_version` of the auth file).
const SCHEMA_VERSION: i64 = 1;

/// Client secrets, codes and tokens are stored only as lowercase hex sha256. The Google
/// nonce and code verifier of a pending sign-in are kept as they are: they live ten
/// minutes and must be replayed to Google. Times are unix seconds.
const SCHEMA: &str = "
CREATE TABLE oauth_clients (
    client_id TEXT PRIMARY KEY,
    client_secret_hash TEXT,
    token_endpoint_auth_method TEXT NOT NULL
        CHECK (token_endpoint_auth_method IN ('none', 'client_secret_post', 'client_secret_basic')),
    client_name TEXT,
    redirect_uris TEXT NOT NULL,
    created_at INTEGER NOT NULL DEFAULT (unixepoch())
) STRICT;

-- A sign-in sent to Google and not yet back. id_hash is the sha256 of the random handle
-- sent to Google as `state`.
CREATE TABLE oauth_pending_authorizations (
    id_hash TEXT PRIMARY KEY,
    client_id TEXT NOT NULL REFERENCES oauth_clients (client_id) ON DELETE CASCADE,
    redirect_uri TEXT NOT NULL,
    code_challenge TEXT NOT NULL,
    client_state TEXT,
    scope TEXT,
    resource TEXT,
    google_nonce TEXT NOT NULL,
    google_code_verifier TEXT NOT NULL,
    expires_at INTEGER NOT NULL
) STRICT;

CREATE TABLE oauth_authorization_codes (
    code_hash TEXT PRIMARY KEY,
    client_id TEXT NOT NULL REFERENCES oauth_clients (client_id) ON DELETE CASCADE,
    redirect_uri TEXT NOT NULL,
    code_challenge TEXT NOT NULL,
    scope TEXT,
    resource TEXT,
    expires_at INTEGER NOT NULL
) STRICT;

CREATE TABLE oauth_tokens (
    token_hash TEXT PRIMARY KEY,
    kind TEXT NOT NULL CHECK (kind IN ('access', 'refresh')),
    client_id TEXT NOT NULL REFERENCES oauth_clients (client_id) ON DELETE CASCADE,
    scope TEXT,
    expires_at INTEGER NOT NULL,
    revoked_at INTEGER,
    created_at INTEGER NOT NULL DEFAULT (unixepoch())
) STRICT;

CREATE INDEX oauth_tokens_expires_at ON oauth_tokens (expires_at);
";

/// The auth file could not be read or written.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("auth database error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("the auth database task did not finish")]
    Task,
}

/// A registered client.
#[derive(Debug)]
pub struct ClientRow {
    pub client_id: String,
    pub client_secret_hash: Option<String>,
    pub token_endpoint_auth_method: String,
    pub redirect_uris: Vec<String>,
}

/// A client to register.
pub struct NewClient {
    pub client_id: String,
    pub client_secret_hash: Option<String>,
    pub token_endpoint_auth_method: String,
    pub client_name: Option<String>,
    pub redirect_uris: Vec<String>,
}

/// A sign-in that has gone to Google and not come back yet.
#[derive(Debug)]
pub struct PendingRow {
    pub client_id: String,
    pub redirect_uri: String,
    pub code_challenge: String,
    pub client_state: Option<String>,
    pub scope: Option<String>,
    pub resource: Option<String>,
    pub google_nonce: String,
    pub google_code_verifier: String,
    /// False when the row had expired before it was taken.
    pub live: bool,
}

/// A pending sign-in to store.
pub struct NewPending {
    pub id_hash: String,
    pub client_id: String,
    pub redirect_uri: String,
    pub code_challenge: String,
    pub client_state: Option<String>,
    pub scope: Option<String>,
    pub resource: Option<String>,
    pub google_nonce: String,
    pub google_code_verifier: String,
}

/// An authorization code taken from the store.
#[derive(Debug)]
pub struct CodeRow {
    pub client_id: String,
    pub redirect_uri: String,
    pub code_challenge: String,
    pub scope: Option<String>,
    /// False when the code had expired before it was taken.
    pub live: bool,
}

/// An authorization code to store.
pub struct NewCode {
    pub code_hash: String,
    pub client_id: String,
    pub redirect_uri: String,
    pub code_challenge: String,
    pub scope: Option<String>,
    pub resource: Option<String>,
}

/// The hashes and lifetimes of a new access and refresh token pair.
pub struct NewTokenPair {
    pub access_hash: String,
    pub refresh_hash: String,
    pub access_ttl: Duration,
    pub refresh_ttl: Duration,
}

/// The OAuth tables. Cheap to clone; clones share one connection.
#[derive(Clone)]
pub struct OAuthStore {
    conn: Arc<Mutex<Connection>>,
}

impl OAuthStore {
    /// Opens (creating if needed) the auth file and its schema.
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        if let Some(dir) = path.parent()
            && !dir.as_os_str().is_empty()
        {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("creating auth database directory {}", dir.display()))?;
        }
        let mut conn = Connection::open(path)
            .with_context(|| format!("opening auth database {}", path.display()))?;
        owner_only(path)?;
        let _mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))?;
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA synchronous = NORMAL;
             PRAGMA busy_timeout = 5000;",
        )?;
        create_schema(&mut conn)
            .with_context(|| format!("preparing auth database {}", path.display()))?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// Runs `op` on the blocking pool so SQLite never stalls the runtime.
    async fn run<T, F>(&self, op: F) -> Result<T, StoreError>
    where
        F: FnOnce(&mut Connection) -> rusqlite::Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let conn = Arc::clone(&self.conn);
        tokio::task::spawn_blocking(move || {
            // A panic mid-call rolls its transaction back, so a poisoned lock is safe to reuse.
            let mut conn = conn.lock().unwrap_or_else(|p| p.into_inner());
            op(&mut conn)
        })
        .await
        .map_err(|_| StoreError::Task)?
        .map_err(StoreError::from)
    }

    /// How many clients are registered.
    pub async fn client_count(&self) -> Result<i64, StoreError> {
        self.run(|conn| conn.query_row("SELECT count(*) FROM oauth_clients", [], |r| r.get(0)))
            .await
    }

    pub async fn insert_client(&self, client: NewClient) -> Result<(), StoreError> {
        self.run(move |conn| {
            let redirect_uris = serde_json::to_string(&client.redirect_uris)
                .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
            conn.execute(
                "INSERT INTO oauth_clients
                     (client_id, client_secret_hash, token_endpoint_auth_method, client_name, redirect_uris)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    client.client_id,
                    client.client_secret_hash,
                    client.token_endpoint_auth_method,
                    client.client_name,
                    redirect_uris,
                ],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn find_client(&self, client_id: &str) -> Result<Option<ClientRow>, StoreError> {
        let client_id = client_id.to_owned();
        self.run(move |conn| {
            conn.query_row(
                "SELECT client_id, client_secret_hash, token_endpoint_auth_method, redirect_uris
                 FROM oauth_clients WHERE client_id = ?1",
                [client_id],
                |r| {
                    let redirect_uris: String = r.get(3)?;
                    let redirect_uris = serde_json::from_str(&redirect_uris).map_err(|e| {
                        rusqlite::Error::FromSqlConversionFailure(
                            3,
                            rusqlite::types::Type::Text,
                            Box::new(e),
                        )
                    })?;
                    Ok(ClientRow {
                        client_id: r.get(0)?,
                        client_secret_hash: r.get(1)?,
                        token_endpoint_auth_method: r.get(2)?,
                        redirect_uris,
                    })
                },
            )
            .optional()
        })
        .await
    }

    /// Drops expired pending sign-ins, codes and tokens.
    pub async fn purge_expired(&self) -> Result<(), StoreError> {
        self.run(|conn| {
            conn.execute_batch(
                "DELETE FROM oauth_pending_authorizations WHERE expires_at < unixepoch();
                 DELETE FROM oauth_authorization_codes WHERE expires_at < unixepoch();
                 DELETE FROM oauth_tokens WHERE expires_at < unixepoch();",
            )
        })
        .await
    }

    pub async fn insert_pending(
        &self,
        pending: NewPending,
        ttl: Duration,
    ) -> Result<(), StoreError> {
        self.run(move |conn| {
            conn.execute(
                "INSERT INTO oauth_pending_authorizations
                     (id_hash, client_id, redirect_uri, code_challenge, client_state, scope, resource,
                      google_nonce, google_code_verifier, expires_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, unixepoch() + ?10)",
                params![
                    pending.id_hash,
                    pending.client_id,
                    pending.redirect_uri,
                    pending.code_challenge,
                    pending.client_state,
                    pending.scope,
                    pending.resource,
                    pending.google_nonce,
                    pending.google_code_verifier,
                    seconds(ttl),
                ],
            )?;
            Ok(())
        })
        .await
    }

    /// Removes and returns a pending sign-in; each one is usable once.
    pub async fn take_pending(&self, id_hash: String) -> Result<Option<PendingRow>, StoreError> {
        self.run(move |conn| {
            conn.query_row(
                "DELETE FROM oauth_pending_authorizations WHERE id_hash = ?1
                 RETURNING client_id, redirect_uri, code_challenge, client_state, scope, resource,
                           google_nonce, google_code_verifier, expires_at > unixepoch()",
                [id_hash],
                |r| {
                    Ok(PendingRow {
                        client_id: r.get(0)?,
                        redirect_uri: r.get(1)?,
                        code_challenge: r.get(2)?,
                        client_state: r.get(3)?,
                        scope: r.get(4)?,
                        resource: r.get(5)?,
                        google_nonce: r.get(6)?,
                        google_code_verifier: r.get(7)?,
                        live: r.get(8)?,
                    })
                },
            )
            .optional()
        })
        .await
    }

    pub async fn insert_code(&self, code: NewCode, ttl: Duration) -> Result<(), StoreError> {
        self.run(move |conn| {
            conn.execute(
                "INSERT INTO oauth_authorization_codes
                     (code_hash, client_id, redirect_uri, code_challenge, scope, resource, expires_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, unixepoch() + ?7)",
                params![
                    code.code_hash,
                    code.client_id,
                    code.redirect_uri,
                    code.code_challenge,
                    code.scope,
                    code.resource,
                    seconds(ttl),
                ],
            )?;
            Ok(())
        })
        .await
    }

    /// Removes and returns a code; each one is usable once.
    pub async fn take_code(&self, code_hash: String) -> Result<Option<CodeRow>, StoreError> {
        self.run(move |conn| {
            conn.query_row(
                "DELETE FROM oauth_authorization_codes WHERE code_hash = ?1
                 RETURNING client_id, redirect_uri, code_challenge, scope, expires_at > unixepoch()",
                [code_hash],
                |r| {
                    Ok(CodeRow {
                        client_id: r.get(0)?,
                        redirect_uri: r.get(1)?,
                        code_challenge: r.get(2)?,
                        scope: r.get(3)?,
                        live: r.get(4)?,
                    })
                },
            )
            .optional()
        })
        .await
    }

    /// Stores a new token pair for `client_id`.
    pub async fn insert_token_pair(
        &self,
        pair: NewTokenPair,
        client_id: String,
        scope: Option<String>,
    ) -> Result<(), StoreError> {
        self.run(move |conn| {
            let tx = conn.transaction()?;
            insert_token_pair(&tx, &pair, &client_id, scope.as_deref())?;
            tx.commit()
        })
        .await
    }

    /// Revokes a live refresh token of `client_id` and stores `replacement` with the same
    /// scope, in one transaction. Returns the scope, or `None` when the refresh token is
    /// unknown, another client's, revoked or expired; then nothing changes.
    pub async fn rotate_refresh_token(
        &self,
        refresh_hash: String,
        client_id: String,
        replacement: NewTokenPair,
    ) -> Result<Option<Option<String>>, StoreError> {
        self.run(move |conn| {
            let tx = conn.transaction()?;
            let scope: Option<Option<String>> = tx
                .query_row(
                    "UPDATE oauth_tokens SET revoked_at = unixepoch()
                     WHERE token_hash = ?1 AND kind = 'refresh' AND client_id = ?2
                       AND revoked_at IS NULL AND expires_at > unixepoch()
                     RETURNING scope",
                    params![refresh_hash, client_id],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(scope) = scope else {
                return Ok(None);
            };
            insert_token_pair(&tx, &replacement, &client_id, scope.as_deref())?;
            tx.commit()?;
            Ok(Some(scope))
        })
        .await
    }

    /// Whether `token_hash` is a live access token.
    pub async fn access_token_is_live(&self, token_hash: String) -> Result<bool, StoreError> {
        self.run(move |conn| {
            conn.query_row(
                "SELECT EXISTS (
                     SELECT 1 FROM oauth_tokens
                     WHERE token_hash = ?1 AND kind = 'access'
                       AND revoked_at IS NULL AND expires_at > unixepoch())",
                [token_hash],
                |r| r.get(0),
            )
        })
        .await
    }
}

fn insert_token_pair(
    tx: &rusqlite::Transaction<'_>,
    pair: &NewTokenPair,
    client_id: &str,
    scope: Option<&str>,
) -> rusqlite::Result<()> {
    for (hash, kind, ttl) in [
        (&pair.access_hash, "access", pair.access_ttl),
        (&pair.refresh_hash, "refresh", pair.refresh_ttl),
    ] {
        tx.execute(
            "INSERT INTO oauth_tokens (token_hash, kind, client_id, scope, expires_at)
             VALUES (?1, ?2, ?3, ?4, unixepoch() + ?5)",
            params![hash, kind, client_id, scope, seconds(ttl)],
        )?;
    }
    Ok(())
}

fn seconds(ttl: Duration) -> i64 {
    i64::try_from(ttl.as_secs()).unwrap_or(i64::MAX)
}

/// Creates the tables on a new file; refuses a file written by a newer build.
fn create_schema(conn: &mut Connection) -> anyhow::Result<()> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    match version {
        SCHEMA_VERSION => Ok(()),
        0 => {
            let tx = conn.transaction()?;
            tx.execute_batch(SCHEMA)?;
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            tx.commit()?;
            Ok(())
        }
        other => anyhow::bail!(
            "its schema version is {other} and this build knows {SCHEMA_VERSION}; \
             stop spokes and delete the file to start over (every connector signs in again)"
        ),
    }
}

/// The file holds token hashes and, for ten minutes, a sign-in's Google nonce and verifier:
/// readable by the owner only. SQLite gives the -wal and -shm files the same mode.
#[cfg(unix)]
fn owner_only(path: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("setting permissions on {}", path.display()))
}

#[cfg(not(unix))]
fn owner_only(_path: &Path) -> anyhow::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("spokes-auth-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join(AUTH_DB_FILE)
    }

    #[test]
    fn open_creates_the_schema_once_and_reopens_it() {
        let path = temp_file("open");
        drop(OAuthStore::open(&path).unwrap());
        let store = OAuthStore::open(&path).unwrap();
        let conn = store.conn.lock().unwrap();
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        let tables: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name LIKE 'oauth_%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tables, 4);
        drop(conn);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_readable_by_its_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let path = temp_file("mode");
        let _store = OAuthStore::open(&path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_file_from_a_newer_build_is_refused() {
        let path = temp_file("newer");
        drop(OAuthStore::open(&path).unwrap());
        Connection::open(&path)
            .unwrap()
            .pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .unwrap();
        let err = format!("{:#}", OAuthStore::open(&path).err().unwrap());
        assert!(err.contains("schema version is 2"), "{err}");
        assert!(err.contains("delete the file"), "{err}");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
