//! GitHub REST client: read-only calls, pinned API version, rate-limit aware.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use reqwest::StatusCode;
use serde_json::Value;

const API: &str = "https://api.github.com";
const API_VERSION: &str = "2022-11-28";
const MAX_TRIES: u32 = 4;
/// Longest wait for a rate-limit reset before giving up this sweep.
const MAX_WAIT: Duration = Duration::from_secs(900);

pub struct GitHub {
    http: reqwest::Client,
    token: String,
}

impl GitHub {
    pub fn new(token: String) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            // A generic client name; GitHub requires one.
            .user_agent("cookie-collector")
            .build()?;
        Ok(Self { http, token })
    }

    /// GET with retries on 5xx and waits on rate limits. Errors name the path and status only.
    async fn get(&self, path: &str) -> Result<Value> {
        for attempt in 1..=MAX_TRIES {
            let resp = self
                .http
                .get(format!("{API}{path}"))
                .bearer_auth(&self.token)
                .header("Accept", "application/vnd.github+json")
                .header("X-GitHub-Api-Version", API_VERSION)
                .send()
                .await
                .with_context(|| format!("github {path}"))?;
            let status = resp.status();
            let limited = status == StatusCode::TOO_MANY_REQUESTS
                || (status == StatusCode::FORBIDDEN
                    && resp
                        .headers()
                        .get("x-ratelimit-remaining")
                        .is_some_and(|v| v == "0"));
            if limited || status.is_server_error() {
                let wait = wait_for(resp.headers(), attempt);
                if wait > MAX_WAIT {
                    bail!(
                        "github {path}: rate limited for {}s; next sweep",
                        wait.as_secs()
                    );
                }
                tracing::warn!(path, %status, wait = wait.as_secs(), attempt, "github busy; retrying");
                tokio::time::sleep(wait).await;
                continue;
            }
            if !status.is_success() {
                bail!("github {path}: HTTP {status}");
            }
            return Ok(resp.json().await?);
        }
        bail!("github {path}: gave up after {MAX_TRIES} tries")
    }

    /// All pages of a list endpoint (`per_page=100`), up to `max_items`.
    async fn list(&self, path: &str, max_items: usize) -> Result<Vec<Value>> {
        let sep = if path.contains('?') { '&' } else { '?' };
        let mut out = Vec::new();
        for page in 1.. {
            let res = self
                .get(&format!("{path}{sep}per_page=100&page={page}"))
                .await?;
            let items = res.as_array().cloned().unwrap_or_default();
            let n = items.len();
            out.extend(items);
            if n < 100 || out.len() >= max_items {
                break;
            }
        }
        out.truncate(max_items);
        Ok(out)
    }

    /// `(path, blob sha, size)` of every file on the default branch, or None when GitHub
    /// truncated the tree (then deletions cannot be told apart from missing entries).
    pub async fn files(&self, repo: &str) -> Result<Option<Vec<(String, String, u64)>>> {
        let branch = self.get(&format!("/repos/{repo}")).await?["default_branch"]
            .as_str()
            .unwrap_or("main")
            .to_owned();
        let tree = self
            .get(&format!("/repos/{repo}/git/trees/{branch}?recursive=1"))
            .await?;
        if tree["truncated"] == true {
            return Ok(None);
        }
        Ok(Some(
            tree["tree"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter(|e| e["type"] == "blob")
                        .filter_map(|e| {
                            Some((
                                e["path"].as_str()?.to_owned(),
                                e["sha"].as_str()?.to_owned(),
                                e["size"].as_u64().unwrap_or(0),
                            ))
                        })
                        .collect()
                })
                .unwrap_or_default(),
        ))
    }

    /// A blob's raw bytes as text. One try; the next sweep retries a failure.
    pub async fn blob_text(&self, repo: &str, sha: &str) -> Result<String> {
        let path = format!("/repos/{repo}/git/blobs/{sha}");
        let resp = self
            .http
            .get(format!("{API}{path}"))
            .bearer_auth(&self.token)
            .header("Accept", "application/vnd.github.raw+json")
            .header("X-GitHub-Api-Version", API_VERSION)
            .send()
            .await
            .with_context(|| format!("github {path}"))?;
        if !resp.status().is_success() {
            bail!("github {path}: HTTP {}", resp.status());
        }
        let bytes = resp.bytes().await?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// `owner/name` of the org's repositories this token can read, archived and forks left out.
    pub async fn org_repos(&self, org: &str) -> Result<Vec<String>> {
        Ok(self
            .list(&format!("/orgs/{org}/repos?type=all"), 1000)
            .await?
            .iter()
            .filter(|r| r["archived"] != true && r["fork"] != true)
            .filter_map(|r| r["full_name"].as_str().map(str::to_owned))
            .collect())
    }

    /// Issues and PRs updated at or after `since`, oldest update first.
    pub async fn issues_since(
        &self,
        repo: &str,
        since: Option<&str>,
        max: usize,
    ) -> Result<Vec<Value>> {
        let since = since.map_or(String::new(), |s| format!("&since={s}"));
        self.list(
            &format!("/repos/{repo}/issues?state=all&sort=updated&direction=asc{since}"),
            max,
        )
        .await
    }

    /// Changed file paths of a pull request. The patch text in the response is dropped here.
    pub async fn pr_files(&self, repo: &str, number: u64) -> Result<Vec<String>> {
        Ok(self
            .list(&format!("/repos/{repo}/pulls/{number}/files"), 3000)
            .await?
            .iter()
            .filter_map(|f| f["filename"].as_str().map(str::to_owned))
            .collect())
    }

    /// Commits of the default branch at or after `since`, newest first (GitHub's order).
    pub async fn commits_since(
        &self,
        repo: &str,
        since: Option<&str>,
        max: usize,
    ) -> Result<Vec<Value>> {
        let since = since.map_or(String::new(), |s| format!("?since={s}"));
        self.list(&format!("/repos/{repo}/commits{since}"), max)
            .await
    }

    /// Changed file paths of one commit. The patch text in the response is dropped here.
    pub async fn commit_files(&self, repo: &str, sha: &str) -> Result<Vec<String>> {
        Ok(
            self.get(&format!("/repos/{repo}/commits/{sha}")).await?["files"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|f| f["filename"].as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default(),
        )
    }
}

/// `Retry-After`, else seconds until `X-RateLimit-Reset`, else a short backoff.
fn wait_for(h: &reqwest::header::HeaderMap, attempt: u32) -> Duration {
    let num = |k: &str| {
        h.get(k)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
    };
    if let Some(s) = num("retry-after") {
        return Duration::from_secs(s);
    }
    if let Some(reset) = num("x-ratelimit-reset") {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        return Duration::from_secs(reset.saturating_sub(now) + 1);
    }
    Duration::from_secs(u64::from(attempt) * 5)
}
