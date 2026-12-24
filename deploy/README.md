# deploy

How the server (`ssh.gsmsv.site`, Ubuntu 22.04, user `ubuntu`) runs cookie and the Hermes bots
(#77). Secrets are not here; this folder only records what was set up by hand so it can be
rebuilt. Keep it in sync when the server changes.

## Layout on the server

| Path | What |
|---|---|
| `/opt/cookie/src` | this repo, `main`; `cargo build --release` here |
| `/opt/cookie/bin` | `collector-{discord,notion,github}`, `cookie-mcp`, `llm-proxy` copied from `target/release` |
| `/opt/cookie/data` | `cookie.db` (WAL), `attachments/`, `llm-locks/` |
| `/opt/cookie/config` | symlink to `src/config` (`project-aliases.txt`) |
| `/opt/cookie/.env` | collector env (600). `LLM_API_KEY=via-proxy`, `LLM_BASE_URL=http://127.0.0.1:8090` |
| `/opt/cookie/llm-proxy.env` | the only copy of the school LLM key (600) |
| `/opt/cookie/backups` | daily `sqlite3 .backup`, one file per weekday |
| `~/.hermes` | Hermes v0.23.6 (`install.sh --non-interactive --skip-browser --skip-computer-use --no-gateway-service`) |
| `~/.hermes/profiles/{macaron,cake,waffle}` | the three planning bots |
| `~/hermes-work` | coding workspace mounted into the sandbox as `/workspace` |

## Services

| Unit | File |
|---|---|
| `cookie-discord`, `cookie-notion`, `cookie-github` | `systemd/` → `/etc/systemd/system/` |
| `llm-proxy` | `systemd/llm-proxy.service` |
| `hermes-gateway` (user unit, linger on) | made by `hermes gateway install`; one process serves all four profiles |

Cron (`crontab -l`): `17 4 * * * sqlite3 /opt/cookie/data/cookie.db ".backup /opt/cookie/backups/cookie-$(date +\%u).db"`.

## Docker sandbox

`sandbox/Dockerfile` → `docker build -t cookie-sandbox:1 ~/cookie-sandbox`. The VM's MTU is 1400,
so `/etc/docker/daemon.json` is `{"mtu": 1400}`; with the default 1500, HTTPS from containers hangs.

## Hermes settings changed from the defaults

`~/.hermes/config.yaml` (profiles copy it, then differ as noted):

| Key | Value | Why |
|---|---|---|
| model | custom provider "쿠키", `base_url: http://127.0.0.1:8090/v1`, `flash-next`, Chat Completions, context 200000 | school AI Hub through `llm-proxy` |
| `terminal.backend` | `docker`, image `cookie-sandbox:1`, `cwd: /workspace`, `docker_volumes: ["/home/ubuntu/hermes-work:/workspace"]`, `docker_run_as_host_user: true`, `docker_forward_env: ["GH_TOKEN"]` | commands never see `/opt/cookie` or keys |
| `platform_toolsets.discord` | default: `[terminal, file, web, todo, delegation, skills]`; profiles: `[web, todo, skills]` | coding only for 카라멜, in the sandbox |
| `delegation.max_iterations` | 30 | short child runs (one LLM call at a time) |
| `gateway.bot_loop_guard.max_hops` | 8 | room for a meeting between bots |
| `discord.gateway_restart_notification` | false | no restart notices in channels |
| `display.tool_progress`, `display.interim_assistant_messages` | `"off"`, false | Discord shows final answers only, no tool bubbles |
| `custom_providers[쿠키].extra_body` | `temperature: 0.6`, `top_p: 0.9`, `chat_template_kwargs: {enable_thinking: false}` | steadier Korean, fewer stray Chinese tokens; no thinking tokens (#84 experiment, revert if quality drops) |
| `display.busy_input_mode` | `queue` | a new message waits for the running turn instead of aborting it; aborted turns leave `[interrupt: …]` in history, which the model then copies |
| `platforms.discord.allow_silence` | true | `[SILENT]` stays silent even when the bot was mentioned or replied to |
| `discord.history_backfill_limit` | 20 | bots re-read fewer old messages per turn (#84) |
| `compression.proactive_prune_tokens`, `compression.idle_compact_after_seconds` | 48000, 1800 | old tool output and stale threads are not re-billed every turn (#84) |
| `skills.creation_nudge_interval`, `memory.nudge_interval` | 0 | no background self-review: bots must not patch or create skills; skills are curated here |
| `mcp_servers.cookie` | `command: /opt/cookie/bin/cookie-mcp`, `cwd: /opt/cookie`; default profile (카라멜) only: `args: ["--allow-propose"]` | cookie records read-only; 카라멜 may also add to-do candidates for the approval cards |
| `mcp_servers.hub` | `url: <HUB_BASE_URL>/mcp`, `Authorization: Bearer ${HUB_READ_TOKEN}`, `MCP-Protocol-Version: 2025-06-18`, `tools.include: [list_projects, get_project, search, get_task, list_my_tasks]` | fewer tools for a small model |

`~/.hermes/.env` and each profile `.env` (names only): `DISCORD_BOT_TOKEN` (one bot per profile),
`DISCORD_ALLOWED_USERS` (the owner), `DISCORD_ALLOWED_CHANNELS` (idea channel and a test channel;
DMs always pass), `DISCORD_REQUIRE_MENTION=true`, `DISCORD_ALLOW_BOTS=mentions`,
`HUB_READ_TOKEN`, the custom provider key (`via-proxy`), `GH_TOKEN` (default profile only, for PRs; not set yet).

Personas: each `SOUL.md` is `hermes/souls/<name>.md` followed by `hermes/souls/_team.md` (team ids and meeting rules):
`cat souls/caramel.md souls/_team.md > ~/.hermes/SOUL.md`, and `souls/<p>.md` + `_team.md` → `~/.hermes/profiles/<p>/SOUL.md`.
They are in English to save tokens; the bots still answer in Korean.

Skill: `hermes/skills/caramel-product-pipeline.md` → `~/.hermes/skills/cookie/caramel-product-pipeline/SKILL.md`:
ideas → PRD → design → tasks, an owner gate after each stage, documents saved in `~/hermes-work/caramel-lab/<slug>/`.
Role skills (compact English adaptations of phuryn/pm-skills, MIT), one folder per bot under `hermes/skills/`:
`caramel/` → `~/.hermes/skills/cookie/<name>/SKILL.md`; `macaron|cake|waffle/` → `~/.hermes/profiles/<p>/skills/cookie/<name>/SKILL.md`.
The builtin `grounded-citations` skill is used by every bot for sources.

## After changing

```bash
sudo systemctl restart cookie-discord cookie-notion cookie-github llm-proxy
systemctl --user restart hermes-gateway
journalctl -u cookie-discord -f ; journalctl --user -u hermes-gateway -f
```

## LLM credits (#84)

- `llm-proxy` refuses `X-Cookie-Priority: batch` calls (429) once the key reports fewer remaining credits than `LLM_PROXY_BATCH_FLOOR` (default 4000) for the KST day. People keep that share.
- Each proxied call logs `tokens_in`, `tokens_out`, `credits_left` and `interactive`. Daily view: `journalctl -u llm-proxy --since today -o cat | grep proxied`.
- `deploy/wiki-nightly.sh` (cron `0 17 * * *`, 02:00 KST) runs the wiki generator in runs of 30 records from `WIKI_SINCE` (default 2026-11-01) on, at most 6 runs, with `LLM_PRIORITY=batch`, its own cap `LLM_DAILY_CREDIT_LIMIT=3000` and `LLM_WIKI_MAX_TOKENS=8192` (`WIKI_MAX_TOKENS`; the code default is 8192 since 2026-12-24, #36, and 4096 cut off big groups, #26). Each run commits, so a quota stop loses one small run only. Log: `/opt/cookie/data/wiki-nightly.log`.
