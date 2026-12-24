//! One wiki generation run, from the change input to one git commit.
//!
//! Order of a run:
//! 1. Take the run lock ([`RunLock`]) and read `last_seq`.
//! 2. Record the start in the run log ([`Runs`]).
//! 3. Read the changes after `last_seq`, group them, and scan the wiki folder.
//! 4. Ask the model for each group, in order. One group that still fails stops the run.
//! 5. Write the notes, apply the deletions, the supersessions and the edit marks, and commit the
//!    notes, the edited notes and `last_seq` in one commit. Nothing is pushed.
//!
//! Steps 1 to 4 change no file. A run with no input stops after step 2 and makes no commit.
//!
//! # Failure during step 5
//!
//! - A write of planned files puts back the files it wrote in that call when a later file of the
//!   same call fails. An old file gets its old text back, and a new file is removed. A file that
//!   cannot be put back is named in the error. A write call that finished before the failure
//!   stays written.
//! - When the commit fails, the run unstages only the paths it staged in this run, with
//!   `git reset -q -- <paths>`. It puts the old `last_seq` back. Nothing else is reset, and no
//!   file is deleted for this.
//! - When the commit was made before the failure (`HEAD` moved), nothing is undone. `last_seq`
//!   keeps its new value.
//!
//! `last_seq` is not moved when the commit fails, so the next run reads the same input again.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io;
use std::path::PathBuf;

use llm_verify::SourceId;

use crate::deletions::{DeletionError, plan_deletions};
use crate::edits::{EditError, index_without_paths, plan_edits};
use crate::generate::{
    GenerateConfig, GenerateError, GroupOutcome, GroupScope, ProposedNote, RunContext,
    generate_group, stem_of,
};
use crate::gitops::{GitError, commit_wiki};
use crate::group::{Batch, Group, GroupConfig, group};
use crate::index::{ScanError, WikiIndex, note_meta};
use crate::input::{ChangeRecord, ChangeSource, InputError};
use crate::lock::{LockError, RunLock};
use crate::model::NoteModel;
use crate::note::parse_note;
use crate::prompt::civil_from_days;
use crate::prompt::with_meeting_rules;
use crate::runs::{ErrorKind, Outcome, RunId, RunSummary, Runs, RunsError};
use crate::state::{StateError, read_last_seq};
use crate::supersede::{SupersedeError, plan_disk_supersessions, supersede_text};
use crate::todo_outbox::{self, OutboxError};
use crate::tools::SkipReason;
use crate::validate::{Violation, facts_of};
use crate::write::{Pending, WriteError, check_notes};

/// Default number of change records read in one run.
pub const DEFAULT_INPUT_LIMIT: usize = 500;

/// The source, the model and the run log that one run uses.
pub struct RunDeps<S, M> {
    pub source: S,
    pub model: M,
    pub runs: Runs,
}

/// Settings for one run. The caller reads `claude_md`, `today` and the clock.
#[derive(Debug, Clone)]
pub struct RunConfig {
    /// Top of the wiki git repository. Notes, `last_seq` and the lock live under it.
    pub wiki_root: PathBuf,
    /// Full text of the wiki's `CLAUDE.md`.
    pub claude_md: String,
    /// Text of `<wiki>/rules/meeting-notes.md`, added to the prompt of Notion groups only.
    /// `None` when it cannot be read; a run with a Notion group then stops before any model call.
    pub meeting_rules: Option<String>,
    /// Most change records read in one run.
    pub input_limit: usize,
    pub group: GroupConfig,
    pub generate: GenerateConfig,
    /// Most existing notes listed in the prompt. Replaces `generate.index_limit`.
    pub index_limit: usize,
    /// UTC date as `YYYY-MM-DD`. Used to mark orphaned notes.
    pub today: String,
    /// Returns the current UTC time for the run log. See [`utc_timestamp`].
    pub clock: fn() -> String,
}

/// Counts and sequence numbers of a run that finished.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunReport {
    /// Groups handed to the model.
    pub groups: u64,
    /// Notes written in the commit.
    pub notes_written: u64,
    /// Groups where the model proposed `skip_group`. Same as `skips.len()`.
    pub groups_skipped: u64,
    /// Each skipped group with its reason, in group order. Stored in `run_skips`.
    pub skips: Vec<(String, SkipReason)>,
    /// Deleted messages whose sources were removed from the notes.
    pub deletions_applied: u64,
    /// Edited notes that have no source left.
    pub orphaned: u64,
    /// Old notes marked `superseded` by a new note in this run.
    pub superseded: u64,
    /// Notes marked `draft` or flagged for a changed or partly deleted source in this run. Each
    /// note counts once, even when both steps marked it.
    pub flagged: u64,
    /// Smallest `seq` read in this run. `None` when the input was empty.
    pub from_seq: Option<u64>,
    /// Largest `seq` read in this run. `None` when the input was empty.
    pub to_seq: Option<u64>,
    /// Number of wiki files skipped or flagged by the scan. Same as `scan_problems.len()`.
    pub scan_errors: u64,
    /// Each scan problem, sorted by path. Only the path and the kind are kept, never file text.
    pub scan_problems: Vec<ScanError>,
    /// `true` when the commit was made but the run log row could not be finished.
    pub run_log_failed: bool,
    /// `Some` when a group failed and the run committed only the groups before the cut. The
    /// caller must still treat the run as failed. `None` when every group was handled.
    pub stopped: Option<Stop>,
}

/// Why a run stopped at one group but still committed the groups before it.
/// Carries the group key and check numbers only, never message or note text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stop {
    /// Quota, key or budget.
    ModelStopped,
    /// The model call for the group failed.
    ModelFailed { group_key: String },
    /// Every attempt for the group failed the checks.
    Validation { group_key: String, checks: Vec<u8> },
}

impl Stop {
    /// The error the run would have returned without the partial commit.
    pub fn into_error(self) -> RunError {
        match self {
            Stop::ModelStopped => RunError::ModelStopped,
            Stop::ModelFailed { group_key } => RunError::ModelFailed { group_key },
            Stop::Validation { group_key, checks } => {
                RunError::ValidationFailed { group_key, checks }
            }
        }
    }

