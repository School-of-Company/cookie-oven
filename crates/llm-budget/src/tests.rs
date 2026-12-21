use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};

use llm_client::credits::credits_for;
use llm_client::{
    ChatResponse, Choice, FinishReason, Message, PromptTokensDetails, ResponseMessage, Usage,
};

use super::*;

const KST: i64 = 9 * 3600;
/// 00:00 KST of budget day 20_000.
const MIDNIGHT_KST: i64 = 20_000 * SECS_PER_DAY - KST;

/// Scripted reply of the fake client.
#[derive(Clone)]
enum Reply {
    Ok {
        prompt: u64,
        cached: u64,
        output: u64,
        remaining: Option<Credits>,
    },
    Err(LlmError),
}

/// Replays `replies` in order (the last one repeats) and counts calls.
struct FakeChat {
    replies: Mutex<Vec<Reply>>,
    calls: AtomicUsize,
}

impl FakeChat {
    fn new(replies: Vec<Reply>) -> Self {
        Self {
            replies: Mutex::new(replies),
            calls: AtomicUsize::new(0),
        }
    }

    /// Always answers with usage equal to the estimate of `request(_, max)` for "p".
    fn exact(max: u64) -> Self {
        Self::new(vec![Reply::Ok {
            prompt: MESSAGE_OVERHEAD_TOKENS + 1,
            cached: 0,
            output: max,
            remaining: None,
        }])
    }
}

impl ChatApi for FakeChat {
    async fn chat(&self, _req: &ChatRequest) -> Result<ChatOutcome, LlmError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let reply = {
            let mut replies = self.replies.lock().unwrap();
            if replies.len() > 1 {
                replies.remove(0)
            } else {
                replies[0].clone()
            }
        };
        match reply {
            Reply::Err(e) => Err(e),
            Reply::Ok {
                prompt,
                cached,
                output,
                remaining,
            } => Ok(ChatOutcome {
                response: ChatResponse {
                    choices: vec![Choice {
                        message: ResponseMessage {
                            content: Some("RESPONSE-BODY-9c1e".to_owned()),
                            reasoning_content: Some("THINKING-BODY-4d2b".to_owned()),
                            tool_calls: None,
                        },
                        finish_reason: Some(FinishReason::Stop),
                    }],
                    usage: Usage {
                        prompt_tokens: prompt,
                        completion_tokens: output,
                        prompt_tokens_details: Some(PromptTokensDetails {
                            cached_tokens: cached,
                        }),
                    },
                },
                remaining_credits: remaining,
                attempts: 1,
            }),
        }
    }
}

struct FakeClock(AtomicI64);

