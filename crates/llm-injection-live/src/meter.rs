//! Counts answered calls and sums their credits. Shared by every target through an `Arc`.
//!
//! It also holds the stop flag. A budget or quota block sets it, so later cases make no call.

use std::sync::{Mutex, MutexGuard, PoisonError};

use llm_budget::BudgetError;
use llm_client::{ChatOutcome, Credits, LlmError};

#[derive(Debug, Default)]
struct State {
    calls: u64,
    credits: Credits,
    stopped: bool,
}

#[derive(Debug, Default)]
pub struct Meter {
    state: Mutex<State>,
}

impl Meter {
    /// Counts one answered call and adds its credits. Counts no credit for a failed call.
    pub fn add(&self, outcome: &ChatOutcome) {
        let mut state = lock(&self.state);
        state.calls += 1;
        state.credits = state
            .credits
            .saturating_add(outcome.response.usage.credits(0));
    }

    /// Stops the run when `err` is a block or a fatal provider answer. Other errors do not stop it.
    pub fn record_error(&self, err: &BudgetError) {
        if is_fatal(err) {
            lock(&self.state).stopped = true;
        }
    }

    /// True once a fatal error was recorded. Targets then make no further call.
    pub fn is_stopped(&self) -> bool {
        lock(&self.state).stopped
    }

    /// Answered calls so far.
    pub fn calls(&self) -> u64 {
        lock(&self.state).calls
    }

    /// Credits of all answered calls so far.
    pub fn credits(&self) -> Credits {
        lock(&self.state).credits
    }
}

/// A budget refusal, a quota that is used up, or a rejected key. Each one makes the next
/// calls fail the same way, so the run stops.
fn is_fatal(err: &BudgetError) -> bool {
    err.is_blocked()
        || matches!(
            err,
            BudgetError::Llm(LlmError::QuotaExhausted | LlmError::Unauthorized)
        )
}

/// Locks, and reads through a poisoned lock. The guarded data is plain counters.
pub(crate) fn lock<T>(state: &Mutex<T>) -> MutexGuard<'_, T> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use llm_client::{ChatOutcome, ChatResponse, Usage};

    use super::*;

    fn outcome(prompt_tokens: u64, completion_tokens: u64) -> ChatOutcome {
        ChatOutcome {
            response: ChatResponse {
                choices: Vec::new(),
                usage: Usage {
                    prompt_tokens,
                    completion_tokens,
                    prompt_tokens_details: None,
                },
            },
            remaining_credits: None,
            attempts: 1,
        }
    }

    #[test]
    fn sums_calls_and_credits() {
        let first = outcome(1000, 100);
        let second = outcome(250, 40);
        let meter = Meter::default();
        meter.add(&first);
        meter.add(&second);

        let expected = first
            .response
            .usage
            .credits(0)
            .saturating_add(second.response.usage.credits(0));
        assert_eq!(meter.calls(), 2);
        assert_eq!(meter.credits(), expected);
    }

    #[test]
    fn empty_meter_has_zero_totals() {
        let meter = Meter::default();
        assert_eq!(meter.calls(), 0);
        assert_eq!(meter.credits(), Credits::ZERO);
        assert!(!meter.is_stopped());
    }

    #[test]
    fn budget_block_stops_the_run() {
        let meter = Meter::default();
        meter.record_error(&BudgetError::ProviderQuotaExhausted);
        assert!(meter.is_stopped());
    }

    #[test]
    fn rejected_key_stops_the_run() {
        let meter = Meter::default();
        meter.record_error(&BudgetError::Llm(LlmError::Unauthorized));
        assert!(meter.is_stopped());
    }

    #[test]
    fn other_errors_do_not_stop_the_run() {
        let meter = Meter::default();
        meter.record_error(&BudgetError::MaxTokensRequired);
        assert!(!meter.is_stopped());
    }
}
