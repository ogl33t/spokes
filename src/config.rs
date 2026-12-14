//! Runtime configuration, read from environment variables only.

use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::Context;

#[derive(Debug, Clone)]
pub struct Config {
    /// `SPOKES_BIND`, default `127.0.0.1:8787`.
    pub bind: SocketAddr,
    /// `SPOKES_DB_PATH`, default `data/spokes.db` (relative to the working directory).
    pub db_path: PathBuf,
    /// `SPOKES_ALLOWED_HOSTS`: comma-separated `Host` values to accept. Unset or `*`
    /// accepts any host, which LAN access by IP or name needs.
    pub allowed_hosts: Option<Vec<String>>,
    /// `SPOKES_ALLOWED_ORIGINS`: comma-separated browser origins to accept. By default
    /// any request carrying an `Origin` header is refused, which blocks browser-driven
    /// attacks (CSRF, DNS rebinding); MCP clients such as Claude Code send no Origin.
    pub allowed_origins: Vec<String>,
    /// `SPOKES_TZ`: IANA time zone name (e.g. `America/Chicago`), default `UTC`. Decides
    /// what "today" means for due dates and deferrals.
    pub tz: chrono_tz::Tz,
    /// Nightly backups of the database file; `None` when `SPOKES_BACKUP_DIR` is unset.
    pub backup: Option<BackupConfig>,
    /// `SPOKES_HINTS`: `0` (or `false`, `off`, `no`) leaves the "Next: " hint lines out of
    /// every tool reply (text the user wrote is never touched), for benchmarks and scripts that parse replies. Default on.
    pub hints: bool,
    /// The public listener (`SPOKES_PUBLIC_BIND` and `SPOKES_MCP_TOKEN`), where `/mcp`
    /// needs a bearer token; `None` serves the LAN listener only.
    pub public: Option<PublicConfig>,
    /// Why the public listener is off although some of its settings are given. Such a
    /// fault never stops startup: the LAN listener must keep serving.
    pub public_fault: Option<String>,
}

/// The second, internet-facing listener: the same app, with `/mcp` behind a token.
#[derive(Debug, Clone)]
pub struct PublicConfig {
    /// `SPOKES_PUBLIC_BIND`: listen address, e.g. `0.0.0.0:8788`.
    pub bind: SocketAddr,
    /// `SPOKES_MCP_TOKEN`: the static bearer token `/mcp` accepts there.
    pub token: crate::auth::McpToken,
    /// Google sign-in for connectors (the four OAuth settings, all or none); `None` leaves
    /// the static token as the only way in.
    pub oauth: Option<OAuthSettings>,
}

/// The names of the four OAuth settings, in the order they are documented.
pub const OAUTH_SETTINGS: [&str; 4] = [
    "SPOKES_PUBLIC_URL",
    "SPOKES_GOOGLE_CLIENT_ID",
    "SPOKES_GOOGLE_CLIENT_SECRET",
    "SPOKES_OAUTH_ALLOWED_EMAIL",
];

/// Spokes as its own OAuth server on the public listener, signing the owner in with Google.
#[derive(Clone)]
pub struct OAuthSettings {
    /// `SPOKES_PUBLIC_URL`: the origin clients reach the public listener at, e.g.
    /// `https://spokes.example.com`; the OAuth issuer. Kept without a trailing slash.
    pub public_url: String,
    /// `SPOKES_GOOGLE_CLIENT_ID`: the Google OAuth client the owner signs in through.
    pub google_client_id: String,
    /// `SPOKES_GOOGLE_CLIENT_SECRET`: that client's secret.
    pub google_client_secret: String,
    /// `SPOKES_OAUTH_ALLOWED_EMAIL`: the one Google account that may sign in.
    pub allowed_email: String,
    /// Where Google is: its production endpoints, unless a test points them at a fake.
    pub google: crate::oauth::GoogleEndpoints,
}

impl OAuthSettings {
    /// Reads the four settings in the order of [`OAUTH_SETTINGS`]: `None` when none is
    /// set, an error naming the missing ones when only some are.
    pub fn from_values(values: [Option<String>; 4]) -> anyhow::Result<Option<Self>> {
        if values.iter().all(Option::is_none) {
            return Ok(None);
        }
        let given: Vec<(&str, bool)> = OAUTH_SETTINGS
            .into_iter()
            .zip(values.iter().map(Option::is_some))
            .collect();
        let [
            Some(public_url),
            Some(client_id),
            Some(client_secret),
            Some(email),
        ] = values
        else {
            anyhow::bail!("{}: set all four or none", incomplete(&given));
        };
        Ok(Some(Self {
            public_url: public_origin(&public_url)?,
            google_client_id: client_id.trim().to_string(),
            google_client_secret: client_secret.trim().to_string(),
            allowed_email: email.trim().to_string(),
            google: crate::oauth::GoogleEndpoints::google(),
        }))
    }
}

