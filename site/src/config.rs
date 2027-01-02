//! Application configuration, read once at startup from environment variables.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use secrecy::SecretString;
use url::Url;

use crate::jobs::limiter::Limits;

/// Everything the app needs to know about its environment.
///
/// `Debug` is written by hand (below) so that printing a `Config` can never leak a secret.
pub struct Config {
    pub database_url: String,
    pub bind_addr: SocketAddr,
    /// The public URL of this site, e.g. `https://my-machine.my-tailnet.ts.net`.
    pub base_url: Url,
    pub tumblr_client_id: String,
    pub tumblr_client_secret: SecretString,
    /// 32-byte AES-256-GCM key used to encrypt Tumblr tokens at rest.
    pub token_key: [u8; 32],
    pub session_secret: SecretString,
    /// Lowercased Tumblr usernames allowed to log in.
    pub allowed_tumblr_names: HashSet<String>,
    /// Where we send users to approve access. Overridable for tests.
    pub tumblr_authorize_url: Url,
    /// Base URL of Tumblr's API (token endpoint, user info, posts). Overridable for tests.
    pub tumblr_api_base: Url,
    /// Send a PKCE challenge with the login request (turned off if Tumblr rejects it).
    pub use_pkce: bool,
    /// How many Tumblr calls the site may make (see `jobs::limiter`).
    pub call_limits: Limits,
    /// Finished jobs and stale reconnect-needed logins are deleted after this many days.
    pub retention_days: u32,
    /// Take the client's address from the last `X-Forwarded-For` entry (set by a proxy we
    /// trust, such as `tailscale serve` or a load balancer) instead of the socket's peer.
    pub trust_forwarded_for: bool,
    /// Whether jobs may really change posts. Off by default: until the Tumblr checks in
    /// `docs/tumblr-api-notes.md` have been done, only dry runs are allowed.
    pub allow_edits: bool,
}

