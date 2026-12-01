//! The single path for every LLM call to the school AI Hub (OpenAI Chat Completions compatible).
//!
//! [`LlmClient`] serializes requests per key (one chat, two embedding requests at a time, also
//! across processes through lock files), retries 502/503 with exponential backoff, classifies
//! errors, and reports usage and the remaining-credit header. HTTP sits behind [`Transport`].
//! Prompt and response text never appear in errors or `Debug` output.

mod config;
pub mod credits;
mod error;
mod transport;
mod types;

use std::fs::{File, OpenOptions, TryLockError};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::sync::{Semaphore, SemaphorePermit};

pub use config::{
    ApiKey, ClientConfig, ConfigError, DEFAULT_BASE_URL, ENV_API_KEY, ENV_BASE_URL, ENV_LOCK_DIR,
    ENV_MAX_RETRIES,
};
pub use credits::Credits;
pub use error::{LlmError, ToolArgsError, TransportErrorKind};
pub use transport::{HttpResponse, REMAINING_CREDITS_HEADER, ReqwestTransport, Transport};
pub use types::{
    ChatOutcome, ChatRequest, ChatResponse, Choice, Content, ContentPart, DEFAULT_CHAT_MODEL,
    DEFAULT_EMBEDDING_MODEL, FinishReason, FunctionCall, FunctionDef, ImageUrl, Message,
    PromptTokensDetails, ResponseMessage, Role, TemplateKwargs, Tool, ToolCall, Usage,
};

use types::{EmbeddingRequest, EmbeddingResponse};

/// Chat completions allowed at once per key.
const CHAT_CONCURRENCY: usize = 1;
/// Embedding requests allowed at once per key.
const EMBED_CONCURRENCY: usize = 2;

/// Anything that can answer a chat request. [`LlmClient`] is the real one; budget layers and
/// tests depend on this trait.
pub trait ChatApi {
    fn chat(&self, req: &ChatRequest)
    -> impl Future<Output = Result<ChatOutcome, LlmError>> + Send;
}

pub struct LlmClient<T> {
    transport: T,
    key: ApiKey,
    config: ClientConfig,
    chat_gate: Gate,
    embed_gate: Gate,
}

impl<T: Transport> LlmClient<T> {
    /// Creates the lock directory and logs its path.
    pub fn new(transport: T, key: ApiKey, config: ClientConfig) -> Result<Self, LlmError> {
        let lock_files = |prefix: &str, n: usize| -> Vec<PathBuf> {
            (0..n)
                .map(|i| config.lock_dir.join(format!("{prefix}-{i}.lock")))
                .collect()
        };
        std::fs::create_dir_all(&config.lock_dir).map_err(|e| LlmError::Lock(e.kind()))?;
        tracing::info!(lock_dir = %config.lock_dir.display(), "LLM request lock directory");
        Ok(Self {
            chat_gate: Gate::new(lock_files("chat", CHAT_CONCURRENCY)),
            embed_gate: Gate::new(lock_files("embed", EMBED_CONCURRENCY)),
            transport,
            key,
            config,
        })
    }

    /// `POST /v1/chat/completions` (non-streaming).
    pub async fn chat(&self, req: &ChatRequest) -> Result<ChatOutcome, LlmError> {
        let (resp, attempts) = self
            .post(&self.chat_gate, "/v1/chat/completions", req)
            .await?;
        Ok(ChatOutcome {
            response: decode(&resp.body)?,
            remaining_credits: resp.remaining_credits.as_deref().and_then(parse_remaining),
            attempts,
        })
    }

    /// `POST /v1/embeddings` with [`DEFAULT_EMBEDDING_MODEL`]. One vector per input, in input
    /// order.
    pub async fn embed(&self, inputs: &[String]) -> Result<Vec<Vec<f32>>, LlmError> {
        let req = EmbeddingRequest {
            model: DEFAULT_EMBEDDING_MODEL,
            input: inputs,
        };
        let (resp, _) = self.post(&self.embed_gate, "/v1/embeddings", &req).await?;
        let resp: EmbeddingResponse = decode(&resp.body)?;
        let mut out: Vec<Option<Vec<f32>>> = vec![None; inputs.len()];
        for d in resp.data {
            let slot = out.get_mut(d.index).ok_or(LlmError::Decode)?;
            *slot = Some(d.embedding);
        }
        out.into_iter().map(|v| v.ok_or(LlmError::Decode)).collect()
    }

