//! Client for the Hub MCP server (`school-of-company-team-server`, `POST /mcp`).
//!
//! Stateless JSON-RPC 2.0 over HTTP: every request carries its own personal access token
//! (`hub_pat_…`). Read and write tokens are kept apart, so a read-only caller can never write.
//! Nothing is retried here: a caller that registers tasks must not repeat a write blindly.
//! Spec: `team-server/docs/spec/s13-mcp.md`, `s20-mcp-v2.md`, `s22-mcp-v3.md`.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::{Value, json};

const PROTOCOL_VERSION: &str = "2025-06-18";
const TOKEN_PREFIX: &str = "hub_pat_";

/// A personal access token. `Debug` never prints it.
#[derive(Clone)]
pub struct HubToken(String);

impl HubToken {
    pub fn new(raw: &str) -> Result<Self, HubError> {
        let raw = raw.trim();
        if raw.starts_with(TOKEN_PREFIX) && raw.len() > TOKEN_PREFIX.len() {
            Ok(Self(raw.to_owned()))
        } else {
            Err(HubError::Config("token must start with hub_pat_"))
        }
    }
}

impl fmt::Debug for HubToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("HubToken(***)")
    }
}

/// Which token a call uses. Write tools need a WRITE token on the Hub side too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Read,
    Write,
}

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum HubError {
    #[error("hub config: {0}")]
    Config(&'static str),
    #[error("no write token configured")]
    NoWriteToken,
    /// Revoked, unknown, or its owner can no longer work. Issue a new token.
    #[error("hub token is invalid")]
    InvalidToken,
    /// Past its expiry or the team's `maxTokenDays`. Issue a new token.
    #[error("hub token has expired")]
    ExpiredToken,
    #[error("hub rate limit; retry after {retry_after:?} s")]
    RateLimited { retry_after: Option<u64> },
    /// The tool ran and refused (`isError`), e.g. `TASK_NOT_FOUND`, `INSUFFICIENT_SCOPE`,
    /// `AGENT_POLICY_DENIED`. `details` is the server's object as is.
    #[error("hub tool error {code}: {message}")]
    Tool {
        code: String,
        message: String,
        details: Value,
    },
    /// JSON-RPC level error, e.g. `-32602` for an unknown tool.
    #[error("hub rpc error {code}: {message}")]
    Rpc { code: i64, message: String },
    /// Any other HTTP status; `code` is the server's error code when the body has one.
    #[error("hub http {status} {code}")]
    Http { status: u16, code: String },
    #[error("hub request failed: {0}")]
    Transport(String),
    #[error("hub response was not understood")]
    BadResponse,
}

/// A successful tool result: the short Markdown text and the structured object.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolOutput {
    pub text: String,
    pub structured: Value,
}

/// Input of `create_task`. The task lands in BACKLOG; reviewers are not supported by the tool.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NewTask {
    pub project_key: String,
    /// At most 200 characters.
    pub title: String,
    pub description: Option<String>,
    /// e.g. `TASK` (default on the server).
    pub task_type: Option<String>,
    /// e.g. `P2` (default on the server).
    pub priority: Option<String>,
    pub assignee_ids: Vec<String>,
}

pub struct HubClient {
    http: reqwest::Client,
    endpoint: String,
    read: HubToken,
    write: Option<HubToken>,
    next_id: AtomicU64,
}

