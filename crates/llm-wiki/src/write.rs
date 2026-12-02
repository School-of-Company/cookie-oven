//! Writes proposed notes into the wiki folder.
//!
//! Every path is checked before the first file is written. A path must be `notes/<type>/<file>.md`
//! with normal names only. No `..`, no absolute path, no hidden name, and no symbolic link on the
//! way. Each note is written to a temporary file in the same folder, then renamed over the target.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::generate::ProposedNote;
use crate::validate::windows_unsafe_name;

/// Why notes could not be written. No variant carries note text.
#[derive(Debug, thiserror::Error)]
pub enum WriteError {
    /// The path is not a safe `notes/<type>/<file>.md` path. Nothing was written.
    #[error("unsafe note path: {path}")]
    UnsafePath { path: String },
    /// Two proposals name the same path. Nothing was written.
    #[error("two proposals use the same path: {path}")]
    DuplicatePath { path: String },
    /// A file could not be written or renamed. Notes before it may already be written.
    #[error("cannot write {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

/// Writes every note under `wiki_root`. Returns the written paths, relative to `wiki_root`.
///
/// All paths are checked first (see [`check_notes`]). If one is unsafe, no file is touched. An
/// existing file at the same path is replaced.
pub fn write_notes(wiki_root: &Path, notes: &[ProposedNote]) -> Result<Vec<PathBuf>, WriteError> {
    let targets = check_notes(wiki_root, notes)?;
    let mut pending = Pending::default();
    for (note, rel) in notes.iter().zip(&targets) {
        pending.insert(rel.clone(), note.content.clone());
    }
    pending.write_all(wiki_root, |path, source| WriteError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(targets)
}

/// Checks the paths of `notes` without writing anything. Returns the relative paths, in order.
/// Refuses unsafe paths, a symbolic link on the way, and two notes with one path.
pub(crate) fn check_notes(
    wiki_root: &Path,
    notes: &[ProposedNote],
) -> Result<Vec<PathBuf>, WriteError> {
    let mut seen = HashSet::new();
    let mut targets = Vec::with_capacity(notes.len());
    for note in notes {
        let rel = safe_rel_path(&note.path)?;
        check_no_symlink(wiki_root, &rel, &note.path)?;
        if !seen.insert(rel.clone()) {
            return Err(WriteError::DuplicatePath {
                path: note.path.clone(),
            });
        }
        targets.push(rel);
    }
    Ok(targets)
}

/// The new text of every file that one run changes, by path relative to the wiki folder.
///
/// A run plans all its changes here first. Each planning step reads the text that the earlier
/// steps left, so the steps still apply one after another. Nothing is written until
/// [`Pending::write_all`] runs, after every step has passed.
#[derive(Debug, Default)]
pub(crate) struct Pending {
    files: BTreeMap<PathBuf, String>,
}

impl Pending {
    /// Sets the new text of `rel`. A later call for the same path replaces the text.
    pub(crate) fn insert(&mut self, rel: PathBuf, text: String) {
        self.files.insert(rel, text);
    }

    /// The text that `rel` has now: the planned text, or the file on disk when nothing is planned.
    pub(crate) fn read(&self, wiki_root: &Path, rel: &Path) -> io::Result<String> {
        match self.files.get(rel) {
            Some(text) => Ok(text.clone()),
            None => fs::read_to_string(wiki_root.join(rel)),
        }
    }

    /// The planned text of `rel`, if a step planned one.
    pub(crate) fn get(&self, rel: &Path) -> Option<&str> {
        self.files.get(rel).map(String::as_str)
    }

    /// Writes every planned file. `err` turns the I/O error of one file into the caller's error.
    /// Files written before a failure stay written.
    pub(crate) fn write_all<E>(
        &self,
        wiki_root: &Path,
        err: impl Fn(&Path, io::Error) -> E,
    ) -> Result<(), E> {
        for (rel, text) in &self.files {
            write_atomic(&wiki_root.join(rel), text.as_bytes())
                .map_err(|source| err(rel, source))?;
        }
        Ok(())
    }
}

/// Counts the temporary files of this process, so each name is used once.
static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Writes `bytes` to `path` through a temporary file in the same folder, then renames it.
/// Creates missing parent folders. The temporary name starts with `.`, so the index skips it.
///
/// The temporary file is created with `create_new`. A file or link that already has its name is
/// an error, and it is never written through. The name holds the process id and a counter.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no parent folder"))?;
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no file name"))?
        .to_string_lossy()
        .into_owned();
    fs::create_dir_all(dir)?;
    let tmp = dir.join(temp_name(&name));
    let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
    let result = file.write_all(bytes).and_then(|()| {
        drop(file);
        fs::rename(&tmp, path)
    });
    if result.is_err() {
        // Best effort: the original error is what matters. The file was created by this call.
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// A temporary file name for `name`: `.<name>.<process id>.<counter>.tmp`.
fn temp_name(name: &str) -> String {
    let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!(".{name}.{}.{n}.tmp", std::process::id())
}

/// Accepts only `notes/<type>/<file>.md` with plain names. Returns the path as a relative `PathBuf`.
fn safe_rel_path(raw: &str) -> Result<PathBuf, WriteError> {
    let unsafe_path = || WriteError::UnsafePath {
        path: raw.to_owned(),
    };
    if raw.contains('\\') || raw.contains('\0') {
        return Err(unsafe_path());
    }
    let parts: Vec<&str> = raw.split('/').collect();
    if parts.len() != 3 || parts[0] != "notes" {
        return Err(unsafe_path());
    }
    for part in &parts {
        let plain = !part.is_empty()
            && !part.starts_with('.')
            && !part.contains(':')
            && !part.chars().any(char::is_control)
            && !windows_unsafe_name(part);
        if !plain {
            return Err(unsafe_path());
        }
    }
    let is_md = Path::new(parts[2])
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("md"));
    if !is_md {
        return Err(unsafe_path());
    }
    Ok(parts.iter().collect())
}

/// Fails when a folder or the file on the path is a symbolic link. Missing parts are fine.
fn check_no_symlink(wiki_root: &Path, rel: &Path, raw: &str) -> Result<(), WriteError> {
    let mut current = wiki_root.to_path_buf();
    for part in rel.components() {
        current.push(part);
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(WriteError::UnsafePath {
                    path: raw.to_owned(),
                });
            }
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(source) => {
                return Err(WriteError::Io {
                    path: rel.to_path_buf(),
                    source,
                });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(path: &str, content: &str) -> ProposedNote {
        ProposedNote {
            path: path.to_owned(),
            content: content.to_owned(),
        }
    }

    #[test]
    fn writes_note_and_creates_missing_folder() {
        let dir = tempfile::tempdir().expect("tempdir");
        let written = write_notes(
            dir.path(),
            &[note("notes/topic/2026-03-01-a.md", "---\ntitle: a\n---\n")],
        )
        .expect("write");
        assert_eq!(written, vec![PathBuf::from("notes/topic/2026-03-01-a.md")]);
        let text =
            fs::read_to_string(dir.path().join("notes/topic/2026-03-01-a.md")).expect("read");
        assert_eq!(text, "---\ntitle: a\n---\n");
    }

    #[test]
    fn existing_file_is_replaced() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_notes(dir.path(), &[note("notes/topic/a.md", "old\n")]).expect("first");
        write_notes(dir.path(), &[note("notes/topic/a.md", "new\n")]).expect("second");
        let text = fs::read_to_string(dir.path().join("notes/topic/a.md")).expect("read");
        assert_eq!(text, "new\n");
    }

    #[test]
    fn unsafe_path_is_refused_and_nothing_is_written() {
        let bad_paths = [
            "../notes/topic/x.md",
            "/abs/notes/topic/x.md",
            "notes/../topic/x.md",
            "notes/./topic/x.md",
            "notes/topic/../x.md",
            "other/topic/x.md",
            "notes/topic/x.txt",
            "notes/topic/sub/x.md",
            "notes/.hidden/x.md",
            "notes/topic/.x.md",
            "notes\\topic\\x.md",
            "notes//x.md",
            "notes/topic/",
            "notes/topic/C:x.md",
            "",
        ];
        for bad in bad_paths {
            let dir = tempfile::tempdir().expect("tempdir");
            let err = write_notes(
                dir.path(),
                &[note("notes/topic/ok.md", "ok\n"), note(bad, "bad\n")],
            )
            .unwrap_err();
            assert!(
                matches!(err, WriteError::UnsafePath { .. }),
                "path {bad:?} should be unsafe, got {err:?}"
            );
            assert!(
                !dir.path().join("notes").exists(),
                "no folder may be created for {bad:?}"
            );
        }
    }

    #[test]
    fn duplicate_path_is_refused_and_nothing_is_written() {
        let dir = tempfile::tempdir().expect("tempdir");
        let err = write_notes(
            dir.path(),
            &[
                note("notes/topic/a.md", "1\n"),
                note("notes/topic/a.md", "2\n"),
            ],
        )
        .unwrap_err();
        assert!(matches!(err, WriteError::DuplicatePath { .. }));
        assert!(!dir.path().join("notes").exists());
    }

    #[test]
    fn windows_device_and_trailing_names_are_refused() {
        for bad in [
            "notes/con/2026-03-01-a.md",
            "notes/nul/2026-03-01-a.md",
            "notes/topic./2026-03-01-a.md",
            "notes/topic/2026-03-01-a.md.",
            "notes/topic/2026-03-01-a.md ",
        ] {
            let dir = tempfile::tempdir().expect("tempdir");
            let err = write_notes(dir.path(), &[note(bad, "x\n")]).unwrap_err();
            assert!(
                matches!(err, WriteError::UnsafePath { .. }),
                "{bad:?} should be unsafe, got {err:?}"
            );
        }
    }

    #[test]
    fn temp_names_differ_for_each_write() {
        let first = temp_name("a.md");
        let second = temp_name("a.md");
        assert_ne!(first, second);
        assert!(first.starts_with(".a.md.") && first.ends_with(".tmp"));
    }

    #[cfg(unix)]
    #[test]
    fn planted_link_at_the_old_fixed_temp_name_is_not_followed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let outside = tempfile::tempdir().expect("outside");
        let target = outside.path().join("victim.txt");
        fs::create_dir_all(dir.path().join("notes/topic")).expect("mkdir");
        std::os::unix::fs::symlink(&target, dir.path().join("notes/topic/.a.md.tmp"))
            .expect("link");
        write_notes(dir.path(), &[note("notes/topic/a.md", "new\n")]).expect("write");
        assert!(!target.exists(), "the link target must not be written");
        let text = fs::read_to_string(dir.path().join("notes/topic/a.md")).expect("read");
        assert_eq!(text, "new\n");
    }

    #[test]
    fn failed_rename_removes_the_temporary_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        // A folder at the target path makes the rename fail.
        fs::create_dir_all(dir.path().join("notes/topic/a.md")).expect("mkdir");
        let err = write_atomic(&dir.path().join("notes/topic/a.md"), b"x\n");
        assert!(err.is_err());
        let leftovers: Vec<String> = fs::read_dir(dir.path().join("notes/topic"))
            .expect("read dir")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with('.'))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_folder_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let outside = tempfile::tempdir().expect("outside");
        fs::create_dir_all(dir.path().join("notes")).expect("mkdir");
        std::os::unix::fs::symlink(outside.path(), dir.path().join("notes/linked")).expect("link");
        let err = write_notes(dir.path(), &[note("notes/linked/a.md", "x\n")]).unwrap_err();
        assert!(matches!(err, WriteError::UnsafePath { .. }));
        assert!(!outside.path().join("a.md").exists());
    }

    #[test]
    fn pending_read_prefers_planned_text_over_disk() {
        // 계획된 텍스트가 디스크의 파일 내용보다 먼저 읽힌다.
        let dir = tempfile::tempdir().expect("tempdir");
        fs::create_dir_all(dir.path().join("notes/topic")).expect("mkdir");
        fs::write(dir.path().join("notes/topic/a.md"), "disk\n").expect("write disk");
        let mut p = Pending::default();
        p.insert(PathBuf::from("notes/topic/a.md"), "planned\n".to_owned());
        assert_eq!(
            p.read(dir.path(), Path::new("notes/topic/a.md"))
                .expect("read"),
            "planned\n"
        );
        assert!(p.read(dir.path(), Path::new("notes/topic/b.md")).is_err());
    }

    #[test]
    fn pending_write_all_writes_every_planned_file() {
        // write_all 은 계획된 모든 파일을 각 경로에 쓴다.
        let dir = tempfile::tempdir().expect("tempdir");
        let mut p = Pending::default();
        p.insert(PathBuf::from("notes/topic/a.md"), "first\n".to_owned());
        p.insert(PathBuf::from("notes/decision/b.md"), "second\n".to_owned());
        p.write_all(dir.path(), |_, e| e).expect("write_all");
        let a = fs::read_to_string(dir.path().join("notes/topic/a.md")).expect("read a");
        let b = fs::read_to_string(dir.path().join("notes/decision/b.md")).expect("read b");
        assert_eq!(a, "first\n");
        assert_eq!(b, "second\n");
    }
}
