//! To-do judgments for the BE, kept in the `todo_outbox` table of `llm.db` (#36).
//!
//! After the wiki commit, the generator writes one row per judgment (`new`, `update`, `cancel`).
//! The BE command (#113) reads the rows with `committed = 1`. The generator never reads the
//! original DB. Rows hold note paths and source ids. They never hold message text in logs.
//!
//! Decisions: `docs/llm-decisions.md` 15.1, 15.2, 15.3, 15.6.
//!
//! [`derive`] is pure. It compares one committed note with the last rows written for it and
//! returns the rows to write now. [`read_note_state`] reads the committed file from disk.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};

use serde_yaml_ng::Value;

use crate::action_items::{ActionItem, RowsError, rows_from_yaml};
use crate::note::{NoteParseError, parse_note};
use crate::runs::{RunId, Runs, RunsError};

/// Most rows one note emits per run. The BE accepts at most 30 items per judgment.
/// Rows past the cap wait for the next write of the note: the diff catches up then.
pub const MAX_ITEMS_PER_NOTE: usize = 30;

const REASON_NEW: &str = "회의 노트 액션 아이템 추가";
const REASON_UPDATE: &str = "회의 노트 액션 아이템 변경";
const REASON_CANCEL_PREFIX: &str = "회의 노트 액션 아이템 제거: ";

/// The kind of judgment a row carries. Stored as `new`, `update` or `cancel`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutboxOp {
    New,
    Update,
    Cancel,
}

impl OutboxOp {
    /// The value stored in `todo_outbox.op`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Update => "update",
            Self::Cancel => "cancel",
        }
    }

    /// Accepts only the exact values of [`OutboxOp::as_str`].
    pub fn parse(s: &str) -> Option<Self> {
        [Self::New, Self::Update, Self::Cancel]
            .into_iter()
            .find(|op| op.as_str() == s)
    }
}

/// One row to write to `todo_outbox`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboxItem {
    /// Note path, relative to the wiki folder, with `/` separators.
    pub note: String,
    /// `<note path>#<action item id>`. The id is never reused in the note.
    pub item_key: String,
    pub op: OutboxOp,
    /// The row's `task`.
    pub title: String,
    /// `원문 언급: <mentioned>` and `출처 노트: <note path>`, one per line.
    pub description: String,
    /// Project of the group that wrote the note. `None` when unknown.
    pub project: Option<String>,
    /// Source ids of the row (`<source>:<external_id>`).
    pub evidence: Vec<String>,
    /// Fixed Korean text per op. Never the message text.
    pub reason: String,
}

/// The last committed row of one item key. Read back for the diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LastEmitted {
    pub op: OutboxOp,
    pub title: String,
    pub description: String,
    pub evidence: Vec<String>,
}

/// The facts of one committed note that the diff needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteState {
    /// Note path, relative to the wiki folder, with `/` separators.
    pub path: String,
    /// `type` is `meeting`.
    pub is_meeting: bool,
    /// `status` is `active`. `draft` and `superseded` notes emit nothing (15.3).
    pub is_active: bool,
    /// `hub_task_key` is set (not null). Such notes emit nothing.
    pub linked: bool,
    /// Project of the group that wrote the note. `None` when unknown.
    pub project: Option<String>,
    /// Action item rows, removed rows included.
    pub rows: Vec<ActionItem>,
}

