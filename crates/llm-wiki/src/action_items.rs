//! Action item rows of a `type: meeting` note.
//!
//! The model never writes rows. It sends [`Command`]s. This module applies them, assigns ids,
//! keeps removed rows (so an id is never reused), and renders the rows for the frontmatter and
//! for the `## 액션 아이템` table. Pure: no file or network access.

use std::collections::BTreeSet;

use serde_yaml_ng::{Mapping, Value};

use crate::frontmatter_edit::{closing_index, set_top_block};
use crate::note::parse_note;

/// Most commands one `action_items` list may hold.
pub const MAX_COMMANDS: usize = 30;

const TABLE_HEADER: &str = "| ID | 할 일 | 담당자 | 기한 | 원문 언급 | 출처 |";
const TABLE_SEPARATOR: &str = "|---|---|---|---|---|---|";
/// The line that opens the list of removed rows in the body.
pub const REMOVED_HEADING: &str = "제거된 항목:";
/// The body heading that holds the table.
const TABLE_SECTION: &str = "## 액션 아이템";
/// The table text when no row is active.
pub const NO_ACTIVE_ROWS: &str = "없음";

/// Why a row was removed. The yaml values are `done`, `cancelled` and `replaced`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoveReason {
    Done,
    Cancelled,
    Replaced,
}

impl RemoveReason {
    /// Every allowed value, in schema order.
    pub const ALL: [RemoveReason; 3] = [Self::Done, Self::Cancelled, Self::Replaced];

    /// The value stored in frontmatter and sent to the model.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Cancelled => "cancelled",
            Self::Replaced => "replaced",
        }
    }

    /// Accepts only the exact values of [`RemoveReason::as_str`].
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|reason| reason.as_str() == s)
    }
}

/// One row of the action item list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionItem {
    /// Assigned by code. Never reused in the same note.
    pub id: u32,
    /// The task text. Changed only by a new row.
    pub task: String,
    /// The `원문 언급` value (`담당 "..."`, `기한 "..."`, or `없음`).
    pub mentioned: String,
    /// Source ids that back the row. No duplicates.
    pub source: Vec<String>,
    /// `None` for an active row. `Some` for a removed row, which stays in the list.
    pub removed: Option<RemoveReason>,
}

/// The content of a new row: an `add`, or the `replaced_by` of a `remove`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewRow {
    pub task: String,
    pub mentioned: String,
    pub source: Vec<String>,
}

/// One change the model asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Adds a row.
    Add(NewRow),
    /// Changes the `mentioned` value of an active row and appends new source ids. The task is
    /// not changed.
    Update {
        id: u32,
        mentioned: String,
        source: Vec<String>,
    },
    /// Marks an active row as removed. `replaced_by` adds a new row when it is `Some`.
    Remove {
        id: u32,
        reason: RemoveReason,
        replaced_by: Option<NewRow>,
    },
}

/// What [`apply`] did. `items` is the full list, removed rows included.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Applied {
    pub items: Vec<ActionItem>,
    /// Ids of rows added in this batch, in order.
    pub added: Vec<u32>,
    /// Ids of rows changed by `update`, in order. An id may repeat when it is updated twice.
    pub updated: Vec<u32>,
    /// Ids of rows removed in this batch, in order.
    pub removed: Vec<u32>,
    /// New rows dropped because their normalized task equals an earlier row or an earlier new row.
    pub dropped_duplicates: usize,
}

/// The kind of problem with one command. Names no text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CmdErrorKind {
    /// More than [`MAX_COMMANDS`] commands.
    TooManyCommands,
    /// The id is not in the list.
    UnknownId,
    /// The row was already removed, earlier or in this batch.
    AlreadyRemoved,
    /// The task is empty after trimming.
    EmptyTask,
    /// The source list is empty.
    EmptySource,
    /// The task or `mentioned` has a line break or `|`, which would break the table.
    BadText,
    /// `replaced_by` has the same task as the row it replaces. The replacement would be lost.
    SelfReplacement,
    /// The next row id would pass `u32::MAX`.
    IdOverflow,
}

/// One rejected command. `command` is the 1-based position, or `None` for the whole list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CmdError {
    pub command: Option<usize>,
    pub kind: CmdErrorKind,
}

/// The stored rows could not be read. Names no text.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RowsError {
    #[error("action_items is not a list")]
    NotList,
    #[error("action_items row {row} is malformed")]
    BadRow { row: usize },
    #[error("action_items mixes rows with and without id")]
    MixedIds,
    #[error("action_items ids repeat")]
    DuplicateId,
}

/// Normalizes a task for the duplicate check: trim, collapse whitespace runs into one space,
/// ASCII lowercase. Nothing else changes, so `예산 안 올리기` and `예산안 올리기` stay different.
pub fn normalize_task(task: &str) -> String {
    task.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

/// Reads the rows of a note's `action_items` value.
///
/// A missing or `null` value is an empty list. Rows with no `id` get ids 1..n in list order.
/// Rows must either all have an `id` or all lack one. Ids must be unique. A row with no `source`
/// has an empty list. A row with no `removed` (or `null`) is active.
pub fn rows_from_yaml(value: Option<&Value>) -> Result<Vec<ActionItem>, RowsError> {
    let seq = match value {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Sequence(seq)) => seq,
        Some(_) => return Err(RowsError::NotList),
    };
    let mut parsed = Vec::with_capacity(seq.len());
    for (i, item) in seq.iter().enumerate() {
        parsed.push(row_from_yaml(item, i + 1)?);
    }
    let with_id = parsed.iter().filter(|(id, _)| id.is_some()).count();
    if with_id == 0 {
        return Ok(parsed
            .into_iter()
            .enumerate()
            .map(|(i, (_, mut row))| {
                row.id = u32::try_from(i + 1).unwrap_or(u32::MAX);
                row
            })
            .collect());
    }
    if with_id != parsed.len() {
        return Err(RowsError::MixedIds);
    }
    let mut seen = BTreeSet::new();
    let mut rows = Vec::with_capacity(parsed.len());
    for (_, row) in parsed {
        if !seen.insert(row.id) {
            return Err(RowsError::DuplicateId);
        }
        rows.push(row);
    }
    Ok(rows)
}

