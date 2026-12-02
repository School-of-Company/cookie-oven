//! One wiki generation run, from the change input to one git commit.
//!
//! Order of a run:
//! 1. Take the run lock ([`RunLock`]) and read `last_seq`.
//! 2. Record the start in the run log ([`Runs`]).
//! 3. Read the changes after `last_seq`, group them, and scan the wiki folder.
//! 4. Ask the model for each group, in order. One group that still fails stops the run.
//! 5. Write the notes, apply the deletions, and commit the notes, the edited notes and `last_seq`
//!    in one commit. Nothing is pushed.
//!
//! Steps 1 to 4 change no file. A run with no input stops after step 2 and makes no commit.
//!
//! # Failure during step 5
//!
//! A write or the commit can fail after some files were already written. The run does not undo
//! them: it runs no `git reset` and deletes no file. `last_seq` is not moved, so the next run
//! reads the same input again. It rewrites the same note paths when the model proposes them,
//! which replaces the partial files.

use std::collections::BTreeSet;
use std::io;
use std::path::PathBuf;

use crate::deletions::{DeletionError, apply_deletions};
use crate::generate::{
    GenerateConfig, GenerateError, GroupOutcome, ProposedNote, RunContext, generate_group, stem_of,
};
use crate::gitops::{GitError, commit_wiki};
use crate::group::{Batch, Group, GroupConfig, group};
use crate::index::WikiIndex;
use crate::input::{ChangeSource, InputError};
use crate::lock::{LockError, RunLock};
use crate::model::NoteModel;
use crate::prompt::civil_from_days;
use crate::runs::{ErrorKind, Outcome, RunSummary, Runs, RunsError};
use crate::state::{StateError, read_last_seq};
use crate::validate::Violation;
use crate::write::{WriteError, write_notes};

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
    /// Groups where the model proposed `skip_group`.
    pub groups_skipped: u64,
    /// Deleted messages whose sources were removed from the notes.
    pub deletions_applied: u64,
    /// Edited notes that have no source left.
    pub orphaned: u64,
    /// Smallest `seq` read in this run. `None` when the input was empty.
    pub from_seq: Option<u64>,
    /// Largest `seq` read in this run. `None` when the input was empty.
    pub to_seq: Option<u64>,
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
    /// The commit could not be made.
    #[error(transparent)]
    Git(#[from] GitError),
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
    match execute(deps, cfg, last_seq).await {
        Ok(report) => {
            deps.runs.finish(run, &success_summary(cfg, &report))?;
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
) -> Result<RunReport, RunError> {
    let records = deps.source.fetch(last_seq, cfg.input_limit)?;
    if records.is_empty() {
        return Ok(RunReport::default());
    }
    let from_seq = records.iter().map(|r| r.seq).min();
    let batch = group(&records, &cfg.group)?;
    let to_seq = batch.max_seq.unwrap_or(last_seq);
    let index = WikiIndex::scan(&cfg.wiki_root).map_err(RunError::Scan)?;

    let mut generate_cfg = cfg.generate.clone();
    generate_cfg.index_limit = cfg.index_limit;
    let (notes, groups_skipped) =
        generate_all(&deps.model, cfg, &batch, &index, &generate_cfg).await?;

    let written = write_notes(&cfg.wiki_root, &notes)?;
    let deletion = apply_deletions(&cfg.wiki_root, &index, &batch.deletions, &cfg.today)?;

    let paths: Vec<PathBuf> = written
        .iter()
        .chain(&deletion.edited)
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let deletions_applied = batch.deletions.len() as u64;
    let notes_written = written.len() as u64;
    let message = format!(
        "wiki: 노트 {notes_written}개 반영, 삭제 {deletions_applied}건 (seq {}..{to_seq})",
        from_seq.unwrap_or(to_seq)
    );
    commit_wiki(&cfg.wiki_root, &paths, to_seq, &message)?;

    Ok(RunReport {
        groups: batch.groups.len() as u64,
        notes_written,
        groups_skipped,
        deletions_applied,
        orphaned: deletion.orphaned.len() as u64,
        from_seq,
        to_seq: Some(to_seq),
    })
}

/// Asks the model for every group, in order. Returns the notes to write and the skip count.
///
/// Writes nothing. The first group that fails stops the loop, so no note is written for a
/// batch that is not complete.
async fn generate_all<M: NoteModel>(
    model: &M,
    cfg: &RunConfig,
    batch: &Batch,
    index: &WikiIndex,
    generate_cfg: &GenerateConfig,
) -> Result<(Vec<ProposedNote>, u64), RunError> {
    let mut ctx = RunContext::default();
    let mut notes: Vec<ProposedNote> = Vec::new();
    let mut skipped = 0;
    for group in &batch.groups {
        let key = group_key(group);
        match generate_group(model, &cfg.claude_md, group, index, &ctx, generate_cfg).await {
            Ok(GroupOutcome::Notes(found)) => {
                for note in found {
                    // A later group that proposes the same path replaces the earlier note.
                    ctx.extra_stems
                        .insert(stem_of(&note.path), note.path.clone());
                    notes.retain(|n| n.path != note.path);
                    notes.push(note);
                }
            }
            Ok(GroupOutcome::Skipped { .. }) => skipped += 1,
            Err(GenerateError::Model(err)) if err.is_run_fatal() => {
                return Err(RunError::ModelStopped);
            }
            Err(GenerateError::Model(_)) => {
                return Err(RunError::ModelFailed { group_key: key });
            }
            Err(GenerateError::ValidationFailed { violations, .. }) => {
                return Err(RunError::ValidationFailed {
                    group_key: key,
                    checks: check_numbers(&violations),
                });
            }
        }
    }
    Ok((notes, skipped))
}

/// `<source>:<channel_id>:<first seq>`. The first seq is the smallest `seq` in the group.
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
    RunSummary {
        finished_at: (cfg.clock)(),
        to_seq: report.to_seq,
        groups: report.groups,
        notes_written: report.notes_written,
        groups_skipped: report.groups_skipped,
        deletions_applied: report.deletions_applied,
        orphaned: report.orphaned,
        outcome: Outcome::Ok,
        failure_group_key: None,
        failure_checks: Vec::new(),
        error_kind: None,
    }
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
        RunError::Git(_) => (Outcome::Failed, ErrorKind::Git, None, Vec::new()),
        RunError::State(_) => (Outcome::Failed, ErrorKind::State, None, Vec::new()),
        RunError::Lock(_) | RunError::Runs(_) | RunError::Input(_) | RunError::Scan(_) => {
            (Outcome::Failed, ErrorKind::Other, None, Vec::new())
        }
    };
    RunSummary {
        finished_at: (cfg.clock)(),
        to_seq: None,
        groups: 0,
        notes_written: 0,
        groups_skipped: 0,
        deletions_applied: 0,
        orphaned: 0,
        outcome,
        failure_group_key: group_key,
        failure_checks: checks,
        error_kind: Some(kind),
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
