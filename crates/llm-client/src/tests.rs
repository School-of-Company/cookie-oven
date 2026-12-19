use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde::Deserialize;
use serde_json::{Value, json};

use super::*;
use crate::credits::credits_for;

const KEY: &str = "test-key-not-real";

/// Scripted transport. Records URLs, bodies and sleeps; never opens a socket.
#[derive(Default)]
struct FakeTransport {
    replies: Mutex<VecDeque<Result<HttpResponse, TransportErrorKind>>>,
    requests: Mutex<Vec<(String, String, Value)>>,
    sleeps: Mutex<Vec<Duration>>,
    in_flight: AtomicUsize,
    max_in_flight: AtomicUsize,
}

impl FakeTransport {
    fn with(replies: Vec<Result<HttpResponse, TransportErrorKind>>) -> Self {
        Self {
            replies: Mutex::new(replies.into()),
            ..Self::default()
        }
    }
}

impl Transport for FakeTransport {
    async fn post_json(
        &self,
        url: &str,
        key: &ApiKey,
        body: Vec<u8>,
    ) -> Result<HttpResponse, TransportErrorKind> {
        let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_in_flight.fetch_max(now, Ordering::SeqCst);
        tokio::task::yield_now().await;
        self.requests.lock().unwrap().push((
            url.to_owned(),
            key.expose().to_owned(),
            serde_json::from_slice(&body).unwrap(),
        ));
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        self.replies
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected request")
    }

    async fn sleep(&self, duration: Duration) {
        self.sleeps.lock().unwrap().push(duration);
    }
}

fn reply(
    status: u16,
    body: Value,
    remaining: Option<&str>,
) -> Result<HttpResponse, TransportErrorKind> {
    Ok(HttpResponse {
        status,
        remaining_credits: remaining.map(str::to_owned),
        body: serde_json::to_vec(&body).unwrap(),
    })
}

fn error_reply(status: u16, code: &str) -> Result<HttpResponse, TransportErrorKind> {
    reply(
        status,
        json!({"error": {"message": "SECRET-ERROR-BODY", "type": code, "code": code}}),
        None,
    )
}

/// A response in the AI Hub format: tool call, thinking text, cached tokens.
fn chat_reply() -> Result<HttpResponse, TransportErrorKind> {
    reply(
        200,
        json!({
            "id": "chatcmpl-1",
            "object": "chat.completion",
            "model": "flash-next",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": "ANSWER-TEXT",
                    "reasoning_content": "THINKING-TEXT",
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {"name": "save_todo", "arguments": "{\"title\":\"PR 리뷰\",\"due\":3}"}
                    }]
                },
                "finish_reason": "tool_calls"
            }],
            "usage": {
                "prompt_tokens": 1000,
                "completion_tokens": 100,
                "total_tokens": 1100,
                "prompt_tokens_details": {"cached_tokens": 400}
            }
        }),
        Some("9876.54321"),
    )
}

fn config(lock_dir: PathBuf) -> ClientConfig {
    ClientConfig {
        base_url: "https://hub.test".to_owned(),
        lock_dir,
        max_retries: 2,
        backoff_base: Duration::from_secs(1),
        lock_timeout: Duration::from_secs(1),
        lock_poll: Duration::from_millis(250),
    }
}

static NEXT_CLIENT: AtomicUsize = AtomicUsize::new(0);

/// A client with its own lock directory, so tests never share lock files.
fn client(t: FakeTransport) -> LlmClient<FakeTransport> {
    let n = NEXT_CLIENT.fetch_add(1, Ordering::SeqCst);
    let key = ApiKey::from_lookup(|_| Some(KEY.to_owned())).unwrap();
    LlmClient::new(t, key, config(temp_lock_dir(&format!("client-{n}")))).unwrap()
}