/// Reads one row. Returns the id as written (if any) and the row.
fn row_from_yaml(value: &Value, row: usize) -> Result<(Option<u32>, ActionItem), RowsError> {
    let bad = RowsError::BadRow { row };
    let map: &Mapping = value.as_mapping().ok_or(bad.clone())?;
    let id = match map.get("id") {
        None => None,
        Some(v) => Some(
            v.as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .filter(|n| *n >= 1)
                .ok_or(bad.clone())?,
        ),
    };
    let task = map
        .get("task")
        .and_then(Value::as_str)
        .ok_or(bad.clone())?
        .to_owned();
    let mentioned = map
        .get("mentioned")
        .and_then(Value::as_str)
        .ok_or(bad.clone())?
        .to_owned();
    let source = match map.get("source") {
        None => Vec::new(),
        Some(v) => string_list(v).ok_or(bad.clone())?,
    };
    let removed = match map.get("removed") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_str()
                .and_then(RemoveReason::parse)
                .ok_or(bad.clone())?,
        ),
    };
    let row = ActionItem {
        id: id.unwrap_or(0),
        task,
        mentioned,
        source,
        removed,
    };
    Ok((id, row))
}

fn string_list(value: &Value) -> Option<Vec<String>> {
    value
        .as_sequence()?
        .iter()
        .map(|v| v.as_str().map(str::to_owned))
        .collect()
}

