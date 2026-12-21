//! Credit limits and call records on top of `llm-client`.
//!
//! [`BudgetedClient`] wraps any [`ChatApi`] (in production, `llm_client::LlmClient`). Before
//! each call it checks, per budget day: the provider quota, the per-user call limit, and the
//! remaining credits. It writes one `llm_calls` row per attempt (allowed, failed or blocked).
//! Prompt and response text never reach the row or the logs.

mod config;
mod estimate;
mod store;

#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use llm_client::{ChatApi, ChatOutcome, ChatRequest, Credits, LlmError};
use rusqlite::{Connection, TransactionBehavior};

pub use config::{
    BudgetConfig, ConfigError, ENV_DAILY_CREDIT_LIMIT, ENV_DAY_OFFSET, ENV_DB_PATH,
    ENV_USER_DAILY_CALLS,
};
pub use estimate::{Estimate, MESSAGE_OVERHEAD_TOKENS, estimate};

use store::{CallRow, Finish, Outcome};

const SECS_PER_DAY: i64 = 86_400;
/// Retries after a failed result write, and the first wait before the first retry (doubles).
const FINISH_RETRIES: u32 = 3;
const FINISH_RETRY_DELAY: Duration = Duration::from_millis(50);

/// What a call is for. Stored as the `purpose` column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    WikiGen,
    Ask,
    Todo,
    Review,
    Draft,
    InjectionTest,
}

impl Purpose {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::WikiGen => "wiki_gen",
            Self::Ask => "ask",
            Self::Todo => "todo",
            Self::Review => "review",
            Self::Draft => "draft",
            Self::InjectionTest => "injection_test",
        }
    }
}

/// Source of "now". Inject a fake one to test day boundaries.
pub trait Clock {
    /// Unix seconds, UTC.
    fn now_unix(&self) -> i64;

