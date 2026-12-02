//! One-run-at-a-time lock: `<wiki>/.llm-wiki/run.lock`.
//!
//! The lock file is created with `create_new`, so two runs cannot both create it. A lock that
//! exists is never taken over automatically. A run that crashed leaves the file, and a person
//! removes it after checking that no run is active. The file holds the process id.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

const STATE_DIR: &str = ".llm-wiki";
const LOCK_FILE: &str = "run.lock";

/// Why the lock could not be taken.
#[derive(Debug, thiserror::Error)]
pub enum LockError {
    /// The lock file already exists. Another run holds it, or a run crashed.
    #[error("another run holds the lock: {path}")]
    AlreadyRunning { path: PathBuf },
    /// The lock folder or file could not be created.
    #[error("cannot create run lock: {0}")]
    Io(#[from] io::Error),
}

/// Holds the run lock until dropped. Dropping it removes the lock file.
#[derive(Debug)]
pub struct RunLock {
    path: PathBuf,
}

impl RunLock {
    /// Takes the lock for the wiki at `wiki_root`. Fails with `AlreadyRunning` if it is held.
    pub fn acquire(wiki_root: &Path) -> Result<Self, LockError> {
        let dir = wiki_root.join(STATE_DIR);
        fs::create_dir_all(&dir)?;
        let path = dir.join(LOCK_FILE);
        let mut file = match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                return Err(LockError::AlreadyRunning { path });
            }
            Err(err) => return Err(err.into()),
        };
        if let Err(err) = writeln!(file, "{}", std::process::id()) {
            drop(file);
            // Best effort: the file was created by this call, so it is safe to remove.
            let _ = fs::remove_file(&path);
            return Err(err.into());
        }
        Ok(Self { path })
    }
}

impl Drop for RunLock {
    fn drop(&mut self) {
        // Never panics. A failure here leaves the file, and the next run reports it.
        let _ = fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_acquire_is_refused_while_first_is_held() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _first = RunLock::acquire(dir.path()).expect("first");
        let err = RunLock::acquire(dir.path()).unwrap_err();
        assert!(matches!(err, LockError::AlreadyRunning { .. }));
    }

    #[test]
    fn lock_is_free_again_after_drop() {
        let dir = tempfile::tempdir().expect("tempdir");
        let first = RunLock::acquire(dir.path()).expect("first");
        drop(first);
        assert!(!dir.path().join(".llm-wiki").join("run.lock").exists());
        RunLock::acquire(dir.path()).expect("second after drop");
    }

    #[test]
    fn lock_file_holds_the_process_id() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _lock = RunLock::acquire(dir.path()).expect("acquire");
        let text =
            std::fs::read_to_string(dir.path().join(".llm-wiki").join("run.lock")).expect("read");
        assert_eq!(text.trim(), std::process::id().to_string());
    }

    #[test]
    fn acquire_creates_missing_state_folder() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(!dir.path().join(".llm-wiki").exists());
        let _lock = RunLock::acquire(dir.path()).expect("acquire");
        assert!(dir.path().join(".llm-wiki").is_dir());
    }

    #[test]
    fn drop_removes_only_the_lock_file_not_the_folder() {
        let dir = tempfile::tempdir().expect("tempdir");
        let lock = RunLock::acquire(dir.path()).expect("acquire");
        drop(lock);
        assert!(dir.path().join(".llm-wiki").is_dir());
        assert!(!dir.path().join(".llm-wiki").join("run.lock").exists());
    }
}
