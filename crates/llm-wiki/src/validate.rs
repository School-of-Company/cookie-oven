//! Checks one note against the wiki note rules (`CLAUDE.md`, section 11 checklist).
//!
//! Implemented checks: 1, 2, 3, 4, 5, 6, 7, 9, 10, 11, 12, 13.
//! Not implemented yet: check 8.
//!
//! Check 13 is not in `CLAUDE.md` section 11. It covers a proposal that rewrites a note already in
//! the wiki (same path). See [`check_rewrite`].
//!
//! Messages name keys, item numbers, line numbers and value kinds only. They never carry note
//! text, so they are safe to log.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use llm_verify::{MessageIndex, SourceId};
use serde_yaml_ng::{Mapping, Value};

use crate::action_items::RemoveReason;
use crate::index::StemMap;
use crate::note::{ParsedNote, parse_note};

/// Frontmatter keys every note has (`CLAUDE.md` section 2).
const COMMON_KEYS: [&str; 14] = [
    "title",
    "type",
    "status",
    "source",
    "code_paths",
    "tags",
    "visibility",
    "hub_task_key",
    "supersedes",
    "superseded_by",
    "owner",
    "due",
    "created",
    "updated",
];

/// Frontmatter keys that only `type: meeting` notes have (`CLAUDE.md` section 2).
const MEETING_KEYS: [&str; 4] = ["meeting_date", "attendees", "absent", "action_items"];

const NOTE_TYPES: [&str; 3] = ["decision", "meeting", "topic"];
const STATUSES: [&str; 3] = ["draft", "active", "superseded"];
const VISIBILITIES: [&str; 2] = ["team", "restricted"];

const TYPE_MEETING: &str = "meeting";
const STATUS_SUPERSEDED: &str = "superseded";
const TITLE_MAX_CHARS: usize = 120;
const SLUG_MAX_CHARS: usize = 60;
const MENTION_MAX_CHARS: usize = 30;

/// Required `##` headings in order (`CLAUDE.md` section 10).
const DECISION_HEADINGS: &[&str] = &["결정", "배경", "근거", "영향", "관련 노트"];
const MEETING_HEADINGS: &[&str] = &["요약", "결정", "액션 아이템", "미해결 질문", "관련 노트"];
const TOPIC_HEADINGS: &[&str] = &["요약", "내용", "관련 노트"];

const MENTION_BAD_FORMAT: &str = "does not match the owner/due format";
const MENTION_TOO_LONG: &str = "has an expression over 30 characters";

/// One failed rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Violation {
    /// Checklist number in `CLAUDE.md` section 11.
    pub check: u8,
    /// What failed. Names keys, item numbers, line numbers or value kinds. Never note text.
    pub message: String,
}

/// What a note is checked against.
pub struct ValidationContext<'a> {
    /// Source ids the note may cite: the batch's ids plus ids the wiki already cites.
    pub allowed_sources: &'a dyn MessageIndex,
    /// File stems already in the wiki, with their paths.
    pub existing_stems: &'a StemMap,
    /// File stems written in the same batch, with their paths.
    pub batch_stems: &'a StemMap,
    /// Facts of the notes already in the wiki (and written earlier in the run), by file stem.
    pub existing_facts: &'a FactMap,
    /// Facts of the notes proposed in the same response, by file stem.
    pub batch_facts: &'a FactMap,
    /// Notes already in the wiki whose full text the prompt showed, by path. Only these may be
    /// rewritten (check 13).
    pub updatable_notes: &'a ExistingNotes,
    /// Paths of the notes already in the wiki. A proposal to one of these paths is a rewrite (check 13).
    pub wiki_paths: &'a BTreeSet<String>,
    /// Source ids deleted in this batch. A rewrite may drop these (check 13). A note may not cite
    /// them (check 4).
    pub deleted_sources: &'a HashSet<SourceId>,
    /// Paths that notes written earlier in this same run took. A later proposal to one of them is
    /// refused (check 1): it would replace that note without its content.
    pub earlier_paths: &'a BTreeSet<String>,
}

/// What check 13 keeps from a note already in the wiki.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExistingNote {
    /// Well-formed ids of the `source` list, in order.
    pub sources: Vec<SourceId>,
    /// The `status` value. Empty when missing.
    pub status: String,
    /// The `created` value. `Value::Null` when missing.
    pub created: Value,
    /// The `type` value. `Value::Null` when missing.
    pub note_type: Value,
    /// The `supersedes` value. `Value::Null` when missing.
    pub supersedes: Value,
    /// The `superseded_by` value. `Value::Null` when missing.
    pub superseded_by: Value,
}

/// Existing notes by path (`notes/<type>/<file>.md`).
pub type ExistingNotes = BTreeMap<String, ExistingNote>;

/// The check 13 facts of one note's text. `None` when its frontmatter cannot be split.
pub fn existing_note_of(text: &str) -> Option<ExistingNote> {
    let parsed = parse_note(text).ok()?;
    let fm = &parsed.frontmatter;
    let value = |key: &str| fm.get(key).cloned().unwrap_or(Value::Null);
    Some(ExistingNote {
        sources: frontmatter_source_ids(fm),
        status: fm
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        created: value("created"),
        note_type: value("type"),
        supersedes: value("supersedes"),
        superseded_by: value("superseded_by"),
    })
}

/// What check 6 needs to know about one note.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteFacts {
    /// The frontmatter `type` value. Empty when missing.
    pub note_type: String,
    /// The frontmatter `status` value. Empty when missing.
    pub status: String,
    /// File stems named in `supersedes`.
    pub supersedes: Vec<String>,
    /// File stem named in `superseded_by`, if any.
    pub superseded_by: Option<String>,
}

/// File stem to the facts of that note.
pub type FactMap = BTreeMap<String, NoteFacts>;

/// Facts of one note's text. `None` when its frontmatter cannot be split.
pub fn facts_of(text: &str) -> Option<NoteFacts> {
    let parsed = parse_note(text).ok()?;
    let fm = &parsed.frontmatter;
    Some(NoteFacts {
        note_type: fm
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        status: fm
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        supersedes: fm
            .get("supersedes")
            .and_then(list_items)
            .unwrap_or_default()
            .into_iter()
            .filter_map(link_stem)
            .collect(),
        superseded_by: fm.get("superseded_by").and_then(link_stem),
    })
}

/// The file stem named by a `[[file name]]` value. `None` for other values.
fn link_stem(value: &Value) -> Option<String> {
    value.as_str().and_then(wikilink_target).map(str::to_owned)
}

/// The file stem of a `notes/<type>/<file>.md` path.
fn stem_of_rel(rel_path: &str) -> &str {
    rel_path
        .rsplit('/')
        .next()
        .unwrap_or("")
        .strip_suffix(".md")
        .unwrap_or("")
}

fn violation(check: u8, message: impl Into<String>) -> Violation {
    Violation {
        check,
        message: message.into(),
    }
}

/// Checks a note at `rel_path` (relative to the wiki folder, `/`-separated).
///
/// Returns every violation found. An empty list means the note passes the implemented checks.
pub fn validate_note(rel_path: &str, text: &str, ctx: &ValidationContext<'_>) -> Vec<Violation> {
    // TODO(check 8): imperative sentences and person names outside the allowed fields are not
    // implemented in this step.
    let mut out = Vec::new();
    let folder = check_path(rel_path, ctx, &mut out);
    let parsed = match parse_note(text) {
        Ok(parsed) => parsed,
        Err(err) => {
            out.push(violation(2, format!("frontmatter: {err}")));
            return out;
        }
    };
    let fm = &parsed.frontmatter;
    let note_type = fm.get("type").and_then(Value::as_str);
    check_keys(fm, note_type, &mut out);
    if let (Some(folder), Some(note_type)) = (folder.as_deref(), note_type)
        && folder != note_type
    {
        out.push(violation(1, "folder name differs from frontmatter `type`"));
    }
    check_values(fm, &mut out);
    check_sources(fm, ctx, &mut out);
    check_rewrite(rel_path, fm, ctx, &mut out);
    check_supersession(fm, stem_of_rel(rel_path), note_type, ctx, &mut out);
    check_owner_and_due(fm, &mut out);
    check_body(&parsed, note_type, ctx, &mut out);
    out
}

/// Check 1 for the path and file name. Returns the folder name when the path has the right shape.
fn check_path(
    rel_path: &str,
    ctx: &ValidationContext<'_>,
    out: &mut Vec<Violation>,
) -> Option<String> {
    let parts: Vec<&str> = rel_path.split('/').collect();
    let [root, folder, file] = parts.as_slice() else {
        out.push(violation(1, "path is not notes/<type>/<file>.md"));
        return None;
    };
    if *root != "notes" || folder.is_empty() || rel_path.contains('\\') {
        out.push(violation(1, "path is not notes/<type>/<file>.md"));
        return None;
    }
    let Some(stem) = file.strip_suffix(".md") else {
        out.push(violation(1, "file name does not end with .md"));
        return None;
    };
    if ctx.earlier_paths.contains(rel_path) {
        out.push(violation(
            1,
            "path is already used by a note written earlier in this run",
        ));
    }
    // An update of a note already in the wiki keeps its path, even when Windows could not create
    // it. Check 13 still applies to such an update.
    let is_update = ctx.wiki_paths.contains(rel_path);
    if !is_update && (windows_unsafe_name(folder) || windows_unsafe_name(file)) {
        out.push(violation(1, "path has a name that Windows does not allow"));
    }
    // A case-only difference clashes with a note in the wiki, a note earlier in this run, or a
    // note in this proposal. On a case-insensitive file system they are the same file.
    let differs_in_case_only =
        |other: &str| other != rel_path && other.eq_ignore_ascii_case(rel_path);
    let clashes = ctx
        .wiki_paths
        .iter()
        .any(|other| differs_in_case_only(other))
        || ctx
            .earlier_paths
            .iter()
            .any(|other| differs_in_case_only(other))
        || ctx
            .batch_stems
            .values()
            .any(|other| differs_in_case_only(other));
    if clashes {
        out.push(violation(
            1,
            "path differs from a note in the wiki, this run or this batch only in letter case",
        ));
    }
    check_stem_format(stem, out);
    for (label, map) in [
        ("the wiki", ctx.existing_stems),
        ("this batch", ctx.batch_stems),
    ] {
        if map.get(stem).is_some_and(|other| other != rel_path) {
            out.push(violation(
                1,
                format!("file name is already used in {label}"),
            ));
        }
    }
    Some((*folder).to_owned())
}

