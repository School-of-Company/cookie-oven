//! To-do candidates: drafted from the wiki (#36), registered in Hub only after a person approves.
//!
//! candidate → approved → registering → registered | failed, or candidate → rejected.
//! Every move is one conditional UPDATE, so two clicks cannot both win. Nothing retries a
//! `registering` or `failed` row: the Hub call may have landed, so a person checks.

use anyhow::Result;
use rusqlite::{OptionalExtension, params};

use crate::db::Db;

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS todo_candidates (
    id           INTEGER PRIMARY KEY,
    project      TEXT NOT NULL,
    title        TEXT NOT NULL,
    description  TEXT NOT NULL DEFAULT '',
    due          TEXT,
    source_note  TEXT NOT NULL,
    status       TEXT NOT NULL DEFAULT 'candidate' CHECK (status IN
                 ('candidate', 'approved', 'registering', 'registered', 'rejected', 'failed')),
    hub_task_key TEXT,
    decided_by   TEXT,
    channel_id   TEXT,
    message_id   TEXT,
    created_at   INTEGER NOT NULL,
    updated_at   INTEGER NOT NULL,
    UNIQUE (source_note, title)
);
CREATE TABLE IF NOT EXISTS todo_settings (
    id         INTEGER PRIMARY KEY CHECK (id = 1),
    channel_id TEXT NOT NULL
);
";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TodoStatus {
    Candidate,
    Approved,
    Registering,
    Registered,
    Rejected,
    Failed,
}

impl TodoStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Candidate => "candidate",
            Self::Approved => "approved",
            Self::Registering => "registering",
            Self::Registered => "registered",
            Self::Rejected => "rejected",
            Self::Failed => "failed",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        [
            Self::Candidate,
            Self::Approved,
            Self::Registering,
            Self::Registered,
            Self::Rejected,
            Self::Failed,
        ]
        .into_iter()
        .find(|v| v.as_str() == s)
    }
}

/// What the generator hands over. No owner: people assign in Hub. The due date goes into the
/// description, not a Hub field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTodo {
    pub project: String,
    pub title: String,
    pub description: String,
    pub due: Option<String>,
    /// Wiki note path the candidate came from.
    pub source_note: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TodoCandidate {
    pub id: i64,
    pub project: String,
    pub title: String,
    pub description: String,
    pub due: Option<String>,
    pub source_note: String,
    pub status: TodoStatus,
    pub hub_task_key: Option<String>,
    pub decided_by: Option<String>,
}

const COLUMNS: &str =
    "id, project, title, description, due, source_note, status, hub_task_key, decided_by";

fn row(r: &rusqlite::Row) -> rusqlite::Result<TodoCandidate> {
    let status: String = r.get(6)?;
    Ok(TodoCandidate {
        id: r.get(0)?,
        project: r.get(1)?,
        title: r.get(2)?,
        description: r.get(3)?,
        due: r.get(4)?,
        source_note: r.get(5)?,
        status: TodoStatus::parse(&status).unwrap_or(TodoStatus::Failed),
        hub_task_key: r.get(7)?,
        decided_by: r.get(8)?,
    })
}

impl Db {
    /// The channel where candidates are posted (`/투두 등록`). None: approval is off.
    pub fn todo_channel(&self) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT channel_id FROM todo_settings WHERE id = 1",
                [],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Sets (Some) or clears (None) the approval channel. There is one at most.
    pub fn set_todo_channel(&self, channel_id: Option<&str>) -> Result<()> {
        match channel_id {
            Some(c) => self.conn.execute(
                "INSERT INTO todo_settings (id, channel_id) VALUES (1, ?1)
                 ON CONFLICT (id) DO UPDATE SET channel_id = excluded.channel_id",
                [c],
            )?,
            None => self.conn.execute("DELETE FROM todo_settings", [])?,
        };
        Ok(())
    }

