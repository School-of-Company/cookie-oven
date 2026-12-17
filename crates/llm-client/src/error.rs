//! Error classes. No variant carries prompt, response or error-body text.

use serde::Deserialize;

/// Why the transport failed before an HTTP status arrived. Only the class is kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportErrorKind {
    /// Connection, TLS or DNS failure. The request was not sent.
    Connect,
    Timeout,
    /// Failure while sending or reading the body. The request may have been sent.
    Body,
    /// The request could not be built. Nothing was sent.
    Request,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LlmError {
    #[error("daily credit quota exhausted (429 insufficient_quota)")]
    QuotaExhausted,
    #[error("rate limited: more than one concurrent request for this key (429)")]
    RateLimited,
    #[error("upstream error (502); retries exhausted")]
    Upstream,
    #[error("service unavailable (503); retries exhausted")]
    Unavailable,
    #[error("API key invalid or expired (401)")]
    Unauthorized,
    #[error("bad request (400)")]
    BadRequest,
    #[error("request larger than 10 MB (413)")]
    TooLarge,
    #[error("unprocessable request (422)")]
    Unprocessable,
    #[error("unexpected HTTP status {0}")]
    Status(u16),
    #[error("transport error: {0:?}")]
    Transport(TransportErrorKind),
    #[error("response body could not be decoded")]
    Decode,
    #[error("timed out waiting for the per-key request lock")]
    LockTimeout,
    #[error("request lock file error: {0:?}")]
    Lock(std::io::ErrorKind),
}

impl LlmError {
    /// Stable snake_case name, for records and logs.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::QuotaExhausted => "quota_exhausted",
            Self::RateLimited => "rate_limited",
            Self::Upstream => "upstream",
            Self::Unavailable => "unavailable",
            Self::Unauthorized => "unauthorized",
            Self::BadRequest => "bad_request",
            Self::TooLarge => "too_large",
            Self::Unprocessable => "unprocessable",
            Self::Status(_) => "status",
            Self::Transport(TransportErrorKind::Connect) => "transport_connect",
            Self::Transport(TransportErrorKind::Timeout) => "transport_timeout",
            Self::Transport(TransportErrorKind::Body) => "transport_body",
            Self::Transport(TransportErrorKind::Request) => "transport_request",
            Self::Transport(TransportErrorKind::Other) => "transport_other",
            Self::Decode => "decode",
            Self::LockTimeout => "lock_timeout",
            Self::Lock(_) => "lock",
        }
    }

    /// 502 and 503 are retried with backoff. Nothing else is.
    pub fn is_retryable(&self) -> bool {
        matches!(self, Self::Upstream | Self::Unavailable)
    }

    /// True when the provider may have processed (and billed) the request although no usable
    /// answer came back: a decode failure after a 2xx, or a transport error mid-request.
    pub fn may_have_charged(&self) -> bool {
        matches!(
            self,
            Self::Decode
                | Self::Transport(
                    TransportErrorKind::Timeout
                        | TransportErrorKind::Body
                        | TransportErrorKind::Other
                )
        )
    }

    /// Maps a non-2xx status. Only the error `code`/`type` is read from the body.
    pub(crate) fn from_status(status: u16, body: &[u8]) -> Self {
        match status {
            400 => Self::BadRequest,
            401 => Self::Unauthorized,
            413 => Self::TooLarge,
            422 => Self::Unprocessable,
            429 => match quota_exhausted(body) {
                Some(true) => Self::QuotaExhausted,
                Some(false) => Self::RateLimited,
                None => {
                    // Only the status is logged: the body may hold account text.
                    tracing::warn!(
                        status,
                        "429 body could not be parsed; treated as rate limited"
                    );
                    Self::RateLimited
                }
            },
            502 => Self::Upstream,
            503 => Self::Unavailable,
            other => Self::Status(other),
        }
    }
}

/// `Some(true)` when either `code` or `type` is `insufficient_quota`. `None` when the body is
/// not the error envelope.
fn quota_exhausted(body: &[u8]) -> Option<bool> {
    #[derive(Deserialize)]
    struct Envelope {
        error: Detail,
    }
    #[derive(Deserialize)]
    struct Detail {
        code: Option<String>,
        #[serde(rename = "type")]
        kind: Option<String>,
    }
    let e: Envelope = serde_json::from_slice(body).ok()?;
    Some(
        [e.error.code, e.error.kind]
            .iter()
            .flatten()
            .any(|v| v == "insufficient_quota"),
    )
}

/// Tool-call arguments did not match the expected type. Holds position only, never the text.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("tool call arguments invalid ({category}) at line {line} column {column}")]
pub struct ToolArgsError {
    pub category: &'static str,
    pub line: usize,
    pub column: usize,
}

impl From<serde_json::Error> for ToolArgsError {
    fn from(e: serde_json::Error) -> Self {
        use serde_json::error::Category;
        Self {
            category: match e.classify() {
                Category::Io => "io",
                Category::Syntax => "syntax",
                Category::Data => "data",
                Category::Eof => "eof",
            },
            line: e.line(),
            column: e.column(),
        }
    }
}
