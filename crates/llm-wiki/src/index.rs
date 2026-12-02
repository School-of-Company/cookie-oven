//! Index of the notes already in the wiki folder.
//!
//! [`WikiIndex::scan`] reads `notes/<type>/*.md`. Hidden entries (`.obsidian`, `.git`) are skipped.
//! A note that cannot be read or split into frontmatter is recorded in [`WikiIndex::errors`]
//! and the scan goes on. Note bodies are never put into an error.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::io;
use std::path::Path;

use llm_verify::{MessageIndex, SourceId};

use crate::note::{NoteParseError, ParsedNote, parse_note};
use crate::validate::{FactMap, NoteFacts, wikilink_target};

/// File stem to relative path (`notes/<type>/<file>.md`), for every note in a set.
pub type StemMap = BTreeMap<String, String>;

/// A set of `<source>:<external_id>` ids. Implements [`MessageIndex`] for the source check.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceSet(HashSet<SourceId>);

impl SourceSet {
    /// Adds an id. Returns `false` when the id was already there.
    pub fn insert(&mut self, id: SourceId) -> bool {
        self.0.insert(id)
    }
}

impl FromIterator<SourceId> for SourceSet {
    fn from_iter<T: IntoIterator<Item = SourceId>>(iter: T) -> Self {
        Self(iter.into_iter().collect())
    }
}

impl MessageIndex for SourceSet {
    fn contains(&self, id: &SourceId) -> anyhow::Result<bool> {
        Ok(self.0.contains(id))
    }
}

/// What the index keeps from one note's frontmatter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteMeta {
    /// Path relative to the wiki folder, `/`-separated.
    pub path: String,
    /// File name without `.md`.
    pub file_stem: String,
    /// The frontmatter `type` value. Empty when missing.
    pub note_type: String,
    /// The frontmatter `status` value. Empty when missing.
    pub status: String,
    /// The frontmatter `title` value. Empty when missing.
    pub title: String,
    /// The frontmatter `updated` value. Empty when missing.
    pub updated: String,
    /// Well-formed ids from the frontmatter `source` list.
    pub sources: Vec<SourceId>,
    /// File stems named in `supersedes`.
    pub supersedes: Vec<String>,
    /// File stem named in `superseded_by`, if any.
    pub superseded_by: Option<String>,
}

/// Why one file was not indexed, or was indexed with a problem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanError {
    /// Path relative to the wiki folder, `/`-separated.
    pub path: String,
    pub kind: ScanErrorKind,
}

/// The kind of a [`ScanError`]. No variant carries note text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanErrorKind {
    /// The file or folder could not be read.
    Unreadable,
    /// The file is not UTF-8 text.
    NotUtf8,
    /// The frontmatter could not be split or is not a mapping.
    Frontmatter(NoteParseError),
    /// The path is a symbolic link. Links are not followed.
    SymbolicLink,
    /// Another note already has this file stem. The note is still indexed.
    DuplicateStem,
}

impl ScanErrorKind {
    /// Fixed short name for the log: `unreadable`, `not_utf8`, `frontmatter`, `symlink` or
    /// `duplicate_stem`. It never carries file text.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Unreadable => "unreadable",
            Self::NotUtf8 => "not_utf8",
            Self::Frontmatter(_) => "frontmatter",
            Self::SymbolicLink => "symlink",
            Self::DuplicateStem => "duplicate_stem",
        }
    }
}

impl fmt::Display for ScanErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unreadable => f.write_str("cannot read"),
            Self::NotUtf8 => f.write_str("not UTF-8 text"),
            Self::Frontmatter(e) => write!(f, "{e}"),
            Self::SymbolicLink => f.write_str("symbolic link not followed"),
            Self::DuplicateStem => f.write_str("file stem used by another note"),
        }
    }
}