    /// Stores a candidate. Returns false when the same note already gave the same title.
    pub fn add_todo_candidate(&self, t: &NewTodo, at: i64) -> Result<bool> {
        let n = self.conn.execute(
            "INSERT OR IGNORE INTO todo_candidates
                 (project, title, description, due, source_note, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
            params![t.project, t.title, t.description, t.due, t.source_note, at],
        )?;
        Ok(n == 1)
    }

    pub fn todo_candidate(&self, id: i64) -> Result<Option<TodoCandidate>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {COLUMNS} FROM todo_candidates WHERE id = ?1"),
                [id],
                row,
            )
            .optional()?)
    }

    /// Candidates not yet shown to people.
    pub fn unposted_todo_candidates(&self) -> Result<Vec<TodoCandidate>> {
        self.todos("status = 'candidate' AND message_id IS NULL")
    }

    /// Rows a run left in the middle: the Hub call may or may not have happened.
    pub fn stuck_todo_candidates(&self) -> Result<Vec<TodoCandidate>> {
        self.todos("status IN ('approved', 'registering')")
    }

    fn todos(&self, filter: &str) -> Result<Vec<TodoCandidate>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM todo_candidates WHERE {filter} ORDER BY id"
        ))?;
        Ok(stmt.query_map([], row)?.collect::<rusqlite::Result<_>>()?)
    }

    pub fn set_todo_posted(&self, id: i64, channel_id: &str, message_id: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE todo_candidates SET channel_id = ?2, message_id = ?3 WHERE id = ?1",
            params![id, channel_id, message_id],
        )?;
        Ok(())
    }

    /// Moves `id` from `from` to `to`. Returns false, changing nothing, when it is not in `from`.
    /// `by` is kept as the deciding person; `hub_task_key` is set when given.
    pub fn move_todo(
        &self,
        id: i64,
        from: TodoStatus,
        to: TodoStatus,
        by: Option<&str>,
        hub_task_key: Option<&str>,
        at: i64,
    ) -> Result<bool> {
        let n = self.conn.execute(
            "UPDATE todo_candidates
             SET status = ?3, decided_by = COALESCE(?4, decided_by),
                 hub_task_key = COALESCE(?5, hub_task_key), updated_at = ?6
             WHERE id = ?1 AND status = ?2",
            params![id, from.as_str(), to.as_str(), by, hub_task_key, at],
        )?;
        Ok(n == 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use TodoStatus::*;

    fn todo(title: &str) -> NewTodo {
        NewTodo {
            project: "expo".into(),
            title: title.into(),
            description: "설명".into(),
            due: Some("2026-12-20".into()),
            source_note: "notes/decision/a.md".into(),
        }
    }

    #[test]
    fn one_approval_channel() {
        let db = Db::open_in_memory().unwrap();
        assert_eq!(db.todo_channel().unwrap(), None);
        db.set_todo_channel(Some("1")).unwrap();
        db.set_todo_channel(Some("2")).unwrap();
        assert_eq!(db.todo_channel().unwrap().as_deref(), Some("2"));
        db.set_todo_channel(None).unwrap();
        assert_eq!(db.todo_channel().unwrap(), None);
    }

    #[test]
    fn duplicates_are_ignored() {
        let db = Db::open_in_memory().unwrap();
        assert!(db.add_todo_candidate(&todo("a"), 1).unwrap());
        assert!(!db.add_todo_candidate(&todo("a"), 2).unwrap());
        assert!(db.add_todo_candidate(&todo("b"), 2).unwrap());
        assert_eq!(db.unposted_todo_candidates().unwrap().len(), 2);
        db.set_todo_posted(1, "c", "m").unwrap();
        assert_eq!(db.unposted_todo_candidates().unwrap()[0].title, "b");
    }

    #[test]
    fn moves_only_from_the_expected_state() {
        let db = Db::open_in_memory().unwrap();
        db.add_todo_candidate(&todo("a"), 1).unwrap();
        // No registering without approval.
        assert!(
            !db.move_todo(1, Approved, Registering, None, None, 2)
                .unwrap()
        );
        assert!(
            db.move_todo(1, Candidate, Approved, Some("u1"), None, 2)
                .unwrap()
        );
        // A second click loses.
        assert!(
            !db.move_todo(1, Candidate, Rejected, Some("u2"), None, 3)
                .unwrap()
        );
        assert!(
            db.move_todo(1, Approved, Registering, None, None, 3)
                .unwrap()
        );
        assert_eq!(db.stuck_todo_candidates().unwrap().len(), 1);
        assert!(
            db.move_todo(1, Registering, Registered, None, Some("HUB-1"), 4)
                .unwrap()
        );
        let t = db.todo_candidate(1).unwrap().unwrap();
        assert_eq!(
            (t.status, t.decided_by.as_deref()),
            (Registered, Some("u1"))
        );
        assert_eq!(t.hub_task_key.as_deref(), Some("HUB-1"));
        assert!(db.stuck_todo_candidates().unwrap().is_empty());
    }
}
