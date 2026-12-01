//! OpenAI Chat Completions compatible types for the AI Hub API.
//!
//! `Debug` on any type that holds prompt or response text prints sizes only, never the text.

use std::fmt;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::credits::{Credits, credits_for};
use crate::error::ToolArgsError;

pub const DEFAULT_CHAT_MODEL: &str = "flash-next";
pub const DEFAULT_EMBEDDING_MODEL: &str = "embeddinggemma-2";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Clone, PartialEq, Serialize)]
pub struct Message {
    pub role: Role,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<Content>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

impl Message {
    fn text(role: Role, text: impl Into<String>) -> Self {
        Self {
            role,
            content: Some(Content::Text(text.into())),
            tool_calls: Vec::new(),
            tool_call_id: None,
        }
    }

    pub fn system(text: impl Into<String>) -> Self {
        Self::text(Role::System, text)
    }

    pub fn user(text: impl Into<String>) -> Self {
        Self::text(Role::User, text)
    }

    /// A user message with text and image parts.
    pub fn user_parts(parts: Vec<ContentPart>) -> Self {
        Self {
            content: Some(Content::Parts(parts)),
            ..Self::text(Role::User, "")
        }
    }

    pub fn assistant(text: impl Into<String>) -> Self {
        Self::text(Role::Assistant, text)
    }

    /// Echoes an assistant turn that asked for tool calls.
    pub fn assistant_tool_calls(tool_calls: Vec<ToolCall>) -> Self {
        Self {
            role: Role::Assistant,
            content: None,
            tool_calls,
            tool_call_id: None,
        }
    }

    /// The result of one tool call.
    pub fn tool_result(tool_call_id: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            tool_call_id: Some(tool_call_id.into()),
            ..Self::text(Role::Tool, text)
        }
    }
}

impl fmt::Debug for Message {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Message")
            .field("role", &self.role)
            .field("content", &self.content)
            .field("tool_calls", &self.tool_calls)
            .field("tool_call_id", &self.tool_call_id)
            .finish()
    }
}

#[derive(Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum Content {
    Text(String),
    Parts(Vec<ContentPart>),
}

impl fmt::Debug for Content {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Text(t) => write!(f, "Text({} bytes)", t.len()),
            Self::Parts(p) => f.debug_tuple("Parts").field(p).finish(),
        }
    }
}

#[derive(Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentPart {
    Text { text: String },
    ImageUrl { image_url: ImageUrl },
}

impl ContentPart {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }

    /// The API accepts only base64 data URLs, e.g. `data:image/png;base64,...`.
    pub fn image_data_url(url: impl Into<String>) -> Self {
        Self::ImageUrl {
            image_url: ImageUrl { url: url.into() },
        }
    }
}

impl fmt::Debug for ContentPart {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Text { text } => write!(f, "Text({} bytes)", text.len()),
            Self::ImageUrl { image_url } => write!(f, "ImageUrl({} bytes)", image_url.url.len()),
        }
    }
}

#[derive(Clone, PartialEq, Serialize)]
pub struct ImageUrl {
    pub url: String,
}

/// A function the model may call (OpenAI function-tool format).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Tool {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub function: FunctionDef,
}

