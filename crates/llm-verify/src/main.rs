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
