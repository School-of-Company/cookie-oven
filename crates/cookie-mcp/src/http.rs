//! `--http ADDR`: the draft tools over REST for the startup web button (#114).
//!
//!   POST /draft/<kind>   Authorization: Bearer <COOKIE_DRAFT_TOKEN>   body {"project": "..."}
//!
//! `<kind>` names a `draft_<kind>` tool (`todos` today). Only draft tools are reachable; the
//! record tools and `propose_todo` are not. Requests run one at a time on the caller's thread,
//! which owns the DB and the drafter; hyper only parses HTTP. stderr gets method, path and
//! status, never bodies.

use std::sync::mpsc;

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::sync::oneshot;

const MAX_BODY: usize = 4 * 1024;
const MIN_TOKEN: usize = 32;

/// One tool call handed to the owning thread: tool name, arguments, where to send the result.
pub type Job = (String, Value, oneshot::Sender<Result<Value>>);

/// `COOKIE_DRAFT_TOKEN`, at least 32 characters. The HTTP mode does not start without it.
pub fn token_from_env() -> Result<String> {
    let t = std::env::var("COOKIE_DRAFT_TOKEN").context("COOKIE_DRAFT_TOKEN is not set")?;
    if t.trim().len() < MIN_TOKEN {
        bail!("COOKIE_DRAFT_TOKEN is shorter than {MIN_TOKEN} characters");
    }
    Ok(t.trim().to_owned())
}

/// Starts the listener on its own thread. Jobs arrive on the returned receiver.
pub fn spawn(addr: String, token: String) -> Result<mpsc::Receiver<Job>> {
    let (tx, rx) = mpsc::channel::<Job>();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let listener = rt
        .block_on(tokio::net::TcpListener::bind(&addr))
        .with_context(|| format!("bind {addr}"))?;
    eprintln!("cookie-mcp http listening on {addr}");
    std::thread::spawn(move || {
        rt.block_on(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    continue;
                };
                let (tx, token) = (tx.clone(), token.clone());
                tokio::spawn(async move {
                    let svc = service_fn(move |req| {
                        let (tx, token) = (tx.clone(), token.clone());
                        async move { Ok::<_, std::convert::Infallible>(serve(req, &token, &tx).await) }
                    });
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });
    });
    Ok(rx)
}

async fn serve(
    req: Request<Incoming>,
    token: &str,
    tx: &mpsc::Sender<Job>,
) -> Response<Full<Bytes>> {
    let (method, path) = (req.method().clone(), req.uri().path().to_owned());
    let auth = req
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let resp = match route(&method, &path, auth.as_deref(), token) {
        Err((status, msg)) => reply(status, json!({"error": msg})),
        Ok(tool) => match Limited::new(req.into_body(), MAX_BODY).collect().await {
            Err(_) => reply(
                StatusCode::PAYLOAD_TOO_LARGE,
                json!({"error": "body too large"}),
            ),
            Ok(body) => match serde_json::from_slice::<Value>(&body.to_bytes()) {
                Ok(args) if args.is_object() => run(tx, tool, args).await,
                _ => reply(
                    StatusCode::BAD_REQUEST,
                    json!({"error": "body must be a JSON object"}),
                ),
            },
        },
    };
    eprintln!("http {method} {path} {}", resp.status().as_u16());
    resp
}

/// Checks method, path and token. `Ok` is the tool name.
fn route(
    method: &Method,
    path: &str,
    auth: Option<&str>,
    token: &str,
) -> Result<String, (StatusCode, &'static str)> {
    let Some(kind) = path.strip_prefix("/draft/") else {
        return Err((StatusCode::NOT_FOUND, "not found"));
    };
    if !auth
        .and_then(|a| a.strip_prefix("Bearer "))
        .is_some_and(|given| same(given.as_bytes(), token.as_bytes()))
    {
        return Err((StatusCode::UNAUTHORIZED, "bad or missing token"));
    }
    if method != Method::POST {
        return Err((StatusCode::METHOD_NOT_ALLOWED, "use POST"));
    }
    if kind.is_empty() || !kind.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') {
        return Err((StatusCode::NOT_FOUND, "unknown draft kind"));
    }
    Ok(format!("draft_{kind}"))
}

async fn run(tx: &mpsc::Sender<Job>, tool: String, args: Value) -> Response<Full<Bytes>> {
    let (done, wait) = oneshot::channel();
    if tx.send((tool, args, done)).is_err() {
        return reply(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"error": "shutting down"}),
        );
    }
    match wait.await {
        Ok(Ok(v)) => reply(StatusCode::OK, v),
        Ok(Err(e)) => {
            let msg = format!("{e:#}");
            // `call_tool` says "unknown tool" for kinds that do not exist or are switched off.
            let status = if msg.starts_with("unknown tool") {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::UNPROCESSABLE_ENTITY
            };
            reply(status, json!({"error": msg}))
        }
        Err(_) => reply(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error": "no result"}),
        ),
    }
}

fn reply(status: StatusCode, body: Value) -> Response<Full<Bytes>> {
    let mut r = Response::new(Full::new(Bytes::from(body.to_string())));
    *r.status_mut() = status;
    r.headers_mut()
        .insert("content-type", "application/json".parse().unwrap());
    r
}

/// Constant-time equality, so response timing does not leak how much of the token matched.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: &str = "0123456789abcdef0123456789abcdef";

    fn status(r: Result<String, (StatusCode, &'static str)>) -> Result<String, u16> {
        r.map_err(|(s, _)| s.as_u16())
    }

    #[test]
    fn routes_only_authorized_draft_posts() {
        let ok = format!("Bearer {T}");
        let post = &Method::POST;
        assert_eq!(
            status(route(post, "/draft/todos", Some(&ok), T)),
            Ok("draft_todos".into())
        );
        assert_eq!(status(route(post, "/draft/todos", None, T)), Err(401));
        assert_eq!(
            status(route(post, "/draft/todos", Some("Bearer x"), T)),
            Err(401)
        );
        assert_eq!(status(route(post, "/draft/todos", Some(T), T)), Err(401));
        assert_eq!(
            status(route(&Method::GET, "/draft/todos", Some(&ok), T)),
            Err(405)
        );
        assert_eq!(
            status(route(post, "/tools/get_record", Some(&ok), T)),
            Err(404)
        );
        assert_eq!(status(route(post, "/draft/../x", Some(&ok), T)), Err(404));
        assert_eq!(status(route(post, "/draft/", Some(&ok), T)), Err(404));
    }

    #[test]
    fn token_compare() {
        assert!(same(b"abc", b"abc"));
        assert!(!same(b"abc", b"abd"));
        assert!(!same(b"abc", b"ab"));
    }
}