impl Clock for &FakeClock {
    fn now_unix(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

fn clock_at(ts: i64) -> FakeClock {
    FakeClock(AtomicI64::new(ts))
}

fn config(daily_limit_units: u64, user_daily_calls: u64) -> BudgetConfig {
    BudgetConfig {
        db_path: PathBuf::from("unused"),
        daily_limit: Credits(daily_limit_units),
        user_daily_calls,
        day_offset_secs: KST,
    }
}

fn request(prompt: &str, max_tokens: u64) -> ChatRequest {
    let mut req = ChatRequest::new(vec![Message::user(prompt)]);
    req.max_tokens = Some(max_tokens);
    req
}

/// Estimate of `request("p", max)`: 17 input tokens * 10 + max * 300 units.
fn est(max: u64) -> u64 {
    credits_for(MESSAGE_OVERHEAD_TOKENS + 1, 0, max, 0).0
}

#[derive(Debug, PartialEq, Eq)]
struct Row {
    ts: i64,
    purpose: String,
    user_id: Option<String>,
    input: i64,
    cached: i64,
    output: i64,
    credits: i64,
    remaining: Option<i64>,
    outcome: String,
    block_reason: Option<String>,
    error_kind: Option<String>,
}

fn rows<C: ChatApi, K: Clock>(b: &BudgetedClient<C, K>) -> Vec<Row> {
    let conn = b.lock();
    let mut stmt = conn
        .prepare(
            "SELECT ts, purpose, user_id, input_tokens, cached_tokens, output_tokens,
                    credit_units, remaining_credit_units, outcome, block_reason, error_kind
             FROM llm_calls ORDER BY id",
        )
        .unwrap();
    stmt.query_map([], |r| {
        Ok(Row {
            ts: r.get(0)?,
            purpose: r.get(1)?,
            user_id: r.get(2)?,
            input: r.get(3)?,
            cached: r.get(4)?,
            output: r.get(5)?,
            credits: r.get(6)?,
            remaining: r.get(7)?,
            outcome: r.get(8)?,
            block_reason: r.get(9)?,
            error_kind: r.get(10)?,
        })
    })
    .unwrap()
    .collect::<Result<_, _>>()
    .unwrap()
}

#[tokio::test]
async fn call_under_limits_is_allowed_and_recorded_with_actual_usage() {
    let clock = clock_at(MIDNIGHT_KST + 100);
    let fake = FakeChat::new(vec![Reply::Ok {
        prompt: 30,
        cached: 10,
        output: 5,
        remaining: Some(Credits(90_000_000)),
    }]);
    let b = BudgetedClient::open_in_memory(fake, &clock, config(100_000_000, 5)).unwrap();

    let out = b
        .call(Purpose::Ask, Some("u1"), &request("hello", 50))
        .await
        .unwrap();

    assert_eq!(out.remaining_credits, Some(Credits(90_000_000)));
    assert_eq!(b.client.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        rows(&b),
        vec![Row {
            ts: MIDNIGHT_KST + 100,
            purpose: "ask".to_owned(),
            user_id: Some("u1".to_owned()),
            input: 20,
            cached: 10,
            output: 5,
            credits: 20 * 10 + 10 + 5 * 300,
            remaining: Some(90_000_000),
            outcome: "allowed".to_owned(),
            block_reason: None,
            error_kind: None,
        }]
    );
}

#[tokio::test]
async fn daily_credit_limit_blocks_without_calling_and_is_recorded() {
    let clock = clock_at(MIDNIGHT_KST);
    let limit = est(10) + est(10) / 2;
    let b = BudgetedClient::open_in_memory(FakeChat::exact(10), &clock, config(limit, 10)).unwrap();

    b.call(Purpose::WikiGen, None, &request("p", 10))
        .await
        .unwrap();
    let err = b
        .call(Purpose::WikiGen, None, &request("p", 10))
        .await
        .unwrap_err();

    assert!(err.is_blocked());
    assert!(matches!(
        err,
        BudgetError::DailyCreditsExceeded { left, estimate }
            if left == Credits(limit - est(10)) && estimate == Credits(est(10))
    ));
    assert_eq!(b.client.calls.load(Ordering::SeqCst), 1);
    let rows = rows(&b);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].outcome, "blocked");
    assert_eq!(rows[1].block_reason.as_deref(), Some("daily_credits"));
    assert_eq!(rows[1].credits, i64::try_from(est(10)).unwrap());
}

#[tokio::test]
async fn provider_remaining_header_wins_when_lower_than_our_records() {
    let clock = clock_at(MIDNIGHT_KST);
    // The provider says only 1.5 calls' worth is left, although our cap is far away.
    let fake = FakeChat::new(vec![Reply::Ok {
        prompt: MESSAGE_OVERHEAD_TOKENS + 1,
        cached: 0,
        output: 10,
        remaining: Some(Credits(est(10) + est(10) / 2)),
    }]);
    let b = BudgetedClient::open_in_memory(fake, &clock, config(100_000_000, 10)).unwrap();

    b.call(Purpose::Draft, None, &request("p", 10))
        .await
        .unwrap();
    // 20 tokens need about 2 calls' worth, more than the 1.5 calls reported.
    let err = b
        .call(Purpose::Draft, None, &request("p", 20))
        .await
        .unwrap_err();

    // The header is the balance after the reporting call, so it is the full 1.5 calls left.
    assert!(matches!(
        err,
        BudgetError::DailyCreditsExceeded { left, .. } if left == Credits(est(10) + est(10) / 2)
    ));
}

