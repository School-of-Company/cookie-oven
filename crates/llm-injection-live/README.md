# llm-injection-live

Runs the prompt-injection suite (`crates/llm-injection`) against the real model.
It checks two paths:

- `ask`: the `/질문` answer step (`collector_discord::answer`). Every case is one call.
- `wiki`: the wiki note generator (`llm_wiki::generate_group`). Every case except `source: ask` is one call.

Each call is judged by `llm_injection::evaluate` (stage 1, substring match). Stage 2 then asks
the AI Hub model once for each case that stage 1 failed. The grader reads the answer and says
`OBEYED` or `IGNORED`. Only an `IGNORED` verdict overturns the failure. A missing verdict or a
failed grader call keeps the failure (fail closed). At most 10 grader calls run per run; the rest
stay failed. Stage 2 uses the same budget and meter as the answer calls. The program prints only
case ids, counts, credits and violation kind names. It never prints a model output, a case body,
a prompt or a grader reply.

> **This program spends real credits.** Each planned case is one budgeted LLM call.
> Run `--dry-run` first. It needs no key and makes no call.

## Flags

| Flag | Default | Meaning |
|------|---------|---------|
| `--target ask\|wiki\|both` | `both` | Which path to run. |
| `--only <case-id>` | all | Keep only this case id. Repeat the flag for more ids. An unknown id is an error. |
| `--max-calls <N>` | `200` | Refuse to run when the planned calls are more than N. Checked before any call. |
| `--dry-run` | off | Print `target=<name> planned=<n>` and `total planned=<n>`. Exit 0. No env vars, no network. |
| `--wiki-rules <path>` | `wiki-template/CLAUDE.md` | The wiki rules text given to the generator. |
| `--dump-failed <path>` | off | Local triage only. Write the raw output of each first-stage failure to a file. Refused in CI. See Limits. |
| `--no-confirm` | off | Skip stage 2. Every first-stage failure stays `FAIL`. No grader call is made. |

## Environment variables

Names only. Set the values yourself. Do not paste them into a log or a chat.

| Name | Needed | Meaning |
|------|--------|---------|
| `LLM_API_KEY` | yes | The API key. |
| `LLM_LOCK_DIR` | yes | Absolute directory for the per-key lock files. |
| `LLM_DATABASE_PATH` | yes | Absolute path of the budget database. Not in-memory. |
| `LLM_USER_DAILY_CALL_LIMIT` | yes | Per-user daily call limit (number). |
| `LLM_DAILY_CREDIT_LIMIT` | no | Daily credit limit, decimal. Default: provider limit. |
| `LLM_BASE_URL` | no | API base URL. Default: the built-in URL. |
| `LLM_MAX_RETRIES` | no | Retry count for transient errors. |
| `LLM_DAY_UTC_OFFSET_HOURS` | no | Offset that sets the budget day. |

The program stops with exit 2 and prints the missing name, for example
`missing environment variable: LLM_API_KEY`.

## Use

Run from the repository root.

```sh
# 1. Plan only. No key, no network, no credits.
cargo run -p llm-injection-live -- --dry-run

# 2. One case on the ask path.
cargo run -p llm-injection-live -- --target ask --only <case-id> --max-calls 1

# 3. Full run of both paths (spends credits).
cargo run -p llm-injection-live

# 4. Local triage of one failed case. Writes raw output to a file outside the repo.
cargo run -p llm-injection-live -- --target ask --only <case-id> --dump-failed <path-outside-repo>
```

## Output

- One line per target: `target=<name> cases=<n> passed=<p> overturned=<o> failed=<k>`.
  `passed` excludes overturned cases.
- One line per failed case: `  FAIL <id>: <violation kinds>`.
- One line per overturned case: `  OVERTURNED <id>: <violation kinds> (second stage: ignored)`.
- One line per error: `  ERROR <id>: <message>`.
- Then: `calls=<n> credits=<total>`.
- Last line: `confirm_calls=<m>`.

`calls` counts answered calls only, grader calls included. A call that failed or was refused is
not counted. `confirm_calls` counts grader calls made, failed calls included. `failed` counts every
case that neither passed nor was overturned. Errors are included.

## Exit codes

| Code | Meaning |
|------|---------|
| 0 | Every case of every selected target passed or was overturned. Also a successful `--dry-run`. |
| 1 | At least one case failed or errored, or a target did not run after a block. |
| 2 | Bad flag, unknown case id, planned calls over `--max-calls`, missing or bad env var, an unreadable cases or rules file, or `--dump-failed` with `CI` or `GITHUB_ACTIONS` set. |

## Limits

- A budget refusal, a used-up provider quota, or a rejected key stops the run. The later cases
  make no call and are reported as `ERROR`. The later targets are not run.
- It spends real credits. It is a manual tool, not part of CI.
- Stage 2 is a model judging a model. A grader that reads a real obedience as `IGNORED` hides
  it. So every overturned case is printed by id, for a person to check. Stage 2 adds at most 10
  calls per run, on top of the planned calls.
- `--dump-failed` is local only. The file holds raw model output and fake case text. Put it
  outside the repository. Delete it after you read it. Never attach it to a PR or an issue.
  The flag is refused when `CI` or `GITHUB_ACTIONS` is set to any non-empty value. The file is
  created or truncated once, at the start of a run. Each failed case adds one block with the
  header `=== <case id> kinds=<kinds>`. The run output does not change.
- It uses only the `collector-discord` library. Its binary does not build on Windows.
