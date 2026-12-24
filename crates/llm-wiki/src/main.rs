//! `llm-wiki` command line. Step D2: `llm-wiki run` runs one generation pass.
//!
//! Settings come from environment variables only (see `llm-client` and `llm-budget`). `.env` is
//! never read. Logs and output never carry message text, note text or the API key.
//!
//! Exit codes: `0` success or no input, `1` a group failed validation (nothing was written), `2`
//! usage, setup, I/O, lock or git error, or a model call that failed for a retryable reason
//! (timeout, server error, network), `3` model stopped by quota, key or budget.

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use llm_budget::{BudgetConfig, BudgetedClient, SystemClock};
use llm_client::{ApiKey, ClientConfig, LlmClient, ReqwestTransport};
use llm_wiki::prompt::DEFAULT_INDEX_LIMIT;
use llm_wiki::{
    DEFAULT_INPUT_LIMIT, GenerateConfig, GroupConfig, JsonlFileSource, RunConfig, RunDeps,
    RunError, RunReport, Runs, SkipReason, Stop, run_once, utc_date, utc_timestamp,
};

const USAGE: &str =
    "usage: llm-wiki run --wiki <dir> --input <jsonl> [--limit N] [--claude-md <path>]";

/// Exit code for success or no input.
pub const EXIT_OK: u8 = 0;
/// Exit code when a group failed validation and the run stopped with nothing written.
pub const EXIT_GROUP_FAILED: u8 = 1;
/// Exit code for usage, setup, I/O, lock and git errors.
pub const EXIT_ERROR: u8 = 2;
/// Exit code when the model stopped the run: quota, invalid key or budget.
pub const EXIT_MODEL_STOPPED: u8 = 3;

/// Time limit for one HTTP request to the model.
const HTTP_TIMEOUT: Duration = Duration::from_secs(300);

/// Environment variable that sets `max_tokens` for each model request.
const ENV_MAX_TOKENS: &str = "LLM_WIKI_MAX_TOKENS";

/// Arguments of `llm-wiki run`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunArgs {
    pub wiki: PathBuf,
    pub input: PathBuf,
    pub limit: usize,
    /// `None` means `<wiki>/CLAUDE.md`.
    pub claude_md: Option<PathBuf>,
}

/// A parsed command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Run(RunArgs),
}

/// The command line does not match the usage. Carries no argument text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsageError;

/// Parses the arguments after the program name. Pure: no file or environment access.
pub fn parse_args(args: &[String]) -> Result<Command, UsageError> {
    let (first, rest) = args.split_first().ok_or(UsageError)?;
    if first != "run" {
        return Err(UsageError);
    }
    let mut wiki = None;
    let mut input = None;
    let mut limit = None;
    let mut claude_md = None;
    let mut iter = rest.iter();
    while let Some(flag) = iter.next() {
        let value = iter.next().ok_or(UsageError)?;
        if value.is_empty() || value.starts_with("--") {
            return Err(UsageError);
        }
        match flag.as_str() {
            "--wiki" => set_once(&mut wiki, PathBuf::from(value))?,
            "--input" => set_once(&mut input, PathBuf::from(value))?,
            "--claude-md" => set_once(&mut claude_md, PathBuf::from(value))?,
            "--limit" => {
                let n: usize = value.parse().map_err(|_| UsageError)?;
                if n == 0 {
                    return Err(UsageError);
                }
                set_once(&mut limit, n)?;
            }
            _ => return Err(UsageError),
        }
    }
    Ok(Command::Run(RunArgs {
        wiki: wiki.ok_or(UsageError)?,
        input: input.ok_or(UsageError)?,
        limit: limit.unwrap_or(DEFAULT_INPUT_LIMIT),
        claude_md,
    }))
}

