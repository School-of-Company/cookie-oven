//! Local queue in front of the school AI Hub (#76). Every LLM user on the host (Hermes, wiki
//! generator, `/질문`) calls this instead of the Hub, so one key serves all without breaking
//! the Hub's per-key limit (1 chat, 2 embedding requests at a time).
//!
//!   llm-proxy        listen on LLM_PROXY_ADDR (default 127.0.0.1:8090) until SIGTERM
//!
//! Env: LLM_API_KEY (the only copy of the key), LLM_BASE_URL (default the school Hub),
//! LLM_PROXY_ADDR, LLM_PROXY_BATCH_FLOOR (default 4000). A request with
//! `X-Cookie-Priority: batch` waits behind interactive ones, and is refused (429) once the key's
//! remaining credits for the day fall below the floor, so batch work never eats the credits
//! people need (#84). Logs carry method, path, status, times, token counts and remaining
//! credits, never bodies or the key.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tracing::{info, warn};

const DEFAULT_UPSTREAM: &str = "https://jeb.https.gsmsv.site";
const DEFAULT_ADDR: &str = "127.0.0.1:8090";
/// Longest wait for a slot before answering 503.
const MAX_WAIT: Duration = Duration::from_secs(600);
/// Largest request body accepted.
const MAX_BODY: usize = 20 * 1024 * 1024;
const DEFAULT_BATCH_FLOOR: f64 = 4000.0;
/// The Hub's daily quota resets at 00:00 KST.
const KST: i64 = 9 * 3600;

fn kst_day(unix: i64) -> i64 {
    (unix + KST).div_euclid(86_400)
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// The key's remaining credits as last reported by the Hub, for one KST day.
#[derive(Default)]
struct Left {
    day: i64,
    credits: Option<f64>,
}

impl Left {
    fn set(&mut self, day: i64, credits: f64) {
        *self = Left {
            day,
            credits: Some(credits),
        };
    }

    /// True when a batch call must wait for tomorrow. A value from an earlier day is stale.
    fn batch_blocked(&self, day: i64, floor: f64) -> bool {
        self.day == day && self.credits.is_some_and(|c| c < floor)
    }
}

/// `(prompt_tokens, completion_tokens)` of a non-streamed chat answer.
fn usage(body: &[u8]) -> Option<(u64, u64)> {
    let v: serde_json::Value = serde_json::from_slice(body).ok()?;
    let u = v.get("usage")?;
    Some((
        u.get("prompt_tokens")?.as_u64()?,
        u.get("completion_tokens")?.as_u64()?,
    ))
}

/// A counting slot pool where interactive waiters go before batch ones.
struct Slots {
    cap: usize,
    state: Mutex<(usize, usize)>, // (in use, interactive waiting)
    freed: Notify,
}

impl Slots {
    fn new(cap: usize) -> Self {
        Self {
            cap,
            state: Mutex::new((0, 0)),
            freed: Notify::new(),
        }
    }

    /// Takes a slot, held until the returned guard is dropped. A batch request also waits while
    /// any interactive request is waiting. Cancelling the future (client gone) leaks nothing.
    async fn take(&self, interactive: bool) -> Held<'_> {
        let mut waiting = Waiting {
            slots: self,
            active: interactive,
        };
        if interactive {
            self.state.lock().unwrap().1 += 1;
        }
        loop {
            let notified = self.freed.notified();
            {
                let mut s = self.state.lock().unwrap();
                if s.0 < self.cap && (interactive || s.1 == 0) {
                    s.0 += 1;
                    if interactive {
                        s.1 -= 1;
                        waiting.active = false;
                    }
                    return Held(self);
                }
            }
            notified.await;
        }
    }
}

/// A held slot. Dropping it gives the slot back, also when the request is cancelled mid-call
/// (a client that disconnects drops the handler future; an explicit give() would never run).
struct Held<'a>(&'a Slots);

impl Drop for Held<'_> {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().0 -= 1;
        self.0.freed.notify_waiters();
    }
}

/// An interactive waiter's mark; a cancelled wait removes it so batch requests are not blocked.
struct Waiting<'a> {
    slots: &'a Slots,
    active: bool,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        if self.active {
            self.slots.state.lock().unwrap().1 -= 1;
            self.slots.freed.notify_waiters();
        }
    }
}

/// Which pool a path uses: chat 1, embeddings 2, anything else none.
fn pool(path: &str) -> Option<usize> {
    if path.ends_with("/chat/completions") {
        Some(0)
    } else if path.ends_with("/embeddings") {
        Some(1)
    } else {
        None
    }
}

struct Proxy {
    http: reqwest::Client,
    upstream: String,
    key: String,
    pools: [Slots; 2],
    left: Mutex<Left>,
    batch_floor: f64,
}

