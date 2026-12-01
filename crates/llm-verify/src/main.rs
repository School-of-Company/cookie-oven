//! `llm-verify [--json] --sources <FILE> <WIKI_DIR>`
//!
//! Exit codes: 0 every note passed, 1 at least one note failed (do not commit),
//! 2 usage, I/O or id-list error. See the library docs for the formats.

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use llm_verify::{IdSet, Report, verify_wiki};

const USAGE: &str = "usage: llm-verify [--json] --sources <FILE> <WIKI_DIR>";

struct Args {
    json: bool,
    sources: PathBuf,
    wiki: PathBuf,
}

fn parse_args(mut args: impl Iterator<Item = String>) -> Result<Args> {
    let mut json = false;
    let mut sources = None;
    let mut wiki = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--json" => json = true,
            "--sources" => {
                sources = Some(PathBuf::from(
                    args.next().context("--sources needs a file")?,
                ));
            }
            "-h" | "--help" => bail!("{USAGE}"),
            s if s.starts_with('-') => bail!("unknown option {s}\n{USAGE}"),
            _ if wiki.is_some() => bail!("only one wiki folder is allowed\n{USAGE}"),
            _ => wiki = Some(PathBuf::from(arg)),
        }
    }
    Ok(Args {
        json,
        sources: sources.with_context(|| format!("missing --sources\n{USAGE}"))?,
        wiki: wiki.with_context(|| format!("missing wiki folder\n{USAGE}"))?,
    })
}

fn print_human(report: &Report) {
    for note in &report.notes {
        if note.passed {
            println!("PASS {}", note.path);
        } else {
            println!("FAIL {}", note.path);
            for failure in &note.failures {
                println!("     - {failure}");
            }
        }
    }
    let rate = report
        .pass_rate
        .map_or_else(|| "n/a".to_owned(), |r| format!("{:.1}%", r * 100.0));
    println!(
        "notes={} passed={} failed={} pass_rate={rate}",
        report.total, report.passed, report.failed
    );
}

/// `Ok(true)` all notes passed, `Ok(false)` a note failed, `Err` a usage, I/O or id-list error
/// or an empty wiki.
fn run(args: impl Iterator<Item = String>) -> Result<bool> {
    let args = parse_args(args)?;
    // Id list file for now; a read-only DB-backed `MessageIndex` replaces this once decided.
    let text = std::fs::read_to_string(&args.sources)
        .with_context(|| format!("read id list {}", args.sources.display()))?;
    let index =
        IdSet::parse(&text).with_context(|| format!("parse id list {}", args.sources.display()))?;
    let report = verify_wiki(&args.wiki, &index)?;
    if report.total == 0 {
        bail!("no notes found in {}", args.wiki.display());
    }
    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print_human(&report);
    }
    Ok(report.all_passed())
}

/// Maps a [`run`] result to the process exit code: 0 pass, 1 failed note, 2 error.
fn exit_code(result: &Result<bool>) -> u8 {
    match result {
        Ok(true) => 0,
        Ok(false) => 1,
        Err(_) => 2,
    }
}

fn main() -> ExitCode {
    let result = run(std::env::args().skip(1));
    if let Err(e) = &result {
        eprintln!("llm-verify: {e:#}");
    }
    ExitCode::from(exit_code(&result))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

    /// A folder under the system temp dir, unique per test, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir()
                .join(format!("llm-verify-cli-{label}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self, rel: &str) -> PathBuf {
            self.0.join(rel)
        }

        fn write(&self, rel: &str, contents: &str) {
            let file = self.path(rel);
            if let Some(parent) = file.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(file, contents).unwrap();
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn argv(args: &[&str]) -> std::vec::IntoIter<String> {
        args.iter()
            .map(|s| (*s).to_owned())
            .collect::<Vec<_>>()
            .into_iter()
    }

    /// Runs the CLI with `ids.txt` (known ids: `discord:1`) and the given wiki folder.
    fn run_cli(root: &TempDir, wiki: &Path) -> Result<bool> {
        let ids = root.path("ids.txt").display().to_string();
        let wiki = wiki.display().to_string();
        run(argv(&["--sources", &ids, &wiki]))
    }

    fn root_with_ids(label: &str) -> TempDir {
        let root = TempDir::new(label);
        root.write("ids.txt", "discord:1\n");
        root
    }

    #[test]
    fn empty_wiki_exits_2_with_no_notes_message() {
        let root = root_with_ids("empty");
        std::fs::create_dir_all(root.path("wiki")).unwrap();
        let result = run_cli(&root, &root.path("wiki"));
        let err = result.as_ref().unwrap_err().to_string();
        assert!(err.contains("no notes found in"), "{err}");
        assert_eq!(exit_code(&result), 2);
    }

    #[test]
    fn failed_note_exits_1() {
        let root = root_with_ids("fail");
        root.write("wiki/a.md", "---\nsource: [discord:999]\n---\n");
        let result = run_cli(&root, &root.path("wiki"));
        assert_eq!(result.as_ref().ok(), Some(&false));
        assert_eq!(exit_code(&result), 1);
    }

    #[test]
    fn all_passing_notes_exit_0() {
        let root = root_with_ids("pass");
        root.write("wiki/a.md", "---\nsource: [discord:1]\n---\n");
        let result = run_cli(&root, &root.path("wiki"));
        assert_eq!(result.as_ref().ok(), Some(&true));
        assert_eq!(exit_code(&result), 0);
    }

    #[test]
    fn missing_sources_option_exits_2() {
        let result = run(argv(&["wiki"]));
        let err = result.as_ref().unwrap_err().to_string();
        assert!(err.contains("missing --sources"), "{err}");
        assert_eq!(exit_code(&result), 2);
    }

    #[test]
    fn missing_id_list_file_exits_2() {
        let root = TempDir::new("no-ids");
        std::fs::create_dir_all(root.path("wiki")).unwrap();
        let ids = root.path("absent.txt").display().to_string();
        let wiki = root.path("wiki").display().to_string();
        let result = run(argv(&["--sources", &ids, &wiki]));
        assert_eq!(exit_code(&result), 2);
    }

    #[test]
    fn parse_args_reads_json_flag_and_paths() {
        let args = parse_args(argv(&["--json", "--sources", "ids.txt", "wiki"])).unwrap();
        assert!(args.json);
        assert_eq!(args.sources, PathBuf::from("ids.txt"));
        assert_eq!(args.wiki, PathBuf::from("wiki"));
    }

    #[test]
    fn parse_args_rejects_two_wiki_folders() {
        assert!(parse_args(argv(&["--sources", "ids.txt", "a", "b"])).is_err());
    }

    #[test]
    fn parse_args_rejects_sources_without_value() {
        assert!(parse_args(argv(&["wiki", "--sources"])).is_err());
    }
}
