//! `llm_calls` table: one row per call attempt. Prompts and responses are never stored.
//! Credit columns are integer units of 1/10,000 credit.

use rusqlite::{Connection, OptionalExtension, params};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS llm_calls (
    id                     INTEGER PRIMARY KEY,
    ts                     INTEGER NOT NULL,
    day                    INTEGER NOT NULL,
    model                  TEXT NOT NULL,
    purpose                TEXT NOT NULL,
    user_id                TEXT,
    input_tokens           INTEGER NOT NULL,
    cached_tokens          INTEGER NOT NULL,
    output_tokens          INTEGER NOT NULL,
    images                 INTEGER NOT NULL,
    credit_units           INTEGER NOT NULL,
    remaining_credit_units INTEGER,
    outcome                TEXT NOT NULL CHECK (outcome IN ('allowed', 'failed', 'blocked')),
    block_reason           TEXT,
    error_kind             TEXT
);
CREATE INDEX IF NOT EXISTS llm_calls_day_user ON llm_calls (day, user_id);
";

/// Facts about one call, without its prompt or response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CallRow {
    /// Unix seconds, UTC.
    pub ts: i64,
    /// Budget day index.
    pub day: i64,
    pub model: String,
    pub purpose: &'static str,
    pub user_id: Option<String>,
    /// New (uncached) input tokens.
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub output_tokens: u64,
    pub images: u64,
    /// While the call runs: the worst-case estimate. Afterwards: the actual cost.
    /// Blocked: the estimate that was refused.
    pub credit_units: u64,
    pub outcome: Outcome,
    pub block_reason: Option<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    Allowed,
    Failed,
    Blocked,
}

impl Outcome {
    fn as_str(self) -> &'static str {
        match self {
            Self::Allowed => "allowed",
            Self::Failed => "failed",
            Self::Blocked => "blocked",
        }
    }
}

/// What happened after an allowed call returned.
pub(crate) struct Finish<'a> {
    pub outcome: Outcome,
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub output_tokens: u64,
    pub credit_units: u64,
    pub remaining_credit_units: Option<u64>,
    pub error_kind: Option<&'a str>,
}

pub(crate) fn init(conn: Connection) -> rusqlite::Result<Connection> {
    conn.execute_batch(SCHEMA)?;
    Ok(conn)
}

/// Credits of non-blocked calls on `day` with `id >= from_id` (running calls count with their
/// estimate).
pub(crate) fn spent_on(conn: &Connection, day: i64, from_id: i64) -> rusqlite::Result<u64> {
    let v: i64 = conn.query_row(
        "SELECT COALESCE(SUM(credit_units), 0) FROM llm_calls
         WHERE day = ?1 AND id >= ?2 AND outcome != 'blocked'",
        params![day, from_id],
        |r| r.get(0),
    )?;
    Ok(to_u64(v))
}

/// The latest remaining-credits header seen on `day`, with its row id.
pub(crate) fn last_remaining_on(
    conn: &Connection,
    day: i64,
) -> rusqlite::Result<Option<(i64, u64)>> {
    conn.query_row(
        "SELECT id, remaining_credit_units FROM llm_calls
         WHERE day = ?1 AND remaining_credit_units IS NOT NULL ORDER BY id DESC LIMIT 1",
        [day],
        |r| Ok((r.get(0)?, to_u64(r.get(1)?))),
    )
    .optional()
}

/// True if the provider answered `insufficient_quota` on `day`.
pub(crate) fn quota_exhausted_on(conn: &Connection, day: i64) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM llm_calls WHERE day = ?1 AND error_kind = 'quota_exhausted')",
        [day],
        |r| r.get(0),
    )
}

/// Non-blocked calls by `user_id` on `day`.
pub(crate) fn user_calls_on(conn: &Connection, day: i64, user_id: &str) -> rusqlite::Result<u64> {
    let v: i64 = conn.query_row(
        "SELECT count(*) FROM llm_calls WHERE day = ?1 AND user_id = ?2 AND outcome != 'blocked'",
        params![day, user_id],
        |r| r.get(0),
    )?;
    Ok(to_u64(v))
}

pub(crate) fn insert(conn: &Connection, row: &CallRow) -> rusqlite::Result<i64> {
    conn.execute(
        "INSERT INTO llm_calls (ts, day, model, purpose, user_id, input_tokens, cached_tokens,
                                output_tokens, images, credit_units, outcome, block_reason)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        params![
            row.ts,
            row.day,
            row.model,
            row.purpose,
            row.user_id,
            to_i64(row.input_tokens),
            to_i64(row.cached_tokens),
            to_i64(row.output_tokens),
            to_i64(row.images),
            to_i64(row.credit_units),
            row.outcome.as_str(),
            row.block_reason,
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

/// Replaces the estimate of a running call with its result.
pub(crate) fn finish(conn: &Connection, id: i64, f: &Finish<'_>) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE llm_calls SET outcome = ?2, input_tokens = ?3, cached_tokens = ?4,
                              output_tokens = ?5, credit_units = ?6,
                              remaining_credit_units = ?7, error_kind = ?8
         WHERE id = ?1",
        params![
            id,
            f.outcome.as_str(),
            to_i64(f.input_tokens),
            to_i64(f.cached_tokens),
            to_i64(f.output_tokens),
            to_i64(f.credit_units),
            f.remaining_credit_units.map(to_i64),
            f.error_kind,
        ],
    )?;
    Ok(())
}

fn to_i64(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

fn to_u64(v: i64) -> u64 {
    u64::try_from(v).unwrap_or(0)
}
