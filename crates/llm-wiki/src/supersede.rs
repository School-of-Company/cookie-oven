//! Marks old notes as superseded when a new note names them in `supersedes`.
//!
//! Only three frontmatter lines of an old note change: `status`, `superseded_by` and `updated`.
//! The other bytes of the note stay as they are. The YAML is not written again.
//!
//! Running the same supersessions again changes nothing. An old note that another note already
//! superseded is refused and nothing is written.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use serde_yaml_ng::{Mapping, Value};

use crate::deletions::is_date;
use crate::frontmatter_edit::{closing_index, set_top_key};
use crate::note::{NoteParseError, parse_note};
use crate::write::Pending;

const KEY_STATUS: &str = "status";
const KEY_SUPERSEDED_BY: &str = "superseded_by";
const KEY_UPDATED: &str = "updated";
const STATUS_SUPERSEDED: &str = "superseded";

/// The files changed by one [`apply_supersessions`] call. Paths are relative to the wiki folder.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SupersedeReport {
    /// Every old note file that was rewritten.
    pub edited: Vec<PathBuf>,
}

/// Why supersessions could not be applied. No variant carries note text.
#[derive(Debug, thiserror::Error)]
pub enum SupersedeError {
    /// `today` is not a `YYYY-MM-DD` date. Nothing was written.
    #[error("date must be YYYY-MM-DD")]
    InvalidDate,
    /// A new note stem is not in the wiki. Nothing was written.
    #[error("new note is not in the wiki")]
    UnknownStem,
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
    /// The old note is superseded by another note, or one old note has two new notes. Nothing
    /// was written.
    #[error("note {path} is already superseded by another note")]
    AlreadySuperseded { path: PathBuf },
    /// The edited text does not have the expected lines. Nothing was written.
    #[error("edited note {path} failed the supersession check")]
    Verify { path: PathBuf },
}

/// Why one old note could not be edited. Turned into a [`SupersedeError`] with the note path.
#[derive(Debug)]
pub(crate) enum SupersedeFault {
    Note(NoteParseError),
    AlreadySuperseded,
    Verify,
}

impl SupersedeFault {
    pub(crate) fn at(self, path: &Path) -> SupersedeError {
        let path = path.to_path_buf();
        match self {
            Self::Note(reason) => SupersedeError::Note { path, reason },
            Self::AlreadySuperseded => SupersedeError::AlreadySuperseded { path },
            Self::Verify => SupersedeError::Verify { path },
        }
    }
}