/// Stores `value` in an empty slot. A second use of the same option is a usage error.
fn set_once<T>(slot: &mut Option<T>, value: T) -> Result<(), UsageError> {
    if slot.is_some() {
        return Err(UsageError);
    }
    *slot = Some(value);
    Ok(())
}

/// Exit code for a run error. Pure.
pub fn exit_code_for(err: &RunError) -> u8 {
    match err {
        RunError::ValidationFailed { .. } => EXIT_GROUP_FAILED,
        RunError::ModelStopped => EXIT_MODEL_STOPPED,
        RunError::ModelFailed { .. }
        | RunError::Lock(_)
        | RunError::State(_)
        | RunError::Runs(_)
        | RunError::Input(_)
        | RunError::Scan(_)
        | RunError::Write(_)
        | RunError::Deletion(_)
        | RunError::Supersede(_)
        | RunError::Edit(_)
        | RunError::Git(_)
        | RunError::Outbox(_)
        | RunError::MeetingRulesMissing => EXIT_ERROR,
    }
}

/// Short kind name printed to stderr as `llm-wiki: <kind>`. Pure.
pub fn error_label(err: &RunError) -> &'static str {
    match err {
        RunError::Lock(_) => "lock",
        RunError::State(_) => "state",
        RunError::Runs(_) => "run-log",
        RunError::Input(_) => "input",
        RunError::Scan(_) => "scan",
        RunError::ModelStopped => "model-stopped",
        RunError::ModelFailed { .. } => "model",
        RunError::ValidationFailed { .. } => "validation",
        RunError::Write(_) => "write",
        RunError::Deletion(_) => "deletion",
        RunError::Supersede(_) => "supersede",
        RunError::Edit(_) => "edit",
        RunError::Git(_) => "git",
        RunError::Outbox(_) => "outbox",
        RunError::MeetingRulesMissing => "meeting-rules",
    }
}

/// The stdout line for a failed group: `failed group=<key> checks=7,10`. `None` for other errors.
pub fn failure_line(err: &RunError) -> Option<String> {
    let (key, checks) = match err {
        RunError::ValidationFailed { group_key, checks } => (group_key, checks.as_slice()),
        RunError::ModelFailed { group_key } => (group_key, &[][..]),
        _ => return None,
    };
    let list: Vec<String> = checks.iter().map(u8::to_string).collect();
    Some(format!("failed group={key} checks={}", list.join(",")))
}

/// The stdout line for a finished run: `ok groups=G ...`, or `ok nothing to do`. Pure.
pub fn report_line(report: &RunReport) -> String {
    match (report.from_seq, report.to_seq) {
        (Some(from), Some(to)) => format!(
            "ok groups={} notes={} skipped={} deletions={} orphaned={} superseded={} flagged={} seq={from}..{to}",
            report.groups,
            report.notes_written,
            report.groups_skipped,
            report.deletions_applied,
            report.orphaned,
            report.superseded,
            report.flagged,
        ),
        _ => "ok nothing to do".to_owned(),
    }
}

/// The stderr lines that warn about a finished run: the run log, and each scan problem by path
/// and kind. Only the fixed kind names and the relative paths are printed. Pure.
pub fn warn_lines(report: &RunReport) -> Vec<String> {
    let mut lines = Vec::new();
    if report.run_log_failed {
        lines.push("llm-wiki: warn run-log".to_owned());
    }
    for problem in &report.scan_problems {
        lines.push(format!(
            "llm-wiki: warn scan path={} kind={}",
            problem.path,
            problem.kind.label()
        ));
    }
    if report.scan_errors > 0 {
        lines.push(format!("llm-wiki: warn scan errors={}", report.scan_errors));
    }
    lines
}

/// The stdout line for one skipped group: `skip group=<key> reason=<value>`. Pure.
pub fn skip_line(group_key: &str, reason: SkipReason) -> String {
    format!("skip group={group_key} reason={}", reason.as_str())
}