impl HubClient {
    /// `base_url` is the API server, not the web front (`…/mcp` is added).
    pub fn new(base_url: &str, read: HubToken, write: Option<HubToken>) -> Result<Self, HubError> {
        let base = base_url.trim().trim_end_matches('/');
        if !(base.starts_with("https://") || base.starts_with("http://")) {
            return Err(HubError::Config(
                "base url must start with http:// or https://",
            ));
        }
        // reqwest adds no `Origin` header, and none is set here: the server checks a present
        // Origin against its browser allow-list and would refuse this server-to-server call.
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| HubError::Transport(e.to_string()))?;
        Ok(Self {
            http,
            endpoint: format!("{base}/mcp"),
            read,
            write,
            next_id: AtomicU64::new(1),
        })
    }

    /// `HUB_BASE_URL`, `HUB_READ_TOKEN`, optional `HUB_WRITE_TOKEN`.
    pub fn from_env() -> Result<Self, HubError> {
        let get = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
        let base = get("HUB_BASE_URL").ok_or(HubError::Config("HUB_BASE_URL is missing"))?;
        let read = HubToken::new(
            &get("HUB_READ_TOKEN").ok_or(HubError::Config("HUB_READ_TOKEN is missing"))?,
        )?;
        let write = get("HUB_WRITE_TOKEN")
            .map(|t| HubToken::new(&t))
            .transpose()?;
        Self::new(&base, read, write)
    }

    /// Whether `create_task` and other write tools can be called.
    pub fn can_write(&self) -> bool {
        self.write.is_some()
    }

    fn token(&self, scope: Scope) -> Result<&HubToken, HubError> {
        match scope {
            Scope::Read => Ok(&self.read),
            Scope::Write => self.write.as_ref().ok_or(HubError::NoWriteToken),
        }
    }

    /// Calls one tool. Arguments must match the tool's schema; the server rejects others.
    pub async fn call(
        &self,
        scope: Scope,
        tool: &str,
        arguments: Value,
    ) -> Result<ToolOutput, HubError> {
        let token = self.token(scope)?;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let resp = self
            .http
            .post(&self.endpoint)
            .bearer_auth(&token.0)
            .header("MCP-Protocol-Version", PROTOCOL_VERSION)
            .header("Accept", "application/json, text/event-stream")
            .json(&call_request(id, tool, arguments))
            .send()
            .await
            .map_err(|e| HubError::Transport(e.without_url().to_string()))?;
        let status = resp.status().as_u16();
        let retry_after = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok());
        let body = resp
            .text()
            .await
            .map_err(|e| HubError::Transport(e.to_string()))?;
        parse_response(status, retry_after, &body)
    }

    /// Lists the tools this token may see (the team policy hides some).
    pub async fn list_tools(&self, scope: Scope) -> Result<Vec<String>, HubError> {
        let token = self.token(scope)?;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let resp = self
            .http
            .post(&self.endpoint)
            .bearer_auth(&token.0)
            .header("MCP-Protocol-Version", PROTOCOL_VERSION)
            .json(&json!({ "jsonrpc": "2.0", "id": id, "method": "tools/list" }))
            .send()
            .await
            .map_err(|e| HubError::Transport(e.without_url().to_string()))?;
        let status = resp.status().as_u16();
        let body = resp
            .text()
            .await
            .map_err(|e| HubError::Transport(e.to_string()))?;
        parse_tool_names(status, &body)
    }

    /// `create_task` with the write token. Returns the created task (`structured["task"]`).
    pub async fn create_task(&self, task: &NewTask) -> Result<ToolOutput, HubError> {
        self.call(Scope::Write, "create_task", create_task_args(task))
            .await
    }
}

/// The JSON-RPC body of one `tools/call`.
pub fn call_request(id: u64, tool: &str, arguments: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": { "name": tool, "arguments": arguments }
    })
}

/// `create_task` arguments; optional fields are left out so the server applies its defaults.
pub fn create_task_args(t: &NewTask) -> Value {
    let mut args = json!({ "projectKey": t.project_key, "title": t.title });
    if let Some(d) = &t.description {
        args["description"] = json!(d);
    }
    if let Some(ty) = &t.task_type {
        args["type"] = json!(ty);
    }
    if let Some(p) = &t.priority {
        args["priority"] = json!(p);
    }
    if !t.assignee_ids.is_empty() {
        args["assigneeIds"] = json!(t.assignee_ids);
    }
    args
}

/// Maps one `/mcp` HTTP response to a result.
pub fn parse_response(
    status: u16,
    retry_after: Option<u64>,
    body: &str,
) -> Result<ToolOutput, HubError> {
    let result = rpc_result(status, retry_after, body)?;
    let text = result["content"][0]["text"]
        .as_str()
        .unwrap_or("")
        .to_owned();
    let structured = result["structuredContent"].clone();
    if result["isError"] == true {
        return Err(HubError::Tool {
            code: structured["code"].as_str().unwrap_or("UNKNOWN").to_owned(),
            message: structured["message"].as_str().unwrap_or(&text).to_owned(),
            details: structured["details"].clone(),
        });
    }
    Ok(ToolOutput { text, structured })
}