/// "A, B are set but C is missing", naming settings only, never their values.
fn incomplete(given: &[(&str, bool)]) -> String {
    let named = |set: bool| {
        let names: Vec<&str> = given
            .iter()
            .filter(|(_, is_set)| *is_set == set)
            .map(|(name, _)| *name)
            .collect();
        let verb = if names.len() == 1 { "is" } else { "are" };
        format!("{} {verb}", names.join(", "))
    };
    format!("{} set but {} missing", named(true), named(false))
}

impl PublicConfig {
    /// The public listener these settings ask for: `None` when none of them is given, an
    /// error when they are incomplete (every missing one named) or one is malformed.
    pub fn from_values(
        bind: Option<String>,
        token: Option<String>,
        oauth: [Option<String>; 4],
    ) -> anyhow::Result<Option<Self>> {
        let sign_in = oauth.iter().any(Option::is_some);
        if bind.is_none() && token.is_none() && !sign_in {
            return Ok(None);
        }
        let mut given: Vec<(&str, bool)> = Vec::new();
        if sign_in {
            given.extend(
                OAUTH_SETTINGS
                    .into_iter()
                    .zip(oauth.iter().map(Option::is_some)),
            );
        }
        given.push(("SPOKES_PUBLIC_BIND", bind.is_some()));
        given.push(("SPOKES_MCP_TOKEN", token.is_some()));
        let (Some(bind), Some(token), true) = (bind, token, given.iter().all(|(_, set)| *set))
        else {
            anyhow::bail!("{}", incomplete(&given));
        };
        Ok(Some(Self {
            bind: bind.trim().parse().with_context(|| {
                format!("SPOKES_PUBLIC_BIND '{bind}' is not an ip:port address")
            })?,
            token: crate::auth::McpToken::new(token)?,
            oauth: OAuthSettings::from_values(oauth)?,
        }))
    }
}

/// The Debug form never shows the secret, and the email only as `<set>`.
impl std::fmt::Debug for OAuthSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthSettings")
            .field("public_url", &self.public_url)
            .field("google_client_id", &self.google_client_id)
            .field("google_client_secret", &"<redacted>")
            .field("allowed_email", &"<set>")
            .field("google", &self.google)
            .finish()
    }
}

/// `SPOKES_PUBLIC_URL` as an origin without a trailing slash: `http` or `https`, a host,
/// and nothing after it (the well-known metadata paths hang off the root).
fn public_origin(value: &str) -> anyhow::Result<String> {
    let value = value.trim();
    let invalid = || {
        anyhow::anyhow!(
            "SPOKES_PUBLIC_URL '{value}' must be an http(s) origin with no path, e.g. https://spokes.example.com"
        )
    };
    let url = url::Url::parse(value).map_err(|_| invalid())?;
    let is_origin = matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some_and(|host| !host.is_empty())
        && url.path() == "/"
        && url.query().is_none()
        && url.fragment().is_none()
        && url.username().is_empty()
        && url.password().is_none();
    if !is_origin {
        return Err(invalid());
    }
    Ok(url.as_str().trim_end_matches('/').to_string())
}

/// The in-process backup timer (the one scheduled job in spokes).
#[derive(Debug, Clone)]
pub struct BackupConfig {
    /// `SPOKES_BACKUP_DIR`: where backup files go (created if missing).
    pub dir: PathBuf,
    /// `SPOKES_BACKUP_KEEP`: how many backup files to keep, default 14 (at least 1).
    pub keep: usize,
    /// `SPOKES_BACKUP_INTERVAL_SECS`: seconds between backups, default one day.
    /// Test-only: shorten it to see a backup happen without waiting a day.
    pub interval: std::time::Duration,
}

pub const DEFAULT_BACKUP_KEEP: usize = 14;
pub const DEFAULT_BACKUP_INTERVAL_SECS: u64 = 24 * 60 * 60;

pub const DEFAULT_BIND: &str = "127.0.0.1:8787";

