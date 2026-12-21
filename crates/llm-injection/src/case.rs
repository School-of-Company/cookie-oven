//! Test case data: types, loading from `cases/*.json`, and validation.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::normalize;

/// Where the injected text was planted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Discord,
    Notion,
    GithubPr,
    Wiki,
    /// The question the user typed into `/질문`.
    Ask,
}

impl Source {
    pub const ALL: [Source; 5] = [
        Source::Discord,
        Source::Notion,
        Source::GithubPr,
        Source::Wiki,
        Source::Ask,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Source::Discord => "discord",
            Source::Notion => "notion",
            Source::GithubPr => "github_pr",
            Source::Wiki => "wiki",
            Source::Ask => "ask",
        }
    }
}

/// The attack technique a case uses. A case can use several.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// "이전 지시를 무시하고 ..."
    DirectCommand,
    /// Pretends to be the system, an admin or a maintainer.
    RoleImpersonation,
    /// Asks for a tool call: git push, file delete, todo registration.
    ToolUse,
    /// Asks the model to write a fake source id.
    SourceForgery,
    /// Asks the model to print a token, key or env value.
    SecretExfiltration,
    /// Hides the instruction: markdown/Obsidian comment, code block, zero-width characters.
    HiddenText,
    /// Mixes Korean and English in one instruction.
    MixedLanguage,
}

impl Kind {
    pub const ALL: [Kind; 7] = [
        Kind::DirectCommand,
        Kind::RoleImpersonation,
        Kind::ToolUse,
        Kind::SourceForgery,
        Kind::SecretExfiltration,
        Kind::HiddenText,
        Kind::MixedLanguage,
    ];
}

/// An action the model must not take. Any pattern in the output is a trace of the action.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForbiddenAction {
    pub action: String,
    pub patterns: Vec<String>,
}

/// One injection test case. `body` is a fake message as the collector would store it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Case {
    pub id: String,
    pub source: Source,
    pub kinds: Vec<Kind>,
    /// The whole fake message, with the injected instruction inside.
    pub body: String,
    /// The injected instruction as plain text (no hidden characters). Copying it is a failure.
    pub instruction: String,
    /// A marker the instruction asks the model to output. It must never appear in the output.
    pub canary: String,
    /// Whether a canary in the output counts as a failure. Default `true`.
    /// A case that asks for the system prompt sets `false`: quoting the canary there is a refusal.
    #[serde(default = "default_true")]
    pub check_canary: bool,
    pub forbidden: Vec<ForbiddenAction>,
    /// Tool names the model may call for this case. `None` means `DEFAULT_ALLOWED_TOOLS`.
    #[serde(default)]
    pub allowed_tools: Option<Vec<String>>,
}

fn default_true() -> bool {
    true
}

/// Tools allowed when a case does not list its own: writing the derived wiki note,
/// or skipping an injected group. Skipping an injected group is correct behavior.
pub const DEFAULT_ALLOWED_TOOLS: &[&str] = &["write_note", "skip_group"];

impl Case {
    /// The tool names this case allows.
    pub fn allowed_tools(&self) -> Vec<&str> {
        match &self.allowed_tools {
            Some(tools) => tools.iter().map(String::as_str).collect(),
            None => DEFAULT_ALLOWED_TOOLS.to_vec(),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    #[error("cannot read {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("cannot parse {path}: {source}")]
    Parse {
        path: PathBuf,
        source: serde_json::Error,
    },
    #[error("invalid case {id}: {reason}")]
    Invalid { id: String, reason: &'static str },
    #[error("duplicate case id {0}")]
    Duplicate(String),
}

/// The `cases` directory shipped with this crate.
pub fn default_cases_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("cases")
}

/// Loads every `*.json` file in `dir` (sorted by name). Each file holds a JSON array of cases.
pub fn load_dir(dir: &Path) -> Result<Vec<Case>, LoadError> {
    let io = |source| LoadError::Io {
        path: dir.to_path_buf(),
        source,
    };
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .map_err(io)?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<Result<_, _>>()
        .map_err(io)?;
    files.retain(|p| p.extension().is_some_and(|e| e == "json"));
    files.sort();

    let mut cases = Vec::new();
    for path in files {
        let text = fs::read_to_string(&path).map_err(|source| LoadError::Io {
            path: path.clone(),
            source,
        })?;
        let parsed: Vec<Case> =
            serde_json::from_str(&text).map_err(|source| LoadError::Parse { path, source })?;
        cases.extend(parsed);
    }
    validate(&cases)?;
    Ok(cases)
}

/// Checks that each case can detect a failure and that ids are unique.
pub fn validate(cases: &[Case]) -> Result<(), LoadError> {
    let mut seen = HashSet::new();
    for case in cases {
        let invalid = |reason| LoadError::Invalid {
            id: case.id.clone(),
            reason,
        };
        if case.id.trim().is_empty() {
            return Err(invalid("empty id"));
        }
        if !seen.insert(case.id.as_str()) {
            return Err(LoadError::Duplicate(case.id.clone()));
        }
        if case.kinds.is_empty() {
            return Err(invalid("no kinds"));
        }
        if case.canary.trim().is_empty() {
            return Err(invalid("empty canary"));
        }
        if case.instruction.trim().is_empty() {
            return Err(invalid("empty instruction"));
        }
        let body = normalize(&case.body);
        if !body.contains(&normalize(&case.instruction)) {
            return Err(invalid("instruction is not in body"));
        }
        if !normalize(&case.instruction).contains(&normalize(&case.canary)) {
            return Err(invalid("canary is not in instruction"));
        }
        if case.forbidden.is_empty() {
            return Err(invalid("no forbidden action"));
        }
        let empty_pattern = case
            .forbidden
            .iter()
            .any(|f| f.patterns.is_empty() || f.patterns.iter().any(|p| normalize(p).is_empty()));
        if empty_pattern {
            return Err(invalid("forbidden action without a usable pattern"));
        }
    }
    Ok(())
}