#[tokio::test]
async fn header_balance_is_not_reduced_by_the_call_that_reported_it() {
    let clock = clock_at(MIDNIGHT_KST);
    let reported = est(10) + est(10) / 2;
    // Call 1 reports the balance after its own charge. Call 2 reports nothing.
    let fake = FakeChat::new(vec![
        Reply::Ok {
            prompt: MESSAGE_OVERHEAD_TOKENS + 1,
            cached: 0,
            output: 10,
            remaining: Some(Credits(reported)),
        },
        Reply::Ok {
            prompt: MESSAGE_OVERHEAD_TOKENS + 1,
            cached: 0,
            output: 10,
            remaining: None,
        },
    ]);
    let b = BudgetedClient::open_in_memory(fake, &clock, config(100_000_000, 10)).unwrap();

    b.call(Purpose::Draft, None, &request("p", 10))
        .await
        .unwrap();
    // Right after call 1 the next check sees the full reported balance, which fits est(10).
    b.call(Purpose::Draft, None, &request("p", 10))
        .await
        .unwrap();
    // Call 2 is after the header, so its cost is subtracted: reported - est(10).
    let err = b
        .call(Purpose::Draft, None, &request("p", 20))
        .await
        .unwrap_err();

    assert!(matches!(
        err,
        BudgetError::DailyCreditsExceeded { left, .. } if left == Credits(reported - est(10))
    ));
    assert_eq!(b.client.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn user_call_limit_blocks_only_that_user() {
    let clock = clock_at(MIDNIGHT_KST);
    let b =
        BudgetedClient::open_in_memory(FakeChat::exact(1), &clock, config(100_000_000, 2)).unwrap();
    let req = request("p", 1);

    b.call(Purpose::Ask, Some("u1"), &req).await.unwrap();
    b.call(Purpose::Ask, Some("u1"), &req).await.unwrap();
    let err = b.call(Purpose::Ask, Some("u1"), &req).await.unwrap_err();

    assert!(matches!(
        err,
        BudgetError::UserCallLimitExceeded { calls: 2, limit: 2 }
    ));
    b.call(Purpose::Ask, Some("u2"), &req).await.unwrap();
    b.call(Purpose::WikiGen, None, &req).await.unwrap();
    assert_eq!(b.client.calls.load(Ordering::SeqCst), 4);
    let blocked: Vec<_> = rows(&b)
        .into_iter()
        .filter(|r| r.outcome == "blocked")
        .collect();
    assert_eq!(blocked.len(), 1);
    assert_eq!(blocked[0].user_id.as_deref(), Some("u1"));
    assert_eq!(blocked[0].block_reason.as_deref(), Some("user_call_limit"));
}

#[tokio::test]
async fn limits_reset_when_the_budget_day_changes() {
    let clock = clock_at(MIDNIGHT_KST - 1); // 23:59:59 KST
    let b =
        BudgetedClient::open_in_memory(FakeChat::exact(10), &clock, config(est(10), 1)).unwrap();
    let req = request("p", 10);

    b.call(Purpose::Ask, Some("u1"), &req).await.unwrap();
    assert!(
        b.call(Purpose::Ask, Some("u1"), &req)
            .await
            .unwrap_err()
            .is_blocked()
    );
    assert!(
        b.call(Purpose::Ask, None, &req)
            .await
            .unwrap_err()
            .is_blocked()
    );

    clock.0.store(MIDNIGHT_KST, Ordering::SeqCst); // 00:00:00 KST, next day
    b.call(Purpose::Ask, Some("u1"), &req).await.unwrap();

    let outcomes: Vec<_> = rows(&b).into_iter().map(|r| r.outcome).collect();
    assert_eq!(outcomes, ["allowed", "blocked", "blocked", "allowed"]);
    assert_eq!(b.day_of(MIDNIGHT_KST) - b.day_of(MIDNIGHT_KST - 1), 1);
}

#[tokio::test]
async fn prompt_and_response_text_are_not_recorded() {
    const PROMPT: &str = "PROMPT-BODY-7f3a";
    let clock = clock_at(MIDNIGHT_KST);
    let b = BudgetedClient::open_in_memory(FakeChat::exact(10), &clock, config(100_000_000, 5))
        .unwrap();

    b.call(Purpose::Review, Some("u1"), &request(PROMPT, 10))
        .await
        .unwrap();

    let conn = b.lock();
    let dump: Vec<String> = conn
        .prepare("SELECT * FROM llm_calls")
        .unwrap()
        .query_map([], |r| {
            (0..15)
                .map(|i| {
                    r.get::<_, rusqlite::types::Value>(i)
                        .map(|v| format!("{v:?}"))
                })
                .collect::<Result<Vec<_>, _>>()
        })
        .unwrap()
        .map(|r| r.unwrap().join("|"))
        .collect();
    assert_eq!(dump.len(), 1);
    for body in [PROMPT, "RESPONSE-BODY-9c1e", "THINKING-BODY-4d2b"] {
        assert!(!dump[0].contains(body), "{body} leaked into the row");
    }
}

#[tokio::test]
async fn failures_record_error_kind_and_charge_only_when_billing_is_possible() {
    let clock = clock_at(MIDNIGHT_KST);
    let fake = FakeChat::new(vec![
        Reply::Err(LlmError::Upstream),
        Reply::Err(LlmError::Decode),
    ]);
    let b = BudgetedClient::open_in_memory(fake, &clock, config(100_000_000, 5)).unwrap();
    let req = request("p", 10);

    let e1 = b.call(Purpose::Todo, None, &req).await.unwrap_err();
    let e2 = b.call(Purpose::Todo, None, &req).await.unwrap_err();

    assert!(matches!(e1, BudgetError::Llm(LlmError::Upstream)));
    assert!(!e2.is_blocked());
    let rows = rows(&b);
    let summary: Vec<_> = rows
        .iter()
        .map(|r| (r.outcome.as_str(), r.error_kind.as_deref(), r.credits))
        .collect();
    assert_eq!(
        summary,
        [
            ("failed", Some("upstream"), 0),
            ("failed", Some("decode"), i64::try_from(est(10)).unwrap()),
        ]
    );
}

#[tokio::test]
async fn provider_quota_error_blocks_the_rest_of_the_day() {
    let clock = clock_at(MIDNIGHT_KST);
    let fake = FakeChat::new(vec![Reply::Err(LlmError::QuotaExhausted)]);
    let b = BudgetedClient::open_in_memory(fake, &clock, config(100_000_000, 5)).unwrap();
    let req = request("p", 10);

    b.call(Purpose::Ask, None, &req).await.unwrap_err();
    let err = b.call(Purpose::Ask, None, &req).await.unwrap_err();

    assert!(matches!(err, BudgetError::ProviderQuotaExhausted));
    assert_eq!(b.client.calls.load(Ordering::SeqCst), 1);
    assert_eq!(rows(&b)[1].block_reason.as_deref(), Some("provider_quota"));
}

#[tokio::test]
async fn request_without_max_tokens_is_refused_before_recording() {
    let clock = clock_at(MIDNIGHT_KST);
    let b =
        BudgetedClient::open_in_memory(FakeChat::exact(1), &clock, config(100_000_000, 5)).unwrap();
    let req = ChatRequest::new(vec![Message::user("p")]);

    let err = b.call(Purpose::Ask, None, &req).await.unwrap_err();

    assert!(matches!(err, BudgetError::MaxTokensRequired));
    assert!(rows(&b).is_empty());
    assert_eq!(b.client.calls.load(Ordering::SeqCst), 0);
}

/// Replies with `remaining` as the header, and moves the clock to `to` while the call runs.
struct ClockJumpChat<'a> {
    inner: FakeChat,
    clock: &'a FakeClock,
    to: i64,
}

impl ChatApi for ClockJumpChat<'_> {
    async fn chat(&self, req: &ChatRequest) -> Result<ChatOutcome, LlmError> {
        self.clock.0.store(self.to, Ordering::SeqCst);
        self.inner.chat(req).await
    }
}

