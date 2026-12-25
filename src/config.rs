//! Runtime configuration loaded from `GUESTCALL_*` environment variables.
//!
//! Values are read through figment's environment provider and validated
//! eagerly so that misconfiguration fails at startup rather than mid-request.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use figment::providers::Env;
use thiserror::Error;
use url::Url;

const ENV_PREFIX: &str = "GUESTCALL_";

/// Errors produced while loading configuration.
#[derive(Debug, Error)]
pub enum ConfigError {
    /// A required environment variable is not set.
    #[error("missing required environment variable `{0}`")]
    Missing(&'static str),
    /// An environment variable is set but its value is not acceptable.
    #[error("invalid value for `{var}`: {reason}")]
    Invalid { var: &'static str, reason: String },
}

/// Validated runtime configuration.
#[derive(Clone)]
pub struct Config {
    /// Address the HTTP server listens on (`GUESTCALL_BIND`).
    pub bind: SocketAddr,
    /// External base URL used to build guest links (`GUESTCALL_PUBLIC_URL`).
    pub public_url: Url,
    /// Base URL of the homeserver used by the server-side adapter
    /// (`GUESTCALL_HOMESERVER_URL`); may be an internal container address.
    pub homeserver_url: String,
    /// Browser-reachable homeserver base URL returned to guest clients
    /// (`GUESTCALL_PUBLIC_HOMESERVER_URL`); defaults to `homeserver_url` when
    /// unset (local development). The split matters because the adapter
    /// reaches the homeserver from inside the container while guest browsers
    /// must reach a public `https://` URL.
    pub public_homeserver_url: String,
    /// Matrix server name (`GUESTCALL_SERVER_NAME`).
    pub server_name: String,
    /// Appservice token (`GUESTCALL_AS_TOKEN`); never logged.
    pub as_token: String,
    /// Homeserver transaction token (`GUESTCALL_HS_TOKEN`); never logged.
    pub hs_token: String,
    /// Lifetime of a guest link (`GUESTCALL_LINK_TTL`).
    pub link_ttl: Duration,
    /// Maximum guests per link (`GUESTCALL_MAX_GUESTS`), at least 1.
    pub max_guests: u32,
    /// Minimum power level required to create a link (`GUESTCALL_CREATE_MIN_POWER_LEVEL`).
    pub create_min_power_level: i64,
    /// Path to the SQLite database file (`GUESTCALL_DB_PATH`).
    pub db_path: PathBuf,
    /// Directory containing the built SPA (`GUESTCALL_STATIC_DIR`).
    pub static_dir: PathBuf,
    /// Join requests allowed per minute per IP (`GUESTCALL_JOIN_RATE_LIMIT`), at least 1.
    pub join_rate_limit: u32,
    /// Interval between expired-link sweeps (`GUESTCALL_SWEEP_INTERVAL`).
    pub sweep_interval: Duration,
    /// Whether the E2EE bot sync loop starts (`GUESTCALL_BOT_SYNC`).
    pub bot_sync: bool,
}

impl Config {
    /// Loads configuration from the process environment and validates it.
    ///
    /// Reads raw values through figment's [`Env`] provider (prefixed with
    /// `GUESTCALL_`) rather than deserializing them directly, so secrets are
    /// preserved verbatim regardless of their content.
    pub fn from_env() -> Result<Self, ConfigError> {
        let vars: BTreeMap<String, String> = Env::prefixed(ENV_PREFIX)
            .iter()
            .map(|(key, value)| (key.to_string(), value))
            .collect();
        Self::from_vars(&vars)
    }

    fn from_vars(vars: &BTreeMap<String, String>) -> Result<Self, ConfigError> {
        let bind = parse_value(
            "GUESTCALL_BIND",
            value(vars, "GUESTCALL_BIND", Some("0.0.0.0:8080"))?,
            |raw| raw.parse::<SocketAddr>().map_err(|err| err.to_string()),
        )?;

        let public_url = parse_value(
            "GUESTCALL_PUBLIC_URL",
            value(vars, "GUESTCALL_PUBLIC_URL", None)?,
            |raw| Url::parse(raw).map_err(|err| err.to_string()),
        )?;
        if !matches!(public_url.scheme(), "http" | "https") {
            return Err(invalid(
                "GUESTCALL_PUBLIC_URL",
                "scheme must be http or https",
            ));
        }

        let homeserver_url = required(vars, "GUESTCALL_HOMESERVER_URL")?;
        let public_homeserver_url = match lookup(vars, "GUESTCALL_PUBLIC_HOMESERVER_URL") {
            Some(_) => {
                let raw = value(vars, "GUESTCALL_PUBLIC_HOMESERVER_URL", None)?;
                validate_http_url("GUESTCALL_PUBLIC_HOMESERVER_URL", raw)?;
                raw.to_owned()
            }
            None => homeserver_url.clone(),
        };
        let server_name = required(vars, "GUESTCALL_SERVER_NAME")?;
        let as_token = required(vars, "GUESTCALL_AS_TOKEN")?;
        let hs_token = required(vars, "GUESTCALL_HS_TOKEN")?;

        let link_ttl = parse_duration(vars, "GUESTCALL_LINK_TTL", Some("8h"))?;
        if link_ttl.is_zero() {
            return Err(invalid("GUESTCALL_LINK_TTL", "must be greater than zero"));
        }
        let max_guests = parse_positive_u32(vars, "GUESTCALL_MAX_GUESTS", "10")?;
        let create_min_power_level = parse_value(
            "GUESTCALL_CREATE_MIN_POWER_LEVEL",
            value(vars, "GUESTCALL_CREATE_MIN_POWER_LEVEL", Some("0"))?,
            |raw| raw.parse::<i64>().map_err(|err| err.to_string()),
        )?;
        let db_path = PathBuf::from(value(vars, "GUESTCALL_DB_PATH", Some("./guestcall.db"))?);
        let static_dir = PathBuf::from(value(
            vars,
            "GUESTCALL_STATIC_DIR",
            Some("./frontend/dist"),
        )?);
        let join_rate_limit = parse_positive_u32(vars, "GUESTCALL_JOIN_RATE_LIMIT", "10")?;
        let sweep_interval = parse_duration(vars, "GUESTCALL_SWEEP_INTERVAL", Some("60s"))?;
        if sweep_interval.is_zero() {
            return Err(invalid(
                "GUESTCALL_SWEEP_INTERVAL",
                "must be greater than zero",
            ));
        }
        let bot_sync = parse_value(
            "GUESTCALL_BOT_SYNC",
            value(vars, "GUESTCALL_BOT_SYNC", Some("true"))?,
            |raw| match raw.trim().to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" | "on" => Ok(true),
                "false" | "0" | "no" | "off" => Ok(false),
                _ => Err("expected true or false".to_owned()),
            },
        )?;

        Ok(Self {
            bind,
            public_url,
            homeserver_url,
            public_homeserver_url,
            server_name,
            as_token,
            hs_token,
            link_ttl,
            max_guests,
            create_min_power_level,
            db_path,
            static_dir,
            join_rate_limit,
            sweep_interval,
            bot_sync,
        })
    }
}

fn invalid(var: &'static str, reason: &str) -> ConfigError {
    ConfigError::Invalid {
        var,
        reason: reason.to_owned(),
    }
}

fn lookup<'a>(vars: &'a BTreeMap<String, String>, var: &'static str) -> Option<&'a str> {
    let key = var
        .strip_prefix(ENV_PREFIX)
        .unwrap_or(var)
        .to_ascii_lowercase();
    vars.get(&key).map(String::as_str)
}

fn value<'a>(
    vars: &'a BTreeMap<String, String>,
    var: &'static str,
    default: Option<&'a str>,
) -> Result<&'a str, ConfigError> {
    match lookup(vars, var) {
        Some(raw) if !raw.trim().is_empty() => Ok(raw),
        Some(_) => Err(invalid(var, "must not be empty")),
        None => default.ok_or(ConfigError::Missing(var)),
    }
}

