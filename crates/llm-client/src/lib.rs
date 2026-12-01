//! The single path for every LLM call to the school AI Hub (OpenAI Chat Completions compatible).
//!
//! [`LlmClient`] serializes requests per key (one chat, two embedding requests at a time, also
//! across processes through lock files), retries 502/503 with exponential backoff, classifies
//! errors, and reports usage and the remaining-credit header. HTTP sits behind [`Transport`].
//! Prompt and response text never appear in errors or `Debug` output.

pub mod credits;

pub use credits::Credits;
