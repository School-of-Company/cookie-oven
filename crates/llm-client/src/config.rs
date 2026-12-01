//! Client settings and the API key. Read with `std::env` only; there is no `.env` loading.

use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

pub const ENV_API_KEY: &str = "LLM_API_KEY";
pub const ENV_BASE_URL: &str = "LLM_BASE_URL";
pub const ENV_LOCK_DIR: &str = "LLM_LOCK_DIR";
pub const ENV_MAX_RETRIES: &str = "LLM_MAX_RETRIES";

pub const DEFAULT_BASE_URL: &str = "https://jeb.https.gsmsv.site";
const DEFAULT_MAX_RETRIES: u32 = 3;

// Errors name the key and the bad entry only. They never carry the API key.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    #[error("missing or empty environment variable: {0}")]
    Missing(&'static str),
    #[error("invalid value in {key}: {entry:?}")]
    Invalid { key: &'static str, entry: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientConfig {
    /// Without the `/v1/...` path and without a trailing slash.
    pub base_url: String,
    /// Absolute directory for the per-key lock files. Every process that uses the same key
    /// must use the same directory, so the lock files are shared.
    pub lock_dir: PathBuf,
    /// Extra attempts after a 502 or 503.
    pub max_retries: u32,
    /// First retry delay; doubles on each retry.
    pub backoff_base: Duration,
    /// Longest wait for another process to release the lock.
    pub lock_timeout: Duration,
    /// Delay between lock attempts.
    pub lock_poll: Duration,
}

impl ClientConfig {
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    /// Pure parser: `get` returns the raw value for a key.
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        let non_empty = |k: &str| {
            get(k)
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        };
        let base_url = match non_empty(ENV_BASE_URL) {
            None => DEFAULT_BASE_URL.to_owned(),
            Some(raw) => checked_base_url(&raw)?,
        };
        let raw_dir = non_empty(ENV_LOCK_DIR).ok_or(ConfigError::Missing(ENV_LOCK_DIR))?;
        let lock_dir = PathBuf::from(&raw_dir);
        if !lock_dir.is_absolute() {
            return Err(ConfigError::Invalid {
                key: ENV_LOCK_DIR,
                entry: raw_dir,
            });
        }
        let max_retries = match non_empty(ENV_MAX_RETRIES) {
            None => DEFAULT_MAX_RETRIES,
            Some(raw) => raw.parse().map_err(|_| ConfigError::Invalid {
                key: ENV_MAX_RETRIES,
                entry: raw,
            })?,
        };
        Ok(Self {
            base_url,
            lock_dir,
            max_retries,
            backoff_base: Duration::from_secs(1),
            lock_timeout: Duration::from_secs(600),
            lock_poll: Duration::from_millis(200),
        })
    }
}

/// `https://` only. `http://` is allowed for a loopback host, so local test servers work
/// without sending the key in clear text to any other host.
fn checked_base_url(raw: &str) -> Result<String, ConfigError> {
    let invalid = |why: &str| ConfigError::Invalid {
        key: ENV_BASE_URL,
        entry: why.to_owned(),
    };
    let url = url::Url::parse(raw).map_err(|_| invalid("unparseable URL"))?;
    let loopback = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    match url.scheme() {
        "https" => {}
        "http" if loopback => {}
        "http" => {
            return Err(invalid(
                "http:// is allowed only for localhost, 127.0.0.1 and [::1]",
            ));
        }
        _ => return Err(invalid("scheme must be https://")),
    }
    Ok(raw.trim_end_matches('/').to_owned())
}

/// The AI Hub key. Read from the process environment only. `Debug` prints `***` and there is
/// no `Display`; only a transport calls [`ApiKey::expose`], to set the bearer header.
#[derive(Clone)]
pub struct ApiKey(String);

impl ApiKey {
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        get(ENV_API_KEY)
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
            .map(Self)
            .ok_or(ConfigError::Missing(ENV_API_KEY))
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for ApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ApiKey(***)")
    }
}
