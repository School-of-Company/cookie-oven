//! Client settings and the API key. Read with `std::env` only; there is no `.env` loading.

use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

pub const ENV_API_KEY: &str = "LLM_API_KEY";
pub const ENV_BASE_URL: &str = "LLM_BASE_URL";
pub const ENV_LOCK_DIR: &str = "LLM_LOCK_DIR";
pub const ENV_MAX_RETRIES: &str = "LLM_MAX_RETRIES";

pub const DEFAULT_BASE_URL: &str = "https://jeb.https.gsmsv.site";
const DEFAULT_LOCK_DIR: &str = "data/llm-locks";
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
    /// Directory for the per-key lock files that serialize requests across processes.
    /// `None` serializes within this process only.
    pub lock_dir: Option<PathBuf>,
    /// Extra attempts after a 502 or 503.
    pub max_retries: u32,
    /// First retry delay; doubles on each retry.
    pub backoff_base: Duration,
    /// Longest wait for another process to release the lock.
    pub lock_timeout: Duration,
    /// Delay between lock attempts.
    pub lock_poll: Duration,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_BASE_URL.to_owned(),
            lock_dir: Some(PathBuf::from(DEFAULT_LOCK_DIR)),
            max_retries: DEFAULT_MAX_RETRIES,
            backoff_base: Duration::from_secs(1),
            lock_timeout: Duration::from_secs(600),
            lock_poll: Duration::from_millis(200),
        }
    }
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
        let mut c = Self::default();
        if let Some(url) = non_empty(ENV_BASE_URL) {
            c.base_url = url.trim_end_matches('/').to_owned();
        }
        if let Some(dir) = non_empty(ENV_LOCK_DIR) {
            c.lock_dir = Some(dir.into());
        }
        if let Some(raw) = non_empty(ENV_MAX_RETRIES) {
            c.max_retries = raw.parse().map_err(|_| ConfigError::Invalid {
                key: ENV_MAX_RETRIES,
                entry: raw,
            })?;
        }
        Ok(c)
    }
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
