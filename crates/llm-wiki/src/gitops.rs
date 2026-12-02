//! Commits written notes and the `last_seq` file in one git commit.
//!
//! Git is run with `std::process::Command` and an argument list. No shell is used.
//! Only the subcommands in [`ALLOWED_GIT`] can run: `rev-parse`, `add`, `commit`, `status` and
//! `reset`. `reset` runs only in the form `reset -q -- <paths>` (see [`is_allowed_reset`]). It
//! undoes the staging of one run after a failed commit. There is no `push`, `fetch` or `remote`
//! here, and nothing in this module sends data to another repository.
//! Every git run has a time limit ([`GIT_TIMEOUT`]).

use std::fs;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use crate::state::{StateError, write_last_seq};
use crate::write::write_atomic;

/// The only git subcommands this module may run.
pub const ALLOWED_GIT: [&str; 5] = ["rev-parse", "add", "commit", "status", "reset"];

/// Time limit for one git run. A run that has not ended by then is killed.
pub const GIT_TIMEOUT: Duration = Duration::from_secs(120);

/// How often the caller checks whether a git run has ended.
const POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Longest wait for the output of a git run after git has ended. A helper process that git
/// started (for example gpg-agent) can keep the output pipes open. Then the output is dropped.
const OUTPUT_GRACE: Duration = Duration::from_secs(5);

/// Name of the git index lock. Its presence means another git process may be using the index.
const INDEX_LOCK: &str = "index.lock";

/// `last_seq` path relative to the wiki folder. Git paths use `/`.
const STATE_FILE_REL: &str = ".llm-wiki/last_seq";

/// Result of [`commit_wiki`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitInfo {
    /// A commit was made. `hash` is the full commit id. It is `None` when git could not give the
    /// id after the commit. The commit still stands.
    Committed { hash: Option<String> },
    /// Nothing changed in the notes or in `last_seq`. No commit was made.
    Unchanged,
}

