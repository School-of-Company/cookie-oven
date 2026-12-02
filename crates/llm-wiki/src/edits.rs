//! Marks old notes that cite a source whose message was edited.
//!
//! An edited message can change what an old note says. Each old note that still cites an edited
//! source gets one [`EDITED_LINE`] at the end of its body. An `active` note also becomes `draft`.
//! A `superseded` or `draft` note keeps its status. The note file is kept.
//!
//! Only the lines above change, plus `updated` when the note text changes. Every edit is checked
//! by parsing the new text before anything is written. Running the same edits again changes
//! nothing.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io;
use std::path::{Path, PathBuf};

use llm_verify::SourceId;

use crate::deletions::{
    KEY_UPDATED, STATUS_ACTIVE, STATUS_DRAFT, SourceNotes, flag_lines, is_date, source_ids,
    status_of,
};
use crate::frontmatter_edit::{carries_line, closing_index, set_top_key};
use crate::index::WikiIndex;
use crate::note::{NoteParseError, parse_note};
use crate::write::Pending;

/// Marker line added once to the body of a note that cites an edited source.
pub const EDITED_LINE: &str = "> 출처 일부가 수정되어 재검토가 필요합니다.";

/// The notes flagged by one [`apply_edits`] call. Paths are relative to the wiki folder.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EditReport {
    /// Notes that cite an edited source and carry [`EDITED_LINE`] after the call. Sorted, once
    /// each. Some of them were already marked, so their files are not rewritten.
    pub flagged: Vec<PathBuf>,
}

/// Why edit marks could not be applied. No variant carries note text.
#[derive(Debug, thiserror::Error)]
pub enum EditError {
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
    /// The edited text does not have the expected lines. Nothing was written.
    #[error("edited note {path} failed the edit check")]
    Verify { path: PathBuf },
}

/// What the edit step does to one note.
enum Planned {
    /// The note no longer cites an edited id. Nothing is written or reported.
    Skip,
    /// The note already carries the marker and needs no change. Reported, not written.
    Marked,
    /// The note gets the marker. The new text is written.
    Write(String),
}

/// Why one note could not be planned. Turned into an [`EditError`] with the note path.
enum PlanFault {
    Note(NoteParseError),
    Verify,
}

/// A copy of `index` without the notes at `paths`. The caller uses it to skip notes that this run
/// wrote, because the model saw their edited messages. Paths are relative to the wiki folder.
pub(crate) fn index_without_paths(index: &WikiIndex, paths: &BTreeSet<PathBuf>) -> WikiIndex {
    let mut out = index.clone();
    out.notes
        .retain(|note| !paths.contains(Path::new(&note.path)));
    out
}

