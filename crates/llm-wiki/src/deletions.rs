//! Removes deleted messages from the `source` list of wiki notes.
//!
//! Only the `source` line (or its list items) and the lines this module must change are edited.
//! The rest of the frontmatter and the body stay as they are. The YAML is not written again.
//!
//! When a note loses its last source, its file is kept. The note becomes `status: draft` and gets
//! one marker line at the end of the body. A `superseded` note keeps its status. It only loses the
//! source ids. Every edit is checked by parsing the new text before anything is written.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};

use llm_verify::SourceId;
use serde_yaml_ng::{Mapping, Value};

use crate::index::WikiIndex;
use crate::note::{NoteParseError, parse_note};
use crate::write::write_atomic;

const KEY_SOURCE: &str = "source";
const KEY_STATUS: &str = "status";
const KEY_UPDATED: &str = "updated";
const STATUS_DRAFT: &str = "draft";
const STATUS_SUPERSEDED: &str = "superseded";
/// Marker line added once to the body of a note that has no source left.
pub const ORPHAN_LINE: &str = "> 출처가 삭제되어 근거가 없습니다.";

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
        let text =
            std::fs::read_to_string(wiki_root.join(&rel)).map_err(|source| DeletionError::Io {
                path: rel.clone(),
                source,
            })?;
        let edit = edit_note(&text, removed, today).map_err(|fault| fault.at(&rel))?;
        planned.push((rel, edit));
    }

    let mut report = DeletionReport::default();
    for (rel, edit) in planned {
        if let Some(text) = edit.text {
            write_atomic(&wiki_root.join(&rel), text.as_bytes()).map_err(|source| {
                DeletionError::Io {
                    path: rel.clone(),
                    source,
                }
            })?;
            report.edited.push(rel.clone());
        }
        if edit.orphaned {
            report.orphaned.push(rel);
        }
    }
    Ok(report)
}

/// A planned change to one note. `text` is `None` when the note does not cite any removed id.
struct NoteEdit {
    text: Option<String>,
    orphaned: bool,
}

/// Why one note could not be edited. Turned into a [`DeletionError`] with the note path.
enum EditFault {
    Note(NoteParseError),
    Layout,
    Verify,
}

impl EditFault {
    fn at(self, path: &Path) -> DeletionError {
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
        });
    }
    let orphaned = expected.is_empty();
    let mark_draft = orphaned && status_of(&parsed.frontmatter) != STATUS_SUPERSEDED;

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
    if mark_draft {
        close = set_top_key(&mut lines, close, KEY_STATUS, STATUS_DRAFT, eol);
        append_orphan_line(&mut lines, close, eol);
    }

    let new_text = format!("{bom}{}", lines.concat());
    let checked = parse_note(&new_text).map_err(|_| EditFault::Verify)?;
    if source_ids(&checked.frontmatter) != expected {
        return Err(EditFault::Verify);
    }
    if mark_draft && status_of(&checked.frontmatter) != STATUS_DRAFT {
        return Err(EditFault::Verify);
    }
    Ok(NoteEdit {
        text: Some(new_text),
        orphaned,
    })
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

/// Sets a top-level key to `value`, replacing its line or adding one before the closing line.
/// Returns the new index of the closing line.
fn set_top_key(lines: &mut Vec<String>, close: usize, key: &str, value: &str, eol: &str) -> usize {
    match top_key_index(lines, close, key) {
        Some(at) => {
            let ending = line_ending(&lines[at], eol).to_owned();
            lines[at] = format!("{key}: {value}{ending}");
            close
        }
        None => {
            lines.insert(close, format!("{key}: {value}{eol}"));
            close + 1
        }
    }
}

/// Adds [`ORPHAN_LINE`] once at the end of the body. Earlier lines are not changed.
fn append_orphan_line(lines: &mut Vec<String>, close: usize, eol: &str) {
    let body_start = close + 1;
    let already = lines[body_start.min(lines.len())..]
        .iter()
        .any(|line| line.trim_end() == ORPHAN_LINE);
    if already {
        return;
    }
    if let Some(last) = lines.last_mut().filter(|line| !line.ends_with('\n')) {
        last.push_str(eol);
    }
    if lines.len() > body_start {
        lines.push(eol.to_owned());
    }
    lines.push(format!("{ORPHAN_LINE}{eol}"));
}

/// Index of the line that closes the frontmatter, or `None`.
fn closing_index(lines: &[String]) -> Option<usize> {
    lines
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, line)| matches!(line.trim_end(), "---" | "..."))
        .map(|(i, _)| i)
}

/// Index of a top-level `key:` line before `close`. Indented lines are not top-level.
fn top_key_index(lines: &[String], close: usize, key: &str) -> Option<usize> {
    (1..close).find(|&i| {
        lines[i]
            .strip_prefix(key)
            .is_some_and(|rest| rest.starts_with(':'))
    })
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

fn strip_eol(line: &str) -> &str {
    line.trim_end_matches(['\r', '\n'])
}

/// The line ending of `line`, or `fallback` when the line has none.
fn line_ending<'a>(line: &str, fallback: &'a str) -> &'a str {
    if line.ends_with("\r\n") {
        "\r\n"
    } else if line.ends_with('\n') {
        "\n"
    } else {
        fallback
    }
}

fn source_ids(fm: &Mapping) -> Vec<SourceId> {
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

fn status_of(fm: &Mapping) -> &str {
    fm.get(KEY_STATUS).and_then(Value::as_str).unwrap_or("")
}

/// Checks the shape `YYYY-MM-DD` and simple ranges for month and day.
fn is_date(value: &str) -> bool {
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
    fn block_item_is_removed_and_other_lines_kept() {
        let (dir, result) = run(BLOCK, &["discord:1"]);
        let report = result.expect("apply");
        assert_eq!(report.edited, vec![PathBuf::from(PATH)]);
        assert!(report.orphaned.is_empty());
        assert_eq!(
            read(&dir),
            "---\ntitle: a\ntype: topic\nstatus: active\nsource:\n  - discord:2\nupdated: 2026-12-02\n---\n# 본문\n"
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
    fn flow_list_removes_one_item_and_keeps_brackets() {
        let text = "---\ntitle: a\ntype: topic\nstatus: active\nsource: [discord:1, discord:2]\nupdated: 2026-03-01\n---\n# 본문\n";
        let (dir, result) = run(text, &["discord:1"]);
        let report = result.expect("apply");
        assert!(report.orphaned.is_empty());
        assert_eq!(
            read(&dir),
            "---\ntitle: a\ntype: topic\nstatus: active\nsource: [discord:2]\nupdated: 2026-12-02\n---\n# 본문\n"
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
            "---\ntitle: a\ntype: topic\nstatus: active\nsource:\n  - discord:1\n  - discord:3\nupdated: 2026-12-02\n---\n# 본문\n"
        );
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
}