/// Device names that Windows reserves. They are refused with or without an extension.
const WINDOWS_RESERVED: [&str; 22] = [
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
    "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];

/// True for a folder or file name that Windows does not allow: a reserved device name before the
/// first dot (case ignored), or a name that ends in a dot or a space. Pure.
pub(crate) fn windows_unsafe_name(name: &str) -> bool {
    let base = name.split('.').next().unwrap_or("").to_ascii_lowercase();
    WINDOWS_RESERVED.contains(&base.as_str()) || name.ends_with('.') || name.ends_with(' ')
}

/// Check 1 for the file name shape: `YYYY-MM-DD-<slug>`, slug of lowercase ASCII, digits and `-`.
fn check_stem_format(stem: &str, out: &mut Vec<Violation>) {
    let date_ok =
        stem.get(..10).is_some_and(|d| parse_date(d).is_some()) && stem.get(10..11) == Some("-");
    if !date_ok {
        out.push(violation(1, "file name does not start with YYYY-MM-DD-"));
    }
    let slug = stem.get(11..).unwrap_or("");
    let slug_ok = !slug.is_empty()
        && slug.chars().count() <= SLUG_MAX_CHARS
        && slug
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if !slug_ok {
        out.push(violation(
            1,
            "slug must be lowercase ASCII letters, digits or '-', 60 characters or less",
        ));
    }
}

/// Check 2 and check 12: the set of keys.
fn check_keys(fm: &Mapping, note_type: Option<&str>, out: &mut Vec<Violation>) {
    let is_meeting = note_type == Some(TYPE_MEETING);
    for (key, _) in fm {
        let Some(key) = key.as_str() else {
            out.push(violation(2, "frontmatter key is not a string"));
            continue;
        };
        if MEETING_KEYS.contains(&key) {
            if !is_meeting {
                out.push(violation(
                    12,
                    format!("meeting-only key `{key}` in a note that is not a meeting"),
                ));
            }
        } else if !COMMON_KEYS.contains(&key) {
            out.push(violation(2, format!("unknown key `{key}`")));
        }
    }
    for key in COMMON_KEYS {
        if !fm.contains_key(key) {
            out.push(violation(2, format!("missing key `{key}`")));
        }
    }
    if is_meeting {
        for key in MEETING_KEYS {
            if !fm.contains_key(key) {
                out.push(violation(2, format!("missing meeting key `{key}`")));
            }
        }
    }
}

/// Check 3: allowed values, date formats and shapes of the other fields.
fn check_values(fm: &Mapping, out: &mut Vec<Violation>) {
    if let Some(value) = fm.get("title") {
        let ok = value.as_str().is_some_and(|t| {
            !t.is_empty() && !t.contains('\n') && t.chars().count() <= TITLE_MAX_CHARS
        });
        if !ok {
            out.push(violation(
                3,
                "`title` must be one line of 1 to 120 characters",
            ));
        }
    }
    enum_field(fm, "type", &NOTE_TYPES, out);
    enum_field(fm, "status", &STATUSES, out);
    enum_field(fm, "visibility", &VISIBILITIES, out);

    let created = date_field(fm, "created", out);
    let updated = date_field(fm, "updated", out);
    if let (Some(created), Some(updated)) = (created, updated)
        && updated < created
    {
        out.push(violation(3, "`updated` is earlier than `created`"));
    }
    if fm.get("meeting_date").is_some_and(|v| !v.is_null()) {
        date_field(fm, "meeting_date", out);
    }

    if let Some(value) = fm.get("tags") {
        match list_items(value) {
            None => out.push(violation(3, "`tags` is not a list")),
            Some(items) => {
                for (i, item) in items.iter().enumerate() {
                    if !item.as_str().is_some_and(is_tag) {
                        out.push(violation(3, format!("`tags` item {} is not a tag", i + 1)));
                    }
                }
            }
        }
    }
    if let Some(value) = fm.get("code_paths") {
        match list_items(value) {
            None => out.push(violation(3, "`code_paths` is not a list")),
            Some(items) => {
                for (i, item) in items.iter().enumerate() {
                    if !item.as_str().is_some_and(|p| !bad_code_path(p)) {
                        out.push(violation(
                            3,
                            format!("`code_paths` item {} is not a relative path", i + 1),
                        ));
                    }
                }
            }
        }
    }
    for key in ["attendees", "absent"] {
        if let Some(value) = fm.get(key) {
            match list_items(value) {
                None => out.push(violation(3, format!("`{key}` is not a list"))),
                Some(items) => {
                    if items.iter().any(|item| item.as_str().is_none()) {
                        out.push(violation(
                            3,
                            format!("`{key}` has an item that is not a string"),
                        ));
                    }
                }
            }
        }
    }
}

fn enum_field(fm: &Mapping, key: &str, allowed: &[&str], out: &mut Vec<Violation>) {
    if let Some(value) = fm.get(key)
        && !value.as_str().is_some_and(|s| allowed.contains(&s))
    {
        out.push(violation(3, format!("`{key}` is not an allowed value")));
    }
}

/// Parses a date field. Pushes a check 3 violation when it is present but not `YYYY-MM-DD`.
fn date_field(fm: &Mapping, key: &str, out: &mut Vec<Violation>) -> Option<(u32, u32, u32)> {
    let value = fm.get(key)?;
    let parsed = value.as_str().and_then(parse_date);
    if parsed.is_none() {
        out.push(violation(
            3,
            format!("`{key}` is not a valid YYYY-MM-DD date"),
        ));
    }
    parsed
}

/// Check 4: `source` is a non-empty list of `<source>:<external_id>` ids, with no duplicates,
/// and every id is allowed.
fn check_sources(fm: &Mapping, ctx: &ValidationContext<'_>, out: &mut Vec<Violation>) {
    let Some(value) = fm.get("source") else {
        return;
    };
    let Some(items) = list_items(value) else {
        out.push(violation(4, "`source` is not a list"));
        return;
    };
    if items.is_empty() {
        out.push(violation(4, "`source` is empty"));
        return;
    }
    let mut seen = HashSet::new();
    for (i, item) in items.iter().enumerate() {
        let n = i + 1;
        let Some(id) = item.as_str().and_then(SourceId::parse) else {
            out.push(violation(
                4,
                format!("`source` item {n} is not <source>:<external_id>"),
            ));
            continue;
        };
        if !seen.insert(id.clone()) {
            out.push(violation(4, format!("`source` item {n} is a duplicate")));
            continue;
        }
        // A source deleted in this batch is refused even when it is known: its message is gone.
        if ctx.deleted_sources.contains(&id) {
            out.push(violation(
                4,
                format!("`source` item {n} is a deleted source"),
            ));
            continue;
        }
        match ctx.allowed_sources.contains(&id) {
            Ok(true) => {}
            Ok(false) => out.push(violation(
                4,
                format!("`source` item {n} is not an allowed source id"),
            )),
            Err(_) => out.push(violation(
                4,
                format!("`source` item {n} could not be looked up"),
            )),
        }
    }
}

/// Check 13: a proposal at the path of a note already in the wiki rewrites that note.
///
/// - The note must be one whose full text the prompt showed. Otherwise the rewrite is rejected.
/// - `source` must keep every id the note had, except ids deleted in this batch.
/// - `created`, `type`, `supersedes` and `superseded_by` must not change.
/// - `status` may change only from `draft` to `active`. Superseding is done by the code, not by a
///   rewrite, so every other status change is rejected.
///
/// A path that is not in the wiki is a new note. This check leaves it alone.
/// Messages name the path, keys and ids only, never note text or status values.
fn check_rewrite(
    rel_path: &str,
    fm: &Mapping,
    ctx: &ValidationContext<'_>,
    out: &mut Vec<Violation>,
) {
    if !ctx.wiki_paths.contains(rel_path) {
        return;
    }
    let Some(old) = ctx.updatable_notes.get(rel_path) else {
        out.push(violation(
            13,
            format!("{rel_path} was not shown in full, so it cannot be rewritten"),
        ));
        return;
    };
    let new_ids = frontmatter_source_ids(fm);
    for id in &old.sources {
        if !ctx.deleted_sources.contains(id) && !new_ids.contains(id) {
            out.push(violation(
                13,
                format!("`source` drops `{id}`, which was not deleted in this batch"),
            ));
        }
    }
    let null = Value::Null;
    let kept = [
        ("created", &old.created),
        ("type", &old.note_type),
        ("supersedes", &old.supersedes),
        ("superseded_by", &old.superseded_by),
    ];
    for (key, old_value) in kept {
        if fm.get(key).unwrap_or(&null) != old_value {
            out.push(violation(
                13,
                format!("`{key}` changes in an existing note"),
            ));
        }
    }
    let new_status = fm.get("status").and_then(Value::as_str).unwrap_or("");
    let promoted = old.status == "draft" && new_status == "active";
    if new_status != old.status && !promoted {
        out.push(violation(
            13,
            "`status` change is not allowed for an existing note",
        ));
    }
}

/// Check 6 for `supersedes` and `superseded_by` format, and check 9 for their targets. Check 6
/// also covers each target's type and status, and cycles with other notes of the same response.
fn check_supersession(
    fm: &Mapping,
    own_stem: &str,
    note_type: Option<&str>,
    ctx: &ValidationContext<'_>,
    out: &mut Vec<Violation>,
) {
    let superseded = fm.get("status").and_then(Value::as_str) == Some(STATUS_SUPERSEDED);
    if let Some(value) = fm.get("supersedes") {
        match list_items(value) {
            None => out.push(violation(6, "`supersedes` is not a list")),
            Some(items) => {
                if superseded && !items.is_empty() {
                    out.push(violation(
                        6,
                        "a superseded note cannot supersede another note",
                    ));
                }
                for (i, item) in items.iter().enumerate() {
                    check_link(item, &format!("`supersedes` item {}", i + 1), ctx, out);
                }
                let targets: Vec<String> = items.iter().filter_map(|v| link_stem(v)).collect();
                check_targets(own_stem, note_type, &targets, ctx, out);
            }
        }
    }
    if let Some(value) = fm.get("superseded_by") {
        if superseded {
            if value.is_null() {
                out.push(violation(
                    6,
                    "`superseded_by` is required when status is superseded",
                ));
            } else {
                check_link(value, "`superseded_by`", ctx, out);
            }
        } else if !value.is_null() {
            out.push(violation(
                6,
                "`superseded_by` must be null unless status is superseded",
            ));
        }
    }
}

/// Check 6 for each `supersedes` target. The target must have the same `type`, must not be
/// superseded already (unless it names this note), must not lead back to this note, and must not
/// be named by another note of the same response.
fn check_targets(
    own_stem: &str,
    note_type: Option<&str>,
    targets: &[String],
    ctx: &ValidationContext<'_>,
    out: &mut Vec<Violation>,
) {
    for target in targets {
        if target == own_stem {
            out.push(violation(6, "`supersedes` names the note itself"));
            continue;
        }
        let facts = ctx
            .batch_facts
            .get(target)
            .or_else(|| ctx.existing_facts.get(target));
        let Some(facts) = facts else {
            // Not in the wiki: check 9 reports it.
            continue;
        };
        if note_type.is_some_and(|t| t != facts.note_type) {
            out.push(violation(6, "`supersedes` target has a different `type`"));
        }
        let already =
            facts.status == STATUS_SUPERSEDED && facts.superseded_by.as_deref() != Some(own_stem);
        if already {
            out.push(violation(6, "`supersedes` target is already superseded"));
        }
        if ctx.batch_facts.contains_key(target) && reaches(target, own_stem, ctx.batch_facts) {
            out.push(violation(
                6,
                "`supersedes` links in this response form a cycle",
            ));
        }
        let shared = ctx
            .batch_facts
            .iter()
            .any(|(stem, f)| stem != own_stem && f.supersedes.iter().any(|s| s == target));
        if shared {
            out.push(violation(
                6,
                "`supersedes` target is also superseded by another note in this response",
            ));
        }
    }
}

/// True when `to` can be reached from `from` by following `supersedes` links in `facts`.
fn reaches(from: &str, to: &str, facts: &FactMap) -> bool {
    let mut stack: Vec<&str> = vec![from];
    let mut seen: HashSet<&str> = HashSet::new();
    while let Some(stem) = stack.pop() {
        if stem == to {
            return true;
        }
        if !seen.insert(stem) {
            continue;
        }
        if let Some(f) = facts.get(stem) {
            stack.extend(f.supersedes.iter().map(String::as_str));
        }
    }
    false
}

fn check_link(value: &Value, label: &str, ctx: &ValidationContext<'_>, out: &mut Vec<Violation>) {
    let Some(target) = value.as_str().and_then(wikilink_target) else {
        out.push(violation(
            6,
            format!("{label} is not a \"[[file name]]\" link"),
        ));
        return;
    };
    if !known_stem(target, ctx) {
        out.push(violation(
            9,
            format!("{label} points to a note not in the wiki"),
        ));
    }
}

/// Check 7 for `owner`, `due`, `hub_task_key` and the `action_items` owner/due, and check 2 for
/// the shape of `action_items` items. Check 11 for the `mentioned` format of each item.
fn check_owner_and_due(fm: &Mapping, out: &mut Vec<Violation>) {
    for key in ["owner", "due", "hub_task_key"] {
        if fm.get(key).is_some_and(|v| !v.is_null()) {
            out.push(violation(7, format!("`{key}` must be null")));
        }
    }
    let Some(value) = fm.get("action_items") else {
        return;
    };
    let Some(items) = list_items(value) else {
        out.push(violation(2, "`action_items` is not a list"));
        return;
    };
    for (i, item) in items.iter().enumerate() {
        let n = i + 1;
        let Some(map) = item.as_mapping() else {
            out.push(violation(
                2,
                format!("`action_items` item {n} is not a mapping"),
            ));
            continue;
        };
        for key in ["owner", "due"] {
            if map.get(key).is_some_and(|v| !v.is_null()) {
                out.push(violation(
                    7,
                    format!("`action_items` item {n}: `{key}` must be null"),
                ));
            }
        }
        // Keys added with the code-owned table (#36). Old rows may lack them.
        if map.get("id").is_some_and(|v| v.as_u64().is_none()) {
            out.push(violation(
                2,
                format!("`action_items` item {n}: `id` is not an integer"),
            ));
        }
        if map.get("source").is_some_and(|v| {
            v.as_sequence()
                .is_none_or(|items| items.iter().any(|i| i.as_str().is_none()))
        }) {
            out.push(violation(
                2,
                format!("`action_items` item {n}: `source` is not a list of strings"),
            ));
        }
        if let Some(removed) = map.get("removed")
            && !removed.is_null()
            && !removed
                .as_str()
                .is_some_and(|r| RemoveReason::parse(r).is_some())
        {
            out.push(violation(
                2,
                format!(
                    "`action_items` item {n}: `removed` is not null, done, cancelled or replaced"
                ),
            ));
        }
        match map.get("mentioned").and_then(Value::as_str) {
            None => out.push(violation(
                2,
                format!("`action_items` item {n}: `mentioned` is not a string"),
            )),
            Some(mentioned) => {
                if let Err(reason) = mention_format(mentioned) {
                    out.push(violation(
                        11,
                        format!("`action_items` item {n}: `mentioned` {reason}"),
                    ));
                }
            }
        }
    }
}

/// Checks the body: check 10 (required `##` headings in order), check 9 (wiki links), check 5
/// (source ids in the body), and the `## 액션 아이템` table for checks 7 and 11.
fn check_body(
    note: &ParsedNote,
    note_type: Option<&str>,
    ctx: &ValidationContext<'_>,
    out: &mut Vec<Violation>,
) {
    let lines = prose_lines(&note.body);

    check_body_sources(&note.frontmatter, &lines, out);

    let headings: Vec<&str> = lines
        .iter()
        .filter_map(|(_, line)| line.strip_prefix("## ").map(str::trim))
        .collect();
    if let Some(required) = note_type.and_then(required_headings) {
        let mut idx = 0;
        for heading in &headings {
            if idx < required.len() && *heading == required[idx] {
                idx += 1;
            }
        }
        if idx < required.len() {
            out.push(violation(
                10,
                format!(
                    "required heading `{}` is missing or out of order",
                    required[idx]
                ),
            ));
        }
    }

    for (n, line) in lines.iter().copied() {
        let mut rest = line;
        while let Some(start) = rest.find("[[") {
            let after = &rest[start + 2..];
            let Some(end) = after.find("]]") else {
                break;
            };
            let inner = &after[..end];
            let target = inner
                .split('|')
                .next()
                .unwrap_or("")
                .split('#')
                .next()
                .unwrap_or("")
                .trim();
            if target.is_empty() || !known_stem(target, ctx) {
                out.push(violation(
                    9,
                    format!("line {n}: wiki link target is not in the wiki"),
                ));
            }
            rest = &after[end + 2..];
        }
    }

    check_action_table(&lines, out);
}

/// Lines of the body outside code fences, with 1-based line numbers in the body.
fn prose_lines(body: &str) -> Vec<(usize, &str)> {
    let mut in_fence = false;
    let mut lines = Vec::new();
    for (i, line) in body.lines().enumerate() {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if !in_fence {
            lines.push((i + 1, line));
        }
    }
    lines
}

/// Check 5: the source ids cited in the body and the `source` list name the same ids.
///
/// Only ids in backticks count. Wiki links and code fences are skipped first.
fn check_body_sources(fm: &Mapping, lines: &[(usize, &str)], out: &mut Vec<Violation>) {
    let declared = frontmatter_source_ids(fm);
    let cited = cited_source_ids(lines);
    for id in &cited {
        if !declared.contains(id) {
            out.push(violation(
                5,
                format!("body cites `{id}`, which is not in `source`"),
            ));
        }
    }
    for id in &declared {
        if !cited.contains(id) {
            out.push(violation(
                5,
                format!("`source` item `{id}` is not cited in the body"),
            ));
        }
    }
}

/// The ids of the `source` list that parse. Keeps the order and the duplicates.
fn frontmatter_source_ids(fm: &Mapping) -> Vec<SourceId> {
    fm.get("source")
        .and_then(list_items)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|v| v.as_str().and_then(SourceId::parse))
        .collect()
}

