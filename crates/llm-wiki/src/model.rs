//! The model boundary for wiki generation.
//!
//! [`NoteModel`] is the one call the generator makes. [`BudgetedClient`] implements it for the
//! real path (credit limits, call records, then `llm-client`). Tests use a fake.
//! Error values here never carry prompt, message or note text.

use std::future::Future;

use llm_budget::{BudgetError, BudgetedClient, Clock, Purpose};
use llm_client::{ChatApi, ChatOutcome, ChatRequest, LlmError};

/// Sends one chat request for wiki generation.
pub trait NoteModel {
    fn propose(
        &self,
        req: &ChatRequest,
    ) -> impl Future<Output = Result<ChatOutcome, ModelError>> + Send;
}

/// A failed model call.
#[derive(Debug, thiserror::Error)]
pub enum ModelError {
    /// The HTTP call failed. The message names the kind only.
    #[error("LLM call failed: {0}")]
    Llm(LlmError),
    /// The budget layer refused the call or failed to record it.
    #[error("LLM budget check failed: {0}")]
    Budget(BudgetError),
}

impl ModelError {
    /// True when the run must stop. Retrying in a later step does not help.
    ///
    /// Quota exhaustion, an invalid key (401) and a budget refusal are fatal. Transient errors
    /// are not: `llm-client` already retries 502 and 503 with backoff.
    pub fn is_run_fatal(&self) -> bool {
        match self {
            Self::Llm(LlmError::QuotaExhausted | LlmError::Unauthorized) => true,
            Self::Llm(_) => false,
            Self::Budget(err) => err.is_blocked() || matches!(err, BudgetError::MaxTokensRequired),
        }
    }
}

impl From<BudgetError> for ModelError {
    fn from(err: BudgetError) -> Self {
        match err {
            BudgetError::Llm(inner) => Self::Llm(inner),
            other => Self::Budget(other),
        }
    }
}

impl<C, K> NoteModel for BudgetedClient<C, K>
where
    C: ChatApi + Sync,
    K: Clock + Sync,
{
    async fn propose(&self, req: &ChatRequest) -> Result<ChatOutcome, ModelError> {
        self.call(Purpose::WikiGen, None, req)
            .await
            .map_err(ModelError::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quota_and_bad_key_are_run_fatal() {
        assert!(ModelError::Llm(LlmError::QuotaExhausted).is_run_fatal());
        assert!(ModelError::Llm(LlmError::Unauthorized).is_run_fatal());
    }

    #[test]
    fn transient_errors_are_not_run_fatal() {
        assert!(!ModelError::Llm(LlmError::RateLimited).is_run_fatal());
        assert!(!ModelError::Llm(LlmError::Upstream).is_run_fatal());
        assert!(!ModelError::Llm(LlmError::Unavailable).is_run_fatal());
        assert!(!ModelError::Llm(LlmError::Decode).is_run_fatal());
    }

    #[test]
    fn budget_refusals_are_run_fatal() {
        assert!(ModelError::from(BudgetError::ProviderQuotaExhausted).is_run_fatal());
        assert!(
            ModelError::from(BudgetError::UserCallLimitExceeded { calls: 2, limit: 2 })
                .is_run_fatal()
        );
        assert!(ModelError::from(BudgetError::MaxTokensRequired).is_run_fatal());
    }

    #[test]
    fn budget_wrapped_llm_error_keeps_its_kind() {
        let err = ModelError::from(BudgetError::Llm(LlmError::Unauthorized));
        assert!(matches!(err, ModelError::Llm(LlmError::Unauthorized)));
        assert!(err.is_run_fatal());
    }
}
