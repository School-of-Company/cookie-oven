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

use anyhow::{Context, Result};
use serde::Serialize;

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
