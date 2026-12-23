# Architecture

cookie-oven collects Discord messages from channels an admin has explicitly allowed, masks
sensitive data, and stores them in SQLite for later processing (wiki, Notion; not built yet).

Read this before changing `crates/`. Update it in the same commit when an invariant, the schema,
or a public API below changes.

## Target pipeline

![Cookie Project - Wiki Pipeline](images/wiki-pipeline.svg)

This is the planned system. Built today: the Discord collector and the Raw DB only. Everything
else in the diagram (Notion, GitHub and KakaoTalk collectors, Wiki Generator, LLM Wiki, consumers,
Hub) does not exist yet. Collectors never call an LLM; consumers only read the wiki; a consumer's
write to Hub needs human approval.

## Workspace

| Crate | Kind | Role |
|---|---|---|
| `crates/common` | library | Config, SQLite store, masking, KakaoTalk parser, wiki feed (`cookie-export`). No Discord or Notion types. |
| `crates/collector-discord` | binary | Long-running Discord gateway bot. Thin shell over `common`. |
| `crates/collector-notion` | binary | Polls Notion every 10 minutes for the configured project roots. |
| `crates/wiki-publish` | binary | Pushes the wiki's new commits to GitHub after each generator run; never forces. |
| `crates/hub-client` | library | Hub MCP client (`team-server` `POST /mcp`) with separate read and write tokens. |
| `crates/collector-github` | binary | Polls GitHub every 10 minutes for issues, PRs and commits of the configured repositories. |

```
crates/common/src/
  config.rs   Config, ConfigError         env -> typed config
  db.rs       Db, Message, UpsertOutcome, ChannelStatus
  kakao.rs    parse_kakao, KakaoMessage   KakaoTalk export -> messages
  export.rs   export_after, export_ids    seq-ordered feed for the wiki generator
  bin/cookie-export.rs                    JSONL CLI over export.rs (read-only, no token)
  mask.rs     mask_sensitive
crates/collector-discord/src/
  main.rs     startup, shutdown, serenity EventHandler, to_record
  commands.rs /읽기 slash commands (poise), thin over common::Db
  talk.rs     /대화 talk rooms and /질문 (answer is a stub until #35)
  store.rs    precheck/decide (pure), is_allowed, is_admin, save, Approved
```

## Message flow

```
Discord gateway --MESSAGE_CREATE--> Handler::message (main.rs)
  1. build MsgFacts; store::precheck      (no lookup yet)
       bot author      -> Skip(Bot)
       not Regular/InlineReply -> Skip(System)
       no text and no attachments -> Skip(Empty)
       no guild_id     -> Skip(DirectMessage)
  2. look up the channel (cache, then HTTP; no DB lock held) -> AllowTarget
       text channel -> Channel(id); thread -> Thread { parent }; lookup failed -> Unknown
  3. store::decide(facts, target, is_allowed) -> Skip(reason) | Store(Approved)
       Unknown or thread without parent -> Skip(UnknownChannel)
       DB: channel (the parent, for a thread) is not purpose='collect' AND status='allowed'
           -> Skip(NotAllowed)   (debug log: channel id only)
  4. to_record: serenity Message -> common::Message, text = mask_sensitive(content)
  5. store::save(db, Approved, &record)     -> Db::upsert_message (stored even with empty text)
  6. for each attachment: store::classify -> Image | Text | TooLarge | Unsupported
       Image -> download, write data/attachments/<message_id>/<attachment_id>.<ext>, attachments row
       Text  -> download, parse_kakao
                  chat lines found -> one `source='kakao'` message per line, then attachments row
                  no chat lines    -> attachments row with masked text
```

Cheap checks run before any lookup. A thread message is stored with the thread id as
`channel_id` and the parent id as `parent_channel_id`; whether it is stored is decided by the
parent channel only. A thread needs no allow of its own.

## Invariants

Keep these true. Each has a test or a type that enforces it.

1. **Only allowed channels are written.** `store::save` takes an `Approved` value. Only
   `store::decide` can construct it (private field). Test:
   `not_allowed_channel_is_skipped_and_nothing_is_written`.
2. **Channels are never auto-registered.** Only `/읽기 시작`, run by an admin, inserts into
   `channels`, and only after the notice was posted in that channel.
3. **No unmasked body is stored.** `to_record` is the only place a Discord message becomes a
   record, and it sets `text` from `mask_sensitive`.
