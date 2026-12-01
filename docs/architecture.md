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
| `crates/common` | library | Config, SQLite store, masking. No Discord types. |
| `crates/collector-discord` | binary | Long-running Discord gateway bot. Thin shell over `common`. |

```
crates/common/src/
  config.rs   Config, ConfigError         env -> typed config
  db.rs       Db, Message, UpsertOutcome, ChannelStatus
  kakao.rs    parse_kakao, KakaoMessage   KakaoTalk export -> messages
  mask.rs     mask_sensitive
crates/collector-discord/src/
  main.rs     startup, shutdown, serenity EventHandler, to_record
  commands.rs /읽기 slash commands (poise), thin over common::Db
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
10. **Deletes are always scoped to one channel.** Every row-removing statement uses the fixed
    filter `CHANNEL_SCOPE` (`channel_id = ?1 OR parent_channel_id = ?1`), and
    `delete_blocked_channel` refuses an empty id and re-checks `status='blocked'` in the same
    transaction. Tests: `delete_without_channel_id_is_refused`,
    `delete_blocked_channel_removes_only_its_rows`.
11. **Anyone in the server can run `/읽기`.** By owner's decision there is no permission
    check (no Discord default permission, no `ADMIN_USER_IDS` check). Any member can start,
    stop or delete collection for a text channel. `ADMIN_USER_IDS` is still parsed but unused.

## Storage (`crates/common/src/db.rs`)

SQLite via `rusqlite` (bundled). One connection, schema created by `Db::open` with
`CREATE TABLE IF NOT EXISTS`. Ids are `TEXT` (Discord u64 ids exceed SQLite's signed i64 range
and other sources may not be numeric).

Columns: see `SCHEMA` in `db.rs`.

| API | Behavior |
|---|---|
| `upsert_message` | New -> `Inserted`. `text` or `edited_at` changed -> update `text`, clear `processed_at`, `Updated`. Same, or row deleted -> `Unchanged`. One transaction. |
| `mark_deleted(source, channel_id, external_id)` | `text=''`, `deleted=1`, `processed_at=NULL`. Unknown id -> inserts a tombstone. |
| `set_channel_status` / `channel_status` | Upsert / read a channel's `ChannelStatus`. |
| `allowed_channel_counts(source)` | `(channel_id, non-deleted count)` per allowed channel. |

`processed_at = NULL` means "downstream must (re)process this row". Edits and deletes reset it.

`attachments` rows are keyed by `(source, attachment_id)` and inserted once
(`insert_attachment` returns `false` on a repeat).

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

Invite permissions `68608` = View Channel (1024) + Send Messages (2048) +
Read Message History (65536). Developer Portal: enable **Message Content Intent**.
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

## Slash commands (`crates/collector-discord/src/commands.rs`)

`/읽기` with subcommands, guild only, replies ephemeral, mentions disabled. Registered once in
the poise `setup`: to `DEV_GUILD_ID` if set (instant), else globally (may take up to an hour).
A registration failure is logged and collection keeps running.

| Command | Rule (in `common::Db`) |
|---|---|
| `시작 [채널]` | `check_start`: already collecting -> no-op; `purpose='talk'` -> refused. Then the notice "이 채널은 쿠키 위키 정리를 위해 수집됩니다." is posted; if that fails nothing is recorded. Then `allow_channel` (`allowed_by`, `allowed_at`). A blocked channel can be allowed again. |
| `중단 [채널]` | `block_channel` -> `status='blocked'`; messages stay. Never-allowed -> message only. |
| `상태` | `channel_overview`: collecting and stopped channels, counts incl. threads, who/when. No message text. |
| `삭제 [채널]` | `check_delete`: only a blocked channel. Confirm button, invoker only, 30 s timeout. `delete_blocked_channel` removes messages of the channel and its threads (all sources, incl. `kakao`) and their attachment rows; the caller deletes the image files under the attachments dir. The `channels` row stays blocked. |

The channel option defaults to the current channel. A thread resolves to its parent. Only text
channels are accepted (not forum or announcement channels).

`channels.purpose` is `'collect'` (default) or `'talk'`. Nothing creates `'talk'` channels yet;
they are never collected and `시작` refuses them. Older databases get the new columns
(`channels.purpose`, `messages.parent_channel_id`) from `MIGRATIONS` on open. Thread messages
stored before `parent_channel_id` existed have no parent and are not removed by `삭제`.

## Not built yet

Image OCR or masking, files other than images and `.txt`/`.csv`, talk channels, forum channels, backfill, edit and delete events (`mark_deleted` exists but is not
wired), restart catch-up via `channels.cursor`, wiki and Notion export, Dockerfile, CI/CD.

## Verify a change

```bash
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
```
