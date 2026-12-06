# common

Shared library of the collectors: config, the SQLite store, masking, KakaoTalk export parsing
and the wiki feed. No Discord or Notion types.

## Use

```rust
use common::{Config, Db, Message, mask_sensitive};

let db = Db::open(&config.database_path)?; // creates the file, schema and new columns; WAL
let outcome = db.upsert_message(&Message { text: mask_sensitive(raw), ..record })?;
// Inserted | Updated | Unchanged. Every insert, edit and delete gets a new `seq`.
```

- `Db` is the only writer API for `messages`, `channels` and `attachments`.
  Write transactions start `IMMEDIATE`, so the Discord and Notion collectors can share one file.
- Messages are never deleted. `mark_deleted` and `delete_blocked_channel` leave tombstones
  (empty body, `deleted = 1`, new `seq`).
- `mask_sensitive` covers tokens, emails and phone numbers. It does not cover passwords or
  keys; collectors must not store those at all.
- `parse_kakao` reads Android, iOS, Windows PC `.txt` and Mac `.csv` exports; times are KST.

Rules and invariants: `docs/architecture.md` (Storage, Masking, KakaoTalk exports, Wiki feed).

## `cookie-export`

The wiki generator's only way into the DB. Opens it read-only; needs no token.

```bash
cookie-export --after <seq> [--limit 500] [--channel <id>] [--project <name>] [--since YYYY-MM-DD] [--until YYYY-MM-DD]
cookie-export --ids <file>     # one source_id per line: current state, deleted included
```

stdout is JSONL, one message per line, in `seq` order. `{"next_after": .., "more": ..}` goes to
stderr. The row shape (`FeedRow`) is the contract with the wiki generator (#21).

## Environment

| Key | Default | Used by |
|---|---|---|
| `DATABASE_PATH` | `data/cookie.db` | `Db::open`, `cookie-export` (or `--db`) |
| `DISCORD_TOKEN`, `ADMIN_USER_IDS`, `DEV_GUILD_ID` | - | `Config` (Discord collector) |

## Test

```bash
cargo test -p common
```

Tests use in-memory SQLite.
