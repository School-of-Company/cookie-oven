//! HTTP behind a trait, so tests use a fake and never touch the network.

use std::future::Future;
use std::time::Duration;

use crate::config::ApiKey;
use crate::error::TransportErrorKind;

/// Response header with the key's remaining credits.
pub const REMAINING_CREDITS_HEADER: &str = "x-ratelimit-remaining-credits";

#[derive(Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    /// Raw value of [`REMAINING_CREDITS_HEADER`], if present.
    pub remaining_credits: Option<String>,
    pub body: Vec<u8>,
}

/// One JSON POST with bearer auth, plus the async sleep used between retries and lock polls.
/// Implementations must not log the body or the key.
pub trait Transport: Send + Sync {
    fn post_json(
        &self,
        url: &str,
        key: &ApiKey,
        body: Vec<u8>,
    ) -> impl Future<Output = Result<HttpResponse, TransportErrorKind>> + Send;

    fn sleep(&self, duration: Duration) -> impl Future<Output = ()> + Send;
}

/// The real transport (reqwest + rustls, tokio timer). Not exercised by tests.
pub struct ReqwestTransport {
    http: reqwest::Client,
    /// `LLM_PRIORITY=batch`: the local llm-proxy serves interactive callers first.
    batch: bool,
}

impl ReqwestTransport {
    /// `timeout` bounds one HTTP attempt, connect to last body byte.
    pub fn new(timeout: Duration) -> Result<Self, TransportErrorKind> {
        let http = reqwest::Client::builder()
            .timeout(timeout)
            .build()
            .map_err(|_| TransportErrorKind::Other)?;
        let batch = std::env::var("LLM_PRIORITY").is_ok_and(|v| v.trim() == "batch");
        Ok(Self { http, batch })
    }
}

/// Keeps only the class of the error. The URL, headers and body never leave this function.
/// TLS and DNS failures are reported as `Connect`.
fn kind(e: &reqwest::Error) -> TransportErrorKind {
    if e.is_timeout() {
        TransportErrorKind::Timeout
    } else if e.is_connect() {
        TransportErrorKind::Connect
    } else if e.is_body() || e.is_decode() {
        TransportErrorKind::Body
    } else if e.is_request() {
        TransportErrorKind::Request
    } else {
        TransportErrorKind::Other
    }
}

impl Transport for ReqwestTransport {
    async fn post_json(
        &self,
        url: &str,
        key: &ApiKey,
        body: Vec<u8>,
    ) -> Result<HttpResponse, TransportErrorKind> {
        let mut req = self
            .http
            .post(url)
            .bearer_auth(key.expose())
            .header(reqwest::header::CONTENT_TYPE, "application/json");
        if self.batch {
            req = req.header("x-cookie-priority", "batch");
        }
        let resp = req.body(body).send().await.map_err(|e| kind(&e))?;
        let status = resp.status().as_u16();
        // A header that is present but not ASCII becomes "", which the caller logs as unparseable.
        let remaining_credits = resp
            .headers()
            .get(REMAINING_CREDITS_HEADER)
            .map(|v| v.to_str().unwrap_or_default().to_owned());
        let body = resp.bytes().await.map_err(|e| kind(&e))?.to_vec();
        Ok(HttpResponse {
            status,
            remaining_credits,
            body,
        })
    }

    async fn sleep(&self, duration: Duration) {
        tokio::time::sleep(duration).await;
    }
}