fn required(vars: &BTreeMap<String, String>, var: &'static str) -> Result<String, ConfigError> {
    Ok(value(vars, var, None)?.to_owned())
}

fn validate_http_url(var: &'static str, raw: &str) -> Result<(), ConfigError> {
    let parsed = Url::parse(raw).map_err(|err| invalid(var, &err.to_string()))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(invalid(var, "scheme must be http or https"));
    }
    Ok(())
}

fn parse_value<T>(
    var: &'static str,
    raw: &str,
    parse: impl FnOnce(&str) -> Result<T, String>,
) -> Result<T, ConfigError> {
    parse(raw).map_err(|reason| ConfigError::Invalid { var, reason })
}

fn parse_duration(
    vars: &BTreeMap<String, String>,
    var: &'static str,
    default: Option<&str>,
) -> Result<Duration, ConfigError> {
    parse_value(var, value(vars, var, default)?, |raw| {
        humantime::parse_duration(raw).map_err(|err| err.to_string())
    })
}

fn parse_positive_u32(
    vars: &BTreeMap<String, String>,
    var: &'static str,
    default: &str,
) -> Result<u32, ConfigError> {
    let parsed = parse_value(var, value(vars, var, Some(default))?, |raw| {
        raw.parse::<u32>().map_err(|err| err.to_string())
    })?;
    if parsed == 0 {
        return Err(invalid(var, "must be at least 1"));
    }
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;
    use std::net::SocketAddr;
    use std::path::PathBuf;
    use std::sync::{Mutex, MutexGuard};
    use std::time::Duration;

    const ALL_VARS: [&str; 15] = [
        "GUESTCALL_BIND",
        "GUESTCALL_PUBLIC_URL",
        "GUESTCALL_HOMESERVER_URL",
        "GUESTCALL_PUBLIC_HOMESERVER_URL",
        "GUESTCALL_SERVER_NAME",
        "GUESTCALL_AS_TOKEN",
        "GUESTCALL_HS_TOKEN",
        "GUESTCALL_LINK_TTL",
        "GUESTCALL_MAX_GUESTS",
        "GUESTCALL_CREATE_MIN_POWER_LEVEL",
        "GUESTCALL_DB_PATH",
        "GUESTCALL_STATIC_DIR",
        "GUESTCALL_JOIN_RATE_LIMIT",
        "GUESTCALL_SWEEP_INTERVAL",
        "GUESTCALL_BOT_SYNC",
    ];

    const REQUIRED_VARS: [&str; 5] = [
        "GUESTCALL_PUBLIC_URL",
        "GUESTCALL_HOMESERVER_URL",
        "GUESTCALL_SERVER_NAME",
        "GUESTCALL_AS_TOKEN",
        "GUESTCALL_HS_TOKEN",
    ];

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct EnvLock {
        _guard: MutexGuard<'static, ()>,
    }

    impl Drop for EnvLock {
        fn drop(&mut self) {
            clear_env();
        }
    }

    fn lock_env() -> EnvLock {
        let guard = ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        clear_env();
        EnvLock { _guard: guard }
    }

    fn set_env(key: &str, value: &str) {
        // SAFETY: every test that mutates the process environment holds `ENV_LOCK`.
        unsafe { env::set_var(key, value) };
    }

    fn remove_env(key: &str) {
        // SAFETY: every test that mutates the process environment holds `ENV_LOCK`.
        unsafe { env::remove_var(key) };
    }

    fn clear_env() {
        for key in ALL_VARS {
            remove_env(key);
        }
    }

    fn set_required_env() {
        set_env("GUESTCALL_PUBLIC_URL", "https://guest.example.com");
        set_env("GUESTCALL_HOMESERVER_URL", "http://localhost:6167");
        set_env("GUESTCALL_SERVER_NAME", "example.com");
        set_env("GUESTCALL_AS_TOKEN", "as-secret");
        set_env("GUESTCALL_HS_TOKEN", "hs-secret");
    }

    #[test]
    fn should_parse_full_env() {
        let _env = lock_env();
        set_env("GUESTCALL_BIND", "127.0.0.1:9090");
        set_env("GUESTCALL_PUBLIC_URL", "https://guest.example.com");
        set_env("GUESTCALL_HOMESERVER_URL", "http://homeserver:6167");
        set_env(
            "GUESTCALL_PUBLIC_HOMESERVER_URL",
            "https://matrix.example.com",
        );
        set_env("GUESTCALL_SERVER_NAME", "example.com");
        set_env("GUESTCALL_AS_TOKEN", "as-secret");
        set_env("GUESTCALL_HS_TOKEN", "hs-secret");
        set_env("GUESTCALL_LINK_TTL", "30m");
        set_env("GUESTCALL_MAX_GUESTS", "25");
        set_env("GUESTCALL_CREATE_MIN_POWER_LEVEL", "50");
        set_env("GUESTCALL_DB_PATH", "/var/lib/guestcall/state.db");
        set_env("GUESTCALL_STATIC_DIR", "/srv/frontend/dist");
        set_env("GUESTCALL_JOIN_RATE_LIMIT", "7");
        set_env("GUESTCALL_SWEEP_INTERVAL", "15s");
        set_env("GUESTCALL_BOT_SYNC", "false");

        let config = Config::from_env().expect("full env should parse");

        assert_eq!(config.bind, SocketAddr::from(([127, 0, 0, 1], 9090)));
        assert_eq!(config.public_url.as_str(), "https://guest.example.com/");
        assert_eq!(config.homeserver_url, "http://homeserver:6167");
        assert_eq!(config.public_homeserver_url, "https://matrix.example.com");
        assert_eq!(config.server_name, "example.com");
        assert_eq!(config.as_token, "as-secret");
        assert_eq!(config.hs_token, "hs-secret");
        assert_eq!(config.link_ttl, Duration::from_secs(30 * 60));
        assert_eq!(config.max_guests, 25);
        assert_eq!(config.create_min_power_level, 50);
        assert_eq!(config.db_path, PathBuf::from("/var/lib/guestcall/state.db"));
        assert_eq!(config.static_dir, PathBuf::from("/srv/frontend/dist"));
        assert_eq!(config.join_rate_limit, 7);
        assert_eq!(config.sweep_interval, Duration::from_secs(15));
        assert!(!config.bot_sync);
    }

    #[test]
    fn should_apply_defaults_when_env_missing() {
        let _env = lock_env();
        set_required_env();

        let config = Config::from_env().expect("required env should parse with defaults");

        assert_eq!(config.bind, SocketAddr::from(([0, 0, 0, 0], 8080)));
        assert_eq!(config.public_url.as_str(), "https://guest.example.com/");
        assert_eq!(config.homeserver_url, "http://localhost:6167");
        assert_eq!(config.public_homeserver_url, "http://localhost:6167");
        assert_eq!(config.server_name, "example.com");
        assert_eq!(config.as_token, "as-secret");
        assert_eq!(config.hs_token, "hs-secret");
        assert_eq!(config.link_ttl, Duration::from_secs(8 * 60 * 60));
        assert_eq!(config.max_guests, 10);
        assert_eq!(config.create_min_power_level, 0);
        assert_eq!(config.db_path, PathBuf::from("./guestcall.db"));
        assert_eq!(config.static_dir, PathBuf::from("./frontend/dist"));
        assert_eq!(config.join_rate_limit, 10);
        assert_eq!(config.sweep_interval, Duration::from_secs(60));
        assert!(config.bot_sync);
    }

    #[test]
    fn should_fallback_public_homeserver_url_to_homeserver_url() {
        let _env = lock_env();
        set_required_env();
        set_env("GUESTCALL_HOMESERVER_URL", "http://tuwunel:6167");
        remove_env("GUESTCALL_PUBLIC_HOMESERVER_URL");

        let config = Config::from_env().expect("missing optional public url should fall back");

        assert_eq!(config.homeserver_url, "http://tuwunel:6167");
        assert_eq!(config.public_homeserver_url, "http://tuwunel:6167");
    }

    #[test]
    fn should_use_explicit_public_homeserver_url() {
        let _env = lock_env();
        set_required_env();
        set_env("GUESTCALL_HOMESERVER_URL", "http://tuwunel:6167");
        set_env(
            "GUESTCALL_PUBLIC_HOMESERVER_URL",
            "https://matrix.example.com",
        );

        let config = Config::from_env().expect("explicit public homeserver url should parse");

        assert_eq!(config.homeserver_url, "http://tuwunel:6167");
        assert_eq!(config.public_homeserver_url, "https://matrix.example.com");
    }

    #[test]
    fn should_reject_invalid_public_homeserver_url() {
        let _env = lock_env();
        for invalid in ["", "not a url", "ftp://matrix.example.com"] {
            clear_env();
            set_required_env();
            set_env("GUESTCALL_PUBLIC_HOMESERVER_URL", invalid);

            match Config::from_env() {
                Err(ConfigError::Invalid { var, .. }) => {
                    assert_eq!(var, "GUESTCALL_PUBLIC_HOMESERVER_URL")
                }
                Err(other) => {
                    panic!("expected Invalid(GUESTCALL_PUBLIC_HOMESERVER_URL), got {other}")
                }
                Ok(_) => panic!("expected Invalid(GUESTCALL_PUBLIC_HOMESERVER_URL), got Ok"),
            }
        }
    }

    #[test]
    fn should_fail_fast_on_missing_required_var() {
        let _env = lock_env();
        for missing in REQUIRED_VARS {
            clear_env();
            set_required_env();
            remove_env(missing);

            match Config::from_env() {
                Err(ConfigError::Missing(var)) => assert_eq!(var, missing),
                Err(other) => panic!("expected Missing({missing}), got {other}"),
                Ok(_) => panic!("expected Missing({missing}), got Ok"),
            }
        }
    }

    #[test]
    fn should_reject_zero_max_guests() {
        let _env = lock_env();
        set_required_env();
        set_env("GUESTCALL_MAX_GUESTS", "0");

        match Config::from_env() {
            Err(ConfigError::Invalid { var, .. }) => assert_eq!(var, "GUESTCALL_MAX_GUESTS"),
            Err(other) => panic!("expected Invalid(GUESTCALL_MAX_GUESTS), got {other}"),
            Ok(_) => panic!("expected Invalid(GUESTCALL_MAX_GUESTS), got Ok"),
        }
    }

    #[test]
    fn should_reject_zero_join_rate_limit() {
        let _env = lock_env();
        set_required_env();
        set_env("GUESTCALL_JOIN_RATE_LIMIT", "0");

        match Config::from_env() {
            Err(ConfigError::Invalid { var, .. }) => assert_eq!(var, "GUESTCALL_JOIN_RATE_LIMIT"),
            Err(other) => panic!("expected Invalid(GUESTCALL_JOIN_RATE_LIMIT), got {other}"),
            Ok(_) => panic!("expected Invalid(GUESTCALL_JOIN_RATE_LIMIT), got Ok"),
        }
    }

    #[test]
    fn should_reject_empty_secret_tokens() {
        let _env = lock_env();
        for token_var in ["GUESTCALL_AS_TOKEN", "GUESTCALL_HS_TOKEN"] {
            clear_env();
            set_required_env();
            set_env(token_var, "");

            match Config::from_env() {
                Err(ConfigError::Invalid { var, .. }) => assert_eq!(var, token_var),
                Err(other) => panic!("expected Invalid({token_var}), got {other}"),
                Ok(_) => panic!("expected Invalid({token_var}), got Ok"),
            }
        }
    }

    #[test]
    fn should_reject_invalid_public_url() {
        let _env = lock_env();
        set_required_env();
        set_env("GUESTCALL_PUBLIC_URL", "not a url");

        match Config::from_env() {
            Err(ConfigError::Invalid { var, .. }) => assert_eq!(var, "GUESTCALL_PUBLIC_URL"),
            Err(other) => panic!("expected Invalid(GUESTCALL_PUBLIC_URL), got {other}"),
            Ok(_) => panic!("expected Invalid(GUESTCALL_PUBLIC_URL), got Ok"),
        }
    }

    #[test]
    fn should_reject_zero_durations() {
        let _env = lock_env();
        for duration_var in ["GUESTCALL_LINK_TTL", "GUESTCALL_SWEEP_INTERVAL"] {
            clear_env();
            set_required_env();
            set_env(duration_var, "0s");

            match Config::from_env() {
                Err(ConfigError::Invalid { var, .. }) => assert_eq!(var, duration_var),
                Err(other) => panic!("expected Invalid({duration_var}), got {other}"),
                Ok(_) => panic!("expected Invalid({duration_var}), got Ok"),
            }
        }
    }

    #[test]
    fn should_parse_bot_sync_boolean_forms() {
        let _env = lock_env();
        for (raw, expected) in [
            ("true", true),
            ("TRUE", true),
            ("1", true),
            ("yes", true),
            ("on", true),
            ("false", false),
            ("FALSE", false),
            ("0", false),
            ("no", false),
            ("off", false),
        ] {
            clear_env();
            set_required_env();
            set_env("GUESTCALL_BOT_SYNC", raw);
            let config = Config::from_env().expect("bot sync boolean should parse");
            assert_eq!(config.bot_sync, expected, "raw value {raw:?}");
        }
    }

    #[test]
    fn should_reject_invalid_bot_sync() {
        let _env = lock_env();
        set_required_env();
        set_env("GUESTCALL_BOT_SYNC", "maybe");
        match Config::from_env() {
            Err(ConfigError::Invalid { var, .. }) => assert_eq!(var, "GUESTCALL_BOT_SYNC"),
            Err(other) => panic!("expected Invalid(GUESTCALL_BOT_SYNC), got {other}"),
            Ok(_) => panic!("expected Invalid(GUESTCALL_BOT_SYNC), got Ok"),
        }
    }

    #[test]
    fn should_reject_unparseable_durations_and_numbers() {
        let _env = lock_env();
        let cases = [
            ("GUESTCALL_LINK_TTL", "forever"),
            ("GUESTCALL_SWEEP_INTERVAL", "10 parsecs"),
            ("GUESTCALL_MAX_GUESTS", "many"),
            ("GUESTCALL_CREATE_MIN_POWER_LEVEL", "high"),
            ("GUESTCALL_BIND", "localhost"),
        ];
        for (var, value) in cases {
            clear_env();
            set_required_env();
            set_env(var, value);

            match Config::from_env() {
                Err(ConfigError::Invalid { var: actual, .. }) => assert_eq!(actual, var),
                Err(other) => panic!("expected Invalid({var}), got {other}"),
                Ok(_) => panic!("expected Invalid({var}), got Ok"),
            }
        }
    }
}