    /// `None` for errors that are not a stop at one group.
    fn from_error(err: &RunError) -> Option<Self> {
        match err {
            RunError::ModelStopped => Some(Stop::ModelStopped),
            RunError::ModelFailed { group_key } => Some(Stop::ModelFailed {
                group_key: group_key.clone(),
            }),
            RunError::ValidationFailed { group_key, checks } => Some(Stop::Validation {
                group_key: group_key.clone(),
                checks: checks.clone(),
            }),
            _ => None,
        }
    }
}

/// Why a run stopped. No variant carries message, note or key text.
#[derive(Debug, thiserror::Error)]
pub enum RunError {
    /// Another run holds the lock. Nothing was changed.
    #[error("cannot take run lock")]
    Lock(#[from] LockError),
    /// `last_seq` could not be read. Nothing was changed.
    #[error("cannot read last_seq")]
    State(#[from] StateError),
    /// The run log could not be written.
    #[error("run log error")]
    Runs(#[from] RunsError),
    /// The change input could not be read or grouped.
    #[error("input error")]
    Input(#[from] InputError),
    /// A Notion group needs the meeting-notes rules and they could not be read. Nothing was changed.
    #[error("meeting-notes rules missing for a notion group")]
    MeetingRulesMissing,
    /// The wiki folder could not be scanned.
    #[error("cannot scan wiki folder")]
    Scan(#[source] io::Error),
    /// The model call failed in a way that retrying later does not fix. Quota, key or budget.
    #[error("model call stopped the run")]
    ModelStopped,
    /// The model call for one group failed. The group can be tried in a later run.
    #[error("model call failed for group {group_key}")]
    ModelFailed { group_key: String },
    /// Every attempt for one group failed the checks. `checks` are the check numbers of the
    /// last attempt.
    #[error("proposals failed validation for group {group_key}")]
    ValidationFailed { group_key: String, checks: Vec<u8> },
    /// The notes could not be written. Some notes may be written already.
    #[error(transparent)]
    Write(#[from] WriteError),
    /// The deletions could not be applied. Some notes may be edited already.
    #[error(transparent)]
    Deletion(#[from] DeletionError),
    /// The supersessions could not be applied. Some notes may be edited already.
    #[error(transparent)]
    Supersede(#[from] SupersedeError),
    /// The edit marks could not be applied. Some notes may be edited already.
    #[error(transparent)]
    Edit(#[from] EditError),
    /// The commit could not be made.
    #[error(transparent)]
    Git(#[from] GitError),
    /// The to-do outbox could not be written after the commit. The next write of a note
    /// catches the rows up. Some notes are committed already.
    #[error(transparent)]
    Outbox(#[from] OutboxError),
}

/// Runs one generation pass. See the module doc for the order of steps.
///
/// Returns [`RunReport`] when the commit was made, or when the input was empty.
/// Each run writes exactly one `runs` row. A failed run writes `failed` or `stopped` with the
/// group key and check numbers. The original error is returned even when that row cannot be
/// written. The run lock is released when this function returns.
pub async fn run_once<S: ChangeSource, M: NoteModel>(
    deps: &RunDeps<S, M>,
    cfg: &RunConfig,
) -> Result<RunReport, RunError> {
    let _lock = RunLock::acquire(&cfg.wiki_root)?;
    let last_seq = read_last_seq(&cfg.wiki_root)?;
    let run = deps.runs.start(&(cfg.clock)(), last_seq)?;
    match execute(deps, cfg, last_seq, run).await {
        Ok(mut report) => {
            // The commit is already made, so a failed run-log write must not fail the run.
            report.run_log_failed = deps
                .runs
                .finish(run, &success_summary(cfg, &report))
                .is_err();
            Ok(report)
        }
        Err(err) => {
            // The row keeps a NULL outcome when this write fails. That marks the run unfinished.
            let _ = deps.runs.finish(run, &failure_summary(cfg, &err));
            Err(err)
        }
    }
}

async fn execute<S: ChangeSource, M: NoteModel>(
    deps: &RunDeps<S, M>,
    cfg: &RunConfig,
    last_seq: u64,
    run: RunId,
) -> Result<RunReport, RunError> {
    let records = deps.source.fetch(last_seq, cfg.input_limit)?;
    if records.is_empty() {
        return Ok(RunReport::default());
    }
    let from_seq = records.iter().map(|r| r.seq).min();
    let edited = edited_source_ids(&records);
    let mut batch = group(&records, &cfg.group)?;
    sort_groups_by_first_seq(&mut batch.groups);
    if cfg.meeting_rules.is_none() && batch.groups.iter().any(is_notion) {
        return Err(RunError::MeetingRulesMissing);
    }
    let mut to_seq = batch.max_seq.unwrap_or(last_seq);
    let mut deletion_ids = batch.deletions.clone();
    let mut groups_handled = batch.groups.len();
    let mut edited = edited;
    let index = WikiIndex::scan(&cfg.wiki_root).map_err(RunError::Scan)?;

    let mut generate_cfg = cfg.generate.clone();
    generate_cfg.index_limit = cfg.index_limit;
    // Order: generate every group, plan the notes, deletions, supersessions and edit marks, write
    // all planned files, then commit. Every planning step runs before the first file is written,
    // so a failing step leaves the wiki folder as it was.
    let Generated {
        mut notes,
        mut note_groups,
        mut skips,
        skip_groups,
        writers,
        stop,
    } = generate_all(&deps.model, cfg, &batch, &index, &generate_cfg).await?;
    let mut stopped = None;
    if let Some((failed, err)) = stop {
        // Commit the groups before the failed one only when a clean cut exists. Otherwise the
        // whole run fails and writes nothing, as before.
        let ranges: Vec<(u64, u64)> = batch.groups.iter().map(group_seq_range).collect();
        let (Some((kept, safe_seq)), Some(info)) =
            (clean_cut(&ranges, failed), Stop::from_error(&err))
        else {
            return Err(err);
        };
        let keep_note: Vec<bool> = note_groups.iter().map(|g| *g < kept).collect();
        notes = retain_flags(notes, &keep_note);
        note_groups = retain_flags(note_groups, &keep_note);
        let keep_skip: Vec<bool> = skip_groups.iter().map(|g| *g < kept).collect();
        skips = retain_flags(skips, &keep_skip);
        to_seq = safe_seq;
        groups_handled = kept;
        let in_range: Vec<ChangeRecord> = records
            .iter()
            .filter(|r| r.seq <= safe_seq)
            .cloned()
            .collect();
        deletion_ids = deleted_ids_in(&in_range);
        edited = edited_source_ids(&in_range);
        stopped = Some(info);
    }
    let (superseded_in_batch, disk_pairs) = plan_supersessions(&mut notes, &index, &cfg.today)?;

    let written = check_notes(&cfg.wiki_root, &notes)?;
    let mut pending = Pending::default();
    for (note, rel) in notes.iter().zip(&written) {
        pending.insert(rel.clone(), note.content.clone());
    }
    let deletion = plan_deletions(
        &cfg.wiki_root,
        &index,
        &deletion_ids,
        &cfg.today,
        &mut pending,
    )?;
    let supersession =
        plan_disk_supersessions(&cfg.wiki_root, &disk_pairs, &cfg.today, &mut pending)?;
    let superseded = superseded_in_batch + supersession.edited.len() as u64;
    // The writer of a note saw the edited messages of its own group. The edit step marks the rest.
    let written_notes: Vec<WrittenNote> = notes
        .iter()
        .zip(&written)
        .map(|(note, rel)| WrittenNote {
            path: rel.clone(),
            text: pending.get(rel).unwrap_or_default().to_owned(),
            seen: writers.get(&note.path).cloned().unwrap_or_default(),
        })
        .collect();
    let edit_index = index_for_edits(&index, &written_notes);
    let edits = plan_edits(
        &cfg.wiki_root,
        &edit_index,
        &edited,
        &cfg.today,
        &mut pending,
    )?;
    pending.write_all(&cfg.wiki_root, |path, source| WriteError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let flagged = flagged_paths(&deletion.partial, &edits.flagged);

    let paths = collect_commit_paths(
        &written,
        &deletion.edited,
        &supersession.edited,
        &edits.flagged,
    );
    let deletions_applied = deletion_ids.len() as u64;
    let notes_written = written.len() as u64;
    let message = commit_message(notes_written, deletions_applied, from_seq, to_seq);
    commit_wiki(&cfg.wiki_root, &paths, to_seq, &message)?;
    // Only after the commit: the rows say the notes are committed.
    let projects = note_projects(&written, &note_groups, &batch);
    let committed: Vec<(PathBuf, Option<String>)> = paths
        .iter()
        .map(|path| (path.clone(), projects.get(path).cloned().flatten()))
        .collect();
    todo_outbox::write_after_commit(&deps.runs, run, &cfg.wiki_root, &committed, &(cfg.clock)())?;

    Ok(RunReport {
        groups: groups_handled as u64,
        notes_written,
        groups_skipped: skips.len() as u64,
        skips,
        deletions_applied,
        orphaned: deletion.orphaned.len() as u64,
        superseded,
        flagged: flagged.len() as u64,
        from_seq,
        to_seq: Some(to_seq),
        scan_errors: index.errors.len() as u64,
        scan_problems: index.errors.clone(),
        run_log_failed: false,
        stopped,
    })
}

/// Project of each written note: the most frequent non-empty `project` of the records of the
/// groups that wrote it. A tie goes to the smaller name. `None` when no record has a project.
fn note_projects(
    written: &[PathBuf],
    note_groups: &[usize],
    batch: &Batch,
) -> HashMap<PathBuf, Option<String>> {
    let mut counts: HashMap<PathBuf, std::collections::BTreeMap<String, usize>> = HashMap::new();
    for (path, group) in written.iter().zip(note_groups) {
        let entry = counts.entry(path.clone()).or_default();
        for record in &batch.groups[*group].records {
            if let Some(project) = record.project.as_deref().filter(|p| !p.is_empty()) {
                *entry.entry(project.to_owned()).or_default() += 1;
            }
        }
    }
    counts
        .into_iter()
        .map(|(path, by_name)| {
            let best = by_name
                .into_iter()
                .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
                .map(|(name, _)| name);
            (path, best)
        })
        .collect()
}

/// Orders the groups by their smallest `seq`. The grouping step orders them by channel and time,
/// and time order differs from `seq` order (old records are edited, repos are imported one by
/// one). Asking the model in `seq` order lets a run that stops at one group still commit the
/// groups before it. The sort is stable, so groups with the same smallest `seq` keep their order.
fn sort_groups_by_first_seq(groups: &mut [Group]) {
    groups.sort_by_key(|g| group_seq_range(g).0);
}

/// Smallest and largest `seq` of one group. A group always holds a record.
fn group_seq_range(group: &Group) -> (u64, u64) {
    let min = group.records.iter().map(|r| r.seq).min().unwrap_or(0);
    let max = group.records.iter().map(|r| r.seq).max().unwrap_or(0);
    (min, max)
}

/// Where a stopped run may still commit. Pure.
///
/// `ranges[i]` is the `(smallest, largest)` `seq` of group `i`, in the order the groups were
/// asked. `failed` is the index of the group that failed. Groups are not in `seq` order, so the
/// groups before `failed` may share `seq` values with it or with later groups.
///
/// Returns `(kept, safe_seq)`: commit groups `0..kept` and move `last_seq` to `safe_seq`. The cut
/// is clean when every `seq` of the kept groups is below every `seq` of the other groups. Then
/// no record of an uncommitted group is at or below `safe_seq`, so the next run reads it again.
/// `None` when no cut leaves at least one group, so nothing is committed.
fn clean_cut(ranges: &[(u64, u64)], failed: usize) -> Option<(usize, u64)> {
    for kept in (1..=failed.min(ranges.len().saturating_sub(1))).rev() {
        let prefix_max = ranges[..kept].iter().map(|r| r.1).max()?;
        let suffix_min = ranges[kept..].iter().map(|r| r.0).min()?;
        if prefix_max < suffix_min {
            return Some((kept, suffix_min - 1));
        }
    }
    None
}

/// Keeps the items whose flag is `true`. `flags` has one entry per item.
fn retain_flags<T>(items: Vec<T>, flags: &[bool]) -> Vec<T> {
    items
        .into_iter()
        .zip(flags)
        .filter(|(_, keep)| **keep)
        .map(|(item, _)| item)
        .collect()
}

/// Sources of the deleted records in `records`, ordered by `seq`. Same rule as the grouping step.
fn deleted_ids_in(records: &[ChangeRecord]) -> Vec<SourceId> {
    let mut deleted: Vec<&ChangeRecord> = records.iter().filter(|r| r.deleted).collect();
    deleted.sort_by_key(|r| r.seq);
    deleted
        .into_iter()
        .filter_map(|r| SourceId::parse(&r.source_id))
        .collect()
}

/// Paths for the one commit of a run: the written notes, then the notes edited by each step.
/// Sorted, each path once.
fn collect_commit_paths(
    written: &[PathBuf],
    deletion_edited: &[PathBuf],
    supersession_edited: &[PathBuf],
    edits_flagged: &[PathBuf],
) -> Vec<PathBuf> {
    written
        .iter()
        .chain(deletion_edited)
        .chain(supersession_edited)
        .chain(edits_flagged)
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// Notes flagged in this run: those that lost some sources and those with edited sources.
/// A note in both lists is returned once.
fn flagged_paths(deletion_partial: &[PathBuf], edits_flagged: &[PathBuf]) -> BTreeSet<PathBuf> {
    deletion_partial
        .iter()
        .chain(edits_flagged)
        .cloned()
        .collect()
}

/// Commit message of a run: notes written, deletions applied and the `seq` range.
fn commit_message(
    notes_written: u64,
    deletions_applied: u64,
    from_seq: Option<u64>,
    to_seq: u64,
) -> String {
    format!(
        "wiki: 노트 {notes_written}개 반영, 삭제 {deletions_applied}건 (seq {}..{to_seq})",
        from_seq.unwrap_or(to_seq)
    )
}

/// The source ids of the messages that were edited and not deleted, in `records` order.
/// Ids that do not parse are left out.
fn edited_source_ids(records: &[ChangeRecord]) -> Vec<SourceId> {
    records
        .iter()
        .filter(|r| r.edited_at.is_some() && !r.deleted)
        .filter_map(|r| SourceId::parse(&r.source_id))
        .collect()
}

/// Finds the supersessions that the proposed notes name (`supersedes`).
///
/// An old note that this run proposes is edited in `notes` in memory, before anything is written.
/// Any other old note is returned as a pair for [`apply_supersessions`]. Returns the number of
/// proposed notes that were edited, and those pairs.
fn plan_supersessions(
    notes: &mut [ProposedNote],
    index: &WikiIndex,
    today: &str,
) -> Result<(u64, Vec<(PathBuf, String)>), RunError> {
    let pairs: Vec<(String, String)> = notes
        .iter()
        .flat_map(|note| {
            let new_stem = stem_of(&note.path);
            facts_of(&note.content)
                .map(|facts| facts.supersedes)
                .unwrap_or_default()
                .into_iter()
                .map(move |old| (old, new_stem.clone()))
                .collect::<Vec<_>>()
        })
        .collect();
    let disk_stems = index.file_stems();
    let mut edited_in_batch = 0;
    let mut on_disk = Vec::new();
    for (old, new_stem) in pairs {
        if let Some(note) = notes.iter_mut().find(|n| stem_of(&n.path) == old) {
            let path = PathBuf::from(&note.path);
            if let Some(text) =
                supersede_text(&note.content, &new_stem, today).map_err(|fault| fault.at(&path))?
            {
                note.content = text;
                edited_in_batch += 1;
            }
        } else {
            let rel = disk_stems.get(&old).ok_or(SupersedeError::UnknownStem)?;
            on_disk.push((PathBuf::from(rel), new_stem));
        }
    }
    Ok((edited_in_batch, on_disk))
}

/// Asks the model for every group, in order. Returns the notes to write and the skipped groups
/// with their reasons.
///
/// Writes nothing. The first group that fails stops the loop and is returned in `stop`. The
/// caller decides whether the groups before it can still be committed.
async fn generate_all<M: NoteModel>(
    model: &M,
    cfg: &RunConfig,
    batch: &Batch,
    index: &WikiIndex,
    generate_cfg: &GenerateConfig,
) -> Result<Generated, RunError> {
    let mut ctx = RunContext::default();
    let deleted: HashSet<SourceId> = batch.deletions.iter().cloned().collect();
    let scope = GroupScope {
        index,
        wiki_root: &cfg.wiki_root,
        deleted: &deleted,
    };
    let mut notes: Vec<ProposedNote> = Vec::new();
    let mut note_groups: Vec<usize> = Vec::new();
    let mut skips: Vec<(String, SkipReason)> = Vec::new();
    let mut skip_groups: Vec<usize> = Vec::new();
    let mut writers: HashMap<String, HashSet<SourceId>> = HashMap::new();
    let mut stop: Option<(usize, RunError)> = None;
    for (index_of_group, group) in batch.groups.iter().enumerate() {
        let key = group_key(group);
        let claude_md = rules_for(cfg, group);
        match generate_group(model, &claude_md, group, &scope, &ctx, generate_cfg).await {
            Ok(GroupOutcome::Notes(found)) => {
                let group_edited: HashSet<SourceId> =
                    edited_source_ids(&group.records).into_iter().collect();
                for note in found {
                    // Check 1 refuses a later proposal to this path, so no note is replaced here.
                    ctx.extra_stems
                        .insert(stem_of(&note.path), note.path.clone());
                    if let Some(facts) = facts_of(&note.content) {
                        ctx.extra_facts.insert(stem_of(&note.path), facts);
                    }
                    writers.insert(note.path.clone(), group_edited.clone());
                    notes.push(note);
                    note_groups.push(index_of_group);
                }
            }
            Ok(GroupOutcome::Skipped { reason }) => {
                skips.push((key, reason));
                skip_groups.push(index_of_group);
            }
            Err(GenerateError::Model(err)) if err.is_run_fatal() => {
                stop = Some((index_of_group, RunError::ModelStopped));
                break;
            }
            Err(GenerateError::Model(_)) => {
                stop = Some((index_of_group, RunError::ModelFailed { group_key: key }));
                break;
            }
            Err(GenerateError::ValidationFailed { violations, .. }) => {
                let err = RunError::ValidationFailed {
                    group_key: key,
                    checks: check_numbers(&violations),
                };
                stop = Some((index_of_group, err));
                break;
            }
        }
    }
    Ok(Generated {
        notes,
        note_groups,
        skips,
        skip_groups,
        writers,
        stop,
    })
}

/// What [`generate_all`] returns.
struct Generated {
    notes: Vec<ProposedNote>,
    /// Index of the group that wrote each note, one entry per note.
    note_groups: Vec<usize>,
    skips: Vec<(String, SkipReason)>,
    /// Index of the skipped group, one entry per skip.
    skip_groups: Vec<usize>,
    /// For each note path: the edited source ids that the group which wrote the note held.
    writers: HashMap<String, HashSet<SourceId>>,
    /// The index of the group that failed and why. Groups after it were not asked.
    stop: Option<(usize, RunError)>,
}

/// A note that this run writes: its path, its text after every planning step, and the edited
/// source ids its writer group held.
struct WrittenNote {
    path: PathBuf,
    text: String,
    seen: HashSet<SourceId>,
}

/// The index that the edit step reads. Notes that this run writes are read from their final text.
/// Only the edited sources that their writer did not see stay as their sources, so the edit mark
/// is still added when a note cites an edit its writer never saw. Other notes come from `index`.
fn index_for_edits(index: &WikiIndex, written: &[WrittenNote]) -> WikiIndex {
    let paths: BTreeSet<PathBuf> = written.iter().map(|note| note.path.clone()).collect();
    let mut out = index_without_paths(index, &paths);
    for note in written {
        let Ok(parsed) = parse_note(&note.text) else {
            continue;
        };
        let rel = note.path.to_string_lossy().replace('\\', "/");
        let stem = note
            .path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut meta = note_meta(rel, stem, &parsed);
        meta.sources.retain(|id| !note.seen.contains(id));
        out.notes.push(meta);
    }
    out
}

/// `<source>:<channel_id>:<first seq>`. The first seq is the smallest `seq` in the group.
fn is_notion(group: &Group) -> bool {
    group.key.source == "notion"
}

/// The rules text for `group`'s prompt: `CLAUDE.md`, plus the meeting-notes rules for Notion.
fn rules_for(cfg: &RunConfig, group: &Group) -> String {
    match cfg.meeting_rules.as_deref() {
        Some(rules) if is_notion(group) => with_meeting_rules(&cfg.claude_md, rules),
        _ => cfg.claude_md.clone(),
    }
}

fn group_key(group: &Group) -> String {
    let first = group.records.iter().map(|r| r.seq).min().unwrap_or(0);
    format!("{}:{}:{first}", group.key.source, group.key.channel_id)
}

/// Sorted, unique check numbers of the violations.
fn check_numbers(violations: &[Violation]) -> Vec<u8> {
    violations
        .iter()
        .map(|v| v.check)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn success_summary(cfg: &RunConfig, report: &RunReport) -> RunSummary {
    // A run that committed part of its groups and then stopped keeps its counts and also records
    // the failure, so the run log shows both.
    let failure = report
        .stopped
        .clone()
        .map(|stop| failure_summary(cfg, &stop.into_error()));
    let mut summary = RunSummary {
        finished_at: (cfg.clock)(),
        to_seq: report.to_seq,
        groups: report.groups,
        notes_written: report.notes_written,
        groups_skipped: report.groups_skipped,
        deletions_applied: report.deletions_applied,
        orphaned: report.orphaned,
        superseded: report.superseded,
        flagged: report.flagged,
        scan_errors: report.scan_errors,
        outcome: Outcome::Ok,
        failure_group_key: None,
        failure_checks: Vec::new(),
        error_kind: None,
        skips: report.skips.clone(),
    };
    if let Some(failure) = failure {
        summary.outcome = failure.outcome;
        summary.failure_group_key = failure.failure_group_key;
        summary.failure_checks = failure.failure_checks;
        summary.error_kind = failure.error_kind;
    }
    summary
}

fn failure_summary(cfg: &RunConfig, err: &RunError) -> RunSummary {
    let (outcome, kind, group_key, checks) = match err {
        RunError::ModelStopped => (Outcome::Stopped, ErrorKind::Model, None, Vec::new()),
        RunError::ModelFailed { group_key } => (
            Outcome::Failed,
            ErrorKind::Model,
            Some(group_key.clone()),
            Vec::new(),
        ),
        RunError::ValidationFailed { group_key, checks } => (
            Outcome::Failed,
            ErrorKind::Validation,
            Some(group_key.clone()),
            checks.clone(),
        ),
        RunError::Write(_) => (Outcome::Failed, ErrorKind::Write, None, Vec::new()),
        RunError::Deletion(_) => (Outcome::Failed, ErrorKind::Deletion, None, Vec::new()),
        RunError::Supersede(_) => (Outcome::Failed, ErrorKind::Supersede, None, Vec::new()),
        RunError::Edit(_) => (Outcome::Failed, ErrorKind::Edit, None, Vec::new()),
        RunError::Outbox(_) => (Outcome::Failed, ErrorKind::Outbox, None, Vec::new()),
        RunError::Git(_) => (Outcome::Failed, ErrorKind::Git, None, Vec::new()),
        RunError::State(_) => (Outcome::Failed, ErrorKind::State, None, Vec::new()),
        RunError::Lock(_)
        | RunError::Runs(_)
        | RunError::Input(_)
        | RunError::Scan(_)
        | RunError::MeetingRulesMissing => (Outcome::Failed, ErrorKind::Other, None, Vec::new()),
    };
    RunSummary {
        finished_at: (cfg.clock)(),
        to_seq: None,
        groups: 0,
        notes_written: 0,
        groups_skipped: 0,
        deletions_applied: 0,
        orphaned: 0,
        superseded: 0,
        flagged: 0,
        // The scan result is not known when the run fails early, so no count is stored.
        scan_errors: 0,
        outcome,
        failure_group_key: group_key,
        failure_checks: checks,
        error_kind: Some(kind),
        skips: Vec::new(),
    }
}

/// `YYYY-MM-DD` in UTC for Unix seconds. Use it for [`RunConfig::today`].
pub fn utc_date(unix_secs: i64) -> String {
    let (year, month, day) = civil_from_days(unix_secs.div_euclid(86_400));
    format!("{year:04}-{month:02}-{day:02}")
}

/// `YYYY-MM-DDTHH:MM:SSZ` in UTC for Unix seconds. Used as the run log time.
pub fn utc_timestamp(unix_secs: i64) -> String {
    let secs = unix_secs.rem_euclid(86_400);
    format!(
        "{}T{:02}:{:02}:{:02}Z",
        utc_date(unix_secs),
        secs / 3600,
        secs % 3600 / 60,
        secs % 60
    )
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    // GroupKey is not imported in the parent module, so import it here.
    use crate::deletions::SourceNotes;
    use crate::group::GroupKey;

    // Path helper for the pure path tests.
    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    // One change record with fixed fields, only the tested ones change.
    fn change(seq: u64, source_id: &str, edited: bool, deleted: bool) -> ChangeRecord {
        ChangeRecord {
            seq,
            source_id: source_id.to_owned(),
            channel_id: "c1".to_owned(),
            channel_name: "general".to_owned(),
            parent_channel_id: None,
            author_name: "홍".to_owned(),
            ts: 1_700_000_000,
            text: "내용".to_owned(),
            url: String::new(),
            edited_at: if edited { Some(1_700_000_100) } else { None },
            deleted,
            batch_id: None,
            project: None,
        }
    }

    // RunConfig with a fixed clock, for the summary tests.
    fn cfg() -> RunConfig {
        RunConfig {
            wiki_root: p("wiki"),
            claude_md: String::new(),
            meeting_rules: Some(String::new()),
            input_limit: DEFAULT_INPUT_LIMIT,
            group: GroupConfig::default(),
            generate: GenerateConfig::default(),
            index_limit: 200,
            today: "2026-12-02".to_owned(),
            clock: || "2026-12-02T00:00:00Z".to_owned(),
        }
    }

    /// A note text that cites `discord:2`, with `status: active`.
    const CITES_2: &str = "---\ntitle: a\ntype: topic\nstatus: active\nsource: [discord:2]\nupdated: 2026-03-01\n---\n# 본문\n";

    fn written_note(seen: &[&str]) -> WrittenNote {
        WrittenNote {
            path: p("notes/topic/2026-03-01-a.md"),
            text: CITES_2.to_owned(),
            seen: seen
                .iter()
                .map(|raw| SourceId::parse(raw).expect("id"))
                .collect(),
        }
    }

    fn index_with_old_note() -> WikiIndex {
        let parsed = parse_note(CITES_2).expect("parse");
        WikiIndex {
            notes: vec![note_meta(
                "notes/topic/2026-03-01-a.md".to_owned(),
                "2026-03-01-a".to_owned(),
                &parsed,
            )],
            errors: Vec::new(),
        }
    }

    #[test]
    fn note_written_by_a_group_that_did_not_see_the_edit_is_still_marked() {
        // The writer group did not hold the edited discord:2, so the note keeps it as a source.
        let out = index_for_edits(&index_with_old_note(), &[written_note(&[])]);
        let cited = SourceNotes::from_index(&out);
        assert_eq!(
            cited.paths_for(&SourceId::parse("discord:2").expect("id")),
            ["notes/topic/2026-03-01-a.md".to_owned()]
        );
    }

    #[test]
    fn note_written_by_a_group_that_saw_the_edit_is_not_marked() {
        let out = index_for_edits(&index_with_old_note(), &[written_note(&["discord:2"])]);
        let cited = SourceNotes::from_index(&out);
        assert!(
            cited
                .paths_for(&SourceId::parse("discord:2").expect("id"))
                .is_empty()
        );
    }

    #[test]
    fn collect_commit_paths_keeps_written_path() {
        let paths = collect_commit_paths(&[p("a.md")], &[], &[], &[]);
        assert_eq!(paths, vec![p("a.md")]);
    }

    #[test]
    fn collect_commit_paths_keeps_deletion_edited_path() {
        let paths = collect_commit_paths(&[], &[p("b.md")], &[], &[]);
        assert_eq!(paths, vec![p("b.md")]);
    }

    #[test]
    fn collect_commit_paths_keeps_supersession_edited_path() {
        let paths = collect_commit_paths(&[], &[], &[p("c.md")], &[]);
        assert_eq!(paths, vec![p("c.md")]);
    }

    #[test]
    fn collect_commit_paths_keeps_edits_flagged_path() {
        let paths = collect_commit_paths(&[], &[], &[], &[p("d.md")]);
        assert_eq!(paths, vec![p("d.md")]);
    }

    #[test]
    fn collect_commit_paths_lists_each_path_once_sorted() {
        let written = [p("c.md"), p("a.md")];
        let deletion_edited = [p("a.md"), p("b.md")];
        let edits_flagged = [p("c.md")];
        let paths = collect_commit_paths(&written, &deletion_edited, &[], &edits_flagged);
        assert_eq!(paths, vec![p("a.md"), p("b.md"), p("c.md")]);
    }

    #[test]
    fn flagged_paths_counts_a_note_in_both_lists_once() {
        let set = flagged_paths(&[p("a.md"), p("b.md")], &[p("b.md"), p("c.md")]);
        let paths: Vec<PathBuf> = set.into_iter().collect();
        assert_eq!(paths, vec![p("a.md"), p("b.md"), p("c.md")]);
    }

    #[test]
    fn commit_message_with_notes_and_seq_range() {
        let message = commit_message(2, 1, Some(4), 9);
        assert_eq!(message, "wiki: 노트 2개 반영, 삭제 1건 (seq 4..9)");
    }

    #[test]
    fn commit_message_without_input_range_uses_to_seq() {
        let message = commit_message(0, 0, None, 7);
        assert_eq!(message, "wiki: 노트 0개 반영, 삭제 0건 (seq 7..7)");
    }

    #[test]
    fn edited_source_ids_skips_deleted_unedited_and_malformed() {
        let records = vec![
            change(1, "discord:900000000000000101", true, false),
            change(2, "discord:900000000000000102", true, true),
            change(3, "discord:900000000000000103", false, false),
            change(4, "nocolon", true, false),
            change(5, "discord:900000000000000105", true, false),
        ];
        let ids = edited_source_ids(&records);
        let expected = vec![
            SourceId::parse("discord:900000000000000101").expect("seq 1"),
            SourceId::parse("discord:900000000000000105").expect("seq 5"),
        ];
        assert_eq!(ids, expected);
    }

    #[test]
    fn meeting_rules_only_reach_notion_groups() {
        let mut c = cfg();
        c.claude_md = "# 위키".to_owned();
        c.meeting_rules = Some("## 처리 메모".to_owned());
        let of = |source: &str| Group {
            key: GroupKey {
                source: source.to_owned(),
                channel_id: "c1".to_owned(),
            },
            records: Vec::new(),
        };
        assert!(rules_for(&c, &of("notion")).contains("## 처리 메모"));
        assert_eq!(rules_for(&c, &of("discord")), "# 위키");
    }

    struct VecSource(Vec<ChangeRecord>);
    impl ChangeSource for VecSource {
        fn fetch(&self, _: u64, _: usize) -> Result<Vec<ChangeRecord>, InputError> {
            Ok(self.0.clone())
        }
    }

    struct NoModel;
    impl NoteModel for NoModel {
        async fn propose(
            &self,
            _: &llm_client::ChatRequest,
        ) -> Result<llm_client::ChatOutcome, crate::model::ModelError> {
            panic!("the model must not be called")
        }
    }

    #[tokio::test]
    async fn notion_group_without_meeting_rules_stops_before_the_model() {
        let dir = tempfile::tempdir().expect("dir");
        let mut c = cfg();
        c.wiki_root = dir.path().to_path_buf();
        c.meeting_rules = None;
        let mut rec = change(1, "notion:p1", false, false);
        rec.channel_id = "root".to_owned();
        let deps = RunDeps {
            source: VecSource(vec![rec]),
            model: NoModel,
            runs: Runs::open(&dir.path().join("llm.db")).expect("runs"),
        };
        let err = run_once(&deps, &c).await.expect_err("must stop");
        assert!(matches!(err, RunError::MeetingRulesMissing));
    }

    #[test]
    fn group_key_uses_smallest_seq() {
        let group = Group {
            key: GroupKey {
                source: "discord".to_owned(),
                channel_id: "c1".to_owned(),
            },
            records: vec![
                change(5, "discord:900000000000000105", false, false),
                change(3, "discord:900000000000000103", false, false),
            ],
        };
        assert_eq!(group_key(&group), "discord:c1:3");
    }

    #[test]
    fn check_numbers_are_sorted_and_unique() {
        let violations = vec![
            Violation {
                check: 6,
                message: "first".to_owned(),
            },
            Violation {
                check: 0,
                message: "second".to_owned(),
            },
            Violation {
                check: 6,
                message: "third".to_owned(),
            },
        ];
        assert_eq!(check_numbers(&violations), vec![0u8, 6u8]);
    }

    #[test]
    fn failure_summary_of_model_stop_is_stopped() {
        let summary = failure_summary(&cfg(), &RunError::ModelStopped);
        assert_eq!(summary.outcome, Outcome::Stopped);
        assert_eq!(summary.error_kind, Some(ErrorKind::Model));
        assert!(summary.failure_group_key.is_none());
        assert!(summary.failure_checks.is_empty());
    }

    #[test]
    fn failure_summary_of_validation_keeps_group_key_and_checks() {
        let err = RunError::ValidationFailed {
            group_key: "discord:c1:1".to_owned(),
            checks: vec![0u8, 6u8],
        };
        let summary = failure_summary(&cfg(), &err);
        assert_eq!(summary.outcome, Outcome::Failed);
        assert_eq!(summary.error_kind, Some(ErrorKind::Validation));
        assert_eq!(summary.failure_group_key, Some("discord:c1:1".to_owned()));
        assert_eq!(summary.failure_checks, vec![0u8, 6u8]);
    }

    #[test]
    fn clean_cut_commits_the_groups_before_the_failed_one() {
        // Group 2 fails. Groups 0 and 1 hold seq 1..=6, all below group 2 (seq 7..=9).
        let ranges = [(1, 3), (4, 6), (7, 9), (10, 12)];
        assert_eq!(clean_cut(&ranges, 2), Some((2, 6)));
    }

    #[test]
    fn clean_cut_is_none_when_the_first_group_fails() {
        let ranges = [(1, 3), (4, 6)];
        assert_eq!(clean_cut(&ranges, 0), None);
    }

    #[test]
    fn clean_cut_keeps_last_seq_below_a_later_group_with_a_small_seq() {
        // Group 3 comes after the failure in order, but holds seq 5. Group 1 (4..=8) overlaps it.
        // The only clean cut is after group 0, and last_seq stops just below seq 4.
        let ranges = [(1, 3), (4, 8), (9, 9), (5, 6)];
        assert_eq!(clean_cut(&ranges, 2), Some((1, 3)));
    }

    #[test]
    fn clean_cut_is_none_when_every_earlier_group_overlaps_the_rest() {
        // Group 0 spans seq 1..=10, so no seq below group 1 (seq 5) is safe to commit.
        let ranges = [(1, 10), (5, 6)];
        assert_eq!(clean_cut(&ranges, 1), None);
    }

    #[test]
    fn clean_cut_never_keeps_the_failed_group() {
        let ranges = [(1, 2), (3, 4), (5, 6)];
        let (kept, _) = clean_cut(&ranges, 1).expect("cut");
        assert_eq!(kept, 1);
    }

    #[test]
    fn groups_are_asked_in_order_of_their_smallest_seq() {
        let make = |channel: &str, seqs: &[u64]| Group {
            key: GroupKey {
                source: "discord".to_owned(),
                channel_id: channel.to_owned(),
            },
            records: seqs
                .iter()
                .map(|s| change(*s, &format!("discord:{s}"), false, false))
                .collect(),
        };
        // Channel order a < b < c, but the smallest seq is 5, 1, 3.
        let mut groups = vec![make("a", &[9, 5]), make("b", &[1, 8]), make("c", &[3])];
        sort_groups_by_first_seq(&mut groups);
        let order: Vec<&str> = groups.iter().map(|g| g.key.channel_id.as_str()).collect();
        assert_eq!(order, vec!["b", "c", "a"]);
    }

    #[test]
    fn retain_flags_keeps_flagged_items_in_order() {
        assert_eq!(
            retain_flags(vec!['a', 'b', 'c'], &[true, false, true]),
            vec!['a', 'c']
        );
    }

    #[test]
    fn deleted_ids_in_ignores_records_above_the_range_and_orders_by_seq() {
        let all = [
            change(9, "discord:30", false, true),
            change(3, "discord:20", false, true),
            change(4, "discord:21", false, false),
            change(2, "discord:10", false, true),
        ];
        let in_range: Vec<ChangeRecord> = all.iter().filter(|r| r.seq <= 5).cloned().collect();
        let ids: Vec<String> = deleted_ids_in(&in_range)
            .iter()
            .map(|id| id.to_string())
            .collect();
        assert_eq!(ids, vec!["discord:10".to_owned(), "discord:20".to_owned()]);
    }

    #[test]
    fn success_summary_of_a_stopped_run_keeps_counts_and_records_the_failure() {
        let report = RunReport {
            groups: 2,
            notes_written: 3,
            to_seq: Some(6),
            stopped: Some(Stop::Validation {
                group_key: "discord:c1:7".to_owned(),
                checks: vec![0],
            }),
            ..RunReport::default()
        };
        let summary = success_summary(&cfg(), &report);
        assert_eq!(summary.outcome, Outcome::Failed);
        assert_eq!(summary.to_seq, Some(6));
        assert_eq!(summary.notes_written, 3);
        assert_eq!(summary.failure_group_key, Some("discord:c1:7".to_owned()));
        assert_eq!(summary.failure_checks, vec![0u8]);
        assert_eq!(summary.error_kind, Some(ErrorKind::Validation));
    }

    #[test]
    fn stop_turns_back_into_the_same_error() {
        let err = Stop::ModelFailed {
            group_key: "g".to_owned(),
        }
        .into_error();
        assert!(matches!(err, RunError::ModelFailed { ref group_key } if group_key == "g"));
        assert!(Stop::from_error(&RunError::ModelStopped).is_some());
        assert!(Stop::from_error(&RunError::Scan(io::Error::other("x"))).is_none());
    }

    #[test]
    fn success_summary_copies_report_counts() {
        let report = RunReport {
            groups: 2,
            notes_written: 3,
            groups_skipped: 1,
            skips: vec![("discord:c1:1".to_owned(), SkipReason::Chitchat)],
            deletions_applied: 1,
            orphaned: 1,
            superseded: 2,
            flagged: 4,
            from_seq: Some(1),
            to_seq: Some(9),
            scan_errors: 0,
            scan_problems: Vec::new(),
            run_log_failed: false,
            stopped: None,
        };
        let expected = RunSummary {
            finished_at: "2026-12-02T00:00:00Z".to_owned(),
            to_seq: Some(9),
            groups: 2,
            notes_written: 3,
            groups_skipped: 1,
            deletions_applied: 1,
            orphaned: 1,
            superseded: 2,
            flagged: 4,
            scan_errors: 0,
            outcome: Outcome::Ok,
            failure_group_key: None,
            failure_checks: Vec::new(),
            error_kind: None,
            skips: report.skips.clone(),
        };
        assert_eq!(success_summary(&cfg(), &report), expected);
    }
}

#[cfg(test)]
mod project_tests {
    use super::*;
    use crate::group::GroupKey;

    fn rec(seq: u64, project: Option<&str>) -> ChangeRecord {
        ChangeRecord {
            seq,
            source_id: format!("notion:p{seq}"),
            channel_id: "c1".to_owned(),
            channel_name: "스프린트".to_owned(),
            parent_channel_id: None,
            author_name: "멤버A".to_owned(),
            ts: 1_700_000_000,
            text: "내용".to_owned(),
            url: String::new(),
            edited_at: None,
            deleted: false,
            batch_id: None,
            project: project.map(str::to_owned),
        }
    }

    fn group(records: Vec<ChangeRecord>) -> Group {
        Group {
            key: GroupKey {
                source: "notion".to_owned(),
                channel_id: "c1".to_owned(),
            },
            records,
        }
    }

    fn batch(groups: Vec<Group>) -> Batch {
        Batch {
            groups,
            ..Batch::default()
        }
    }

    #[test]
    fn most_frequent_non_empty_project_wins() {
        let b = batch(vec![group(vec![
            rec(1, Some("cookie")),
            rec(2, Some("other")),
            rec(3, Some("cookie")),
            rec(4, Some("")),
            rec(5, None),
        ])]);
        let got = note_projects(&[PathBuf::from("n.md")], &[0], &b);
        assert_eq!(
            got.get(&PathBuf::from("n.md")),
            Some(&Some("cookie".to_owned()))
        );
    }

    #[test]
    fn tie_goes_to_smaller_name() {
        let b = batch(vec![group(vec![
            rec(1, Some("zeta")),
            rec(2, Some("alpha")),
        ])]);
        let got = note_projects(&[PathBuf::from("n.md")], &[0], &b);
        assert_eq!(
            got.get(&PathBuf::from("n.md")),
            Some(&Some("alpha".to_owned()))
        );
    }

    #[test]
    fn no_project_gives_none() {
        let b = batch(vec![group(vec![rec(1, None), rec(2, Some(""))])]);
        let got = note_projects(&[PathBuf::from("n.md")], &[0], &b);
        assert_eq!(got.get(&PathBuf::from("n.md")), Some(&None));
    }

    #[test]
    fn note_written_by_two_groups_counts_both() {
        let b = batch(vec![
            group(vec![rec(1, Some("cookie"))]),
            group(vec![rec(2, Some("other")), rec(3, Some("other"))]),
        ]);
        let written = [PathBuf::from("n.md"), PathBuf::from("n.md")];
        let got = note_projects(&written, &[0, 1], &b);
        assert_eq!(
            got.get(&PathBuf::from("n.md")),
            Some(&Some("other".to_owned()))
        );
    }
}