/// Source ids in backticks in the lines, without repeats, in order of first use.
fn cited_source_ids(lines: &[(usize, &str)]) -> Vec<SourceId> {
    let mut found: Vec<SourceId> = Vec::new();
    for (_, line) in lines {
        let plain = strip_wikilinks(line);
        // Splitting on backticks: the odd parts are the text inside a code span.
        for span in plain.split('`').skip(1).step_by(2) {
            if let Some(id) = code_source_id(span)
                && !found.contains(&id)
            {
                found.push(id);
            }
        }
    }
    found
}

/// A code span that is a source id. A source name is lowercase ASCII letters only. This skips
/// paths such as `crates/a.rs:12` and the placeholder `<source>:<external_id>`.
fn code_source_id(span: &str) -> Option<SourceId> {
    let id = SourceId::parse(span)?;
    id.source
        .bytes()
        .all(|b| b.is_ascii_lowercase())
        .then_some(id)
}

/// The line with every `[[...]]` link removed. An unclosed `[[` is kept as it is.
fn strip_wikilinks(line: &str) -> String {
    let mut out = String::new();
    let mut rest = line;
    while let Some(start) = rest.find("[[") {
        out.push_str(&rest[..start]);
        match rest[start + 2..].find("]]") {
            Some(end) => rest = &rest[start + 2 + end + 2..],
            None => {
                rest = &rest[start..];
                break;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Checks the `## 액션 아이템` table: `담당자` and `기한` cells are `null` (check 7), and the
/// `원문 언급` cell has the right format (check 11).
fn check_action_table(lines: &[(usize, &str)], out: &mut Vec<Violation>) {
    let mut in_section = false;
    let mut header: Option<Vec<&str>> = None;
    let mut rows: Vec<(usize, Vec<&str>)> = Vec::new();
    for (n, line) in lines.iter().copied() {
        if let Some(heading) = line.strip_prefix("## ") {
            in_section = heading.trim() == "액션 아이템";
            continue;
        }
        if !in_section {
            continue;
        }
        let trimmed = line.trim();
        if !trimmed.starts_with('|') {
            continue;
        }
        let cells: Vec<&str> = trimmed
            .trim_matches('|')
            .split('|')
            .map(str::trim)
            .collect();
        if header.is_none() {
            header = Some(cells);
        } else if !is_separator(&cells) {
            rows.push((n, cells));
        }
    }
    let Some(header) = header else {
        return;
    };
    let column = |name: &str| header.iter().position(|c| *c == name);
    let (Some(owner), Some(due), Some(mention)) =
        (column("담당자"), column("기한"), column("원문 언급"))
    else {
        out.push(violation(
            7,
            "action item table has no 담당자, 기한 or 원문 언급 column",
        ));
        return;
    };
    for (n, cells) in rows {
        if cells.len() != header.len() {
            out.push(violation(
                7,
                format!("line {n}: row cell count differs from the header"),
            ));
            continue;
        }
        if cells[owner] != "null" {
            out.push(violation(7, format!("line {n}: 담당자 cell is not null")));
        }
        if cells[due] != "null" {
            out.push(violation(7, format!("line {n}: 기한 cell is not null")));
        }
        if let Err(reason) = mention_format(cells[mention]) {
            out.push(violation(11, format!("line {n}: 원문 언급 cell {reason}")));
        }
    }
}

/// Checks the `원문 언급` format: `없음`, or `담당 "<표현>"`, `기한 "<표현>"`, or both joined by
/// `, ` (owner first). Each quoted expression is 1 to 30 characters.
fn mention_format(cell: &str) -> Result<(), &'static str> {
    if cell == "없음" {
        return Ok(());
    }
    let mut rest = cell;
    let mut parts = 0;
    if let Some(after_label) = rest.strip_prefix("담당 ") {
        let (_, after) = quoted(after_label)?;
        rest = after;
        parts += 1;
        if !rest.is_empty() {
            rest = rest
                .strip_prefix(", ")
                .filter(|r| r.starts_with("기한 "))
                .ok_or(MENTION_BAD_FORMAT)?;
        }
    }
    if let Some(after_label) = rest.strip_prefix("기한 ") {
        let (_, after) = quoted(after_label)?;
        rest = after;
        parts += 1;
    }
    if parts == 0 || !rest.is_empty() {
        return Err(MENTION_BAD_FORMAT);
    }
    Ok(())
}

/// Reads one `"..."` expression. Returns the inside and the text after the closing quote.
fn quoted(s: &str) -> Result<(&str, &str), &'static str> {
    let body = s.strip_prefix('"').ok_or(MENTION_BAD_FORMAT)?;
    let end = body.find('"').ok_or(MENTION_BAD_FORMAT)?;
    let expr = &body[..end];
    if expr.is_empty() {
        return Err(MENTION_BAD_FORMAT);
    }
    if expr.chars().count() > MENTION_MAX_CHARS {
        return Err(MENTION_TOO_LONG);
    }
    Ok((expr, &body[end + 1..]))
}

fn required_headings(note_type: &str) -> Option<&'static [&'static str]> {
    match note_type {
        "decision" => Some(DECISION_HEADINGS),
        "meeting" => Some(MEETING_HEADINGS),
        "topic" => Some(TOPIC_HEADINGS),
        _ => None,
    }
}

/// A row of only `-`, `:` and spaces, like `|---|---|`.
fn is_separator(cells: &[&str]) -> bool {
    !cells.is_empty()
        && cells
            .iter()
            .all(|c| !c.is_empty() && c.chars().all(|ch| ch == '-' || ch == ':'))
}

/// Target of a `[[file name]]` link. The target may not hold `[ ] | / \ #`.
pub(crate) fn wikilink_target(raw: &str) -> Option<&str> {
    let inner = raw.strip_prefix("[[")?.strip_suffix("]]")?;
    let ok = !inner.is_empty() && !inner.contains(['[', ']', '|', '/', '\\', '#']);
    ok.then_some(inner)
}

fn known_stem(stem: &str, ctx: &ValidationContext<'_>) -> bool {
    ctx.existing_stems.contains_key(stem) || ctx.batch_stems.contains_key(stem)
}

/// Checks for a list field. `null` is an empty list. `None` means the value is not a list.
fn list_items(value: &Value) -> Option<Vec<&Value>> {
    match value {
        Value::Null => Some(Vec::new()),
        Value::Sequence(seq) => Some(seq.iter().collect()),
        _ => None,
    }
}

/// `YYYY-MM-DD` with a real calendar day. Returns `(year, month, day)`.
fn parse_date(s: &str) -> Option<(u32, u32, u32)> {
    let bytes = s.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let digits = |range: std::ops::Range<usize>| -> Option<u32> {
        let text = s.get(range)?;
        text.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| text.parse().ok())
            .flatten()
    };
    let year = digits(0..4)?;
    let month = digits(5..7)?;
    let day = digits(8..10)?;
    if !(1..=12).contains(&month) {
        return None;
    }
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let max_day = match month {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    (1..=max_day).contains(&day).then_some((year, month, day))
}

/// A tag: lowercase ASCII letters, digits and `-`.
fn is_tag(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// A `code_paths` item must be a relative `/`-separated path with no `..` segment.
fn bad_code_path(path: &str) -> bool {
    let drive =
        path.len() >= 2 && path.as_bytes()[0].is_ascii_alphabetic() && path.as_bytes()[1] == b':';
    path.is_empty()
        || path.contains('\\')
        || path.starts_with('/')
        || drive
        || path
            .split('/')
            .any(|segment| segment.is_empty() || segment == "..")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::SourceSet;

    const SAMPLE_DECISION: &str = include_str!("../testdata/2026-11-02-source-id-format.md");
    const SAMPLE_MEETING: &str = include_str!("../testdata/2026-11-03-wiki-rules-sync.md");
    const SAMPLE_TOPIC: &str = include_str!("../testdata/2026-11-04-attachment-handling.md");

    const DECISION_PATH: &str = "notes/decision/2026-11-02-source-id-format.md";
    const MEETING_PATH: &str = "notes/meeting/2026-11-03-wiki-rules-sync.md";
    const TOPIC_PATH: &str = "notes/topic/2026-11-04-attachment-handling.md";

    /// A note that passes every implemented check. Tests change one part of it.
    fn valid_meeting() -> String {
        SAMPLE_MEETING.to_owned()
    }

    fn all_sources() -> SourceSet {
        [
            "discord:900000000000000101",
            "discord:900000000000000102",
            "discord:900000000000000103",
            "discord:900000000000000201",
            "discord:900000000000000202",
            "discord:900000000000000203",
            "discord:900000000000000204",
            "kakao:900000000000000301:1",
            "kakao:900000000000000301:2",
            "kakao:900000000000000301:4",
        ]
        .iter()
        .map(|raw| SourceId::parse(raw).expect("test id"))
        .collect()
    }

    /// The three sample notes, as the batch.
    fn batch_stems() -> StemMap {
        let mut stems = StemMap::new();
        for path in [DECISION_PATH, MEETING_PATH, TOPIC_PATH] {
            let stem = path
                .rsplit('/')
                .next()
                .unwrap_or(path)
                .trim_end_matches(".md");
            stems.insert(stem.to_owned(), path.to_owned());
        }
        stems
    }

    fn check_with(rel_path: &str, text: &str) -> Vec<Violation> {
        let sources = all_sources();
        let existing = StemMap::new();
        let batch = batch_stems();
        let no_facts = FactMap::new();
        let no_notes = ExistingNotes::new();
        let no_paths = BTreeSet::new();
        let no_deleted = HashSet::new();
        let ctx = ValidationContext {
            allowed_sources: &sources,
            existing_stems: &existing,
            batch_stems: &batch,
            existing_facts: &no_facts,
            batch_facts: &no_facts,
            updatable_notes: &no_notes,
            wiki_paths: &no_paths,
            deleted_sources: &no_deleted,
            earlier_paths: &BTreeSet::new(),
        };
        validate_note(rel_path, text, &ctx)
    }

    fn checks(violations: &[Violation]) -> Vec<u8> {
        violations.iter().map(|v| v.check).collect()
    }

    #[test]
    fn sample_notes_have_no_violations() {
        assert_eq!(check_with(DECISION_PATH, SAMPLE_DECISION), vec![]);
        assert_eq!(check_with(MEETING_PATH, SAMPLE_MEETING), vec![]);
        assert_eq!(check_with(TOPIC_PATH, SAMPLE_TOPIC), vec![]);
    }

    fn to_crlf(text: &str) -> String {
        text.replace("\r\n", "\n").replace('\n', "\r\n")
    }

    #[test]
    fn crlf_sample_notes_have_no_violations() {
        assert_eq!(check_with(DECISION_PATH, &to_crlf(SAMPLE_DECISION)), vec![]);
        assert_eq!(check_with(MEETING_PATH, &to_crlf(SAMPLE_MEETING)), vec![]);
        assert_eq!(check_with(TOPIC_PATH, &to_crlf(SAMPLE_TOPIC)), vec![]);
    }

    #[test]
    fn crlf_violations_match_lf() {
        let text = valid_meeting()
            .replace("visibility: team\n", "")
            .replace("## 요약\n", "## 요약 메모\n");
        let lf = check_with(MEETING_PATH, &text);
        assert!(!lf.is_empty(), "the broken note must have violations");
        assert_eq!(check_with(MEETING_PATH, &to_crlf(&text)), lf);
    }

    #[test]
    fn folder_must_match_type() {
        let text = valid_meeting();
        let violations = check_with("notes/topic/2026-11-03-wiki-rules-sync-copy.md", &text);
        assert_eq!(checks(&violations), vec![1]);
    }

    #[test]
    fn missing_common_key_is_reported() {
        let text = valid_meeting().replace("visibility: team\n", "");
        let violations = check_with(MEETING_PATH, &text);
        assert_eq!(checks(&violations), vec![2]);
    }

    #[test]
    fn slug_must_be_lowercase_ascii() {
        let text = valid_meeting();
        let violations = check_with("notes/meeting/2026-11-03-Wiki_Rules.md", &text);
        assert_eq!(checks(&violations), vec![1]);
    }

    #[test]
    fn path_must_have_type_folder() {
        let text = valid_meeting();
        let violations = check_with("meeting/2026-11-03-wiki-rules-sync.md", &text);
        assert_eq!(checks(&violations), vec![1]);
    }

    #[test]
    fn duplicate_file_name_in_batch_is_reported() {
        let text = valid_meeting();
        let violations = check_with("notes/meeting/2026-11-02-source-id-format.md", &text);
        assert_eq!(checks(&violations), vec![1]);
    }

    #[test]
    fn unknown_key_is_reported() {
        let old = "updated: 2026-11-03\n";
        let new = "updated: 2026-11-03\nextra_field: x\n";
        let text = valid_meeting();
        assert!(text.contains(old));
        let text = text.replace(old, new);
        let violations = check_with(MEETING_PATH, &text);
        assert_eq!(checks(&violations), vec![2]);
    }

    #[test]
    fn code_owned_item_keys_are_accepted() {
        let old = "  - task: 샘플 노트 세 개 작성\n";
        let text = SAMPLE_MEETING.replace(
            old,
            "  - id: 1\n    task: 샘플 노트 세 개 작성\n    source:\n      - discord:900000000000000203\n    removed: done\n",
        );
        assert!(text.contains("removed: done"));
        assert_eq!(check_with(MEETING_PATH, &text), vec![]);
    }

    #[test]
    fn null_removed_and_list_source_are_accepted() {
        let text = SAMPLE_MEETING.replace(
            "  - task: 샘플 노트 세 개 작성\n",
            "  - id: 2\n    task: 샘플 노트 세 개 작성\n    source: [discord:900000000000000203]\n    removed: null\n",
        );
        assert_eq!(check_with(MEETING_PATH, &text), vec![]);
    }

    #[test]
    fn removed_row_source_is_cited_by_the_code_owned_list() {
        use crate::action_items::{ActionItem, RemoveReason, rewrite_note};
        // Source 203 is cited only by row 2 (done). After the rewrite, the removed list cites it.
        let note = "---\ntitle: 회의\ntype: meeting\nstatus: active\nsource:\n  - discord:900000000000000201\n  - discord:900000000000000202\n  - discord:900000000000000203\ncode_paths: []\ntags: []\nvisibility: team\nhub_task_key: null\nsupersedes: []\nsuperseded_by: null\nowner: null\ndue: null\nmeeting_date: 2026-11-03\nattendees: [멤버A]\nabsent: []\naction_items: []\ncreated: 2026-11-03\nupdated: 2026-11-03\n---\n\n# 회의\n\n## 요약\n\n회의를 했다 (`discord:900000000000000201`).\n\n## 결정\n\n없음.\n\n## 액션 아이템\n\n코드가 채운다\n\n## 미해결 질문\n\n없음.\n\n## 관련 노트\n\n없음.\n";
        let row = |id: u32, task: &str, source: &str| ActionItem {
            id,
            task: task.to_owned(),
            mentioned: "없음".to_owned(),
            source: vec![source.to_owned()],
            removed: None,
        };
        let mut done = row(2, "배포 준비", "discord:900000000000000203");
        done.removed = Some(RemoveReason::Done);
        let items = [
            row(1, "문서 정리", "discord:900000000000000202"),
            done,
            row(3, "리뷰 요청", "discord:900000000000000201"),
        ];
        let text = rewrite_note(note, &items).expect("rewritten");
        assert!(text.contains("- 완료 2: 배포 준비 (`discord:900000000000000203`)"));
        assert_eq!(check_with(MEETING_PATH, &text), vec![]);
    }

    #[test]
    fn non_integer_id_is_reported_without_echo() {
        let text = SAMPLE_MEETING.replace(
            "  - task: 샘플 노트 세 개 작성\n",
            "  - id: 비밀\n    task: 샘플 노트 세 개 작성\n",
        );
        let violations = check_with(MEETING_PATH, &text);
        assert_eq!(checks(&violations), vec![2]);
        assert!(!violations[0].message.contains("비밀"));
    }

    #[test]
    fn unknown_removed_value_is_reported() {
        let text = SAMPLE_MEETING.replace(
            "  - task: 샘플 노트 세 개 작성\n",
            "  - task: 샘플 노트 세 개 작성\n    removed: 지움\n",
        );
        assert_eq!(checks(&check_with(MEETING_PATH, &text)), vec![2]);
    }

    #[test]
    fn source_that_is_not_a_list_is_reported() {
        let text = SAMPLE_MEETING.replace(
            "  - task: 샘플 노트 세 개 작성\n",
            "  - task: 샘플 노트 세 개 작성\n    source: discord:900000000000000203\n",
        );
        assert_eq!(checks(&check_with(MEETING_PATH, &text)), vec![2]);
    }

    #[test]
    fn missing_meeting_key_is_reported() {
        let old = "absent:\n  - 멤버C\n";
        let text = valid_meeting();
        assert!(text.contains(old));
        let text = text.replace(old, "");
        let violations = check_with(MEETING_PATH, &text);
        assert_eq!(checks(&violations), vec![2]);
    }

    #[test]
    fn status_must_be_allowed_value() {
        let old = "status: active\n";
        let new = "status: archived\n";
        let text = valid_meeting();
        assert!(text.contains(old));
        let text = text.replace(old, new);
        let violations = check_with(MEETING_PATH, &text);
        assert_eq!(checks(&violations), vec![3]);
    }

    #[test]
    fn updated_before_created_is_reported() {
        let old = "updated: 2026-11-03\n";
        let new = "updated: 2026-11-01\n";
        let text = valid_meeting();
        assert!(text.contains(old));
        let text = text.replace(old, new);
        let violations = check_with(MEETING_PATH, &text);
        assert_eq!(checks(&violations), vec![3]);
    }

    #[test]
    fn invalid_calendar_date_is_reported() {
        let old = "created: 2026-11-03\n";
        let new = "created: 2026-02-30\n";
        let text = valid_meeting();
        assert!(text.contains(old));
        let text = text.replace(old, new);
        let violations = check_with(MEETING_PATH, &text);
        assert_eq!(checks(&violations), vec![3]);
    }

    #[test]
    fn tags_must_be_lowercase() {
        let old = "  - sample\n  - wiki\nvisibility";
        let new = "  - Sample\n  - wiki\nvisibility";
        let text = valid_meeting();
        assert!(text.contains(old));
        let text = text.replace(old, new);
        let violations = check_with(MEETING_PATH, &text);
        assert_eq!(checks(&violations), vec![3]);
    }

    #[test]
    fn absolute_code_path_is_reported() {
        let old = "  - crates/common/src/db.rs\n";
        let new = "  - /etc/db.rs\n";
        let text = SAMPLE_DECISION.to_owned();
        assert!(text.contains(old));
        let text = text.replace(old, new);
        let violations = check_with(DECISION_PATH, &text);
        assert_eq!(checks(&violations), vec![3]);
    }

    #[test]
    fn empty_source_is_reported() {
        let old = "source:\n  - discord:900000000000000201\n  - discord:900000000000000202\n  - discord:900000000000000203\n  - discord:900000000000000204\n";
        let new = "source: []\n";
        let text = valid_meeting();
        assert!(text.contains(old));
        let text = text.replace(old, new);
        let violations = check_with(MEETING_PATH, &text);
        // The body still cites the four ids that `source` no longer lists: check 5.
        assert_eq!(checks(&violations), vec![4, 5, 5, 5, 5]);
    }

    #[test]
    fn source_not_in_allowed_list_is_reported() {
        let old = "  - discord:900000000000000204\n";
        let new = "  - discord:900000000000000999\n";
        let text = valid_meeting();
        assert!(text.contains(old));
        let text = text.replace(old, new);
        let violations = check_with(MEETING_PATH, &text);
        // `204` is cited in the body but not listed, and `999` is listed but not cited: check 5.
        assert_eq!(checks(&violations), vec![4, 5, 5]);
    }

    #[test]
    fn duplicate_source_is_reported() {
        let old = "  - discord:900000000000000204\n";
        let new = "  - discord:900000000000000203\n";
        let text = valid_meeting();
        assert!(text.contains(old));
        let text = text.replace(old, new);
        let violations = check_with(MEETING_PATH, &text);
        // `204` is cited in the body but not listed: check 5.
        assert_eq!(checks(&violations), vec![4, 5]);
    }

    #[test]
    fn superseded_without_superseded_by_is_reported() {
        let old = "status: active\n";
        let new = "status: superseded\n";
        let text = SAMPLE_DECISION.to_owned();
        assert!(text.contains(old));
        let text = text.replace(old, new);
        let violations = check_with(DECISION_PATH, &text);
        assert_eq!(checks(&violations), vec![6]);
    }

    #[test]
    fn supersedes_without_link_brackets_is_reported() {
        let old = "supersedes: []\n";
        let new = "supersedes:\n  - 2026-11-02-source-id-format\n";
        let text = SAMPLE_TOPIC.to_owned();
        assert!(text.contains(old));
        let text = text.replace(old, new);
        let violations = check_with(TOPIC_PATH, &text);
        assert_eq!(checks(&violations), vec![6]);
    }

    #[test]
    fn supersedes_to_missing_note_is_reported() {
        let old = "supersedes: []\n";
        let new = "supersedes:\n  - \"[[2026-11-99-missing]]\"\n";
        let text = SAMPLE_TOPIC.to_owned();
        assert!(text.contains(old));
        let text = text.replace(old, new);
        let violations = check_with(TOPIC_PATH, &text);
        assert_eq!(checks(&violations), vec![9]);
    }

    #[test]
    fn owner_must_be_null() {
        let old = "\nowner: null";
        let new = "\nowner: 민수";
        let text = valid_meeting();
        assert!(text.contains(old));
        let text = text.replace(old, new);
        let violations = check_with(MEETING_PATH, &text);
        assert_eq!(checks(&violations), vec![7]);
    }

    #[test]
    fn action_item_assignee_must_be_null() {
        let old = "| 샘플 노트 세 개 작성 | null | null |";
        let new = "| 샘플 노트 세 개 작성 | 민수 | null |";
        let text = valid_meeting();
        assert!(text.contains(old));
        let text = text.replace(old, new);
        let violations = check_with(MEETING_PATH, &text);
        assert_eq!(checks(&violations), vec![7]);
    }

    #[test]
    fn broken_body_link_is_reported() {
        let old = "- [[2026-11-04-attachment-handling]]";
        let new = "- [[2026-11-99-missing]]";
        let text = valid_meeting();
        assert!(text.contains(old));
        let text = text.replace(old, new);
        let violations = check_with(MEETING_PATH, &text);
        assert_eq!(checks(&violations), vec![9]);
    }

    #[test]
    fn missing_required_heading_is_reported() {
        let old = "## 미해결 질문\n";
        let text = valid_meeting();
        assert!(text.contains(old));
        let text = text.replace(old, "");
        let violations = check_with(MEETING_PATH, &text);
        assert_eq!(checks(&violations), vec![10]);
    }

    #[test]
    fn headings_out_of_order_are_reported() {
        let text = valid_meeting();
        assert!(text.contains("## 액션 아이템\n"));
        assert!(text.contains("## 미해결 질문\n"));
        let text = text
            .replace("## 액션 아이템\n", "@@A@@")
            .replace("## 미해결 질문\n", "## 액션 아이템\n")
            .replace("@@A@@", "## 미해결 질문\n");
        let violations = check_with(MEETING_PATH, &text);
        assert_eq!(checks(&violations), vec![10]);
    }

    #[test]
    fn long_mention_expression_is_reported() {
        let old = "담당 \"LLM 쪽\", 기한 \"다음 회의 전까지\"'";
        let new = format!("담당 \"{}\", 기한 \"다음 회의 전까지\"'", "가".repeat(31));
        let text = valid_meeting();
        assert!(text.contains(old));
        let text = text.replace(old, &new);
        let violations = check_with(MEETING_PATH, &text);
        assert_eq!(checks(&violations), vec![11]);
    }

    #[test]
    fn meeting_key_in_topic_is_reported() {
        let old = "created: 2026-11-04\n";
        let new = "absent: []\ncreated: 2026-11-04\n";
        let text = SAMPLE_TOPIC.to_owned();
        assert!(text.contains(old));
        let text = text.replace(old, new);
        let violations = check_with(TOPIC_PATH, &text);
        assert_eq!(checks(&violations), vec![12]);
    }

    /// Checks the sample decision with `deleted` as the source ids deleted in this batch.
    fn check_with_deleted(deleted: &[&str]) -> Vec<Violation> {
        let sources = all_sources();
        let existing = StemMap::new();
        let batch = batch_stems();
        let no_facts = FactMap::new();
        let no_notes = ExistingNotes::new();
        let no_paths = BTreeSet::new();
        let deleted_ids: HashSet<SourceId> = deleted
            .iter()
            .map(|raw| SourceId::parse(raw).expect("test id"))
            .collect();
        let ctx = ValidationContext {
            allowed_sources: &sources,
            existing_stems: &existing,
            batch_stems: &batch,
            existing_facts: &no_facts,
            batch_facts: &no_facts,
            updatable_notes: &no_notes,
            wiki_paths: &no_paths,
            deleted_sources: &deleted_ids,
            earlier_paths: &BTreeSet::new(),
        };
        validate_note(DECISION_PATH, SAMPLE_DECISION, &ctx)
    }

    #[test]
    fn note_citing_a_deleted_source_is_check_4_even_if_it_is_allowed() {
        let violations = check_with_deleted(&["discord:900000000000000101"]);
        assert!(
            violations
                .iter()
                .any(|v| v.check == 4 && v.message.contains("deleted")),
            "{violations:?}"
        );
    }

    #[test]
    fn path_written_earlier_in_this_run_is_check_1() {
        let sources = all_sources();
        let existing = StemMap::new();
        let batch = StemMap::new();
        let no_facts = FactMap::new();
        let no_notes = ExistingNotes::new();
        let no_paths = BTreeSet::new();
        let no_deleted = HashSet::new();
        let earlier: BTreeSet<String> = [DECISION_PATH.to_owned()].into_iter().collect();
        let ctx = ValidationContext {
            allowed_sources: &sources,
            existing_stems: &existing,
            batch_stems: &batch,
            existing_facts: &no_facts,
            batch_facts: &no_facts,
            updatable_notes: &no_notes,
            wiki_paths: &no_paths,
            deleted_sources: &no_deleted,
            earlier_paths: &earlier,
        };
        let mut out = Vec::new();
        check_path(DECISION_PATH, &ctx, &mut out);
        assert_eq!(checks(&out), vec![1]);
    }

    #[test]
    fn batch_facts_win_over_existing_facts_with_the_same_stem() {
        // The wiki says the target is a decision. This batch says it is a topic. The batch wins,
        // so a decision cannot supersede it.
        let stem = "2026-10-05-shared-stem";
        let mut existing = FactMap::new();
        existing.insert(stem.to_owned(), facts_with("decision", "active", &[], None));
        let mut batch = FactMap::new();
        batch.insert(stem.to_owned(), facts_with("topic", "active", &[], None));
        let violations = check_facts(DECISION_PATH, &supersedes_text(stem), existing, batch);
        assert!(
            violations
                .iter()
                .any(|v| v.check == 6 && v.message.contains("different `type`")),
            "{violations:?}"
        );
    }

    /// Runs only the path part of check 1, with `wiki` as the paths already in the wiki.
    fn path_violations(rel_path: &str, wiki: &[&str]) -> Vec<Violation> {
        let sources = all_sources();
        let existing = StemMap::new();
        let batch = StemMap::new();
        let no_facts = FactMap::new();
        let no_notes = ExistingNotes::new();
        let wiki_paths: BTreeSet<String> = wiki.iter().map(|p| (*p).to_owned()).collect();
        let no_deleted = HashSet::new();
        let ctx = ValidationContext {
            allowed_sources: &sources,
            existing_stems: &existing,
            batch_stems: &batch,
            existing_facts: &no_facts,
            batch_facts: &no_facts,
            updatable_notes: &no_notes,
            wiki_paths: &wiki_paths,
            deleted_sources: &no_deleted,
            earlier_paths: &BTreeSet::new(),
        };
        let mut out = Vec::new();
        check_path(rel_path, &ctx, &mut out);
        out
    }

    #[test]
    fn windows_reserved_names_are_refused_with_or_without_extension() {
        for bad in [
            "con", "CON", "com9", "lpt1", "aux.txt", "nul.x.md", "Prn.log",
        ] {
            assert!(windows_unsafe_name(bad), "{bad}");
        }
        for ok in [
            "console",
            "com10",
            "lpt0",
            "nul2",
            "topic",
            "2026-11-03-con",
        ] {
            assert!(!windows_unsafe_name(ok), "{ok}");
        }
    }

    #[test]
    fn names_ending_in_dot_or_space_are_refused() {
        assert!(windows_unsafe_name("topic."));
        assert!(windows_unsafe_name("topic "));
        assert!(!windows_unsafe_name("topic"));
    }

    #[test]
    fn reserved_folder_name_is_check_1() {
        let out = path_violations("notes/con/2026-11-03-a.md", &[]);
        assert_eq!(checks(&out), vec![1]);
    }

    #[test]
    fn folder_name_ending_in_dot_is_check_1() {
        let out = path_violations("notes/topic./2026-11-03-a.md", &[]);
        assert_eq!(checks(&out), vec![1]);
    }

    #[test]
    fn path_that_differs_from_a_wiki_path_only_in_case_is_check_1() {
        let out = path_violations(
            "notes/Topic/2026-11-03-a.md",
            &["notes/topic/2026-11-03-a.md"],
        );
        assert_eq!(checks(&out), vec![1]);
    }

    #[test]
    fn same_path_as_a_wiki_path_is_not_a_case_clash() {
        let out = path_violations(
            "notes/topic/2026-11-03-a.md",
            &["notes/topic/2026-11-03-a.md"],
        );
        assert!(out.is_empty(), "{out:?}");
    }

    #[test]
    fn plain_path_has_no_path_violation() {
        assert!(path_violations("notes/topic/2026-11-03-console.md", &[]).is_empty());
    }

    /// Runs the path part of check 1 with the paths of earlier groups in this run (`earlier`) and
    /// the paths of this proposal (`batch`). `wiki` holds the paths already in the wiki.
    fn path_violations_in_run(
        rel_path: &str,
        wiki: &[&str],
        earlier: &[&str],
        batch: &[&str],
    ) -> Vec<Violation> {
        let sources = all_sources();
        let no_stems = StemMap::new();
        let batch_stems: StemMap = batch
            .iter()
            .map(|p| (stem_of_rel(p).to_owned(), (*p).to_owned()))
            .collect();
        let wiki_paths: BTreeSet<String> = wiki.iter().map(|p| (*p).to_owned()).collect();
        let earlier_paths: BTreeSet<String> = earlier.iter().map(|p| (*p).to_owned()).collect();
        let no_facts = FactMap::new();
        let no_notes = ExistingNotes::new();
        let no_deleted = HashSet::new();
        let ctx = ValidationContext {
            allowed_sources: &sources,
            existing_stems: &no_stems,
            batch_stems: &batch_stems,
            existing_facts: &no_facts,
            batch_facts: &no_facts,
            updatable_notes: &no_notes,
            wiki_paths: &wiki_paths,
            deleted_sources: &no_deleted,
            earlier_paths: &earlier_paths,
        };
        let mut out = Vec::new();
        check_path(rel_path, &ctx, &mut out);
        out
    }

    fn has_case_clash(out: &[Violation]) -> bool {
        out.iter().any(|v| v.message.contains("letter case"))
    }

    #[test]
    fn case_clash_with_a_path_earlier_in_this_run_is_check_1() {
        let out = path_violations_in_run(
            "notes/Topic/2026-11-03-a.md",
            &[],
            &["notes/topic/2026-11-03-a.md"],
            &[],
        );
        assert!(has_case_clash(&out), "{out:?}");
        assert_eq!(checks(&out), vec![1]);
    }

    #[test]
    fn case_clash_with_a_path_in_this_proposal_is_check_1() {
        let out = path_violations_in_run(
            "notes/Topic/2026-11-03-a.md",
            &[],
            &[],
            &["notes/topic/2026-11-03-a.md"],
        );
        assert!(has_case_clash(&out), "{out:?}");
    }

    #[test]
    fn same_path_earlier_in_this_run_is_not_a_case_clash() {
        // The exact same path is refused by the "earlier in this run" rule, not by the case rule.
        let out = path_violations_in_run(
            "notes/topic/2026-11-03-a.md",
            &[],
            &["notes/topic/2026-11-03-a.md"],
            &[],
        );
        assert!(!has_case_clash(&out), "{out:?}");
    }

    #[test]
    fn reserved_name_of_an_existing_wiki_path_is_not_refused() {
        // A note that Windows could not create is still updated at its own path.
        let out = path_violations_in_run(
            "notes/con/2026-11-03-a.md",
            &["notes/con/2026-11-03-a.md"],
            &[],
            &[],
        );
        assert!(out.is_empty(), "{out:?}");
    }

    #[test]
    fn name_ending_in_dot_of_an_existing_wiki_path_is_not_refused() {
        let out = path_violations_in_run(
            "notes/topic./2026-11-03-a.md",
            &["notes/topic./2026-11-03-a.md"],
            &[],
            &[],
        );
        assert!(out.is_empty(), "{out:?}");
    }

    #[test]
    fn reserved_name_that_is_not_in_the_wiki_is_still_refused() {
        let out = path_violations_in_run(
            "notes/con/2026-11-03-a.md",
            &["notes/topic/2026-11-03-a.md"],
            &[],
            &[],
        );
        assert_eq!(checks(&out), vec![1]);
    }

    /// Checks one note with facts given, so check 6 cross-rules run. The keys of `existing` and
    /// `batch` are put into `existing_stems` as `notes/<type>/<stem>.md` so check 9 stays quiet
    /// about them.
    fn check_facts(
        rel_path: &str,
        text: &str,
        existing: FactMap,
        batch: FactMap,
    ) -> Vec<Violation> {
        let sources = all_sources();
        let batch_paths = batch_stems();
        let mut stems = StemMap::new();
        for facts_map in [&existing, &batch] {
            for (stem, facts) in facts_map {
                stems.insert(
                    stem.clone(),
                    format!("notes/{}/{}.md", facts.note_type, stem),
                );
            }
        }
        let no_notes = ExistingNotes::new();
        let no_paths = BTreeSet::new();
        let no_deleted = HashSet::new();
        let ctx = ValidationContext {
            allowed_sources: &sources,
            existing_stems: &stems,
            batch_stems: &batch_paths,
            existing_facts: &existing,
            batch_facts: &batch,
            updatable_notes: &no_notes,
            wiki_paths: &no_paths,
            deleted_sources: &no_deleted,
            earlier_paths: &BTreeSet::new(),
        };
        validate_note(rel_path, text, &ctx)
    }

    fn facts_with(
        note_type: &str,
        status: &str,
        supersedes: &[&str],
        superseded_by: Option<&str>,
    ) -> NoteFacts {
        NoteFacts {
            note_type: note_type.to_owned(),
            status: status.to_owned(),
            supersedes: supersedes.iter().map(|s| s.to_string()).collect(),
            superseded_by: superseded_by.map(str::to_owned),
        }
    }

    /// The three wiki notes the check 6 tests supersede: an active decision, an active topic and
    /// a superseded decision replaced by another note.
    fn target_facts() -> FactMap {
        let mut existing = FactMap::new();
        existing.insert(
            "2026-10-01-old-decision".to_owned(),
            facts_with("decision", "active", &[], None),
        );
        existing.insert(
            "2026-10-02-old-topic".to_owned(),
            facts_with("topic", "active", &[], None),
        );
        existing.insert(
            "2026-10-03-replaced".to_owned(),
            facts_with("decision", "superseded", &[], Some("2026-11-30-other")),
        );
        existing
    }

    /// The sample decision note with its `supersedes: []` line replaced by one link to `target`.
    fn supersedes_text(target: &str) -> String {
        let old = "supersedes: []\n";
        let text = SAMPLE_DECISION.to_owned();
        assert!(text.contains(old));
        text.replace(old, &format!("supersedes:\n  - \"[[{target}]]\"\n"))
    }

    /// A batch holding only the note whose text is `text`, with the facts read from that text.
    fn own_batch(text: &str) -> FactMap {
        let mut batch = FactMap::new();
        batch.insert(
            "2026-11-02-source-id-format".to_owned(),
            facts_of(text).expect("sample note facts"),
        );
        batch
    }

    #[test]
    fn supersedes_active_same_type_target_has_no_violation() {
        let text = supersedes_text("2026-10-01-old-decision");
        let violations = check_facts(DECISION_PATH, &text, target_facts(), own_batch(&text));
        assert_eq!(checks(&violations), Vec::<u8>::new());
    }

    #[test]
    fn supersedes_self_is_reported() {
        let text = supersedes_text("2026-11-02-source-id-format");
        let violations = check_facts(DECISION_PATH, &text, target_facts(), own_batch(&text));
        assert_eq!(checks(&violations), vec![6]);
    }

    #[test]
    fn supersedes_different_type_is_reported() {
        let text = supersedes_text("2026-10-02-old-topic");
        let violations = check_facts(DECISION_PATH, &text, target_facts(), own_batch(&text));
        assert_eq!(checks(&violations), vec![6]);
    }

    #[test]
    fn supersedes_already_superseded_target_is_reported() {
        let text = supersedes_text("2026-10-03-replaced");
        let violations = check_facts(DECISION_PATH, &text, target_facts(), own_batch(&text));
        assert_eq!(checks(&violations), vec![6]);
    }

    #[test]
    fn supersedes_target_superseded_by_this_note_is_allowed() {
        let mut existing = target_facts();
        existing
            .get_mut("2026-10-03-replaced")
            .expect("fixture target")
            .superseded_by = Some("2026-11-02-source-id-format".to_owned());
        let text = supersedes_text("2026-10-03-replaced");
        let violations = check_facts(DECISION_PATH, &text, existing, own_batch(&text));
        assert_eq!(checks(&violations), Vec::<u8>::new());
    }

    #[test]
    fn supersedes_cycle_in_same_response_is_reported() {
        let text = supersedes_text("2026-11-05-other");
        let mut batch = own_batch(&text);
        batch.insert(
            "2026-11-05-other".to_owned(),
            facts_with("decision", "active", &["2026-11-02-source-id-format"], None),
        );
        let violations = check_facts(DECISION_PATH, &text, FactMap::new(), batch);
        assert_eq!(checks(&violations), vec![6]);
    }

    #[test]
    fn supersedes_same_target_from_two_notes_in_response_is_reported() {
        let text = supersedes_text("2026-10-01-old-decision");
        let mut batch = own_batch(&text);
        batch.insert(
            "2026-11-06-second".to_owned(),
            facts_with("decision", "active", &["2026-10-01-old-decision"], None),
        );
        let violations = check_facts(DECISION_PATH, &text, target_facts(), batch);
        assert_eq!(checks(&violations), vec![6]);
    }

    #[test]
    fn facts_of_reads_type_status_and_links() {
        let facts = facts_of(SAMPLE_DECISION).expect("sample frontmatter");
        assert_eq!(facts.note_type, "decision");
        assert_eq!(facts.status, "active");
        assert_eq!(facts.supersedes, Vec::<String>::new());
        assert_eq!(facts.superseded_by, None);
        assert_eq!(facts_of("not a note"), None);
    }

    #[test]
    fn facts_of_reads_superseded_by_as_stem() {
        let text = SAMPLE_DECISION
            .replace("status: active\n", "status: superseded\n")
            .replace(
                "superseded_by: null\n",
                "superseded_by: \"[[2026-11-30-other]]\"\n",
            );
        let facts = facts_of(&text).expect("superseded frontmatter");
        assert_eq!(facts.superseded_by, Some("2026-11-30-other".to_owned()));
    }

    const SOURCE_204: &str = "  - discord:900000000000000204\n";

    #[test]
    fn check_5_reports_id_cited_only_in_body() {
        let text = valid_meeting().replace(SOURCE_204, "");
        let violations = check_with(MEETING_PATH, &text);
        assert_eq!(checks(&violations), vec![5]);
        assert!(violations[0].message.contains("900000000000000204"));
    }

    #[test]
    fn check_5_reports_id_in_source_only() {
        let text = valid_meeting().replace(
            SOURCE_204,
            &format!("{SOURCE_204}  - kakao:900000000000000301:1\n"),
        );
        let violations = check_with(MEETING_PATH, &text);
        assert_eq!(checks(&violations), vec![5]);
        assert!(violations[0].message.contains("kakao:900000000000000301:1"));
    }

    #[test]
    fn check_5_ignores_ids_inside_code_fences() {
        let text = format!(
            "{}\n```\n`discord:900000000000000999`\n```\n",
            valid_meeting()
        );
        assert!(!checks(&check_with(MEETING_PATH, &text)).contains(&5));
    }

    #[test]
    fn check_5_ignores_ids_inside_wiki_links() {
        let text = format!("{}\n`[[discord:900000000000000999]]`\n", valid_meeting());
        assert!(!checks(&check_with(MEETING_PATH, &text)).contains(&5));
    }

    #[test]
    fn check_5_ignores_paths_and_placeholders_in_backticks() {
        let text = format!(
            "{}\n`crates/llm-wiki/src/main.rs:12` 와 `<source>:<external_id>`\n",
            valid_meeting()
        );
        assert!(!checks(&check_with(MEETING_PATH, &text)).contains(&5));
    }

    #[test]
    fn check_5_passes_when_body_and_source_match() {
        assert!(checks(&check_with(MEETING_PATH, &valid_meeting())).is_empty());
    }

    /// The sample decision with `from` replaced by `to`. Panics when `from` is not in the sample.
    fn decision_with(from: &str, to: &str) -> String {
        assert!(SAMPLE_DECISION.contains(from), "sample lacks {from:?}");
        SAMPLE_DECISION.replacen(from, to, 1)
    }

    /// Checks `text` at `rel_path` as a rewrite. `shown` holds the notes whose full text was in the
    /// prompt, `wiki` the paths in the wiki, `deleted` the source ids deleted in the batch.
    fn check_rewrite_of(
        rel_path: &str,
        text: &str,
        shown: &ExistingNotes,
        wiki: &[&str],
        deleted: &[&str],
    ) -> Vec<Violation> {
        let sources = all_sources();
        let existing = StemMap::new();
        let batch = batch_stems();
        let no_facts = FactMap::new();
        let wiki_paths: BTreeSet<String> = wiki.iter().map(|p| (*p).to_owned()).collect();
        let deleted_ids: HashSet<SourceId> = deleted
            .iter()
            .map(|raw| SourceId::parse(raw).expect("test id"))
            .collect();
        let ctx = ValidationContext {
            allowed_sources: &sources,
            existing_stems: &existing,
            batch_stems: &batch,
            existing_facts: &no_facts,
            batch_facts: &no_facts,
            updatable_notes: shown,
            wiki_paths: &wiki_paths,
            deleted_sources: &deleted_ids,
            earlier_paths: &BTreeSet::new(),
        };
        validate_note(rel_path, text, &ctx)
    }

    /// The shown notes for a rewrite of `DECISION_PATH` whose old text is `old`.
    fn shown_decision(old: &str) -> ExistingNotes {
        let mut shown = ExistingNotes::new();
        shown.insert(
            DECISION_PATH.to_owned(),
            existing_note_of(old).expect("old text parses"),
        );
        shown
    }

    /// Check 13 violations only. Other checks may fire on the same text and are not asserted here.
    fn rewrite_violations(text: &str, old: &str) -> Vec<Violation> {
        check_rewrite_of(
            DECISION_PATH,
            text,
            &shown_decision(old),
            &[DECISION_PATH],
            &[],
        )
        .into_iter()
        .filter(|v| v.check == 13)
        .collect()
    }

    #[test]
    fn rewrite_of_shown_note_without_changes_has_no_check_13() {
        assert!(rewrite_violations(SAMPLE_DECISION, SAMPLE_DECISION).is_empty());
    }

    #[test]
    fn rewrite_of_note_not_shown_in_full_is_rejected() {
        let v = check_rewrite_of(
            DECISION_PATH,
            SAMPLE_DECISION,
            &ExistingNotes::new(),
            &[DECISION_PATH],
            &[],
        );
        assert!(v.iter().any(|v| v.check == 13));
    }

    #[test]
    fn rewrite_dropping_a_source_is_rejected() {
        let text = decision_with("  - discord:900000000000000103\n", "");
        let v = rewrite_violations(&text, SAMPLE_DECISION);
        assert!(!v.is_empty());
        assert!(v[0].message.contains("discord:900000000000000103"));
    }

    #[test]
    fn rewrite_dropping_only_a_deleted_source_is_allowed() {
        let text = decision_with("  - discord:900000000000000103\n", "");
        let v = check_rewrite_of(
            DECISION_PATH,
            &text,
            &shown_decision(SAMPLE_DECISION),
            &[DECISION_PATH],
            &["discord:900000000000000103"],
        );
        assert!(!v.iter().any(|v| v.check == 13));
    }

    #[test]
    fn rewrite_changing_created_is_rejected() {
        let text = decision_with("created: 2026-11-02", "created: 2026-10-30");
        assert!(!rewrite_violations(&text, SAMPLE_DECISION).is_empty());
    }

    #[test]
    fn rewrite_changing_type_is_rejected() {
        let text = decision_with("type: decision", "type: topic");
        assert!(!rewrite_violations(&text, SAMPLE_DECISION).is_empty());
    }

    #[test]
    fn rewrite_changing_supersedes_is_rejected() {
        let text = decision_with("supersedes: []", "supersedes:\n  - \"[[2026-10-01-old]]\"");
        assert!(!rewrite_violations(&text, SAMPLE_DECISION).is_empty());
    }

    #[test]
    fn rewrite_changing_superseded_by_is_rejected() {
        let text = decision_with(
            "superseded_by: null",
            "superseded_by: \"[[2026-12-01-new]]\"",
        );
        assert!(!rewrite_violations(&text, SAMPLE_DECISION).is_empty());
    }

    #[test]
    fn rewrite_promoting_draft_to_active_is_allowed() {
        let old = decision_with("status: active", "status: draft");
        assert!(rewrite_violations(SAMPLE_DECISION, &old).is_empty());
    }

    #[test]
    fn rewrite_demoting_active_to_draft_is_rejected() {
        let text = decision_with("status: active", "status: draft");
        assert!(!rewrite_violations(&text, SAMPLE_DECISION).is_empty());
    }

    #[test]
    fn rewrite_marking_active_as_superseded_is_rejected() {
        let text = decision_with("status: active", "status: superseded");
        assert!(!rewrite_violations(&text, SAMPLE_DECISION).is_empty());
    }

    #[test]
    fn new_note_at_unused_path_is_not_checked_by_check_13() {
        let text = decision_with("created: 2026-11-02", "created: 2026-10-30");
        let v = check_rewrite_of(DECISION_PATH, &text, &ExistingNotes::new(), &[], &[]);
        assert!(!v.iter().any(|v| v.check == 13));
    }

    #[test]
    fn existing_note_of_reads_check_13_fields() {
        let note = existing_note_of(SAMPLE_DECISION).expect("sample parses");
        assert_eq!(note.status, "active");
        assert_eq!(note.sources.len(), 3);
        assert_eq!(note.supersedes, Value::Sequence(Vec::new()));
        assert_eq!(note.superseded_by, Value::Null);
    }
}