/// Marks each old note as superseded by its new note.
///
/// `pairs` holds `(old note path, new note file stem)`, paths relative to the wiki folder. All
/// old notes are read and edited in memory first. Files are written only after every edit passed.
pub fn apply_supersessions(
    wiki_root: &Path,
    pairs: &[(PathBuf, String)],
    today: &str,
) -> Result<SupersedeReport, SupersedeError> {
    let mut pending = Pending::default();
    let report = plan_disk_supersessions(wiki_root, pairs, today, &mut pending)?;
    pending.write_all(wiki_root, |path, source| SupersedeError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(report)
}

/// Plans the supersessions of old notes on disk. Writes nothing: the new texts go to `pending`.
///
/// Each old note is read from `pending` when an earlier step planned it, and from disk otherwise.
pub(crate) fn plan_disk_supersessions(
    wiki_root: &Path,
    pairs: &[(PathBuf, String)],
    today: &str,
    pending: &mut Pending,
) -> Result<SupersedeReport, SupersedeError> {
    if !is_date(today) {
        return Err(SupersedeError::InvalidDate);
    }
    let mut wanted: BTreeMap<&Path, &str> = BTreeMap::new();
    for (old, new_stem) in pairs {
        if let Some(prev) = wanted.insert(old.as_path(), new_stem.as_str())
            && prev != new_stem.as_str()
        {
            return Err(SupersedeError::AlreadySuperseded { path: old.clone() });
        }
    }

    let mut planned: Vec<(PathBuf, String)> = Vec::new();
    for (rel, new_stem) in wanted {
        let text = pending
            .read(wiki_root, rel)
            .map_err(|source| SupersedeError::Io {
                path: rel.to_path_buf(),
                source,
            })?;
        if let Some(new_text) =
            supersede_text(&text, new_stem, today).map_err(|fault| fault.at(rel))?
        {
            planned.push((rel.to_path_buf(), new_text));
        }
    }

    let mut report = SupersedeReport::default();
    for (rel, text) in planned {
        pending.insert(rel.clone(), text);
        report.edited.push(rel);
    }
    Ok(report)
}

/// The new text of one old note that `new_stem` supersedes. `None` when the note already says so.
///
/// Changes only the `status`, `superseded_by` and `updated` lines. Checks the result before it
/// returns.
pub(crate) fn supersede_text(
    text: &str,
    new_stem: &str,
    today: &str,
) -> Result<Option<String>, SupersedeFault> {
    let parsed = parse_note(text).map_err(SupersedeFault::Note)?;
    let fm = &parsed.frontmatter;
    let link = format!("[[{new_stem}]]");
    if status_of(fm) == STATUS_SUPERSEDED {
        return if superseded_by_of(fm) == Some(link.as_str()) {
            Ok(None)
        } else {
            Err(SupersedeFault::AlreadySuperseded)
        };
    }

    let (bom, rest) = match text.strip_prefix('\u{feff}') {
        Some(rest) => ("\u{feff}", rest),
        None => ("", text),
    };
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut lines: Vec<String> = rest.split_inclusive('\n').map(str::to_owned).collect();
    let mut close =
        closing_index(&lines).ok_or(SupersedeFault::Note(NoteParseError::Unterminated))?;
    // `superseded_by` is quoted: a bare `[[...]]` is a YAML flow list.
    let quoted_link = format!("\"{link}\"");
    close = set_top_key(&mut lines, close, KEY_STATUS, STATUS_SUPERSEDED, eol);
    close = set_top_key(&mut lines, close, KEY_SUPERSEDED_BY, &quoted_link, eol);
    set_top_key(&mut lines, close, KEY_UPDATED, today, eol);

    let new_text = format!("{bom}{}", lines.concat());
    let checked = parse_note(&new_text).map_err(|_| SupersedeFault::Verify)?;
    let cfm = &checked.frontmatter;
    if status_of(cfm) != STATUS_SUPERSEDED
        || superseded_by_of(cfm) != Some(link.as_str())
        || other_keys(cfm) != other_keys(fm)
        || checked.body != parsed.body
    {
        return Err(SupersedeFault::Verify);
    }
    Ok(Some(new_text))
}

/// The `status` value, or `""` when missing.
fn status_of(fm: &Mapping) -> &str {
    fm.get(KEY_STATUS).and_then(Value::as_str).unwrap_or("")
}

/// The `superseded_by` value as a `[[...]]` string, or `None` for null and missing.
fn superseded_by_of(fm: &Mapping) -> Option<&str> {
    fm.get(KEY_SUPERSEDED_BY).and_then(Value::as_str)
}

/// Every key and value except the three lines this module changes, in order.
fn other_keys(fm: &Mapping) -> Vec<(&Value, &Value)> {
    fm.iter()
        .filter(|(key, _)| {
            !matches!(
                key.as_str(),
                Some(KEY_STATUS | KEY_SUPERSEDED_BY | KEY_UPDATED)
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = include_str!("../testdata/2026-11-02-source-id-format.md");
    const OLD_PATH: &str = "notes/decision/2026-11-02-source-id-format.md";
    const NEW_STEM: &str = "2026-12-02-login-kakao-oauth";
    const TODAY: &str = "2026-12-02";

    fn write(root: &Path, rel: &str, text: &str) {
        let file = root.join(rel);
        std::fs::create_dir_all(file.parent().expect("parent")).expect("mkdir");
        std::fs::write(file, text).expect("write note");
    }

    fn read(root: &Path, rel: &str) -> String {
        std::fs::read_to_string(root.join(rel)).expect("read note")
    }

    fn pair(old: &str, new_stem: &str) -> Vec<(PathBuf, String)> {
        vec![(PathBuf::from(old), new_stem.to_owned())]
    }

    /// The sample note with exactly the three lines of a supersession changed.
    fn expected_superseded(text: &str) -> String {
        text.replace("status: active\n", "status: superseded\n")
            .replace(
                "superseded_by: null\n",
                "superseded_by: \"[[2026-12-02-login-kakao-oauth]]\"\n",
            )
            .replace("updated: 2026-11-02\n", "updated: 2026-12-02\n")
    }

    #[test]
    fn only_three_lines_change_and_other_bytes_stay() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), OLD_PATH, SAMPLE);

        let report = apply_supersessions(dir.path(), &pair(OLD_PATH, NEW_STEM), TODAY)
            .expect("supersession applies");

        assert_eq!(report.edited, vec![PathBuf::from(OLD_PATH)]);
        assert_eq!(read(dir.path(), OLD_PATH), expected_superseded(SAMPLE));
    }

    #[test]
    fn crlf_note_keeps_crlf_endings() {
        let dir = tempfile::tempdir().expect("tempdir");
        let crlf = SAMPLE.replace('\n', "\r\n");
        write(dir.path(), OLD_PATH, &crlf);

        apply_supersessions(dir.path(), &pair(OLD_PATH, NEW_STEM), TODAY)
            .expect("supersession applies");

        assert_eq!(
            read(dir.path(), OLD_PATH),
            expected_superseded(SAMPLE).replace('\n', "\r\n")
        );
    }

    #[test]
    fn running_twice_changes_nothing_the_second_time() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), OLD_PATH, SAMPLE);
        let pairs = pair(OLD_PATH, NEW_STEM);
        apply_supersessions(dir.path(), &pairs, TODAY).expect("first run");
        let after_first = read(dir.path(), OLD_PATH);

        let report = apply_supersessions(dir.path(), &pairs, TODAY).expect("second run");

        assert!(report.edited.is_empty());
        assert_eq!(read(dir.path(), OLD_PATH), after_first);
    }

    #[test]
    fn note_superseded_by_another_note_is_refused_and_unchanged() {
        let dir = tempfile::tempdir().expect("tempdir");
        let text = SAMPLE
            .replace("status: active\n", "status: superseded\n")
            .replace(
                "superseded_by: null\n",
                "superseded_by: \"[[2026-11-30-other]]\"\n",
            );
        write(dir.path(), OLD_PATH, &text);

        let err = apply_supersessions(dir.path(), &pair(OLD_PATH, NEW_STEM), TODAY).unwrap_err();

        assert!(matches!(err, SupersedeError::AlreadySuperseded { .. }));
        assert_eq!(read(dir.path(), OLD_PATH), text);
    }

    #[test]
    fn one_old_note_with_two_new_notes_is_refused_and_unchanged() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), OLD_PATH, SAMPLE);
        let pairs = vec![
            (PathBuf::from(OLD_PATH), "2026-12-02-first".to_owned()),
            (PathBuf::from(OLD_PATH), "2026-12-02-second".to_owned()),
        ];

        let err = apply_supersessions(dir.path(), &pairs, TODAY).unwrap_err();

        assert!(matches!(err, SupersedeError::AlreadySuperseded { .. }));
        assert_eq!(read(dir.path(), OLD_PATH), SAMPLE);
    }

    #[test]
    fn invalid_date_is_refused_and_unchanged() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), OLD_PATH, SAMPLE);

        let err =
            apply_supersessions(dir.path(), &pair(OLD_PATH, NEW_STEM), "2026-13-01").unwrap_err();

        assert!(matches!(err, SupersedeError::InvalidDate));
        assert_eq!(read(dir.path(), OLD_PATH), SAMPLE);
    }

    #[test]
    fn supersede_text_is_none_when_same_note_already_superseded_it() {
        let text = expected_superseded(SAMPLE);

        let out = supersede_text(&text, NEW_STEM, TODAY).expect("no fault");

        assert_eq!(out, None);
    }
}