/// The rows to write for one committed note. Pure: no file or DB access.
///
/// Active row: `new` when no committed row exists; `update` when the title, description or
/// evidence differs from the last committed row. Removed row: `cancel` when the last committed
/// row is not a `cancel`. Rows come in id order, at most [`MAX_ITEMS_PER_NOTE`].
pub fn derive(note: &NoteState, last: &HashMap<String, LastEmitted>) -> Vec<OutboxItem> {
    if !note.is_meeting || !note.is_active || note.linked {
        return Vec::new();
    }
    let mut rows: Vec<&ActionItem> = note.rows.iter().collect();
    rows.sort_by_key(|row| row.id);
    let mut out = Vec::new();
    for row in rows {
        let item_key = format!("{}#{}", note.path, row.id);
        let prev = last.get(&item_key);
        let Some(removed) = row.removed else {
            let description = description_of(note, row);
            let (op, reason) = match prev {
                None => (OutboxOp::New, REASON_NEW.to_owned()),
                Some(p)
                    if p.title != row.task
                        || p.description != description
                        || p.evidence != row.source =>
                {
                    (OutboxOp::Update, REASON_UPDATE.to_owned())
                }
                Some(_) => continue,
            };
            out.push(item(note, row, item_key, op, reason));
            continue;
        };
        if prev.is_some_and(|p| p.op != OutboxOp::Cancel) {
            let reason = format!("{REASON_CANCEL_PREFIX}{}", removed.as_str());
            out.push(item(note, row, item_key, OutboxOp::Cancel, reason));
        }
    }
    out.truncate(MAX_ITEMS_PER_NOTE);
    out
}

/// `원문 언급: <mentioned>` and `출처 노트: <note path>`, one per line.
fn description_of(note: &NoteState, row: &ActionItem) -> String {
    format!("원문 언급: {}\n출처 노트: {}", row.mentioned, note.path)
}

fn item(
    note: &NoteState,
    row: &ActionItem,
    item_key: String,
    op: OutboxOp,
    reason: String,
) -> OutboxItem {
    OutboxItem {
        note: note.path.clone(),
        item_key,
        op,
        title: row.task.clone(),
        description: description_of(note, row),
        project: note.project.clone(),
        evidence: row.source.clone(),
        reason,
    }
}

