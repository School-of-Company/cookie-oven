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
//! (`.obsidian`, `.git`) are skipped. Output: one `PASS`/`FAIL` line per note with failure
//! reasons, then `notes= passed= failed= pass_rate=`. `--json` prints the [`Report`] as JSON.
//! Results are not stored.
//!
//! Exit codes:
//! - `0`: every note passed.
//! - `1`: at least one note failed. The caller must not commit the wiki.
//! - `2`: usage, I/O or id-list error.

use std::collections::HashSet;
use std::fmt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Serialize;
use serde_yaml_ng::Value;

/// A parsed `<source>:<external_id>` id.
#[derive(Debug, Clone, PartialEq, Eq)]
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
pub struct IdSet(HashSet<(String, String)>);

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
            set.insert((id.source, id.external_id));
        }
        Ok(Self(set))
    }
}

impl MessageIndex for IdSet {
    fn contains(&self, id: &SourceId) -> Result<bool> {
        Ok(self
            .0
            .contains(&(id.source.clone(), id.external_id.clone())))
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
            Self::UnknownSource { id } => write!(f, "source id {id} not in DB"),
            Self::Unreadable => f.write_str("file is not readable UTF-8 text"),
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
                None => bad.push(Failure::InvalidSourceId { value: s.clone() }),
            },
            other => bad.push(Failure::InvalidSourceId {
                value: serde_yaml_ng::to_string(other)
                    .map(|s| s.trim_end().to_owned())
                    .unwrap_or_else(|_| "<non-string>".to_owned()),
            }),
        }
    }
    if bad.is_empty() { Ok(ids) } else { Err(bad) }
}

/// Checks one note's text. Returns every failure found (empty = pass).
/// A DB error aborts with `Err`; it is not counted as a note failure.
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

    pub fn all_passed(&self) -> bool {
        self.failed == 0
    }
}

/// Lists `.md` files under `dir`, recursively, sorted. Hidden entries (`.obsidian`, `.git`) are
/// skipped.
pub fn note_paths(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d).with_context(|| format!("read dir {}", d.display()))? {
            let entry = entry?;
            if entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            let path = entry.path();
            let kind = entry.file_type()?;
            if kind.is_dir() {
                stack.push(path);
            } else if kind.is_file()
                && path
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("md"))
            {
                out.push(path);
            }
        }
    }
    out.sort();
    Ok(out)
}

/// Verifies every note under `dir`.
pub fn verify_wiki(dir: &Path, index: &impl MessageIndex) -> Result<Report> {
    let mut notes = Vec::new();
    for path in note_paths(dir)? {
        let failures = match std::fs::read_to_string(&path) {
            Ok(text) => verify_note(&text, index)?,
            Err(_) => vec![Failure::Unreadable],
        };
        let rel = path.strip_prefix(dir).unwrap_or(&path);
        notes.push(NoteReport {
            path: rel.to_string_lossy().replace('\\', "/"),
            passed: failures.is_empty(),
            failures,
        });
    }
    Ok(Report::from_notes(notes))
}
