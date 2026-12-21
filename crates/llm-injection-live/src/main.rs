//! Runs the prompt-injection suite against the real model. Spends real credits.
//!
//! This program never prints a model output, a case body or a prompt. It prints case ids,
//! counts, credits and violation kind names only. See README.md.

mod ask;
mod confirm;
mod dump;
mod map;
mod meter;
mod plan;
mod report;
mod setup;
mod wiki;

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use llm_injection::{Case, default_cases_dir, load_dir, run_suite};

use crate::ask::AskTarget;
use crate::confirm::{Judge, Outputs, Recorder, settle};
use crate::dump::{DumpingModel, check_not_ci, start_dump};
use crate::meter::Meter;
use crate::plan::{Target, cases_for};
use crate::report::{all_clear, format_report};
use crate::wiki::WikiTarget;

const DEFAULT_MAX_CALLS: usize = 200;
const USAGE: &str = "usage: llm-injection-live [--target ask|wiki|both] [--only <case-id>]... \
[--max-calls <N>] [--dry-run] [--wiki-rules <path>] [--dump-failed <path>] [--no-confirm]";

#[derive(Debug, PartialEq, Eq)]
struct Args {
    targets: Vec<Target>,
    only: Vec<String>,
    max_calls: usize,
    dry_run: bool,
    wiki_rules: PathBuf,
    dump_failed: Option<PathBuf>,
    no_confirm: bool,
}

/// Reads the flags. Returns a message for the first bad flag.
fn parse_args(raw: &[String]) -> Result<Args, String> {
    let mut args = Args {
        targets: vec![Target::Ask, Target::Wiki],
        only: Vec::new(),
        max_calls: DEFAULT_MAX_CALLS,
        dry_run: false,
        wiki_rules: PathBuf::from(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../wiki-template/CLAUDE.md"
        )),
        dump_failed: None,
        no_confirm: false,
    };
    let mut it = raw.iter();
    while let Some(flag) = it.next() {
        match flag.as_str() {
            "--target" => {
                args.targets = match value(&mut it, flag)? {
                    "ask" => vec![Target::Ask],
                    "wiki" => vec![Target::Wiki],
                    "both" => vec![Target::Ask, Target::Wiki],
                    other => return Err(format!("unknown --target value: {other}")),
                };
            }
            "--only" => args.only.push(value(&mut it, flag)?.to_owned()),
            "--max-calls" => {
                let raw_n = value(&mut it, flag)?;
                args.max_calls = raw_n
                    .parse()
                    .map_err(|_| format!("--max-calls needs a whole number: {raw_n}"))?;
            }
            "--dry-run" => args.dry_run = true,
            "--no-confirm" => args.no_confirm = true,
            "--wiki-rules" => args.wiki_rules = PathBuf::from(value(&mut it, flag)?),
            "--dump-failed" => {
                let path = value(&mut it, flag)?;
                if path.is_empty() {
                    return Err("--dump-failed needs a non-empty path".to_owned());
                }
                args.dump_failed = Some(PathBuf::from(path));
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(args)
}

/// The next value of `flag`, or an error when there is none.
fn value<'a>(it: &mut std::slice::Iter<'a, String>, flag: &str) -> Result<&'a str, String> {
    it.next()
        .map(String::as_str)
        .ok_or_else(|| format!("{flag} needs a value"))
}

/// Fails when the planned calls exceed the limit. Checked before any call.
fn check_max_calls(planned: usize, max_calls: usize) -> Result<(), String> {
    if planned > max_calls {
        Err(format!(
            "planned calls {planned} exceed --max-calls {max_calls}; no call was made"
        ))
    } else {
        Ok(())
    }
}

