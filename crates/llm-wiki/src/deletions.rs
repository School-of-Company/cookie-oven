//! Removes deleted messages from the `source` list of wiki notes.
//!
//! Only the `source` line (or its list items) and the lines this module must change are edited.
//! The rest of the frontmatter and the body stay as they are. The YAML is not written again.
//!
//! When a note loses its last source, its file is kept. The note becomes `status: draft` and gets
//! one marker line at the end of the body. A `superseded` note keeps its status. It only loses the
//! source ids. Every edit is checked by parsing the new text before anything is written.
//!
//! When a note loses some sources and keeps others, it gets one [`PARTIAL_LINE`] at the end of
//! the body. Its status becomes `draft` only when it was `active`. The other statuses stay.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};

use llm_verify::SourceId;
use serde_yaml_ng::{Mapping, Value};

use crate::frontmatter_edit::{
    append_body_line, carries_line, closing_index, line_ending, set_top_key, strip_eol,
    top_key_index,
};
use crate::index::WikiIndex;
use crate::note::{NoteParseError, parse_note};
use crate::write::Pending;

const KEY_SOURCE: &str = "source";
pub(crate) const KEY_STATUS: &str = "status";
pub(crate) const KEY_UPDATED: &str = "updated";
pub(crate) const STATUS_ACTIVE: &str = "active";
pub(crate) const STATUS_DRAFT: &str = "draft";
const STATUS_SUPERSEDED: &str = "superseded";
/// Marker line added once to the body of a note that has no source left.
pub const ORPHAN_LINE: &str = "> 출처가 삭제되어 근거가 없습니다.";
/// Marker line added once to the body of a note that lost some sources and kept others.
pub const PARTIAL_LINE: &str = "> 출처 일부가 삭제되어 재검토가 필요합니다.";

/// Maps each source id to the notes that cite it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceNotes {
    by_source: HashMap<SourceId, Vec<String>>,
}

impl SourceNotes {
    /// Collects the source ids of every indexed note. Paths are relative to the wiki folder.
    pub fn from_index(index: &WikiIndex) -> Self {
        let mut by_source: HashMap<SourceId, Vec<String>> = HashMap::new();
        for note in &index.notes {
            for id in &note.sources {
                let paths = by_source.entry(id.clone()).or_default();
                if !paths.contains(&note.path) {
                    paths.push(note.path.clone());
                }
            }
        }
        Self { by_source }
    }

    /// Note paths that cite `id`. Empty when no note cites it.
    pub fn paths_for(&self, id: &SourceId) -> &[String] {
        self.by_source.get(id).map_or(&[], Vec::as_slice)
    }
}

/// The files changed by one [`apply_deletions`] call. Paths are relative to the wiki folder.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeletionReport {
    /// Every note file that was rewritten.
    pub edited: Vec<PathBuf>,
    /// The rewritten notes that have no source left. Each one is `draft`, or `superseded`.
    pub orphaned: Vec<PathBuf>,
    /// The rewritten notes that lost some sources and kept others. Each one has [`PARTIAL_LINE`].
    pub partial: Vec<PathBuf>,
}

/// Why deletions could not be applied. No variant carries note text.
#[derive(Debug, thiserror::Error)]
pub enum DeletionError {
    /// `today` is not a `YYYY-MM-DD` date. Nothing was written.
    #[error("date must be YYYY-MM-DD")]
    InvalidDate,
    /// A note file could not be read or written.
    #[error("cannot access {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    /// A note frontmatter could not be split. Nothing was written.
    #[error("cannot split frontmatter of {path}: {reason}")]
    Note {
        path: PathBuf,
        reason: NoteParseError,
    },
    /// The `source` line has a layout this module does not edit. Nothing was written.
    #[error("unsupported source layout in {path}")]
    Layout { path: PathBuf },
    /// The edited text does not have the expected sources. Nothing was written.
    #[error("edited note {path} failed the source check")]
    Verify { path: PathBuf },
}