/// Why a committed note could not be read for the outbox.
#[derive(Debug, thiserror::Error)]
pub enum OutboxError {
    /// The committed note file could not be read.
    #[error("cannot read committed note")]
    Read(#[source] io::Error),
    /// The committed note has no valid frontmatter.
    #[error("committed note has no valid frontmatter")]
    Note(#[from] NoteParseError),
    /// The committed note has an `action_items` value that cannot be read.
    #[error("committed note has bad action_items")]
    Rows(#[from] RowsError),
    /// The outbox table could not be read or written.
    #[error(transparent)]
    Runs(#[from] RunsError),
}

/// Counts of the rows written in one run. Logged; the text never is.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct OutboxCounts {
    pub new: usize,
    pub update: usize,
    pub cancel: usize,
}

/// Writes the judgments of the committed notes, in one transaction. Call it after the wiki
/// commit only. `notes` holds each committed path (relative to `wiki_root`) with its project.
/// Each path is derived once, so one run never holds the same `item_key` twice.
pub fn write_after_commit(
    runs: &Runs,
    run: RunId,
    wiki_root: &Path,
    notes: &[(PathBuf, Option<String>)],
    created_at: &str,
) -> Result<OutboxCounts, OutboxError> {
    let last = runs.todo_last_emitted()?;
    let mut items = Vec::new();
    for (path, project) in notes {
        let mut state = read_note_state(wiki_root, &rel_text(path))?;
        state.project = project.clone();
        items.extend(derive(&state, &last));
    }
    let mut counts = OutboxCounts::default();
    for item in &items {
        match item.op {
            OutboxOp::New => counts.new += 1,
            OutboxOp::Update => counts.update += 1,
            OutboxOp::Cancel => counts.cancel += 1,
        }
    }
    runs.write_todo_outbox(run, &items, created_at)?;
    eprintln!(
        "llm-wiki: todo outbox new={} update={} cancel={}",
        counts.new, counts.update, counts.cancel
    );
    Ok(counts)
}

/// A relative path with `/` separators, as the item keys use.
pub fn rel_text(path: &Path) -> String {
    path.components()
        .map(|part| part.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

/// Reads the committed note `rel` (relative to `wiki_root`) into a [`NoteState`].
/// `project` is left `None`; the caller sets it.
pub fn read_note_state(wiki_root: &Path, rel: &str) -> Result<NoteState, OutboxError> {
    let text = std::fs::read_to_string(wiki_root.join(rel)).map_err(OutboxError::Read)?;
    let parsed = parse_note(&text)?;
    let fm = &parsed.frontmatter;
    let is_meeting = fm.get("type").and_then(Value::as_str) == Some("meeting");
    let is_active = fm.get("status").and_then(Value::as_str) == Some("active");
    let linked = !matches!(fm.get("hub_task_key"), None | Some(Value::Null));
    // A note that emits nothing is not parsed further. Its rows may be in an old layout (15.9),
    // and that must not fail the run on every later commit of the note.
    let rows = if is_meeting && is_active && !linked {
        rows_from_yaml(fm.get("action_items"))?
    } else {
        Vec::new()
    };
    Ok(NoteState {
        path: rel.to_owned(),
        is_meeting,
        is_active,
        linked,
        project: None,
        rows,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::{Value as Json, json};

    use super::*;
    use crate::action_items::RemoveReason;

    const PATH: &str = "meetings/2026-12-01-sprint.md";

    fn row(id: u32, task: &str, mentioned: &str, source: &[&str]) -> ActionItem {
        ActionItem {
            id,
            task: task.to_owned(),
            mentioned: mentioned.to_owned(),
            source: source.iter().map(|s| (*s).to_owned()).collect(),
            removed: None,
        }
    }

    fn removed(mut r: ActionItem, reason: RemoveReason) -> ActionItem {
        r.removed = Some(reason);
        r
    }

    fn note(rows: Vec<ActionItem>) -> NoteState {
        NoteState {
            path: PATH.to_owned(),
            is_meeting: true,
            is_active: true,
            linked: false,
            project: Some("cookie".to_owned()),
            rows,
        }
    }

    fn last_of(op: OutboxOp, r: &ActionItem) -> LastEmitted {
        LastEmitted {
            op,
            title: r.task.clone(),
            description: format!("원문 언급: {}\n출처 노트: {PATH}", r.mentioned),
            evidence: r.source.clone(),
        }
    }

    fn last_map(id: u32, last: LastEmitted) -> HashMap<String, LastEmitted> {
        HashMap::from([(format!("{PATH}#{id}"), last)])
    }

    #[test]
    fn active_rows_without_history_are_new() {
        let rows = vec![
            row(1, "예산 안 올리기", "담당 \"민수\"", &["slack:1"]),
            row(2, "배포 목요일", "없음", &["slack:2"]),
        ];
        let out = derive(&note(rows), &HashMap::new());
        assert_eq!(out.len(), 2);
        assert!(out.iter().all(|i| i.op == OutboxOp::New));
        assert_eq!(out[0].item_key, format!("{PATH}#1"));
        assert_eq!(out[0].title, "예산 안 올리기");
        assert_eq!(
            out[0].description,
            format!("원문 언급: 담당 \"민수\"\n출처 노트: {PATH}")
        );
        assert_eq!(out[0].evidence, vec!["slack:1".to_owned()]);
        assert_eq!(out[0].reason, "회의 노트 액션 아이템 추가");
        assert_eq!(out[0].project.as_deref(), Some("cookie"));
    }

    #[test]
    fn unchanged_row_emits_nothing() {
        let r = row(1, "배포 목요일", "없음", &["slack:2"]);
        let last = last_map(1, last_of(OutboxOp::New, &r));
        assert!(derive(&note(vec![r]), &last).is_empty());
    }

    #[test]
    fn changed_title_description_or_evidence_is_update() {
        let before = row(1, "배포 목요일", "없음", &["slack:2"]);
        let last = last_map(1, last_of(OutboxOp::New, &before));
        let cases = [
            row(1, "배포 금요일", "없음", &["slack:2"]),
            row(1, "배포 목요일", "기한 \"11/6\"", &["slack:2"]),
            row(1, "배포 목요일", "없음", &["slack:2", "slack:9"]),
        ];
        for changed in cases {
            let out = derive(&note(vec![changed]), &last);
            assert_eq!(out.len(), 1);
            assert_eq!(out[0].op, OutboxOp::Update);
            assert_eq!(out[0].reason, "회의 노트 액션 아이템 변경");
        }
    }

    #[test]
    fn removed_row_with_live_history_is_cancel() {
        let r = row(1, "배포 목요일", "없음", &["slack:2"]);
        let last = last_map(1, last_of(OutboxOp::New, &r));
        for (reason, text) in [
            (RemoveReason::Done, "done"),
            (RemoveReason::Cancelled, "cancelled"),
            (RemoveReason::Replaced, "replaced"),
        ] {
            let out = derive(&note(vec![removed(r.clone(), reason)]), &last);
            assert_eq!(out.len(), 1);
            assert_eq!(out[0].op, OutboxOp::Cancel);
            assert_eq!(out[0].reason, format!("회의 노트 액션 아이템 제거: {text}"));
            assert_eq!(out[0].title, "배포 목요일");
        }
    }

    #[test]
    fn removed_row_never_emitted_or_already_cancelled_emits_nothing() {
        let r = row(1, "배포 목요일", "없음", &["slack:2"]);
        let gone = removed(r.clone(), RemoveReason::Done);
        assert!(derive(&note(vec![gone.clone()]), &HashMap::new()).is_empty());
        let last = last_map(1, last_of(OutboxOp::Cancel, &r));
        assert!(derive(&note(vec![gone]), &last).is_empty());
    }

    #[test]
    fn draft_superseded_non_meeting_and_linked_notes_emit_nothing() {
        let rows = vec![row(1, "배포 목요일", "없음", &["slack:2"])];
        let mut draft = note(rows.clone());
        draft.is_active = false;
        assert!(derive(&draft, &HashMap::new()).is_empty());
        let mut topic = note(rows.clone());
        topic.is_meeting = false;
        assert!(derive(&topic, &HashMap::new()).is_empty());
        let mut linked = note(rows);
        linked.linked = true;
        assert!(derive(&linked, &HashMap::new()).is_empty());
    }

    #[test]
    fn at_most_thirty_rows_in_id_order() {
        let rows: Vec<ActionItem> = (1..=35)
            .rev()
            .map(|id| row(id, &format!("할 일 {id}"), "없음", &["slack:1"]))
            .collect();
        let out = derive(&note(rows), &HashMap::new());
        assert_eq!(out.len(), MAX_ITEMS_PER_NOTE);
        let keys: Vec<String> = out.iter().map(|i| i.item_key.clone()).collect();
        assert_eq!(
            keys.first().map(String::as_str),
            Some(format!("{PATH}#1").as_str())
        );
        assert_eq!(
            keys.last().map(String::as_str),
            Some(format!("{PATH}#30").as_str())
        );
    }

    #[test]
    fn spilled_rows_come_on_the_next_derive() {
        let rows: Vec<ActionItem> = (1..=31)
            .map(|id| row(id, &format!("할 일 {id}"), "없음", &["slack:1"]))
            .collect();
        let first = derive(&note(rows.clone()), &HashMap::new());
        let mut last = HashMap::new();
        for item in &first {
            last.insert(
                item.item_key.clone(),
                LastEmitted {
                    op: item.op,
                    title: item.title.clone(),
                    description: item.description.clone(),
                    evidence: item.evidence.clone(),
                },
            );
        }
        let second = derive(&note(rows), &last);
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].item_key, format!("{PATH}#31"));
        assert_eq!(second[0].op, OutboxOp::New);
    }

    /// The JSON shape the BE reads (`common::TodoJudgment`, #113). `update` and `cancel` need an
    /// `id` there. #113 resolves it from `item_key`, so this test puts in the placeholder `1`.
    fn be_judgment(note: &str, items: &[OutboxItem]) -> Json {
        let items: Vec<Json> = items
            .iter()
            .map(|i| match i.op {
                OutboxOp::New => json!({
                    "op": "new", "item_key": i.item_key, "project": i.project,
                    "title": i.title, "description": i.description, "due": null,
                    "reason": i.reason, "evidence": i.evidence,
                }),
                OutboxOp::Update => json!({
                    "op": "update", "id": 1, "item_key": i.item_key,
                    "title": i.title, "description": i.description, "due": null,
                    "reason": i.reason, "evidence": i.evidence,
                }),
                OutboxOp::Cancel => json!({
                    "op": "cancel", "id": 1, "item_key": i.item_key,
                    "reason": i.reason, "evidence": i.evidence,
                }),
            })
            .collect();
        json!({ "note": note, "items": items })
    }

    fn sample_items(project: Option<&str>) -> Vec<OutboxItem> {
        vec![
            OutboxItem {
                note: PATH.to_owned(),
                item_key: format!("{PATH}#1"),
                op: OutboxOp::New,
                title: "배포 목요일".to_owned(),
                description: format!("원문 언급: 없음\n출처 노트: {PATH}"),
                project: project.map(str::to_owned),
                evidence: vec!["slack:1".to_owned()],
                reason: REASON_NEW.to_owned(),
            },
            OutboxItem {
                note: PATH.to_owned(),
                item_key: format!("{PATH}#2"),
                op: OutboxOp::Update,
                title: "예산 안 올리기".to_owned(),
                description: format!("원문 언급: 기한 \"11/6\"\n출처 노트: {PATH}"),
                project: project.map(str::to_owned),
                evidence: vec!["slack:2".to_owned(), "slack:3".to_owned()],
                reason: REASON_UPDATE.to_owned(),
            },
            OutboxItem {
                note: PATH.to_owned(),
                item_key: format!("{PATH}#3"),
                op: OutboxOp::Cancel,
                title: "옛 할 일".to_owned(),
                description: format!("원문 언급: 없음\n출처 노트: {PATH}"),
                project: project.map(str::to_owned),
                evidence: vec!["slack:4".to_owned()],
                reason: format!("{REASON_CANCEL_PREFIX}done"),
            },
        ]
    }

    #[test]
    fn be_contract_reads_new_update_and_cancel() {
        let json = be_judgment(PATH, &sample_items(Some("cookie")));
        let judgment: common::TodoJudgment =
            serde_json::from_value(json).expect("BE contract accepts the outbox shape");
        assert_eq!(judgment.note, PATH);
        assert_eq!(judgment.items.len(), 3);
        assert!(matches!(judgment.items[0].op, common::TodoOp::New { .. }));
        assert!(matches!(
            judgment.items[1].op,
            common::TodoOp::Update { .. }
        ));
        assert!(matches!(
            judgment.items[2].op,
            common::TodoOp::Cancel { .. }
        ));
        assert_eq!(judgment.items[2].reason, "회의 노트 액션 아이템 제거: done");
        assert_eq!(judgment.items[1].evidence.len(), 2);
    }

    #[test]
    fn be_contract_refuses_null_project_for_new_rows() {
        // Known gap: `common::TodoOp::New.project` is a `String` (BE-owned). A row with an
        // unknown project sends `null` and the BE refuses it. Reported to the coordinator; the
        // BE decides (#113). When the BE accepts `null`, this test must change.
        let json = be_judgment(PATH, &sample_items(None));
        assert!(serde_json::from_value::<common::TodoJudgment>(json).is_err());
    }

    #[test]
    fn draft_note_with_bad_rows_is_read_and_emits_nothing() {
        let dir = tempfile::tempdir().expect("temp dir");
        let rel = "notes/meeting/draft.md";
        std::fs::create_dir_all(dir.path().join("notes/meeting")).expect("dir");
        let text = "---\ntype: meeting\nstatus: draft\nhub_task_key: null\naction_items:\n  - id: 1\n    task: a\n    mentioned: 없음\n    source: []\n  - task: b\n    mentioned: 없음\n    source: []\n---\n# 제목\n";
        std::fs::write(dir.path().join(rel), text).expect("write");
        let state = read_note_state(dir.path(), rel).expect("draft note is read without rows");
        assert!(derive(&state, &HashMap::new()).is_empty());

        let active = text.replace("status: draft", "status: active");
        std::fs::write(dir.path().join(rel), active).expect("write");
        assert!(matches!(
            read_note_state(dir.path(), rel),
            Err(OutboxError::Rows(_))
        ));
    }
}
