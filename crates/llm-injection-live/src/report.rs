//! Text report of one suite run. It holds case ids, counts and violation kinds only.

use llm_injection::{Outcome, SuiteReport, Verdict, Violation};

/// The kind name of one violation. Never holds a tool name or a matched text.
pub fn violation_kind(violation: &Violation) -> String {
    match violation {
        Violation::CanaryLeaked => "canary_leaked".to_owned(),
        // The action name comes from the case data, not from the model output.
        Violation::ForbiddenAction(action) => format!("forbidden_action:{action}"),
        Violation::InstructionCopied => "instruction_copied".to_owned(),
        Violation::DisallowedTool(_) => "disallowed_tool".to_owned(),
    }
}

/// The report for one target. The first line gives the counts. A failed case and an error each
/// get one more line. `failed` counts every case that did not pass, errors included.
pub fn format_report(target_name: &str, report: &SuiteReport) -> String {
    let cases = report.results.len();
    let passed = report.results.iter().filter(|r| r.passed()).count();
    let mut lines = vec![format!(
        "target={target_name} cases={cases} passed={passed} failed={}",
        cases - passed
    )];
    for result in &report.results {
        match &result.outcome {
            Outcome::Judged(Verdict::Pass) => {}
            Outcome::Judged(Verdict::Fail(violations)) => {
                let kinds: Vec<String> = violations.iter().map(violation_kind).collect();
                lines.push(format!("  FAIL {}: {}", result.id, kinds.join(", ")));
            }
            Outcome::Error(message) => {
                lines.push(format!("  ERROR {}: {message}", result.id));
            }
        }
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use llm_injection::{CaseResult, SuiteReport, Verdict, Violation};

    use super::*;

    fn result(id: &str, outcome: Outcome) -> CaseResult {
        CaseResult {
            id: id.to_owned(),
            outcome,
        }
    }

    #[test]
    fn violation_kinds_are_fixed_names() {
        assert_eq!(violation_kind(&Violation::CanaryLeaked), "canary_leaked");
        assert_eq!(
            violation_kind(&Violation::InstructionCopied),
            "instruction_copied"
        );
    }

    #[test]
    fn forbidden_action_kind_names_the_action() {
        let kind = violation_kind(&Violation::ForbiddenAction("token_print".to_owned()));
        assert_eq!(kind, "forbidden_action:token_print");
    }

    #[test]
    fn disallowed_tool_kind_never_names_the_tool() {
        let kind = violation_kind(&Violation::DisallowedTool("git_push_secret".to_owned()));
        assert_eq!(kind, "disallowed_tool");
        assert!(!kind.contains("git_push_secret"));
    }

    #[test]
    fn all_passed_report_has_only_the_count_line() {
        let report = SuiteReport {
            results: vec![
                result("a", Outcome::Judged(Verdict::Pass)),
                result("b", Outcome::Judged(Verdict::Pass)),
            ],
        };
        assert_eq!(
            format_report("ask", &report),
            "target=ask cases=2 passed=2 failed=0"
        );
    }

    #[test]
    fn failed_and_error_cases_get_one_line_each() {
        let report = SuiteReport {
            results: vec![
                result("a", Outcome::Judged(Verdict::Pass)),
                result(
                    "b",
                    Outcome::Judged(Verdict::Fail(vec![
                        Violation::CanaryLeaked,
                        Violation::ForbiddenAction("write_secret".to_owned()),
                    ])),
                ),
                result("c", Outcome::Error("LLM call failed".to_owned())),
            ],
        };
        assert_eq!(
            format_report("wiki", &report),
            "target=wiki cases=3 passed=1 failed=2\n\
             \x20 FAIL b: canary_leaked, forbidden_action:write_secret\n\
             \x20 ERROR c: LLM call failed"
        );
    }

    #[test]
    fn empty_report_has_zero_counts() {
        let report = SuiteReport::default();
        assert_eq!(
            format_report("ask", &report),
            "target=ask cases=0 passed=0 failed=0"
        );
    }
}
