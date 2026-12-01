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
    credits_for(MESSAGE_OVERHEAD_TOKENS + 1, 0, max, 0).units()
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