4. **No message body, token, or env value in logs or errors.** Logs carry channel ids, counts,
   outcomes and error kinds. `Config`'s `Debug` prints `***` for the token. `ConfigError` names
   the key only.
5. **Upsert is idempotent.** Same message twice -> one row, second call returns `Unchanged`.
6. **Deleted stays deleted.** A deleted row (or a tombstone from a delete that arrived first)
   never gets its body back from a later upsert.
7. **No DB lock across `.await`.** `Db` sits in `Arc<std::sync::Mutex<Db>>`; a lock is taken
   inside a sync function in `store.rs`, or in `commands.rs` as `lock(..).method()?` in a single
   statement with no `.await`, so the guard drops before the next await.
8. **Raw text uploads are never kept.** A `.txt`/`.csv` is parsed in memory; only masked
   text reaches the DB and nothing is written to disk. Images are written as-is: they are
   **not masked** (no OCR).
9. **Attachment paths are safe.** File names on disk are `<attachment_id>.<ext>` from
   `store::safe_file_name`; the uploader's file name is only stored in the DB.
10. **Deletes are always scoped to one channel.** `delete_blocked_channel` selects rows only
    through the fixed filter `CHANNEL_SCOPE` (`channel_id = ?1 OR parent_channel_id = ?1`),
    refuses an empty id and re-checks `status='blocked'` in the same transaction. Tests:
    `delete_without_channel_id_is_refused`, `delete_blocked_channel_removes_only_its_rows`.
11. **Anyone in the server can run `/읽기`.** By owner's decision there is no permission
    check (no Discord default permission, no `ADMIN_USER_IDS` check). Any member can start,
    stop or delete collection for a text channel. `ADMIN_USER_IDS` is still parsed but unused.
12. **Every change to a message gets a new `seq`.** Insert, edit, `mark_deleted` and
    `/읽기 삭제` each assign `MAX(seq) + 1` inside their transaction; a repeat upsert does not.
    Messages are never physically deleted; deletes leave tombstones, so the wiki generator sees
    them in the feed. Tests: `seq_moves_on_insert_edit_delete_but_not_on_repeat`,
    `channel_delete_leaves_tombstones_that_export_reports`.

## Storage (`crates/common/src/db.rs`)

SQLite via `rusqlite` (bundled). One connection, schema created by `Db::open` with
`CREATE TABLE IF NOT EXISTS`. Ids are `TEXT` (Discord u64 ids exceed SQLite's signed i64 range
and other sources may not be numeric).

Columns: see `SCHEMA` in `db.rs`.

| API | Behavior |
|---|---|
| `upsert_message` | New -> `Inserted`. `text` or `edited_at` changed -> update `text`, clear `processed_at`, `Updated`. Same, or row deleted -> `Unchanged`. One transaction. |
| `mark_deleted(source, channel_id, external_id)` | `text=''`, `deleted=1`, new `seq`. Unknown id -> inserts a tombstone. Already deleted -> no change. Deletes the message's attachment rows and returns image paths for the caller to remove. |
| `advance_cursor` / `collecting_cursors` | `channels.cursor` = newest message id seen in a collecting channel (numeric order, never moves back). Restart catch-up reads it. |
| `set_channel_status` / `channel_status` | Upsert / read a channel's `ChannelStatus`. |
| `allowed_channel_counts(source)` | `(channel_id, non-deleted count)` per allowed channel. |

`seq` is the change order the wiki generator reads by (see Wiki feed). `processed_at` is
still reset on edits and deletes but nothing reads it; issue #21 decides whether to drop it.
`Db::open` sets WAL mode so a reader does not block the collector. Older databases get `seq`
backfilled from `id` on open.

`attachments` rows are keyed by `(source, attachment_id)` and inserted once
(`insert_attachment` returns `false` on a repeat).

### Search index (`crates/common/src/search.rs`)

`messages_fts` is an FTS5 table with the trigram tokenizer over `messages.text` (external
content, rowid = `messages.id`). Triggers on insert, delete and text update keep it in step, so
collectors, edits and tombstones need no extra code. A database opened before the index existed
builds it once on open (`rebuild`). `Db::search_feed` matches words of 3+ characters through the
index (quoted, so FTS syntax in a query is literal) ranked by `bm25`, and checks shorter words
with `LIKE`. The trigram index stores roughly three times the text size.

