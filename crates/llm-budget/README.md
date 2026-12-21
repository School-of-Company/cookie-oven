# llm-budget

Credit limits and call records on top of `llm-client`.

## Use

```rust
use llm_budget::{BudgetConfig, BudgetedClient, Purpose, SystemClock};

let budget = BudgetedClient::open(llm_client, SystemClock, BudgetConfig::from_env()?)?;
let out = budget.call(Purpose::Ask, Some(discord_user_id), &req).await?;
// Err(e) with e.is_blocked() == true: a limit refused the call; the client was not called.
```

`req.max_tokens` must be set (`BudgetError::MaxTokensRequired` otherwise), because the
check charges the full output.

## Checks, per budget day

A budget day starts at 00:00 in `LLM_DAY_UTC_OFFSET_HOURS` (default KST). AI Hub resets its
usage every day at 00:00 KST, so the default offset of 9 hours matches it (confirmed on the AI
Hub screen). A call counts on the day it finishes. Its checks use the day it was approved.
Checks run in this order:

1. The provider answered `insufficient_quota` today -> blocked (`provider_quota`). The
   process that got that answer also blocks in memory, even if its record could not be
   written. This memory is per process only. Other processes see the block only through the
   database row.
2. `user_id` set and that user already made `LLM_USER_DAILY_CALL_LIMIT` calls -> blocked
   (`user_call_limit`). Calls without a user skip this check.
3. The estimate is larger than the credits left -> blocked (`daily_credits`). Credits left =
   min(`LLM_DAILY_CREDIT_LIMIT` - our records of the day, last `X-RateLimit-Remaining-Credits`
   of the day - calls of the day that are still running or finished after that header).

The header is the balance after its own call's charge (non-streamed responses; `llm-client`
does not stream). So the header's call is not subtracted again. If streaming is added, a
streamed header shows the balance before its own charge, and this rule must be checked again.

The header used is the one whose response arrived last (`responded_at`, in ms). Ties and rows
from before that column use the completion order (`finished_seq`). Not the latest approval.

The estimate (see `src/estimate.rs` for the reasons) is 1 token per character plus 16 per
message, all as new input, plus `max_tokens` output, plus 30 credits per image.

The check and the insert run in one immediate SQLite transaction. A running call counts with
its estimate until it returns.

The result write has its own transaction. A failed write is retried 3 times, after waits of
50 ms, 100 ms and 200 ms. If every try fails, an `error` log line gives the call id and the
error only. The caller still gets the call's result.

## `llm_calls` table

One row per attempt, in its own SQLite file (`LLM_DATABASE_PATH`). Credit columns are units of
1/10,000 credit.

| Column | Meaning |
|---|---|
| `ts`, `day` | `ts`: Unix seconds (UTC) of approval. `day`: budget day of completion (of approval while running or blocked) |
| `model`, `purpose`, `user_id` | `purpose`: `wiki_gen`, `ask`, `todo`, `review`, `draft`, `injection_test`. `user_id` may be NULL. |
| `input_tokens`, `cached_tokens`, `output_tokens`, `images` | Actual usage; the estimate while running or when blocked |
| `credit_units` | Actual cost; the estimate when blocked; 0 for a failure the provider does not bill, the estimate when it may have billed |
| `remaining_credit_units` | `X-RateLimit-Remaining-Credits` of the response |
| `outcome` | `allowed`, `failed`, `blocked` |
| `responded_at` | Unix milliseconds when the response arrived. NULL for rows from before this column, and while running or when blocked. |
| `finished_seq` | Completion order in this database. NULL while running or when blocked. |
| `block_reason`, `error_kind` | Why it was blocked; `LlmError::kind()` of a failure |

Prompt and response text are never stored or logged.

A database created before `finished_seq` gets the column when it opens. Its existing rows are
marked finished in id order.

## Environment

Read with `std::env` only. There is no `.env` loading.

| Variable | Required | Default |
|---|---|---|
| `LLM_DATABASE_PATH` | yes | No default. Must be an absolute path. Every process must use the same file. |
| `LLM_DAILY_CREDIT_LIMIT` | no | `10000` (provider limit) |
| `LLM_USER_DAILY_CALL_LIMIT` | yes | - |
| `LLM_DAY_UTC_OFFSET_HOURS` | no | `9` |

## Test

```bash
cargo test -p llm-budget
```
