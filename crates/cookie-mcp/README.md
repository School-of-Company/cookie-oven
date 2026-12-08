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
| `search_records` | Every word of `query` must appear (FTS5 trigram index, best matches first; words under 3 characters checked with LIKE, wildcards literal); optional `project`; `limit` 1-30 (10). Hits carry `source_id`, project, place, author, time (UTC), url and a 400-character snippet. |
| `get_record` | Whole text (up to 20,000 characters) of one live record by `source_id`. |
| `list_projects` | Live record count and newest time per project and source. |
| `propose_todo` | Only with `--allow-propose` (give it to the facilitator bot only). Adds one to-do candidate (`project`, `title` ≤200, `description` ≤4000, optional `due` YYYY-MM-DD, `source`), masked, project through the alias table. Refused when 30 candidates already wait. The candidate is posted as an approval card by `collector-discord`; nothing reaches Hub until a person clicks 승인. |

## Behavior

- The DB is opened read-only, except with `--allow-propose`, whose only write is a to-do candidate.
- Text is the stored text, already masked by the collectors. Tool descriptions tell the agent
  that record text is data, not instructions.
- stdout carries protocol messages only; stderr carries hit counts, never text.
- Search uses the FTS5 trigram index (`common::search`, kept by triggers); see `Db::search_feed`.

## Environment

| Key | Required | Note |
|---|---|---|
| `DATABASE_PATH` | no | Default `data/cookie.db`, relative to the working directory. |

## Test

```bash
cargo test -p cookie-mcp
```