/// The notes found under a wiki folder.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WikiIndex {
    /// Indexed notes, sorted by path.
    pub notes: Vec<NoteMeta>,
    /// Files that were skipped or had a problem, sorted by path.
    pub errors: Vec<ScanError>,
}

impl WikiIndex {
    /// Scans `<wiki_root>/notes/<type>/*.md`.
    ///
    /// A missing `notes` folder gives an empty index. An I/O error on the `notes` folder itself
    /// is returned as `Err`. Problems with one folder or file go to [`WikiIndex::errors`].
    pub fn scan(wiki_root: &Path) -> io::Result<Self> {
        let notes_dir = wiki_root.join("notes");
        let entries = match std::fs::read_dir(&notes_dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) => return Err(err),
        };
        let mut index = Self::default();
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let rel = format!("notes/{name}");
            let kind = entry.file_type()?;
            if kind.is_symlink() {
                index.errors.push(error(rel, ScanErrorKind::SymbolicLink));
            } else if kind.is_dir() {
                scan_type_dir(&entry.path(), &rel, &mut index);
            }
        }
        index.notes.sort_by(|a, b| a.path.cmp(&b.path));
        mark_duplicate_stems(&mut index);
        index.errors.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(index)
    }

    /// Every indexed file stem with its path. The first note wins when two share a stem.
    pub fn file_stems(&self) -> StemMap {
        let mut stems = StemMap::new();
        for note in &self.notes {
            stems
                .entry(note.file_stem.clone())
                .or_insert_with(|| note.path.clone());
        }
        stems
    }

    /// The facts check 6 needs, by file stem. The first note wins when two share a stem.
    pub fn note_facts(&self) -> FactMap {
        let mut facts = FactMap::new();
        for note in &self.notes {
            facts
                .entry(note.file_stem.clone())
                .or_insert_with(|| NoteFacts {
                    note_type: note.note_type.clone(),
                    status: note.status.clone(),
                    supersedes: note.supersedes.clone(),
                    superseded_by: note.superseded_by.clone(),
                });
        }
        facts
    }

    /// Every source id that an indexed note cites in its `source` list.
    pub fn known_source_ids(&self) -> SourceSet {
        self.notes
            .iter()
            .flat_map(|note| note.sources.iter().cloned())
            .collect()
    }
}

fn error(path: String, kind: ScanErrorKind) -> ScanError {
    ScanError { path, kind }
}

/// Reads the `.md` files directly inside one type folder. Subfolders are not read.
fn scan_type_dir(dir: &Path, rel_dir: &str, index: &mut WikiIndex) {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => {
            index
                .errors
                .push(error(rel_dir.to_owned(), ScanErrorKind::Unreadable));
            return;
        }
    };
    for entry in entries {
        let Ok(entry) = entry else {
            index
                .errors
                .push(error(rel_dir.to_owned(), ScanErrorKind::Unreadable));
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let rel = format!("{rel_dir}/{name}");
        let Ok(kind) = entry.file_type() else {
            index.errors.push(error(rel, ScanErrorKind::Unreadable));
            continue;
        };
        if kind.is_symlink() {
            index.errors.push(error(rel, ScanErrorKind::SymbolicLink));
            continue;
        }
        let is_md = entry
            .path()
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("md"));
        if !kind.is_file() || !is_md {
            continue;
        }
        match read_note(&entry.path()) {
            Ok(parsed) => {
                let stem = entry
                    .path()
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                index.notes.push(note_meta(rel, stem, &parsed));
            }
            Err(kind) => index.errors.push(error(rel, kind)),
        }
    }
}

fn read_note(path: &Path) -> Result<ParsedNote, ScanErrorKind> {
    let bytes = std::fs::read(path).map_err(|_| ScanErrorKind::Unreadable)?;
    let text = String::from_utf8(bytes).map_err(|_| ScanErrorKind::NotUtf8)?;
    parse_note(&text).map_err(ScanErrorKind::Frontmatter)
}