    /// Holds the gate for the whole exchange, retries included.
    async fn post(
        &self,
        gate: &Gate,
        path: &str,
        body: &impl Serialize,
    ) -> Result<(HttpResponse, u32), LlmError> {
        let body = serde_json::to_vec(body).map_err(|_| LlmError::BadRequest)?;
        let url = format!("{}{path}", self.config.base_url);
        let _guard = gate.acquire(&self.transport, &self.config).await?;

        let mut attempts = 0;
        let mut delay = self.config.backoff_base;
        loop {
            attempts += 1;
            let result = match self
                .transport
                .post_json(&url, &self.key, body.clone())
                .await
            {
                Ok(r) if (200..300).contains(&r.status) => return Ok((r, attempts)),
                Ok(r) => LlmError::from_status(r.status, &r.body),
                Err(kind) => LlmError::Transport(kind),
            };
            if !result.is_retryable() || attempts > self.config.max_retries {
                return Err(result);
            }
            self.transport.sleep(delay).await;
            delay = delay.saturating_mul(2);
        }
    }
}

impl<T: Transport> ChatApi for LlmClient<T> {
    fn chat(
        &self,
        req: &ChatRequest,
    ) -> impl Future<Output = Result<ChatOutcome, LlmError>> + Send {
        LlmClient::chat(self, req)
    }
}

/// Parses the remaining-credit header. A header that is present but not a number is logged
/// and treated as absent. The value is logged because the header is numeric when it is sent.
fn parse_remaining(raw: &str) -> Option<Credits> {
    let parsed = Credits::parse_decimal(raw);
    if parsed.is_none() {
        tracing::warn!(
            header = REMAINING_CREDITS_HEADER,
            value = raw,
            "remaining credit header is not a number; balance check skipped"
        );
    }
    parsed
}

fn decode<R: DeserializeOwned>(body: &[u8]) -> Result<R, LlmError> {
    serde_json::from_slice(body).map_err(|_| LlmError::Decode)
}

/// Limits concurrent requests: a semaphore inside this process, then one of `lock_files`
/// (exclusive OS file lock) across processes.
struct Gate {
    permits: Semaphore,
    lock_files: Vec<PathBuf>,
}

struct GateGuard<'a> {
    _permit: SemaphorePermit<'a>,
    /// Closing the file releases its lock.
    _file: Option<File>,
}

impl Gate {
    fn new(lock_files: Vec<PathBuf>) -> Self {
        let n = lock_files.len().max(1);
        Self {
            permits: Semaphore::new(n),
            lock_files,
        }
    }

    async fn acquire(
        &self,
        transport: &impl Transport,
        config: &ClientConfig,
    ) -> Result<GateGuard<'_>, LlmError> {
        let permit = self
            .permits
            .acquire()
            .await
            .map_err(|_| LlmError::Lock(std::io::ErrorKind::Other))?;
        if self.lock_files.is_empty() {
            return Ok(GateGuard {
                _permit: permit,
                _file: None,
            });
        }
        let mut waited = Duration::ZERO;
        loop {
            for path in &self.lock_files {
                if let Some(file) = try_lock(path)? {
                    return Ok(GateGuard {
                        _permit: permit,
                        _file: Some(file),
                    });
                }
            }
            if waited >= config.lock_timeout {
                return Err(LlmError::LockTimeout);
            }
            transport.sleep(config.lock_poll).await;
            waited += config.lock_poll;
        }
    }
}

fn try_lock(path: &Path) -> Result<Option<File>, LlmError> {
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(path)
        .map_err(|e| LlmError::Lock(e.kind()))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(LlmError::Lock(e.kind())),
    }
}

#[cfg(test)]
mod tests;
