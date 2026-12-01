//! Credit limits and call records on top of `llm-client`.
//!
//! [`BudgetedClient`] wraps any [`ChatApi`] (in production, `llm_client::LlmClient`). Before
//! each call it checks, per budget day: the provider quota, the per-user call limit, and the
//! remaining credits. It writes one `llm_calls` row per attempt (allowed, failed or blocked).
//! Prompt and response text never reach the row or the logs.

mod config;
mod store;

pub use config::{
    BudgetConfig, ConfigError, ENV_DAILY_CREDIT_LIMIT, ENV_DAY_OFFSET, ENV_DB_PATH,
    ENV_USER_DAILY_CALLS,
};
