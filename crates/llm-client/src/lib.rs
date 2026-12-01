//! The single path for every LLM call to the school AI Hub (OpenAI Chat Completions compatible).
//!
//! [`LlmClient`] serializes requests per key (one chat, two embedding requests at a time, also
//! across processes through lock files), retries 502/503 with exponential backoff, classifies
//! errors, and reports usage and the remaining-credit header. HTTP sits behind [`Transport`].
//! Prompt and response text never appear in errors or `Debug` output.

mod config;
pub mod credits;
mod error;
mod types;

pub use config::{
    ApiKey, ClientConfig, ConfigError, DEFAULT_BASE_URL, ENV_API_KEY, ENV_BASE_URL, ENV_LOCK_DIR,
    ENV_MAX_RETRIES,
};
pub use credits::Credits;
pub use error::{LlmError, ToolArgsError, TransportErrorKind};
pub use types::{
    ChatOutcome, ChatRequest, ChatResponse, Choice, Content, ContentPart, DEFAULT_CHAT_MODEL,
    DEFAULT_EMBEDDING_MODEL, FinishReason, FunctionCall, FunctionDef, ImageUrl, Message,
    PromptTokensDetails, ResponseMessage, Role, TemplateKwargs, Tool, ToolCall, Usage,
};