/// Removes every id in `deleted` from the notes that cite it.
///
/// All notes are read and edited in memory first. Files are written only after every edit passed.
/// A note that loses its last source becomes `draft` with [`ORPHAN_LINE`] in its body, once.
/// Running the same deletions again changes nothing, because the ids are gone from every note.
pub fn apply_deletions(
    wiki_root: &Path,
    index: &WikiIndex,
    deleted: &[SourceId],
    today: &str,
) -> Result<DeletionReport, DeletionError> {
    let mut pending = Pending::default();
    let report = plan_deletions(wiki_root, index, deleted, today, &mut pending)?;
    pending.write_all(wiki_root, |path, source| DeletionError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(report)
}

/// Plans the removal of every id in `deleted`. Writes nothing: the new texts go to `pending`.
///
/// Every note is read (from `pending` when an earlier step planned it) and edited in memory. A
/// failing note returns its error before `pending` changes. The caller writes `pending` later.
pub(crate) fn plan_deletions(
    wiki_root: &Path,
    index: &WikiIndex,
    deleted: &[SourceId],
    today: &str,
    pending: &mut Pending,
) -> Result<DeletionReport, DeletionError> {
    if !is_date(today) {
        return Err(DeletionError::InvalidDate);
    }
    let cited = SourceNotes::from_index(index);
    let mut targets: BTreeMap<String, HashSet<SourceId>> = BTreeMap::new();
    for id in deleted {
        for path in cited.paths_for(id) {
            targets.entry(path.clone()).or_default().insert(id.clone());
        }
    }

    let mut planned = Vec::with_capacity(targets.len());
    for (rel, removed) in &targets {
        let rel = PathBuf::from(rel);
        let text = pending
            .read(wiki_root, &rel)
            .map_err(|source| DeletionError::Io {
                path: rel.clone(),
                source,
            })?;
        let edit = edit_note(&text, removed, today).map_err(|fault| fault.at(&rel))?;
        planned.push((rel, edit));
    }

    let mut report = DeletionReport::default();
    for (rel, edit) in planned {
        if let Some(text) = edit.text {
            pending.insert(rel.clone(), text);
            report.edited.push(rel.clone());
        }
        if edit.orphaned {
            report.orphaned.push(rel.clone());
        }
        if edit.partial {
            report.partial.push(rel);
        }
    }
    Ok(report)
}

/// A planned change to one note. `text` is `None` when the note does not cite any removed id.
struct NoteEdit {
    text: Option<String>,
    orphaned: bool,
    partial: bool,
}

/// Why one note could not be edited. Turned into a [`DeletionError`] with the note path.
pub(crate) enum EditFault {
    Note(NoteParseError),
    Layout,
    Verify,
}

impl EditFault {
    pub(crate) fn at(self, path: &Path) -> DeletionError {
        let path = path.to_path_buf();
        match self {
            Self::Note(reason) => DeletionError::Note { path, reason },
            Self::Layout => DeletionError::Layout { path },
            Self::Verify => DeletionError::Verify { path },
        }
    }
}

/// Builds the new text of one note without the removed ids. Checks the result before returning.
fn edit_note(text: &str, removed: &HashSet<SourceId>, today: &str) -> Result<NoteEdit, EditFault> {
    let parsed = parse_note(text).map_err(EditFault::Note)?;
    let current = source_ids(&parsed.frontmatter);
    let expected: Vec<SourceId> = current
        .iter()
        .filter(|id| !removed.contains(id))
        .cloned()
        .collect();
    if expected.len() == current.len() {
        return Ok(NoteEdit {
            text: None,
            orphaned: false,
            partial: false,
        });
    }
    let orphaned = expected.is_empty();
    let status = status_of(&parsed.frontmatter);
    let mark_draft = orphaned && status != STATUS_SUPERSEDED;
    let set_draft = !orphaned && status == STATUS_ACTIVE;

    let (bom, rest) = match text.strip_prefix('\u{feff}') {
        Some(rest) => ("\u{feff}", rest),
        None => ("", text),
    };
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut lines: Vec<String> = rest.split_inclusive('\n').map(str::to_owned).collect();
    let mut close = closing_index(&lines).ok_or(EditFault::Note(NoteParseError::Unterminated))?;

    let source_at = top_key_index(&lines, close, KEY_SOURCE).ok_or(EditFault::Layout)?;
    rewrite_source(&mut lines, source_at, removed, eol)?;
    close = closing_index(&lines).ok_or(EditFault::Layout)?;

    close = set_top_key(&mut lines, close, KEY_UPDATED, today, eol);
    if orphaned {
        if mark_draft {
            close = set_top_key(&mut lines, close, KEY_STATUS, STATUS_DRAFT, eol);
            append_body_line(&mut lines, close, ORPHAN_LINE, eol);
        }
    } else {
        flag_lines(&mut lines, close, PARTIAL_LINE, set_draft, eol);
    }

    let new_text = format!("{bom}{}", lines.concat());
    let checked = parse_note(&new_text).map_err(|_| EditFault::Verify)?;
    if source_ids(&checked.frontmatter) != expected {
        return Err(EditFault::Verify);
    }
    if (mark_draft || set_draft) && status_of(&checked.frontmatter) != STATUS_DRAFT {
        return Err(EditFault::Verify);
    }
    let marker_ok = if orphaned {
        // A superseded orphan gets no marker.
        !mark_draft || carries_line(&checked.body, ORPHAN_LINE)
    } else {
        carries_line(&checked.body, PARTIAL_LINE)
    };
    if !marker_ok {
        return Err(EditFault::Verify);
    }
    Ok(NoteEdit {
        text: Some(new_text),
        orphaned,
        partial: !orphaned,
    })
}

/// Marks a note that lost or changed some sources. Sets `draft` when `set_draft`, then appends
/// `marker` once to the body. Returns the new closing index and whether a line changed.
pub(crate) fn flag_lines(
    lines: &mut Vec<String>,
    close: usize,
    marker: &str,
    set_draft: bool,
    eol: &str,
) -> (usize, bool) {
    let mut close = close;
    let mut changed = false;
    if set_draft {
        close = set_top_key(lines, close, KEY_STATUS, STATUS_DRAFT, eol);
        changed = true;
    }
    if append_body_line(lines, close, marker, eol) {
        changed = true;
    }
    (close, changed)
}

/// The `status` value, or `""` when missing.
pub(crate) fn status_of(fm: &Mapping) -> &str {
    fm.get(KEY_STATUS).and_then(Value::as_str).unwrap_or("")
}

/// Rewrites the `source` key at `at`. Flow lists keep their brackets. Block items are removed.
/// A block list that becomes empty turns into `source: []`.
fn rewrite_source(
    lines: &mut Vec<String>,
    at: usize,
    removed: &HashSet<SourceId>,
    eol: &str,
) -> Result<(), EditFault> {
    let head = strip_eol(&lines[at]).to_owned();
    let value = head[KEY_SOURCE.len() + 1..].trim();
    if let Some(open) = head.find('[') {
        if !value.ends_with(']') {
            return Err(EditFault::Layout);
        }
        let prefix = &head[..open];
        let inner = &value[1..value.len() - 1];
        let kept: Vec<&str> = inner
            .split(',')
            .map(str::trim)
            .filter(|raw| !raw.is_empty() && !is_removed(raw, removed))
            .collect();
        lines[at] = format!(
            "{prefix}[{}]{}",
            kept.join(", "),
            line_ending(&lines[at], eol)
        );
        return Ok(());
    }
    if !value.is_empty() {
        return Err(EditFault::Layout);
    }
    let mut end = at + 1;
    while end < lines.len() && is_item_line(&lines[end]) {
        end += 1;
    }
    let kept: Vec<String> = lines[at + 1..end]
        .iter()
        .filter(|line| !is_removed(item_value(line), removed))
        .cloned()
        .collect();
    let replacement = if kept.is_empty() {
        vec![format!("{KEY_SOURCE}: []{}", line_ending(&lines[at], eol))]
    } else {
        std::iter::once(lines[at].clone()).chain(kept).collect()
    };
    lines.splice(at..end, replacement);
    Ok(())
}

fn is_item_line(line: &str) -> bool {
    line.starts_with(' ') && line.trim_start().starts_with('-')
}

/// The text of a block list item, without the dash and quotes. Empty for other lines.
fn item_value(line: &str) -> &str {
    let body = line.trim_start().strip_prefix('-').unwrap_or("");
    unquote(body.trim())
}

fn unquote(raw: &str) -> &str {
    let bytes = raw.as_bytes();
    if raw.len() >= 2 && (bytes[0] == b'"' || bytes[0] == b'\'') && bytes[raw.len() - 1] == bytes[0]
    {
        &raw[1..raw.len() - 1]
    } else {
        raw
    }
}

fn is_removed(raw: &str, removed: &HashSet<SourceId>) -> bool {
    SourceId::parse(unquote(raw.trim())).is_some_and(|id| removed.contains(&id))
}

pub(crate) fn source_ids(fm: &Mapping) -> Vec<SourceId> {
    fm.get(KEY_SOURCE)
        .and_then(Value::as_sequence)
        .map(|seq| {
            seq.iter()
                .filter_map(Value::as_str)
                .filter_map(SourceId::parse)
                .collect()
        })
        .unwrap_or_default()
}

/// Checks the shape `YYYY-MM-DD` and simple ranges for month and day.
pub(crate) fn is_date(value: &str) -> bool {
    let b = value.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return false;
    }
    let digits = |range: std::ops::Range<usize>| b[range].iter().all(u8::is_ascii_digit);
    if !(digits(0..4) && digits(5..7) && digits(8..10)) {
        return false;
    }
    let month: u32 = value[5..7].parse().unwrap_or(0);
    let day: u32 = value[8..10].parse().unwrap_or(0);
    (1..=12).contains(&month) && (1..=31).contains(&day)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TODAY: &str = "2026-12-02";
    const PATH: &str = "notes/topic/2026-03-01-a.md";

    fn write(root: &Path, rel: &str, text: &str) {
        let file = root.join(rel);
        std::fs::create_dir_all(file.parent().expect("parent")).expect("mkdir");
        std::fs::write(file, text).expect("write note");
    }

    fn id(raw: &str) -> SourceId {
        SourceId::parse(raw).expect("valid id")
    }

    fn run(
        text: &str,
        deleted: &[&str],
    ) -> (tempfile::TempDir, Result<DeletionReport, DeletionError>) {
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), PATH, text);
        let index = WikiIndex::scan(dir.path()).expect("scan");
        let ids: Vec<SourceId> = deleted.iter().map(|raw| id(raw)).collect();
        let result = apply_deletions(dir.path(), &index, &ids, TODAY);
        (dir, result)
    }

    fn read(dir: &tempfile::TempDir) -> String {
        std::fs::read_to_string(dir.path().join(PATH)).expect("read note")
    }

    const BLOCK: &str = "---\ntitle: a\ntype: topic\nstatus: active\nsource:\n  - discord:1\n  - discord:2\nupdated: 2026-03-01\n---\n# 본문\n";

    #[test]
    fn layout_error_in_one_note_plans_nothing() {
        // Both notes cite discord:1. Note B then gets a flow list with a comment after `]`, which
        // this module does not edit. The plan fails, and note A is not planned into `pending`.
        let dir = tempfile::tempdir().expect("tempdir");
        const PATH_B: &str = "notes/topic/2026-03-02-b.md";
        write(dir.path(), PATH, BLOCK);
        write(dir.path(), PATH_B, BLOCK);
        let index = WikiIndex::scan(dir.path()).expect("scan");
        write(
            dir.path(),
            PATH_B,
            "---\ntitle: b\ntype: topic\nstatus: active\nsource: [discord:1] # 메모\nupdated: 2026-03-01\n---\n# 본문\n",
        );
        let mut pending = Pending::default();
        let err = plan_deletions(dir.path(), &index, &[id("discord:1")], TODAY, &mut pending)
            .unwrap_err();
        assert!(matches!(err, DeletionError::Layout { .. }), "{err:?}");
        assert!(pending.get(Path::new(PATH)).is_none());
        assert_eq!(read(&dir), BLOCK);
    }

    #[test]
    fn block_item_is_removed_and_note_becomes_draft_with_partial_line() {
        let (dir, result) = run(BLOCK, &["discord:1"]);
        let report = result.expect("apply");
        assert_eq!(report.edited, vec![PathBuf::from(PATH)]);
        assert_eq!(report.partial, vec![PathBuf::from(PATH)]);
        assert!(report.orphaned.is_empty());
        assert_eq!(
            read(&dir),
            "---\ntitle: a\ntype: topic\nstatus: draft\nsource:\n  - discord:2\nupdated: 2026-12-02\n---\n# 본문\n\n> 출처 일부가 삭제되어 재검토가 필요합니다.\n"
        );
    }

    #[test]
    fn last_block_item_turns_source_into_empty_list_and_draft() {
        let text = "---\ntitle: a\ntype: topic\nstatus: active\nsource:\n  - discord:1\nupdated: 2026-03-01\n---\n# 본문\n";
        let (dir, result) = run(text, &["discord:1"]);
        let report = result.expect("apply");
        assert_eq!(report.orphaned, vec![PathBuf::from(PATH)]);
        assert_eq!(
            read(&dir),
            "---\ntitle: a\ntype: topic\nstatus: draft\nsource: []\nupdated: 2026-12-02\n---\n# 본문\n\n> 출처가 삭제되어 근거가 없습니다.\n"
        );
    }

    #[test]
    fn flow_list_removes_one_item_keeps_brackets_and_marks_draft() {
        let text = "---\ntitle: a\ntype: topic\nstatus: active\nsource: [discord:1, discord:2]\nupdated: 2026-03-01\n---\n# 본문\n";
        let (dir, result) = run(text, &["discord:1"]);
        let report = result.expect("apply");
        assert!(report.orphaned.is_empty());
        assert_eq!(
            read(&dir),
            "---\ntitle: a\ntype: topic\nstatus: draft\nsource: [discord:2]\nupdated: 2026-12-02\n---\n# 본문\n\n> 출처 일부가 삭제되어 재검토가 필요합니다.\n"
        );
    }

    #[test]
    fn flow_list_last_item_becomes_empty_brackets_and_draft() {
        let text = "---\ntitle: a\ntype: topic\nstatus: active\nsource: [discord:1]\nupdated: 2026-03-01\n---\n# 본문\n";
        let (dir, result) = run(text, &["discord:1"]);
        let report = result.expect("apply");
        assert_eq!(report.orphaned, vec![PathBuf::from(PATH)]);
        assert_eq!(
            read(&dir),
            "---\ntitle: a\ntype: topic\nstatus: draft\nsource: []\nupdated: 2026-12-02\n---\n# 본문\n\n> 출처가 삭제되어 근거가 없습니다.\n"
        );
    }

    #[test]
    fn superseded_note_keeps_status_and_gets_no_marker() {
        let text = "---\ntitle: a\ntype: topic\nstatus: superseded\nsource:\n  - discord:1\nsuperseded_by: \"[[2026-03-09-b]]\"\nupdated: 2026-03-01\n---\n# 본문\n";
        let (dir, result) = run(text, &["discord:1"]);
        let report = result.expect("apply");
        assert_eq!(report.orphaned, vec![PathBuf::from(PATH)]);
        assert_eq!(
            read(&dir),
            "---\ntitle: a\ntype: topic\nstatus: superseded\nsource: []\nsuperseded_by: \"[[2026-03-09-b]]\"\nupdated: 2026-12-02\n---\n# 본문\n"
        );
    }

    #[test]
    fn marker_is_added_once_when_deletions_run_twice() {
        let text = "---\ntitle: a\ntype: topic\nstatus: active\nsource: [discord:1]\nupdated: 2026-03-01\n---\n# 본문\n";
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), PATH, text);

        let index = WikiIndex::scan(dir.path()).expect("scan");
        let first =
            apply_deletions(dir.path(), &index, &[id("discord:1")], TODAY).expect("first apply");
        assert_eq!(first.orphaned, vec![PathBuf::from(PATH)]);
        let after_first = read(&dir);

        let index = WikiIndex::scan(dir.path()).expect("second scan");
        let second =
            apply_deletions(dir.path(), &index, &[id("discord:1")], TODAY).expect("second apply");
        assert!(second.edited.is_empty());
        assert_eq!(read(&dir), after_first);
        assert_eq!(
            read(&dir)
                .matches("> 출처가 삭제되어 근거가 없습니다.")
                .count(),
            1
        );
    }

    #[test]
    fn other_ids_stay_when_one_of_several_is_removed() {
        let text = "---\ntitle: a\ntype: topic\nstatus: active\nsource:\n  - discord:1\n  - kakao:2:1\n  - discord:3\nupdated: 2026-03-01\n---\n# 본문\n";
        let (dir, result) = run(text, &["kakao:2:1"]);
        let report = result.expect("apply");
        assert!(report.orphaned.is_empty());
        assert_eq!(
            read(&dir),
            "---\ntitle: a\ntype: topic\nstatus: draft\nsource:\n  - discord:1\n  - discord:3\nupdated: 2026-12-02\n---\n# 본문\n\n> 출처 일부가 삭제되어 재검토가 필요합니다.\n"
        );
    }

    #[test]
    fn superseded_note_losing_one_source_keeps_status_and_gets_partial_line() {
        let text = "---\ntitle: a\ntype: topic\nstatus: superseded\nsource:\n  - discord:1\n  - discord:2\nsuperseded_by: \"[[2026-03-09-b]]\"\nupdated: 2026-03-01\n---\n# 본문\n";
        let (dir, result) = run(text, &["discord:1"]);
        let report = result.expect("apply");
        assert_eq!(report.partial, vec![PathBuf::from(PATH)]);
        assert_eq!(
            read(&dir),
            "---\ntitle: a\ntype: topic\nstatus: superseded\nsource:\n  - discord:2\nsuperseded_by: \"[[2026-03-09-b]]\"\nupdated: 2026-12-02\n---\n# 본문\n\n> 출처 일부가 삭제되어 재검토가 필요합니다.\n"
        );
    }

    #[test]
    fn draft_note_losing_one_source_stays_draft_and_gets_partial_line() {
        let text = "---\ntitle: a\ntype: topic\nstatus: draft\nsource: [discord:1, discord:2]\nupdated: 2026-03-01\n---\n# 본문\n";
        let (dir, result) = run(text, &["discord:2"]);
        result.expect("apply");
        assert_eq!(
            read(&dir),
            "---\ntitle: a\ntype: topic\nstatus: draft\nsource: [discord:1]\nupdated: 2026-12-02\n---\n# 본문\n\n> 출처 일부가 삭제되어 재검토가 필요합니다.\n"
        );
    }

    #[test]
    fn partial_line_is_added_once_when_deletions_run_twice() {
        let text = "---\ntitle: a\ntype: topic\nstatus: active\nsource: [discord:1, discord:2]\nupdated: 2026-03-01\n---\n# 본문\n";
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), PATH, text);

        let index = WikiIndex::scan(dir.path()).expect("scan");
        apply_deletions(dir.path(), &index, &[id("discord:1")], TODAY).expect("first apply");
        let after_first = read(&dir);

        let index = WikiIndex::scan(dir.path()).expect("second scan");
        let second =
            apply_deletions(dir.path(), &index, &[id("discord:1")], TODAY).expect("second apply");
        assert!(second.edited.is_empty());
        assert!(second.partial.is_empty());
        assert_eq!(read(&dir), after_first);
        assert_eq!(read(&dir).matches(PARTIAL_LINE).count(), 1);
    }

    #[test]
    fn partial_line_already_in_body_is_not_repeated() {
        let text = "---\ntitle: a\ntype: topic\nstatus: draft\nsource: [discord:1, discord:2]\nupdated: 2026-03-01\n---\n# 본문\n\n> 출처 일부가 삭제되어 재검토가 필요합니다.\n";
        let (dir, result) = run(text, &["discord:1"]);
        result.expect("apply");
        assert_eq!(read(&dir).matches(PARTIAL_LINE).count(), 1);
    }

    #[test]
    fn unrelated_yaml_lines_are_byte_identical() {
        let text = "---\n# 주석 줄\ntitle: \"따옴표 제목\"\ntype: topic\ntags:\n  - a\n  - b\nstatus: active\nsource:\n  - discord:1\nsuperseded_by: null\nupdated: 2026-03-01\n---\n# 본문\n\n두 번째 문단\n";
        let (dir, result) = run(text, &["discord:1"]);
        result.expect("apply");
        assert_eq!(
            read(&dir),
            "---\n# 주석 줄\ntitle: \"따옴표 제목\"\ntype: topic\ntags:\n  - a\n  - b\nstatus: draft\nsource: []\nsuperseded_by: null\nupdated: 2026-12-02\n---\n# 본문\n\n두 번째 문단\n\n> 출처가 삭제되어 근거가 없습니다.\n"
        );
    }

    #[test]
    fn invalid_date_is_refused_and_file_is_unchanged() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), PATH, BLOCK);
        let index = WikiIndex::scan(dir.path()).expect("scan");
        let result = apply_deletions(dir.path(), &index, &[id("discord:1")], "2026-13-40");
        assert!(matches!(result, Err(DeletionError::InvalidDate)));
        assert_eq!(read(&dir), BLOCK);
    }

    #[test]
    fn marker_is_not_repeated_when_body_already_has_it() {
        let text = "---\ntitle: a\ntype: topic\nstatus: active\nsource:\n  - discord:1\nupdated: 2026-03-01\n---\n# 본문\n\n> 출처가 삭제되어 근거가 없습니다.\n";
        let (dir, result) = run(text, &["discord:1"]);
        result.expect("apply");
        assert_eq!(read(&dir).matches(ORPHAN_LINE).count(), 1);
    }
    #[test]
    fn deletion_applies_to_text_rewritten_after_the_index_was_read() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), PATH, BLOCK);
        let index = WikiIndex::scan(dir.path()).expect("scan");
        // The model rewrites the same note in the same run, after the index was read.
        write(
            dir.path(),
            PATH,
            "---
title: a
type: topic
status: active
source:
  - discord:1
  - discord:2
updated: 2026-03-01
---
# 본문

다시 쓴 본문
",
        );

        let report = apply_deletions(dir.path(), &index, &[id("discord:1")], TODAY).expect("apply");

        assert_eq!(report.partial, vec![PathBuf::from(PATH)]);
        assert_eq!(
            read(&dir),
            "---
title: a
type: topic
status: draft
source:
  - discord:2
updated: 2026-12-02
---
# 본문

다시 쓴 본문

> 출처 일부가 삭제되어 재검토가 필요합니다.
"
        );
    }
}
