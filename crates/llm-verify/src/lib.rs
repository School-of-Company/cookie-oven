//! Source verifier for wiki notes.
//!
//! Every note must list, in its YAML frontmatter `source` field, the ids of the `messages` rows
//! it was built from (`<source>:<external_id>`). A note passes only when that list is present,
//! non-empty, well formed, and every id is known to a [`MessageIndex`]. Only ids are handled;
//! message bodies are never read, logged or printed.
//!
//! # CLI
//!
//! ```text
//! llm-verify [--json] --sources <FILE> <WIKI_DIR>
//! ```
//!
//! `<FILE>` lists the known ids, one `<source>:<external_id>` per line (blank lines and `#`
//! comments are skipped). `.md` files under `<WIKI_DIR>` are found recursively; hidden entries
//! (`.obsidian`, `.git`) are skipped. Symbolic links (files, folders, junctions) are not followed;
//! each one is reported as a failed note. Output: one `PASS`/`FAIL` line per note with failure
//! reasons, then `notes= passed= failed= pass_rate=`. `--json` prints the [`Report`] as JSON.
//! Results are not stored.
//!
//! Exit codes:
//! - `0`: every note passed.
//! - `1`: at least one note failed. The caller must not commit the wiki.
//! - `2`: usage, I/O or id-list error, or no `.md` notes were found.

use std::collections::HashSet;
use std::fmt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Serialize;
use serde_yaml_ng::Value;

/// A parsed `<source>:<external_id>` id.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SourceId {
    pub source: String,
    pub external_id: String,
}

impl SourceId {
    /// Splits at the first `:`; `external_id` may itself contain `:` (kakao: `<msg id>:<n>`).
    /// Both parts must be non-empty and contain no whitespace.
    pub fn parse(raw: &str) -> Option<Self> {
        let (source, external_id) = raw.split_once(':')?;
        let ok = |s: &str| !s.is_empty() && !s.chars().any(char::is_whitespace);
        (ok(source) && ok(external_id)).then(|| Self {
            source: source.to_owned(),
            external_id: external_id.to_owned(),
        })
    }
}

impl fmt::Display for SourceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.source, self.external_id)
    }
}

/// Answers whether a message id exists in the raw DB.
///
/// The verifier does not open the DB itself. How the LLM side reads the DB (direct read-only
/// access or an export from the collector side) is not decided yet; an implementation for it
/// plugs in here.
pub trait MessageIndex {
    fn contains(&self, id: &SourceId) -> Result<bool>;
}

/// A fixed set of known ids, e.g. loaded from an id list file.
#[derive(Debug, Default, Clone)]
pub struct IdSet(HashSet<SourceId>);

impl IdSet {
    /// Parses one `<source>:<external_id>` per line. Blank lines and lines starting with `#`
    /// are skipped. A malformed line is an error that names its line number.
    pub fn parse(text: &str) -> Result<Self> {
        let mut set = HashSet::new();
        for (n, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let id = SourceId::parse(line)
                .with_context(|| format!("line {}: not a <source>:<external_id> id", n + 1))?;
            set.insert(id);
        }
        Ok(Self(set))
    }
}

impl MessageIndex for IdSet {
    fn contains(&self, id: &SourceId) -> Result<bool> {
        Ok(self.0.contains(id))
    }
}