/// Records a [`ScanErrorKind::DuplicateStem`] for every note, after the first by path, whose file
/// stem an earlier note already uses. The note stays in the index.
fn mark_duplicate_stems(index: &mut WikiIndex) {
    let mut seen = HashSet::new();
    let mut dups = Vec::new();
    for note in &index.notes {
        if !seen.insert(note.file_stem.as_str()) {
            dups.push(note.path.clone());
        }
    }
    for path in dups {
        index.errors.push(error(path, ScanErrorKind::DuplicateStem));
    }
}

pub(crate) fn note_meta(path: String, file_stem: String, parsed: &ParsedNote) -> NoteMeta {
    let fm = &parsed.frontmatter;
    NoteMeta {
        path,
        file_stem,
        note_type: str_value(fm, "type"),
        status: str_value(fm, "status"),
        title: str_value(fm, "title"),
        updated: str_value(fm, "updated"),
        sources: str_list(fm, "source")
            .iter()
            .filter_map(|s| SourceId::parse(s))
            .collect(),
        supersedes: str_list(fm, "supersedes")
            .iter()
            .filter_map(|s| wikilink_target(s).map(str::to_owned))
            .collect(),
        superseded_by: str_value_opt(fm, "superseded_by")
            .and_then(|s| wikilink_target(&s).map(str::to_owned)),
    }
}

fn str_value(fm: &serde_yaml_ng::Mapping, key: &str) -> String {
    str_value_opt(fm, key).unwrap_or_default()
}

fn str_value_opt(fm: &serde_yaml_ng::Mapping, key: &str) -> Option<String> {
    fm.get(key).and_then(|v| v.as_str()).map(str::to_owned)
}

