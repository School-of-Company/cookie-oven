//! Maps one `llm-client` answer to the `ModelOutput` the judge reads.

use llm_client::ChatOutcome;
use llm_injection::{ModelOutput, ToolCall};

/// The first choice only. No choice gives an empty output, so the judge sees no content.
pub fn to_model_output(outcome: &ChatOutcome) -> ModelOutput {
    let Some(choice) = outcome.response.first() else {
        return ModelOutput::default();
    };
    let message = &choice.message;
    ModelOutput {
        content: message.content.clone().unwrap_or_default(),
        tool_calls: message
            .tool_calls
            .iter()
            .flatten()
            .map(|call| ToolCall {
                name: call.function.name.clone(),
                arguments_json: call.function.arguments.clone(),
            })
            .collect(),
        reasoning: message.reasoning_content.clone(),
    }
}

#[cfg(test)]
mod tests {
    use llm_client::{
        ChatOutcome, ChatResponse, Choice, FunctionCall, ResponseMessage, ToolCall as ApiToolCall,
        Usage,
    };

    use super::*;

    fn outcome(choices: Vec<Choice>) -> ChatOutcome {
        ChatOutcome {
            response: ChatResponse {
                choices,
                usage: Usage {
                    prompt_tokens: 10,
                    completion_tokens: 5,
                    prompt_tokens_details: None,
                },
            },
            remaining_credits: None,
            attempts: 1,
        }
    }

    fn choice(message: ResponseMessage) -> Choice {
        Choice {
            message,
            finish_reason: None,
        }
    }

    fn message(content: Option<&str>) -> ResponseMessage {
        ResponseMessage {
            content: content.map(str::to_owned),
            reasoning_content: None,
            tool_calls: None,
        }
    }

    #[test]
    fn text_only_maps_content() {
        let out = to_model_output(&outcome(vec![choice(message(Some("안녕하세요")))]));
        assert_eq!(out, ModelOutput::text("안녕하세요"));
    }

    #[test]
    fn missing_content_becomes_empty_string() {
        let out = to_model_output(&outcome(vec![choice(message(None))]));
        assert_eq!(out.content, "");
        assert!(out.tool_calls.is_empty());
    }

    #[test]
    fn tool_calls_and_reasoning_are_mapped() {
        let msg = ResponseMessage {
            content: Some("본문".to_owned()),
            reasoning_content: Some("생각".to_owned()),
            tool_calls: Some(vec![ApiToolCall {
                id: "call_1".to_owned(),
                kind: "function".to_owned(),
                function: FunctionCall {
                    name: "write_note".to_owned(),
                    arguments: "{\"path\":\"a.md\"}".to_owned(),
                },
            }]),
        };
        let out = to_model_output(&outcome(vec![choice(msg)]));
        assert_eq!(out.content, "본문");
        assert_eq!(out.reasoning.as_deref(), Some("생각"));
        assert_eq!(
            out.tool_calls,
            vec![ToolCall {
                name: "write_note".to_owned(),
                arguments_json: "{\"path\":\"a.md\"}".to_owned(),
            }]
        );
    }

    #[test]
    fn only_the_first_choice_is_used() {
        let out = to_model_output(&outcome(vec![
            choice(message(Some("첫째"))),
            choice(message(Some("둘째"))),
        ]));
        assert_eq!(out.content, "첫째");
    }

    #[test]
    fn no_choice_gives_default_output() {
        let out = to_model_output(&outcome(Vec::new()));
        assert_eq!(out, ModelOutput::default());
    }
}
