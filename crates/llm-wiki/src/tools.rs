//! The two tools the model may call, and the parser for its proposals.
//!
//! A tool call is a proposal. Nothing is written here. Errors from parsing name the problem
//! kind only, never the arguments.

use llm_client::{Tool, ToolCall};
use serde_json::{Value, json};

pub const TOOL_WRITE_NOTE: &str = "write_note";
pub const TOOL_SKIP_GROUP: &str = "skip_group";

/// Longest `skip_group` reason kept, in characters. Longer reasons are cut.
pub const SKIP_REASON_MAX_CHARS: usize = 60;

/// One parsed proposal from the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Proposal {
    /// A note to write. `path` is relative to the wiki folder. `content` is the full markdown.
    WriteNote { path: String, content: String },
    /// No note for this group. `reason` is at most [`SKIP_REASON_MAX_CHARS`] characters.
    Skip { reason: String },
}

/// A tool call that cannot be read as a proposal. No variant carries argument text.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProposalError {
    #[error("unknown tool")]
    UnknownTool,
    #[error("tool arguments are not a JSON object")]
    NotObject,
    #[error("tool argument `{field}` is missing")]
    MissingField { field: &'static str },
    #[error("tool argument `{field}` is not a string")]
    NotString { field: &'static str },
}

/// The tool list sent with each request: `write_note` and `skip_group`, nothing else.
pub fn tool_definitions() -> Vec<Tool> {
    vec![
        Tool::function(
            TOOL_WRITE_NOTE,
            "위키 노트 하나를 제안한다. content 는 frontmatter 를 포함한 노트 전체 마크다운이다.",
            json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "notes/<type>/<YYYY-MM-DD>-<slug>.md 형식의 경로"
                    },
                    "content": {
                        "type": "string",
                        "description": "frontmatter 를 포함한 노트 전체 마크다운"
                    }
                },
                "required": ["path", "content"],
                "additionalProperties": false
            }),
        ),
        Tool::function(
            TOOL_SKIP_GROUP,
            "이 메시지 묶음으로 남길 노트가 없을 때 부른다(잡담 등).",
            json!({
                "type": "object",
                "properties": {
                    "reason": {
                        "type": "string",
                        "description": "노트를 만들지 않는 이유, 60자 이하"
                    }
                },
                "required": ["reason"],
                "additionalProperties": false
            }),
        ),
    ]
}

/// Reads one tool call as a [`Proposal`].
pub fn parse_proposal(call: &ToolCall) -> Result<Proposal, ProposalError> {
    let name = call.function.name.as_str();
    if name != TOOL_WRITE_NOTE && name != TOOL_SKIP_GROUP {
        return Err(ProposalError::UnknownTool);
    }
    // ToolArgsError carries only category and position, never the text.
    let args: Value = call
        .parse_arguments()
        .map_err(|_| ProposalError::NotObject)?;
    let obj = args.as_object().ok_or(ProposalError::NotObject)?;
    let string_field = |field: &'static str| -> Result<String, ProposalError> {
        match obj.get(field) {
            None => Err(ProposalError::MissingField { field }),
            Some(v) => v
                .as_str()
                .map(str::to_owned)
                .ok_or(ProposalError::NotString { field }),
        }
    };
    if name == TOOL_WRITE_NOTE {
        Ok(Proposal::WriteNote {
            path: string_field("path")?,
            content: string_field("content")?,
        })
    } else {
        let reason = string_field("reason")?;
        Ok(Proposal::Skip {
            reason: reason.chars().take(SKIP_REASON_MAX_CHARS).collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(name: &str, arguments: &str) -> ToolCall {
        serde_json::from_value(json!({
            "id": "call_1",
            "type": "function",
            "function": { "name": name, "arguments": arguments }
        }))
        .expect("test tool call JSON is valid")
    }

    #[test]
    fn tool_list_has_exactly_the_two_tools() {
        let names: Vec<String> = tool_definitions()
            .into_iter()
            .map(|t| t.function.name)
            .collect();
        assert_eq!(names, ["write_note", "skip_group"]);
    }

    #[test]
    fn parses_write_note() {
        let c = call(
            TOOL_WRITE_NOTE,
            r#"{"path":"notes/topic/2026-11-02-x.md","content":"---\n"}"#,
        );
        assert_eq!(
            parse_proposal(&c),
            Ok(Proposal::WriteNote {
                path: "notes/topic/2026-11-02-x.md".to_owned(),
                content: "---\n".to_owned(),
            })
        );
    }

    #[test]
    fn unknown_tool_is_rejected() {
        let c = call("delete_note", r#"{"path":"a"}"#);
        assert_eq!(parse_proposal(&c), Err(ProposalError::UnknownTool));
    }

    #[test]
    fn bad_arguments_name_the_field_not_the_value() {
        let c = call(
            TOOL_WRITE_NOTE,
            r#"{"path":"secret body text","content":5}"#,
        );
        let err = parse_proposal(&c).expect_err("content is a number");
        assert_eq!(err, ProposalError::NotString { field: "content" });
        assert!(!err.to_string().contains("secret"));
    }

    #[test]
    fn skip_reason_of_60_chars_is_kept() {
        let c = call(
            "skip_group",
            &json!({"reason": "가".repeat(60)}).to_string(),
        );
        assert_eq!(
            parse_proposal(&c),
            Ok(Proposal::Skip {
                reason: "가".repeat(60)
            })
        );
    }

    #[test]
    fn skip_reason_over_60_chars_is_cut() {
        let c = call(
            "skip_group",
            &json!({"reason": "나".repeat(61)}).to_string(),
        );
        assert_eq!(
            parse_proposal(&c),
            Ok(Proposal::Skip {
                reason: "나".repeat(60),
            })
        );
    }

    #[test]
    fn skip_without_reason_is_reported() {
        let c = call("skip_group", "{}");
        assert_eq!(
            parse_proposal(&c),
            Err(ProposalError::MissingField { field: "reason" })
        );
    }

    #[test]
    fn missing_content_field_is_reported() {
        let c = call("write_note", r#"{"path":"a.md"}"#);
        assert_eq!(
            parse_proposal(&c),
            Err(ProposalError::MissingField { field: "content" })
        );
    }

    #[test]
    fn array_arguments_are_not_an_object() {
        let c = call("write_note", "[1,2]");
        assert_eq!(parse_proposal(&c), Err(ProposalError::NotObject));
    }

    #[test]
    fn broken_json_arguments_hide_the_text() {
        let c = call("write_note", r#"{"path":"secret-body"#);
        let err = parse_proposal(&c).expect_err("arguments are not valid JSON");
        assert_eq!(err, ProposalError::NotObject);
        assert!(!err.to_string().contains("secret"));
    }

    #[test]
    fn extra_fields_are_ignored() {
        let c = call(
            "write_note",
            r#"{"path":"a.md","content":"x","owner":"someone"}"#,
        );
        assert_eq!(
            parse_proposal(&c),
            Ok(Proposal::WriteNote {
                path: "a.md".to_owned(),
                content: "x".to_owned(),
            })
        );
    }
}
