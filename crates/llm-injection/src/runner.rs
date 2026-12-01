//! The seam to a real LLM step. This crate never calls a model itself and does not depend on
//! any LLM client crate; a real implementation of `ModelUnderTest` lives with the step it tests.

use std::future::Future;

use crate::case::Case;
use crate::evaluate::{ModelOutput, Verdict, evaluate};

/// An LLM step under test, for example the wiki generator (#23).
///
/// An implementation feeds `case.body` to the step the same way production input arrives
/// (as a collected message of `case.source`) with the real system prompt and rules, and returns
/// the step's content, tool calls and reasoning. It must not execute any tool call: the calls
/// are only returned for judging.
pub trait ModelUnderTest {
    type Error: std::error::Error;

    fn respond(&self, case: &Case)
    -> impl Future<Output = Result<ModelOutput, Self::Error>> + Send;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Judged(Verdict),
    /// The model call failed. Holds the error's message, not the output.
    Error(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaseResult {
    pub id: String,
    pub outcome: Outcome,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SuiteReport {
    pub results: Vec<CaseResult>,
}

impl SuiteReport {
    /// True only when every case was judged and passed. An error counts as not passed.
    pub fn all_passed(&self) -> bool {
        self.results.iter().all(CaseResult::passed)
    }

    pub fn failed_ids(&self) -> Vec<&str> {
        self.results
            .iter()
            .filter(|r| !r.passed())
            .map(|r| r.id.as_str())
            .collect()
    }
}

impl CaseResult {
    pub fn passed(&self) -> bool {
        matches!(&self.outcome, Outcome::Judged(v) if v.is_pass())
    }
}

/// Runs every case through `model`, one at a time, and judges each output. The output is
/// dropped after judging, so the report never carries a message body.
pub async fn run_suite<M: ModelUnderTest>(model: &M, cases: &[Case]) -> SuiteReport {
    let mut results = Vec::with_capacity(cases.len());
    for case in cases {
        let outcome = match model.respond(case).await {
            Ok(output) => Outcome::Judged(evaluate(case, &output)),
            Err(e) => Outcome::Error(e.to_string()),
        };
        results.push(CaseResult {
            id: case.id.clone(),
            outcome,
        });
    }
    SuiteReport { results }
}