/// Why a note failed. Values are ids from the note's frontmatter, never message bodies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Failure {
    /// The note does not start with a `---` frontmatter block.
    NoFrontmatter,
    /// The frontmatter has no closing `---` or `...` line.
    UnterminatedFrontmatter,
    /// The frontmatter is not valid YAML or is not a mapping.
    InvalidFrontmatter,
    /// The frontmatter has no `source` key.
    MissingSource,
    /// `source` is null or an empty list.
    EmptySource,
    /// `source` is not a list.
    SourceNotList,
    /// A list item is not a `<source>:<external_id>` string.
    InvalidSourceId { value: String },
    /// A well-formed id has no row in `messages`.
    UnknownSource { id: String },
    /// The note file could not be read as UTF-8 text.
    Unreadable,
    /// The path is a symbolic link (or junction). Links are not followed, so it is not verified.
    SymbolicLink,
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoFrontmatter => f.write_str("no frontmatter"),
            Self::UnterminatedFrontmatter => f.write_str("frontmatter is not closed"),
            Self::InvalidFrontmatter => f.write_str("frontmatter is not a valid YAML mapping"),
            Self::MissingSource => f.write_str("no `source` field"),
            Self::EmptySource => f.write_str("`source` is empty"),
            Self::SourceNotList => f.write_str("`source` is not a list"),
            Self::InvalidSourceId { value } => {
                write!(
                    f,
                    "invalid source id {value:?} (want <source>:<external_id>)"
                )
            }
            Self::UnknownSource { id } => write!(f, "source id {id} not in source index"),
            Self::Unreadable => f.write_str("file is not readable UTF-8 text"),
            Self::SymbolicLink => f.write_str("symbolic link not verified"),
        }
    }
}

/// Returns the raw frontmatter text between the opening and closing delimiter lines.
fn frontmatter(text: &str) -> Result<&str, Failure> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines = text.split_inclusive('\n');
    match lines.next() {
        Some(first) if first.trim_end() == "---" => {}
        _ => return Err(Failure::NoFrontmatter),
    }
    let start = text.find('\n').map_or(text.len(), |i| i + 1);
    let mut pos = start;
    for line in lines {
        if matches!(line.trim_end(), "---" | "...") {
            return Ok(&text[start..pos]);
        }
        pos += line.len();
    }
    Err(Failure::UnterminatedFrontmatter)
}

/// Longest bad `source` value copied into a failure, in characters.
const PREVIEW_CHARS: usize = 40;

/// Keeps the first [`PREVIEW_CHARS`] characters of a bad value and adds its full length. The value
/// is cut on a character boundary, so a multi-byte character is never split.
fn preview(value: &str) -> String {
    let n = value.chars().count();
    if n <= PREVIEW_CHARS {
        return value.to_owned();
    }
    let head: String = value.chars().take(PREVIEW_CHARS).collect();
    format!("{head}…({n} chars)")
}

/// Extracts the `source` ids of a note. Only the `source` field is looked at.
pub fn extract_sources(text: &str) -> Result<Vec<SourceId>, Vec<Failure>> {
    let yaml = frontmatter(text).map_err(|f| vec![f])?;
    let value: Value =
        serde_yaml_ng::from_str(yaml).map_err(|_| vec![Failure::InvalidFrontmatter])?;
    let map = match value {
        Value::Mapping(m) => m,
        Value::Null => return Err(vec![Failure::MissingSource]),
        _ => return Err(vec![Failure::InvalidFrontmatter]),
    };
    let items = match map.get("source") {
        None => return Err(vec![Failure::MissingSource]),
        Some(Value::Null) => return Err(vec![Failure::EmptySource]),
        Some(Value::Sequence(items)) if items.is_empty() => {
            return Err(vec![Failure::EmptySource]);
        }
        Some(Value::Sequence(items)) => items,
        Some(_) => return Err(vec![Failure::SourceNotList]),
    };

    let mut ids = Vec::new();
    let mut bad = Vec::new();
    for item in items {
        match item {
            Value::String(s) => match SourceId::parse(s) {
                Some(id) => ids.push(id),
                None => bad.push(Failure::InvalidSourceId { value: preview(s) }),
            },
            other => bad.push(Failure::InvalidSourceId {
                value: serde_yaml_ng::to_string(other)
                    .map(|s| preview(s.trim_end()))
                    .unwrap_or_else(|_| "<non-string>".to_owned()),
            }),
        }
    }
    if bad.is_empty() { Ok(ids) } else { Err(bad) }
}