    /// Unix milliseconds, UTC. Orders provider responses. Defaults to whole seconds.
    fn now_millis(&self) -> i64 {
        self.now_unix().saturating_mul(1000)
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_unix(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
    }

    fn now_millis(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum BudgetError {
    #[error("daily credit limit: {left} left, call may cost {estimate}")]
    DailyCreditsExceeded { left: Credits, estimate: Credits },
    #[error("user daily LLM call limit reached: {calls} of {limit}")]
    UserCallLimitExceeded { calls: u64, limit: u64 },
    #[error("provider quota already exhausted today")]
    ProviderQuotaExhausted,
    #[error("max_tokens must be set so the cost can be bounded")]
    MaxTokensRequired,
    #[error(transparent)]
    Llm(#[from] LlmError),
    #[error("create LLM database directory")]
    CreateDir(#[source] std::io::Error),
    #[error("LLM call store error")]
    Store(#[from] rusqlite::Error),
}

impl BudgetError {
    /// True when a limit refused the call (and a `blocked` row was written).
    pub fn is_blocked(&self) -> bool {
        matches!(
            self,
            Self::DailyCreditsExceeded { .. }
                | Self::UserCallLimitExceeded { .. }
                | Self::ProviderQuotaExhausted
        )
    }

    fn block_reason(&self) -> &'static str {
        match self {
            Self::DailyCreditsExceeded { .. } => "daily_credits",
            Self::UserCallLimitExceeded { .. } => "user_call_limit",
            _ => "provider_quota",
        }
    }
}

/// Wraps a [`ChatApi`] with credit checks and call records.
pub struct BudgetedClient<C, K = SystemClock> {
    client: C,
    clock: K,
    config: BudgetConfig,
    conn: Mutex<Connection>,
    /// Budget day of the last `QuotaExhausted` answer seen by this process. Set before the
    /// result is written, so a failed write cannot lose the block. Per process only.
    quota_blocked_day: Mutex<Option<i64>>,
    /// Test seam: the next this-many result writes fail.
    #[cfg(test)]
    fail_finishes: AtomicUsize,
}

impl<C: ChatApi, K: Clock> BudgetedClient<C, K> {
    /// Opens (creating the parent directory and table if needed) `config.db_path`.
    pub fn open(client: C, clock: K, config: BudgetConfig) -> Result<Self, BudgetError> {
        if let Some(dir) = config
            .db_path
            .parent()
            .filter(|d| !d.as_os_str().is_empty())
        {
            std::fs::create_dir_all(dir).map_err(BudgetError::CreateDir)?;
        }
        tracing::info!(db_path = %config.db_path.display(), "LLM budget database path");
        let conn = store::init(Connection::open(&config.db_path)?)?;
        Ok(Self::with_connection(client, clock, config, conn))
    }

    /// Uses an in-memory database; `config.db_path` is ignored.
    pub fn open_in_memory(client: C, clock: K, config: BudgetConfig) -> Result<Self, BudgetError> {
        let conn = store::init(Connection::open_in_memory()?)?;
        Ok(Self::with_connection(client, clock, config, conn))
    }

    fn with_connection(client: C, clock: K, config: BudgetConfig, conn: Connection) -> Self {
        Self {
            client,
            clock,
            config,
            conn: Mutex::new(conn),
            quota_blocked_day: Mutex::new(None),
            #[cfg(test)]
            fail_finishes: AtomicUsize::new(0),
        }
    }

    /// Checks the limits, records the attempt, calls the client, then records the result.
    ///
    /// A refused call returns an error for which [`BudgetError::is_blocked`] is true and leaves
    /// a `blocked` row; the client is not called. `user_id` is `None` for calls no user asked
    /// for (e.g. wiki generation); those skip the per-user limit.
    pub async fn call(
        &self,
        purpose: Purpose,
        user_id: Option<&str>,
        req: &ChatRequest,
    ) -> Result<ChatOutcome, BudgetError> {
        let max_tokens = req.max_tokens.ok_or(BudgetError::MaxTokensRequired)?;
        let est = estimate(req, max_tokens);
        let id = self.admit(purpose, user_id, req, &est)?;

        // The DB lock is not held across the await.
        let result = self.client.chat(req).await;
        // Taken on arrival, before any result write can wait. It orders the header balances.
        let responded_at = Some(self.clock.now_millis());

        let finish = match &result {
            Ok(out) => {
                let u = &out.response.usage;
                Finish {
                    outcome: Outcome::Allowed,
                    input_tokens: u.new_input_tokens(),
                    cached_tokens: u.cached_tokens(),
                    output_tokens: u.completion_tokens,
                    credit_units: u.credits(est.images).0,
                    remaining_credit_units: out.remaining_credits.map(|c| c.0),
                    error_kind: None,
                    responded_at,
                }
            }
            Err(e) => Finish {
                outcome: Outcome::Failed,
                input_tokens: 0,
                cached_tokens: 0,
                output_tokens: 0,
                // Unknown real cost: keep the worst case when the provider may have billed.
                credit_units: if e.may_have_charged() {
                    est.credits.0
                } else {
                    0
                },
                remaining_credit_units: None,
                error_kind: Some(e.kind()),
                responded_at,
            },
        };
        if matches!(result, Err(LlmError::QuotaExhausted)) {
            // Keeps the later day. A late reply from an earlier day must not shorten the block.
            let day = self.day_of(self.clock.now_unix());
            let mut blocked = self
                .quota_blocked_day
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            *blocked = Some(blocked.map_or(day, |old| old.max(day)));
        }
        self.record_finish(id, &finish).await;
        Ok(result?)
    }

    /// Writes the result of call `id`. A failed write is retried [`FINISH_RETRIES`] times with
    /// a growing wait. If every try fails, the row keeps its estimate and an error is logged
    /// (id and error only). The caller still gets the call's result.
    async fn record_finish(&self, id: i64, finish: &Finish<'_>) {
        // The row moves to the day of completion, not of approval.
        let day = self.day_of(self.clock.now_unix());
        let mut delay = FINISH_RETRY_DELAY;
        for attempt in 0..=FINISH_RETRIES {
            match self.write_finish(id, finish, day) {
                Ok(()) => return,
                Err(e) if attempt < FINISH_RETRIES => {
                    tracing::warn!(id, error = %e, "llm call record update failed, retrying");
                    // The DB lock is released before this await.
                    tokio::time::sleep(delay).await;
                    delay *= 2;
                }
                Err(e) => {
                    // The row keeps its estimate, which is never below the real cost of this call.
                    tracing::error!(id, error = %e, "llm call result not recorded");
                }
            }
        }
    }

    fn write_finish(&self, id: i64, finish: &Finish<'_>, day: i64) -> rusqlite::Result<()> {
        self.check_injected_failure()?;
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        store::finish(&tx, id, finish, day)?;
        tx.commit()
    }

    #[cfg(test)]
    fn check_injected_failure(&self) -> rusqlite::Result<()> {
        let hit = self
            .fail_finishes
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok();
        if hit {
            Err(rusqlite::Error::QueryReturnedNoRows)
        } else {
            Ok(())
        }
    }

    #[cfg(not(test))]
    fn check_injected_failure(&self) -> rusqlite::Result<()> {
        Ok(())
    }

    /// Budget day index for a unix time.
    pub fn day_of(&self, ts: i64) -> i64 {
        (ts + self.config.day_offset_secs).div_euclid(SECS_PER_DAY)
    }

    /// Credits still available on `day`: the smaller of our own cap minus our records, and the
    /// provider's balance. The provider balance is the header with the latest finish on `day`,
    /// minus every call on `day` that is still running or finished after that header.
    ///
    /// A non-streamed response reports the balance after its own charge, so the header row is
    /// not subtracted again. `llm-client` does not stream. If streaming is added, a streamed
    /// header shows the balance before its own charge, and this rule must be checked again.
    fn credits_left(&self, conn: &Connection, day: i64) -> rusqlite::Result<Credits> {
        let ours = self
            .config
            .daily_limit
            .saturating_sub(Credits(store::spent_on(conn, day)?));
        let provider = match store::last_header_on(conn, day)? {
            Some(header) => Credits(header.remaining)
                .saturating_sub(Credits(store::spent_after_header(conn, day, &header)?)),
            None => ours,
        };
        Ok(ours.min(provider))
    }

    /// Decides and records in one immediate transaction, so concurrent calls (in this or
    /// another process) cannot both take the last credits.
    fn admit(
        &self,
        purpose: Purpose,
        user_id: Option<&str>,
        req: &ChatRequest,
        est: &Estimate,
    ) -> Result<i64, BudgetError> {
        let ts = self.clock.now_unix();
        let day = self.day_of(ts);

        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let user_calls = match user_id {
            Some(user) => store::user_calls_on(&tx, day, user)?,
            None => 0,
        };
        let left = self.credits_left(&tx, day)?;
        let memory_blocked = *self
            .quota_blocked_day
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            == Some(day);
        let refusal = if memory_blocked || store::quota_exhausted_on(&tx, day)? {
            Some(BudgetError::ProviderQuotaExhausted)
        } else if user_id.is_some() && user_calls >= self.config.user_daily_calls {
            Some(BudgetError::UserCallLimitExceeded {
                calls: user_calls,
                limit: self.config.user_daily_calls,
            })
        } else if est.credits > left {
            Some(BudgetError::DailyCreditsExceeded {
                left,
                estimate: est.credits,
            })
        } else {
            None
        };

        let block_reason = refusal.as_ref().map(BudgetError::block_reason);
        let id = store::insert(
            &tx,
            &CallRow {
                ts,
                day,
                model: req.model.clone(),
                purpose: purpose.as_str(),
                user_id: user_id.map(str::to_owned),
                input_tokens: est.input_tokens,
                cached_tokens: 0,
                output_tokens: est.output_tokens,
                images: est.images,
                credit_units: est.credits.0,
                outcome: if refusal.is_some() {
                    Outcome::Blocked
                } else {
                    Outcome::Allowed
                },
                block_reason,
            },
        )?;
        tx.commit()?;

        match refusal {
            Some(e) => {
                tracing::warn!(
                    model = %req.model,
                    purpose = purpose.as_str(),
                    reason = e.block_reason(),
                    "llm call blocked"
                );
                Err(e)
            }
            None => Ok(id),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Connection> {
        // A panic while holding the lock leaves the connection usable.
        self.conn.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests;