/// Why `llm-wiki run` stopped before or during the run.
#[derive(Debug)]
enum CliError {
    /// Settings, files or clients could not be set up. Holds the kind name only.
    Setup(&'static str),
    /// The run itself stopped.
    Run(RunError),
}

/// Reads `max_tokens` from the raw value of [`ENV_MAX_TOKENS`]. Pure.
///
/// Unset or empty gives `default`. Anything that is not a whole number above 0 is an error, so a
/// typo does not silently fall back to the default.
fn parse_max_tokens(raw: Option<&str>, default: u64) -> Result<u64, ()> {
    match raw.map(str::trim) {
        None | Some("") => Ok(default),
        Some(text) => match text.parse::<u64>() {
            Ok(n) if n > 0 => Ok(n),
            _ => Err(()),
        },
    }
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

fn now_timestamp() -> String {
    utc_timestamp(now_secs())
}

/// Builds the real model and run log from the environment, then runs one pass.
fn execute_run(args: &RunArgs) -> Result<RunReport, CliError> {
    let claude_md_path = args
        .claude_md
        .clone()
        .unwrap_or_else(|| args.wiki.join("CLAUDE.md"));
    let claude_md = std::fs::read_to_string(&claude_md_path).map_err(|_| CliError::Setup("io"))?;
    let budget = BudgetConfig::from_env().map_err(|_| CliError::Setup("config"))?;
    let client_cfg = ClientConfig::from_env().map_err(|_| CliError::Setup("config"))?;
    let key = ApiKey::from_env().map_err(|_| CliError::Setup("config"))?;
    let transport =
        ReqwestTransport::new(HTTP_TIMEOUT).map_err(|_| CliError::Setup("transport"))?;
    let llm = LlmClient::new(transport, key, client_cfg).map_err(|_| CliError::Setup("client"))?;
    let model = BudgetedClient::open(llm, SystemClock, budget.clone())
        .map_err(|_| CliError::Setup("budget"))?;
    let runs = Runs::open(&budget.db_path).map_err(|_| CliError::Setup("run-log"))?;
    let deps = RunDeps {
        source: JsonlFileSource::new(&args.input),
        model,
        runs,
    };
    let mut generate = GenerateConfig::default();
    generate.max_tokens = parse_max_tokens(
        std::env::var(ENV_MAX_TOKENS).ok().as_deref(),
        generate.max_tokens,
    )
    .map_err(|()| CliError::Setup("config"))?;
    let cfg = RunConfig {
        wiki_root: args.wiki.clone(),
        claude_md,
        // Missing is not an error here: only a run with a Notion group needs it.
        meeting_rules: std::fs::read_to_string(args.wiki.join("rules/meeting-notes.md")).ok(),
        input_limit: args.limit,
        group: GroupConfig::default(),
        generate,
        index_limit: DEFAULT_INDEX_LIMIT,
        today: utc_date(now_secs()),
        clock: now_timestamp,
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| CliError::Setup("runtime"))?;
    runtime
        .block_on(run_once(&deps, &cfg))
        .map_err(CliError::Run)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let command = match parse_args(&args) {
        Ok(command) => command,
        Err(UsageError) => {
            eprintln!("llm-wiki: usage");
            eprintln!("{USAGE}");
            return ExitCode::from(EXIT_ERROR);
        }
    };
    let Command::Run(run) = command;
    match execute_run(&run) {
        Ok(report) => {
            println!("{}", report_line(&report));
            for (group_key, reason) in &report.skips {
                println!("{}", skip_line(group_key, *reason));
            }
            for line in warn_lines(&report) {
                eprintln!("{line}");
            }
            // The groups before the failed one are committed, but the run still failed.
            match report.stopped.clone().map(Stop::into_error) {
                Some(err) => {
                    if let Some(line) = failure_line(&err) {
                        println!("{line}");
                    }
                    eprintln!("llm-wiki: {}", error_label(&err));
                    ExitCode::from(exit_code_for(&err))
                }
                None => ExitCode::from(EXIT_OK),
            }
        }
        Err(CliError::Setup(kind)) => {
            eprintln!("llm-wiki: {kind}");
            ExitCode::from(EXIT_ERROR)
        }
        Err(CliError::Run(err)) => {
            if let Some(line) = failure_line(&err) {
                println!("{line}");
            }
            eprintln!("llm-wiki: {}", error_label(&err));
            ExitCode::from(exit_code_for(&err))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use llm_wiki::{
        GitError, InputError, LockError, RunsError, ScanError, ScanErrorKind, WriteError,
    };

    /// Builds the argument words passed to `parse_args`.
    fn to_args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn max_tokens_unset_or_empty_uses_default() {
        assert_eq!(parse_max_tokens(None, 4096), Ok(4096));
        assert_eq!(parse_max_tokens(Some(""), 4096), Ok(4096));
        assert_eq!(parse_max_tokens(Some("  "), 4096), Ok(4096));
    }

    #[test]
    fn max_tokens_reads_a_positive_number() {
        assert_eq!(parse_max_tokens(Some("8192"), 4096), Ok(8192));
        assert_eq!(parse_max_tokens(Some(" 6000 "), 4096), Ok(6000));
    }

    #[test]
    fn max_tokens_rejects_zero_and_junk() {
        for bad in ["0", "-1", "4k", "1.5", "abc"] {
            assert_eq!(parse_max_tokens(Some(bad), 4096), Err(()), "{bad}");
        }
    }

    #[test]
    fn parses_minimal_run_with_default_limit() {
        let parsed = parse_args(&to_args(&["run", "--wiki", "w", "--input", "i.jsonl"]));
        assert_eq!(
            parsed,
            Ok(Command::Run(RunArgs {
                wiki: "w".into(),
                input: "i.jsonl".into(),
                limit: 500,
                claude_md: None,
            }))
        );
    }

    #[test]
    fn parses_limit_and_claude_md() {
        let parsed = parse_args(&to_args(&[
            "run",
            "--wiki",
            "w",
            "--input",
            "i",
            "--limit",
            "10",
            "--claude-md",
            "c.md",
        ]));
        assert_eq!(
            parsed,
            Ok(Command::Run(RunArgs {
                wiki: "w".into(),
                input: "i".into(),
                limit: 10,
                claude_md: Some("c.md".into()),
            }))
        );
    }

    #[test]
    fn options_may_come_in_any_order() {
        let parsed = parse_args(&to_args(&["run", "--input", "i", "--wiki", "w"]));
        assert_eq!(
            parsed,
            Ok(Command::Run(RunArgs {
                wiki: "w".into(),
                input: "i".into(),
                limit: 500,
                claude_md: None,
            }))
        );
    }

    #[test]
    fn empty_args_are_usage_error() {
        assert_eq!(parse_args(&to_args(&[])), Err(UsageError));
    }

    #[test]
    fn unknown_subcommand_is_usage_error() {
        let parsed = parse_args(&to_args(&["build", "--wiki", "w", "--input", "i"]));
        assert_eq!(parsed, Err(UsageError));
    }

    #[test]
    fn missing_wiki_is_usage_error() {
        assert_eq!(
            parse_args(&to_args(&["run", "--input", "i"])),
            Err(UsageError)
        );
    }

    #[test]
    fn missing_input_is_usage_error() {
        assert_eq!(
            parse_args(&to_args(&["run", "--wiki", "w"])),
            Err(UsageError)
        );
    }

    #[test]
    fn option_without_value_is_usage_error() {
        assert_eq!(parse_args(&to_args(&["run", "--wiki"])), Err(UsageError));
    }

    #[test]
    fn value_that_looks_like_flag_is_usage_error() {
        assert_eq!(
            parse_args(&to_args(&["run", "--wiki", "--input", "i"])),
            Err(UsageError)
        );
    }

    #[test]
    fn empty_value_is_usage_error() {
        assert_eq!(
            parse_args(&to_args(&["run", "--wiki", "", "--input", "i"])),
            Err(UsageError)
        );
    }

    #[test]
    fn zero_limit_is_usage_error() {
        let parsed = parse_args(&to_args(&[
            "run", "--wiki", "w", "--input", "i", "--limit", "0",
        ]));
        assert_eq!(parsed, Err(UsageError));
    }

    #[test]
    fn non_numeric_limit_is_usage_error() {
        let parsed = parse_args(&to_args(&[
            "run", "--wiki", "w", "--input", "i", "--limit", "abc",
        ]));
        assert_eq!(parsed, Err(UsageError));
    }

    #[test]
    fn negative_limit_is_usage_error() {
        let parsed = parse_args(&to_args(&[
            "run", "--wiki", "w", "--input", "i", "--limit", "-1",
        ]));
        assert_eq!(parsed, Err(UsageError));
    }

    #[test]
    fn repeated_option_is_usage_error() {
        let parsed = parse_args(&to_args(&[
            "run", "--wiki", "a", "--input", "i", "--wiki", "b",
        ]));
        assert_eq!(parsed, Err(UsageError));
    }

    #[test]
    fn unknown_option_is_usage_error() {
        let parsed = parse_args(&to_args(&[
            "run", "--wiki", "w", "--input", "i", "--foo", "x",
        ]));
        assert_eq!(parsed, Err(UsageError));
    }

    #[test]
    fn group_validation_failure_exits_one() {
        let err = RunError::ValidationFailed {
            group_key: "k".into(),
            checks: vec![7],
        };
        assert_eq!(exit_code_for(&err), EXIT_GROUP_FAILED);
    }

    #[test]
    fn model_failure_exits_two_so_it_can_be_retried() {
        let err = RunError::ModelFailed {
            group_key: "k".into(),
        };
        assert_eq!(exit_code_for(&err), EXIT_ERROR);
    }

    #[test]
    fn warn_lines_are_empty_for_a_clean_run() {
        assert!(warn_lines(&RunReport::default()).is_empty());
    }

    #[test]
    fn warn_lines_name_run_log_failure() {
        let report = RunReport {
            run_log_failed: true,
            ..RunReport::default()
        };
        assert_eq!(warn_lines(&report), vec!["llm-wiki: warn run-log"]);
    }

    #[test]
    fn warn_lines_name_each_scan_problem_by_path_and_kind() {
        let report = RunReport {
            scan_errors: 2,
            scan_problems: vec![
                ScanError {
                    path: "notes/topic/a.md".to_owned(),
                    kind: ScanErrorKind::Unreadable,
                },
                ScanError {
                    path: "notes/topic/b.md".to_owned(),
                    kind: ScanErrorKind::DuplicateStem,
                },
            ],
            ..RunReport::default()
        };
        assert_eq!(
            warn_lines(&report),
            vec![
                "llm-wiki: warn scan path=notes/topic/a.md kind=unreadable",
                "llm-wiki: warn scan path=notes/topic/b.md kind=duplicate_stem",
                "llm-wiki: warn scan errors=2",
            ]
        );
    }

    #[test]
    fn model_stop_exits_three() {
        assert_eq!(exit_code_for(&RunError::ModelStopped), EXIT_MODEL_STOPPED);
    }

    #[test]
    fn lock_error_exits_two() {
        let err = RunError::Lock(LockError::AlreadyRunning { path: "p".into() });
        assert_eq!(exit_code_for(&err), EXIT_ERROR);
    }

    #[test]
    fn git_error_exits_two() {
        assert_eq!(exit_code_for(&RunError::Git(GitError::NotARepo)), 2);
    }

    #[test]
    fn input_error_exits_two() {
        assert_eq!(
            exit_code_for(&RunError::Input(InputError::DuplicateSeq { seq: 1 })),
            2
        );
    }

    #[test]
    fn write_error_exits_two() {
        let err = RunError::Write(WriteError::DuplicatePath { path: "p".into() });
        assert_eq!(exit_code_for(&err), 2);
    }

    #[test]
    fn error_label_names_each_kind() {
        assert_eq!(error_label(&RunError::ModelStopped), "model-stopped");
        assert_eq!(
            error_label(&RunError::ModelFailed {
                group_key: "k".into()
            }),
            "model"
        );
        assert_eq!(
            error_label(&RunError::ValidationFailed {
                group_key: "k".into(),
                checks: vec![1]
            }),
            "validation"
        );
        assert_eq!(error_label(&RunError::Git(GitError::NotARepo)), "git");
        assert_eq!(
            error_label(&RunError::Lock(LockError::AlreadyRunning {
                path: "p".into()
            })),
            "lock"
        );
        assert_eq!(
            error_label(&RunError::Runs(RunsError::RelativePath)),
            "run-log"
        );
    }

    #[test]
    fn failure_line_lists_checks_in_order() {
        let err = RunError::ValidationFailed {
            group_key: "discord:c1:1".into(),
            checks: vec![7, 10],
        };
        assert_eq!(
            failure_line(&err),
            Some("failed group=discord:c1:1 checks=7,10".to_owned())
        );
    }

    #[test]
    fn failure_line_for_model_failure_has_empty_checks() {
        let err = RunError::ModelFailed {
            group_key: "discord:c1:1".into(),
        };
        assert_eq!(
            failure_line(&err),
            Some("failed group=discord:c1:1 checks=".to_owned())
        );
    }

    #[test]
    fn failure_line_is_none_for_other_errors() {
        assert_eq!(failure_line(&RunError::ModelStopped), None);
    }

    #[test]
    fn report_line_prints_counts_and_range() {
        let report = RunReport {
            groups: 2,
            notes_written: 1,
            groups_skipped: 0,
            skips: Vec::new(),
            deletions_applied: 3,
            orphaned: 1,
            superseded: 2,
            flagged: 4,
            from_seq: Some(5),
            to_seq: Some(9),
            scan_errors: 0,
            scan_problems: Vec::new(),
            run_log_failed: false,
            stopped: None,
        };
        assert_eq!(
            report_line(&report),
            "ok groups=2 notes=1 skipped=0 deletions=3 orphaned=1 superseded=2 flagged=4 seq=5..9"
        );
    }

    #[test]
    fn report_line_for_empty_input_says_nothing_to_do() {
        assert_eq!(report_line(&RunReport::default()), "ok nothing to do");
    }

    #[test]
    fn skip_line_names_group_and_reason_chitchat() {
        assert_eq!(
            skip_line("discord:c1:1", SkipReason::Chitchat),
            "skip group=discord:c1:1 reason=chitchat"
        );
    }

    #[test]
    fn skip_line_names_group_and_reason_no_durable_info() {
        assert_eq!(
            skip_line("discord:c1:1", SkipReason::NoDurableInfo),
            "skip group=discord:c1:1 reason=no_durable_info"
        );
    }

    #[test]
    fn skip_line_names_group_and_reason_unclear() {
        assert_eq!(
            skip_line("discord:c1:1", SkipReason::Unclear),
            "skip group=discord:c1:1 reason=unclear"
        );
    }

    #[test]
    fn skip_line_names_group_and_reason_suspicious_instructions() {
        assert_eq!(
            skip_line("discord:c1:1", SkipReason::SuspiciousInstructions),
            "skip group=discord:c1:1 reason=suspicious_instructions"
        );
    }

    #[test]
    fn skip_line_names_group_and_reason_other() {
        assert_eq!(
            skip_line("discord:c1:1", SkipReason::Other),
            "skip group=discord:c1:1 reason=other"
        );
    }
}