/// Why loading the configuration failed. `thiserror` writes the `Display` impl from the
/// `#[error(...)]` messages.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("missing environment variable {0}")]
    Missing(&'static str),
    #[error("invalid value for {name}: {reason}")]
    Invalid { name: &'static str, reason: String },
}

impl Config {
    /// Read the configuration from the real process environment.
    pub fn from_env() -> Result<Config, ConfigError> {
        let vars: HashMap<String, String> = std::env::vars().collect();
        Config::from_map(&vars)
    }

    /// Build a `Config` from any map of variables. Tests use this so they don't have to
    /// touch the real environment.
    pub fn from_map(vars: &HashMap<String, String>) -> Result<Config, ConfigError> {
        let get = |name: &'static str| -> Result<&String, ConfigError> {
            vars.get(name).ok_or(ConfigError::Missing(name))
        };
        let invalid = |name: &'static str, reason: String| ConfigError::Invalid { name, reason };

        let bind_addr = get("BIND_ADDR")?
            .parse()
            .map_err(|e: std::net::AddrParseError| invalid("BIND_ADDR", e.to_string()))?;
        let base_url =
            Url::parse(get("BASE_URL")?).map_err(|e| invalid("BASE_URL", e.to_string()))?;

        let key_bytes = STANDARD
            .decode(get("TOKEN_KEY")?)
            .map_err(|e| invalid("TOKEN_KEY", e.to_string()))?;
        let token_key: [u8; 32] = key_bytes.try_into().map_err(|v: Vec<u8>| {
            invalid("TOKEN_KEY", format!("must be 32 bytes, got {}", v.len()))
        })?;

        // The session cookie is signed with a key derived from this, which needs 32+ bytes.
        let session_secret = get("SESSION_SECRET")?;
        if session_secret.len() < 32 {
            return Err(invalid(
                "SESSION_SECRET",
                format!("must be at least 32 bytes, got {}", session_secret.len()),
            ));
        }

        let allowed_tumblr_names = get("ALLOWED_TUMBLR_NAMES")?
            .split(',')
            .map(|name| name.trim().to_lowercase())
            .filter(|name| !name.is_empty())
            .collect();

        let optional_url = |name: &'static str, default: &str| -> Result<Url, ConfigError> {
            let raw = vars.get(name).map(String::as_str).unwrap_or(default);
            Url::parse(raw).map_err(|e| invalid(name, e.to_string()))
        };
        let tumblr_authorize_url = optional_url(
            "TUMBLR_AUTHORIZE_URL",
            "https://www.tumblr.com/oauth2/authorize",
        )?;
        let tumblr_api_base = optional_url("TUMBLR_API_BASE", "https://api.tumblr.com")?;
        let use_pkce = match vars.get("USE_PKCE").map(String::as_str) {
            None | Some("true") => true,
            Some("false") => false,
            Some(other) => {
                return Err(invalid(
                    "USE_PKCE",
                    format!("expected true or false, got {other}"),
                ));
            }
        };

        let retention_days = match vars.get("RETENTION_DAYS") {
            None => 90,
            Some(raw) => match raw.parse::<u32>() {
                Ok(days) if days >= 1 => days,
                _ => {
                    return Err(invalid(
                        "RETENTION_DAYS",
                        format!("expected a whole number of days, 1 or more, got {raw}"),
                    ));
                }
            },
        };
        let trust_forwarded_for = match vars.get("TRUST_FORWARDED_FOR").map(String::as_str) {
            None | Some("false") => false,
            Some("true") => true,
            Some(other) => {
                return Err(invalid(
                    "TRUST_FORWARDED_FOR",
                    format!("expected true or false, got {other}"),
                ));
            }
        };

        let allow_edits = match vars.get("ALLOW_EDITS").map(String::as_str) {
            None | Some("false") => false,
            Some("true") => true,
            Some(other) => {
                return Err(invalid(
                    "ALLOW_EDITS",
                    format!("expected true or false, got {other}"),
                ));
            }
        };

        let defaults = Limits::default();
        let limit = |name: &'static str, default: u32| -> Result<u32, ConfigError> {
            match vars.get(name) {
                None => Ok(default),
                Some(raw) => raw
                    .parse()
                    .map_err(|_| invalid(name, format!("not a whole number: {raw}"))),
            }
        };
        let call_limits = Limits {
            hourly: limit("HOURLY_CALL_LIMIT", defaults.hourly)?,
            daily: limit("DAILY_CALL_LIMIT", defaults.daily)?,
            per_user_daily: limit("PER_USER_DAILY_CALL_LIMIT", defaults.per_user_daily)?,
        };

        Ok(Config {
            database_url: get("DATABASE_URL")?.clone(),
            bind_addr,
            base_url,
            tumblr_client_id: get("TUMBLR_CLIENT_ID")?.clone(),
            tumblr_client_secret: SecretString::from(get("TUMBLR_CLIENT_SECRET")?.clone()),
            token_key,
            session_secret: SecretString::from(session_secret.clone()),
            allowed_tumblr_names,
            tumblr_authorize_url,
            tumblr_api_base,
            use_pkce,
            call_limits,
            retention_days,
            trust_forwarded_for,
            allow_edits,
        })
    }
}

impl Config {
    /// The URL Tumblr sends the user back to after they approve (must match the one
    /// registered with the Tumblr app).
    pub fn redirect_uri(&self) -> String {
        self.base_url
            .join("auth/callback")
            .expect("base_url is a valid URL, so appending a path works")
            .to_string()
    }
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("bind_addr", &self.bind_addr)
            .field("base_url", &self.base_url)
            .field("allowed_tumblr_names", &self.allowed_tumblr_names)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    // 32 zero bytes, base64-encoded.
    const KEY_32: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

