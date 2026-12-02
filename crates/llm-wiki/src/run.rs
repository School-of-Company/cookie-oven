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
//! A write or the commit can fail after some files were already written. The run does not undo
//! them: it runs no `git reset` and deletes no file. `last_seq` is not moved, so the next run
//! reads the same input again. It rewrites the same note paths when the model proposes them,
//! which replaces the partial files.

use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};

use llm_verify::SourceId;

use crate::deletions::{DeletionError, apply_deletions};
use crate::edits::{EditError, apply_edits};
use crate::generate::{
    GenerateConfig, GenerateError, GroupOutcome, ProposedNote, RunContext, generate_group, stem_of,
};
use crate::gitops::{GitError, commit_wiki};
use crate::group::{Batch, Group, GroupConfig, group};
use crate::index::WikiIndex;
use crate::input::{ChangeRecord, ChangeSource, InputError};
use crate::lock::{LockError, RunLock};
use crate::model::NoteModel;
use crate::prompt::civil_from_days;
use crate::runs::{ErrorKind, Outcome, RunSummary, Runs, RunsError};
use crate::state::{StateError, read_last_seq};
use crate::supersede::{SupersedeError, apply_supersessions, supersede_text};
use crate::tools::SkipReason;
use crate::validate::{Violation, facts_of};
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
    /// The supersessions could not be applied. Some notes may be edited already.
    #[error(transparent)]
    Supersede(#[from] SupersedeError),
    /// The edit marks could not be applied. Some notes may be edited already.
    #[error(transparent)]
    Edit(#[from] EditError),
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
    let edited = edited_source_ids(&records);
    let batch = group(&records, &cfg.group)?;
    let to_seq = batch.max_seq.unwrap_or(last_seq);
    let index = WikiIndex::scan(&cfg.wiki_root).map_err(RunError::Scan)?;

    let mut generate_cfg = cfg.generate.clone();
    generate_cfg.index_limit = cfg.index_limit;
    let (mut notes, skips) = generate_all(&deps.model, cfg, &batch, &index, &generate_cfg).await?;
    let (superseded_in_batch, disk_pairs) = plan_supersessions(&mut notes, &index, &cfg.today)?;

    let written = write_notes(&cfg.wiki_root, &notes)?;
    let deletion = apply_deletions(&cfg.wiki_root, &index, &batch.deletions, &cfg.today)?;
    let supersession = apply_supersessions(&cfg.wiki_root, &disk_pairs, &cfg.today)?;
    let superseded = superseded_in_batch + supersession.edited.len() as u64;
    // The model saw the edited messages when it wrote a note now. Those notes are not flagged.
    let written_paths: BTreeSet<PathBuf> = written.iter().cloned().collect();
    let mut edit_index = index.clone();
    edit_index
        .notes
        .retain(|note| !written_paths.contains(Path::new(&note.path)));
    let edits = apply_edits(&cfg.wiki_root, &edit_index, &edited, &cfg.today)?;
    let flagged: BTreeSet<PathBuf> = deletion
        .partial
        .iter()
        .chain(&edits.flagged)
        .cloned()
        .collect();

    let paths: Vec<PathBuf> = written
        .iter()
        .chain(&deletion.edited)
        .chain(&supersession.edited)
        .chain(&edits.flagged)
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
        groups_skipped: skips.len() as u64,
        skips,
        deletions_applied,
        orphaned: deletion.orphaned.len() as u64,
        superseded,
        flagged: flagged.len() as u64,
        from_seq,
        to_seq: Some(to_seq),
    })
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
/// Writes nothing. The first group that fails stops the loop, so no note is written for a
/// batch that is not complete.
async fn generate_all<M: NoteModel>(
    model: &M,
    cfg: &RunConfig,
    batch: &Batch,
    index: &WikiIndex,
    generate_cfg: &GenerateConfig,
) -> Result<(Vec<ProposedNote>, Vec<(String, SkipReason)>), RunError> {
    let mut ctx = RunContext::default();
    let mut notes: Vec<ProposedNote> = Vec::new();
    let mut skips: Vec<(String, SkipReason)> = Vec::new();
    for group in &batch.groups {
        let key = group_key(group);
        match generate_group(model, &cfg.claude_md, group, index, &ctx, generate_cfg).await {
            Ok(GroupOutcome::Notes(found)) => {
                for note in found {
                    // A later group that proposes the same path replaces the earlier note.
                    ctx.extra_stems
                        .insert(stem_of(&note.path), note.path.clone());
                    if let Some(facts) = facts_of(&note.content) {
                        ctx.extra_facts.insert(stem_of(&note.path), facts);
                    }
                    notes.retain(|n| n.path != note.path);
                    notes.push(note);
                }
            }
            Ok(GroupOutcome::Skipped { reason }) => skips.push((key, reason)),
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
    Ok((notes, skips))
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
        superseded: report.superseded,
        flagged: report.flagged,
        outcome: Outcome::Ok,
        failure_group_key: None,
        failure_checks: Vec::new(),
        error_kind: None,
        skips: report.skips.clone(),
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
        RunError::Supersede(_) => (Outcome::Failed, ErrorKind::Supersede, None, Vec::new()),
        RunError::Edit(_) => (Outcome::Failed, ErrorKind::Edit, None, Vec::new()),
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
        superseded: 0,
        flagged: 0,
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
    use std::collections::VecDeque;
    use std::future::Future;
    use std::path::Path;
    use std::process::Command;
    use std::sync::Mutex;

    use llm_client::{ChatOutcome, ChatRequest, ChatResponse, LlmError};
    use serde_json::json;

    use super::*;
    use crate::input::ChangeRecord;
    use crate::model::ModelError;

    const SAMPLE_NOTE: &str = include_str!("../testdata/2026-11-02-source-id-format.md");
    const SAMPLE_PATH: &str = "notes/decision/2026-11-02-source-id-format.md";
    const SOURCES: [&str; 3] = [
        "discord:900000000000000101",
        "discord:900000000000000102",
        "discord:900000000000000103",
    ];

    /// Returns the records it was given, filtered like the real source.
    struct FakeSource(Vec<ChangeRecord>);

    impl ChangeSource for FakeSource {
        fn fetch(&self, after_seq: u64, limit: usize) -> Result<Vec<ChangeRecord>, InputError> {
            Ok(self
                .0
                .iter()
                .filter(|r| r.seq > after_seq)
                .take(limit)
                .cloned()
                .collect())
        }
    }

    /// Replies are scripted in order. A call with no reply left panics.
    struct FakeModel {
        replies: Mutex<VecDeque<Result<ChatOutcome, ModelError>>>,
    }

    impl FakeModel {
        fn new(replies: Vec<Result<ChatOutcome, ModelError>>) -> Self {
            Self {
                replies: Mutex::new(replies.into()),
            }
        }
    }

    impl NoteModel for FakeModel {
        fn propose(
            &self,
            _req: &ChatRequest,
        ) -> impl Future<Output = Result<ChatOutcome, ModelError>> + Send {
            let next = self
                .replies
                .lock()
                .expect("replies lock")
                .pop_front()
                .expect("a scripted reply for each call");
            std::future::ready(next)
        }
    }

    /// A response whose tool calls are `(id, name, arguments)`.
    fn calls_reply(calls: &[(&str, &str, String)]) -> Result<ChatOutcome, ModelError> {
        let tool_calls: Vec<_> = calls
            .iter()
            .map(|(id, name, args)| {
                json!({"id": id, "type": "function", "function": {"name": name, "arguments": args}})
            })
            .collect();
        let response: ChatResponse = serde_json::from_value(json!({
            "choices": [{
                "message": {"content": null, "tool_calls": tool_calls},
                "finish_reason": "tool_calls"
            }],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1}
        }))
        .expect("test response JSON is valid");
        Ok(ChatOutcome {
            response,
            remaining_credits: None,
            attempts: 1,
        })
    }

    /// A response with text only and no tool call. Fails check 0.
    fn text_reply() -> Result<ChatOutcome, ModelError> {
        let response: ChatResponse = serde_json::from_value(json!({
            "choices": [{
                "message": {"content": "잡담입니다", "tool_calls": null},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1}
        }))
        .expect("test response JSON is valid");
        Ok(ChatOutcome {
            response,
            remaining_credits: None,
            attempts: 1,
        })
    }

    fn write_reply(path: &str, content: &str) -> Result<ChatOutcome, ModelError> {
        let args = json!({"path": path, "content": content}).to_string();
        calls_reply(&[("c1", "write_note", args)])
    }

    fn record(seq: u64, source_id: &str) -> ChangeRecord {
        ChangeRecord {
            seq,
            source_id: source_id.to_owned(),
            channel_id: "c1".to_owned(),
            channel_name: "general".to_owned(),
            parent_channel_id: None,
            author_name: "홍".to_owned(),
            ts: 1_700_000_000 + seq as i64,
            text: "결정 내용".to_owned(),
            url: String::new(),
            edited_at: None,
            deleted: false,
            batch_id: None,
        }
    }

    /// Three messages, one per source id that the sample note cites. One group.
    fn sample_records() -> Vec<ChangeRecord> {
        SOURCES
            .iter()
            .enumerate()
            .map(|(i, id)| record(i as u64 + 1, id))
            .collect()
    }

    /// Puts the note that the sample note links to into the wiki folder. Not committed.
    fn seed_linked_note(repo: &Path) {
        let dir = repo.join("notes/topic");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let text = include_str!("../testdata/2026-11-03-wiki-rules-sync.md");
        std::fs::write(dir.join("2026-11-03-wiki-rules-sync.md"), text).expect("write");
    }

    fn fixed_clock() -> String {
        "2026-12-02T00:00:00Z".to_owned()
    }

    fn config(wiki: &Path) -> RunConfig {
        RunConfig {
            wiki_root: wiki.to_path_buf(),
            claude_md: "# 규칙".to_owned(),
            input_limit: DEFAULT_INPUT_LIMIT,
            group: GroupConfig::default(),
            generate: GenerateConfig {
                max_attempts: 1,
                ..GenerateConfig::default()
            },
            index_limit: 200,
            today: "2026-12-02".to_owned(),
            clock: fixed_clock,
        }
    }

    /// A new git repository with a local user identity. Returns its folder.
    fn new_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        git(dir.path(), &["init", "-q"]);
        git(dir.path(), &["config", "user.name", "tester"]);
        git(
            dir.path(),
            &["config", "user.email", "tester@example.invalid"],
        );
        dir
    }

    /// Runs `git` in `dir` and returns stdout. Panics when git fails.
    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("git runs");
        assert!(out.status.success(), "git {args:?} failed");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn open_deps(
        records: Vec<ChangeRecord>,
        replies: Vec<Result<ChatOutcome, ModelError>>,
        runs_dir: &Path,
    ) -> RunDeps<FakeSource, FakeModel> {
        RunDeps {
            source: FakeSource(records),
            model: FakeModel::new(replies),
            runs: Runs::open(&runs_dir.join("runs.sqlite")).expect("run log opens"),
        }
    }

    /// Outcome, failure group key and failure checks of the newest run row.
    fn last_run(runs_dir: &Path) -> (String, Option<String>, Option<String>) {
        let conn = rusqlite::Connection::open(runs_dir.join("runs.sqlite")).expect("open");
        conn.query_row(
            "SELECT outcome, failure_group_key, failure_checks FROM runs ORDER BY id DESC LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("one run row")
    }

    #[tokio::test]
    async fn success_commits_notes_and_last_seq_in_one_commit() {
        let repo = new_repo();
        seed_linked_note(repo.path());
        let runs_dir = tempfile::tempdir().expect("tempdir");
        let deps = open_deps(
            sample_records(),
            vec![write_reply(SAMPLE_PATH, SAMPLE_NOTE)],
            runs_dir.path(),
        );

        let report = run_once(&deps, &config(repo.path()))
            .await
            .expect("run succeeds");

        assert_eq!(report.groups, 1);
        assert_eq!(report.notes_written, 1);
        assert_eq!((report.from_seq, report.to_seq), (Some(1), Some(3)));
        assert!(repo.path().join(SAMPLE_PATH).is_file());
        assert_eq!(crate::state::read_last_seq(repo.path()).expect("seq"), 3);
        assert_eq!(
            git(repo.path(), &["rev-list", "--count", "HEAD"]).trim(),
            "1"
        );
        let files = git(repo.path(), &["show", "--name-only", "--format=", "HEAD"]);
        assert!(
            files.contains(SAMPLE_PATH),
            "commit holds the note: {files}"
        );
        assert!(
            files.contains(".llm-wiki/last_seq"),
            "commit holds last_seq: {files}"
        );
        assert_eq!(last_run(runs_dir.path()).0, "ok");
    }

    #[tokio::test]
    async fn failed_group_writes_nothing_and_keeps_last_seq() {
        let repo = new_repo();
        let runs_dir = tempfile::tempdir().expect("tempdir");
        let deps = open_deps(sample_records(), vec![text_reply()], runs_dir.path());

        let err = run_once(&deps, &config(repo.path())).await.unwrap_err();

        match err {
            RunError::ValidationFailed { group_key, checks } => {
                assert_eq!(group_key, "discord:c1:1");
                assert_eq!(checks, vec![0]);
            }
            other => panic!("expected ValidationFailed, got {other:?}"),
        }
        assert!(!repo.path().join("notes").exists());
        assert_eq!(crate::state::read_last_seq(repo.path()).expect("seq"), 0);
        assert_eq!(
            git(repo.path(), &["rev-list", "--all", "--count"]).trim(),
            "0"
        );
        let (outcome, key, checks) = last_run(runs_dir.path());
        assert_eq!(outcome, "failed");
        assert_eq!(key.as_deref(), Some("discord:c1:1"));
        assert_eq!(checks.as_deref(), Some("0"));
    }

    #[tokio::test]
    async fn deletion_is_committed_with_notes_and_last_seq() {
        let repo = new_repo();
        let note_rel = SAMPLE_PATH;
        let note_dir = repo.path().join("notes/decision");
        std::fs::create_dir_all(&note_dir).expect("mkdir");
        std::fs::write(repo.path().join(note_rel), SAMPLE_NOTE).expect("write note");
        let runs_dir = tempfile::tempdir().expect("tempdir");
        let mut deleted = record(1, SOURCES[0]);
        deleted.deleted = true;
        let deps = open_deps(vec![deleted], Vec::new(), runs_dir.path());

        let report = run_once(&deps, &config(repo.path()))
            .await
            .expect("run succeeds");

        assert_eq!(report.deletions_applied, 1);
        assert_eq!(report.to_seq, Some(1));
        let text = std::fs::read_to_string(repo.path().join(note_rel)).expect("read note");
        assert!(
            !text.contains("- discord:900000000000000101"),
            "deleted source is gone"
        );
        assert_eq!(
            git(repo.path(), &["rev-list", "--count", "HEAD"]).trim(),
            "1"
        );
        let files = git(repo.path(), &["show", "--name-only", "--format=", "HEAD"]);
        assert!(
            files.contains(note_rel),
            "commit holds the edited note: {files}"
        );
        assert!(
            files.contains(".llm-wiki/last_seq"),
            "commit holds last_seq: {files}"
        );
    }

    #[tokio::test]
    async fn model_stop_error_marks_run_stopped() {
        let repo = new_repo();
        let runs_dir = tempfile::tempdir().expect("tempdir");
        let deps = open_deps(
            sample_records(),
            vec![Err(ModelError::Llm(LlmError::QuotaExhausted))],
            runs_dir.path(),
        );

        let err = run_once(&deps, &config(repo.path()))
            .await
            .expect_err("quota error stops the run");

        assert!(matches!(err, RunError::ModelStopped));
        assert_eq!(last_run(runs_dir.path()).0, "stopped");
        assert_eq!(crate::state::read_last_seq(repo.path()).expect("seq"), 0);
        assert!(!repo.path().join("notes").exists());
    }

    #[tokio::test]
    async fn non_fatal_model_error_marks_group_failed() {
        let repo = new_repo();
        let runs_dir = tempfile::tempdir().expect("tempdir");
        let deps = open_deps(
            sample_records(),
            vec![Err(ModelError::Llm(LlmError::RateLimited))],
            runs_dir.path(),
        );

        let err = run_once(&deps, &config(repo.path()))
            .await
            .expect_err("rate limit fails the group only");

        match err {
            RunError::ModelFailed { group_key } => {
                assert_eq!(group_key, "discord:c1:1");
            }
            other => panic!("expected ModelFailed, got {other:?}"),
        }
        let (outcome, key, checks) = last_run(runs_dir.path());
        assert_eq!(outcome, "failed");
        assert_eq!(key.as_deref(), Some("discord:c1:1"));
        assert_eq!(checks, None);
        assert_eq!(crate::state::read_last_seq(repo.path()).expect("seq"), 0);
    }

    #[tokio::test]
    async fn second_run_does_not_read_input_before_last_seq() {
        let repo = new_repo();
        seed_linked_note(repo.path());
        let runs_dir = tempfile::tempdir().expect("tempdir");
        let first = open_deps(
            sample_records(),
            vec![write_reply(SAMPLE_PATH, SAMPLE_NOTE)],
            runs_dir.path(),
        );
        run_once(&first, &config(repo.path()))
            .await
            .expect("first run succeeds");
        assert_eq!(crate::state::read_last_seq(repo.path()).expect("seq"), 3);

        // 응답이 없으므로 두 번째 실행은 모델을 부르면 패닉한다.
        let second = open_deps(sample_records(), Vec::new(), runs_dir.path());
        let report = run_once(&second, &config(repo.path()))
            .await
            .expect("second run succeeds");

        assert_eq!((report.from_seq, report.to_seq), (None, None));
        assert_eq!(report.groups, 0);
        assert_eq!(last_run(runs_dir.path()).0, "ok");
        assert_eq!(
            git(repo.path(), &["rev-list", "--count", "HEAD"]).trim(),
            "1"
        );
    }

    #[tokio::test]
    async fn empty_input_writes_ok_row_with_null_range_and_no_commit() {
        let repo = new_repo();
        let runs_dir = tempfile::tempdir().expect("tempdir");
        let deps = open_deps(Vec::new(), Vec::new(), runs_dir.path());

        let report = run_once(&deps, &config(repo.path()))
            .await
            .expect("empty run succeeds");

        assert_eq!(report, RunReport::default());
        assert_eq!(last_run(runs_dir.path()).0, "ok");
        assert_eq!(
            git(repo.path(), &["rev-list", "--all", "--count"]).trim(),
            "0"
        );
        let conn = rusqlite::Connection::open(runs_dir.path().join("runs.sqlite")).expect("open");
        let to_seq: Option<i64> = conn
            .query_row(
                "SELECT to_seq FROM runs ORDER BY id DESC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .expect("one run row");
        assert_eq!(to_seq, None);
    }

    #[tokio::test]
    async fn skip_only_batch_commits_last_seq_alone() {
        let repo = new_repo();
        let runs_dir = tempfile::tempdir().expect("tempdir");
        let skip = calls_reply(&[(
            "c1",
            "skip_group",
            json!({"reason": "chitchat"}).to_string(),
        )]);
        let deps = open_deps(sample_records(), vec![skip], runs_dir.path());

        let report = run_once(&deps, &config(repo.path()))
            .await
            .expect("skip batch succeeds");

        assert_eq!(report.groups_skipped, 1);
        assert_eq!(report.notes_written, 0);
        assert_eq!(report.to_seq, Some(3));
        assert_eq!(crate::state::read_last_seq(repo.path()).expect("seq"), 3);
        assert_eq!(
            git(repo.path(), &["rev-list", "--count", "HEAD"]).trim(),
            "1"
        );
        let files = git(repo.path(), &["show", "--name-only", "--format=", "HEAD"]);
        assert!(
            files.contains(".llm-wiki/last_seq"),
            "commit holds last_seq: {files}"
        );
        assert!(!files.contains("notes/"), "commit holds no notes: {files}");
    }

    #[tokio::test]
    async fn skipped_group_is_recorded_with_its_key_and_reason() {
        let repo = new_repo();
        let runs_dir = tempfile::tempdir().expect("tempdir");
        let skip = calls_reply(&[(
            "c1",
            "skip_group",
            json!({"reason": "chitchat"}).to_string(),
        )]);
        let deps = open_deps(sample_records(), vec![skip], runs_dir.path());

        let report = run_once(&deps, &config(repo.path()))
            .await
            .expect("skip batch succeeds");

        assert_eq!(
            report.skips,
            vec![("discord:c1:1".to_owned(), SkipReason::Chitchat)]
        );
        let conn = rusqlite::Connection::open(runs_dir.path().join("runs.sqlite")).expect("open");
        let rows: Vec<(String, String)> = conn
            .prepare("SELECT group_key, reason FROM run_skips")
            .expect("prepare")
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("query")
            .collect::<rusqlite::Result<_>>()
            .expect("rows");
        assert_eq!(
            rows,
            vec![("discord:c1:1".to_owned(), "chitchat".to_owned())]
        );
    }

    #[tokio::test]
    async fn failed_run_records_no_skips() {
        let repo = new_repo();
        let runs_dir = tempfile::tempdir().expect("tempdir");
        let mut records = sample_records();
        let mut other = record(4, "discord:900000000000000201");
        other.channel_id = "c2".to_owned();
        records.push(other);
        let skip = calls_reply(&[(
            "c1",
            "skip_group",
            json!({"reason": "chitchat"}).to_string(),
        )]);
        let deps = open_deps(records, vec![skip, text_reply()], runs_dir.path());

        let err = run_once(&deps, &config(repo.path()))
            .await
            .expect_err("second group fails the batch");

        assert!(matches!(err, RunError::ValidationFailed { .. }));
        let conn = rusqlite::Connection::open(runs_dir.path().join("runs.sqlite")).expect("open");
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM run_skips", [], |row| row.get(0))
            .expect("count");
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn held_lock_returns_lock_error_and_changes_nothing() {
        let repo = new_repo();
        let state_dir = repo.path().join(".llm-wiki");
        std::fs::create_dir_all(&state_dir).expect("mkdir");
        std::fs::write(state_dir.join("run.lock"), "999999\n").expect("write lock");
        let runs_dir = tempfile::tempdir().expect("tempdir");
        let deps = open_deps(sample_records(), Vec::new(), runs_dir.path());

        let err = run_once(&deps, &config(repo.path()))
            .await
            .expect_err("held lock is refused");

        assert!(matches!(err, RunError::Lock(_)));
        assert_eq!(crate::state::read_last_seq(repo.path()).expect("seq"), 0);
        assert_eq!(
            git(repo.path(), &["rev-list", "--all", "--count"]).trim(),
            "0"
        );
        let conn = rusqlite::Connection::open(runs_dir.path().join("runs.sqlite")).expect("open");
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM runs", [], |row| row.get(0))
            .expect("count row");
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn earlier_group_notes_are_not_written_when_later_group_fails() {
        let repo = new_repo();
        seed_linked_note(repo.path());
        let runs_dir = tempfile::tempdir().expect("tempdir");
        let mut records = sample_records();
        let mut other = record(4, "discord:900000000000000201");
        other.channel_id = "c2".to_owned();
        records.push(other);
        let deps = open_deps(
            records,
            vec![write_reply(SAMPLE_PATH, SAMPLE_NOTE), text_reply()],
            runs_dir.path(),
        );

        let err = run_once(&deps, &config(repo.path()))
            .await
            .expect_err("later group fails the batch");

        match err {
            RunError::ValidationFailed { group_key, checks } => {
                assert_eq!(group_key, "discord:c2:4");
                assert_eq!(checks, vec![0]);
            }
            other => panic!("expected ValidationFailed, got {other:?}"),
        }
        assert!(
            !repo.path().join(SAMPLE_PATH).exists(),
            "the first group note must not be on disk"
        );
        assert_eq!(crate::state::read_last_seq(repo.path()).expect("seq"), 0);
        assert_eq!(
            git(repo.path(), &["rev-list", "--all", "--count"]).trim(),
            "0"
        );
    }

    #[tokio::test]
    async fn run_log_row_has_no_message_text() {
        let repo = new_repo();
        let runs_dir = tempfile::tempdir().expect("tempdir");
        let deps = open_deps(sample_records(), vec![text_reply()], runs_dir.path());

        let err = run_once(&deps, &config(repo.path()))
            .await
            .expect_err("text reply fails check 0");

        assert!(matches!(err, RunError::ValidationFailed { .. }));
        let conn = rusqlite::Connection::open(runs_dir.path().join("runs.sqlite")).expect("open");
        let row_text: String = conn
            .query_row(
                "SELECT COALESCE(outcome,'') || COALESCE(failure_group_key,'') \
                 || COALESCE(failure_checks,'') || COALESCE(error_kind,'') FROM runs",
                [],
                |row| row.get(0),
            )
            .expect("one run row");
        assert!(
            !row_text.contains("잡담입니다"),
            "run row must not hold message text: {row_text}"
        );
    }

    const NEW_STEM: &str = "2026-12-02-login-kakao-oauth";
    const NEW_PATH: &str = "notes/decision/2026-12-02-login-kakao-oauth.md";

    /// A new note that supersedes the sample note (`2026-11-02-source-id-format`).
    fn new_note() -> String {
        SAMPLE_NOTE.replace(
            "supersedes: []\n",
            "supersedes:\n  - \"[[2026-11-02-source-id-format]]\"\n",
        )
    }

    /// The sample note as an old note that `NEW_STEM` supersedes.
    fn old_note_superseded_by(stem: &str) -> String {
        SAMPLE_NOTE
            .replace("status: active\n", "status: superseded\n")
            .replace(
                "superseded_by: null\n",
                &format!("superseded_by: \"[[{stem}]]\"\n"),
            )
    }

    /// Writes a note into the wiki folder. Not committed.
    fn seed_note(repo: &Path, rel: &str, text: &str) {
        let file = repo.join(rel);
        std::fs::create_dir_all(file.parent().expect("parent")).expect("mkdir");
        std::fs::write(file, text).expect("write note");
    }

    fn read_note(repo: &Path, rel: &str) -> String {
        std::fs::read_to_string(repo.join(rel)).expect("read note")
    }

    /// `superseded` count of the newest run row.
    fn last_superseded(runs_dir: &Path) -> i64 {
        let conn = rusqlite::Connection::open(runs_dir.join("runs.sqlite")).expect("open");
        conn.query_row(
            "SELECT superseded FROM runs ORDER BY id DESC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .expect("one run row")
    }

    #[tokio::test]
    async fn new_note_marks_old_note_superseded_in_the_same_commit() {
        let repo = new_repo();
        seed_linked_note(repo.path());
        seed_note(repo.path(), SAMPLE_PATH, SAMPLE_NOTE);
        let runs_dir = tempfile::tempdir().expect("tempdir");
        let deps = open_deps(
            sample_records(),
            vec![write_reply(NEW_PATH, &new_note())],
            runs_dir.path(),
        );

        let report = run_once(&deps, &config(repo.path()))
            .await
            .expect("run succeeds");

        assert_eq!(report.superseded, 1);
        assert_eq!(
            read_note(repo.path(), SAMPLE_PATH),
            old_note_superseded_by(NEW_STEM)
                .replace("updated: 2026-11-02\n", "updated: 2026-12-02\n")
        );
        assert_eq!(
            git(repo.path(), &["rev-list", "--count", "HEAD"]).trim(),
            "1"
        );
        let files = git(repo.path(), &["show", "--name-only", "--format=", "HEAD"]);
        assert!(
            files.contains(SAMPLE_PATH),
            "commit holds old note: {files}"
        );
        assert!(files.contains(NEW_PATH), "commit holds new note: {files}");
        assert_eq!(last_superseded(runs_dir.path()), 1);
    }

    #[tokio::test]
    async fn new_note_supersedes_another_new_note_of_the_same_response() {
        let repo = new_repo();
        seed_linked_note(repo.path());
        let runs_dir = tempfile::tempdir().expect("tempdir");
        let args =
            |path: &str, content: &str| json!({"path": path, "content": content}).to_string();
        let second = SAMPLE_NOTE.replace(
            "supersedes: []\n",
            "supersedes:\n  - \"[[2026-12-02-first-decision]]\"\n",
        );
        let reply = calls_reply(&[
            (
                "c1",
                "write_note",
                args("notes/decision/2026-12-02-first-decision.md", SAMPLE_NOTE),
            ),
            (
                "c2",
                "write_note",
                args("notes/decision/2026-12-02-second-decision.md", &second),
            ),
        ]);
        let deps = open_deps(sample_records(), vec![reply], runs_dir.path());

        let report = run_once(&deps, &config(repo.path()))
            .await
            .expect("run succeeds");

        assert_eq!(report.superseded, 1);
        let first = read_note(repo.path(), "notes/decision/2026-12-02-first-decision.md");
        assert!(
            first.contains("status: superseded\n"),
            "first is superseded"
        );
        assert!(
            first.contains("superseded_by: \"[[2026-12-02-second-decision]]\"\n"),
            "first points to second"
        );
        let files = git(repo.path(), &["show", "--name-only", "--format=", "HEAD"]);
        assert!(files.contains("2026-12-02-first-decision.md"), "{files}");
        assert!(files.contains("2026-12-02-second-decision.md"), "{files}");
    }

    #[tokio::test]
    async fn refused_supersession_leaves_old_note_and_last_seq_unchanged() {
        let repo = new_repo();
        seed_linked_note(repo.path());
        let already = old_note_superseded_by("2026-11-30-other");
        seed_note(repo.path(), SAMPLE_PATH, &already);
        let runs_dir = tempfile::tempdir().expect("tempdir");
        let deps = open_deps(
            sample_records(),
            vec![write_reply(NEW_PATH, &new_note())],
            runs_dir.path(),
        );

        let err = run_once(&deps, &config(repo.path())).await.unwrap_err();

        match err {
            RunError::ValidationFailed { checks, .. } => assert_eq!(checks, vec![6]),
            other => panic!("expected ValidationFailed, got {other:?}"),
        }
        assert_eq!(read_note(repo.path(), SAMPLE_PATH), already);
        assert!(!repo.path().join(NEW_PATH).exists());
        assert_eq!(crate::state::read_last_seq(repo.path()).expect("seq"), 0);
        assert_eq!(
            git(repo.path(), &["rev-list", "--all", "--count"]).trim(),
            "0"
        );
    }

    #[tokio::test]
    async fn old_note_already_superseded_by_this_note_is_not_edited_again() {
        let repo = new_repo();
        seed_linked_note(repo.path());
        let done = old_note_superseded_by(NEW_STEM);
        seed_note(repo.path(), SAMPLE_PATH, &done);
        let runs_dir = tempfile::tempdir().expect("tempdir");
        let deps = open_deps(
            sample_records(),
            vec![write_reply(NEW_PATH, &new_note())],
            runs_dir.path(),
        );

        let report = run_once(&deps, &config(repo.path()))
            .await
            .expect("run succeeds");

        assert_eq!(report.superseded, 0);
        assert_eq!(read_note(repo.path(), SAMPLE_PATH), done);
        assert_eq!(last_superseded(runs_dir.path()), 0);
    }
}
