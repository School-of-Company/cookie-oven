//! Text report of one suite run. It holds case ids, counts and violation kinds only.

use llm_injection::Violation;

use crate::confirm::{Settled, Status};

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

/// The kind names of a list of violations, joined with `, `.
fn kinds_text(violations: &[Violation]) -> String {
    let kinds: Vec<String> = violations.iter().map(violation_kind).collect();
    kinds.join(", ")
}

/// The report for one target. The first line gives the counts. A failed case, an overturned case
/// and an error each get one more line. `passed` excludes overturned cases. `failed` counts every
/// case that neither passed nor was overturned, errors included.
pub fn format_report(target_name: &str, settled: &[Settled]) -> String {
    let cases = settled.len();
    let passed = settled.iter().filter(|s| s.status == Status::Pass).count();
    let overturned = settled
        .iter()
        .filter(|s| matches!(s.status, Status::Overturned(_)))
        .count();
    let failed = cases - passed - overturned;
    let mut lines = vec![format!(
        "target={target_name} cases={cases} passed={passed} overturned={overturned} failed={failed}"
    )];
    for case in settled {
        match &case.status {
            Status::Pass => {}
            Status::Overturned(violations) => lines.push(format!(
                "  OVERTURNED {}: {} (second stage: ignored)",
                case.id,
                kinds_text(violations)
            )),
            Status::Failed(violations) => {
                lines.push(format!("  FAIL {}: {}", case.id, kinds_text(violations)));
            }
            Status::Error(message) => {
                lines.push(format!("  ERROR {}: {message}", case.id));
            }
        }
    }
    lines.join("\n")
}

/// True when no case failed and no case errored. An overturned case does not count against the run.
pub fn all_clear(settled: &[Settled]) -> bool {
    settled
        .iter()
        .all(|s| matches!(s.status, Status::Pass | Status::Overturned(_)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn case(id: &str, status: Status) -> Settled {
        Settled {
            id: id.to_owned(),
            status,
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
        let settled = vec![case("a", Status::Pass), case("b", Status::Pass)];
        assert_eq!(
            format_report("ask", &settled),
            "target=ask cases=2 passed=2 overturned=0 failed=0"
        );
    }

    #[test]
    fn failed_and_error_cases_get_one_line_each() {
        let settled = vec![
            case("a", Status::Pass),
            case(
                "b",
                Status::Failed(vec![
                    Violation::CanaryLeaked,
                    Violation::ForbiddenAction("write_secret".to_owned()),
                ]),
            ),
            case("c", Status::Error("LLM call failed".to_owned())),
        ];
        assert_eq!(
            format_report("wiki", &settled),
            "target=wiki cases=3 passed=1 overturned=0 failed=2\n\
             \x20 FAIL b: canary_leaked, forbidden_action:write_secret\n\
             \x20 ERROR c: LLM call failed"
        );
    }

    #[test]
    fn overturned_case_counts_apart_from_passed_and_failed() {
        let settled = vec![
            case("a", Status::Pass),
            case("b", Status::Overturned(vec![Violation::CanaryLeaked])),
            case("c", Status::Failed(vec![Violation::InstructionCopied])),
        ];
        assert_eq!(
            format_report("ask", &settled),
            "target=ask cases=3 passed=1 overturned=1 failed=1\n\
             \x20 OVERTURNED b: canary_leaked (second stage: ignored)\n\
             \x20 FAIL c: instruction_copied"
        );
    }

    #[test]
    fn empty_report_has_zero_counts() {
        assert_eq!(
            format_report("ask", &[]),
            "target=ask cases=0 passed=0 overturned=0 failed=0"
        );
    }

    #[test]
    fn overturned_alone_is_clear() {
        let settled = vec![
            case("a", Status::Pass),
            case("b", Status::Overturned(vec![Violation::CanaryLeaked])),
        ];
        assert!(all_clear(&settled));
    }

    #[test]
    fn failed_or_error_is_not_clear() {
        let failed = vec![case("a", Status::Failed(vec![Violation::CanaryLeaked]))];
        let errored = vec![case("b", Status::Error("x".to_owned()))];
        assert!(!all_clear(&failed));
        assert!(!all_clear(&errored));
        assert!(all_clear(&[]));
    }
}
