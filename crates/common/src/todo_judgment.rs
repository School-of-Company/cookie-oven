//! The generator's judgment on how a changed note affects its to-do candidates (#36), and the
//! change proposals it leaves for registered ones.
//!
//! The judgment is a proposal. Here it only edits unapproved candidates, revives rejected
//! ones, or queues a change card; Hub is touched only after a person clicks (#32).
//! Anything that does not check out is skipped and counted, never guessed.

use anyhow::Result;
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde::Deserialize;

use crate::db::Db;
use crate::todo::{COLUMNS, NewTodo, TodoCandidate, TodoStatus, insert_candidate, row};

/// Items handled per judgment; the rest are skipped.
pub const MAX_JUDGMENT_ITEMS: usize = 30;

/// One note's judgment, as the generator outputs it (JSON in #36).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct TodoJudgment {
    /// The note the items came from. `update`, `cancel` and `same` must name its candidates.
    pub note: String,
    pub items: Vec<TodoItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct TodoItem {
    #[serde(flatten)]
    pub op: TodoOp,
    #[serde(default)]
    pub reason: String,
    /// Source ids (`<source>:<external_id>`) of the raw messages that support the judgment.
    #[serde(default)]
    pub evidence: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
pub enum TodoOp {
    New {
        item_key: String,
        project: String,
        title: String,
        #[serde(default)]
        description: String,
        due: Option<String>,
    },
    Update {
        id: i64,
        title: String,
        #[serde(default)]
        description: String,
        due: Option<String>,
    },
    Cancel {
        id: i64,
    },
    Same {
        id: i64,
    },
}

/// What one judgment did. `skipped` holds (item index, reason) for items not applied.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct JudgmentReport {
    pub added: usize,
    /// Unapproved candidates whose content changed in place.
    pub edited: usize,
    /// Rejected candidates put back for approval because their content changed.
    pub revived: usize,
    /// Unapproved candidates cancelled.
    pub cancelled: usize,
    /// Change cards queued for registered candidates.
    pub proposed: usize,
    pub unchanged: usize,
    pub skipped: Vec<(usize, &'static str)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeOp {
    Update,
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeStatus {
    Pending,
    Applying,
    Applied,
    Ignored,
    Failed,
    /// A cancel card was posted; Hub is left to people.
    Notified,
    /// A newer change for the same candidate replaced this one.
    Superseded,
}

impl ChangeStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Applying => "applying",
            Self::Applied => "applied",
            Self::Ignored => "ignored",
            Self::Failed => "failed",
            Self::Notified => "notified",
            Self::Superseded => "superseded",
        }
    }

    fn parse(s: &str) -> Self {
        [
            Self::Pending,
            Self::Applying,
            Self::Applied,
            Self::Ignored,
            Self::Notified,
            Self::Superseded,
        ]
        .into_iter()
        .find(|v| v.as_str() == s)
        .unwrap_or(Self::Failed)
    }
}

/// A proposed change to a registered candidate, with the values it would set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TodoChange {
    pub id: i64,
    pub candidate_id: i64,
    pub op: ChangeOp,
    pub title: String,
    pub description: String,
    pub due: Option<String>,
    pub reason: String,
    pub status: ChangeStatus,
    pub channel_id: Option<String>,
    pub message_id: Option<String>,
    pub decided_by: Option<String>,
}

const CHANGE_COLUMNS: &str = "id, candidate_id, op, title, description, due, reason, status, \
     channel_id, message_id, decided_by";

fn change_row(r: &rusqlite::Row) -> rusqlite::Result<TodoChange> {
    let op: String = r.get(2)?;
    let status: String = r.get(7)?;
    Ok(TodoChange {
        id: r.get(0)?,
        candidate_id: r.get(1)?,
        op: if op == "cancel" {
            ChangeOp::Cancel
        } else {
            ChangeOp::Update
        },
        title: r.get(3)?,
        description: r.get(4)?,
        due: r.get(5)?,
        reason: r.get(6)?,
        status: ChangeStatus::parse(&status),
        channel_id: r.get(8)?,
        message_id: r.get(9)?,
        decided_by: r.get(10)?,
    })
}

