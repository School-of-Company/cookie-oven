# hub-client

Client for the Hub MCP server (`School-of-Company/school-of-company-team-server`, `POST /mcp`).
Hub is the team web (`team.schoolofcompany.com`); its tasks are the place where approved todos
go (#32).

## Use

```rust
use hub_client::{HubClient, NewTask, Scope};
use serde_json::json;

let hub = HubClient::from_env()?;
let task = hub.call(Scope::Read, "get_task", json!({ "key": "HUB-142" })).await?;
// task.text: short Markdown, task.structured: the REST DTO as JSON

let created = hub.create_task(&NewTask {
    project_key: "HUB".into(),
    title: "로그인 화면".into(),
    description: Some("근거: wiki/decisions/login.md".into()),
    ..Default::default()
}).await?; // write token; lands in BACKLOG
```

## Behavior

- Stateless JSON-RPC 2.0, one `tools/call` per HTTP request, `MCP-Protocol-Version: 2025-06-18`.
  No `initialize` or session is needed: every request authenticates with its token.
- No `Origin` header is sent. The server checks a present Origin against its browser allow-list.
- Read and write tokens are separate. A `Scope::Write` call without a write token fails with
  `NoWriteToken` before any request is sent.
- Errors: `InvalidToken` and `ExpiredToken` (401, issue a new token), `RateLimited { retry_after }`
  (429), `Tool { code, message, details }` (`isError`, e.g. `TASK_NOT_FOUND`, `INSUFFICIENT_SCOPE`,
  `AGENT_POLICY_DENIED`), `Rpc` (JSON-RPC error, e.g. `-32602` unknown tool), `Http`, `Transport`.
- Nothing is retried. A caller that writes decides when to retry (#32 forbids blind retries of
  stuck registrations).
- `HubToken`'s `Debug` prints `HubToken(***)`. Errors carry no token, arguments or bodies.

Tools, scopes and team policy: `team-server/docs/spec/s13-mcp.md`, `s20-mcp-v2.md`,
`s22-mcp-v3.md`. The effective right of a call is the token owner's right, narrowed by the
token scope (READ/WRITE, optional project keys) and the team's agent policy.

## Environment

| Key | Required | Note |
|---|---|---|
| `HUB_BASE_URL` | yes | The API server, not the web front. `/mcp` is added. |
| `HUB_READ_TOKEN` | yes | `hub_pat_…` with READ scope. |
| `HUB_WRITE_TOKEN` | no | `hub_pat_…` with WRITE scope; only for callers that create or change tasks. |

Tokens belong to the club's Dovi account (#33). Never paste them into issues, PRs or chats.

## Test

```bash
cargo test -p hub-client
```

Tests cover request bodies and the mapping of every response kind. Header behavior (no
Origin, protocol version, token per scope) was checked once against a local fake server.

> 이 문서는 Hermes 테스트 PR에서 한 줄 추가됨.