/// Marks each note that cites one of `edited` with [`EDITED_LINE`].
///
/// `index` is the wiki index that the caller chose. Notes missing from it are not marked. All
/// notes are read and edited in memory first. Files are written only after every edit passed.
pub fn apply_edits(
    wiki_root: &Path,
    index: &WikiIndex,
    edited: &[SourceId],
    today: &str,
) -> Result<EditReport, EditError> {
    let mut pending = Pending::default();
    let report = plan_edits(wiki_root, index, edited, today, &mut pending)?;
    pending.write_all(wiki_root, |path, source| EditError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(report)
}

/// Plans the edit marks for every note in `index` that cites one of `edited`. Writes nothing: the
/// new texts go to `pending`. Each note is read from `pending` when an earlier step planned it.
pub(crate) fn plan_edits(
    wiki_root: &Path,
    index: &WikiIndex,
    edited: &[SourceId],
    today: &str,
    pending: &mut Pending,
) -> Result<EditReport, EditError> {
    if !is_date(today) {
        return Err(EditError::InvalidDate);
    }
    let cited = SourceNotes::from_index(index);
    let mut targets: BTreeMap<String, HashSet<SourceId>> = BTreeMap::new();
    for id in edited {
        for path in cited.paths_for(id) {
            targets.entry(path.clone()).or_default().insert(id.clone());
        }
    }

    let mut planned = Vec::with_capacity(targets.len());
    for (rel, ids) in &targets {
        let rel = PathBuf::from(rel);
        let text = pending
            .read(wiki_root, &rel)
            .map_err(|source| EditError::Io {
                path: rel.clone(),
                source,
            })?;
        let plan = plan_note(&text, ids, today).map_err(|fault| match fault {
            PlanFault::Note(reason) => EditError::Note {
                path: rel.clone(),
                reason,
            },
            PlanFault::Verify => EditError::Verify { path: rel.clone() },
        })?;
        planned.push((rel, plan));
    }

    let mut report = EditReport::default();
    for (rel, plan) in planned {
        match plan {
            Planned::Skip => continue,
            Planned::Marked => {}
            Planned::Write(text) => pending.insert(rel.clone(), text),
        }
        report.flagged.push(rel);
    }
    Ok(report)
}

/// Plans the change to one note that cites some of `edited`. Checks the new text before returning.
fn plan_note(text: &str, edited: &HashSet<SourceId>, today: &str) -> Result<Planned, PlanFault> {
    let parsed = parse_note(text).map_err(PlanFault::Note)?;
    let fm = &parsed.frontmatter;
    let current = source_ids(fm);
    if !current.iter().any(|id| edited.contains(id)) {
        return Ok(Planned::Skip);
    }

    let (bom, rest) = match text.strip_prefix('\u{feff}') {
        Some(rest) => ("\u{feff}", rest),
        None => ("", text),
    };
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut lines: Vec<String> = rest.split_inclusive('\n').map(str::to_owned).collect();
    let close = closing_index(&lines).ok_or(PlanFault::Note(NoteParseError::Unterminated))?;

    let set_draft = status_of(fm) == STATUS_ACTIVE;
    let (close, changed) = flag_lines(&mut lines, close, EDITED_LINE, set_draft, eol);
    if !changed {
        return Ok(Planned::Marked);
    }
    set_top_key(&mut lines, close, KEY_UPDATED, today, eol);

    let new_text = format!("{bom}{}", lines.concat());
    let checked = parse_note(&new_text).map_err(|_| PlanFault::Verify)?;
    if source_ids(&checked.frontmatter) != current
        || !carries_line(&checked.body, EDITED_LINE)
        || (set_draft && status_of(&checked.frontmatter) != STATUS_DRAFT)
    {
        return Err(PlanFault::Verify);
    }
    Ok(Planned::Write(new_text))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TODAY: &str = "2026-12-02";
    const PATH: &str = "notes/topic/2026-03-01-a.md";
    const ACTIVE: &str = "---\ntitle: a\ntype: topic\nstatus: active\nsource: [discord:1, discord:2]\nupdated: 2026-03-01\n---\n# 본문\n";

    fn write(root: &Path, rel: &str, text: &str) {
        let file = root.join(rel);
        std::fs::create_dir_all(file.parent().expect("parent")).expect("mkdir");
        std::fs::write(file, text).expect("write note");
    }

    fn read(root: &Path) -> String {
        std::fs::read_to_string(root.join(PATH)).expect("read note")
    }

    fn id(raw: &str) -> SourceId {
        SourceId::parse(raw).expect("valid id")
    }

    /// Writes `text` at `PATH`, indexes the folder and applies the edit of `edited`.
    fn run(text: &str, edited: &[&str]) -> (tempfile::TempDir, Result<EditReport, EditError>) {
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), PATH, text);
        let index = WikiIndex::scan(dir.path()).expect("scan");
        let ids: Vec<SourceId> = edited.iter().map(|raw| id(raw)).collect();
        let result = apply_edits(dir.path(), &index, &ids, TODAY);
        (dir, result)
    }

    #[test]
    fn active_note_citing_edited_source_becomes_draft_with_edited_line() {
        let (dir, result) = run(ACTIVE, &["discord:2"]);
        let report = result.expect("apply");
        assert_eq!(report.flagged, vec![PathBuf::from(PATH)]);
        assert_eq!(
            read(dir.path()),
            "---\ntitle: a\ntype: topic\nstatus: draft\nsource: [discord:1, discord:2]\nupdated: 2026-12-02\n---\n# 본문\n\n> 출처 일부가 수정되어 재검토가 필요합니다.\n"
        );
    }

    #[test]
    fn superseded_note_keeps_status_and_gets_edited_line() {
        let text = "---\ntitle: a\ntype: topic\nstatus: superseded\nsource: [discord:2]\nsuperseded_by: \"[[2026-03-09-b]]\"\nupdated: 2026-03-01\n---\n# 본문\n";
        let (dir, result) = run(text, &["discord:2"]);
        result.expect("apply");
        assert_eq!(
            read(dir.path()),
            "---\ntitle: a\ntype: topic\nstatus: superseded\nsource: [discord:2]\nsuperseded_by: \"[[2026-03-09-b]]\"\nupdated: 2026-12-02\n---\n# 본문\n\n> 출처 일부가 수정되어 재검토가 필요합니다.\n"
        );
    }

    #[test]
    fn draft_note_stays_draft_and_gets_edited_line() {
        let text = "---\ntitle: a\ntype: topic\nstatus: draft\nsource: [discord:2]\nupdated: 2026-03-01\n---\n# 본문\n";
        let (dir, result) = run(text, &["discord:2"]);
        assert_eq!(result.expect("apply").flagged, vec![PathBuf::from(PATH)]);
        assert_eq!(
            read(dir.path()),
            "---\ntitle: a\ntype: topic\nstatus: draft\nsource: [discord:2]\nupdated: 2026-12-02\n---\n# 본문\n\n> 출처 일부가 수정되어 재검토가 필요합니다.\n"
        );
    }

    #[test]
    fn note_that_does_not_cite_the_edited_message_is_unchanged() {
        let (dir, result) = run(ACTIVE, &["discord:9"]);
        let report = result.expect("apply");
        assert!(report.flagged.is_empty());
        assert_eq!(read(dir.path()), ACTIVE);
    }

    #[test]
    fn edited_line_is_added_once_when_run_twice() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), PATH, ACTIVE);
        let edited = [id("discord:2")];

        let index = WikiIndex::scan(dir.path()).expect("scan");
        let first = apply_edits(dir.path(), &index, &edited, TODAY).expect("first");
        let after_first = read(dir.path());

        let index = WikiIndex::scan(dir.path()).expect("second scan");
        let second = apply_edits(dir.path(), &index, &edited, TODAY).expect("second");

        assert_eq!(first.flagged, second.flagged);
        assert_eq!(read(dir.path()), after_first);
        assert_eq!(read(dir.path()).matches(EDITED_LINE).count(), 1);
    }

    #[test]
    fn already_marked_note_is_reported_but_not_rewritten() {
        let text = "---\ntitle: a\ntype: topic\nstatus: draft\nsource: [discord:2]\nupdated: 2026-03-01\n---\n# 본문\n\n> 출처 일부가 수정되어 재검토가 필요합니다.\n";
        let (dir, result) = run(text, &["discord:2"]);
        assert_eq!(result.expect("apply").flagged, vec![PathBuf::from(PATH)]);
        assert_eq!(read(dir.path()), text);
    }

    #[test]
    fn crlf_note_keeps_crlf_endings() {
        let crlf = ACTIVE.replace('\n', "\r\n");
        let (dir, result) = run(&crlf, &["discord:2"]);
        result.expect("apply");
        assert_eq!(
            read(dir.path()),
            "---\r\ntitle: a\r\ntype: topic\r\nstatus: draft\r\nsource: [discord:1, discord:2]\r\nupdated: 2026-12-02\r\n---\r\n# 본문\r\n\r\n> 출처 일부가 수정되어 재검토가 필요합니다.\r\n"
        );
    }

    #[test]
    fn note_that_lost_the_edited_id_after_indexing_is_skipped() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), PATH, ACTIVE);
        let index = WikiIndex::scan(dir.path()).expect("scan");
        write(
            dir.path(),
            PATH,
            "---\ntitle: a\ntype: topic\nstatus: active\nsource: [discord:1]\nupdated: 2026-03-01\n---\n# 본문\n",
        );

        let report = apply_edits(dir.path(), &index, &[id("discord:2")], TODAY).expect("apply");

        assert!(report.flagged.is_empty());
    }

    #[test]
    fn invalid_date_is_refused_and_unchanged() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), PATH, ACTIVE);
        let index = WikiIndex::scan(dir.path()).expect("scan");
        let result = apply_edits(dir.path(), &index, &[id("discord:2")], "2026-13-40");
        assert!(matches!(result, Err(EditError::InvalidDate)));
        assert_eq!(read(dir.path()), ACTIVE);
    }
    fn meta(path: &str) -> crate::index::NoteMeta {
        crate::index::NoteMeta {
            path: path.to_owned(),
            file_stem: "stem".to_owned(),
            note_type: "topic".to_owned(),
            status: "active".to_owned(),
            title: "title".to_owned(),
            updated: String::new(),
            sources: vec![id("discord:2")],
            supersedes: Vec::new(),
            superseded_by: None,
        }
    }

    #[test]
    fn index_without_paths_drops_only_the_listed_notes() {
        let index = WikiIndex {
            notes: vec![meta("notes/topic/a.md"), meta("notes/topic/b.md")],
            errors: Vec::new(),
        };
        let skip: BTreeSet<PathBuf> = [PathBuf::from("notes/topic/a.md")].into_iter().collect();

        let out = index_without_paths(&index, &skip);

        assert_eq!(out.notes.len(), 1);
        assert_eq!(out.notes[0].path, "notes/topic/b.md");
        assert_eq!(index.notes.len(), 2, "the input index is not changed");
    }

    #[test]
    fn note_rewritten_by_this_run_is_not_flagged() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), PATH, ACTIVE);
        let index = WikiIndex::scan(dir.path()).expect("scan");
        let skip: BTreeSet<PathBuf> = [PathBuf::from(PATH)].into_iter().collect();

        let report = apply_edits(
            dir.path(),
            &index_without_paths(&index, &skip),
            &[id("discord:2")],
            TODAY,
        )
        .expect("apply");

        assert!(report.flagged.is_empty());
        assert_eq!(read(dir.path()), ACTIVE);
    }

    #[test]
    fn note_not_rewritten_by_this_run_is_flagged() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), PATH, ACTIVE);
        let index = WikiIndex::scan(dir.path()).expect("scan");

        let report = apply_edits(
            dir.path(),
            &index_without_paths(&index, &BTreeSet::new()),
            &[id("discord:2")],
            TODAY,
        )
        .expect("apply");

        assert_eq!(report.flagged, vec![PathBuf::from(PATH)]);
    }
}
