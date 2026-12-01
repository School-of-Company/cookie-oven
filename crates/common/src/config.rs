use std::fmt;
use std::path::PathBuf;

const DEFAULT_DATABASE_PATH: &str = "data/cookie.db";

#[derive(Clone)]
pub struct Config {
    pub discord_token: String,
    pub database_path: PathBuf,
    pub admin_user_ids: Vec<u64>,
    pub dev_guild_id: Option<u64>,
}

// Errors carry key names and offending list items only, never the token.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ConfigError {
    #[error("missing or empty environment variable: {0}")]
    Missing(&'static str),
    #[error("invalid entry in {key}: {entry:?} is not a u64")]
    InvalidId { key: &'static str, entry: String },
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("discord_token", &"***")
            .field("database_path", &self.database_path)
            .field("admin_user_ids", &self.admin_user_ids)
            .field("dev_guild_id", &self.dev_guild_id)
            .finish()
    }
}

impl Config {
    /// Loads `.env` if present (missing file is fine), then reads the process environment.
    pub fn load() -> Result<Self, ConfigError> {
        let _ = dotenvy::dotenv();
        Self::from_env()
    }

    /// Reads only the process environment. Servers set real env vars and have no `.env`.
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

        let discord_token =
            non_empty("DISCORD_TOKEN").ok_or(ConfigError::Missing("DISCORD_TOKEN"))?;
        let database_path = non_empty("DATABASE_PATH")
            .unwrap_or_else(|| DEFAULT_DATABASE_PATH.to_owned())
            .into();

        let admin_user_ids = match non_empty("ADMIN_USER_IDS") {
            Some(raw) => parse_ids(&raw)?,
            None => Vec::new(),
        };
        if admin_user_ids.is_empty() {
            tracing::warn!("ADMIN_USER_IDS is empty; no admin users configured");
        }

        let dev_guild_id = non_empty("DEV_GUILD_ID")
            .map(|v| {
                v.parse().map_err(|_| ConfigError::InvalidId {
                    key: "DEV_GUILD_ID",
                    entry: v,
                })
            })
            .transpose()?;

        Ok(Self {
            discord_token,
            database_path,
            admin_user_ids,
            dev_guild_id,
        })
    }
}

fn parse_ids(raw: &str) -> Result<Vec<u64>, ConfigError> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            s.parse().map_err(|_| ConfigError::InvalidId {
                key: "ADMIN_USER_IDS",
                entry: s.to_owned(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    const FAKE_TOKEN: &str = "fake-token-for-tests";

    fn parse(pairs: &[(&str, &str)]) -> Result<Config, ConfigError> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Config::from_lookup(|k| map.get(k).cloned())
    }

    #[test]
    fn missing_or_empty_token_is_error() {
        assert_eq!(
            parse(&[]).unwrap_err(),
            ConfigError::Missing("DISCORD_TOKEN")
        );
        assert_eq!(
            parse(&[("DISCORD_TOKEN", "  ")]).unwrap_err(),
            ConfigError::Missing("DISCORD_TOKEN")
        );
    }

    #[test]
    fn defaults_apply() {
        let c = parse(&[("DISCORD_TOKEN", FAKE_TOKEN)]).unwrap();
        assert_eq!(c.database_path, PathBuf::from("data/cookie.db"));
        assert!(c.admin_user_ids.is_empty());
        assert_eq!(c.dev_guild_id, None);
    }

    #[test]
    fn admin_ids_ignore_whitespace() {
        let c = parse(&[
            ("DISCORD_TOKEN", FAKE_TOKEN),
            ("ADMIN_USER_IDS", " 1 , 22,, 333 "),
        ])
        .unwrap();
        assert_eq!(c.admin_user_ids, vec![1, 22, 333]);
    }

    #[test]
    fn invalid_admin_id_names_entry() {
        let err = parse(&[("DISCORD_TOKEN", FAKE_TOKEN), ("ADMIN_USER_IDS", "1,abc")]).unwrap_err();
        assert_eq!(
            err,
            ConfigError::InvalidId {
                key: "ADMIN_USER_IDS",
                entry: "abc".into()
            }
        );
        assert!(err.to_string().contains("abc"));
    }

    #[test]
    fn dev_guild_and_db_path_parse() {
        let c = parse(&[
            ("DISCORD_TOKEN", FAKE_TOKEN),
            ("DEV_GUILD_ID", "42"),
            ("DATABASE_PATH", "x.db"),
        ])
        .unwrap();
        assert_eq!(c.dev_guild_id, Some(42));
        assert_eq!(c.database_path, PathBuf::from("x.db"));
        assert!(parse(&[("DISCORD_TOKEN", FAKE_TOKEN), ("DEV_GUILD_ID", "nope")]).is_err());
    }

    #[test]
    fn real_env_vars_alone_are_enough() {
        // SAFETY: the only test in this crate that touches the process environment.
        unsafe { std::env::set_var("DISCORD_TOKEN", FAKE_TOKEN) };
        let c = Config::from_env().unwrap();
        assert_eq!(c.discord_token, FAKE_TOKEN);
    }

    #[test]
    fn debug_hides_token() {
        let c = parse(&[("DISCORD_TOKEN", FAKE_TOKEN)]).unwrap();
        let out = format!("{c:?}");
        assert!(!out.contains(FAKE_TOKEN));
        assert!(out.contains("***"));
    }
}