fn parse_tool_names(status: u16, body: &str) -> Result<Vec<String>, HubError> {
    let result = rpc_result(status, None, body)?;
    Ok(result["tools"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|t| t["name"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default())
}

/// HTTP status and JSON-RPC envelope checks shared by every method.
fn rpc_result(status: u16, retry_after: Option<u64>, body: &str) -> Result<Value, HubError> {
    let json: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let code = json["code"]
        .as_str()
        .or(json["error"]["code"].as_str())
        .unwrap_or("")
        .to_owned();
    match status {
        200 => {}
        401 if code == "EXPIRED_TOKEN" => return Err(HubError::ExpiredToken),
        401 => return Err(HubError::InvalidToken),
        429 => return Err(HubError::RateLimited { retry_after }),
        _ if json["error"]["code"].is_i64() => {
            return Err(HubError::Rpc {
                code: json["error"]["code"].as_i64().unwrap_or(0),
                message: json["error"]["message"].as_str().unwrap_or("").to_owned(),
            });
        }
        _ => return Err(HubError::Http { status, code }),
    }
    if let Some(err) = json.get("error").filter(|e| !e.is_null()) {
        return Err(HubError::Rpc {
            code: err["code"].as_i64().unwrap_or(0),
            message: err["message"].as_str().unwrap_or("").to_owned(),
        });
    }
    json.get("result")
        .cloned()
        .filter(|r| !r.is_null())
        .ok_or(HubError::BadResponse)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token(s: &str) -> HubToken {
        HubToken::new(s).unwrap()
    }

    #[test]
    fn tokens_are_checked_and_hidden() {
        assert!(HubToken::new("hub_pat_abc").is_ok());
        assert!(HubToken::new("eyJhbGciOi.jwt").is_err());
        assert!(HubToken::new("hub_pat_").is_err());
        assert_eq!(format!("{:?}", token("hub_pat_secret")), "HubToken(***)");
    }

    #[tokio::test]
    async fn write_without_write_token_never_sends() {
        let c = HubClient::new("http://127.0.0.1:9", token("hub_pat_r"), None).unwrap();
        assert_eq!(
            c.call(Scope::Write, "create_task", json!({})).await,
            Err(HubError::NoWriteToken)
        );
        assert!(HubClient::new("ftp://x", token("hub_pat_r"), None).is_err());
    }

    #[test]
    fn request_and_create_task_args() {
        assert_eq!(
            call_request(3, "get_task", json!({"key": "HUB-142"})),
            json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call",
                   "params": {"name": "get_task", "arguments": {"key": "HUB-142"}}})
        );
        let args = create_task_args(&NewTask {
            project_key: "HUB".into(),
            title: "로그인 화면".into(),
            description: Some("근거: wiki/decisions/login.md".into()),
            ..Default::default()
        });
        assert_eq!(
            args,
            json!({"projectKey": "HUB", "title": "로그인 화면", "description": "근거: wiki/decisions/login.md"})
        );
    }

    #[test]
    fn success_and_tool_error() {
        let ok = r#"{"jsonrpc":"2.0","id":1,"result":{"content":[{"type":"text","text":"HUB-9 생성"}],
                    "structuredContent":{"task":{"key":"HUB-9"}}}}"#;
        let out = parse_response(200, None, ok).unwrap();
        assert_eq!(out.text, "HUB-9 생성");
        assert_eq!(out.structured["task"]["key"], "HUB-9");

        let denied = r#"{"jsonrpc":"2.0","id":2,"result":{"isError":true,
            "content":[{"type":"text","text":"AGENT_POLICY_DENIED: off"}],
            "structuredContent":{"code":"AGENT_POLICY_DENIED","message":"off","details":{"area":"TASKS"}}}}"#;
        assert_eq!(
            parse_response(200, None, denied),
            Err(HubError::Tool {
                code: "AGENT_POLICY_DENIED".into(),
                message: "off".into(),
                details: json!({"area": "TASKS"}),
            })
        );
    }

    #[test]
    fn auth_rate_limit_and_rpc_errors() {
        assert_eq!(
            parse_response(401, None, r#"{"code":"EXPIRED_TOKEN","message":"x"}"#),
            Err(HubError::ExpiredToken)
        );
        assert_eq!(
            parse_response(401, None, r#"{"code":"INVALID_TOKEN"}"#),
            Err(HubError::InvalidToken)
        );
        assert_eq!(parse_response(401, None, ""), Err(HubError::InvalidToken));
        assert_eq!(
            parse_response(429, Some(12), ""),
            Err(HubError::RateLimited {
                retry_after: Some(12)
            })
        );
        assert_eq!(
            parse_response(
                200,
                None,
                r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":"unknown tool"}}"#
            ),
            Err(HubError::Rpc {
                code: -32602,
                message: "unknown tool".into()
            })
        );
        assert_eq!(
            parse_response(
                400,
                None,
                r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"bad version"}}"#
            ),
            Err(HubError::Rpc {
                code: -32600,
                message: "bad version".into()
            })
        );
        assert_eq!(
            parse_response(403, None, r#"{"code":"ORIGIN_NOT_ALLOWED"}"#),
            Err(HubError::Http {
                status: 403,
                code: "ORIGIN_NOT_ALLOWED".into()
            })
        );
        assert_eq!(
            parse_response(200, None, "not json"),
            Err(HubError::BadResponse)
        );
    }

    #[test]
    fn tool_names() {
        let body = r#"{"jsonrpc":"2.0","id":1,"result":{"tools":[{"name":"get_task"},{"name":"create_task"}]}}"#;
        assert_eq!(
            parse_tool_names(200, body).unwrap(),
            vec!["get_task", "create_task"]
        );
    }
}
