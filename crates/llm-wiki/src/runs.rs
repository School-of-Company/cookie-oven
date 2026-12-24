//! Run log in SQLite, one row per wiki generation run.
//!
//! The log keeps counts, timestamps, sequence numbers and short codes only. Message text, note
//! text and error message text are never stored. The API has no field for them.
//! A row whose `outcome` is still NULL belongs to a run that did not finish.

use std::collections::HashMap;
use std::path::Path;

use rusqlite::{Connection, params};

use crate::todo_outbox::{LastEmitted, OutboxItem, OutboxOp};
use crate::tools::SkipReason;

const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS runs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    started_at TEXT NOT NULL,
    finished_at TEXT,
    from_seq INTEGER NOT NULL,
    to_seq INTEGER,
    groups INTEGER NOT NULL DEFAULT 0,
    notes_written INTEGER NOT NULL DEFAULT 0,
    groups_skipped INTEGER NOT NULL DEFAULT 0,
    deletions_applied INTEGER NOT NULL DEFAULT 0,
    orphaned INTEGER NOT NULL DEFAULT 0,
    superseded INTEGER NOT NULL DEFAULT 0,
    flagged INTEGER NOT NULL DEFAULT 0,
    outcome TEXT,
    failure_group_key TEXT,
    failure_checks TEXT,
    error_kind TEXT
);
CREATE TABLE IF NOT EXISTS run_skips (
    run_id INTEGER NOT NULL REFERENCES runs(id),
    group_key TEXT NOT NULL,
    reason TEXT NOT NULL
)";

/// The to-do outbox. One row per judgment. `committed` is 1 only after the wiki commit.
const TODO_OUTBOX_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS todo_outbox (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id INTEGER NOT NULL,
    note TEXT NOT NULL,
    item_key TEXT NOT NULL,
    op TEXT NOT NULL CHECK(op IN ('new','update','cancel')),
    title TEXT NOT NULL,
    description TEXT NOT NULL,
    project TEXT,
    evidence TEXT NOT NULL,
    reason TEXT NOT NULL,
    committed INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS todo_outbox_item_key ON todo_outbox (item_key);
";

/// Identifies one row of the `runs` table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunId(i64);

/// Final result stored in `outcome`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Every group was handled.
    Ok,
    /// A group failed. The run stopped.
    Failed,
    /// The run was stopped on purpose before it finished.
    Stopped,
}

impl Outcome {
    /// The value stored in `outcome`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
        }
    }
}

/// Short code stored in `error_kind`. It names a kind of error, never the error text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    Model,
    Validation,
    Write,
    Deletion,
    Supersede,
    Edit,
    Git,
    State,
    Outbox,
    Other,
}

impl ErrorKind {
    /// The value stored in `error_kind`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Model => "model",
            Self::Validation => "validation",
            Self::Write => "write",
            Self::Deletion => "deletion",
            Self::Supersede => "supersede",
            Self::Edit => "edit",
            Self::Git => "git",
            Self::State => "state",
            Self::Outbox => "outbox",
            Self::Other => "other",
        }
    }
}

/// Values written by [`Runs::finish`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunSummary {
    /// Finish time, as the caller formats it.
    pub finished_at: String,
    /// Last `seq` handled. `None` when no `seq` was reached.
    pub to_seq: Option<u64>,
    pub groups: u64,
    pub notes_written: u64,
    pub groups_skipped: u64,
    pub deletions_applied: u64,
    pub orphaned: u64,
    /// Old notes marked `superseded` in this run.
    pub superseded: u64,
    /// Notes marked `draft` or flagged for a changed source in this run.
    pub flagged: u64,
    /// Wiki files that the scan skipped or flagged. Zero when the run failed before the scan.
    pub scan_errors: u64,
    pub outcome: Outcome,
    /// Group key of the failed group, for example `discord:<channel id>`. `None` when none failed.
    pub failure_group_key: Option<String>,
    /// Check numbers that failed. Stored as a comma-separated list. Empty stores NULL.
    pub failure_checks: Vec<u8>,
    pub error_kind: Option<ErrorKind>,
    /// Skipped groups: group key and fixed reason. One `run_skips` row each. Written in the same
    /// transaction as the run row.
    pub skips: Vec<(String, SkipReason)>,
}