/// `<source>:<external_id>` of a live stored message.
fn evidence_exists(conn: &rusqlite::Connection, id: &str) -> Result<bool> {
    let Some((source, ext)) = id.split_once(':') else {
        return Ok(false);
    };
    if source.is_empty() || ext.is_empty() {
        return Ok(false);
    }
    Ok(conn
        .query_row(
            "SELECT 1 FROM messages WHERE source = ?1 AND external_id = ?2 AND deleted = 0",
            params![source, ext],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// Replaces any open proposal for the candidate; its card, if posted, is marked for an edit.
fn supersede(conn: &rusqlite::Connection, candidate_id: i64, at: i64) -> Result<()> {
    conn.execute(
        "UPDATE todo_changes SET status = 'superseded', stale = (message_id IS NOT NULL),
                updated_at = ?2
         WHERE candidate_id = ?1 AND status = 'pending'",
        params![candidate_id, at],
    )?;
    Ok(())
}

impl Db {
    /// Applies one judgment in one transaction. See the module docs for what each op may do.
    pub fn apply_todo_judgment(&mut self, j: &TodoJudgment, at: i64) -> Result<JudgmentReport> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut r = JudgmentReport::default();
        for (i, item) in j.items.iter().enumerate() {
            if i >= MAX_JUDGMENT_ITEMS {
                r.skipped.push((i, "limit"));
                continue;
            }
            if let Some(why) = check_item(&tx, item)? {
                r.skipped.push((i, why));
                continue;
            }
            let id = match &item.op {
                TodoOp::New {
                    item_key,
                    project,
                    title,
                    description,
                    due,
                } => {
                    let t = NewTodo {
                        project: project.clone(),
                        title: title.clone(),
                        description: description.clone(),
                        due: due.clone(),
                        source_note: j.note.clone(),
                        item_key: Some(item_key.clone()),
                    };
                    if insert_candidate(&tx, &t, at)? {
                        r.added += 1;
                    } else {
                        r.skipped.push((i, "duplicate"));
                    }
                    continue;
                }
                TodoOp::Update { id, .. } | TodoOp::Cancel { id } | TodoOp::Same { id } => *id,
            };
            let found = tx
                .query_row(
                    &format!("SELECT {COLUMNS} FROM todo_candidates WHERE id = ?1"),
                    [id],
                    row,
                )
                .optional()?;
            let Some(c) = found.filter(|c| c.source_note == j.note) else {
                r.skipped.push((i, "not this note"));
                continue;
            };
            let outcome = match &item.op {
                TodoOp::Same { .. } => Some("unchanged"),
                TodoOp::Update {
                    title,
                    description,
                    due,
                    ..
                } => update(
                    &tx,
                    &c,
                    title,
                    description,
                    due.as_deref(),
                    &item.reason,
                    at,
                )?,
                TodoOp::Cancel { .. } => cancel(&tx, &c, &item.reason, at)?,
                TodoOp::New { .. } => unreachable!("handled above"),
            };
            match outcome {
                Some("unchanged") => r.unchanged += 1,
                Some("edited") => r.edited += 1,
                Some("revived") => r.revived += 1,
                Some("cancelled") => r.cancelled += 1,
                Some("proposed") => r.proposed += 1,
                Some(other) => r.skipped.push((i, other)),
                None => r.skipped.push((i, "busy")),
            }
        }
        tx.commit()?;
        Ok(r)
    }

    /// Change proposals not yet posted.
    pub fn unposted_todo_changes(&self) -> Result<Vec<TodoChange>> {
        self.changes("status = 'pending' AND message_id IS NULL")
    }

    /// Posted proposals whose card must be edited (superseded).
    pub fn stale_todo_changes(&self) -> Result<Vec<TodoChange>> {
        self.changes("stale = 1")
    }

    /// Proposals a run left mid-call: Hub may or may not have changed.
    pub fn stuck_todo_changes(&self) -> Result<Vec<TodoChange>> {
        self.changes("status = 'applying'")
    }

    pub fn todo_change(&self, id: i64) -> Result<Option<TodoChange>> {
        Ok(self.changes_where("id = ?1", [id])?.into_iter().next())
    }

    fn changes(&self, filter: &str) -> Result<Vec<TodoChange>> {
        self.changes_where(filter, [])
    }

    fn changes_where(&self, filter: &str, p: impl rusqlite::Params) -> Result<Vec<TodoChange>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {CHANGE_COLUMNS} FROM todo_changes WHERE {filter} ORDER BY id"
        ))?;
        Ok(stmt
            .query_map(p, change_row)?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn set_todo_change_posted(
        &self,
        id: i64,
        channel_id: &str,
        message_id: &str,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE todo_changes SET channel_id = ?2, message_id = ?3 WHERE id = ?1",
            params![id, channel_id, message_id],
        )?;
        Ok(())
    }

    pub fn clear_todo_change_stale(&self, id: i64) -> Result<()> {
        self.conn
            .execute("UPDATE todo_changes SET stale = 0 WHERE id = ?1", [id])?;
        Ok(())
    }

    /// Moves a proposal from `from` to `to`; false when it is not in `from`. Reaching
    /// `applied` also copies its values onto the candidate, in the same transaction.
    pub fn move_todo_change(
        &mut self,
        id: i64,
        from: ChangeStatus,
        to: ChangeStatus,
        by: Option<&str>,
        at: i64,
    ) -> Result<bool> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let n = tx.execute(
            "UPDATE todo_changes SET status = ?3, decided_by = COALESCE(?4, decided_by),
                    updated_at = ?5
             WHERE id = ?1 AND status = ?2",
            params![id, from.as_str(), to.as_str(), by, at],
        )?;
        if n == 1 && to == ChangeStatus::Applied {
            tx.execute(
                "UPDATE todo_candidates SET (title, description, due, updated_at) =
                     (SELECT title, description, due, ?2 FROM todo_changes WHERE id = ?1)
                 WHERE id = (SELECT candidate_id FROM todo_changes WHERE id = ?1)",
                params![id, at],
            )?;
        }
        tx.commit()?;
        Ok(n == 1)
    }
}