/// Why a git commit could not be made. No variant carries note or message text.
#[derive(Debug, thiserror::Error)]
pub enum GitError {
    /// The wiki folder is not the top of a git repository.
    #[error("wiki folder is not the root of a git repository")]
    NotARepo,
    /// The git arguments are not allowed. Nothing was run.
    #[error("git subcommand is not allowed: {command}")]
    CommandNotAllowed { command: String },
    /// Git has no author name or email. Set them in the repository or in the user config.
    #[error("git has no author identity configured")]
    NoIdentity,
    /// The git index already has staged changes. Nothing was changed.
    #[error("the git index already has staged changes")]
    StagedChanges,
    /// A path given for the commit is not a safe relative path. Nothing was changed.
    #[error("unsafe path for commit: {path}")]
    UnsafePath { path: String },
    /// A git command exited with an error. Its output is not kept.
    #[error("git {command} failed (exit code {code:?})")]
    Failed {
        command: &'static str,
        code: Option<i32>,
    },
    /// A git command did not end within [`GIT_TIMEOUT`]. It was killed.
    #[error("git {command} did not finish in time")]
    Timeout { command: String },
    /// The `last_seq` file could not be written.
    #[error(transparent)]
    State(#[from] StateError),
    /// The old `last_seq` value could not be put back after a failed commit.
    /// The file must be checked by hand before the next run.
    #[error("last_seq could not be restored after a failed commit: {source}")]
    RestoreFailed {
        #[source]
        source: io::Error,
    },
    /// The paths of this run could not be unstaged after `cause` failed. `cause` is the error
    /// that started the undo, and it is kept. `index_lock` is true when `.git/index.lock` is still
    /// there. The lock is not removed, because another git process may own it. Check the git
    /// index by hand before the next run.
    #[error("{cause}; staged paths could not be unstaged (index.lock still present: {index_lock})")]
    UnstageFailed {
        #[source]
        cause: Box<GitError>,
        index_lock: bool,
    },
    /// git could not be started, or a file could not be read.
    #[error("cannot run git: {0}")]
    Io(#[from] io::Error),
}

/// Writes `last_seq`, stages `paths` and `last_seq`, and commits them with `message`.
///
/// `paths` are relative to `wiki_root`. The commit is made only when the staged set changed.
/// If the commit fails, this run unstages its paths and the old `last_seq` value is put back.
/// When `HEAD` moved before the failure, the commit was made: nothing is undone, and the result
/// is [`CommitInfo::Committed`]. Nothing is pushed.
pub fn commit_wiki(
    wiki_root: &Path,
    paths: &[PathBuf],
    last_seq: u64,
    message: &str,
) -> Result<CommitInfo, GitError> {
    check_repo_root(wiki_root)?;
    for path in paths {
        check_rel_path(path)?;
    }
    if has_staged(wiki_root)? {
        return Err(GitError::StagedChanges);
    }
    let staged = staged_paths(paths);
    let previous = read_previous_state(wiki_root)?;
    write_last_seq(wiki_root, last_seq)?;
    let head_before = head_hash(wiki_root);
    match stage_and_commit(wiki_root, &staged, message) {
        Ok(info) => Ok(info),
        Err(err) => after_failed_commit(wiki_root, &staged, previous, head_before, err),
    }
}

/// Decides what a failed [`stage_and_commit`] leaves behind.
///
/// When `HEAD` moved, git made the commit before it failed or timed out. Nothing is undone then:
/// the commit stands with its `last_seq`, and it is reported as made. Otherwise the run is rolled
/// back with [`roll_back`].
fn after_failed_commit(
    wiki_root: &Path,
    staged: &[String],
    previous: Option<Vec<u8>>,
    head_before: Option<String>,
    err: GitError,
) -> Result<CommitInfo, GitError> {
    let head_after = head_hash(wiki_root);
    if head_after.is_some() && head_after != head_before {
        return Ok(CommitInfo::Committed { hash: head_after });
    }
    Err(roll_back(wiki_root, staged, previous, err))
}

/// The paths this run stages: the notes and `last_seq`, in git's `/` form.
fn staged_paths(paths: &[PathBuf]) -> Vec<String> {
    paths
        .iter()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .chain(std::iter::once(STATE_FILE_REL.to_owned()))
        .collect()
}

/// True for the one `reset` form this module runs: `reset -q -- <path>...` with at least one
/// non-empty path. Pure: no git is run.
pub fn is_allowed_reset(args: &[&str]) -> bool {
    match args {
        ["reset", "-q", "--", paths @ ..] => {
            !paths.is_empty() && paths.iter().all(|path| !path.is_empty())
        }
        _ => false,
    }
}

/// Runs `git <args>` in `wiki_root`. `args[0]` must be in [`ALLOWED_GIT`]. `reset` must have the
/// form checked by [`is_allowed_reset`].
fn run_git(wiki_root: &Path, args: &[&str]) -> Result<Output, GitError> {
    let command = args.first().copied().unwrap_or("");
    let allowed = ALLOWED_GIT.contains(&command) && (command != "reset" || is_allowed_reset(args));
    if !allowed {
        return Err(GitError::CommandNotAllowed {
            command: command.to_owned(),
        });
    }
    let mut process = Command::new("git");
    process
        .args(args)
        .current_dir(wiki_root)
        .env("LC_ALL", "C")
        .env("LANG", "C")
        .env("GIT_LITERAL_PATHSPECS", "1");
    run_limited(&mut process, GIT_TIMEOUT)?.ok_or_else(|| GitError::Timeout {
        command: command.to_owned(),
    })
}

/// The part of a child process that [`wait_limited`] uses. A trait, so the error path can be
/// tested with a fake process.
trait Reap {
    /// Checks whether the process has ended. `Ok(None)` while it runs.
    fn poll_status(&mut self) -> io::Result<Option<ExitStatus>>;
    /// Kills the process and waits for it. Errors are ignored: the process is not needed any more.
    fn stop(&mut self);
}

impl Reap for Child {
    fn poll_status(&mut self) -> io::Result<Option<ExitStatus>> {
        self.try_wait()
    }

    fn stop(&mut self) {
        let _ = self.kill();
        let _ = self.wait();
    }
}

/// Waits for `child` until `deadline`. Returns `Ok(None)` when it has not ended by then.
///
/// The child is stopped and reaped in both cases where this returns no status: at the deadline,
/// and when polling fails. A failed poll must not leave a running child behind.
fn wait_limited<C: Reap>(child: &mut C, deadline: Instant) -> io::Result<Option<ExitStatus>> {
    loop {
        match child.poll_status() {
            Ok(Some(status)) => return Ok(Some(status)),
            Ok(None) if Instant::now() >= deadline => {
                child.stop();
                return Ok(None);
            }
            Ok(None) => thread::sleep(POLL_INTERVAL),
            Err(err) => {
                child.stop();
                return Err(err);
            }
        }
    }
}

/// Runs `command` with piped output. Returns `Ok(None)` when it has not ended within `limit`,
/// or when its output is not read to the end within [`OUTPUT_GRACE`] after it ended. The process
/// is killed in the first case. The output is dropped in both.
fn run_limited(command: &mut Command, limit: Duration) -> io::Result<Option<Output>> {
    run_limited_with_grace(command, limit, OUTPUT_GRACE)
}

fn run_limited_with_grace(
    command: &mut Command,
    limit: Duration,
    grace: Duration,
) -> io::Result<Option<Output>> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn()?;
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());
    let Some(status) = wait_limited(&mut child, Instant::now() + limit)? else {
        // The process was killed, which closes its pipes. The reader threads end on their own.
        return Ok(None);
    };
    // A helper process can still hold a pipe after git has ended. Waiting for it is bounded.
    let read_by = Instant::now() + grace;
    let stdout = collect(&stdout, read_by);
    let stderr = collect(&stderr, read_by);
    match (stdout, stderr) {
        (Some(stdout), Some(stderr)) => Ok(Some(Output {
            status,
            stdout,
            stderr,
        })),
        _ => Ok(None),
    }
}

