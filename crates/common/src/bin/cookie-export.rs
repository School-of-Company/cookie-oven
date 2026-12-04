//! Prints collected messages as JSONL for the wiki generator. Reads the DB only; needs no token.
//!
//!   cookie-export --after <seq> [--limit 500] [--channel <id>] [--project <name>] [--since <date>] [--until <date>]
//!   cookie-export --ids <file>      # one `<source>:<external_id>` per line
//!
//! `--db <path>` or env `DATABASE_PATH` picks the database (default `data/cookie.db`).
//! Dates are `YYYY-MM-DD` (KST midnight) or unix seconds.
//! stdout is pure JSONL, one message per line. `--after` mode also prints
//! `{"next_after": <seq>, "more": <bool>}` to stderr, so a reader of stdout never sees it.

use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use common::{Db, FeedFilter};

const DEFAULT_LIMIT: usize = 500;
const MAX_LIMIT: usize = 5000;

#[derive(Debug, PartialEq)]
enum Mode {
    After {
        after: i64,
        limit: usize,
        filter: FeedFilterArgs,
    },
    Ids(PathBuf),
}

#[derive(Debug, Default, PartialEq)]
struct FeedFilterArgs {
    channel: Option<String>,
    project: Option<String>,
    since: Option<i64>,
    until: Option<i64>,
}

#[derive(Debug, PartialEq)]
struct Args {
    db: Option<PathBuf>,
    mode: Mode,
}

fn parse(args: &[String]) -> Result<Args> {
    let mut db = None;
    let (mut after, mut ids) = (None, None);
    let mut limit = DEFAULT_LIMIT;
    let mut filter = FeedFilterArgs::default();
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let mut value = || it.next().with_context(|| format!("{flag} needs a value"));
        match flag.as_str() {
            "--db" => db = Some(PathBuf::from(value()?)),
            "--after" => after = Some(value()?.parse().context("--after must be a number")?),
            "--limit" => limit = value()?.parse().context("--limit must be a number")?,
            "--channel" => filter.channel = Some(value()?.clone()),
            "--project" => filter.project = Some(value()?.clone()),
            "--since" => filter.since = Some(parse_time(value()?)?),
            "--until" => filter.until = Some(parse_time(value()?)?),
            "--ids" => ids = Some(PathBuf::from(value()?)),
            other => bail!("unknown argument {other}"),
        }
    }
    if !(1..=MAX_LIMIT).contains(&limit) {
        bail!("--limit must be 1..={MAX_LIMIT}");
    }
    let mode = match (after, ids) {
        (Some(after), None) => Mode::After {
            after,
            limit,
            filter,
        },
        (None, Some(path)) => Mode::Ids(path),
        _ => bail!("use exactly one of --after <seq> or --ids <file>"),
    };
    Ok(Args { db, mode })
}

/// `YYYY-MM-DD` as KST midnight, or unix seconds.
fn parse_time(s: &str) -> Result<i64> {
    if let Ok(secs) = s.parse() {
        return Ok(secs);
    }
    let mut p = s.split('-').map(str::parse::<u32>);
    match (p.next(), p.next(), p.next(), p.next()) {
        (Some(Ok(y)), Some(Ok(m)), Some(Ok(d)), None)
            if (1..=12).contains(&m) && (1..=31).contains(&d) =>
        {
            Ok(common::kakao::kst_midnight(i64::from(y), m, d))
        }
        _ => bail!("bad date {s}: use YYYY-MM-DD or unix seconds"),
    }
}

fn run(args: Args) -> Result<()> {
    let path = args
        .db
        .or_else(|| std::env::var_os("DATABASE_PATH").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("data/cookie.db"));
    let db = Db::open_read_only(&path)?;
    let mut out = BufWriter::new(std::io::stdout().lock());
    match args.mode {
        Mode::After {
            after,
            limit,
            filter,
        } => {
            let filter = FeedFilter {
                channel: filter.channel,
                project: filter.project,
                since: filter.since,
                until: filter.until,
            };
            let rows = db.export_after(after, limit, &filter)?;
            for r in &rows {
                serde_json::to_writer(&mut out, r)?;
                out.write_all(b"\n")?;
            }
            let next_after = rows.last().map_or(after, |r| r.seq);
            let trailer =
                serde_json::json!({ "next_after": next_after, "more": rows.len() == limit });
            eprintln!("{trailer}");
        }
        Mode::Ids(file) => {
            let list = std::fs::read_to_string(&file)
                .with_context(|| format!("read {}", file.display()))?;
            let ids: Vec<String> = list
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(str::to_owned)
                .collect();
            for r in db.export_ids(&ids)? {
                serde_json::to_writer(&mut out, &r)?;
                out.write_all(b"\n")?;
            }
        }
    }
    out.flush()?;
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match parse(&args).and_then(run) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("cookie-export: {e:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(s: &str) -> Vec<String> {
        s.split_whitespace().map(str::to_owned).collect()
    }

    #[test]
    fn parses_after_mode_with_filters() {
        let got = parse(&a(
            "--after 10 --limit 50 --channel 100 --project gwangsan --since 2026-12-01 --until 1797000000",
        ))
        .unwrap();
        assert_eq!(
            got.mode,
            Mode::After {
                after: 10,
                limit: 50,
                filter: FeedFilterArgs {
                    channel: Some("100".into()),
                    project: Some("gwangsan".into()),
                    // 2026-12-01 00:00 KST = 2026-11-30 15:00 UTC
                    since: Some(1_796_050_800),
                    until: Some(1_797_000_000),
                },
            }
        );
    }

    #[test]
    fn rejects_bad_combinations() {
        assert!(parse(&a("")).is_err());
        assert!(parse(&a("--after 0 --ids x")).is_err());
        assert!(parse(&a("--after 0 --limit 0")).is_err());
        assert!(parse(&a("--after 0 --limit 999999")).is_err());
        assert!(parse(&a("--after")).is_err());
        assert!(parse(&a("--after 0 --since 2026-13-01")).is_err());
        assert!(parse(&a("--after 0 --bogus 1")).is_err());
        assert_eq!(
            parse(&a("--ids list.txt")).unwrap().mode,
            Mode::Ids("list.txt".into())
        );
    }
}
