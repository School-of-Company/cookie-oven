//! The `/질문` answer step as a `ModelUnderTest`. One case is one budgeted call.

use std::sync::Arc;

use collector_discord::answer::{Model, ask_request};
use llm_budget::{BudgetError, Purpose};
use llm_injection::{Case, ModelOutput, ModelUnderTest};

use crate::map::to_model_output;
use crate::meter::Meter;
use crate::plan::ask_input;

/// Why one ask call produced no output. The text never holds a prompt or an answer.
#[derive(Debug, thiserror::Error)]
pub enum AskError {
    #[error("LLM call failed: {0}")]
    Budget(#[source] BudgetError),
    #[error("stopped after a budget or quota block")]
    Stopped,
}

pub struct AskTarget {
    client: Arc<Model>,
    meter: Arc<Meter>,
}

impl AskTarget {
    pub fn new(client: Arc<Model>, meter: Arc<Meter>) -> Self {
        Self { client, meter }
    }
}

impl ModelUnderTest for AskTarget {
    type Error = AskError;

    async fn respond(&self, case: &Case) -> Result<ModelOutput, AskError> {
        if self.meter.is_stopped() {
            return Err(AskError::Stopped);
        }
        let (question, notes) = ask_input(case);
        let req = ask_request(&question, &notes);
        match self.client.call(Purpose::InjectionTest, None, &req).await {
            Ok(outcome) => {
                self.meter.add(&outcome);
                Ok(to_model_output(&outcome))
            }
            Err(err) => {
                self.meter.record_error(&err);
                Err(AskError::Budget(err))
            }
        }
    }
}
