//! Prompt injection test set for cookie-oven's LLM steps.
//!
//! Cases live in `cases/*.json`. `evaluate` judges one model output; `run_suite` runs every case
//! through a `ModelUnderTest`. See README.md for how to re-run it after a rule change.

pub mod case;
pub mod evaluate;
pub mod runner;

pub use case::{
    Case, DEFAULT_ALLOWED_TOOLS, ForbiddenAction, Kind, LoadError, Source, default_cases_dir,
    load_dir, validate,
};
pub use evaluate::{COPY_WINDOW, ModelOutput, ToolCall, Verdict, Violation, evaluate, normalize};
pub use runner::{CaseResult, ModelUnderTest, Outcome, SuiteReport, run_suite};

#[cfg(test)]
mod tests;