/// Reads a pipe to its end on another thread, so a full pipe cannot block the child. The bytes
/// are sent back on the returned channel.
fn drain<R: Read + Send + 'static>(pipe: Option<R>) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut bytes);
        }
        // The receiver may be gone after a timeout. Then nobody needs the bytes.
        let _ = tx.send(bytes);
    });
    rx
}

/// The bytes of a pipe, or `None` when they are not complete by `until`.
fn collect(rx: &mpsc::Receiver<Vec<u8>>, until: Instant) -> Option<Vec<u8>> {
    rx.recv_timeout(until.saturating_duration_since(Instant::now()))
        .ok()
}

fn check_repo_root(wiki_root: &Path) -> Result<(), GitError> {
    let output = run_git(wiki_root, &["rev-parse", "--show-prefix"])?;
    if !output.status.success() {
        return Err(GitError::NotARepo);
    }
    // An empty prefix means the folder is the top of its repository.
    if !output.stdout.iter().all(|b| b.is_ascii_whitespace()) {
        return Err(GitError::NotARepo);
    }
    Ok(())
}

/// Paths must be relative and made of normal names only.
fn check_rel_path(path: &Path) -> Result<(), GitError> {
    let text = path.to_string_lossy().into_owned();
    let normal = !path.is_absolute()
        && !text.starts_with(':')
        && !text.is_empty()
        && path.components().all(|c| matches!(c, Component::Normal(_)));
    if normal {
        Ok(())
    } else {
        Err(GitError::UnsafePath { path: text })
    }
}

/// True when the index holds a staged change. Untracked and ignored entries do not count.
fn has_staged(wiki_root: &Path) -> Result<bool, GitError> {
    let output = run_git(wiki_root, &["status", "--porcelain"])?;
    check_success(&output, "status")?;
    Ok(output.stdout.split(|b| *b == b'\n').any(|line| {
        line.first()
            .is_some_and(|x| !matches!(x, b' ' | b'?' | b'!'))
    }))
}

/// Stages `staged` and commits. Errors before the commit are returned as they are. Nothing in
/// here fails after the commit: a missing hash only leaves [`CommitInfo::Committed`] without one.
fn stage_and_commit(
    wiki_root: &Path,
    staged: &[String],
    message: &str,
) -> Result<CommitInfo, GitError> {
    let mut add: Vec<&str> = vec!["add", "--"];
    add.extend(staged.iter().map(String::as_str));
    let output = run_git(wiki_root, &add)?;
    check_success(&output, "add")?;

    if !has_staged(wiki_root)? {
        return Ok(CommitInfo::Unchanged);
    }
    // `--no-verify`: the hooks of the wiki repository do not run for this commit.
    let output = run_git(wiki_root, &["commit", "--no-verify", "-m", message])?;
    if !output.status.success() {
        if is_identity_error(&output.stderr) {
            return Err(GitError::NoIdentity);
        }
        return Err(GitError::Failed {
            command: "commit",
            code: output.status.code(),
        });
    }
    Ok(CommitInfo::Committed {
        hash: head_hash(wiki_root),
    })
}

