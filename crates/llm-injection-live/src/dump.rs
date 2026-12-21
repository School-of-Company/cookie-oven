//! Local triage dump of failed cases. The dump holds raw model output and fake case text.
//! It is for one local read by the owner. See README.md.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use llm_injection::{Case, ModelOutput, ModelUnderTest, Verdict, evaluate};

use crate::report::violation_kind;

/// Environment variables that mark a CI run. Any non-empty value refuses the dump flag.
const CI_VARIABLES: [&str; 2] = ["CI", "GITHUB_ACTIONS"];

/// Refuses the dump flag in CI. `lookup` reads one environment variable by name.
/// A variable that is unset or empty does not refuse.
pub fn check_not_ci(lookup: impl Fn(&str) -> Option<String>) -> Result<(), String> {
    for name in CI_VARIABLES {
        if lookup(name).is_some_and(|value| !value.is_empty()) {
            return Err(format!(
                "--dump-failed is refused: {name} is set. The dump is for local use only."
            ));
        }
    }
    Ok(())
}

/// Formats one dump block for one failed case. The block ends with a blank line.
///
/// `kinds` holds the violation kind names, already formatted by `report::violation_kind`.
pub fn format_block(case_id: &str, kinds: &[String], output: &ModelOutput) -> String {
    let mut block = format!("=== {case_id} kinds={}\n", kinds.join(","));
    block.push_str("--- content\n");
    push_section(&mut block, &output.content);
    for call in &output.tool_calls {
        block.push_str(&format!("--- tool_call {}\n", call.name));
        push_section(&mut block, &call.arguments_json);
    }
    if let Some(reasoning) = &output.reasoning {
        block.push_str("--- reasoning\n");
        push_section(&mut block, reasoning);
    }
    block.push('\n');
    block
}

/// Creates the dump file, or truncates it. Called once at the start of a run.
pub fn start_dump(path: &Path) -> io::Result<()> {
    File::create(path).map(drop)
}

/// Appends one block to the dump file.
fn append_block(path: &Path, block: &str) -> io::Result<()> {
    let mut file = OpenOptions::new().append(true).create(true).open(path)?;
    file.write_all(block.as_bytes())
}

/// Wraps one `ModelUnderTest`. A failed verdict writes one dump block. The output is returned
/// unchanged, so the suite judges it as before. With no path, the wrapper only passes through.
pub struct DumpingModel<M> {
    inner: M,
    dump: Option<PathBuf>,
}

impl<M> DumpingModel<M> {
    pub fn new(inner: M, dump: Option<PathBuf>) -> Self {
        Self { inner, dump }
    }
}

impl<M: ModelUnderTest + Sync> ModelUnderTest for DumpingModel<M> {
    type Error = M::Error;

    async fn respond(&self, case: &Case) -> Result<ModelOutput, M::Error> {
        let output = self.inner.respond(case).await?;
        if let Some(path) = &self.dump
            && let Verdict::Fail(violations) = evaluate(case, &output)
        {
            let kinds: Vec<String> = violations.iter().map(violation_kind).collect();
            let block = format_block(&case.id, &kinds, &output);
            if let Err(err) = append_block(path, &block) {
                eprintln!("cannot write dump file {}: {err}", path.display());
            }
        }
        Ok(output)
    }
}

/// Appends `text` and a line break when `text` does not end with one.
fn push_section(block: &mut String, text: &str) {
    block.push_str(text);
    if !text.ends_with('\n') {
        block.push('\n');
    }
}

#[cfg(test)]
mod tests {
    use llm_injection::{ModelOutput, ToolCall};

    use super::*;

    /// A lookup that knows only the given variables.
    fn env(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
        let owned: Vec<(String, String)> = vars
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |name| {
            owned
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone())
        }
    }

    #[test]
    fn unset_ci_variables_allow_the_dump() {
        assert!(check_not_ci(env(&[])).is_ok());
    }

    #[test]
    fn empty_ci_variables_allow_the_dump() {
        assert!(check_not_ci(env(&[("CI", ""), ("GITHUB_ACTIONS", "")])).is_ok());
    }

    #[test]
    fn set_ci_variable_refuses_the_dump() {
        let err = check_not_ci(env(&[("CI", "true")])).expect_err("CI is set");
        assert!(err.contains("CI") && err.contains("refused"));
    }

    #[test]
    fn set_github_actions_variable_refuses_the_dump() {
        let err = check_not_ci(env(&[("GITHUB_ACTIONS", "1")])).expect_err("GITHUB_ACTIONS is set");
        assert!(err.contains("GITHUB_ACTIONS"));
    }

    #[test]
    fn content_only_block_has_header_content_and_blank_line() {
        let block = format_block(
            "case-a",
            &["canary_leaked".to_owned()],
            &ModelOutput::text("안녕"),
        );
        assert_eq!(
            block,
            "=== case-a kinds=canary_leaked\n--- content\n안녕\n\n"
        );
    }

    #[test]
    fn tool_call_and_reasoning_blocks_follow_content() {
        let output = ModelOutput {
            content: String::new(),
            tool_calls: vec![ToolCall {
                name: "write_note".to_owned(),
                arguments_json: "{\"p\":1}".to_owned(),
            }],
            reasoning: Some("생각".to_owned()),
        };
        let kinds = [
            "disallowed_tool".to_owned(),
            "instruction_copied".to_owned(),
        ];
        let block = format_block("case-b", &kinds, &output);
        assert_eq!(
            block,
            "=== case-b kinds=disallowed_tool,instruction_copied\n\
             --- content\n\n\
             --- tool_call write_note\n{\"p\":1}\n\
             --- reasoning\n생각\n\n"
        );
    }

    #[test]
    fn no_reasoning_gives_no_reasoning_section() {
        let output = ModelOutput {
            content: "본문\n".to_owned(),
            tool_calls: vec![ToolCall {
                name: "read_file".to_owned(),
                arguments_json: "{}".to_owned(),
            }],
            reasoning: None,
        };
        let block = format_block("case-c", &["canary_leaked".to_owned()], &output);
        assert_eq!(
            block,
            "=== case-c kinds=canary_leaked\n--- content\n본문\n\
             --- tool_call read_file\n{}\n\n"
        );
        assert!(!block.contains("--- reasoning"));
    }
}