impl Config {
    pub fn from_env() -> anyhow::Result<Self> {
        let get = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
        let bind = get("SPOKES_BIND").unwrap_or_else(|| DEFAULT_BIND.to_string());
        let bind = bind
            .trim()
            .parse()
            .with_context(|| format!("SPOKES_BIND '{bind}' is not an ip:port address"))?;
        let db_path =
            get("SPOKES_DB_PATH").map_or_else(|| PathBuf::from("data/spokes.db"), PathBuf::from);
        let list = |v: String| -> Vec<String> {
            v.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        };
        let allowed_hosts = get("SPOKES_ALLOWED_HOSTS")
            .filter(|v| v.trim() != "*")
            .map(list);
        let allowed_origins = get("SPOKES_ALLOWED_ORIGINS").map(list).unwrap_or_default();
        let tz = get("SPOKES_TZ").unwrap_or_else(|| "UTC".to_string());
        let tz = tz.trim().parse().map_err(|_| {
            anyhow::anyhow!(
                "SPOKES_TZ '{tz}' is not an IANA time zone name, e.g. America/Chicago or UTC"
            )
        })?;
        let backup = match get("SPOKES_BACKUP_DIR") {
            None => None,
            Some(dir) => {
                let keep = match get("SPOKES_BACKUP_KEEP") {
                    None => DEFAULT_BACKUP_KEEP,
                    Some(k) => match k.trim().parse::<usize>() {
                        Ok(n) if n >= 1 => n,
                        _ => anyhow::bail!(
                            "SPOKES_BACKUP_KEEP '{k}' must be a whole number, 1 or more"
                        ),
                    },
                };
                let secs = match get("SPOKES_BACKUP_INTERVAL_SECS") {
                    None => DEFAULT_BACKUP_INTERVAL_SECS,
                    Some(v) => match v.trim().parse::<u64>() {
                        Ok(n) if n >= 1 => n,
                        _ => anyhow::bail!(
                            "SPOKES_BACKUP_INTERVAL_SECS '{v}' must be a whole number of seconds, 1 or more"
                        ),
                    },
                };
                Some(BackupConfig {
                    dir: PathBuf::from(dir.trim()),
                    keep,
                    interval: std::time::Duration::from_secs(secs),
                })
            }
        };
        let hints = match get("SPOKES_HINTS") {
            None => true,
            Some(v) => match v.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "on" | "yes" => true,
                "0" | "false" | "off" | "no" => false,
                _ => anyhow::bail!("SPOKES_HINTS '{v}' must be 1 or 0 (on or off)"),
            },
        };
        let (public, public_fault) = match PublicConfig::from_values(
            get("SPOKES_PUBLIC_BIND"),
            get("SPOKES_MCP_TOKEN"),
            OAUTH_SETTINGS.map(get),
        ) {
            Ok(public) => (public, None),
            Err(fault) => (None, Some(format!("{fault:#}"))),
        };
        Ok(Config {
            bind,
            db_path,
            allowed_hosts,
            allowed_origins,
            tz,
            backup,
            hints,
            public,
            public_fault,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values(set: [bool; 4]) -> [Option<String>; 4] {
        let all = [
            "https://spokes.example.com/",
            "client-id.apps.googleusercontent.com",
            "hunter2-google-secret",
            " Owner@Example.com ",
        ];
        std::array::from_fn(|i| set[i].then(|| all[i].to_string()))
    }

    #[test]
    fn oauth_is_off_when_none_of_the_four_is_set() {
        assert!(
            OAuthSettings::from_values(values([false; 4]))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn oauth_is_on_when_all_four_are_set() {
        let settings = OAuthSettings::from_values(values([true; 4]))
            .unwrap()
            .unwrap();
        assert_eq!(settings.public_url, "https://spokes.example.com");
        assert_eq!(settings.allowed_email, "Owner@Example.com");
        assert_eq!(
            settings.google.authorization_endpoint.as_str(),
            "https://accounts.google.com/o/oauth2/v2/auth"
        );
    }

    #[test]
    fn a_partial_oauth_setting_names_what_is_missing() {
        let err = OAuthSettings::from_values(values([true, false, false, false]))
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "SPOKES_PUBLIC_URL is set but SPOKES_GOOGLE_CLIENT_ID, SPOKES_GOOGLE_CLIENT_SECRET, SPOKES_OAUTH_ALLOWED_EMAIL are missing: set all four or none"
        );
        let err = OAuthSettings::from_values(values([true, true, true, false]))
            .unwrap_err()
            .to_string();
        assert!(
            err.ends_with("but SPOKES_OAUTH_ALLOWED_EMAIL is missing: set all four or none"),
            "{err}"
        );
        assert!(!err.contains("hunter2"), "{err}");
        // Each single missing one is named.
        for (i, name) in OAUTH_SETTINGS.iter().enumerate() {
            let mut set = [true; 4];
            set[i] = false;
            let err = OAuthSettings::from_values(values(set))
                .unwrap_err()
                .to_string();
            assert!(err.contains(&format!("but {name} is missing")), "{err}");
        }
    }

    #[test]
    fn the_public_url_must_be_an_origin() {
        for good in [
            ("https://spokes.example.com", "https://spokes.example.com"),
            ("https://spokes.example.com/", "https://spokes.example.com"),
            ("http://127.0.0.1:8790", "http://127.0.0.1:8790"),
        ] {
            assert_eq!(public_origin(good.0).unwrap(), good.1);
        }
        for bad in [
            "spokes.example.com",
            "ftp://spokes.example.com",
            "https://spokes.example.com/mcp",
            "https://spokes.example.com/?x=1",
            "https://user@spokes.example.com",
            "https://",
        ] {
            let err = public_origin(bad).unwrap_err().to_string();
            assert!(err.contains("SPOKES_PUBLIC_URL"), "{bad}: {err}");
        }
    }

    #[test]
    fn debug_never_shows_the_secret_or_the_email() {
        let settings = OAuthSettings::from_values(values([true; 4]))
            .unwrap()
            .unwrap();
        let shown = format!("{settings:?}");
        assert!(!shown.contains("hunter2"), "{shown}");
        assert!(!shown.to_lowercase().contains("owner@"), "{shown}");
    }
}
