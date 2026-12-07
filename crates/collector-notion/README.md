# collector-notion

Polls Notion every 10 minutes and stores changed pages under the configured project roots,
masked, into the shared SQLite file (`source = 'notion'`).

## Use

```bash
collector-notion --list-skipped   # first: print pages skipped as secret, and why; writes nothing
collector-notion --once           # one sweep
collector-notion                  # poll every 10 minutes until SIGTERM / Ctrl-C
```

Run `--list-skipped` after every new root or sharing change, and have a person read the list.

## Behavior

- With `NOTION_PROJECTS`, only pages under its roots are collected. Without it, every titled
  page or database with no titled ancestor that the integration sees is a root, and its title is
  the project. Share the integration only with pages the team may collect.
- A page whose title, or any ancestor's title, looks secret is skipped with its subtree
  (`.env`, `secret`, `account`, `token`, `계정`, `접속`, `비밀번호`, ...). A page whose body
  holds a `KEY=value` line, a private key or a known token format is not stored.
- Only pages whose `last_edited_time` changed are fetched again.
- Uploaded files: images are kept under `data/attachments/<page id>/`; `.txt`, `.md`, `.csv`
  are read, checked for secrets and stored masked; key and config files (`.json`, `.pem`,
  `.p12`, `.env`, `.yml`, `.properties`, ...) and other types (PDF included) are recorded by
  name only. External links are not downloaded.
- Pages that are deleted, moved out or turned secret are tombstoned.
- Logs carry page ids and counts, never titles or bodies (`--list-skipped` prints titles).

Details: `docs/architecture.md` (Notion collector).

## Environment

| Key | Required | Note |
|---|---|---|
| `NOTION_TOKEN` | yes | Internal integration of the club workspace; capability "read content" only. |
| `NOTION_PROJECTS` | no | `<project>:<root page id or url>,...`, e.g. `expo:https://www.notion.so/...`. Use the same project names as Discord `/읽기 시작 프로젝트:`. Unset: top pages, named by title. |
| `DATABASE_PATH` | no | Default `data/cookie.db`. Attachments go next to it in `attachments/`. |

## Test

```bash
cargo test -p collector-notion
```

Tests cover the pure rules in `src/rules.rs` (titles, bodies, files, blocks, dates, parents).
The HTTP part is checked with `--list-skipped` against the real workspace.
