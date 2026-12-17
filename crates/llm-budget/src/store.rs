//! `llm_calls` table: one row per call attempt. Prompts and responses are never stored.
//! Credit columns are integer units of 1/10,000 credit.

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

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
    error_kind             TEXT,
    finished_seq           INTEGER,
    responded_at           INTEGER
);
CREATE INDEX IF NOT EXISTS llm_calls_day_user ON llm_calls (day, user_id);
";

/// Facts about one call, without its prompt or response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CallRow {
    /// Unix seconds, UTC, when the call was approved.
    pub ts: i64,
    /// Budget day index of the approval. [`finish`] replaces it with the completion day.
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
    /// Unix milliseconds when the provider response arrived. `None` for rows from before this
    /// column existed.
    pub responded_at: Option<i64>,
}

/// The remaining-credits header that is chosen as the latest balance.
pub(crate) struct Header {
    /// Ordering key 1: arrival time in ms (0 when unknown, for rows from before the column).
    responded_at: i64,
    /// Ordering key 2: completion order.
    finished_seq: i64,
    pub remaining: u64,
}

/// Creates the table and, for a database made before `finished_seq`, adds that column.
///
/// Rows that existed before the column are marked finished with their own id as the order.
/// That is an approximation. Only the one-time migration does this. A later open never
/// touches a running row, because it has no `finished_seq` yet.
pub(crate) fn init(mut conn: Connection) -> rusqlite::Result<Connection> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute_batch(SCHEMA)?;
    let has_seq: bool = tx.query_row(
        "SELECT COUNT(*) > 0 FROM pragma_table_info('llm_calls') WHERE name = 'finished_seq'",
        [],
        |r| r.get(0),
    )?;
    if !has_seq {
        tx.execute_batch(
            "ALTER TABLE llm_calls ADD COLUMN finished_seq INTEGER;
             UPDATE llm_calls SET finished_seq = id
              WHERE finished_seq IS NULL AND outcome != 'blocked';",
        )?;
    }
    // Rows from before this column keep NULL. They order by `finished_seq` alone.
    let has_responded: bool = tx.query_row(
        "SELECT COUNT(*) > 0 FROM pragma_table_info('llm_calls') WHERE name = 'responded_at'",
        [],
        |r| r.get(0),
    )?;
    if !has_responded {
        tx.execute_batch("ALTER TABLE llm_calls ADD COLUMN responded_at INTEGER;")?;
    }
    tx.commit()?;
    Ok(conn)
}

/// Credits of non-blocked calls on `day` (running calls count with their estimate).
pub(crate) fn spent_on(conn: &Connection, day: i64) -> rusqlite::Result<u64> {
    let v: i64 = conn.query_row(
        "SELECT COALESCE(SUM(credit_units), 0) FROM llm_calls
         WHERE day = ?1 AND outcome != 'blocked'",
        [day],
        |r| r.get(0),
    )?;
    Ok(to_u64(v))
}

/// The remaining-credits header with the latest finish on `day`, as (`finished_seq`, units).
/// Order is completion order, not approval order.
pub(crate) fn last_header_on(conn: &Connection, day: i64) -> rusqlite::Result<Option<Header>> {
    conn.query_row(
        "SELECT COALESCE(responded_at, 0), finished_seq, remaining_credit_units FROM llm_calls
         WHERE day = ?1 AND remaining_credit_units IS NOT NULL AND finished_seq IS NOT NULL
         ORDER BY COALESCE(responded_at, 0) DESC, finished_seq DESC LIMIT 1",
        [day],
        |r| {
            Ok(Header {
                responded_at: r.get(0)?,
                finished_seq: r.get(1)?,
                remaining: to_u64(r.get(2)?),
            })
        },
    )
    .optional()
}

/// Credits of non-blocked calls on `day` that are still running or whose response arrived after
/// `header`, in the same order as [`last_header_on`]. The header row itself is not counted.
pub(crate) fn spent_after_header(
    conn: &Connection,
    day: i64,
    header: &Header,
) -> rusqlite::Result<u64> {
    let v: i64 = conn.query_row(
        "SELECT COALESCE(SUM(credit_units), 0) FROM llm_calls
         WHERE day = ?1 AND outcome != 'blocked'
           AND (finished_seq IS NULL
                OR COALESCE(responded_at, 0) > ?2
                OR (COALESCE(responded_at, 0) = ?2 AND finished_seq > ?3))",
        params![day, header.responded_at, header.finished_seq],
        |r| r.get(0),
    )?;
    Ok(to_u64(v))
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

/// Stores the result of call `id`, moves it to the completion `day`, and gives it the next
/// `finished_seq`. The caller runs it inside one transaction.
pub(crate) fn finish(conn: &Connection, id: i64, f: &Finish<'_>, day: i64) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE llm_calls SET outcome = ?2, input_tokens = ?3, cached_tokens = ?4,
                              output_tokens = ?5, credit_units = ?6,
                              remaining_credit_units = ?7, error_kind = ?8, day = ?9,
                              responded_at = ?10,
                              finished_seq = (SELECT COALESCE(MAX(finished_seq), 0) + 1
                                              FROM llm_calls WHERE id != ?1)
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
            day,
            f.responded_at,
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
