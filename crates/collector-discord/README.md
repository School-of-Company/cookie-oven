# collector-discord

Long-running Discord bot. Stores messages of channels an admin allowed, masked, into the
shared SQLite file, and provides the `/읽기` commands.

## Use

```bash
RUST_LOG=info,collector_discord=debug cargo run -p collector-discord
```

In Discord:

| Command | Effect |
|---|---|
| `/읽기 시작 [채널] [프로젝트]` | Posts a notice, then collects the channel and its threads. `프로젝트` defaults to the category name. |
| `/읽기 중단 [채널]` | Stops collecting; stored messages stay. |
| `/읽기 상태` | Collecting and stopped channels, counts, project. No message text. |
| `/읽기 과거 [건수] [채널]` | Backfill, newest first, default 1000, max 50000. Re-runs add nothing. |
| `/읽기 삭제 [채널]` | Only a stopped channel. Confirm button, 30 s. Tombstones its messages and removes its files. |
| `/읽기 점검` | Uptime, DB size, Hub token expiry, newest message time per collecting channel. No message text. |
| `/읽기 이력` | Last 20 settings changes: who, what, which channel. |
| `/투두 등록` | This channel becomes the to-do approval channel (one at most). A collecting channel is refused. Keep it private. |
| `/투두 해제` | Clears it; new candidates wait until a channel is set again. |

| `/대화 등록 [채널]` | Makes the channel a question room ("질문 방") and posts a how-to card. Collecting channels are refused. |
| `/대화 해제 [채널]`, `/대화 목록` | Removes a question room; lists them. |
| `/질문 내용:<text>` | In a question room: posts the question publicly and answers in a thread. Elsewhere: points to the room. 20 per user per day. The answer is a stub until #35. |
| `/도움말` | A short guide card, only to the caller. |

Any member can run `/읽기` (owner's decision; `docs/architecture.md` invariant 11). Questions
and answers are never stored or logged. `/질문` needs the thread permissions (see Bot permissions).

## Behavior

- Every path (live, backfill, restart catch-up, edit) goes through `Data::ingest` with the
  same allow rule: `purpose = 'collect'` and `status = 'allowed'`; threads follow their parent.
- Edits are fetched again and updated; deletes leave tombstones and remove image files.
- On start, each collecting channel is caught up from `channels.cursor` (at most 5000 per run).
- Attachments: images are kept under `data/attachments/`; `.txt`/`.csv` are parsed as
  KakaoTalk exports or kept as masked text; the bot replies with a per-file report.
- To-do candidates (#32) are posted to the channel set with `/투두 등록` with 승인/거절 buttons; only an
  approved one goes to Hub `create_task`. A run stopped mid-registration is reported, not retried.
- When the generator judges that a to-do changed (#36), unapproved cards are edited and
  registered ones get a change card; only its button calls Hub `update_task`.
- Logs carry ids and counts, never message text.

Details: `docs/architecture.md` (Message flow, Bot runtime, Slash commands, Operations).

## Environment

| Key | Required | Note |
|---|---|---|
| `DISCORD_TOKEN` | yes | Bot token. Developer Portal: enable **Message Content Intent**. |
| `DATABASE_PATH` | no | Default `data/cookie.db`. |
| `DEV_GUILD_ID` | no | Registers commands in this guild only (instant). Without it: global. |
| `ADMIN_USER_IDS` | no | Parsed but unused. |
| `HUB_PROJECTS` | no | `project:HUBKEY,...`. Only for names that differ: otherwise the Hub project whose key or name equals the cookie project is used. |
| `HUB_BASE_URL`, `HUB_READ_TOKEN`, `HUB_WRITE_TOKEN` | no | Hub client (`crates/hub-client`). Approval needs the write token. |
| `HUB_READ_TOKEN_EXPIRES`, `HUB_WRITE_TOKEN_EXPIRES` | no | `YYYY-MM-DD` from the issue screen. The bot warns in the to-do channel from 14 days before, once a day; `/읽기 점검` shows them. Renewal: `docs/hub-token.md`. |

Invite permissions: `docs/architecture.md` (Bot permissions).

## Test

```bash
cargo test -p collector-discord
```