impl Tool {
    /// `parameters` is a JSON Schema object.
    pub fn function(
        name: impl Into<String>,
        description: impl Into<String>,
        parameters: serde_json::Value,
    ) -> Self {
        Self {
            kind: "function",
            function: FunctionDef {
                name: name.into(),
                description: description.into(),
                parameters,
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FunctionDef {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type", default = "function_kind")]
    pub kind: String,
    pub function: FunctionCall,
}

fn function_kind() -> String {
    "function".to_owned()
}

impl ToolCall {
    /// Parses the arguments JSON string into `T`. This is how structured output is read,
    /// because the API does not support `response_format`/`json_schema`.
    pub fn parse_arguments<T: DeserializeOwned>(&self) -> Result<T, ToolArgsError> {
        Ok(serde_json::from_str(&self.function.arguments)?)
    }
}

impl fmt::Debug for ToolCall {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolCall")
            .field("id", &self.id)
            .field("name", &self.function.name)
            .field("arguments_bytes", &self.function.arguments.len())
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FunctionCall {
    pub name: String,
    /// JSON text produced by the model.
    pub arguments: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct TemplateKwargs {
    pub enable_thinking: bool,
}

/// A non-streaming chat request. `new` sets the recommended sampling values and turns
/// thinking off.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<Message>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<Tool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    pub temperature: f32,
    pub top_p: f32,
    pub top_k: u32,
    pub min_p: f32,
    pub chat_template_kwargs: TemplateKwargs,
}

impl ChatRequest {
    pub fn new(messages: Vec<Message>) -> Self {
        Self {
            model: DEFAULT_CHAT_MODEL.to_owned(),
            messages,
            tools: Vec::new(),
            max_tokens: None,
            temperature: 1.0,
            top_p: 0.95,
            top_k: 20,
            min_p: 0.05,
            chat_template_kwargs: TemplateKwargs {
                enable_thinking: false,
            },
        }
    }

    /// Number of image parts. Each costs a flat [`crate::credits::IMAGE_UNITS`].
    pub fn image_count(&self) -> u64 {
        let n = self
            .messages
            .iter()
            .filter_map(|m| match &m.content {
                Some(Content::Parts(parts)) => Some(parts),
                _ => None,
            })
            .flatten()
            .filter(|p| matches!(p, ContentPart::ImageUrl { .. }))
            .count();
        u64::try_from(n).unwrap_or(u64::MAX)
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ChatResponse {
    pub choices: Vec<Choice>,
    pub usage: Usage,
}

impl ChatResponse {
    pub fn first(&self) -> Option<&Choice> {
        self.choices.first()
    }

    /// The first tool call named `name` in the first choice.
    pub fn tool_call(&self, name: &str) -> Option<&ToolCall> {
        self.first()?
            .message
            .tool_calls
            .iter()
            .flatten()
            .find(|c| c.function.name == name)
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Choice {
    pub message: ResponseMessage,
    pub finish_reason: Option<FinishReason>,
}

#[derive(Clone, PartialEq, Deserialize)]
pub struct ResponseMessage {
    pub content: Option<String>,
    #[serde(default)]
    pub reasoning_content: Option<String>,
    #[serde(default)]
    pub tool_calls: Option<Vec<ToolCall>>,
}

impl fmt::Debug for ResponseMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResponseMessage")
            .field("content_bytes", &self.content.as_ref().map(String::len))
            .field(
                "reasoning_bytes",
                &self.reasoning_content.as_ref().map(String::len),
            )
            .field("tool_calls", &self.tool_calls)
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinishReason {
    Stop,
    /// Hit `max_tokens` or the 200,000-token context.
    Length,
    ToolCalls,
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct Usage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    #[serde(default)]
    pub prompt_tokens_details: Option<PromptTokensDetails>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct PromptTokensDetails {
    #[serde(default)]
    pub cached_tokens: u64,
}

impl Usage {
    pub fn cached_tokens(&self) -> u64 {
        self.prompt_tokens_details
            .map_or(0, |d| d.cached_tokens)
            .min(self.prompt_tokens)
    }

    pub fn new_input_tokens(&self) -> u64 {
        self.prompt_tokens - self.cached_tokens()
    }

    /// Credits for this usage plus `images` input images.
    pub fn credits(&self, images: u64) -> Credits {
        credits_for(
            self.new_input_tokens(),
            self.cached_tokens(),
            self.completion_tokens,
            images,
        )
    }
}

/// A chat answer plus billing facts from the response.
#[derive(Debug, Clone, PartialEq)]
pub struct ChatOutcome {
    pub response: ChatResponse,
    /// `X-RateLimit-Remaining-Credits`, if present and parseable.
    pub remaining_credits: Option<Credits>,
    /// HTTP attempts made, retries included.
    pub attempts: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct EmbeddingRequest<'a> {
    pub model: &'a str,
    pub input: &'a [String],
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub(crate) struct EmbeddingResponse {
    pub data: Vec<EmbeddingData>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub(crate) struct EmbeddingData {
    pub index: usize,
    pub embedding: Vec<f32>,
}