fn check_item(conn: &rusqlite::Connection, item: &TodoItem) -> Result<Option<&'static str>> {
    if item.reason.trim().is_empty() {
        return Ok(Some("no reason"));
    }
    match &item.op {
        TodoOp::Same { .. } => return Ok(None),
        TodoOp::New {
            title,
            project,
            item_key,
            ..
        } if title.trim().is_empty() || project.trim().is_empty() || item_key.trim().is_empty() => {
            return Ok(Some("empty field"));
        }
        TodoOp::Update { title, .. } if title.trim().is_empty() => {
            return Ok(Some("empty field"));
        }
        _ => {}
    }
    if item.evidence.is_empty() {
        return Ok(Some("no evidence"));
    }
    for e in &item.evidence {
        if !evidence_exists(conn, e)? {
            return Ok(Some("unknown evidence"));
        }
    }
    Ok(None)
}

/// New content for a candidate, by its state. Returns the outcome name, or None when a
/// person is in the middle of it (approved, registering, failed, cancelled).
fn update(
    conn: &rusqlite::Connection,
    c: &TodoCandidate,
    title: &str,
    description: &str,
    due: Option<&str>,
    reason: &str,
    at: i64,
) -> Result<Option<&'static str>> {
    if (c.title.as_str(), c.description.as_str(), c.due.as_deref()) == (title, description, due) {
        return Ok(Some("unchanged"));
    }
    let set = |extra: &str| -> Result<bool> {
        // OR IGNORE: a title that collides with another candidate of the note is skipped.
        Ok(conn.execute(
            &format!(
                "UPDATE OR IGNORE todo_candidates SET title = ?2, description = ?3, due = ?4,
                        updated_at = ?5, {extra}
                 WHERE id = ?1"
            ),
            params![c.id, title, description, due, at],
        )? == 1)
    };
    let dup = |ok: bool, name| Some(if ok { name } else { "duplicate" });
    Ok(match c.status {
        TodoStatus::Candidate => dup(set("stale = (message_id IS NOT NULL)")?, "edited"),
        // A rejected to-do whose requirement changed is worth a second look: a fresh card.
        TodoStatus::Rejected => dup(
            set(
                "status = 'candidate', decided_by = NULL, channel_id = NULL, message_id = NULL, stale = 0",
            )?,
            "revived",
        ),
        TodoStatus::Registered => {
            propose(conn, c.id, "update", title, description, due, reason, at)?;
            Some("proposed")
        }
        _ => None,
    })
}

