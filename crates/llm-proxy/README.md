# llm-proxy

Local queue in front of the school AI Hub (#76). Hermes, the wiki generator and `/질문` call
this instead of the Hub, so one key serves them all without breaking the Hub's per-key limit
(1 chat and 2 embedding requests at a time).

## Use

```bash
LLM_API_KEY=... llm-proxy            # listens on 127.0.0.1:8090
```

Clients point at `http://127.0.0.1:8090` (Hermes: `.../v1`) with any placeholder key; the proxy
replaces `Authorization` with its own key.

## Behavior

| Item | Rule |
|---|---|
| Paths | Only `/v1/...` is forwarded, method, query and body as sent. |
| Queue | `/v1/chat/completions` 1 at a time, `/v1/embeddings` 2, others unqueued. A slot is held until the whole upstream answer is read. |
| Priority | `X-Cookie-Priority: batch` waits while any interactive request waits. Default is interactive. |
| Wait limit | 600 s, then `503`. Body limit 20 MB (`413`). Upstream failure `502`. |
| Streaming | Not streamed: an SSE answer is relayed in one piece after it completes. |
| Key | Only in this process. A `401` from the Hub logs a warning (expired or wrong key). |
| Logs | Method, path, status, wait and total ms. Never bodies or the key. |
| Listen | Loopback only; any other `LLM_PROXY_ADDR` is refused. |

Not built: daily credit cap, Discord alert on `401`.

## Environment

| Key | Required | Default |
|---|---|---|
| `LLM_API_KEY` | yes | - |
| `LLM_BASE_URL` | no | `https://jeb.https.gsmsv.site` (https only) |
| `LLM_PROXY_ADDR` | no | `127.0.0.1:8090` |
