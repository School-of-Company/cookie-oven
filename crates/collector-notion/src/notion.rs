//! Notion REST client: read-only calls, fixed `Notion-Version`, throttled, 429-aware.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use reqwest::StatusCode;
use serde_json::{Value, json};

const API: &str = "https://api.notion.com/v1";
// Pinned on purpose: response shapes differ between versions.
const NOTION_VERSION: &str = "2022-06-28";
// Notion allows about 3 requests per second per integration.
const GAP: Duration = Duration::from_millis(350);
const MAX_TRIES: u32 = 5;

pub struct Notion {
    http: reqwest::Client,
    token: String,
}

impl Notion {
    pub fn new(token: String) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()?;
        Ok(Self { http, token })
    }

    /// One call. Waits on 429 (`Retry-After`) and retries 5xx. Errors name the path and the
    /// status only; Notion error bodies can echo page content.
    async fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value> {
        for attempt in 1..=MAX_TRIES {
            tokio::time::sleep(GAP).await;
            let mut req = self
                .http
                .request(method.clone(), format!("{API}{path}"))
                .bearer_auth(&self.token)
                .header("Notion-Version", NOTION_VERSION);
            if let Some(b) = body {
                req = req.json(b);
            }
            let resp = req.send().await.with_context(|| format!("notion {path}"))?;
            let status = resp.status();
            if status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
                let wait = resp
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(u64::from(attempt) * 2);
                tracing::warn!(path, %status, wait, attempt, "notion busy; retrying");
                tokio::time::sleep(Duration::from_secs(wait)).await;
                continue;
            }
            if !status.is_success() {
                bail!("notion {path}: HTTP {status}");
            }
            return Ok(resp.json().await?);
        }
        bail!("notion {path}: gave up after {MAX_TRIES} tries")
    }

    /// Every page and database the integration can see, with paging done.
    pub async fn search_all(&self) -> Result<Vec<Value>> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let mut body = json!({ "page_size": 100 });
            if let Some(c) = &cursor {
                body["start_cursor"] = json!(c);
            }
            let res = self
                .call(reqwest::Method::POST, "/search", Some(&body))
                .await?;
            out.extend(res["results"].as_array().cloned().unwrap_or_default());
            match res["next_cursor"].as_str() {
                Some(c) if res["has_more"] == true => cursor = Some(c.to_owned()),
                _ => return Ok(out),
            }
        }
    }

    pub async fn page(&self, id: &str) -> Result<Value> {
        self.call(reqwest::Method::GET, &format!("/pages/{id}"), None)
            .await
    }

    pub async fn block(&self, id: &str) -> Result<Value> {
        self.call(reqwest::Method::GET, &format!("/blocks/{id}"), None)
            .await
    }

    pub async fn user_name(&self, id: &str) -> Option<String> {
        let u = self
            .call(reqwest::Method::GET, &format!("/users/{id}"), None)
            .await
            .ok()?;
        u["name"].as_str().map(str::to_owned)
    }

    /// Direct children of a block or page, with paging done.
    pub async fn children(&self, id: &str) -> Result<Vec<Value>> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let q = cursor
                .as_deref()
                .map_or(String::new(), |c| format!("&start_cursor={c}"));
            let res = self
                .call(
                    reqwest::Method::GET,
                    &format!("/blocks/{id}/children?page_size=100{q}"),
                    None,
                )
                .await?;
            out.extend(res["results"].as_array().cloned().unwrap_or_default());
            match res["next_cursor"].as_str() {
                Some(c) if res["has_more"] == true => cursor = Some(c.to_owned()),
                _ => return Ok(out),
            }
        }
    }

    /// A page body as Markdown, nested blocks indented under their parent. Child pages and
    /// databases are not inlined (they are pages of their own); files are never downloaded.
    pub async fn page_markdown(
        &self,
        page_id: &str,
    ) -> Result<(String, Vec<crate::rules::NotionFile>)> {
        let mut lines = Vec::new();
        let mut files = Vec::new();
        self.collect(page_id.to_owned(), 0, &mut lines, &mut files)
            .await?;
        Ok((lines.join("\n"), files))
    }

    /// Downloads a Notion-hosted file. Signed URLs need no token and expire in about an hour,
    /// so this runs right after the block was read. Stops at `max` bytes.
    pub async fn download(&self, url: &str, max: usize) -> Result<Vec<u8>> {
        let resp = self.http.get(url).send().await?;
        if !resp.status().is_success() {
            bail!("file download: HTTP {}", resp.status());
        }
        if resp.content_length().is_some_and(|n| n as usize > max) {
            bail!("file too large");
        }
        let bytes = resp.bytes().await?;
        if bytes.len() > max {
            bail!("file too large");
        }
        Ok(bytes.to_vec())
    }

    fn collect<'a>(
        &'a self,
        id: String,
        depth: usize,
        out: &'a mut Vec<String>,
        files: &'a mut Vec<crate::rules::NotionFile>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async move {
            for b in self.children(&id).await? {
                if let Some(line) = crate::rules::block_line(&b) {
                    out.push(format!("{}{line}", "  ".repeat(depth)));
                }
                if let Some(f) = crate::rules::notion_file(&b) {
                    files.push(f);
                }
                let kind = b["type"].as_str().unwrap_or("");
                if b["has_children"] == true
                    && kind != "child_page"
                    && kind != "child_database"
                    && depth < 4
                {
                    let child = b["id"].as_str().unwrap_or_default().to_owned();
                    self.collect(child, depth + 1, out, files).await?;
                }
            }
            Ok(())
        })
    }
}