    fn base_env() -> HashMap<String, String> {
        [
            ("DATABASE_URL", "postgres://localhost/test"),
            ("BASE_URL", "https://example.ts.net"),
            ("BIND_ADDR", "127.0.0.1:3000"),
            ("TUMBLR_CLIENT_ID", "id"),
            ("TUMBLR_CLIENT_SECRET", "secret"),
            ("TOKEN_KEY", KEY_32),
            ("SESSION_SECRET", "a-long-enough-session-secret-0123456789"),
            ("ALLOWED_TUMBLR_NAMES", "Alice, bob"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
    }

    #[test]
    fn from_map_parses_allowlist_lowercased() {
        let config = Config::from_map(&base_env()).unwrap();
        let expected: std::collections::HashSet<String> =
            ["alice", "bob"].into_iter().map(String::from).collect();
        assert_eq!(config.allowed_tumblr_names, expected);
    }

    #[test]
    fn from_map_errors_when_token_key_missing() {
        let mut env = base_env();
        env.remove("TOKEN_KEY");
        assert!(matches!(
            Config::from_map(&env),
            Err(ConfigError::Missing("TOKEN_KEY"))
        ));
    }

    #[test]
    fn from_map_errors_when_token_key_not_32_bytes() {
        let mut env = base_env();
        // base64 of 16 bytes
        env.insert("TOKEN_KEY".into(), "AAAAAAAAAAAAAAAAAAAAAA==".into());
        assert!(matches!(
            Config::from_map(&env),
            Err(ConfigError::Invalid { .. })
        ));
    }

    #[test]
    fn from_map_errors_when_session_secret_shorter_than_32_bytes() {
        let mut env = base_env();
        env.insert("SESSION_SECRET".into(), "too-short".into());
        assert!(matches!(
            Config::from_map(&env),
            Err(ConfigError::Invalid {
                name: "SESSION_SECRET",
                ..
            })
        ));
    }

    #[test]
    fn from_map_uses_documented_tumblr_defaults() {
        let config = Config::from_map(&base_env()).unwrap();
        assert_eq!(
            config.tumblr_authorize_url.as_str(),
            "https://www.tumblr.com/oauth2/authorize"
        );
        assert_eq!(config.tumblr_api_base.as_str(), "https://api.tumblr.com/");
        assert!(config.use_pkce);
    }

    #[test]
    fn from_map_can_turn_pkce_off() {
        let mut env = base_env();
        env.insert("USE_PKCE".into(), "false".into());
        assert!(!Config::from_map(&env).unwrap().use_pkce);
    }

    #[test]
    fn redirect_uri_is_base_url_plus_auth_callback() {
        let config = Config::from_map(&base_env()).unwrap();
        assert_eq!(
            config.redirect_uri(),
            "https://example.ts.net/auth/callback"
        );
    }

    #[test]
    fn call_limits_default_to_headroom_below_tumblrs_limits() {
        let config = Config::from_map(&base_env()).unwrap();
        assert_eq!(
            config.call_limits,
            Limits {
                hourly: 900,
                daily: 4500,
                per_user_daily: 1500
            }
        );
    }

    #[test]
    fn call_limits_can_be_overridden() {
        let mut env = base_env();
        env.insert("HOURLY_CALL_LIMIT".into(), "100".into());
        env.insert("DAILY_CALL_LIMIT".into(), "2000".into());
        env.insert("PER_USER_DAILY_CALL_LIMIT".into(), "500".into());
        let config = Config::from_map(&env).unwrap();
        assert_eq!(
            config.call_limits,
            Limits {
                hourly: 100,
                daily: 2000,
                per_user_daily: 500
            }
        );
    }

    #[test]
    fn call_limits_must_be_whole_numbers() {
        let mut env = base_env();
        env.insert("DAILY_CALL_LIMIT".into(), "lots".into());
        assert!(matches!(
            Config::from_map(&env),
            Err(ConfigError::Invalid {
                name: "DAILY_CALL_LIMIT",
                ..
            })
        ));
    }

    #[test]
    fn retention_defaults_to_90_days_and_can_be_changed() {
        let mut env = base_env();
        assert_eq!(Config::from_map(&env).unwrap().retention_days, 90);
        env.insert("RETENTION_DAYS".into(), "30".into());
        assert_eq!(Config::from_map(&env).unwrap().retention_days, 30);
    }

    #[test]
    fn retention_must_be_a_positive_whole_number() {
        for bad in ["0", "-3", "soon"] {
            let mut env = base_env();
            env.insert("RETENTION_DAYS".into(), bad.into());
            assert!(
                matches!(
                    Config::from_map(&env),
                    Err(ConfigError::Invalid {
                        name: "RETENTION_DAYS",
                        ..
                    })
                ),
                "{bad}"
            );
        }
    }

    #[test]
    fn forwarded_for_is_not_trusted_unless_asked() {
        let mut env = base_env();
        assert!(!Config::from_map(&env).unwrap().trust_forwarded_for);
        env.insert("TRUST_FORWARDED_FOR".into(), "true".into());
        assert!(Config::from_map(&env).unwrap().trust_forwarded_for);
        env.insert("TRUST_FORWARDED_FOR".into(), "yes".into());
        assert!(Config::from_map(&env).is_err());
    }

    #[test]
    fn live_edits_are_off_unless_switched_on() {
        let mut env = base_env();
        assert!(!Config::from_map(&env).unwrap().allow_edits);
        env.insert("ALLOW_EDITS".into(), "true".into());
        assert!(Config::from_map(&env).unwrap().allow_edits);
        env.insert("ALLOW_EDITS".into(), "1".into());
        assert!(Config::from_map(&env).is_err());
    }
}