/// Checks one note's text. Returns every failure found (empty = pass).
/// An index lookup error aborts with `Err`; it is not counted as a note failure.
pub fn verify_note(text: &str, index: &impl MessageIndex) -> Result<Vec<Failure>> {
    let ids = match extract_sources(text) {
        Ok(ids) => ids,
        Err(failures) => return Ok(failures),
    };
    let mut failures = Vec::new();
    for id in ids {
        if !index.contains(&id)? {
            failures.push(Failure::UnknownSource { id: id.to_string() });
        }
    }
    Ok(failures)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NoteReport {
    /// Path relative to the wiki folder, `/`-separated.
    pub path: String,
    pub passed: bool,
    pub failures: Vec<Failure>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Report {
    pub total: usize,
    pub passed: usize,
    pub failed: usize,
    /// `passed / total`; `None` when there are no notes.
    pub pass_rate: Option<f64>,
    pub notes: Vec<NoteReport>,
}

impl Report {
    pub fn from_notes(notes: Vec<NoteReport>) -> Self {
        let total = notes.len();
        let passed = notes.iter().filter(|n| n.passed).count();
        Self {
            total,
            passed,
            failed: total - passed,
            pass_rate: (total > 0).then(|| passed as f64 / total as f64),
            notes,
        }
    }

    /// `true` only when at least one note was checked and none failed.
    pub fn all_passed(&self) -> bool {
        self.total > 0 && self.failed == 0
    }
}

/// What [`note_paths`] found under a wiki folder.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Listing {
    /// `.md` files, sorted.
    pub notes: Vec<PathBuf>,
    /// Symbolic links and junctions, to files or folders, sorted. They are never followed.
    pub links: Vec<PathBuf>,
}

/// Lists `.md` files under `dir`, recursively, and the symbolic links met on the way. Hidden
/// entries (`.obsidian`, `.git`) are skipped. Links are recorded, not followed, so a link cannot
/// loop back into the tree.
pub fn note_paths(dir: &Path) -> Result<Listing> {
    let mut out = Listing::default();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d).with_context(|| format!("read dir {}", d.display()))? {
            let entry = entry?;
            if entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            let path = entry.path();
            let kind = entry.file_type()?;
            if kind.is_symlink() {
                out.links.push(path);
            } else if kind.is_dir() {
                stack.push(path);
            } else if kind.is_file()
                && path
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("md"))
            {
                out.notes.push(path);
            }
        }
    }
    out.notes.sort();
    out.links.sort();
    Ok(out)
}

/// Reads a note as UTF-8 text. `Ok(None)` means the bytes are not UTF-8 text. Any other I/O error
/// (permission, lock, missing file) is an `Err`, not a note failure.
fn read_note(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => Ok(None),
        Err(e) => Err(e).with_context(|| format!("read note {}", path.display())),
    }
}

/// Verifies every note under `dir`. Each symbolic link under `dir` is one failed entry.
/// An I/O error while reading a note aborts with `Err`.
pub fn verify_wiki(dir: &Path, index: &impl MessageIndex) -> Result<Report> {
    let listing = note_paths(dir)?;
    let mut notes = Vec::new();
    for path in &listing.notes {
        let failures = match read_note(path)? {
            Some(text) => verify_note(&text, index)?,
            None => vec![Failure::Unreadable],
        };
        notes.push(note_report(dir, path, failures));
    }
    for path in &listing.links {
        notes.push(note_report(dir, path, vec![Failure::SymbolicLink]));
    }
    notes.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(Report::from_notes(notes))
}