fn cancel(
    conn: &rusqlite::Connection,
    c: &TodoCandidate,
    reason: &str,
    at: i64,
) -> Result<Option<&'static str>> {
    Ok(match c.status {
        TodoStatus::Candidate => {
            conn.execute(
                "UPDATE todo_candidates SET status = 'cancelled', stale = (message_id IS NOT NULL),
                        updated_at = ?2
                 WHERE id = ?1 AND status = 'candidate'",
                params![c.id, at],
            )?;
            Some("cancelled")
        }
        TodoStatus::Rejected | TodoStatus::Cancelled => Some("unchanged"),
        // Registered work may already be under way: people decide in Hub.
        TodoStatus::Registered => {
            propose(
                conn,
                c.id,
                "cancel",
                &c.title,
                &c.description,
                c.due.as_deref(),
                reason,
                at,
            )?;
            Some("proposed")
        }
        _ => None,
    })
}

#[allow(clippy::too_many_arguments)]
fn propose(
    conn: &rusqlite::Connection,
    candidate_id: i64,
    op: &str,
    title: &str,
    description: &str,
    due: Option<&str>,
    reason: &str,
    at: i64,
) -> Result<()> {
    supersede(conn, candidate_id, at)?;
    conn.execute(
        "INSERT INTO todo_changes (candidate_id, op, title, description, due, reason,
             created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
        params![candidate_id, op, title, description, due, reason, at],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Message, TodoStatus::*};

    const NOTE: &str = "notes/decision/login.md";

    fn db_with_evidence() -> Db {
        let mut db = Db::open_in_memory().unwrap();
        db.upsert_message(&Message {
            source: "discord".into(),
            channel_id: "c".into(),
            channel_name: "c".into(),
            author_id: "a".into(),
            author_name: "a".into(),
            ts: 1,
            text: "기한 미룸".into(),
            url: String::new(),
            external_id: "9".into(),
            edited_at: None,
            batch_id: None,
            parent_channel_id: None,
        })
        .unwrap();
        db
    }

    fn judge(db: &mut Db, json: &str) -> JudgmentReport {
        let j: TodoJudgment = serde_json::from_str(json).unwrap();
        db.apply_todo_judgment(&j, 10).unwrap()
    }

    fn new_item(key: &str, title: &str) -> String {
        format!(
            r#"{{"op":"new","item_key":"{key}","project":"expo","title":"{title}","due":"2026-12-14","reason":"회의 결정","evidence":["discord:9"]}}"#
        )
    }

    fn update_item(id: i64, title: &str) -> String {
        format!(
            r#"{{"op":"update","id":{id},"title":"{title}","due":"2026-12-21","reason":"기한 변경","evidence":["discord:9"]}}"#
        )
    }

    fn one(items: &[String]) -> String {
        format!(r#"{{"note":"{NOTE}","items":[{}]}}"#, items.join(","))
    }

    #[test]
    fn new_items_need_evidence_and_do_not_duplicate() {
        let mut db = db_with_evidence();
        let r = judge(
            &mut db,
            &one(&[new_item("k1", "로그인"), new_item("k1", "다른 제목")]),
        );
        assert_eq!((r.added, r.skipped.clone()), (1, vec![(1, "duplicate")]));
        let bad = r#"{"note":"n","items":[
            {"op":"new","item_key":"k2","project":"expo","title":"t","reason":"r","evidence":[]},
            {"op":"new","item_key":"k3","project":"expo","title":"t","reason":"r","evidence":["discord:404"]},
            {"op":"new","item_key":"k4","project":"expo","title":"t","reason":"","evidence":["discord:9"]}]}"#;
        let r = judge(&mut db, bad);
        assert_eq!(
            r.skipped,
            vec![
                (0, "no evidence"),
                (1, "unknown evidence"),
                (2, "no reason")
            ]
        );
    }

    #[test]
    fn update_edits_revives_or_proposes_by_state() {
        let mut db = db_with_evidence();
        judge(
            &mut db,
            &one(&[
                new_item("k1", "a"),
                new_item("k2", "b"),
                new_item("k3", "c"),
            ]),
        );
        db.set_todo_posted(1, "ch", "m1").unwrap();
        db.move_todo(2, Candidate, Rejected, Some("u"), None, 1)
            .unwrap();
        db.move_todo(3, Candidate, Approved, Some("u"), None, 1)
            .unwrap();
        db.move_todo(3, Approved, Registering, None, None, 1)
            .unwrap();
        db.move_todo(3, Registering, Registered, None, Some("EXPO-1"), 1)
            .unwrap();

        let r = judge(
            &mut db,
            &one(&[
                update_item(1, "a2"),
                update_item(2, "b2"),
                update_item(3, "c2"),
            ]),
        );
        assert_eq!((r.edited, r.revived, r.proposed), (1, 1, 1));
        // Edited in place, card marked for an edit.
        assert_eq!(db.stale_todo_candidates().unwrap()[0].title, "a2");
        // Revived: back to candidate with no card, so it posts again.
        let b = db.todo_candidate(2).unwrap().unwrap();
        assert_eq!((b.status, b.message_id), (Candidate, None));
        // Registered: Hub untouched, a proposal waits for a person.
        let c = db.todo_candidate(3).unwrap().unwrap();
        assert_eq!(c.title, "c");
        let ch = db.unposted_todo_changes().unwrap();
        assert_eq!((ch.len(), ch[0].title.as_str()), (1, "c2"));
    }

    #[test]
    fn newer_proposal_supersedes_and_applied_copies_values() {
        let mut db = db_with_evidence();
        judge(&mut db, &one(&[new_item("k1", "a")]));
        db.move_todo(1, Candidate, Approved, Some("u"), None, 1)
            .unwrap();
        db.move_todo(1, Approved, Registering, None, None, 1)
            .unwrap();
        db.move_todo(1, Registering, Registered, None, Some("EXPO-1"), 1)
            .unwrap();
        judge(&mut db, &one(&[update_item(1, "a2")]));
        db.set_todo_change_posted(1, "ch", "m").unwrap();
        judge(&mut db, &one(&[update_item(1, "a3")]));
        assert_eq!(
            db.stale_todo_changes().unwrap()[0].status,
            ChangeStatus::Superseded
        );
        // The superseded one can no longer be applied.
        assert!(
            !db.move_todo_change(
                1,
                ChangeStatus::Pending,
                ChangeStatus::Applying,
                Some("u"),
                2
            )
            .unwrap()
        );
        assert!(
            db.move_todo_change(
                2,
                ChangeStatus::Pending,
                ChangeStatus::Applying,
                Some("u"),
                2
            )
            .unwrap()
        );
        assert!(
            db.move_todo_change(2, ChangeStatus::Applying, ChangeStatus::Applied, None, 3)
                .unwrap()
        );
        let c = db.todo_candidate(1).unwrap().unwrap();
        assert_eq!(
            (c.title.as_str(), c.due.as_deref()),
            ("a3", Some("2026-12-21"))
        );
    }

    #[test]
    fn cancel_and_foreign_ids() {
        let mut db = db_with_evidence();
        judge(&mut db, &one(&[new_item("k1", "a")]));
        db.set_todo_posted(1, "ch", "m").unwrap();
        let cancel = r#"{"op":"cancel","id":1,"reason":"보류","evidence":["discord:9"]}"#;
        assert_eq!(judge(&mut db, &one(&[cancel.into()])).cancelled, 1);
        let t = db.stale_todo_candidates().unwrap();
        assert_eq!(t[0].status, Cancelled);
        // Ids from another note are refused.
        let other = r#"{"note":"other.md","items":[{"op":"same","id":1,"reason":"x"}]}"#;
        assert_eq!(judge(&mut db, other).skipped, vec![(0, "not this note")]);
    }
}