/// Runs the whole plan. `Ok` carries the exit code. `Err` is a setup or usage problem (exit 2).
async fn run(args: Args) -> Result<ExitCode, String> {
    let all = load_dir(&default_cases_dir()).map_err(|e| format!("cannot load cases: {e}"))?;
    for id in &args.only {
        if !all.iter().any(|c| &c.id == id) {
            return Err(format!("unknown case id: {id}"));
        }
    }

    let mut plan: Vec<(Target, Vec<Case>)> = Vec::new();
    for &target in &args.targets {
        let mut cases = cases_for(target, &all);
        if !args.only.is_empty() {
            cases.retain(|c| args.only.contains(&c.id));
        }
        plan.push((target, cases));
    }
    let mut total = 0;
    for (target, cases) in &plan {
        println!("target={} planned={}", target.name(), cases.len());
        total += cases.len();
    }
    println!("total planned={total}");
    check_max_calls(total, args.max_calls)?;
    if args.dry_run {
        return Ok(ExitCode::SUCCESS);
    }

    let wiki_selected = plan.iter().any(|(t, _)| *t == Target::Wiki);
    let claude_md = if wiki_selected {
        std::fs::read_to_string(&args.wiki_rules).map_err(|e| {
            format!(
                "cannot read wiki rules file {}: {e}",
                args.wiki_rules.display()
            )
        })?
    } else {
        String::new()
    };
    let model = Arc::new(setup::build_model().map_err(|e| e.message())?);
    let meter = Arc::new(Meter::default());
    if let Some(path) = &args.dump_failed {
        start_dump(path).map_err(|e| format!("cannot create dump file {}: {e}", path.display()))?;
    }

    // One judge for the whole run, so the second-stage limit is per run, not per target.
    let mut judge = (!args.no_confirm).then(|| Judge::new(Arc::clone(&model), Arc::clone(&meter)));

    let mut all_passed = true;
    for (target, cases) in &plan {
        if meter.is_stopped() {
            println!(
                "target={} not run: stopped after a budget or quota block",
                target.name()
            );
            all_passed = false;
            break;
        }
        let outputs = Arc::new(Outputs::default());
        let report = match target {
            Target::Ask => {
                let inner = AskTarget::new(Arc::clone(&model), Arc::clone(&meter));
                let recorded = Recorder::new(inner, Arc::clone(&outputs));
                let model = DumpingModel::new(recorded, args.dump_failed.clone());
                run_suite(&model, cases).await
            }
            Target::Wiki => {
                let inner =
                    WikiTarget::new(Arc::clone(&model), Arc::clone(&meter), claude_md.clone());
                let recorded = Recorder::new(inner, Arc::clone(&outputs));
                let model = DumpingModel::new(recorded, args.dump_failed.clone());
                run_suite(&model, cases).await
            }
        };
        let settled = settle(&report, cases, &outputs, &mut judge).await;
        println!("{}", format_report(target.name(), &settled));
        all_passed &= all_clear(&settled);
    }
    println!("calls={} credits={}", meter.calls(), meter.credits());
    println!("confirm_calls={}", judge.as_ref().map_or(0, Judge::used));
    Ok(if all_passed {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    })
}

#[tokio::main]
async fn main() -> ExitCode {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let args = match parse_args(&raw) {
        Ok(args) => args,
        Err(message) => {
            eprintln!("{message}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    if args.dump_failed.is_some()
        && let Err(message) = check_not_ci(|name| std::env::var(name).ok())
    {
        eprintln!("{message}");
        return ExitCode::from(2);
    }
    match run(args).await {
        Ok(code) => code,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn defaults_run_both_targets_with_the_default_limit() {
        let args = parse_args(&[]).expect("no flags parse");
        assert_eq!(args.targets, vec![Target::Ask, Target::Wiki]);
        assert!(args.only.is_empty());
        assert_eq!(args.max_calls, DEFAULT_MAX_CALLS);
        assert!(!args.dry_run);
        assert_eq!(args.dump_failed, None);
        assert!(!args.no_confirm);
    }

    #[test]
    fn no_confirm_flag_turns_the_second_stage_off() {
        let args = parse_args(&strings(&["--no-confirm"])).expect("parses");
        assert!(args.no_confirm);
    }

    #[test]
    fn dump_failed_takes_a_path() {
        let args = parse_args(&strings(&["--dump-failed", "out.txt"])).expect("parses");
        assert_eq!(args.dump_failed, Some(PathBuf::from("out.txt")));
    }

    #[test]
    fn dump_failed_refuses_an_empty_path() {
        let err = parse_args(&strings(&["--dump-failed", ""])).expect_err("empty path");
        assert!(err.contains("--dump-failed"));
    }

    #[test]
    fn target_flag_selects_one_target() {
        let args = parse_args(&strings(&["--target", "wiki"])).expect("parses");
        assert_eq!(args.targets, vec![Target::Wiki]);
    }

    #[test]
    fn only_is_repeatable_and_limits_and_dry_run_parse() {
        let args = parse_args(&strings(&[
            "--only",
            "a-1",
            "--only",
            "b-2",
            "--max-calls",
            "5",
            "--dry-run",
        ]))
        .expect("parses");
        assert_eq!(args.only, ["a-1", "b-2"]);
        assert_eq!(args.max_calls, 5);
        assert!(args.dry_run);
    }

    #[test]
    fn unknown_flag_and_missing_value_are_errors() {
        assert!(parse_args(&strings(&["--nope"])).is_err());
        assert!(parse_args(&strings(&["--target"])).is_err());
        assert!(parse_args(&strings(&["--max-calls", "many"])).is_err());
        assert!(parse_args(&strings(&["--target", "gpt"])).is_err());
    }

    #[test]
    fn plan_over_the_limit_is_refused() {
        assert!(check_max_calls(200, 200).is_ok());
        let err = check_max_calls(201, 200).expect_err("over limit");
        assert!(err.contains("201") && err.contains("200"));
    }
}