fn error(status: StatusCode, msg: &str) -> Response<Full<Bytes>> {
    let body = format!(r#"{{"error":{{"message":"{msg}","type":"llm_proxy"}}}}"#);
    let mut r = Response::new(Full::new(Bytes::from(body)));
    *r.status_mut() = status;
    r.headers_mut()
        .insert("content-type", "application/json".parse().unwrap());
    r
}

impl Proxy {
    async fn handle(&self, req: Request<Incoming>) -> Response<Full<Bytes>> {
        let started = Instant::now();
        let method = req.method().clone();
        let path = req.uri().path().to_owned();
        let query = req
            .uri()
            .query()
            .map(|q| format!("?{q}"))
            .unwrap_or_default();
        if !path.starts_with("/v1/") {
            return error(StatusCode::NOT_FOUND, "only /v1/ is proxied");
        }
        let interactive = req
            .headers()
            .get("x-cookie-priority")
            .is_none_or(|v| v != "batch");
        if !interactive
            && self
                .left
                .lock()
                .unwrap()
                .batch_blocked(kst_day(unix_now()), self.batch_floor)
        {
            warn!(%path, "batch refused: remaining credits below LLM_PROXY_BATCH_FLOOR");
            return error(
                StatusCode::TOO_MANY_REQUESTS,
                "batch budget used up for today (llm-proxy floor)",
            );
        }
        let content_type = req.headers().get("content-type").cloned();
        let body = match http_body_util::Limited::new(req.into_body(), MAX_BODY)
            .collect()
            .await
        {
            Ok(b) => b.to_bytes(),
            Err(_) => return error(StatusCode::PAYLOAD_TOO_LARGE, "request body too large"),
        };

        let held = match pool(&path).map(|i| &self.pools[i]) {
            Some(s) => match tokio::time::timeout(MAX_WAIT, s.take(interactive)).await {
                Ok(h) => Some(h),
                Err(_) => {
                    warn!(%path, interactive, "queue wait timed out");
                    return error(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "llm-proxy queue wait timed out",
                    );
                }
            },
            None => None,
        };
        let waited = started.elapsed();
        let mut up = self
            .http
            .request(method.clone(), format!("{}{path}{query}", self.upstream))
            .bearer_auth(&self.key)
            .body(body);
        if let Some(ct) = content_type {
            up = up.header("content-type", ct);
        }
        // The whole upstream answer is read before the slot is given back, so the Hub never
        // sees two calls at once. Streaming replies arrive in one piece.
        let result = match up.send().await {
            Ok(resp) => {
                let status = resp.status();
                let headers = resp.headers().clone();
                match resp.bytes().await {
                    Ok(b) => Ok((status, headers, b)),
                    Err(e) => Err(e),
                }
            }
            Err(e) => Err(e),
        };
        drop(held);
        match result {
            Ok((status, headers, b)) => {
                if status == StatusCode::UNAUTHORIZED {
                    warn!("upstream refused the key (401): expired or wrong LLM_API_KEY");
                }
                let left = headers
                    .get("x-ratelimit-remaining-credits")
                    .and_then(|v| v.to_str().ok()?.trim().parse::<f64>().ok());
                if let Some(c) = left {
                    self.left.lock().unwrap().set(kst_day(unix_now()), c);
                }
                let (tokens_in, tokens_out) = usage(&b).unwrap_or_default();
                info!(
                    %method, %path, status = status.as_u16(), interactive,
                    tokens_in, tokens_out, credits_left = left.unwrap_or(-1.0),
                    wait_ms = waited.as_millis() as u64,
                    total_ms = started.elapsed().as_millis() as u64,
                    "proxied"
                );
                let mut r = Response::new(Full::new(b));
                *r.status_mut() = status;
                for name in [
                    "content-type",
                    "x-ratelimit-remaining-credits",
                    "retry-after",
                ] {
                    if let Some(v) = headers.get(name) {
                        r.headers_mut().insert(name, v.clone());
                    }
                }
                r
            }
            Err(e) => {
                warn!(%path, error = %e.without_url(), "upstream failed");
                error(StatusCode::BAD_GATEWAY, "upstream request failed")
            }
        }
    }
}

fn settings() -> Result<(String, String, String, f64)> {
    let get = |k: &str| {
        std::env::var(k)
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
    };
    let key = get("LLM_API_KEY").context("missing or empty environment variable: LLM_API_KEY")?;
    let upstream = get("LLM_BASE_URL")
        .unwrap_or_else(|| DEFAULT_UPSTREAM.to_owned())
        .trim_end_matches('/')
        .to_owned();
    if !upstream.starts_with("https://") {
        bail!("LLM_BASE_URL must start with https://");
    }
    let addr = get("LLM_PROXY_ADDR").unwrap_or_else(|| DEFAULT_ADDR.to_owned());
    // Never listen beyond loopback: anyone who can reach the port spends the key.
    if !(addr.starts_with("127.") || addr.starts_with("[::1]") || addr.starts_with("localhost:")) {
        bail!("LLM_PROXY_ADDR must be a loopback address");
    }
    let floor = match get("LLM_PROXY_BATCH_FLOOR") {
        Some(v) => v
            .parse()
            .context("LLM_PROXY_BATCH_FLOOR must be a number")?,
        None => DEFAULT_BATCH_FLOOR,
    };
    Ok((key, upstream, addr, floor))
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let (key, upstream, addr, batch_floor) = settings()?;
    let proxy = Arc::new(Proxy {
        http: reqwest::Client::builder()
            .timeout(Duration::from_secs(600))
            .build()?,
        upstream,
        key,
        pools: [Slots::new(1), Slots::new(2)],
        left: Mutex::new(Left::default()),
        batch_floor,
    });
    let listener = TcpListener::bind(&addr).await.context("bind")?;
    info!(%addr, "llm-proxy listening");
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    loop {
        let (stream, _) = tokio::select! {
            r = listener.accept() => r?,
            _ = term.recv() => { info!("shutdown"); return Ok(()); }
            _ = tokio::signal::ctrl_c() => { info!("shutdown"); return Ok(()); }
        };
        let proxy = proxy.clone();
        tokio::spawn(async move {
            let svc = service_fn(move |req| {
                let proxy = proxy.clone();
                async move { Ok::<_, std::convert::Infallible>(proxy.handle(req).await) }
            });
            if let Err(e) = http1::Builder::new()
                .serve_connection(TokioIo::new(stream), svc)
                .await
            {
                warn!(error = %e, "connection error");
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pools_by_path() {
        assert_eq!(pool("/v1/chat/completions"), Some(0));
        assert_eq!(pool("/v1/embeddings"), Some(1));
        assert_eq!(pool("/v1/models"), None);
    }

    #[test]
    fn batch_floor_holds_only_for_today() {
        let mut l = Left::default();
        assert!(!l.batch_blocked(10, 4000.0)); // unknown: allow
        l.set(10, 3999.0);
        assert!(l.batch_blocked(10, 4000.0));
        assert!(!l.batch_blocked(11, 4000.0)); // quota reset at KST midnight
        l.set(10, 4000.0);
        assert!(!l.batch_blocked(10, 4000.0));
        // 2026-12-08 15:00 UTC is 2026-12-09 00:00 KST.
        assert_eq!(kst_day(1_796_742_000) - kst_day(1_796_741_999), 1);
    }

    #[test]
    fn usage_from_body() {
        let b = br#"{"choices":[],"usage":{"prompt_tokens":12,"completion_tokens":3}}"#;
        assert_eq!(usage(b), Some((12, 3)));
        assert_eq!(usage(b"data: {}"), None);
    }

    #[tokio::test]
    async fn interactive_goes_before_waiting_batch() {
        let s = Arc::new(Slots::new(1));
        let first = s.take(true).await; // busy
        let order = Arc::new(Mutex::new(Vec::new()));
        let batch = {
            let (s, o) = (s.clone(), order.clone());
            tokio::spawn(async move {
                let _h = s.take(false).await;
                o.lock().unwrap().push("batch");
            })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        let inter = {
            let (s, o) = (s.clone(), order.clone());
            tokio::spawn(async move {
                let _h = s.take(true).await;
                o.lock().unwrap().push("interactive");
            })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        drop(first); // free the first slot
        batch.await.unwrap();
        inter.await.unwrap();
        assert_eq!(*order.lock().unwrap(), ["interactive", "batch"]);
    }

    #[tokio::test]
    async fn cap_is_respected() {
        let s = Slots::new(2);
        let a = s.take(true).await;
        let _b = s.take(false).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(50), s.take(true))
                .await
                .is_err()
        );
        drop(a);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), s.take(true))
                .await
                .is_ok()
        );
    }

    /// The bug seen on 2026-12-08: a request cancelled while holding or waiting for a slot
    /// must not leave the pool busy or block batch requests forever.
    #[tokio::test]
    async fn cancelled_requests_leak_nothing() {
        let s = Arc::new(Slots::new(1));
        // Cancelled while holding the slot (client disconnected mid-call).
        let holder = {
            let s = s.clone();
            tokio::spawn(async move {
                let _h = s.take(true).await;
                tokio::time::sleep(Duration::from_secs(60)).await;
            })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        // Cancelled while waiting as interactive.
        let waiter = {
            let s = s.clone();
            tokio::spawn(async move {
                let _h = s.take(true).await;
            })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        holder.abort();
        waiter.abort();
        let _ = (holder.await, waiter.await);
        // A batch request now gets the slot at once.
        assert!(
            tokio::time::timeout(Duration::from_millis(100), s.take(false))
                .await
                .is_ok()
        );
    }
}
