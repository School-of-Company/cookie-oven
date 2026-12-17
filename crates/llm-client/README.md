# llm-client

The single path for every LLM call to the school AI Hub. The API is OpenAI Chat Completions
compatible. Only non-streaming calls are supported.

## Use

```rust
use std::time::Duration;
use llm_client::{ApiKey, ChatRequest, ClientConfig, LlmClient, Message, ReqwestTransport};

let client = LlmClient::new(
    ReqwestTransport::new(Duration::from_secs(300))?,
    ApiKey::from_env()?,
    ClientConfig::from_env()?,
)?;
let mut req = ChatRequest::new(vec![Message::system("..."), Message::user("...")]);
req.max_tokens = Some(1024);
let out = client.chat(&req).await?;
// out.response.usage, out.remaining_credits, out.response.first()
```

- `ChatRequest::new` sets model `flash-next`, `temperature` 1.0, `top_p` 0.95, `top_k` 20,
  `min_p` 0.05 and `chat_template_kwargs.enable_thinking = false`.
- Structured output: give the model a `Tool` and read the answer with
  `response.tool_call(name)?.parse_arguments::<T>()`. The API does not support
  `response_format` or `json_schema`.
- Images: `ContentPart::image_data_url("data:image/png;base64,...")`. Only data URLs work.
- Embeddings: `client.embed(&inputs)` (model `embeddinggemma-2`, 768 dimensions).
- Go through `llm-budget` for chat calls, so limits are checked and calls are recorded.

## Behavior

| Item | Rule |
|---|---|
| Concurrency | 1 chat and 2 embedding requests at a time per key: a semaphore in the process, and exclusive lock files `chat-0.lock`, `embed-0.lock`, `embed-1.lock` in `LLM_LOCK_DIR` across processes. Wait limit: `ClientConfig::lock_timeout` (600 s). |
| Retries | 502 and 503 only. Exponential backoff from 1 s, `LLM_MAX_RETRIES` extra attempts. |
| Errors | `LlmError`: `QuotaExhausted` (429 `insufficient_quota`), `RateLimited` (429), `Upstream` (502), `Unavailable` (503), `Unauthorized` (401, key expired after 30 days or wrong), `BadRequest` (400), `TooLarge` (413), `Unprocessable` (422), `Status`, `Transport` (`kind()` gives `transport_connect`, `transport_timeout`, `transport_body`, `transport_request` or `transport_other`), `Decode`, `LockTimeout`, `Lock`. No variant holds prompt, response or error-body text. |
| Credits | `credits` module. Units of 1/10,000 credit. New input 0.001, cached input 0.0001, output 0.03 (thinking included), image 30 per token/image. |
| Remaining credits | `X-RateLimit-Remaining-Credits` is returned as `ChatOutcome::remaining_credits`. |
| Secrets | `ApiKey` `Debug` prints `***`. `Debug` on messages and responses prints sizes only. |

## Environment

Read with `std::env` only. There is no `.env` loading.

| Variable | Required | Default |
|---|---|---|
| `LLM_API_KEY` | yes | - |
| `LLM_BASE_URL` | no | `https://jeb.https.gsmsv.site`. Must start with `https://`. `http://` is allowed only for `localhost`, `127.0.0.1` and `[::1]`. |
| `LLM_LOCK_DIR` | yes | No default. Must be an absolute path. Every process that uses the same key must use the same directory. |
| `LLM_MAX_RETRIES` | no | `3` |
| `LLM_PRIORITY` | no | unset. `batch` sends `X-Cookie-Priority: batch`, so the local `llm-proxy` serves interactive callers first and refuses batch calls when credits run low. |

## Test

Tests use a fake `Transport` and never open a socket. `ReqwestTransport` has no test.

```bash
cargo test -p llm-client
```