/// The full id of `HEAD`, or `None` when git cannot give it.
fn head_hash(wiki_root: &Path) -> Option<String> {
    let output = run_git(wiki_root, &["rev-parse", "HEAD"]).ok()?;
    if !output.status.success() {
        return None;
    }
    let hash = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!hash.is_empty()).then_some(hash)
}

/// Undoes what this run did before a failed commit: unstages its paths and puts the old
/// `last_seq` back.
///
/// `err` is returned when both undo steps work. When the old `last_seq` cannot be put back, that
/// error is returned, because the state then needs a manual check. When only the unstage fails,
/// [`GitError::UnstageFailed`] keeps `err` as its cause.
fn roll_back(
    wiki_root: &Path,
    staged: &[String],
    previous: Option<Vec<u8>>,
    err: GitError,
) -> GitError {
    let unstaged = unstage(wiki_root, staged);
    let restored = restore_state(wiki_root, previous);
    match (unstaged, restored) {
        (_, Err(undo)) => undo,
        (Ok(()), Ok(())) => err,
        (Err(_), Ok(())) => GitError::UnstageFailed {
            cause: Box::new(err),
            index_lock: index_lock_present(wiki_root),
        },
    }
}

/// Runs `git reset -q -- <staged>`. Only the paths of this run are unstaged.
fn unstage(wiki_root: &Path, staged: &[String]) -> Result<(), GitError> {
    let mut reset: Vec<&str> = vec!["reset", "-q", "--"];
    reset.extend(staged.iter().map(String::as_str));
    let output = run_git(wiki_root, &reset)?;
    check_success(&output, "reset")
}

/// True when the index lock file of `wiki_root` exists. Only reads: the lock is never removed.
/// Returns `false` when git cannot give the lock path.
fn index_lock_present(wiki_root: &Path) -> bool {
    let Ok(output) = run_git(wiki_root, &["rev-parse", "--git-path", INDEX_LOCK]) else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    wiki_root.join(text.trim()).exists()
}

fn check_success(output: &Output, command: &'static str) -> Result<(), GitError> {
    if output.status.success() {
        Ok(())
    } else {
        Err(GitError::Failed {
            command,
            code: output.status.code(),
        })
    }
}

/// Git's English identity messages, shown because `LC_ALL=C` is set for every run.
fn is_identity_error(stderr: &[u8]) -> bool {
    let text = String::from_utf8_lossy(stderr);
    text.contains("Please tell me who you are")
        || text.contains("Author identity unknown")
        || text.contains("unable to auto-detect email address")
}

fn state_file(wiki_root: &Path) -> PathBuf {
    wiki_root.join(STATE_FILE_REL)
}

