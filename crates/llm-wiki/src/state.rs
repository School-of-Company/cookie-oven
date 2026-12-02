//! The last processed `seq`, stored in the wiki repository.
//!
//! Path: `<wiki_dir>/.llm-wiki/last_seq`. The file holds one decimal number and a newline.
//! A missing file means `0`. A file that is not a number is an error. It is never read as `0`.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Error while reading or writing the `last_seq` file.
#[derive(Debug, thiserror::Error)]
pub enum StateError {
    /// The file could not be read or written.
    #[error("cannot access last_seq file: {0}")]
    Io(#[from] io::Error),
    /// The file content is not a decimal number. The content is not printed.
    #[error("last_seq file at {path} is not a number")]
    Corrupt { path: PathBuf },
}

const STATE_DIR: &str = ".llm-wiki";
const STATE_FILE: &str = "last_seq";

fn state_path(wiki_dir: &Path) -> PathBuf {
    wiki_dir.join(STATE_DIR).join(STATE_FILE)
}

/// Reads the last processed `seq`. Returns `0` when the file does not exist.
pub fn read_last_seq(wiki_dir: &Path) -> Result<u64, StateError> {
    let path = state_path(wiki_dir);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(err) => return Err(err.into()),
    };
    text.trim()
        .parse::<u64>()
        .map_err(|_| StateError::Corrupt { path })
}

/// Writes the last processed `seq`.
///
/// Writes a temporary file first, then renames it over `last_seq`.
pub fn write_last_seq(wiki_dir: &Path, seq: u64) -> Result<(), StateError> {
    let path = state_path(wiki_dir);
    let dir = path
        .parent()
        .expect("state path always has the .llm-wiki parent"); // invariant: state_path joins two components
    fs::create_dir_all(dir)?;
    let tmp = dir.join(format!("{STATE_FILE}.tmp"));
    fs::write(&tmp, format!("{seq}\n"))?;
    fs::rename(&tmp, &path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fresh_wiki() -> tempfile::TempDir {
        tempfile::tempdir().expect("tempdir")
    }

    #[test]
    fn missing_file_reads_as_zero() {
        let dir = fresh_wiki();
        assert_eq!(read_last_seq(dir.path()).expect("read"), 0);
    }

    #[test]
    fn write_then_read_round_trips() {
        let dir = fresh_wiki();
        write_last_seq(dir.path(), 42).expect("write");
        assert_eq!(read_last_seq(dir.path()).expect("read"), 42);
    }

    #[test]
    fn write_replaces_previous_value() {
        let dir = fresh_wiki();
        write_last_seq(dir.path(), 1).expect("write");
        write_last_seq(dir.path(), 99).expect("write");
        assert_eq!(read_last_seq(dir.path()).expect("read"), 99);
    }

    #[test]
    fn file_holds_number_and_newline() {
        let dir = fresh_wiki();
        write_last_seq(dir.path(), 7).expect("write");
        let text = fs::read_to_string(dir.path().join(".llm-wiki").join("last_seq")).expect("read");
        assert_eq!(text, "7\n");
    }

    #[test]
    fn non_numeric_content_is_error_not_zero() {
        let dir = fresh_wiki();
        fs::create_dir_all(dir.path().join(".llm-wiki")).expect("mkdir");
        fs::write(dir.path().join(".llm-wiki").join("last_seq"), "abc\n").expect("write");
        let err = read_last_seq(dir.path()).unwrap_err();
        assert!(matches!(err, StateError::Corrupt { .. }));
    }

    #[test]
    fn empty_content_is_error_not_zero() {
        let dir = fresh_wiki();
        fs::create_dir_all(dir.path().join(".llm-wiki")).expect("mkdir");
        fs::write(dir.path().join(".llm-wiki").join("last_seq"), "").expect("write");
        let err = read_last_seq(dir.path()).unwrap_err();
        assert!(matches!(err, StateError::Corrupt { .. }));
    }
}