/// Why a run could not be recorded.
#[derive(Debug, thiserror::Error)]
pub enum RunsError {
    /// The database path is relative. Only absolute paths are accepted.
    #[error("run log path must be absolute")]
    RelativePath,
    /// A sequence number is too large for SQLite.
    #[error("value is out of range for the run log")]
    OutOfRange,
    /// No open run has this id, or it was already finished.
    #[error("no unfinished run with this id")]
    UnknownRun,
    /// A stored to-do outbox row has a value that this code does not read.
    #[error("todo outbox row is not valid")]
    BadRow,
    /// SQLite failed.
    #[error("run log error: {0}")]
    Store(#[from] rusqlite::Error),
}

/// The run log database.
pub struct Runs {
    conn: Connection,
}

impl Runs {
    /// Opens or creates the run log at `db_path`. The path must be absolute.
    pub fn open(db_path: &Path) -> Result<Self, RunsError> {
        if !db_path.is_absolute() {
            return Err(RunsError::RelativePath);
        }
        let conn = Connection::open(db_path)?;
        conn.execute_batch(SCHEMA)?;
        add_missing_columns(&conn)?;
        conn.execute_batch(TODO_OUTBOX_SCHEMA)?;
        Ok(Self { conn })
    }

    /// The latest committed outbox row of each item key. Keys with no committed row are absent.
    pub fn todo_last_emitted(&self) -> Result<HashMap<String, LastEmitted>, RunsError> {
        let mut stmt = self.conn.prepare(
            "SELECT o.item_key, o.op, o.title, o.description, o.evidence
             FROM todo_outbox o
             WHERE o.committed = 1
               AND o.id = (SELECT MAX(i.id) FROM todo_outbox i
                           WHERE i.item_key = o.item_key AND i.committed = 1)",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })?;
        let mut last = HashMap::new();
        for row in rows {
            let (item_key, op, title, description, evidence) = row?;
            let op = OutboxOp::parse(&op).ok_or(RunsError::BadRow)?;
            let evidence: Vec<String> =
                serde_json::from_str(&evidence).map_err(|_| RunsError::BadRow)?;
            last.insert(
                item_key,
                LastEmitted {
                    op,
                    title,
                    description,
                    evidence,
                },
            );
        }
        Ok(last)
    }

    /// Writes outbox rows in one transaction, each with `committed = 1`. Call this only after the
    /// wiki commit succeeded. Writes nothing for an empty list.
    pub fn write_todo_outbox(
        &self,
        run: RunId,
        items: &[OutboxItem],
        created_at: &str,
    ) -> Result<(), RunsError> {
        if items.is_empty() {
            return Ok(());
        }
        let tx = self.conn.unchecked_transaction()?;
        for item in items {
            let evidence = serde_json::to_string(&item.evidence).map_err(|_| RunsError::BadRow)?;
            tx.execute(
                "INSERT INTO todo_outbox (run_id, note, item_key, op, title, description,
                    project, evidence, reason, committed, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 1, ?10)",
                params![
                    run.0,
                    item.note,
                    item.item_key,
                    item.op.as_str(),
                    item.title,
                    item.description,
                    item.project,
                    evidence,
                    item.reason,
                    created_at,
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Records the start of a run. `outcome` stays NULL until [`Runs::finish`].
    pub fn start(&self, started_at: &str, from_seq: u64) -> Result<RunId, RunsError> {
        let from = to_i64(from_seq)?;
        self.conn.execute(
            "INSERT INTO runs (started_at, from_seq) VALUES (?1, ?2)",
            params![started_at, from],
        )?;
        Ok(RunId(self.conn.last_insert_rowid()))
    }

    /// Writes the result of an open run. Fails when the run is unknown or already finished.
    pub fn finish(&self, id: RunId, summary: &RunSummary) -> Result<(), RunsError> {
        let to_seq = summary.to_seq.map(to_i64).transpose()?;
        let checks = join_checks(&summary.failure_checks);
        // One transaction: the run row and its skips are either both written or neither.
        let tx = self.conn.unchecked_transaction()?;
        let changed = tx.execute(
            "UPDATE runs SET finished_at = ?2, to_seq = ?3, groups = ?4, notes_written = ?5,
                groups_skipped = ?6, deletions_applied = ?7, orphaned = ?8, outcome = ?9,
                failure_group_key = ?10, failure_checks = ?11, error_kind = ?12,
                superseded = ?13, flagged = ?14, scan_errors = ?15
             WHERE id = ?1 AND outcome IS NULL",
            params![
                id.0,
                summary.finished_at,
                to_seq,
                to_i64(summary.groups)?,
                to_i64(summary.notes_written)?,
                to_i64(summary.groups_skipped)?,
                to_i64(summary.deletions_applied)?,
                to_i64(summary.orphaned)?,
                summary.outcome.as_str(),
                summary.failure_group_key,
                checks,
                summary.error_kind.map(ErrorKind::as_str),
                to_i64(summary.superseded)?,
                to_i64(summary.flagged)?,
                to_i64(summary.scan_errors)?,
            ],
        )?;
        if changed != 1 {
            return Err(RunsError::UnknownRun);
        }
        for (group_key, reason) in &summary.skips {
            tx.execute(
                "INSERT INTO run_skips (run_id, group_key, reason) VALUES (?1, ?2, ?3)",
                params![id.0, group_key, reason.as_str()],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
}

/// Adds columns that a `runs` table from an older version lacks. Present columns are left alone.
fn add_missing_columns(conn: &Connection) -> Result<(), RunsError> {
    let mut stmt = conn.prepare("PRAGMA table_info(runs)")?;
    let names: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<_, _>>()?;
    drop(stmt);
    if !names.iter().any(|name| name == "superseded") {
        conn.execute_batch("ALTER TABLE runs ADD COLUMN superseded INTEGER NOT NULL DEFAULT 0")?;
    }
    if !names.iter().any(|name| name == "flagged") {
        conn.execute_batch("ALTER TABLE runs ADD COLUMN flagged INTEGER NOT NULL DEFAULT 0")?;
    }
    if !names.iter().any(|name| name == "scan_errors") {
        conn.execute_batch("ALTER TABLE runs ADD COLUMN scan_errors INTEGER NOT NULL DEFAULT 0")?;
    }
    Ok(())
}

fn to_i64(value: u64) -> Result<i64, RunsError> {
    i64::try_from(value).map_err(|_| RunsError::OutOfRange)
}

/// `[1, 3]` becomes `"1,3"`. An empty list becomes `None`, which stores NULL.
fn join_checks(checks: &[u8]) -> Option<String> {
    if checks.is_empty() {
        return None;
    }
    Some(
        checks
            .iter()
            .map(u8::to_string)
            .collect::<Vec<_>>()
            .join(","),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open_temp() -> (tempfile::TempDir, Runs) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("runs.sqlite");
        let runs = Runs::open(&path).expect("open");
        (dir, runs)
    }

    fn summary(outcome: Outcome) -> RunSummary {
        RunSummary {
            finished_at: "2026-12-02T01:00:00Z".to_owned(),
            to_seq: Some(42),
            groups: 3,
            notes_written: 2,
            groups_skipped: 1,
            deletions_applied: 1,
            orphaned: 0,
            superseded: 0,
            flagged: 0,
            scan_errors: 0,
            outcome,
            failure_group_key: None,
            failure_checks: Vec::new(),
            error_kind: None,
            skips: Vec::new(),
        }
    }

    #[test]
    fn scan_error_count_is_stored_in_the_run_row() {
        let (dir, runs) = open_temp();
        let id = runs.start("2026-12-02T00:00:00Z", 1).expect("start");
        let mut s = summary(Outcome::Ok);
        s.scan_errors = 3;
        runs.finish(id, &s).expect("finish");
        let conn = Connection::open(dir.path().join("runs.sqlite")).expect("reopen");
        let stored: i64 = conn
            .query_row(
                "SELECT scan_errors FROM runs WHERE id = ?1",
                [id.0],
                |row| row.get(0),
            )
            .expect("query");
        assert_eq!(stored, 3);
    }

    #[test]
    fn skips_are_stored_with_group_key_and_reason() {
        let (dir, runs) = open_temp();
        let id = runs.start("2026-12-02T00:00:00Z", 1).expect("start");
        let mut s = summary(Outcome::Ok);
        s.skips = vec![
            ("discord:c1:1".to_owned(), SkipReason::Chitchat),
            (
                "discord:c2:7".to_owned(),
                SkipReason::SuspiciousInstructions,
            ),
        ];
        runs.finish(id, &s).expect("finish");
        let conn = Connection::open(dir.path().join("runs.sqlite")).expect("reopen");
        let mut stmt = conn
            .prepare("SELECT run_id, group_key, reason FROM run_skips ORDER BY group_key")
            .expect("prepare");
        let rows: Vec<(i64, String, String)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .expect("query")
            .collect::<rusqlite::Result<_>>()
            .expect("rows");
        assert_eq!(
            rows,
            vec![
                (id.0, "discord:c1:1".to_owned(), "chitchat".to_owned()),
                (
                    id.0,
                    "discord:c2:7".to_owned(),
                    "suspicious_instructions".to_owned()
                ),
            ]
        );
    }

    #[test]
    fn run_skips_table_has_no_text_column() {
        let (dir, _runs) = open_temp();
        let conn = Connection::open(dir.path().join("runs.sqlite")).expect("reopen");
        let mut stmt = conn
            .prepare("PRAGMA table_info(run_skips)")
            .expect("prepare");
        let names: Vec<String> = stmt
            .query_map([], |row| row.get::<usize, String>(1))
            .expect("query_map")
            .collect::<rusqlite::Result<Vec<String>>>()
            .expect("rows");
        assert_eq!(names, ["run_id", "group_key", "reason"]);
    }

    #[test]
    fn unknown_run_writes_no_skip_rows() {
        let (dir, runs) = open_temp();
        let mut s = summary(Outcome::Ok);
        s.skips = vec![("discord:c1:1".to_owned(), SkipReason::Chitchat)];
        let err = runs.finish(RunId(999), &s).unwrap_err();
        assert!(matches!(err, RunsError::UnknownRun));
        let conn = Connection::open(dir.path().join("runs.sqlite")).expect("reopen");
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM run_skips", [], |row| row.get(0))
            .expect("count");
        assert_eq!(count, 0);
    }

    #[test]
    fn database_from_before_run_skips_still_opens() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("runs.sqlite");
        {
            // The `runs` table as the previous version created it. No `run_skips` table.
            let old = Connection::open(&path).expect("create old db");
            old.execute_batch(
                "CREATE TABLE runs (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    started_at TEXT NOT NULL,
                    finished_at TEXT,
                    from_seq INTEGER NOT NULL,
                    to_seq INTEGER,
                    groups INTEGER NOT NULL DEFAULT 0,
                    notes_written INTEGER NOT NULL DEFAULT 0,
                    groups_skipped INTEGER NOT NULL DEFAULT 0,
                    deletions_applied INTEGER NOT NULL DEFAULT 0,
                    orphaned INTEGER NOT NULL DEFAULT 0,
                    outcome TEXT,
                    failure_group_key TEXT,
                    failure_checks TEXT,
                    error_kind TEXT
                );
                INSERT INTO runs (started_at, from_seq, outcome) VALUES ('2026-11-01T00:00:00Z', 1, 'ok');",
            )
            .expect("old schema");
        }
        let runs = Runs::open(&path).expect("old db opens with the new code");
        let id = runs.start("2026-12-02T00:00:00Z", 5).expect("start");
        let mut s = summary(Outcome::Ok);
        s.skips = vec![("discord:c1:5".to_owned(), SkipReason::Unclear)];
        runs.finish(id, &s).expect("finish on old db");
        let conn = Connection::open(&path).expect("reopen");
        let reason: String = conn
            .query_row(
                "SELECT reason FROM run_skips WHERE run_id = ?1",
                params![id.0],
                |row| row.get(0),
            )
            .expect("skip row");
        assert_eq!(reason, "unclear");
        let old_rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM runs", [], |row| row.get(0))
            .expect("old row kept");
        assert_eq!(old_rows, 2);
    }

    #[test]
    fn relative_path_is_refused() {
        let err = Runs::open(Path::new("runs.sqlite")).err().expect("error");
        assert!(matches!(err, RunsError::RelativePath));
    }

    #[test]
    fn start_then_finish_writes_one_row() {
        let (dir, runs) = open_temp();
        let id = runs.start("2026-12-02T00:00:00Z", 10).expect("start");
        runs.finish(id, &summary(Outcome::Ok)).expect("finish");
        let conn = Connection::open(dir.path().join("runs.sqlite")).expect("reopen");
        let (from, to, groups, outcome): (i64, i64, i64, String) = conn
            .query_row(
                "SELECT from_seq, to_seq, groups, outcome FROM runs WHERE id = ?1",
                params![id.0],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("row");
        assert_eq!((from, to, groups), (10, 42, 3));
        assert_eq!(outcome, "ok");
    }

    #[test]
    fn unfinished_run_has_null_outcome() {
        let (dir, runs) = open_temp();
        runs.start("2026-12-02T00:00:00Z", 1).expect("start");
        let conn = Connection::open(dir.path().join("runs.sqlite")).expect("reopen");
        let outcome: Option<String> = conn
            .query_row("SELECT outcome FROM runs", [], |row| row.get(0))
            .expect("row");
        assert_eq!(outcome, None);
    }

    #[test]
    fn finishing_twice_is_refused() {
        let (_dir, runs) = open_temp();
        let id = runs.start("2026-12-02T00:00:00Z", 1).expect("start");
        runs.finish(id, &summary(Outcome::Ok)).expect("first");
        let err = runs.finish(id, &summary(Outcome::Failed)).unwrap_err();
        assert!(matches!(err, RunsError::UnknownRun));
    }

    #[test]
    fn failure_checks_are_stored_as_comma_list_or_null() {
        assert_eq!(join_checks(&[]), None);
        assert_eq!(join_checks(&[1, 3, 7]), Some("1,3,7".to_owned()));
    }

    #[test]
    fn outcome_strings_match_the_table_values() {
        assert_eq!(Outcome::Ok.as_str(), "ok");
        assert_eq!(Outcome::Failed.as_str(), "failed");
        assert_eq!(Outcome::Stopped.as_str(), "stopped");
    }

    #[test]
    fn error_kind_and_failure_fields_are_stored() {
        let (dir, runs) = open_temp();
        let id = runs.start("2026-12-02T00:00:00Z", 1).expect("start");
        let mut s = summary(Outcome::Failed);
        s.failure_group_key = Some("discord:123".to_owned());
        s.failure_checks = vec![1, 3];
        s.error_kind = Some(ErrorKind::Model);
        runs.finish(id, &s).expect("finish");
        let conn = Connection::open(dir.path().join("runs.sqlite")).expect("reopen");
        let row: (String, Option<String>, Option<String>, Option<String>) = conn
            .query_row(
                "SELECT outcome, failure_group_key, failure_checks, error_kind FROM runs WHERE id = ?1",
                params![id.0],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("row");
        assert_eq!(
            row,
            (
                "failed".to_owned(),
                Some("discord:123".to_owned()),
                Some("1,3".to_owned()),
                Some("model".to_owned()),
            )
        );
    }

    #[test]
    fn empty_failure_fields_are_stored_as_null() {
        let (dir, runs) = open_temp();
        let id = runs.start("2026-12-02T00:00:00Z", 1).expect("start");
        runs.finish(id, &summary(Outcome::Ok)).expect("finish");
        let conn = Connection::open(dir.path().join("runs.sqlite")).expect("reopen");
        let row: (Option<String>, Option<String>, Option<String>) = conn
            .query_row(
                "SELECT failure_group_key, failure_checks, error_kind FROM runs",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("row");
        assert_eq!(row, (None, None, None));
    }

    #[test]
    fn table_has_no_text_column_for_message_bodies() {
        let (dir, _runs) = open_temp();
        let conn = Connection::open(dir.path().join("runs.sqlite")).expect("reopen");
        let mut stmt = conn.prepare("PRAGMA table_info(runs)").expect("prepare");
        let names: Vec<String> = stmt
            .query_map([], |row| row.get::<usize, String>(1))
            .expect("query_map")
            .collect::<rusqlite::Result<Vec<String>>>()
            .expect("rows");
        assert!(
            !names.iter().any(|n| n == "body"),
            "runs table must not have a body column"
        );
        assert!(
            !names.iter().any(|n| n == "text"),
            "runs table must not have a text column"
        );
        assert!(
            !names.iter().any(|n| n == "message"),
            "runs table must not have a message column"
        );
        assert!(
            !names.iter().any(|n| n == "content"),
            "runs table must not have a content column"
        );
        assert!(
            !names.iter().any(|n| n == "error"),
            "runs table must not have an error column"
        );
        assert!(
            names.iter().any(|n| n == "id"),
            "runs table must have an id column"
        );
        assert!(
            names.iter().any(|n| n == "started_at"),
            "runs table must have a started_at column"
        );
        assert!(
            names.iter().any(|n| n == "outcome"),
            "runs table must have an outcome column"
        );
        assert!(
            names.iter().any(|n| n == "failure_group_key"),
            "runs table must have a failure_group_key column"
        );
        assert!(
            names.iter().any(|n| n == "error_kind"),
            "runs table must have an error_kind column"
        );
    }

    #[test]
    fn database_without_superseded_column_gets_it_once_and_reopens() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("runs.sqlite");
        {
            // The `runs` table as the version before `superseded` created it.
            let old = Connection::open(&path).expect("create old db");
            old.execute_batch(
                "CREATE TABLE runs (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    started_at TEXT NOT NULL,
                    finished_at TEXT,
                    from_seq INTEGER NOT NULL,
                    to_seq INTEGER,
                    groups INTEGER NOT NULL DEFAULT 0,
                    notes_written INTEGER NOT NULL DEFAULT 0,
                    groups_skipped INTEGER NOT NULL DEFAULT 0,
                    deletions_applied INTEGER NOT NULL DEFAULT 0,
                    orphaned INTEGER NOT NULL DEFAULT 0,
                    outcome TEXT,
                    failure_group_key TEXT,
                    failure_checks TEXT,
                    error_kind TEXT
                );
                INSERT INTO runs (started_at, from_seq, outcome) VALUES ('2026-11-01T00:00:00Z', 1, 'ok');",
            )
            .expect("old schema");
        }
        drop(Runs::open(&path).expect("first open adds the column"));
        let runs = Runs::open(&path).expect("second open leaves the column alone");
        let id = runs.start("2026-12-02T00:00:00Z", 5).expect("start");
        let mut s = summary(Outcome::Ok);
        s.superseded = 2;
        runs.finish(id, &s).expect("finish on old db");
        let conn = Connection::open(&path).expect("reopen");
        let superseded: i64 = conn
            .query_row(
                "SELECT superseded FROM runs WHERE id = ?1",
                params![id.0],
                |row| row.get(0),
            )
            .expect("superseded value");
        assert_eq!(superseded, 2);
        let old_default: i64 = conn
            .query_row(
                "SELECT superseded FROM runs WHERE started_at = '2026-11-01T00:00:00Z'",
                [],
                |row| row.get(0),
            )
            .expect("old row kept with default");
        assert_eq!(old_default, 0);
    }

    #[test]
    fn database_without_flagged_column_gets_it_once_and_reopens() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("runs.sqlite");
        {
            // The `runs` table as the version before `flagged` created it.
            let old = Connection::open(&path).expect("create old db");
            old.execute_batch(
                "CREATE TABLE runs (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    started_at TEXT NOT NULL,
                    finished_at TEXT,
                    from_seq INTEGER NOT NULL,
                    to_seq INTEGER,
                    groups INTEGER NOT NULL DEFAULT 0,
                    notes_written INTEGER NOT NULL DEFAULT 0,
                    groups_skipped INTEGER NOT NULL DEFAULT 0,
                    deletions_applied INTEGER NOT NULL DEFAULT 0,
                    orphaned INTEGER NOT NULL DEFAULT 0,
                    superseded INTEGER NOT NULL DEFAULT 0,
                    outcome TEXT,
                    failure_group_key TEXT,
                    failure_checks TEXT,
                    error_kind TEXT
                );
                INSERT INTO runs (started_at, from_seq, outcome) VALUES ('2026-11-01T00:00:00Z', 1, 'ok');",
            )
            .expect("old schema");
        }
        drop(Runs::open(&path).expect("first open adds the column"));
        let runs = Runs::open(&path).expect("second open leaves the column alone");
        let id = runs.start("2026-12-02T00:00:00Z", 5).expect("start");
        let mut s = summary(Outcome::Ok);
        s.flagged = 3;
        runs.finish(id, &s).expect("finish on old db");
        let conn = Connection::open(&path).expect("reopen");
        let flagged: i64 = conn
            .query_row(
                "SELECT flagged FROM runs WHERE id = ?1",
                params![id.0],
                |row| row.get(0),
            )
            .expect("flagged value");
        assert_eq!(flagged, 3);
        let old_default: i64 = conn
            .query_row(
                "SELECT flagged FROM runs WHERE started_at = '2026-11-01T00:00:00Z'",
                [],
                |row| row.get(0),
            )
            .expect("old row kept with default");
        assert_eq!(old_default, 0);
    }

    #[test]
    fn out_of_range_count_is_refused() {
        let (_dir, runs) = open_temp();
        let id = runs.start("2026-12-02T00:00:00Z", 1).expect("start");
        let mut s = summary(Outcome::Ok);
        s.groups = u64::MAX;
        let err = runs.finish(id, &s).unwrap_err();
        assert!(matches!(err, RunsError::OutOfRange));
    }
}

#[cfg(test)]
mod todo_outbox_tests {
    use super::*;

    fn open_temp() -> (tempfile::TempDir, Runs, std::path::PathBuf) {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("llm.db");
        let runs = Runs::open(&path).expect("open");
        (dir, runs, path)
    }

    fn item(key: &str, op: OutboxOp, title: &str, evidence: &[&str]) -> OutboxItem {
        OutboxItem {
            note: "meetings/a.md".to_owned(),
            item_key: key.to_owned(),
            op,
            title: title.to_owned(),
            description: "원문 언급: 없음\n출처 노트: meetings/a.md".to_owned(),
            project: Some("cookie".to_owned()),
            evidence: evidence.iter().map(|s| (*s).to_owned()).collect(),
            reason: "회의 노트 액션 아이템 추가".to_owned(),
        }
    }

    fn run_id(runs: &Runs) -> RunId {
        runs.start("2026-12-23T00:00:00Z", 1).expect("start")
    }

    #[test]
    fn table_is_created_again_on_reopen() {
        let (dir, runs, path) = open_temp();
        drop(runs);
        let reopened = Runs::open(&path).expect("reopen");
        assert!(reopened.todo_last_emitted().expect("read").is_empty());
        drop(dir);
    }

    #[test]
    fn written_rows_are_committed_and_read_back_latest_per_key() {
        let (_dir, runs, _path) = open_temp();
        let run = run_id(&runs);
        runs.write_todo_outbox(
            run,
            &[item("a.md#1", OutboxOp::New, "첫 할 일", &["s:1"])],
            "t",
        )
        .expect("write new");
        runs.write_todo_outbox(
            run,
            &[item(
                "a.md#1",
                OutboxOp::Update,
                "첫 할 일",
                &["s:1", "s:2"],
            )],
            "t",
        )
        .expect("write update");
        let last = runs.todo_last_emitted().expect("read");
        let row = last.get("a.md#1").expect("row");
        assert_eq!(row.op, OutboxOp::Update);
        assert_eq!(row.evidence, vec!["s:1".to_owned(), "s:2".to_owned()]);
        assert_eq!(row.title, "첫 할 일");
    }

    #[test]
    fn uncommitted_rows_are_not_read() {
        let (_dir, runs, path) = open_temp();
        let run = run_id(&runs);
        runs.write_todo_outbox(
            run,
            &[item("a.md#1", OutboxOp::New, "할 일", &["s:1"])],
            "t",
        )
        .expect("write");
        let raw = Connection::open(&path).expect("raw");
        raw.execute(
            "INSERT INTO todo_outbox (run_id, note, item_key, op, title, description, project,
                evidence, reason, committed, created_at)
             VALUES (?1, 'a.md', 'a.md#2', 'cancel', 't', 'd', NULL, '[]', 'r', 0, 't')",
            params![run.0],
        )
        .expect("raw insert");
        let last = runs.todo_last_emitted().expect("read");
        assert!(last.contains_key("a.md#1"));
        assert!(!last.contains_key("a.md#2"));
    }

    #[test]
    fn op_check_refuses_unknown_op() {
        let (_dir, runs, path) = open_temp();
        let run = run_id(&runs);
        let raw = Connection::open(&path).expect("raw");
        let bad = raw.execute(
            "INSERT INTO todo_outbox (run_id, note, item_key, op, title, description, project,
                evidence, reason, committed, created_at)
             VALUES (?1, 'a.md', 'a.md#1', 'same', 't', 'd', NULL, '[]', 'r', 1, 't')",
            params![run.0],
        );
        assert!(bad.is_err());
    }

    #[test]
    fn empty_write_is_ok() {
        let (_dir, runs, _path) = open_temp();
        let run = run_id(&runs);
        runs.write_todo_outbox(run, &[], "t").expect("empty");
        assert!(runs.todo_last_emitted().expect("read").is_empty());
    }

    #[test]
    fn outbox_error_kind_name_is_outbox() {
        assert_eq!(ErrorKind::Outbox.as_str(), "outbox");
    }
}