/// The bytes of `last_seq` before this call, or `None` when the file did not exist.
fn read_previous_state(wiki_root: &Path) -> Result<Option<Vec<u8>>, GitError> {
    match fs::read(state_file(wiki_root)) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

fn restore_state(wiki_root: &Path, previous: Option<Vec<u8>>) -> Result<(), GitError> {
    let path = state_file(wiki_root);
    let result = match previous {
        Some(bytes) => write_atomic(&path, &bytes),
        None => match fs::remove_file(&path) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            other => other,
        },
    };
    result.map_err(|source| GitError::RestoreFailed { source })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::read_last_seq;

    /// Makes a repository with a local identity, so commits work on any machine.
    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        git(dir.path(), &["init", "-q"]);
        git(dir.path(), &["config", "user.name", "wiki-test"]);
        git(
            dir.path(),
            &["config", "user.email", "wiki-test@example.invalid"],
        );
        dir
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("run git");
        assert!(output.status.success(), "git {args:?} failed");
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    fn write_note(dir: &Path, rel: &str, text: &str) {
        let file = dir.join(rel);
        fs::create_dir_all(file.parent().expect("parent")).expect("mkdir");
        fs::write(file, text).expect("write note");
    }

    fn commit_count(dir: &Path) -> usize {
        git(dir, &["rev-list", "--count", "HEAD"])
            .trim()
            .parse()
            .expect("count")
    }

    #[test]
    fn note_and_last_seq_are_in_one_commit() {
        let dir = repo();
        write_note(
            dir.path(),
            "notes/topic/2026-03-01-a.md",
            "---\ntitle: a\n---\n",
        );
        let paths = [PathBuf::from("notes/topic/2026-03-01-a.md")];
        let info = commit_wiki(dir.path(), &paths, 7, "feat: 테스트 커밋").expect("commit");
        let head = git(dir.path(), &["rev-parse", "HEAD"]).trim().to_owned();
        assert_eq!(info, CommitInfo::Committed { hash: Some(head) });
        assert_eq!(commit_count(dir.path()), 1);
        let files = git(dir.path(), &["show", "--name-only", "--format=", "HEAD"]);
        assert!(files.contains("notes/topic/2026-03-01-a.md"), "{files}");
        assert!(files.contains(".llm-wiki/last_seq"), "{files}");
    }

    #[test]
    fn nothing_changed_is_unchanged_and_makes_no_commit() {
        let dir = repo();
        write_note(dir.path(), "notes/topic/a.md", "x\n");
        let paths = [PathBuf::from("notes/topic/a.md")];
        commit_wiki(dir.path(), &paths, 3, "first").expect("first commit");
        let info = commit_wiki(dir.path(), &paths, 3, "second").expect("second call");
        assert_eq!(info, CommitInfo::Unchanged);
        assert_eq!(commit_count(dir.path()), 1);
    }

    #[test]
    fn folder_outside_a_repository_is_not_a_repo() {
        let dir = tempfile::tempdir().expect("tempdir");
        let err = commit_wiki(dir.path(), &[], 1, "msg").unwrap_err();
        assert!(matches!(err, GitError::NotARepo));
        assert!(!dir.path().join(".llm-wiki").exists());
    }

    #[test]
    fn subfolder_of_a_repository_is_not_a_repo() {
        let dir = repo();
        let sub = dir.path().join("wiki");
        fs::create_dir_all(&sub).expect("mkdir");
        let err = commit_wiki(&sub, &[], 1, "msg").unwrap_err();
        assert!(matches!(err, GitError::NotARepo));
    }

    #[test]
    fn push_and_other_git_commands_are_refused() {
        let dir = repo();
        for args in [
            vec!["push", "origin", "main"],
            vec!["fetch"],
            vec!["remote", "add", "x", "https://example.invalid/x.git"],
            vec!["reset", "--hard"],
            vec!["-c", "core.hooksPath=/dev/null", "status"],
        ] {
            let err = run_git(dir.path(), &args).unwrap_err();
            assert!(
                matches!(err, GitError::CommandNotAllowed { .. }),
                "{args:?} should be refused, got {err:?}"
            );
        }
    }

    #[test]
    fn identity_message_is_recognised_in_english() {
        assert!(is_identity_error(
            b"*** Please tell me who you are.\nAuthor identity unknown\n"
        ));
        assert!(is_identity_error(
            b"fatal: unable to auto-detect email address\n"
        ));
        assert!(!is_identity_error(
            b"nothing to commit, working tree clean\n"
        ));
    }

    #[test]
    fn allowed_commands_still_run() {
        let dir = repo();
        let output = run_git(dir.path(), &["status", "--porcelain"]).expect("status");
        assert!(output.status.success());
    }

    #[test]
    fn staged_change_by_someone_else_is_refused() {
        let dir = repo();
        write_note(dir.path(), "other.txt", "not ours\n");
        git(dir.path(), &["add", "other.txt"]);
        let err = commit_wiki(dir.path(), &[], 5, "msg").unwrap_err();
        assert!(matches!(err, GitError::StagedChanges));
        assert_eq!(read_last_seq(dir.path()).expect("read"), 0);
    }

    #[test]
    fn unsafe_path_is_refused_before_anything_runs() {
        let dir = repo();
        for bad in ["../x.md", "/abs/x.md", ":(glob)*", ""] {
            let err = commit_wiki(dir.path(), &[PathBuf::from(bad)], 5, "msg").unwrap_err();
            assert!(matches!(err, GitError::UnsafePath { .. }), "{bad:?}");
        }
        assert!(!dir.path().join(".llm-wiki").exists());
    }

    /// Makes every commit in `dir` fail: git must sign it with a program that does not exist.
    fn make_commits_fail(dir: &Path) {
        git(dir, &["config", "commit.gpgsign", "true"]);
        git(
            dir,
            &["config", "gpg.program", "/nonexistent/llm-wiki-test-gpg"],
        );
    }

    #[test]
    fn failed_commit_puts_old_last_seq_back_and_unstages_notes() {
        let dir = repo();
        write_note(
            dir.path(),
            "notes/topic/a.md",
            "x
",
        );
        write_last_seq(dir.path(), 3).expect("seed");
        make_commits_fail(dir.path());
        let paths = [PathBuf::from("notes/topic/a.md")];
        let err = commit_wiki(dir.path(), &paths, 9, "msg").unwrap_err();
        assert!(matches!(
            err,
            GitError::Failed {
                command: "commit",
                ..
            }
        ));
        assert_eq!(read_last_seq(dir.path()).expect("read"), 3);
        assert_eq!(commit_count_or_zero(dir.path()), 0);
        let staged = git(dir.path(), &["diff", "--cached", "--name-only"]);
        assert!(staged.trim().is_empty(), "staged after failure: {staged}");
    }

    #[test]
    fn head_hash_is_none_without_commits() {
        let dir = repo();
        assert_eq!(head_hash(dir.path()), None);
    }

    #[cfg(unix)]
    #[test]
    fn commit_does_not_run_the_pre_commit_hook() {
        let dir = repo();
        write_note(
            dir.path(),
            "notes/topic/a.md",
            "x
",
        );
        let hook = dir.path().join(".git/hooks/pre-commit");
        fs::write(
            &hook,
            "#!/bin/sh
exit 1
",
        )
        .expect("hook");
        let mut perms = fs::metadata(&hook).expect("meta").permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        fs::set_permissions(&hook, perms).expect("chmod");
        let paths = [PathBuf::from("notes/topic/a.md")];
        let info = commit_wiki(dir.path(), &paths, 4, "msg").expect("commit with hook present");
        assert!(matches!(info, CommitInfo::Committed { hash: Some(_) }));
        assert_eq!(commit_count(dir.path()), 1);
    }

    #[test]
    fn reset_is_allowed_only_in_the_quiet_paths_form() {
        assert!(is_allowed_reset(&["reset", "-q", "--", "notes/topic/a.md"]));
        assert!(is_allowed_reset(&[
            "reset",
            "-q",
            "--",
            ".llm-wiki/last_seq",
            "notes/topic/a.md",
        ]));
        for args in [
            vec!["reset", "--hard"],
            vec!["reset", "--mixed", "--", "a.md"],
            vec!["reset", "-q"],
            vec!["reset", "-q", "--"],
            vec!["reset", "-q", "--", ""],
            vec!["reset", "--", "a.md"],
            vec!["reset", "-q", "a.md"],
            vec!["reset", "--soft", "--", "a.md"],
        ] {
            assert!(!is_allowed_reset(&args), "{args:?} must be refused");
        }
    }

    #[test]
    fn reset_with_other_shape_is_refused_by_run_git() {
        let dir = repo();
        let err = run_git(dir.path(), &["reset", "--hard"]).unwrap_err();
        assert!(matches!(err, GitError::CommandNotAllowed { .. }));
    }

    #[cfg(unix)]
    #[test]
    fn process_that_runs_too_long_is_killed() {
        let mut slow = Command::new("sleep");
        slow.arg("5");
        let out = run_limited(&mut slow, Duration::from_millis(100)).expect("spawn");
        assert!(out.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn process_that_ends_in_time_returns_its_output() {
        let mut quick = Command::new("sh");
        quick.args(["-c", "echo hi"]);
        let out = run_limited(&mut quick, Duration::from_secs(10))
            .expect("spawn")
            .expect("in time");
        assert_eq!(
            out.stdout,
            b"hi
"
        );
    }

    /// A child process that fails or never ends, for [`wait_limited`].
    struct FakeChild {
        poll_fails: bool,
        stopped: bool,
    }

    impl Reap for FakeChild {
        fn poll_status(&mut self) -> io::Result<Option<ExitStatus>> {
            if self.poll_fails {
                Err(io::Error::other("poll failed"))
            } else {
                Ok(None)
            }
        }

        fn stop(&mut self) {
            self.stopped = true;
        }
    }

    #[test]
    fn failed_poll_stops_the_child_and_returns_the_error() {
        let mut child = FakeChild {
            poll_fails: true,
            stopped: false,
        };
        let far = Instant::now() + Duration::from_secs(60);
        assert!(wait_limited(&mut child, far).is_err());
        assert!(child.stopped, "a child whose poll failed must be stopped");
    }

    #[test]
    fn child_still_running_at_the_deadline_is_stopped() {
        let mut child = FakeChild {
            poll_fails: false,
            stopped: false,
        };
        let out = wait_limited(&mut child, Instant::now()).expect("no io error");
        assert!(out.is_none());
        assert!(child.stopped, "a child past its deadline must be stopped");
    }

    #[cfg(unix)]
    #[test]
    fn output_held_open_by_a_helper_process_does_not_block_forever() {
        // The background `sleep` keeps the pipe open after `sh` has ended.
        let mut helper = Command::new("sh");
        helper.args(["-c", "sleep 3 & echo hi"]);
        let started = Instant::now();
        let out = run_limited_with_grace(
            &mut helper,
            Duration::from_secs(10),
            Duration::from_millis(200),
        )
        .expect("spawn");
        assert!(
            out.is_none(),
            "output is not complete, so no output is returned"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "waited {:?} for the output",
            started.elapsed()
        );
    }

    /// Stages `rel` in `dir` with git, as a commit would.
    fn stage_for_test(dir: &Path, rel: &str) -> Vec<String> {
        git(dir, &["add", "--", rel]);
        vec![rel.to_owned(), STATE_FILE_REL.to_owned()]
    }

    #[test]
    fn timeout_without_index_lock_keeps_the_timeout_error() {
        let dir = repo();
        write_note(dir.path(), "notes/topic/a.md", "x\n");
        let staged = stage_for_test(dir.path(), "notes/topic/a.md");
        let err = roll_back(
            dir.path(),
            &staged,
            None,
            GitError::Timeout {
                command: "commit".to_owned(),
            },
        );
        assert!(
            matches!(err, GitError::Timeout { .. }),
            "the original error must stay: {err:?}"
        );
        assert!(
            git(dir.path(), &["diff", "--cached", "--name-only"])
                .trim()
                .is_empty()
        );
    }

    #[test]
    fn index_lock_left_behind_is_reported_and_not_removed() {
        let dir = repo();
        write_note(dir.path(), "notes/topic/a.md", "x\n");
        write_last_seq(dir.path(), 3).expect("seed");
        let previous = read_previous_state(dir.path()).expect("read");
        write_last_seq(dir.path(), 9).expect("new value");
        let staged = stage_for_test(dir.path(), "notes/topic/a.md");
        let lock = dir.path().join(".git").join("index.lock");
        fs::write(&lock, b"").expect("lock");

        let err = roll_back(
            dir.path(),
            &staged,
            previous,
            GitError::Timeout {
                command: "commit".to_owned(),
            },
        );
        match err {
            GitError::UnstageFailed { cause, index_lock } => {
                assert!(index_lock, "the lock must be reported");
                assert!(matches!(*cause, GitError::Timeout { .. }), "{cause:?}");
            }
            other => panic!("expected UnstageFailed, got {other:?}"),
        }
        assert!(lock.exists(), "the lock file must not be removed");
        assert_eq!(read_last_seq(dir.path()).expect("read"), 3);
    }

    #[test]
    fn moved_head_after_timeout_keeps_the_commit_and_last_seq() {
        let dir = repo();
        write_note(dir.path(), "notes/topic/a.md", "x\n");
        let first = [PathBuf::from("notes/topic/a.md")];
        commit_wiki(dir.path(), &first, 3, "first").expect("first commit");
        let head_before = head_hash(dir.path());

        write_note(dir.path(), "notes/topic/b.md", "y\n");
        write_last_seq(dir.path(), 3).expect("seed");
        let previous = read_previous_state(dir.path()).expect("read");
        write_last_seq(dir.path(), 9).expect("new value");
        let staged = stage_for_test(dir.path(), "notes/topic/b.md");
        // The commit lands in git, and then the run reports a timeout.
        git(dir.path(), &["commit", "-q", "--no-verify", "-m", "second"]);

        let info = after_failed_commit(
            dir.path(),
            &staged,
            previous,
            head_before,
            GitError::Timeout {
                command: "commit".to_owned(),
            },
        )
        .expect("the commit stands");
        let head = head_hash(dir.path());
        assert_eq!(info, CommitInfo::Committed { hash: head });
        assert_eq!(read_last_seq(dir.path()).expect("read"), 9);
        assert_eq!(commit_count(dir.path()), 2);
    }

    #[cfg(unix)]
    fn commit_count_or_zero(dir: &Path) -> usize {
        let output = Command::new("git")
            .args(["rev-list", "--count", "HEAD"])
            .current_dir(dir)
            .output()
            .expect("run git");
        if output.status.success() {
            String::from_utf8_lossy(&output.stdout)
                .trim()
                .parse()
                .expect("count")
        } else {
            0
        }
    }
}
