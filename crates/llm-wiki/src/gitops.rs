//! Commits written notes and the `last_seq` file in one git commit.
//!
//! Git is run with `std::process::Command` and an argument list. No shell is used.
//! Only the subcommands in [`ALLOWED_GIT`] can run: `rev-parse`, `add`, `commit`, `status`.
//! There is no `push`, `fetch`, `remote` or `reset` here, and nothing in this module sends data
//! to another repository.

use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output};

use crate::state::{StateError, write_last_seq};
use crate::write::write_atomic;

/// The only git subcommands this module may run.
pub const ALLOWED_GIT: [&str; 4] = ["rev-parse", "add", "commit", "status"];

/// `last_seq` path relative to the wiki folder. Git paths use `/`.
const STATE_FILE_REL: &str = ".llm-wiki/last_seq";

/// Result of [`commit_wiki`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitInfo {
    /// A commit was made. `hash` is the full commit id.
    Committed { hash: String },
    /// Nothing changed in the notes or in `last_seq`. No commit was made.
    Unchanged,
}

/// Why a git commit could not be made. No variant carries note or message text.
#[derive(Debug, thiserror::Error)]
pub enum GitError {
    /// The wiki folder is not the top of a git repository.
    #[error("wiki folder is not the root of a git repository")]
    NotARepo,
    /// The first argument is not in [`ALLOWED_GIT`]. Nothing was run.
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
    /// git could not be started, or a file could not be read.
    #[error("cannot run git: {0}")]
    Io(#[from] io::Error),
}

/// Writes `last_seq`, stages `paths` and `last_seq`, and commits them with `message`.
///
/// `paths` are relative to `wiki_root`. The commit is made only when the staged set changed.
/// If the commit fails, the old `last_seq` value is put back. This keeps the file in step with
/// the commits. Nothing is pushed.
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
    let previous = read_previous_state(wiki_root)?;
    write_last_seq(wiki_root, last_seq)?;
    match stage_and_commit(wiki_root, paths, message) {
        Ok(info) => Ok(info),
        Err(err) => {
            restore_state(wiki_root, previous)?;
            Err(err)
        }
    }
}

/// Runs `git <args>` in `wiki_root`. `args[0]` must be in [`ALLOWED_GIT`].
fn run_git(wiki_root: &Path, args: &[&str]) -> Result<Output, GitError> {
    let command = args.first().copied().unwrap_or("");
    if !ALLOWED_GIT.contains(&command) {
        return Err(GitError::CommandNotAllowed {
            command: command.to_owned(),
        });
    }
    let output = Command::new("git")
        .args(args)
        .current_dir(wiki_root)
        .env("LC_ALL", "C")
        .env("LANG", "C")
        .env("GIT_LITERAL_PATHSPECS", "1")
        .output()?;
    Ok(output)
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

fn stage_and_commit(
    wiki_root: &Path,
    paths: &[PathBuf],
    message: &str,
) -> Result<CommitInfo, GitError> {
    let mut add: Vec<String> = vec!["add".to_owned(), "--".to_owned()];
    add.extend(paths.iter().map(|p| p.to_string_lossy().replace('\\', "/")));
    add.push(STATE_FILE_REL.to_owned());
    let add_refs: Vec<&str> = add.iter().map(String::as_str).collect();
    let output = run_git(wiki_root, &add_refs)?;
    check_success(&output, "add")?;

    if !has_staged(wiki_root)? {
        return Ok(CommitInfo::Unchanged);
    }
    let output = run_git(wiki_root, &["commit", "-m", message])?;
    if !output.status.success() {
        if is_identity_error(&output.stderr) {
            return Err(GitError::NoIdentity);
        }
        return Err(GitError::Failed {
            command: "commit",
            code: output.status.code(),
        });
    }
    let output = run_git(wiki_root, &["rev-parse", "HEAD"])?;
    check_success(&output, "rev-parse")?;
    let hash = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    Ok(CommitInfo::Committed { hash })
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
        assert_eq!(info, CommitInfo::Committed { hash: head });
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

    #[cfg(unix)]
    #[test]
    fn failed_commit_puts_old_last_seq_back() {
        let dir = repo();
        write_note(dir.path(), "notes/topic/a.md", "x\n");
        write_last_seq(dir.path(), 3).expect("seed");
        let hook = dir.path().join(".git/hooks/pre-commit");
        fs::write(&hook, "#!/bin/sh\nexit 1\n").expect("hook");
        let mut perms = fs::metadata(&hook).expect("meta").permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        fs::set_permissions(&hook, perms).expect("chmod");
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