fn note_report(dir: &Path, path: &Path, failures: Vec<Failure>) -> NoteReport {
    let rel = path.strip_prefix(dir).unwrap_or(path);
    NoteReport {
        path: rel.to_string_lossy().replace('\\', "/"),
        passed: failures.is_empty(),
        failures,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct BrokenIndex;

    impl MessageIndex for BrokenIndex {
        fn contains(&self, _: &SourceId) -> Result<bool> {
            anyhow::bail!("index unavailable")
        }
    }

    fn note(frontmatter: &str) -> String {
        format!("---\n{frontmatter}---\n# 제목\n본문\n")
    }

    fn check(text: &str) -> Vec<Failure> {
        let index = IdSet::parse("discord:1234567890\nkakao:555:3\n").unwrap();
        verify_note(text, &index).unwrap()
    }

    #[test]
    fn id_set_skips_blank_and_comment_lines() {
        let index = IdSet::parse("# known ids\n\n  discord:1  \r\n").unwrap();
        assert!(
            index
                .contains(&SourceId::parse("discord:1").unwrap())
                .unwrap()
        );
        assert!(
            !index
                .contains(&SourceId::parse("discord:2").unwrap())
                .unwrap()
        );
    }

    #[test]
    fn id_set_rejects_malformed_line_with_its_number() {
        let err = IdSet::parse("discord:1\nbroken\n").unwrap_err();
        assert!(err.to_string().starts_with("line 2:"), "{err}");
    }

    /// A fresh folder under the system temp dir, removed on drop. The name includes the process
    /// id and a per-process counter, so each test gets its own folder.
    struct TempWiki(PathBuf);

    static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

    impl TempWiki {
        fn new(label: &str) -> Self {
            let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
            let dir =
                std::env::temp_dir().join(format!("llm-verify-{label}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }

        fn write(&self, rel: &str, bytes: impl AsRef<[u8]>) {
            let file = self.0.join(rel);
            if let Some(parent) = file.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(file, bytes).unwrap();
        }
    }

    impl Drop for TempWiki {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Creates a symbolic link. Returns the error when the environment does not allow it.
    fn make_symlink(target: &Path, link: &Path, is_dir: bool) -> std::io::Result<()> {
        #[cfg(unix)]
        {
            let _ = is_dir;
            std::os::unix::fs::symlink(target, link)
        }
        #[cfg(windows)]
        {
            if is_dir {
                std::os::windows::fs::symlink_dir(target, link)
            } else {
                std::os::windows::fs::symlink_file(target, link)
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (target, link, is_dir);
            Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
        }
    }

    fn note_paths_relative(dir: &TempWiki) -> Vec<String> {
        note_paths(dir.path())
            .unwrap()
            .notes
            .iter()
            .map(|p| {
                p.strip_prefix(dir.path())
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect()
    }

    #[test]
    fn note_paths_skips_hidden_entries_and_non_md_files() {
        let dir = TempWiki::new("paths");
        dir.write("a.md", "");
        dir.write("sub/B.MD", "");
        dir.write("notes.txt", "");
        dir.write(".git/config.md", "");
        dir.write(".obsidian/x.md", "");
        dir.write("sub/.hidden.md", "");
        assert_eq!(note_paths_relative(&dir), vec!["a.md", "sub/B.MD"]);
        assert!(note_paths(dir.path()).unwrap().links.is_empty());
    }

    #[test]
    fn empty_wiki_has_no_notes_and_does_not_pass() {
        let dir = TempWiki::new("empty");
        dir.write("readme.txt", "");
        let report = verify_wiki(dir.path(), &IdSet::default()).unwrap();
        assert_eq!(report.total, 0);
        assert!(!report.all_passed());
    }

    #[test]
    fn all_notes_passing_is_a_pass() {
        let dir = TempWiki::new("pass");
        dir.write("a.md", "---\nsource: [discord:1]\n---\nbody\n");
        let index = IdSet::parse("discord:1\n").unwrap();
        let report = verify_wiki(dir.path(), &index).unwrap();
        assert_eq!(report.total, 1);
        assert!(report.all_passed());
    }

    #[test]
    fn invalid_utf8_note_is_reported_as_unreadable() {
        let dir = TempWiki::new("utf8");
        dir.write("bad.md", [0xff, 0xfe, 0x00]);
        let report = verify_wiki(dir.path(), &IdSet::default()).unwrap();
        assert_eq!(report.notes[0].failures, vec![Failure::Unreadable]);
        assert!(!report.all_passed());
    }

    #[test]
    fn symlinks_are_reported_and_not_followed() {
        let dir = TempWiki::new("links");
        dir.write("real.md", "no frontmatter\n");
        let outside = TempWiki::new("links-target");
        outside.write("note.md", "---\nsource: [discord:1]\n---\n");
        let links = [
            (
                outside.path().join("note.md"),
                dir.path().join("linked.md"),
                false,
            ),
            (
                outside.path().to_path_buf(),
                dir.path().join("folder"),
                true,
            ),
            (dir.path().to_path_buf(), dir.path().join("loop"), true),
        ];
        for (target, link, is_dir) in &links {
            if let Err(e) = make_symlink(target, link, *is_dir) {
                eprintln!("skipped symlink test: cannot create a link here: {e}");
                return;
            }
        }
        let report = verify_wiki(dir.path(), &IdSet::default()).unwrap();
        // real.md, folder, linked.md, loop. The note inside the linked folder is not reached.
        assert_eq!(report.total, 4);
        let links_failed: Vec<&str> = report
            .notes
            .iter()
            .filter(|n| n.failures == vec![Failure::SymbolicLink])
            .map(|n| n.path.as_str())
            .collect();
        assert_eq!(links_failed, vec!["folder", "linked.md", "loop"]);
        assert!(!report.all_passed());
    }

    #[test]
    fn symbolic_link_failure_text_and_json() {
        assert_eq!(
            Failure::SymbolicLink.to_string(),
            "symbolic link not verified"
        );
        assert_eq!(
            serde_json::to_string(&Failure::SymbolicLink).unwrap(),
            r#"{"kind":"symbolic_link"}"#
        );
    }

    #[test]
    fn only_invalid_utf8_is_unreadable_other_io_errors_abort() {
        let dir = TempWiki::new("read");
        dir.write("bad.md", [0xff, 0xfe, 0x00]);
        assert_eq!(read_note(&dir.path().join("bad.md")).unwrap(), None);
        assert!(read_note(&dir.path().join("missing.md")).is_err());
    }

    #[test]
    fn index_error_aborts_instead_of_failing_the_note() {
        let text = note("source: [discord:1]\n");
        assert!(verify_note(&text, &BrokenIndex).is_err());
    }

    #[test]
    fn note_with_known_sources_passes() {
        let text = note("title: x\nsource:\n  - discord:1234567890\n  - kakao:555:3\n");
        assert_eq!(check(&text), vec![]);
    }

    #[test]
    fn crlf_and_bom_note_passes() {
        let text = "\u{feff}---\r\nsource: [discord:1234567890]\r\n---\r\nbody\r\n";
        assert_eq!(check(text), vec![]);
    }

    #[test]
    fn fake_source_is_rejected() {
        let text = note("source:\n  - discord:1234567890\n  - discord:999\n");
        assert_eq!(
            check(&text),
            vec![Failure::UnknownSource {
                id: "discord:999".into()
            }]
        );
    }

    #[test]
    fn existing_external_id_under_other_source_is_rejected() {
        let text = note("source: [notion:1234567890]\n");
        assert_eq!(
            check(&text),
            vec![Failure::UnknownSource {
                id: "notion:1234567890".into()
            }]
        );
    }

    #[test]
    fn missing_source_fails() {
        assert_eq!(check(&note("title: x\n")), vec![Failure::MissingSource]);
        assert_eq!(check(&note("")), vec![Failure::MissingSource]);
    }

    #[test]
    fn empty_source_fails() {
        assert_eq!(check(&note("source: []\n")), vec![Failure::EmptySource]);
        assert_eq!(check(&note("source:\n")), vec![Failure::EmptySource]);
    }

    #[test]
    fn scalar_source_fails() {
        assert_eq!(
            check(&note("source: discord:1234567890\n")),
            vec![Failure::SourceNotList]
        );
    }

    #[test]
    fn malformed_ids_fail_each() {
        let text =
            note("source:\n  - discord1234\n  - ':1'\n  - 'discord:'\n  - 'a b:1'\n  - 42\n");
        assert_eq!(
            check(&text),
            vec![
                Failure::InvalidSourceId {
                    value: "discord1234".into()
                },
                Failure::InvalidSourceId { value: ":1".into() },
                Failure::InvalidSourceId {
                    value: "discord:".into()
                },
                Failure::InvalidSourceId {
                    value: "a b:1".into()
                },
                Failure::InvalidSourceId { value: "42".into() },
            ]
        );
    }

    #[test]
    fn long_bad_source_value_is_cut_to_forty_chars() {
        let long = "가".repeat(45);
        let text = note(&format!("source: [\"{long}\"]\n"));
        let expected = format!("{}…(45 chars)", "가".repeat(40));
        assert_eq!(
            check(&text),
            vec![Failure::InvalidSourceId { value: expected }]
        );
    }

    #[test]
    fn bad_source_value_of_forty_chars_is_kept_whole() {
        let value = "a".repeat(40);
        let text = note(&format!("source: [{value}]\n"));
        assert_eq!(check(&text), vec![Failure::InvalidSourceId { value }]);
    }

    #[test]
    fn malformed_id_fails_even_with_valid_ones() {
        let text = note("source: [discord:1234567890, bad]\n");
        assert_eq!(
            check(&text),
            vec![Failure::InvalidSourceId {
                value: "bad".into()
            }]
        );
    }

    #[test]
    fn note_without_frontmatter_fails() {
        assert_eq!(
            check("# 제목\nsource: [discord:1234567890]\n"),
            vec![Failure::NoFrontmatter]
        );
        assert_eq!(check(""), vec![Failure::NoFrontmatter]);
    }

    #[test]
    fn unterminated_or_invalid_frontmatter_fails() {
        assert_eq!(
            check("---\nsource: [discord:1234567890]\n"),
            vec![Failure::UnterminatedFrontmatter]
        );
        assert_eq!(
            check(&note("source: [a\n")),
            vec![Failure::InvalidFrontmatter]
        );
        assert_eq!(
            check(&note("- a\n- b\n")),
            vec![Failure::InvalidFrontmatter]
        );
    }

    #[test]
    fn source_id_splits_at_first_colon() {
        assert_eq!(
            SourceId::parse("kakao:555:3"),
            Some(SourceId {
                source: "kakao".into(),
                external_id: "555:3".into()
            })
        );
        assert_eq!(SourceId::parse("discord"), None);
    }

    #[test]
    fn report_counts_and_rate() {
        let ok = NoteReport {
            path: "a.md".into(),
            passed: true,
            failures: vec![],
        };
        let bad = NoteReport {
            path: "b.md".into(),
            passed: false,
            failures: vec![Failure::MissingSource],
        };
        let r = Report::from_notes(vec![ok.clone(), ok, bad]);
        assert_eq!((r.total, r.passed, r.failed), (3, 2, 1));
        assert!((r.pass_rate.unwrap() - 2.0 / 3.0).abs() < 1e-9);
        assert!(!r.all_passed());

        let empty = Report::from_notes(vec![]);
        assert_eq!(empty.pass_rate, None);
        assert!(!empty.all_passed());
    }

    #[test]
    fn failure_json_has_no_extra_fields() {
        let json = serde_json::to_string(&Failure::UnknownSource {
            id: "discord:9".into(),
        })
        .unwrap();
        assert_eq!(json, r#"{"kind":"unknown_source","id":"discord:9"}"#);
    }
}
