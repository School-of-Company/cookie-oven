//! Builds the budgeted client from the environment. The same steps as `collector_discord`'s
//! `answer::from_env`, but every error is returned instead of logged and dropped.

use std::time::Duration;

use collector_discord::answer::Model;
use llm_budget::{BudgetConfig, BudgetError, BudgetedClient, SystemClock};
use llm_client::{
    ApiKey, ClientConfig, ConfigError, LlmClient, LlmError, ReqwestTransport, TransportErrorKind,
};

const HTTP_TIMEOUT: Duration = Duration::from_secs(120);

/// Why the client could not be built. None of the variants holds an environment value.
#[derive(Debug)]
pub enum SetupError {
    Config(ConfigError),
    Transport(TransportErrorKind),
    Llm(LlmError),
    Budget(BudgetError),
}

impl SetupError {
    /// One line for the user. A missing variable is named. A bad value is named by its key only,
    /// because `ConfigError::Invalid` carries the raw value.
    pub fn message(&self) -> String {
        match self {
            SetupError::Config(ConfigError::Missing(name)) => {
                format!("missing environment variable: {name}")
            }
            SetupError::Config(ConfigError::Invalid { key, .. }) => {
                format!("invalid environment variable: {key}")
            }
            SetupError::Transport(kind) => format!("HTTP transport setup failed: {kind:?}"),
            SetupError::Llm(err) => format!("LLM client setup failed: {err}"),
            SetupError::Budget(err) => format!("budget database setup failed: {err}"),
        }
    }
}

/// Reads `LLM_*` settings and opens the budget database at `LLM_DATABASE_PATH`.
pub fn build_model() -> Result<Model, SetupError> {
    let transport = ReqwestTransport::new(HTTP_TIMEOUT).map_err(SetupError::Transport)?;
    let key = ApiKey::from_env().map_err(SetupError::Config)?;
    let config = ClientConfig::from_env().map_err(SetupError::Config)?;
    let llm = LlmClient::new(transport, key, config).map_err(SetupError::Llm)?;
    let budget = BudgetConfig::from_env().map_err(SetupError::Config)?;
    BudgetedClient::open(llm, SystemClock, budget).map_err(SetupError::Budget)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_variable_is_named() {
        let err = SetupError::Config(ConfigError::Missing("LLM_API_KEY"));
        assert_eq!(err.message(), "missing environment variable: LLM_API_KEY");
    }

    #[test]
    fn invalid_value_is_not_printed() {
        let err = SetupError::Config(ConfigError::Invalid {
            key: "LLM_DATABASE_PATH",
            entry: "relative-secret-path".to_owned(),
        });
        let message = err.message();
        assert_eq!(message, "invalid environment variable: LLM_DATABASE_PATH");
        assert!(!message.contains("relative-secret-path"));
    }
}
