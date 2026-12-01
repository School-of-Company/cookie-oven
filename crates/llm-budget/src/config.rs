//! Budget settings, read with `std::env` only (no `.env` loading).

use std::path::PathBuf;

use llm_client::Credits;
use llm_client::credits::PROVIDER_DAILY_LIMIT;

pub const ENV_DB_PATH: &str = "LLM_DATABASE_PATH";
pub const ENV_DAILY_CREDIT_LIMIT: &str = "LLM_DAILY_CREDIT_LIMIT";
pub const ENV_USER_DAILY_CALLS: &str = "LLM_USER_DAILY_CALL_LIMIT";
pub const ENV_DAY_OFFSET: &str = "LLM_DAY_UTC_OFFSET_HOURS";

/// Separate from the collector's `data/cookie.db` (final placement is decided in #21).
const DEFAULT_DB_PATH: &str = "data/llm.db";
/// Budget days start at 00:00 KST unless configured. AI Hub resets its usage daily at
/// 00:00 KST (confirmed on the AI Hub screen), so this 9-hour offset matches it.
const DEFAULT_DAY_OFFSET_HOURS: i64 = 9;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BudgetConfig {
    pub db_path: PathBuf,
    /// Our own daily cap. Defaults to the provider's 10,000 credits.
    pub daily_limit: Credits,
    /// Calls one user may make per budget day.
    pub user_daily_calls: u64,
    /// Offset added to UTC before cutting days, in seconds (KST = 32400).
    pub day_offset_secs: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    #[error("missing or empty environment variable: {0}")]
    Missing(&'static str),
    #[error("invalid value in {key}: {entry:?}")]
    Invalid { key: &'static str, entry: String },
}

impl BudgetConfig {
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
        let invalid = |key: &'static str, entry: String| ConfigError::Invalid { key, entry };

        let db_path = non_empty(ENV_DB_PATH)
            .unwrap_or_else(|| DEFAULT_DB_PATH.to_owned())
            .into();

        let daily_limit = match non_empty(ENV_DAILY_CREDIT_LIMIT) {
            None => PROVIDER_DAILY_LIMIT,
            Some(raw) => {
                Credits::parse_decimal(&raw).ok_or_else(|| invalid(ENV_DAILY_CREDIT_LIMIT, raw))?
            }
        };

        let raw =
            non_empty(ENV_USER_DAILY_CALLS).ok_or(ConfigError::Missing(ENV_USER_DAILY_CALLS))?;
        let user_daily_calls = raw
            .parse()
            .map_err(|_| invalid(ENV_USER_DAILY_CALLS, raw))?;

        let day_offset_secs = match non_empty(ENV_DAY_OFFSET) {
            None => DEFAULT_DAY_OFFSET_HOURS * 3600,
            Some(raw) => match raw.parse::<i64>() {
                Ok(h) if (-12..=14).contains(&h) => h * 3600,
                _ => return Err(invalid(ENV_DAY_OFFSET, raw)),
            },
        };

        Ok(Self {
            db_path,
            daily_limit,
            user_daily_calls,
            day_offset_secs,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(pairs: &[(&str, &str)]) -> Result<BudgetConfig, ConfigError> {
        BudgetConfig::from_lookup(|k| {
            pairs
                .iter()
                .find(|(key, _)| *key == k)
                .map(|(_, v)| v.to_string())
        })
    }

    #[test]
    fn defaults_apply_and_user_limit_is_required() {
        let c = parse(&[(ENV_USER_DAILY_CALLS, "20")]).unwrap();
        assert_eq!(c.daily_limit, PROVIDER_DAILY_LIMIT);
        assert_eq!(c.user_daily_calls, 20);
        assert_eq!(c.db_path, PathBuf::from("data/llm.db"));
        assert_eq!(c.day_offset_secs, 9 * 3600);
        assert_eq!(parse(&[]), Err(ConfigError::Missing(ENV_USER_DAILY_CALLS)));
    }

    #[test]
    fn values_are_parsed_and_bad_ones_rejected() {
        let c = parse(&[
            (ENV_USER_DAILY_CALLS, "5"),
            (ENV_DAILY_CREDIT_LIMIT, "2500.5"),
            (ENV_DAY_OFFSET, "0"),
        ])
        .unwrap();
        assert_eq!(c.daily_limit, Credits(25_005_000));
        assert_eq!(c.day_offset_secs, 0);
        for (key, value) in [
            (ENV_DAILY_CREDIT_LIMIT, "-1"),
            (ENV_USER_DAILY_CALLS, "many"),
            (ENV_DAY_OFFSET, "99"),
        ] {
            let mut pairs = vec![(ENV_USER_DAILY_CALLS, "5")];
            pairs.retain(|(k, _)| *k != key);
            pairs.push((key, value));
            assert!(
                matches!(parse(&pairs), Err(ConfigError::Invalid { key: k, .. }) if k == key),
                "{key}={value}"
            );
        }
    }
}