fn request() -> ChatRequest {
    let mut req = ChatRequest::new(vec![
        Message::system("SYSTEM-TEXT"),
        Message::user_parts(vec![
            ContentPart::text("PROMPT-TEXT"),
            ContentPart::image_data_url("data:image/png;base64,AAAA"),
        ]),
    ]);
    req.max_tokens = Some(256);
    req.tools = vec![Tool::function(
        "save_todo",
        "Save a todo",
        json!({"type": "object", "properties": {"title": {"type": "string"}}}),
    )];
    req
}

fn temp_lock_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("llm-client-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// Builds a config from `(key, value)` pairs. Unknown keys are absent.
fn env_config(pairs: &[(&str, &str)]) -> Result<ClientConfig, ConfigError> {
    ClientConfig::from_lookup(|k| {
        pairs
            .iter()
            .find(|(key, _)| *key == k)
            .map(|(_, v)| (*v).to_owned())
    })
}

fn absolute_dir() -> String {
    std::env::temp_dir().join("llm-locks").display().to_string()
}

#[test]
fn lock_dir_is_required_and_must_be_absolute() {
    assert_eq!(env_config(&[]), Err(ConfigError::Missing(ENV_LOCK_DIR)));
    let abs = absolute_dir();
    assert_eq!(
        env_config(&[(ENV_LOCK_DIR, abs.as_str())])
            .unwrap()
            .lock_dir,
        PathBuf::from(&abs)
    );
    let err = env_config(&[(ENV_LOCK_DIR, "data/llm-locks")]).unwrap_err();
    assert_eq!(
        err,
        ConfigError::Invalid {
            key: ENV_LOCK_DIR,
            entry: "data/llm-locks".to_owned()
        }
    );
}

#[test]
fn base_url_must_be_https_unless_loopback() {
    let lock = (ENV_LOCK_DIR, absolute_dir());
    let with_url = |url: &str| env_config(&[(ENV_BASE_URL, url), (lock.0, lock.1.as_str())]);

    assert!(with_url("https://hub.example").is_ok());
    assert!(with_url("http://localhost:8080").is_ok());
    assert!(with_url("http://127.0.0.1:8080").is_ok());
    assert!(with_url("http://[::1]:8080").is_ok());
    for bad in [
        "http://hub.example",
        "http://localhost.example.com",
        "ftp://hub.example",
    ] {
        assert!(
            matches!(
                with_url(bad),
                Err(ConfigError::Invalid {
                    key: ENV_BASE_URL,
                    ..
                })
            ),
            "{bad} must be rejected"
        );
    }
}

#[tokio::test]
async fn chat_request_uses_api_format_with_thinking_off() {
    let c = client(FakeTransport::with(vec![chat_reply()]));

    c.chat(&request()).await.unwrap();

    let reqs = c.transport.requests.lock().unwrap();
    let (url, key, body) = &reqs[0];
    assert_eq!(url, "https://hub.test/v1/chat/completions");
    assert_eq!(key, KEY);
    assert_eq!(body["model"], "flash-next");
    assert_eq!(
        body["chat_template_kwargs"],
        json!({"enable_thinking": false})
    );
    assert_eq!(body["max_tokens"], 256);
    assert_eq!(
        (body["top_k"].clone(), body["temperature"].clone()),
        (json!(20), json!(1.0))
    );
    assert_eq!(
        body["messages"][0],
        json!({"role": "system", "content": "SYSTEM-TEXT"})
    );
    assert_eq!(
        body["messages"][1]["content"][1],
        json!({"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}})
    );
    assert_eq!(body["tools"][0]["type"], "function");
    assert_eq!(body["tools"][0]["function"]["name"], "save_todo");
    for unsupported in ["response_format", "stream", "n", "frequency_penalty"] {
        assert!(
            body.get(unsupported).is_none(),
            "{unsupported} must not be sent"
        );
    }
}

#[tokio::test]
async fn chat_response_is_decoded_with_usage_tool_calls_and_remaining_credits() {
    let c = client(FakeTransport::with(vec![chat_reply()]));

    let out = c.chat(&request()).await.unwrap();

    let choice = out.response.first().unwrap();
    assert_eq!(choice.finish_reason, Some(FinishReason::ToolCalls));
    assert_eq!(choice.message.content.as_deref(), Some("ANSWER-TEXT"));
    assert_eq!(
        choice.message.reasoning_content.as_deref(),
        Some("THINKING-TEXT")
    );
    let usage = out.response.usage;
    assert_eq!(
        (usage.new_input_tokens(), usage.cached_tokens()),
        (600, 400)
    );
    assert_eq!(out.remaining_credits, Some(Credits(98_765_432)));
    assert_eq!(out.attempts, 1);

    #[derive(Deserialize, Debug, PartialEq)]
    struct Todo {
        title: String,
        due: u32,
    }
    let todo: Todo = out
        .response
        .tool_call("save_todo")
        .unwrap()
        .parse_arguments()
        .unwrap();
    assert_eq!(
        todo,
        Todo {
            title: "PR 리뷰".to_owned(),
            due: 3
        }
    );
}

#[test]
fn credits_follow_the_price_table() {
    // 600 new * 0.001 + 400 cached * 0.0001 + 100 out * 0.03 + 1 image * 30 = 33.64
    assert_eq!(credits_for(600, 400, 100, 1), Credits(336_400));
    assert_eq!(credits_for(600, 400, 100, 1).to_string(), "33.6400");
    let usage = Usage {
        prompt_tokens: 1000,
        completion_tokens: 100,
        prompt_tokens_details: Some(PromptTokensDetails { cached_tokens: 400 }),
    };
    assert_eq!(usage.credits(1), Credits(336_400));
    assert_eq!(credits_for(1, 0, 0, 0), Credits(10));
}

#[test]
fn credit_header_values_parse_and_round_down() {
    assert_eq!(Credits::parse_decimal("10000"), Some(Credits(100_000_000)));
    assert_eq!(Credits::parse_decimal("0.00019"), Some(Credits(1)));
    assert_eq!(Credits::parse_decimal(" 12.5 "), Some(Credits(125_000)));
    for bad in ["", "-1", "1e3", "abc", ".5"] {
        assert_eq!(Credits::parse_decimal(bad), None, "{bad}");
    }
}

#[tokio::test]
async fn upstream_and_unavailable_are_retried_with_exponential_backoff() {
    let c = client(FakeTransport::with(vec![
        error_reply(502, "upstream_error"),
        error_reply(503, "service_unavailable"),
        chat_reply(),
    ]));

    let out = c.chat(&request()).await.unwrap();

    assert_eq!(out.attempts, 3);
    assert_eq!(
        *c.transport.sleeps.lock().unwrap(),
        [Duration::from_secs(1), Duration::from_secs(2)]
    );
}

#[tokio::test]
async fn retries_stop_after_the_limit() {
    let c = client(FakeTransport::with(vec![
        error_reply(502, "upstream_error"),
        error_reply(502, "upstream_error"),
        error_reply(502, "upstream_error"),
    ]));

    assert_eq!(c.chat(&request()).await.unwrap_err(), LlmError::Upstream);
    assert_eq!(c.transport.requests.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn other_errors_are_classified_and_not_retried() {
    for (status, code, expected) in [
        (429, "insufficient_quota", LlmError::QuotaExhausted),
        (429, "rate_limit_exceeded", LlmError::RateLimited),
        (401, "invalid_api_key", LlmError::Unauthorized),
        (400, "invalid_request", LlmError::BadRequest),
        (413, "too_large", LlmError::TooLarge),
        (422, "invalid_image", LlmError::Unprocessable),
        (500, "internal", LlmError::Status(500)),
    ] {
        let c = client(FakeTransport::with(vec![error_reply(status, code)]));
        let err = c.chat(&request()).await.unwrap_err();
        assert_eq!(err, expected, "{status} {code}");
        assert!(!err.to_string().contains("SECRET-ERROR-BODY"));
        assert_eq!(c.transport.requests.lock().unwrap().len(), 1);
        assert!(c.transport.sleeps.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn an_unparseable_or_missing_balance_header_gives_none() {
    for header in [Some("n/a"), Some(""), None] {
        let mut r = chat_reply().unwrap();
        r.remaining_credits = header.map(str::to_owned);
        let c = client(FakeTransport::with(vec![Ok(r)]));

        let out = c.chat(&request()).await.unwrap();

        assert_eq!(out.remaining_credits, None, "{header:?}");
    }
}

#[tokio::test]
async fn transport_errors_are_not_retried() {
    for kind in [
        TransportErrorKind::Connect,
        TransportErrorKind::Timeout,
        TransportErrorKind::Body,
        TransportErrorKind::Request,
        TransportErrorKind::Other,
    ] {
        let c = client(FakeTransport::with(vec![Err(kind)]));

        let err = c.chat(&request()).await.unwrap_err();

        assert_eq!(err, LlmError::Transport(kind));
        assert_eq!(c.transport.requests.lock().unwrap().len(), 1, "{kind:?}");
        assert!(c.transport.sleeps.lock().unwrap().is_empty(), "{kind:?}");
    }
}

#[test]
fn only_sent_or_read_transport_errors_may_have_charged() {
    assert!(!LlmError::Transport(TransportErrorKind::Connect).may_have_charged());
    assert!(!LlmError::Transport(TransportErrorKind::Request).may_have_charged());
    assert!(LlmError::Transport(TransportErrorKind::Body).may_have_charged());
    assert!(LlmError::Transport(TransportErrorKind::Timeout).may_have_charged());
}

#[tokio::test]
async fn service_unavailable_reports_unavailable_when_retries_run_out() {
    let c = client(FakeTransport::with(vec![
        error_reply(503, "service_unavailable"),
        error_reply(503, "service_unavailable"),
        error_reply(503, "service_unavailable"),
    ]));

    assert_eq!(c.chat(&request()).await.unwrap_err(), LlmError::Unavailable);
    assert_eq!(c.transport.requests.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn quota_is_recognized_from_type_alone() {
    let body = json!({"error": {"message": "SECRET-ERROR-BODY", "type": "insufficient_quota", "code": "other"}});
    let c = client(FakeTransport::with(vec![reply(429, body, None)]));

    assert_eq!(
        c.chat(&request()).await.unwrap_err(),
        LlmError::QuotaExhausted
    );
    assert_eq!(c.transport.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_429_without_a_readable_body_is_rate_limited() {
    let empty = Ok(HttpResponse {
        status: 429,
        remaining_credits: None,
        body: Vec::new(),
    });
    let c = client(FakeTransport::with(vec![empty]));

    assert_eq!(c.chat(&request()).await.unwrap_err(), LlmError::RateLimited);
    assert!(c.transport.sleeps.lock().unwrap().is_empty());
}

#[tokio::test]
async fn undecodable_body_is_a_decode_error_that_may_have_charged() {
    let c = client(FakeTransport::with(vec![reply(
        200,
        json!({"oops": 1}),
        None,
    )]));
    let err = c.chat(&request()).await.unwrap_err();
    assert_eq!(err, LlmError::Decode);
    assert!(err.may_have_charged());
    assert!(!LlmError::Upstream.may_have_charged());
}

#[test]
fn bad_tool_arguments_report_position_not_text() {
    let call = ToolCall {
        id: "c".to_owned(),
        kind: "function".to_owned(),
        function: FunctionCall {
            name: "f".to_owned(),
            arguments: "{\"due\": \"SECRET-ARG\"}".to_owned(),
        },
    };
    #[derive(Deserialize, Debug)]
    #[allow(dead_code)]
    struct Args {
        due: u32,
    }
    let err = call.parse_arguments::<Args>().unwrap_err();
    assert_eq!(err.category, "data");
    assert!(!err.to_string().contains("SECRET-ARG"));
    assert!(!format!("{call:?}").contains("SECRET-ARG"));
}

#[test]
fn message_debug_shows_sizes_not_text() {
    let msg = Message::user("SECRET-PROMPT");
    let dump = format!("{msg:?}");

    assert!(!dump.contains("SECRET-PROMPT"));
    assert!(dump.contains("Text(13 bytes)"), "{dump}");
    assert!(dump.starts_with("Message { role: User"), "{dump}");
}

#[tokio::test]
async fn debug_output_hides_prompt_and_response_text() {
    let c = client(FakeTransport::with(vec![chat_reply()]));
    let req = request();
    let out = c.chat(&req).await.unwrap();
    let key = ApiKey::from_lookup(|_| Some(KEY.to_owned())).unwrap();

    let dump = format!("{req:?} {out:?} {key:?}");
    for secret in [
        "SYSTEM-TEXT",
        "PROMPT-TEXT",
        "ANSWER-TEXT",
        "THINKING-TEXT",
        "PR 리뷰",
        KEY,
    ] {
        assert!(!dump.contains(secret), "{secret} leaked");
    }
}

#[tokio::test]
async fn concurrent_chats_in_one_process_run_one_at_a_time() {
    let c = client(FakeTransport::with(vec![chat_reply(), chat_reply()]));
    let req = request();

    let (a, b) = tokio::join!(c.chat(&req), c.chat(&req));

    assert!(a.is_ok() && b.is_ok());
    assert_eq!(c.transport.max_in_flight.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_lock_held_by_another_process_blocks_until_timeout() {
    let dir = temp_lock_dir("held");
    let key = ApiKey::from_lookup(|_| Some(KEY.to_owned())).unwrap();
    let c = LlmClient::new(
        FakeTransport::with(vec![chat_reply()]),
        key,
        config(dir.clone()),
    )
    .unwrap();
    // Another handle on the same file stands in for another process.
    let other = try_lock(&dir.join("chat-0.lock")).unwrap().unwrap();

    assert_eq!(c.chat(&request()).await.unwrap_err(), LlmError::LockTimeout);
    assert!(c.transport.requests.lock().unwrap().is_empty());
    assert_eq!(c.transport.sleeps.lock().unwrap().len(), 4);

    drop(other);
    c.chat(&request()).await.unwrap();
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn embeddings_come_back_in_input_order() {
    let c = client(FakeTransport::with(vec![reply(
        200,
        json!({
            "object": "list",
            "model": "embeddinggemma-2",
            "data": [
                {"object": "embedding", "index": 1, "embedding": [0.5, 0.25]},
                {"object": "embedding", "index": 0, "embedding": [1.0, 0.0]}
            ],
            "usage": {"prompt_tokens": 4, "total_tokens": 4}
        }),
        None,
    )]));

    let v = c.embed(&["a".to_owned(), "b".to_owned()]).await.unwrap();

    assert_eq!(v, vec![vec![1.0, 0.0], vec![0.5, 0.25]]);
    let reqs = c.transport.requests.lock().unwrap();
    assert_eq!(reqs[0].0, "https://hub.test/v1/embeddings");
    assert_eq!(
        reqs[0].2,
        json!({"model": "embeddinggemma-2", "input": ["a", "b"]})
    );
}

#[test]
fn transport_error_kinds_have_their_own_names() {
    let names = [
        (TransportErrorKind::Connect, "transport_connect"),
        (TransportErrorKind::Timeout, "transport_timeout"),
        (TransportErrorKind::Body, "transport_body"),
        (TransportErrorKind::Request, "transport_request"),
        (TransportErrorKind::Other, "transport_other"),
    ];
    for (kind, name) in names {
        assert_eq!(LlmError::Transport(kind).kind(), name, "{kind:?}");
    }
}
