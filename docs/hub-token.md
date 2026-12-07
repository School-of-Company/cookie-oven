# Hub tokens

The bot calls Hub MCP (`POST <HUB_BASE_URL>/mcp`) with personal access tokens (`hub_pat_…`).
A token acts as its owner, with the owner's current rights. Contract: team-server
`docs/spec/s13-mcp.md`, `s20-mcp-v2.md`, `s22-mcp-v3.md`; runbook section 13.

## Account

The tokens are issued from a member's own Hub account; there is no club account (decided
2026-12-07). Hub has no bot principal, so a token acts as its owner:

- Hub shows the owner as the actor of tasks the bot creates or changes, marked "에이전트로
  변경" (`viaAgent`). The bot also ends each description with `쿠키 봇 등록 · 승인: <name>` (or
  `수정`), the Discord name of the person who clicked, so the real decider is on record.
- The token sees and writes only what its owner can. Use a member with rights on every
  project the bot registers into.
- If the owner leaves or loses WORK rights (suspended, Discord unlinked, onboarding not done),
  every token stops with `401 INVALID_TOKEN`. The failing card says so; another member issues
  new tokens (Renewal below).

## Tokens and env

| Env | Scope | Used for |
|---|---|---|
| `HUB_READ_TOKEN` | READ | `list_projects` (matching cookie projects to Hub projects) |
| `HUB_WRITE_TOKEN` | WRITE | `create_task` after 승인, `update_task` after [Hub 작업 수정] |
| `HUB_READ_TOKEN_EXPIRES`, `HUB_WRITE_TOKEN_EXPIRES` | — | `YYYY-MM-DD`, the expiry shown at issue |

Hub does not let a token read its own expiry (the token list needs a login session), so the
dates are kept in env by hand. From 14 days before, the bot posts a warning in the to-do
channel once a day; `/읽기 점검` shows both dates. A call refused with `401 EXPIRED_TOKEN` or
`401 INVALID_TOKEN` is reported on the card that failed.

Limits from the team policy (head admin): `maxTokenDays` caps the lifetime (at most 90 days),
`allowWriteTokens=false` blocks WRITE tokens (`WRITE_TOKENS_DISABLED`), 10 active tokens per
account, 120 calls per minute per token.

## Renewal

1. Log in to Hub as the token owner (or the member taking over). Token settings → new token, same scope, a name with the
   date (`cookie-write-2027-03`). Copy the `hub_pat_…` value: it is shown once.
2. On the server, open `.env` and replace `HUB_WRITE_TOKEN` (or `HUB_READ_TOKEN`) and its
   `_EXPIRES` date. Never paste a token in chat, issues, commits or logs.
3. Restart `collector-discord`. Check `/읽기 점검`: the new date and "N일 남음".
4. In Hub, revoke the old token.

A leaked token: revoke it in Hub first, then do steps 1–3.