/// Applies `cmds` to `existing` in order. Returns the new list, or every command error found.
///
/// Rules: new ids are `1 + max id` of the list, removed rows included, and never reused. An
/// `add` (or `replaced_by`) whose normalized task equals an existing row or an earlier new row is
/// dropped and counted, not refused. Other problems are errors.
pub fn apply(existing: &[ActionItem], cmds: &[Command]) -> Result<Applied, Vec<CmdError>> {
    if cmds.len() > MAX_COMMANDS {
        return Err(vec![CmdError {
            command: None,
            kind: CmdErrorKind::TooManyCommands,
        }]);
    }
    let mut items = existing.to_vec();
    let mut seen: BTreeSet<String> = existing
        .iter()
        .map(|row| normalize_task(&row.task))
        .collect();
    let mut next_id = existing
        .iter()
        .map(|row| row.id)
        .max()
        .map_or(Some(1), |max| max.checked_add(1));
    let mut out = Applied::default();
    let mut errors = Vec::new();

    for (i, cmd) in cmds.iter().enumerate() {
        let at = Some(i + 1);
        match cmd {
            Command::Add(row) => {
                if let Some(kind) = check_new_row(row) {
                    errors.push(CmdError { command: at, kind });
                } else if !seen.insert(normalize_task(&row.task)) {
                    out.dropped_duplicates += 1;
                } else {
                    match allocate_id(&mut next_id) {
                        Some(id) => {
                            items.push(new_item(id, row));
                            out.added.push(id);
                        }
                        None => errors.push(CmdError {
                            command: at,
                            kind: CmdErrorKind::IdOverflow,
                        }),
                    }
                }
            }
            Command::Update {
                id,
                mentioned,
                source,
            } => {
                let row = match items.iter_mut().find(|row| row.id == *id) {
                    None => {
                        errors.push(CmdError {
                            command: at,
                            kind: CmdErrorKind::UnknownId,
                        });
                        continue;
                    }
                    Some(row) if row.removed.is_some() => {
                        errors.push(CmdError {
                            command: at,
                            kind: CmdErrorKind::AlreadyRemoved,
                        });
                        continue;
                    }
                    Some(row) => row,
                };
                if has_bad_text(mentioned) {
                    errors.push(CmdError {
                        command: at,
                        kind: CmdErrorKind::BadText,
                    });
                    continue;
                }
                if source.is_empty() {
                    errors.push(CmdError {
                        command: at,
                        kind: CmdErrorKind::EmptySource,
                    });
                    continue;
                }
                row.mentioned = mentioned.clone();
                append_sources(&mut row.source, source);
                out.updated.push(*id);
            }
            Command::Remove {
                id,
                reason,
                replaced_by,
            } => {
                let row = match items.iter_mut().find(|row| row.id == *id) {
                    None => {
                        errors.push(CmdError {
                            command: at,
                            kind: CmdErrorKind::UnknownId,
                        });
                        continue;
                    }
                    Some(row) if row.removed.is_some() => {
                        errors.push(CmdError {
                            command: at,
                            kind: CmdErrorKind::AlreadyRemoved,
                        });
                        continue;
                    }
                    Some(row) => row,
                };
                if let Some(new) = replaced_by
                    && normalize_task(&new.task) == normalize_task(&row.task)
                {
                    errors.push(CmdError {
                        command: at,
                        kind: CmdErrorKind::SelfReplacement,
                    });
                    continue;
                }
                row.removed = Some(*reason);
                out.removed.push(*id);
                if let Some(new) = replaced_by {
                    if let Some(kind) = check_new_row(new) {
                        errors.push(CmdError { command: at, kind });
                    } else if !seen.insert(normalize_task(&new.task)) {
                        out.dropped_duplicates += 1;
                    } else {
                        match allocate_id(&mut next_id) {
                            Some(id) => {
                                items.push(new_item(id, new));
                                out.added.push(id);
                            }
                            None => errors.push(CmdError {
                                command: at,
                                kind: CmdErrorKind::IdOverflow,
                            }),
                        }
                    }
                }
            }
        }
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    out.items = items;
    Ok(out)
}

/// Takes the next id and advances the counter. `None` when no id is left.
fn allocate_id(next: &mut Option<u32>) -> Option<u32> {
    let id = (*next)?;
    *next = id.checked_add(1);
    Some(id)
}

/// The first problem with a new row, or `None`.
fn check_new_row(row: &NewRow) -> Option<CmdErrorKind> {
    if normalize_task(&row.task).is_empty() {
        return Some(CmdErrorKind::EmptyTask);
    }
    if row.source.is_empty() {
        return Some(CmdErrorKind::EmptySource);
    }
    if has_bad_text(&row.task) || has_bad_text(&row.mentioned) {
        return Some(CmdErrorKind::BadText);
    }
    None
}

fn has_bad_text(text: &str) -> bool {
    text.contains(['|', '\n', '\r'])
}

fn new_item(id: u32, row: &NewRow) -> ActionItem {
    let mut source = Vec::new();
    append_sources(&mut source, &row.source);
    ActionItem {
        id,
        task: row.task.clone(),
        mentioned: row.mentioned.clone(),
        source,
        removed: None,
    }
}

/// Appends each id that is not already in `target`. Keeps the order of `extra`.
fn append_sources(target: &mut Vec<String>, extra: &[String]) {
    for id in extra {
        if !target.contains(id) {
            target.push(id.clone());
        }
    }
}

/// The frontmatter value of `action_items`: every row, removed rows included.
///
/// Keys per row: `id, task, owner, due, mentioned, source, removed`. `owner` and `due` are always
/// `null`.
pub fn render_frontmatter(items: &[ActionItem]) -> Value {
    Value::Sequence(items.iter().map(row_value).collect())
}

fn row_value(row: &ActionItem) -> Value {
    let mut map = Mapping::new();
    map.insert(Value::from("id"), Value::from(u64::from(row.id)));
    map.insert(Value::from("task"), Value::from(row.task.as_str()));
    map.insert(Value::from("owner"), Value::Null);
    map.insert(Value::from("due"), Value::Null);
    map.insert(
        Value::from("mentioned"),
        Value::from(row.mentioned.as_str()),
    );
    map.insert(
        Value::from("source"),
        Value::Sequence(row.source.iter().map(|s| Value::from(s.as_str())).collect()),
    );
    map.insert(
        Value::from("removed"),
        match row.removed {
            None => Value::Null,
            Some(reason) => Value::from(reason.as_str()),
        },
    );
    Value::Mapping(map)
}

/// The body table of the active rows, without a trailing newline. Removed rows are not shown.
/// Returns `없음` when no row is active.
pub fn render_table(items: &[ActionItem]) -> String {
    let active: Vec<&ActionItem> = items.iter().filter(|row| row.removed.is_none()).collect();
    if active.is_empty() {
        return NO_ACTIVE_ROWS.to_owned();
    }
    let mut lines = vec![TABLE_HEADER.to_owned(), TABLE_SEPARATOR.to_owned()];
    for row in active {
        let sources: Vec<String> = row.source.iter().map(|s| format!("`{s}`")).collect();
        lines.push(format!(
            "| {} | {} | null | null | {} | {} |",
            row.id,
            collapse_spaces(&row.task),
            collapse_spaces(&row.mentioned),
            sources.join(", "),
        ));
    }
    lines.join("\n")
}

/// The whole body text of the action item section: the active table (or `없음`), then, when some
/// row was removed, a code-owned list of the removed rows. The list keeps every removed row's source
/// ids cited in the body, so check 5 holds without the model's help (decision 16.25).
pub fn render_body(items: &[ActionItem]) -> String {
    let table = render_table(items);
    let removed: Vec<String> = items
        .iter()
        .filter_map(|row| row.removed.map(|reason| removed_line(row, reason)))
        .collect();
    if removed.is_empty() {
        return table;
    }
    format!("{table}\n\n{REMOVED_HEADING}\n{}", removed.join("\n"))
}

/// One line of the removed list: `- <완료|취소|대체> <ID>: <task> (`<source>`, ...)`.
fn removed_line(row: &ActionItem, reason: RemoveReason) -> String {
    let label = match reason {
        RemoveReason::Done => "완료",
        RemoveReason::Cancelled => "취소",
        RemoveReason::Replaced => "대체",
    };
    let sources: Vec<String> = row.source.iter().map(|s| format!("`{s}`")).collect();
    let cited = if sources.is_empty() {
        String::new()
    } else {
        format!(" ({})", sources.join(", "))
    };
    format!(
        "- {label} {}: {}{cited}",
        row.id,
        collapse_spaces(&row.task)
    )
}

fn collapse_spaces(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Writes `items` into a note: the frontmatter `action_items` and the body of `## 액션 아이템`.
/// Whatever the note held there before is replaced.
///
/// Returns `None` when the note has no frontmatter, or when the result does not hold exactly the
/// rendered rows. A note with no `## 액션 아이템` heading keeps its body, so the body check reports
/// it. The heading search skips code fences.
pub fn rewrite_note(content: &str, items: &[ActionItem]) -> Option<String> {
    let text = content.replace("\r\n", "\n");
    let mut lines: Vec<String> = text.split_inclusive('\n').map(str::to_owned).collect();
    let close = closing_index(&lines)?;

    let mut block = Mapping::new();
    block.insert(Value::from("action_items"), render_frontmatter(items));
    let yaml = serde_yaml_ng::to_string(&Value::Mapping(block)).ok()?;
    let block_lines: Vec<String> = yaml.lines().map(str::to_owned).collect();
    let close = set_top_block(&mut lines, close, "action_items", &block_lines, "\n");

    let fenced = fence_flags(&lines);
    let mut table_written = false;
    if let Some(heading) =
        (close + 1..lines.len()).find(|&i| !fenced[i] && lines[i].trim_end() == TABLE_SECTION)
    {
        let end = (heading + 1..lines.len())
            .find(|&i| !fenced[i] && lines[i].starts_with("## "))
            .unwrap_or(lines.len());
        let mut body = vec!["\n".to_owned()];
        body.extend(render_body(items).lines().map(|line| format!("{line}\n")));
        body.push("\n".to_owned());
        lines.splice(heading + 1..end, body);
        table_written = true;
    }

    let written = lines.concat();
    // Defense in depth: the note must hold exactly the rows of `items`, so no model row survives.
    let parsed = parse_note(&written).ok()?;
    if parsed.frontmatter.get("action_items") != Some(&render_frontmatter(items)) {
        return None;
    }
    if table_written && !written.contains(&render_body(items)) {
        return None;
    }
    Some(written)
}

/// For each line, `true` when it is inside a code fence or is a fence line.
fn fence_flags(lines: &[String]) -> Vec<bool> {
    let mut fence = false;
    lines
        .iter()
        .map(|line| {
            if line.trim_start().starts_with("```") {
                fence = !fence;
                return true;
            }
            fence
        })
        .collect()
}

#[cfg(test)]
mod rewrite_tests {
    use super::*;
    use crate::note::parse_note;

    const NOTE: &str = "---\ntitle: t\ntype: meeting\nvisibility: team\naction_items:\n  - task: 옛 할 일\n    owner: null\n    due: null\n    mentioned: 없음\nabsent: []\n---\n# t\n\n## 액션 아이템\n\n| 할 일 | 담당자 |\n|---|---|\n| 옛 | null |\n\n## 관련 노트\n- x\n";

    fn item(id: u32, task: &str) -> ActionItem {
        ActionItem {
            id,
            task: task.to_owned(),
            mentioned: "없음".to_owned(),
            source: vec!["notion:p1".to_owned()],
            removed: None,
        }
    }

    #[test]
    fn rewrite_replaces_block_and_table_and_keeps_other_lines() {
        let out = rewrite_note(NOTE, &[item(1, "새 할 일")]).expect("has frontmatter");
        assert!(
            out.contains("visibility: team\naction_items:\n- id: 1\n"),
            "{out}"
        );
        assert!(out.contains("\nabsent: []\n---\n# t\n"), "{out}");
        assert!(!out.contains("옛 할 일"));
        assert!(out.contains("## 액션 아이템\n\n| ID | 할 일 |"), "{out}");
        assert!(out.contains(
            "| 1 | 새 할 일 | null | null | 없음 | `notion:p1` |\n\n## 관련 노트\n- x\n"
        ));
        let parsed = parse_note(&out).expect("still parses");
        assert_eq!(
            parsed.frontmatter["action_items"][0]["id"].as_u64(),
            Some(1)
        );
    }

    #[test]
    fn empty_rows_write_an_empty_list_and_none() {
        let out = rewrite_note(NOTE, &[]).expect("has frontmatter");
        assert!(out.contains("action_items: []\n"), "{out}");
        assert!(
            out.contains("| 없음 |") || out.contains("\n없음\n"),
            "{out}"
        );
    }

    #[test]
    fn missing_key_is_added_before_the_closing_line() {
        let note = "---\ntitle: t\ntype: meeting\n---\n# t\n";
        let out = rewrite_note(note, &[item(1, "a")]).expect("has frontmatter");
        assert!(
            out.starts_with("---\ntitle: t\ntype: meeting\naction_items:\n- id: 1\n"),
            "{out}"
        );
        assert!(out.ends_with("---\n# t\n"));
    }

    #[test]
    fn note_without_heading_keeps_its_body() {
        let note = "---\ntitle: t\n---\n# t\n본문\n";
        let out = rewrite_note(note, &[]).expect("has frontmatter");
        assert!(out.ends_with("---\n# t\n본문\n"), "{out}");
    }

    fn model_rows_note() -> String {
        "---\ntitle: t\ntype: meeting\nvisibility: team\naction_items: # 코드가 쓴다. 모델은 쓰지 않는다\n  - id: 1\n    task: 모델이 쓴 옛 행\n    owner: null\n    due: null\n    mentioned: 없음\n    source: [notion:p1]\n    removed: done\n\n  # 모델 주석\n  - id: 1\n    task: 다른 행\n    owner: null\n    due: null\n    mentioned: 없음\n    source: [notion:p1]\n    removed: null\nabsent: []\n---\n# t\n\n## 액션 아이템\n\n| 할 일 |\n|---|\n| 모델 표 |\n\n## 관련 노트\n- x\n".to_owned()
    }

    #[test]
    fn comment_after_key_does_not_keep_model_rows() {
        let out = rewrite_note(&model_rows_note(), &[item(2, "새 일")]).expect("rewritten");
        assert!(!out.contains("모델이 쓴 옛 행"), "{out}");
        assert!(!out.contains("다른 행"), "{out}");
        assert!(out.contains("- id: 2\n"), "{out}");
    }

    #[test]
    fn model_rows_with_reused_removed_id_are_gone() {
        let out = rewrite_note(&model_rows_note(), &[item(2, "새 일")]).expect("rewritten");
        let parsed = parse_note(&out).expect("parses");
        let rows = parsed.frontmatter["action_items"]
            .as_sequence()
            .expect("list");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["id"].as_u64(), Some(2));
        assert_eq!(out.matches("id: 1").count(), 0, "{out}");
    }

    #[test]
    fn blank_and_comment_lines_inside_model_block_are_replaced_too() {
        let note = "---\naction_items:\n  - task: a\n\n  # 주석\n  - task: b\nvisibility: team\n---\n# t\n";
        let out = rewrite_note(note, &[]).expect("rewritten");
        assert!(
            !out.contains("task: a") && !out.contains("task: b"),
            "{out}"
        );
        assert!(out.contains("visibility: team\n---\n# t\n"), "{out}");
    }

    #[test]
    fn duplicate_action_items_key_is_refused() {
        let note = "---\naction_items: []\naction_items:\n  - task: x\n---\n# t\n";
        assert_eq!(rewrite_note(note, &[]), None);
    }

    #[test]
    fn heading_inside_a_code_fence_is_not_the_table() {
        let note = "---\naction_items: []\n---\n# t\n\n```\n## 액션 아이템\n| 옛 |\n```\n\n## 액션 아이템\n\n| 옛 표 |\n\n## 관련 노트\n- x\n";
        let out = rewrite_note(note, &[item(1, "새 일")]).expect("rewritten");
        assert!(out.contains("```\n## 액션 아이템\n| 옛 |\n```\n"), "{out}");
        assert!(!out.contains("옛 표"), "{out}");
        assert!(out.contains("| 1 | 새 일 |"), "{out}");
    }

    #[test]
    fn section_end_inside_a_fence_does_not_cut_the_table() {
        let note = "---\naction_items: []\n---\n# t\n\n## 액션 아이템\n\n```\n## 예시\n```\n\n| 옛 표 |\n\n## 관련 노트\n- x\n";
        let out = rewrite_note(note, &[item(1, "새 일")]).expect("rewritten");
        // The whole section body is replaced, fenced example included. The fence does not end
        // the section early, so the old table after it is gone too.
        assert!(!out.contains("옛 표"), "{out}");
        assert!(!out.contains("## 예시"), "{out}");
        assert!(out.contains("| 1 | 새 일 |"), "{out}");
    }

    #[test]
    fn removed_rows_are_listed_after_the_table_with_their_sources() {
        let mut done = item(2, "배포 준비");
        done.removed = Some(RemoveReason::Done);
        done.source = vec!["discord:910000000000000004".to_owned()];
        let mut cancelled = item(3, "  로그  정리 ");
        cancelled.removed = Some(RemoveReason::Cancelled);
        cancelled.source = vec!["notion:a".to_owned(), "notion:b".to_owned()];
        let mut replaced = item(4, "옛 일");
        replaced.removed = Some(RemoveReason::Replaced);
        replaced.source = Vec::new();
        let body = render_body(&[item(1, "활성"), done, cancelled, replaced]);
        let lines: Vec<&str> = body.lines().collect();
        assert_eq!(
            lines[lines.len() - 4..],
            [
                "제거된 항목:",
                "- 완료 2: 배포 준비 (`discord:910000000000000004`)",
                "- 취소 3: 로그 정리 (`notion:a`, `notion:b`)",
                "- 대체 4: 옛 일",
            ]
        );
        assert!(!body.contains("##"));
    }

    #[test]
    fn body_without_removed_rows_is_the_table_only() {
        assert_eq!(render_body(&[item(1, "a")]), render_table(&[item(1, "a")]));
        assert_eq!(render_body(&[]), "없음");
    }

    #[test]
    fn no_frontmatter_is_none() {
        assert_eq!(rewrite_note("# t\n", &[]), None);
    }

    #[test]
    fn crlf_input_is_written_with_lf() {
        let out = rewrite_note(&NOTE.replace('\n', "\r\n"), &[]).expect("has frontmatter");
        assert!(!out.contains('\r'));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn src(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|s| (*s).to_owned()).collect()
    }

    fn new_row(task: &str, source: &[&str]) -> NewRow {
        NewRow {
            task: task.to_owned(),
            mentioned: "없음".to_owned(),
            source: src(source),
        }
    }

    fn add(task: &str) -> Command {
        Command::Add(new_row(task, &["notion:p1"]))
    }

    fn row(id: u32, task: &str) -> ActionItem {
        ActionItem {
            id,
            task: task.to_owned(),
            mentioned: "없음".to_owned(),
            source: src(&["notion:p1"]),
            removed: None,
        }
    }

    fn kinds(err: &[CmdError]) -> Vec<CmdErrorKind> {
        err.iter().map(|e| e.kind).collect()
    }

    // --- normalization -------------------------------------------------------

    #[test]
    fn normalize_trims_collapses_and_lowercases_ascii() {
        assert_eq!(normalize_task("  Fix  Login "), "fix login");
        assert_eq!(normalize_task("Fix\tLogin\n"), "fix login");
    }

    #[test]
    fn normalize_keeps_spacing_inside_korean_words() {
        assert_ne!(
            normalize_task("예산 안 올리기"),
            normalize_task("예산안 올리기")
        );
    }

    #[test]
    fn normalize_keeps_signs_digits_and_underscores() {
        assert_ne!(normalize_task("-5%"), normalize_task("5%"));
        assert_ne!(normalize_task("2¹⁰"), normalize_task("210"));
        assert_ne!(normalize_task("__init__"), normalize_task("init"));
    }

    #[test]
    fn normalize_is_ascii_only() {
        assert_eq!(normalize_task("ÉCOLE"), "École");
        assert_ne!(normalize_task("École"), normalize_task("école"));
    }

    #[test]
    fn near_duplicate_pairs_are_not_dropped_by_apply() {
        let pairs = [
            ("예산 안 올리기", "예산안 올리기"),
            ("-5%", "5%"),
            ("2¹⁰", "210"),
            ("__init__", "init"),
        ];
        for (a, b) in pairs {
            let out = apply(&[row(1, a)], &[add(b)]).expect("valid add");
            assert_eq!(out.dropped_duplicates, 0, "{a} / {b}");
            assert_eq!(out.items.len(), 2, "{a} / {b}");
        }
    }

    #[test]
    fn same_task_after_normalization_is_dropped_and_counted() {
        let out = apply(&[row(1, "Fix Login")], &[add("  fix  login ")]).expect("valid add");
        assert_eq!(out.dropped_duplicates, 1);
        assert_eq!(out.items.len(), 1);
        assert!(out.added.is_empty());
    }

    // --- ids -----------------------------------------------------------------

    #[test]
    fn first_add_gets_id_one() {
        let out = apply(&[], &[add("a")]).expect("valid");
        assert_eq!(out.items[0].id, 1);
        assert_eq!(out.added, [1]);
    }

    #[test]
    fn new_ids_follow_the_largest_existing_id() {
        let out = apply(&[row(1, "a"), row(4, "b")], &[add("c"), add("d")]).expect("valid");
        assert_eq!(out.added, [5, 6]);
    }

    #[test]
    fn removed_rows_count_for_the_next_id() {
        let existing = vec![ActionItem {
            removed: Some(RemoveReason::Done),
            ..row(3, "a")
        }];
        let out = apply(&existing, &[add("b")]).expect("valid");
        assert_eq!(out.added, [4]);
    }

    #[test]
    fn removed_row_stays_in_the_list() {
        let cmd = Command::Remove {
            id: 1,
            reason: RemoveReason::Done,
            replaced_by: None,
        };
        let out = apply(&[row(1, "a")], &[cmd]).expect("valid");
        assert_eq!(out.items.len(), 1);
        assert_eq!(out.items[0].removed, Some(RemoveReason::Done));
        assert_eq!(out.removed, [1]);
    }

    #[test]
    fn id_of_a_removed_row_is_never_reused_in_the_same_batch() {
        let cmds = [
            Command::Remove {
                id: 1,
                reason: RemoveReason::Cancelled,
                replaced_by: None,
            },
            add("b"),
        ];
        let out = apply(&[row(1, "a")], &cmds).expect("valid");
        assert_eq!(out.added, [2]);
    }

    // --- update --------------------------------------------------------------

    #[test]
    fn update_changes_mentioned_and_keeps_task() {
        let cmd = Command::Update {
            id: 1,
            mentioned: "기한 \"11/6\"".to_owned(),
            source: src(&["notion:p2"]),
        };
        let out = apply(&[row(1, "보고서 작성")], &[cmd]).expect("valid");
        assert_eq!(out.items[0].task, "보고서 작성");
        assert_eq!(out.items[0].mentioned, "기한 \"11/6\"");
        assert_eq!(out.updated, [1]);
    }

    #[test]
    fn update_appends_new_sources_without_duplicates() {
        let cmd = Command::Update {
            id: 1,
            mentioned: "없음".to_owned(),
            source: src(&["notion:p1", "notion:p2", "notion:p2"]),
        };
        let out = apply(&[row(1, "a")], &[cmd]).expect("valid");
        assert_eq!(out.items[0].source, ["notion:p1", "notion:p2"]);
    }

    #[test]
    fn update_of_unknown_id_is_an_error() {
        let cmd = Command::Update {
            id: 9,
            mentioned: "없음".to_owned(),
            source: src(&["notion:p1"]),
        };
        let err = apply(&[row(1, "a")], &[cmd]).expect_err("unknown id");
        assert_eq!(kinds(&err), [CmdErrorKind::UnknownId]);
    }

    #[test]
    fn update_of_removed_row_is_an_error() {
        let existing = vec![ActionItem {
            removed: Some(RemoveReason::Done),
            ..row(1, "a")
        }];
        let cmd = Command::Update {
            id: 1,
            mentioned: "없음".to_owned(),
            source: src(&["notion:p1"]),
        };
        let err = apply(&existing, &[cmd]).expect_err("removed row");
        assert_eq!(kinds(&err), [CmdErrorKind::AlreadyRemoved]);
    }

    #[test]
    fn update_with_empty_source_is_an_error() {
        let cmd = Command::Update {
            id: 1,
            mentioned: "없음".to_owned(),
            source: Vec::new(),
        };
        let err = apply(&[row(1, "a")], &[cmd]).expect_err("empty source");
        assert_eq!(kinds(&err), [CmdErrorKind::EmptySource]);
    }

    // --- remove --------------------------------------------------------------

    #[test]
    fn remove_of_unknown_id_is_an_error() {
        let cmd = Command::Remove {
            id: 2,
            reason: RemoveReason::Done,
            replaced_by: None,
        };
        let err = apply(&[row(1, "a")], &[cmd]).expect_err("unknown id");
        assert_eq!(kinds(&err), [CmdErrorKind::UnknownId]);
    }

    #[test]
    fn remove_twice_in_one_batch_is_an_error() {
        let remove = Command::Remove {
            id: 1,
            reason: RemoveReason::Done,
            replaced_by: None,
        };
        let err = apply(&[row(1, "a")], &[remove.clone(), remove]).expect_err("twice");
        assert_eq!(kinds(&err), [CmdErrorKind::AlreadyRemoved]);
    }

    #[test]
    fn replaced_by_adds_a_new_row() {
        let cmd = Command::Remove {
            id: 1,
            reason: RemoveReason::Replaced,
            replaced_by: Some(new_row("배포 목요일로 변경", &["notion:p1"])),
        };
        let out = apply(&[row(1, "배포 금요일")], &[cmd]).expect("valid");
        assert_eq!(out.items.len(), 2);
        assert_eq!(out.items[1].id, 2);
        assert_eq!(out.items[1].task, "배포 목요일로 변경");
        assert_eq!(out.added, [2]);
        assert_eq!(out.removed, [1]);
    }

    #[test]
    fn replaced_by_equal_to_an_existing_task_is_dropped() {
        let cmd = Command::Remove {
            id: 1,
            reason: RemoveReason::Replaced,
            replaced_by: Some(new_row("  배포 Day ", &["notion:p1"])),
        };
        let existing = vec![row(1, "배포 금요일"), row(2, "배포 day")];
        let out = apply(&existing, &[cmd]).expect("valid");
        assert_eq!(out.dropped_duplicates, 1);
        assert_eq!(out.items.len(), 2);
        assert_eq!(out.removed, [1]);
    }

    #[test]
    fn replaced_by_equal_to_a_removed_row_is_dropped() {
        let existing = vec![
            ActionItem {
                removed: Some(RemoveReason::Done),
                ..row(1, "배포 준비")
            },
            row(2, "다른 일"),
        ];
        let cmd = Command::Remove {
            id: 2,
            reason: RemoveReason::Replaced,
            replaced_by: Some(new_row("배포 준비", &["notion:p1"])),
        };
        let out = apply(&existing, &[cmd]).expect("valid");
        assert_eq!(out.dropped_duplicates, 1);
        assert_eq!(out.items.len(), 2);
    }

    #[test]
    fn replaced_by_null_only_removes() {
        let cmd = Command::Remove {
            id: 1,
            reason: RemoveReason::Replaced,
            replaced_by: None,
        };
        let out = apply(&[row(1, "a")], &[cmd]).expect("valid");
        assert_eq!(out.items.len(), 1);
        assert!(out.added.is_empty());
    }

    // --- add ----------------------------------------------------------------

    #[test]
    fn add_twice_with_the_same_task_in_one_batch_drops_the_second() {
        let out = apply(&[], &[add("결정 공유"), add(" 결정   공유 ")]).expect("valid");
        assert_eq!(out.items.len(), 1);
        assert_eq!(out.dropped_duplicates, 1);
    }

    #[test]
    fn add_with_empty_task_is_an_error() {
        let err = apply(&[], &[add("   ")]).expect_err("empty task");
        assert_eq!(kinds(&err), [CmdErrorKind::EmptyTask]);
    }

    #[test]
    fn add_with_empty_source_is_an_error() {
        let cmd = Command::Add(new_row("a", &[]));
        let err = apply(&[], &[cmd]).expect_err("empty source");
        assert_eq!(kinds(&err), [CmdErrorKind::EmptySource]);
    }

    #[test]
    fn replaced_by_with_empty_task_is_an_error() {
        let cmd = Command::Remove {
            id: 1,
            reason: RemoveReason::Replaced,
            replaced_by: Some(new_row("", &["notion:p1"])),
        };
        let err = apply(&[row(1, "a")], &[cmd]).expect_err("empty task");
        assert_eq!(kinds(&err), [CmdErrorKind::EmptyTask]);
    }

    #[test]
    fn task_with_pipe_or_line_break_is_an_error() {
        let err = apply(&[], &[add("a | b"), add("c\nd")]).expect_err("bad text");
        assert_eq!(kinds(&err), [CmdErrorKind::BadText, CmdErrorKind::BadText]);
    }

    #[test]
    fn more_than_thirty_commands_is_an_error() {
        let cmds: Vec<Command> = (0..31).map(|i| add(&format!("일 {i}"))).collect();
        let err = apply(&[], &cmds).expect_err("too many");
        assert_eq!(
            err,
            [CmdError {
                command: None,
                kind: CmdErrorKind::TooManyCommands
            }]
        );
    }

    #[test]
    fn exactly_thirty_commands_is_allowed() {
        let cmds: Vec<Command> = (0..30).map(|i| add(&format!("일 {i}"))).collect();
        let out = apply(&[], &cmds).expect("30 is allowed");
        assert_eq!(out.items.len(), 30);
    }

    #[test]
    fn every_error_in_a_batch_is_reported_with_its_position() {
        let cmds = [
            add("ok"),
            Command::Update {
                id: 7,
                mentioned: "없음".to_owned(),
                source: src(&["notion:p1"]),
            },
            add("   "),
        ];
        let err = apply(&[], &cmds).expect_err("two errors");
        assert_eq!(
            err,
            [
                CmdError {
                    command: Some(2),
                    kind: CmdErrorKind::UnknownId
                },
                CmdError {
                    command: Some(3),
                    kind: CmdErrorKind::EmptyTask
                },
            ]
        );
    }

    #[test]
    fn no_commands_keeps_the_list() {
        let existing = vec![row(1, "a"), row(2, "b")];
        let out = apply(&existing, &[]).expect("no-op");
        assert_eq!(out.items, existing);
        assert_eq!(out.dropped_duplicates, 0);
    }

    #[test]
    fn replacement_with_the_removed_rows_own_task_is_an_error() {
        let cmd = Command::Remove {
            id: 1,
            reason: RemoveReason::Cancelled,
            replaced_by: Some(new_row("  배포   금요일 ", &["notion:p1"])),
        };
        let err = apply(&[row(1, "배포 금요일")], &[cmd]).expect_err("self replacement");
        assert_eq!(kinds(&err), [CmdErrorKind::SelfReplacement]);
    }

    #[test]
    fn replacement_matching_another_row_is_still_dropped_not_refused() {
        let cmd = Command::Remove {
            id: 1,
            reason: RemoveReason::Replaced,
            replaced_by: Some(new_row("다른 일", &["notion:p1"])),
        };
        let out = apply(&[row(1, "배포"), row(2, "다른 일")], &[cmd]).expect("valid");
        assert_eq!(out.dropped_duplicates, 1);
        assert_eq!(out.removed, [1]);
    }

    #[test]
    fn add_after_the_largest_id_is_an_overflow_error() {
        let err = apply(&[row(u32::MAX, "a")], &[add("b")]).expect_err("no id left");
        assert_eq!(kinds(&err), [CmdErrorKind::IdOverflow]);
    }

    #[test]
    fn replacement_after_the_largest_id_is_an_overflow_error() {
        let cmd = Command::Remove {
            id: 1,
            reason: RemoveReason::Replaced,
            replaced_by: Some(new_row("새 일", &["notion:p1"])),
        };
        let err = apply(&[row(u32::MAX, "a"), row(1, "b")], &[cmd]).expect_err("no id left");
        assert_eq!(kinds(&err), [CmdErrorKind::IdOverflow]);
    }

    #[test]
    fn last_usable_id_is_given_and_then_overflow() {
        let out = apply(&[row(u32::MAX - 1, "a")], &[add("b")]).expect("one id left");
        assert_eq!(out.added, [u32::MAX]);
        let err = apply(&out.items, &[add("c")]).expect_err("now full");
        assert_eq!(kinds(&err), [CmdErrorKind::IdOverflow]);
    }

    #[test]
    fn stored_id_zero_is_a_bad_row() {
        let value = yaml("- id: 0\n  task: a\n  mentioned: 없음\n");
        assert_eq!(
            rows_from_yaml(Some(&value)),
            Err(RowsError::BadRow { row: 1 })
        );
    }

    // --- reading stored rows --------------------------------------------------

    fn yaml(text: &str) -> Value {
        serde_yaml_ng::from_str(text).expect("test yaml is valid")
    }

    #[test]
    fn rows_without_id_get_ids_in_list_order() {
        let value = yaml(
            "- task: 첫째\n  mentioned: 없음\n  source: [notion:p1]\n- task: 둘째\n  mentioned: 없음\n  source: [notion:p1]\n",
        );
        let rows = rows_from_yaml(Some(&value)).expect("legacy rows");
        assert_eq!(rows.iter().map(|r| r.id).collect::<Vec<_>>(), [1, 2]);
        assert_eq!(rows[0].task, "첫째");
    }

    #[test]
    fn missing_source_is_empty_and_missing_removed_is_active() {
        let value = yaml("- task: a\n  mentioned: 없음\n");
        let rows = rows_from_yaml(Some(&value)).expect("rows");
        assert!(rows[0].source.is_empty());
        assert_eq!(rows[0].removed, None);
    }

    #[test]
    fn null_removed_is_active() {
        let value =
            yaml("- id: 1\n  task: a\n  mentioned: 없음\n  source: [notion:p1]\n  removed: null\n");
        let rows = rows_from_yaml(Some(&value)).expect("rows");
        assert_eq!(rows[0].removed, None);
    }

    #[test]
    fn stored_ids_and_removed_values_are_read() {
        let value = yaml(
            "- id: 3\n  task: a\n  mentioned: 없음\n  source: [notion:p1]\n  removed: done\n- id: 5\n  task: b\n  mentioned: 없음\n  source: [notion:p2]\n",
        );
        let rows = rows_from_yaml(Some(&value)).expect("rows");
        assert_eq!(rows[0].id, 3);
        assert_eq!(rows[0].removed, Some(RemoveReason::Done));
        assert_eq!(rows[1].id, 5);
    }

    #[test]
    fn mixed_ids_are_an_error() {
        let value = yaml("- id: 1\n  task: a\n  mentioned: 없음\n- task: b\n  mentioned: 없음\n");
        assert_eq!(rows_from_yaml(Some(&value)), Err(RowsError::MixedIds));
    }

    #[test]
    fn repeated_ids_are_an_error() {
        let value =
            yaml("- id: 1\n  task: a\n  mentioned: 없음\n- id: 1\n  task: b\n  mentioned: 없음\n");
        assert_eq!(rows_from_yaml(Some(&value)), Err(RowsError::DuplicateId));
    }

    #[test]
    fn unknown_removed_value_is_a_bad_row_without_echo() {
        let value = yaml("- id: 1\n  task: a\n  mentioned: 없음\n  removed: 비밀\n");
        let err = rows_from_yaml(Some(&value)).expect_err("bad removed");
        assert_eq!(err, RowsError::BadRow { row: 1 });
        assert!(!err.to_string().contains("비밀"));
    }

    #[test]
    fn non_list_value_is_an_error() {
        let value = yaml("abc");
        assert_eq!(rows_from_yaml(Some(&value)), Err(RowsError::NotList));
    }

    #[test]
    fn missing_or_null_value_is_no_rows() {
        assert_eq!(rows_from_yaml(None), Ok(Vec::new()));
        assert_eq!(rows_from_yaml(Some(&Value::Null)), Ok(Vec::new()));
    }

    // --- rendering -----------------------------------------------------------

    #[test]
    fn frontmatter_rows_have_the_seven_keys_in_order() {
        let items = vec![ActionItem {
            removed: Some(RemoveReason::Cancelled),
            ..row(2, "취소된 일")
        }];
        let value = render_frontmatter(&items);
        let first = value.as_sequence().expect("seq")[0]
            .as_mapping()
            .expect("mapping");
        let keys: Vec<&str> = first.keys().filter_map(Value::as_str).collect();
        assert_eq!(
            keys,
            [
                "id",
                "task",
                "owner",
                "due",
                "mentioned",
                "source",
                "removed"
            ]
        );
        let back = rows_from_yaml(Some(&render_frontmatter(&items))).expect("round trip");
        assert_eq!(back, items);
    }

    #[test]
    fn frontmatter_owner_and_due_are_null() {
        let value = render_frontmatter(&[row(1, "a")]);
        let first = &value.as_sequence().expect("seq")[0];
        assert!(first["owner"].is_null());
        assert!(first["due"].is_null());
    }

    #[test]
    fn table_has_only_active_rows_and_the_id_column() {
        let items = vec![
            ActionItem {
                removed: Some(RemoveReason::Done),
                ..row(1, "끝난 일")
            },
            ActionItem {
                mentioned: "담당 \"멤버B\", 기한 \"11/6\"".to_owned(),
                source: src(&["notion:p1", "notion:p2"]),
                ..row(2, "남은 일")
            },
        ];
        let table = render_table(&items);
        let lines: Vec<&str> = table.lines().collect();
        assert_eq!(
            lines[0],
            "| ID | 할 일 | 담당자 | 기한 | 원문 언급 | 출처 |"
        );
        assert_eq!(lines[1], "|---|---|---|---|---|---|");
        assert_eq!(lines.len(), 3);
        assert_eq!(
            lines[2],
            "| 2 | 남은 일 | null | null | 담당 \"멤버B\", 기한 \"11/6\" | `notion:p1`, `notion:p2` |"
        );
    }

    #[test]
    fn table_without_active_rows_says_none() {
        let items = vec![ActionItem {
            removed: Some(RemoveReason::Done),
            ..row(1, "a")
        }];
        assert_eq!(render_table(&items), "없음");
        assert_eq!(render_table(&[]), "없음");
    }

    #[test]
    fn removed_reason_strings_round_trip() {
        for reason in RemoveReason::ALL {
            assert_eq!(RemoveReason::parse(reason.as_str()), Some(reason));
        }
        assert_eq!(RemoveReason::parse("Done"), None);
    }
}