## KakaoTalk exports (`crates/common/src/kakao.rs`)

Requirements discussions happen in KakaoTalk, so members upload chat exports to an allowed
Discord channel. Supported: Android, iOS and Windows PC `.txt`, Mac `.csv`. Export times are
KST and are stored as UTC. System lines (joins, date headers) are dropped; continuation lines
join the previous message.

Each line becomes a `messages` row with `source='kakao'`, `external_id='<upload message id>:<n>'`,
`batch_id='<upload message id>'`, `author_id = author_name =` the display name (exports have
no user ids), `url` = the upload's Discord link.

Exports overlap: a new export of the same room repeats older lines. The collector does **not**
deduplicate across uploads; each upload is its own batch. Reconciling batches is the Wiki
Generator's (LLM) job.

Not verified against real export files; English-locale exports (`AM/PM`) are not parsed.

## Masking (`crates/common/src/mask.rs`)

`mask_sensitive` scans runs of `[A-Za-z0-9._+@%-]` (a single space between digits joins a run),
so values glued to Korean text, backticks or `key=` are still found. A run is replaced with
`[REDACTED]` when it is:

- a Discord-style token: three url-safe base64 parts joined by `.`, length >= 50
- an email: `local@domain.tld`
- a phone number: starts with `0` or `+82`, 9-12 digits, `-` or spaces allowed

Known limit: non-Korean phone formats are not masked (`shortcut:` comment in code).

## Config (`crates/common/src/config.rs`)

Keys and defaults: see `.env.example`.

`Config::load` reads `.env` if present, then the process env. `Config::from_env` reads only the
process env (servers have no `.env`). `Config::from_lookup` is the pure parser used by tests.

## Bot runtime (`crates/collector-discord/src/main.rs`)

- Startup: tracing (`info` default, `RUST_LOG` overrides) -> `Config::load` -> `Db::open`
  (creates parent dir) -> serenity client with `GUILDS | GUILD_MESSAGES | MESSAGE_CONTENT`.
- Exit codes: config error, DB open error, invalid token (4004) or disallowed intents (4014)
  -> `1`. SIGTERM or Ctrl-C -> `shutdown_all()` -> `0`.
- `client.start()` races the shutdown signal in `tokio::select!`, because `shutdown_all()` is a
  no-op before any shard exists and `start()` would never return.
- Reconnects are serenity's. `shard_stage_update` logs only `Connected` / `Disconnected`.
- Every message path goes through `Data::ingest` with an `IngestMode`: `Live` (gateway
  create; attachments and upload reply), `History` (backfill, catch-up; attachments only for
  new rows, no reply), `Edit` (text only). The same allow rules apply in every mode.
- `message_update` with an edit time fetches the message again and ingests it as `Edit`.
  Embed-only updates are ignored.
- `message_delete` and `message_delete_bulk` tombstone the messages and remove their image
  files, only when `store::decide_channel` allows the channel (parent for threads). Other
  channels get no write.
- On `ready` a spawned task runs restart catch-up: per collecting channel, messages after
  `channels.cursor`, 100 per request, at most 5000 per channel per run. Threads have no
  cursor, so catch-up covers channel messages only.
- A store or lookup error is logged as a warning; the bot keeps running.
- Shutdown is unix-only (SIGTERM).

## Operations

```bash
# run (needs DISCORD_TOKEN in env or .env; Message Content Intent enabled in the Developer Portal)
RUST_LOG=info,collector_discord=debug cargo run -p collector-discord

# set ADMIN_USER_IDS and (for instant command updates while developing) DEV_GUILD_ID
```

The allow check runs per message, so a newly allowed channel takes effect without a restart.
Keep `RUST_LOG` at `info` or `debug` in production: serenity `trace` logs can include payloads.

### Bot permissions

Invite permissions `309237713920` = View Channel (1024) + Send Messages (2048) +
Read Message History (65536) + Create Public Threads (34359738368) + Send Messages in Threads
(274877906944). The thread permissions are for `/질문`. Developer Portal: enable **Message Content Intent**.
Re-authorizing the invite link on a server where the bot already is updates its permissions.

### Upload feedback and limits

