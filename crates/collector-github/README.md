# collector-github

Polls GitHub every 10 minutes and stores issues, pull requests and default-branch commits of
the configured repositories, masked, into the shared SQLite file (`source = 'github'`).
Changed file paths are stored; diffs never are.

## Use

```bash
collector-github --once   # one sweep
collector-github          # poll every 10 minutes until SIGTERM / Ctrl-C
```

## Behavior

- Each repository is one channel (`channel_id = owner/repo`) with the project from
  `GITHUB_REPOS`, or without it from the repo name (`Expo-Client` → `expo`), so `cookie-export` labels its rows with that project.
- Issues and PRs: `owner/repo#<number>`. Text is the title, state (`open`, `closed`,
  `merged`), labels, body and, for a PR, its changed file paths. `edited_at` is `updated_at`, so
  an edited issue is stored again.
- Docs: `owner/repo:<path>` for the root `README*` and `docs/**/*.md(x)` of the default branch,
  at most 300 files of 200 KB each. A line that looks secret is replaced; a file with a private key is left out whole; a file removed
  from the branch, or now secret, becomes a tombstone. Code and config files are never stored.
- Commits: `owner/repo@<sha>`. Text is the message and the changed file paths. A commit is
  stored once.
- Only what changed since the newest stored item is requested (`since`, from the DB itself).
  Per sweep and repo: up to 500 issues and 300 detailed commits, oldest first; the next sweep
  continues.
- A body or message that looks like it holds a secret (`common::secret::secret_body`) is
  replaced by `[본문 생략: ...]`; the title and metadata stay.
- Rate limits: waits on `Retry-After` or `X-RateLimit-Reset` (at most 15 minutes, else the next
  sweep retries). API version `2022-11-28`.
- Logs carry repo names, record ids and counts, never bodies.

Not collected: issue and review comments, other branches, deleted issues.

Details: `docs/architecture.md` (GitHub collector).

## Environment

| Key | Required | Note |
|---|---|---|
| `GITHUB_TOKEN` | yes | Fine-grained token with read-only access to the repositories (Contents, Issues, Pull requests, Metadata). |
| `GITHUB_REPOS` | no | `<project>:<owner>/<repo>,...`, e.g. `expo:School-of-Company/Expo-Client`. URLs are accepted. Use the same project names as Discord and Notion. Unset: every non-archived, non-fork repo of `GITHUB_ORG`, found again each sweep. |
| `GITHUB_ORG` | no | Default `School-of-Company`. Used only without `GITHUB_REPOS`. |
| `DATABASE_PATH` | no | Default `data/cookie.db`. |

## Test

```bash
cargo test -p collector-github
```

Tests cover the pure rules in `src/rules.rs` (config, text, secrets, file cap, time).