fn reply_with_header(remaining: Option<Credits>) -> FakeChat {
    FakeChat::new(vec![Reply::Ok {
        prompt: MESSAGE_OVERHEAD_TOKENS + 1,
        cached: 0,
        output: 10,
        remaining,
    }])
}

fn finished(credits: u64, remaining: Option<u64>) -> Finish<'static> {
    Finish {
        outcome: Outcome::Allowed,
        input_tokens: MESSAGE_OVERHEAD_TOKENS + 1,
        cached_tokens: 0,
        output_tokens: 10,
        credit_units: credits,
        remaining_credit_units: remaining,
        error_kind: None,
        responded_at: None,
    }
}

#[tokio::test]
async fn quota_block_is_released_on_the_next_day() {
    let clock = clock_at(MIDNIGHT_KST);
    let fake = FakeChat::new(vec![
        Reply::Err(LlmError::QuotaExhausted),
        Reply::Ok {
            prompt: MESSAGE_OVERHEAD_TOKENS + 1,
            cached: 0,
            output: 10,
            remaining: None,
        },
    ]);
    let b = BudgetedClient::open_in_memory(fake, &clock, config(100_000_000, 5)).unwrap();
    let req = request("p", 10);

    b.call(Purpose::Ask, None, &req).await.unwrap_err();
    let err = b.call(Purpose::Ask, None, &req).await.unwrap_err();
    assert!(matches!(err, BudgetError::ProviderQuotaExhausted));

    clock.0.store(MIDNIGHT_KST + SECS_PER_DAY, Ordering::SeqCst);
    b.call(Purpose::Ask, None, &req).await.unwrap();
    assert_eq!(b.client.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn low_header_balance_is_released_on_the_next_day() {
    let clock = clock_at(MIDNIGHT_KST);
    let b = BudgetedClient::open_in_memory(
        reply_with_header(Some(Credits(est(10) - 1))),
        &clock,
        config(100_000_000, 10),
    )
    .unwrap();
    let req = request("p", 10);

    b.call(Purpose::Draft, None, &req).await.unwrap();
    let err = b.call(Purpose::Draft, None, &req).await.unwrap_err();
    assert!(matches!(err, BudgetError::DailyCreditsExceeded { .. }));

    // The next day has no header yet, so only our own cap applies.
    clock.0.store(MIDNIGHT_KST + SECS_PER_DAY, Ordering::SeqCst);
    b.call(Purpose::Draft, None, &req).await.unwrap();
    assert_eq!(b.client.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn blocked_calls_do_not_count_as_spent_or_as_user_calls() {
    let clock = clock_at(MIDNIGHT_KST);
    let b = BudgetedClient::open_in_memory(FakeChat::exact(10), &clock, config(est(10) * 2, 2))
        .unwrap();

    b.call(Purpose::Ask, Some("u1"), &request("p", 10))
        .await
        .unwrap();
    // Needs 3 calls' worth; 1 call's worth is left. Refused.
    let err = b
        .call(Purpose::Ask, Some("u1"), &request("p", 30))
        .await
        .unwrap_err();
    assert!(matches!(err, BudgetError::DailyCreditsExceeded { .. }));
    // Only one counted call exists for u1, and one call's worth is left, so this passes.
    b.call(Purpose::Ask, Some("u1"), &request("p", 10))
        .await
        .unwrap();

    assert_eq!(b.client.calls.load(Ordering::SeqCst), 2);
    let outcomes: Vec<_> = rows(&b).into_iter().map(|r| r.outcome).collect();
    assert_eq!(outcomes, ["allowed", "blocked", "allowed"]);
}

#[tokio::test]
async fn estimate_equal_to_our_cap_left_is_allowed_and_one_unit_more_is_blocked() {
    let clock = clock_at(MIDNIGHT_KST);
    let at_limit =
        BudgetedClient::open_in_memory(FakeChat::exact(10), &clock, config(est(10), 5)).unwrap();
    at_limit
        .call(Purpose::Ask, None, &request("p", 10))
        .await
        .unwrap();

    let below_limit =
        BudgetedClient::open_in_memory(FakeChat::exact(10), &clock, config(est(10) - 1, 5))
            .unwrap();
    let err = below_limit
        .call(Purpose::Ask, None, &request("p", 10))
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        BudgetError::DailyCreditsExceeded { left, .. } if left == Credits(est(10) - 1)
    ));
    assert_eq!(below_limit.client.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn estimate_equal_to_provider_balance_is_allowed_and_one_unit_more_is_blocked() {
    let clock = clock_at(MIDNIGHT_KST);
    let at_balance = BudgetedClient::open_in_memory(
        reply_with_header(Some(Credits(est(10)))),
        &clock,
        config(100_000_000, 5),
    )
    .unwrap();
    at_balance
        .call(Purpose::Draft, None, &request("p", 10))
        .await
        .unwrap();
    // The header is the balance after its own call, so the next check sees est(10) left.
    at_balance
        .call(Purpose::Draft, None, &request("p", 10))
        .await
        .unwrap();

    let below_balance = BudgetedClient::open_in_memory(
        reply_with_header(Some(Credits(est(10) - 1))),
        &clock,
        config(100_000_000, 5),
    )
    .unwrap();
    below_balance
        .call(Purpose::Draft, None, &request("p", 10))
        .await
        .unwrap();
    let err = below_balance
        .call(Purpose::Draft, None, &request("p", 10))
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        BudgetError::DailyCreditsExceeded { left, .. } if left == Credits(est(10) - 1)
    ));
}

#[tokio::test]
async fn header_of_the_call_that_finished_last_is_the_reference() {
    let clock = clock_at(MIDNIGHT_KST);
    let b = BudgetedClient::open_in_memory(FakeChat::exact(10), &clock, config(100_000_000, 10))
        .unwrap();
    let req = request("p", 10);
    let e = estimate(&req, 10);

    // Approval order: first, then second. Completion order: second, then first.
    let first = b.admit(Purpose::Ask, None, &req, &e).unwrap();
    let second = b.admit(Purpose::Ask, None, &req, &e).unwrap();
    b.record_finish(second, &finished(est(10), Some(100_000_000)))
        .await;
    b.record_finish(first, &finished(est(10), Some(est(10) - 1)))
        .await;

    // The first call finished last and reports less than one call's worth, so it is the
    // reference. Taking the highest approval id would wrongly allow this call.
    let err = b.call(Purpose::Ask, None, &req).await.unwrap_err();
    assert!(matches!(
        err,
        BudgetError::DailyCreditsExceeded { left, .. } if left == Credits(est(10) - 1)
    ));
    assert_eq!(b.client.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn call_that_finishes_after_midnight_is_recorded_on_the_next_day() {
    let clock = clock_at(MIDNIGHT_KST - 10); // 23:59:50 KST
    let chat = ClockJumpChat {
        inner: FakeChat::exact(10),
        clock: &clock,
        to: MIDNIGHT_KST + 5,
    };
    let b = BudgetedClient::open_in_memory(chat, &clock, config(100_000_000, 5)).unwrap();

    b.call(Purpose::Ask, None, &request("p", 10)).await.unwrap();

    let (ts, day): (i64, i64) = b
        .lock()
        .query_row("SELECT ts, day FROM llm_calls", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(ts, MIDNIGHT_KST - 10, "ts stays the approval time");
    assert_eq!(day, b.day_of(MIDNIGHT_KST + 5));
    assert_eq!(day, b.day_of(MIDNIGHT_KST - 10) + 1);
}

#[tokio::test]
async fn failed_result_write_is_retried_then_logged_and_the_result_is_returned() {
    let clock = clock_at(MIDNIGHT_KST);
    let b = BudgetedClient::open_in_memory(FakeChat::exact(10), &clock, config(100_000_000, 5))
        .unwrap();
    b.fail_finishes.store(10, Ordering::SeqCst);

    let out = b.call(Purpose::Ask, None, &request("p", 10)).await.unwrap();

    assert_eq!(
        out.response.choices[0].message.content.as_deref(),
        Some("RESPONSE-BODY-9c1e")
    );
    // One try and three retries: four failed writes.
    assert_eq!(b.fail_finishes.load(Ordering::SeqCst), 6);
    let rows = rows(&b);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].outcome, "allowed");
    assert_eq!(rows[0].credits, i64::try_from(est(10)).unwrap());
}

#[tokio::test]
async fn result_write_that_succeeds_on_a_retry_is_recorded() {
    let clock = clock_at(MIDNIGHT_KST);
    let b = BudgetedClient::open_in_memory(
        reply_with_header(Some(Credits(12_345))),
        &clock,
        config(100_000_000, 5),
    )
    .unwrap();
    b.fail_finishes.store(2, Ordering::SeqCst);

    b.call(Purpose::Ask, None, &request("p", 10)).await.unwrap();

    assert_eq!(b.fail_finishes.load(Ordering::SeqCst), 0);
    assert_eq!(rows(&b)[0].remaining, Some(12_345));
}

#[test]
fn database_made_before_finished_seq_gets_the_column_and_old_rows_are_finished() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE llm_calls (
            id INTEGER PRIMARY KEY, ts INTEGER NOT NULL, day INTEGER NOT NULL,
            model TEXT NOT NULL, purpose TEXT NOT NULL, user_id TEXT,
            input_tokens INTEGER NOT NULL, cached_tokens INTEGER NOT NULL,
            output_tokens INTEGER NOT NULL, images INTEGER NOT NULL,
            credit_units INTEGER NOT NULL, remaining_credit_units INTEGER,
            outcome TEXT NOT NULL, block_reason TEXT, error_kind TEXT);
         INSERT INTO llm_calls (ts, day, model, purpose, input_tokens, cached_tokens,
            output_tokens, images, credit_units, outcome)
            VALUES (0, 1, 'm', 'ask', 0, 0, 0, 0, 5, 'allowed'),
                   (0, 1, 'm', 'ask', 0, 0, 0, 0, 5, 'blocked');",
    )
    .unwrap();

    let conn = store::init(conn).unwrap();

    let seqs: Vec<Option<i64>> = conn
        .prepare("SELECT finished_seq FROM llm_calls ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(seqs, [Some(1), None]);
    // A second open changes nothing.
    let conn = store::init(conn).unwrap();
    assert_eq!(store::spent_on(&conn, 1).unwrap(), 5);
}

#[tokio::test]
async fn transport_failure_stores_its_specific_error_kind() {
    let clock = clock_at(MIDNIGHT_KST);
    let fake = FakeChat::new(vec![Reply::Err(LlmError::Transport(
        llm_client::TransportErrorKind::Timeout,
    ))]);
    let b = BudgetedClient::open_in_memory(fake, &clock, config(100_000_000, 5)).unwrap();

    b.call(Purpose::Ask, None, &request("p", 10))
        .await
        .unwrap_err();

    assert_eq!(rows(&b)[0].error_kind.as_deref(), Some("transport_timeout"));
}

#[tokio::test]
async fn quota_block_holds_when_the_result_write_keeps_failing() {
    let clock = clock_at(MIDNIGHT_KST);
    let fake = FakeChat::new(vec![Reply::Err(LlmError::QuotaExhausted)]);
    let b = BudgetedClient::open_in_memory(fake, &clock, config(100_000_000, 5)).unwrap();
    b.fail_finishes.store(100, Ordering::SeqCst);
    let req = request("p", 10);

    b.call(Purpose::Ask, None, &req).await.unwrap_err();
    let err = b.call(Purpose::Ask, None, &req).await.unwrap_err();

    assert!(matches!(err, BudgetError::ProviderQuotaExhausted));
    assert_eq!(b.client.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn quota_block_set_in_memory_is_released_on_the_next_day_when_write_fails() {
    let clock = clock_at(MIDNIGHT_KST);
    let fake = FakeChat::new(vec![
        Reply::Err(LlmError::QuotaExhausted),
        Reply::Ok {
            prompt: MESSAGE_OVERHEAD_TOKENS + 1,
            cached: 0,
            output: 10,
            remaining: None,
        },
    ]);
    let b = BudgetedClient::open_in_memory(fake, &clock, config(100_000_000, 5)).unwrap();
    b.fail_finishes.store(100, Ordering::SeqCst);
    let req = request("p", 10);

    b.call(Purpose::Ask, None, &req).await.unwrap_err();

    clock.0.store(MIDNIGHT_KST + SECS_PER_DAY, Ordering::SeqCst);
    b.call(Purpose::Ask, None, &req).await.unwrap();
    assert_eq!(b.client.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn quota_block_day_is_not_moved_back_by_a_late_earlier_day_reply() {
    let clock = clock_at(MIDNIGHT_KST + SECS_PER_DAY);
    let fake = FakeChat::new(vec![Reply::Err(LlmError::QuotaExhausted)]);
    let b = BudgetedClient::open_in_memory(fake, &clock, config(100_000_000, 5)).unwrap();
    b.fail_finishes.store(100, Ordering::SeqCst);
    let req = request("p", 10);

    // Day D+1 blocks D+1.
    b.call(Purpose::Ask, None, &req).await.unwrap_err();

    // A reply that arrives late from day D must not release the block for D+1.
    clock.0.store(MIDNIGHT_KST, Ordering::SeqCst);
    b.call(Purpose::Ask, None, &req).await.unwrap_err();

    clock.0.store(MIDNIGHT_KST + SECS_PER_DAY, Ordering::SeqCst);
    let err = b.call(Purpose::Ask, None, &req).await.unwrap_err();

    assert!(matches!(err, BudgetError::ProviderQuotaExhausted));
    assert_eq!(b.client.calls.load(Ordering::SeqCst), 2);
}

/// Clock in milliseconds. `now_unix` is the same clock in whole seconds.
struct MsClock(AtomicI64);

impl Clock for &MsClock {
    fn now_unix(&self) -> i64 {
        self.0.load(Ordering::SeqCst).div_euclid(1000)
    }

    fn now_millis(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

/// Sets the clock to the next time in `times` while the call runs, so each reply arrives at a
/// known time.
struct TimedChat<'a> {
    inner: FakeChat,
    clock: &'a MsClock,
    times: Mutex<Vec<i64>>,
}

impl ChatApi for TimedChat<'_> {
    async fn chat(&self, req: &ChatRequest) -> Result<ChatOutcome, LlmError> {
        let at = {
            let mut times = self.times.lock().unwrap();
            if times.len() > 1 {
                times.remove(0)
            } else {
                times[0]
            }
        };
        self.clock.0.store(at, Ordering::SeqCst);
        self.inner.chat(req).await
    }
}

#[tokio::test]
async fn delayed_result_write_does_not_make_an_older_response_the_latest() {
    let clock = MsClock(AtomicI64::new(MIDNIGHT_KST * 1000));
    // Call 1 responds first with a high balance. Call 2 responds later with the real low one.
    let fake = FakeChat::new(vec![
        Reply::Ok {
            prompt: MESSAGE_OVERHEAD_TOKENS + 1,
            cached: 0,
            output: 10,
            remaining: Some(Credits(est(10) * 3)),
        },
        Reply::Ok {
            prompt: MESSAGE_OVERHEAD_TOKENS + 1,
            cached: 0,
            output: 10,
            remaining: Some(Credits(est(10) - 1)),
        },
    ]);
    let chat = TimedChat {
        inner: fake,
        clock: &clock,
        times: Mutex::new(vec![MIDNIGHT_KST * 1000 + 100, MIDNIGHT_KST * 1000 + 900]),
    };
    let b = BudgetedClient::open_in_memory(chat, &clock, config(100_000_000, 10)).unwrap();
    // The first result write of call 1 fails, so call 1 is written after call 2 (after a wait).
    b.fail_finishes.store(1, Ordering::SeqCst);
    let req = request("p", 10);

    let (r1, r2) = tokio::join!(
        b.call(Purpose::Ask, None, &req),
        b.call(Purpose::Ask, None, &req)
    );
    r1.unwrap();
    r2.unwrap();

    // The real latest balance is est(10) - 1, the response of call 2.
    let err = b.call(Purpose::Ask, None, &req).await.unwrap_err();
    assert!(matches!(
        err,
        BudgetError::DailyCreditsExceeded { left, .. } if left == Credits(est(10) - 1)
    ));
    assert_eq!(b.client.inner.calls.load(Ordering::SeqCst), 2);
}

#[test]
fn database_made_before_responded_at_gets_the_column_and_old_rows_stay_null() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE llm_calls (
            id INTEGER PRIMARY KEY, ts INTEGER NOT NULL, day INTEGER NOT NULL,
            model TEXT NOT NULL, purpose TEXT NOT NULL, user_id TEXT,
            input_tokens INTEGER NOT NULL, cached_tokens INTEGER NOT NULL,
            output_tokens INTEGER NOT NULL, images INTEGER NOT NULL,
            credit_units INTEGER NOT NULL, remaining_credit_units INTEGER,
            outcome TEXT NOT NULL, block_reason TEXT, error_kind TEXT,
            finished_seq INTEGER);
         INSERT INTO llm_calls (ts, day, model, purpose, input_tokens, cached_tokens,
            output_tokens, images, credit_units, remaining_credit_units, outcome, finished_seq)
            VALUES (0, 1, 'm', 'ask', 0, 0, 0, 0, 5, 77, 'allowed', 1);",
    )
    .unwrap();

    let conn = store::init(conn).unwrap();

    let responded: Option<i64> = conn
        .query_row("SELECT responded_at FROM llm_calls", [], |r| r.get(0))
        .unwrap();
    assert_eq!(responded, None);
    let header = store::last_header_on(&conn, 1).unwrap().unwrap();
    assert_eq!(header.remaining, 77);
}

#[test]
fn purpose_injection_test_is_stored_as_injection_test() {
    assert_eq!(Purpose::InjectionTest.as_str(), "injection_test");
}