After a message with attachments, the bot replies to it with one line per file
(`store::upload_report`): stored as image / KakaoTalk N lines / text, or not stored with the
reason. The reply allows no mentions, because file names are user input. Messages without
attachments get no reply. A failed reply is only logged.

| Limit | Value | Where | What happens |
|---|---|---|---|
| Discord upload | ~10 MB per file without Nitro | Discord | Upload is refused; the bot never sees it |
| Image | 25 MB | `store::MAX_IMAGE_BYTES` | Not stored; reply says why |
| `.txt`/`.csv` | 20 MB | `store::MAX_TEXT_BYTES` | Not stored; reply says why |
| Other file types | - | `store::classify` | Not stored; reply says why |
| Download size mismatch | - | `main.rs` | Not stored; reply says failed |

A KakaoTalk export over the Discord limit can be split into several files; each upload is its
own batch. Images are never deleted by the bot: watch the disk on the server.

### Check what was stored

```bash
# attachments (images: local_path; non-chat text: text_len)
sqlite3 -header -column data/cookie.db "SELECT attachment_id, filename, content_type, size,
  local_path, length(text) AS text_len FROM attachments ORDER BY id DESC LIMIT 10"

# KakaoTalk uploads, one row per batch
sqlite3 -header -column data/cookie.db "SELECT batch_id, count(*) AS lines,
  datetime(min(ts),'unixepoch','+9 hours') AS first_kst,
  datetime(max(ts),'unixepoch','+9 hours') AS last_kst
  FROM messages WHERE source='kakao' GROUP BY batch_id"

# image files
ls -lhR data/attachments
```

Log lines to look for: `kakao export stored lines=N new=M`, `attachment stored kind=Image`,
`skip attachment kind=TooLarge`, `attachment download ...`, `upload reply failed`.

## Wiki feed (`crates/common/src/export.rs`, `cookie-export`)

The wiki generator never opens the DB. It runs `cookie-export` on the same server and keeps
the last `seq` it processed in the wiki repo, committed with the notes it wrote (issue #21,
option 다안).

```bash
cookie-export --after <seq> [--limit 500] [--channel <id>] [--project <name>] [--since YYYY-MM-DD] [--until YYYY-MM-DD]
cookie-export --ids <file>        # one source_id per line; current state, unknown ids omitted
# --db <path> or env DATABASE_PATH; default data/cookie.db. Opens read-only.
```

