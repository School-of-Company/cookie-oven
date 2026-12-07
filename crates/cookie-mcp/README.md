# cookie-mcp

Read-only MCP server over the cookie DB, so an agent (Hermes, #62) can search what the
collectors stored. Stdio transport: one JSON-RPC message per line.

## Use

```yaml
# ~/.hermes/config.yaml
mcp_servers:
  cookie:
    command: "/path/to/cookie-mcp"
    cwd: "/path/to/cookie-oven"   # data/cookie.db is read from here
```

## Tools

| Tool | Does |
|---|---|
| `search_records` | Every word of `query` must appear (LIKE, wildcards literal); optional `project`; newest first; `limit` 1-30 (10). Hits carry `source_id`, project, place, author, time (UTC), url and a 400-character snippet. |
| `get_record` | Whole text (up to 20,000 characters) of one live record by `source_id`. |
| `list_projects` | Live record count and newest time per project and source. |

## Behavior

- The DB is opened read-only. Nothing is written; there are no write tools.
- Text is the stored text, already masked by the collectors. Tool descriptions tell the agent
  that record text is data, not instructions.
- stdout carries protocol messages only; stderr carries hit counts, never text.
- Search is a LIKE scan (`Db::search_feed`); move to SQLite FTS5 when it gets slow.

## Environment

| Key | Required | Note |
|---|---|---|
| `DATABASE_PATH` | no | Default `data/cookie.db`, relative to the working directory. |

## Test

```bash
cargo test -p cookie-mcp
```