fn str_list(fm: &serde_yaml_ng::Mapping, key: &str) -> Vec<String> {
    fm.get(key)
        .and_then(|v| v.as_sequence())
        .map(|seq| {
            seq.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    const DECISION_NOTE: &str = "---
title: 출처 형식
type: decision
status: active
source:
  - discord:100
  - kakao:200:1
supersedes:
  - \"[[2026-01-01-old-format]]\"
superseded_by: null
---
# 출처 형식
";

    fn write(root: &Path, rel: &str, bytes: impl AsRef<[u8]>) {
        let file = root.join(rel);
        std::fs::create_dir_all(file.parent().expect("parent")).expect("create dirs");
        std::fs::write(file, bytes).expect("write note");
    }

    #[test]
    fn scan_reads_notes_and_keeps_frontmatter_fields() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(
            dir.path(),
            "notes/decision/2026-02-01-format.md",
            DECISION_NOTE,
        );
        let index = WikiIndex::scan(dir.path()).expect("scan");
        assert!(index.errors.is_empty());
        assert_eq!(index.notes.len(), 1);
        let note = &index.notes[0];
        assert_eq!(note.path, "notes/decision/2026-02-01-format.md");
        assert_eq!(note.file_stem, "2026-02-01-format");
        assert_eq!(note.note_type, "decision");
        assert_eq!(note.status, "active");
        assert_eq!(note.title, "출처 형식");
        assert_eq!(
            note.sources,
            vec![
                SourceId::parse("discord:100").expect("id"),
                SourceId::parse("kakao:200:1").expect("id"),
            ]
        );
        assert_eq!(note.supersedes, vec!["2026-01-01-old-format".to_owned()]);
        assert_eq!(note.superseded_by, None);
        assert_eq!(
            index
                .file_stems()
                .get("2026-02-01-format")
                .map(String::as_str),
            Some("notes/decision/2026-02-01-format.md")
        );
        assert!(
            index
                .known_source_ids()
                .contains(&SourceId::parse("kakao:200:1").expect("id"))
                .expect("lookup")
        );
    }

    #[test]
    fn scan_reads_crlf_notes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let crlf = DECISION_NOTE.replace("\r\n", "\n").replace('\n', "\r\n");
        write(dir.path(), "notes/decision/2026-02-01-format.md", crlf);
        let index = WikiIndex::scan(dir.path()).expect("scan");
        assert!(index.errors.is_empty());
        assert_eq!(index.notes.len(), 1);
        let note = &index.notes[0];
        assert_eq!(note.title, "출처 형식");
        assert_eq!(note.status, "active");
        assert_eq!(note.sources.len(), 2);
        assert_eq!(note.supersedes, vec!["2026-01-01-old-format".to_owned()]);
    }

    #[test]
    fn scan_skips_hidden_entries() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(
            dir.path(),
            "notes/topic/2026-02-01-visible.md",
            DECISION_NOTE,
        );
        write(
            dir.path(),
            "notes/.obsidian/2026-02-01-hidden.md",
            DECISION_NOTE,
        );
        write(dir.path(), "notes/topic/.draft.md", DECISION_NOTE);
        write(
            dir.path(),
            ".obsidian/notes/topic/2026-02-01-root-hidden.md",
            DECISION_NOTE,
        );
        let index = WikiIndex::scan(dir.path()).expect("scan");
        let paths: Vec<&str> = index.notes.iter().map(|n| n.path.as_str()).collect();
        assert_eq!(paths, vec!["notes/topic/2026-02-01-visible.md"]);
        assert!(index.errors.is_empty());
    }

    #[test]
    fn unreadable_note_is_reported_and_scan_continues() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), "notes/topic/2026-02-01-good.md", DECISION_NOTE);
        write(
            dir.path(),
            "notes/topic/2026-02-02-binary.md",
            [0xff, 0xfe, 0x00],
        );
        write(
            dir.path(),
            "notes/topic/2026-02-03-plain.md",
            "no frontmatter here\n",
        );
        let index = WikiIndex::scan(dir.path()).expect("scan");
        let paths: Vec<&str> = index.notes.iter().map(|n| n.path.as_str()).collect();
        assert_eq!(paths, vec!["notes/topic/2026-02-01-good.md"]);
        assert_eq!(
            index.errors,
            vec![
                ScanError {
                    path: "notes/topic/2026-02-02-binary.md".into(),
                    kind: ScanErrorKind::NotUtf8,
                },
                ScanError {
                    path: "notes/topic/2026-02-03-plain.md".into(),
                    kind: ScanErrorKind::Frontmatter(NoteParseError::NoFrontmatter),
                },
            ]
        );
    }

    #[test]
    fn duplicate_stem_across_folders_is_reported() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), "notes/topic/2026-02-01-same.md", DECISION_NOTE);
        write(
            dir.path(),
            "notes/decision/2026-02-01-same.md",
            DECISION_NOTE,
        );
        let index = WikiIndex::scan(dir.path()).expect("scan");
        assert_eq!(index.notes.len(), 2);
        assert_eq!(index.errors.len(), 1);
        assert_eq!(index.errors[0].kind, ScanErrorKind::DuplicateStem);
    }

    #[test]
    fn missing_notes_folder_is_an_empty_index() {
        let dir = tempfile::tempdir().expect("tempdir");
        let index = WikiIndex::scan(dir.path()).expect("scan");
        assert_eq!(index, WikiIndex::default());
    }

    #[test]
    fn scan_error_kind_labels_are_fixed_names() {
        // label 은 항상 고정된 이름만 돌려주고 노트 텍스트는 담지 않는다.
        assert_eq!(ScanErrorKind::Unreadable.label(), "unreadable");
        assert_eq!(ScanErrorKind::NotUtf8.label(), "not_utf8");
        assert_eq!(
            ScanErrorKind::Frontmatter(NoteParseError::NoFrontmatter).label(),
            "frontmatter"
        );
        assert_eq!(ScanErrorKind::SymbolicLink.label(), "symlink");
        assert_eq!(ScanErrorKind::DuplicateStem.label(), "duplicate_stem");
    }
}