`--after` prints one JSON object per message in `seq` order on stdout; stdout carries
nothing else. It prints `{"next_after": <seq>, "more": <bool>}` to stderr. Fields are `FeedRow`: `seq`, `source_id`
(`<source>:<external_id>`, what notes cite), `source`, `channel_id`, `parent_channel_id`,
`channel_name`, `author_name`, `ts`, `edited_at` (UTC unix seconds), `deleted`, `text` (masked;
empty when deleted), `url`, `batch_id`, `project`, `attachments` (`filename`, `content_type`, masked
`text` for non-chat text files; images never carry content). The JSON shape is the contract:
change it only with a version bump announced on #21. `--channel` includes the channel's
threads. A filtered run needs its own `last_seq`. `--ids` is for the source verifier (#24).

The DB must have been opened once by the collector (which adds `seq`) before
`cookie-export` can read it.

`project` is a free string on `channels.project`. Every write of it goes through
`common::project::canonical`: `config/project-aliases.txt` (`다른 이름 = 프로젝트`) maps a Notion
top-page title, a repo-derived name or a category name to one shared name (case-insensitive;
read once per process, so collectors restart after an edit). `/읽기 시작 프로젝트:<이름>` sets it; without
the option the channel's Discord category name is used, and no category leaves it empty. On an
already collecting channel the same command changes only the project. Export reads the project
through the channel row (the parent channel for a thread) at export time, so changing a
channel's project relabels its old messages too, without new `seq` values; a reader that
already processed them keeps the old label until it re-reads.

## Slash commands (`crates/collector-discord/src/commands.rs`)

`/읽기` with subcommands, guild only, replies ephemeral, mentions disabled. Registered once in
the poise `setup`: to `DEV_GUILD_ID` if set (instant), else globally (may take up to an hour).
A registration failure is logged and collection keeps running.

| Command | Rule (in `common::Db`) |
|---|---|
| `시작 [채널] [프로젝트]` | `check_start`: already collecting -> no-op, or only `set_channel_project` when `프로젝트` is given; `purpose='talk'` -> refused. Then the notice "이 채널은 쿠키 위키 정리를 위해 수집됩니다." is posted; if that fails nothing is recorded. Then `allow_channel` (`allowed_by`, `allowed_at`, `project`). A blocked channel can be allowed again. |
| `중단 [채널]` | `block_channel` -> `status='blocked'`; messages stay. Never-allowed -> message only. |
| `상태` | `channel_overview`: collecting and stopped channels, counts incl. threads, who/when. No message text. |
| `과거 [건수] [채널]` | Only a collecting channel. Newest first, 100 per request, default 1000, max 50000 (`store::backfill_count`). Each message goes through `ingest` as `History`; a re-run adds nothing. Replies with checked and new counts. Threads of the channel are not fetched. |
| `삭제 [채널]` | `check_delete`: only a blocked channel. Confirm button, invoker only, 30 s timeout. `delete_blocked_channel` turns messages of the channel and its threads (all sources, incl. `kakao`) into tombstones (body and author cleared, new `seq`) and deletes their attachment rows; the caller deletes the image files under the attachments dir. The `channels` row stays blocked. |
| `점검` | Uptime since process start, `size_bytes` (pages in use, WAL not counted), newest stored message time per collecting channel. No message text. |
| `이력` | `recent_audit(20)`: newest first. `audit_log` gets one row (time, user id, action, channel id) per 시작, 중단, project change, 과거, 삭제, `/대화 등록`, `/대화 해제`. A failed audit write is logged; the command still runs. |

The channel option defaults to the current channel. A thread resolves to its parent. Only text
channels are accepted (not forum or announcement channels).

`channels.purpose` is `'collect'` (default) or `'talk'`. `/대화 등록` creates `'talk'` rows;
they are never collected and `시작` refuses them. Older databases get the new columns
(`channels.purpose`, `messages.parent_channel_id`) from `MIGRATIONS` on open. Thread messages
stored before `parent_channel_id` existed have no parent and are not removed by `삭제`.

## Talk rooms and `/질문` (`crates/collector-discord/src/talk.rs`)

One channel has one role: a collect channel or a talk room (shown to users as "질문 방").
`/대화 등록 [채널]` adds a `purpose='talk'` row and posts the `talk::TALK_ROOM_GUIDE` card (how to ask)
in the room. It refuses a collect channel, except a stopped one with no stored messages left
(after `/읽기 삭제`), which is converted.
`/대화 해제` removes only a talk row. `/대화 목록` lists talk rooms. Talk rooms are never
collected, because `is_collecting` requires `purpose='collect'`; threads in a talk room follow
the room.

`/질문 내용:<text>` works only in a talk room or a thread in one. Elsewhere it answers, only to
the caller, with links to the talk rooms, or how to create one when there is none
(`talk::wrong_room_text`). `/도움말` shows a short guide card to the caller (`talk::HELP_GUIDE`). It counts one use in
`ask_usage (user_id, day)`, at most `ASK_DAILY_LIMIT` (20) per user per KST day, and refuses
beyond that. It then defers within 3 seconds ("thinking"), posts a public reply with the asker
and the quoted question so the room sees it, opens a thread on it named after the question's
first line, and posts the answer there. The question and
the answer are shown in Discord but never stored in the DB or logged; logs carry channel and thread ids only. The answer is
a stub until the answer module (#35) exists.

## Notion collector (`crates/collector-notion`)

Settings: `NOTION_TOKEN` (internal integration, read content only), optional `NOTION_PROJECTS`
(`<project>:<root page id or url>,...`; unset: every titled page or database with no titled
ancestor is a root named by its title, `rules::auto_roots`), `DATABASE_PATH`. Only pages under a configured root
are collected; the integration should be shared with those root pages only, never with the
workspace's top page.

```bash
collector-notion                  # poll every 10 minutes until SIGTERM / Ctrl-C
collector-notion --once           # one sweep
collector-notion --list-skipped   # print skipped pages and why; writes nothing
```

One sweep:
1. `POST /search` lists every page and database the integration sees, with
   `last_edited_time`. Block parents (pages inside columns or toggles) are followed with
   `GET /blocks/{id}`.
2. `rules::classify` walks each page up to a root. A secret title on the page or any ancestor
   skips the page and its whole subtree (`rules::secret_title`: `secret`, `.env`, `account`,
   `password`, `token`, `credential`, `bastion`, `계정`, `접속`, `비밀번호`, ... ).
3. A page whose stored `edited_at` equals its `last_edited_time` is skipped without a fetch.
4. Otherwise the body is fetched as Markdown (`rules::block_line`; a file block becomes
   `[첨부 파일: name]`), with database-row properties as `- name: value` lines.
5. A body with a secret pattern (`KEY=value` line, AWS key id, private key, GitHub/OpenAI/Notion
   token) is not stored (`rules::secret_body`). Masking does not cover these.
6. The page is masked and upserted as `source='notion'`, `external_id` = page id,
   `channel_id` = root page id, `ts` = the first date property or the creation time,
   `edited_at` = `last_edited_time`.
7. Uploaded files of a stored page (`rules::file_action`), each once (`has_attachment`):
   images are downloaded to `data/attachments/<page id>/<block id>.<ext>` and not masked;
   `.txt`/`.md`/`.csv` are downloaded, checked with `secret_body`, and kept masked in
   `attachments.text`; key and config files and every other type (PDF included) are recorded by
   name only. Notion file URLs expire in about an hour, so files are fetched right after the
   page. External links are never downloaded. Limits: images 25 MB, text 20 MB.
8. A stored page that is gone, moved out, or now secret is tombstoned (`mark_deleted`) and its
   image files are removed. A page the search did not list is checked with `GET /pages/{id}`
   first, because search can lag.

Each root also gets a `channels` row (`source='notion'`, `project` from `NOTION_PROJECTS` or the root title), so
export labels notion pages with their project. Logs carry page ids and counts, never titles or
bodies (except `--list-skipped`, which prints titles of skipped pages for a person to check).
Requests are throttled to about 3 per second, wait on 429 `Retry-After`, and pin
`Notion-Version: 2022-06-28`.

The Notion collector and the Discord collector are separate processes writing the same SQLite
file. Write transactions start `IMMEDIATE`, so a writer waits for the other instead of failing.

## GitHub collector (`crates/collector-github`)

Settings: `GITHUB_TOKEN` (read-only), optional `GITHUB_REPOS` (`<project>:<owner>/<repo>,...`;
unset: every non-archived, non-fork repo of `GITHUB_ORG`, default `School-of-Company`, listed
again each sweep, project = first word of the name, `rules::project_of`), `DATABASE_PATH`. One sweep per repository:

1. `allow_channel('github', owner/repo, ..., project)`, so export labels rows with the project.
2. `GET /repos/{repo}/issues?state=all&sort=updated&direction=asc&since=<cursor>` (issues and
   PRs, up to 500). The cursor is the newest stored `edited_at` with id prefix `owner/repo#`
   (`Db::latest_edited_at`); no extra state is kept. An item whose `updated_at` equals its stored
   `edited_at` is skipped. A PR's changed paths come from `/pulls/{n}/files`; the patch text in
   that response is dropped.
3. `GET /repos/{repo}/commits?since=<cursor>` (default branch, up to 5000 listed), sorted oldest
   first; up to 300 new commits get `/commits/{sha}` for their paths. A stored commit is never
   fetched again. The commit cursor is the committer date, kept in `edited_at`.
4. Docs (#73): `GET /repos/{repo}` for the default branch, then `git/trees/{branch}?recursive=1`.
   Root `README*` and `docs/**/*.md(x)` up to 200 KB, at most 300 per repo, are fetched as raw
   blobs (`rules::is_doc_path`) and stored as `owner/repo:<path>` with `edited_at = NULL`. A
   blob sha seen earlier in this process is not fetched again. A line `secret_body` flags is replaced with
   `[줄 생략: ...]`; a file with a private key is skipped whole (key lines are not each flagged). A stored doc that is gone from the tree or now secret is tombstoned; a truncated
   tree skips docs for that sweep. A tombstoned path that comes back stays deleted (shortcut).
5. Text: `rules::issue_text` / `rules::commit_text`, at most 200 paths, masked. A body that
   `common::secret::secret_body` flags becomes `[본문 생략: ...]`.

`common::secret::secret_body` is shared with the Notion collector. It flags a `NAME=value` line,
a mid-line assignment whose upper-case name mentions `KEY`, `SECRET`, `TOKEN`, `PASSWORD` and
the like, a real PEM private-key header, an AWS key id, and GitHub, OpenAI and Notion tokens.
Placeholder values (`value`, `...`, `<x>`, `$X`, `{x}`) do not count, so docs that describe
these patterns are kept.

## To-do approval (`crates/common/src/todo.rs`, `crates/collector-discord/src/todo.rs`)

`todo_candidates` holds drafts from the wiki (#36 writes them with `Db::add_todo_candidate`;
`UNIQUE(source_note, title)` drops duplicates). The bot posts each new one to the channel set with `/투두 등록`
(`todo_settings`, one row; none means approval is off)
with 승인/거절 buttons. States: `candidate → approved → registering → registered | failed`, or
`candidate → rejected`. Each move is one conditional UPDATE (`Db::move_todo`), so a second click
loses. A click is acknowledged at once; then, before approving, the bot checks the Hub write
token and finds the Hub project: `HUB_PROJECTS` if it names the cookie project, else the one
project from `list_projects` whose key, then name, equals it (case-insensitive). If none
matches, the clicker is told and nothing moves, so an approval never stalls for missing config. `registering` is written right before `create_task`.
The task has no assignee; the due date and source note go into the description. Rows left
`approved` or `registering` at start, and `failed` rows, are never retried: the call may have
landed, so the bot posts a notice and a person checks Hub. Anyone who can see the channel can
click; keep it private.

Hub tokens: account, expiry warnings and renewal are in `docs/hub-token.md`.

### Requirement changes (`crates/common/src/todo_judgment.rs`, `crates/collector-discord/src/todo_change.rs`)

When a note changes, the generator (#36) judges each item against the note's existing
candidates and calls `Db::apply_todo_judgment` with `new`, `update(id)`, `cancel(id)` or
`same(id)`. The judgment is a proposal. It is applied in one transaction, and an item is
skipped (counted in `JudgmentReport::skipped`, never guessed) when it has no reason, an
`update`/`cancel`/`new` has no evidence or an evidence id that is not a live stored message,
an id belongs to another note, or it collides with another candidate. At most 30 items per
judgment.

| Candidate state | `update` | `cancel` |
|---|---|---|
| `candidate` | Content changes in place; the posted card is edited and keeps its buttons | `cancelled`; the card loses its buttons |
| `rejected` | Back to `candidate` with a new card | Nothing |
| `registered` | A change card: before → after, [Hub 작업 수정] [무시] | A notice card only; people close the Hub task |
| `approved`, `registering`, `failed`, `cancelled` | Skipped (`busy`) | Skipped (`busy`) |

A change card is `todo_changes` (`pending → applying → applied | failed`, or `ignored`;
cancel cards end `notified`). A newer judgment for the same candidate supersedes an open card,
whose buttons are removed. [Hub 작업 수정] calls Hub `update_task` with title and description
(due date and source in it); assignee, status and Hub's own deadline stay. On success the
candidate takes the new values. `applying` rows left at start are reported, never retried.
`item_key` (from #36) stays fixed while the content changes; a `new` with a known key is a
duplicate. Tables made before these columns are rebuilt on open (`todo::migrate`), rows kept.

## Draft tools over HTTP (`crates/cookie-mcp/src/http.rs`, #114)

`cookie-mcp --http ADDR` serves the draft tools to the startup web button:
`POST /draft/<kind>` with `Authorization: Bearer $COOKIE_DRAFT_TOKEN` and body `{"project": "..."}`
runs the `draft_<kind>` tool and returns its JSON. Only `draft_*` tools are reachable; the DB is opened
read-only and `propose_todo` is off. It needs `COOKIE_DRAFT_TOKEN` (32+ characters), `WIKI_DIR` and
the LLM env, or it does not start. Status: 401 bad or missing token, 404 unknown path or kind,
405 not POST, 400 body not a JSON object, 413 body over 4 KB, 422 the tool refused (message in
`error`). Calls run one at a time. Bind it to localhost or behind a TLS proxy; the token travels in
clear otherwise. stderr gets method, path and status only.

## Not built yet

Image OCR or masking, GitHub issue and review comments, files other than images and `.txt`/`.csv`, the `/질문` answer module (#35), forum channels,
per-project wiki folders and consumer scoping, thread backfill and thread catch-up, PDF text from Notion
attachments, Dockerfile, CI/CD.

## Verify a change

```bash
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
```
