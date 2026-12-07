//! GitHub collector: every 10 minutes, stores issues, pull requests, default-branch commits and
//! documentation files (root `README*`, `docs/**/*.md`) of the configured repositories.
//! Changed file paths are stored; diffs and code never are.
//!
//!   collector-github          poll every 10 minutes until SIGTERM or Ctrl-C
//!   collector-github --once   one sweep, then exit
//!
//! Env: GITHUB_TOKEN (read-only), DATABASE_PATH, and either GITHUB_REPOS
//! (`project:owner/repo,...`) or, without it, every repo of GITHUB_ORG (default
//! `School-of-Company`) found on each sweep, its project taken from the name (`rules::project_of`).

mod github;
mod rules;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, Result};
use common::time::parse_time;
use common::{Db, Message, UpsertOutcome, mask_sensitive};
use serde_json::Value;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

use github::GitHub;
use rules::RepoTarget;

const SOURCE: &str = "github";
const INTERVAL: Duration = Duration::from_secs(600);
/// Issues listed per repo per sweep; oldest update first, so the next sweep continues.
const MAX_ISSUES: usize = 500;
/// Commits listed per repo per sweep (cheap: 100 per request).
const MAX_COMMITS_LISTED: usize = 5000;
/// Commits fetched in detail (one request each) per repo per sweep; oldest first.
const MAX_COMMITS_DETAILED: usize = 300;

/// Org scanned when `GITHUB_REPOS` is unset.
const DEFAULT_ORG: &str = "School-of-Company";

struct Settings {
    token: String,
    /// Fixed list; empty means every repo of `org`.
    repos: Vec<RepoTarget>,
    org: String,
    db_path: PathBuf,
}

/// Reads settings from env; errors name the key, never a value.
fn settings() -> Result<Settings> {
    let _ = dotenvy::dotenv();
    let get = |k: &str| {
        std::env::var(k)
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
    };
    let token =
        get("GITHUB_TOKEN").context("missing or empty environment variable: GITHUB_TOKEN")?;
    let repos =
        rules::parse_repos(&get("GITHUB_REPOS").unwrap_or_default()).map_err(anyhow::Error::msg)?;
    let db_path = get("DATABASE_PATH")
        .unwrap_or_else(|| "data/cookie.db".to_owned())
        .into();
    let org = get("GITHUB_ORG").unwrap_or_else(|| DEFAULT_ORG.to_owned());
    Ok(Settings {
        token,
        repos,
        org,
        db_path,
    })
}

#[derive(Default, Debug)]
struct Summary {
    stored: usize,
    unchanged: usize,
    failed: usize,
    removed: usize,
}

impl Summary {
    fn count(&mut self, r: Result<UpsertOutcome>, id: &str) {
        match r {
            Ok(UpsertOutcome::Unchanged) => self.unchanged += 1,
            Ok(_) => self.stored += 1,
            Err(e) => {
                warn!(id, error = %e, "store failed");
                self.failed += 1;
            }
        }
    }
}

/// Root `README*` and `docs/**/*.md` of the default branch, one record per file (#73).
/// `doc_shas` (blob sha per stored doc, this process only) avoids refetching unchanged files.
/// A file gone from the tree, or now secret-looking, becomes a tombstone.
async fn sweep_docs(
    api: &GitHub,
    db: &mut Db,
    t: &RepoTarget,
    s: &mut Summary,
    doc_shas: &mut HashMap<String, String>,
) -> Result<()> {
    let Some(files) = api.files(&t.repo).await? else {
        warn!(repo = %t.repo, "file tree truncated; docs skipped this sweep");
        return Ok(());
    };
    let docs = files
        .into_iter()
        .filter(|(path, _, size)| rules::is_doc_path(path) && *size <= rules::MAX_DOC_BYTES)
        .take(rules::MAX_DOCS);
    let mut keep = HashSet::new();
    for (path, sha, _) in docs {
        let id = rules::doc_id(&t.repo, &path);
        if doc_shas.get(&id) == Some(&sha) {
            keep.insert(id);
            s.unchanged += 1;
            continue;
        }
        let content = match api.blob_text(&t.repo, &sha).await {
            Ok(c) => c,
            Err(e) => {
                warn!(id, error = %e, "doc fetch failed");
                keep.insert(id);
                s.failed += 1;
                continue;
            }
        };
        let Some(text) = rules::doc_text(&path, &content) else {
            info!(id, "doc skipped: secret-looking content");
            continue;
        };
        let record = Message {
            source: SOURCE.into(),
            channel_id: t.repo.clone(),
            channel_name: t.repo.clone(),
            author_id: String::new(),
            author_name: String::new(),
            ts: now(),
            text: mask_sensitive(&text),
            url: format!("https://github.com/{}/blob/HEAD/{path}", t.repo),
            external_id: id.clone(),
            // None: an unchanged text then stays Unchanged across restarts.
            edited_at: None,
            batch_id: None,
            parent_channel_id: None,
        };
        s.count(db.upsert_message(&record), &id);
        doc_shas.insert(id.clone(), sha);
        keep.insert(id);
    }
    let prefix = format!("{}:", t.repo);
    let gone: Vec<String> = db
        .live_external_ids(SOURCE)?
        .into_iter()
        .filter(|id| id.starts_with(&prefix) && !keep.contains(id))
        .collect();
    // shortcut: a tombstone is never revived, so a doc deleted and re-added under the same path
    // stays out; give re-added files a new id if that happens often.
    for id in gone {
        db.mark_deleted(SOURCE, &t.repo, &id)?;
        doc_shas.remove(&id);
        s.removed += 1;
    }
    Ok(())
}

async fn sweep_repo(api: &GitHub, db: &mut Db, t: &RepoTarget, s: &mut Summary) -> Result<()> {
    db.allow_channel(
        SOURCE,
        &t.repo,
        &t.repo,
        "GITHUB_REPOS",
        now(),
        Some(&t.project),
    )?;

    // Issues and pull requests changed since the newest one stored.
    let since = db
        .latest_edited_at(SOURCE, &t.repo, &format!("{}#", t.repo))?
        .map(rules::iso_utc);
    for issue in api
        .issues_since(&t.repo, since.as_deref(), MAX_ISSUES)
        .await?
    {
        let Some(number) = issue["number"].as_u64() else {
            continue;
        };
        let id = rules::issue_id(&t.repo, number);
        let edited_at = issue["updated_at"].as_str().and_then(parse_time);
        if db.stored_edited_at(SOURCE, &id)? == Some(edited_at) {
            s.unchanged += 1;
            continue;
        }
        let is_pr = issue.get("pull_request").is_some_and(|p| !p.is_null());
        let files = if is_pr {
            api.pr_files(&t.repo, number).await.unwrap_or_else(|e| {
                warn!(id, error = %e, "pr files fetch failed");
                Vec::new()
            })
        } else {
            Vec::new()
        };
        let record = Message {
            source: SOURCE.into(),
            channel_id: t.repo.clone(),
            channel_name: t.repo.clone(),
            author_id: id_str(&issue["user"]["id"]),
            author_name: issue["user"]["login"].as_str().unwrap_or("").to_owned(),
            ts: issue["created_at"]
                .as_str()
                .and_then(parse_time)
                .unwrap_or(0),
            text: mask_sensitive(&rules::issue_text(&issue, &files)),
            url: issue["html_url"].as_str().unwrap_or("").to_owned(),
            external_id: id.clone(),
            edited_at,
            batch_id: None,
            parent_channel_id: None,
        };
        s.count(db.upsert_message(&record), &id);
    }

    // Default-branch commits since the newest one stored, oldest first.
    let since = db
        .latest_edited_at(SOURCE, &t.repo, &format!("{}@", t.repo))?
        .map(rules::iso_utc);
    let mut commits = api
        .commits_since(&t.repo, since.as_deref(), MAX_COMMITS_LISTED)
        .await?;
    commits.sort_by_key(commit_time);
    let mut detailed = 0;
    for c in &commits {
        let Some(sha) = c["sha"].as_str() else {
            continue;
        };
        let id = rules::commit_id(&t.repo, sha);
        // A commit never changes; stored once is enough.
        if db.stored_edited_at(SOURCE, &id)?.is_some() {
            s.unchanged += 1;
            continue;
        }
        if detailed == MAX_COMMITS_DETAILED {
            break;
        }
        detailed += 1;
        let files = api.commit_files(&t.repo, sha).await.unwrap_or_else(|e| {
            warn!(id, error = %e, "commit files fetch failed");
            Vec::new()
        });
        let message = c["commit"]["message"].as_str().unwrap_or("");
        let author_name = c["author"]["login"]
            .as_str()
            .or(c["commit"]["author"]["name"].as_str())
            .unwrap_or("")
            .to_owned();
        let record = Message {
            source: SOURCE.into(),
            channel_id: t.repo.clone(),
            channel_name: t.repo.clone(),
            author_id: id_str(&c["author"]["id"]),
            author_name,
            ts: c["commit"]["author"]["date"]
                .as_str()
                .and_then(parse_time)
                .unwrap_or(0),
            text: mask_sensitive(&rules::commit_text(sha, message, &files)),
            url: c["html_url"].as_str().unwrap_or("").to_owned(),
            external_id: id.clone(),
            // The cursor for commits: `since` is compared with the committer date.
            edited_at: Some(commit_time(c)),
            batch_id: None,
            parent_channel_id: None,
        };
        s.count(db.upsert_message(&record), &id);
    }
    Ok(())
}

fn commit_time(c: &Value) -> i64 {
    c["commit"]["committer"]["date"]
        .as_str()
        .and_then(parse_time)
        .unwrap_or(0)
}

fn id_str(v: &Value) -> String {
    v.as_u64().map(|n| n.to_string()).unwrap_or_default()
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with_writer(std::io::stderr)
        .init();
    let once = match std::env::args().skip(1).collect::<Vec<_>>().as_slice() {
        [] => false,
        [a] if a == "--once" => true,
        _ => {
            eprintln!("usage: collector-github [--once]");
            return ExitCode::FAILURE;
        }
    };
    let cfg = match settings() {
        Ok(c) => c,
        Err(e) => {
            error!("config error: {e}");
            return ExitCode::FAILURE;
        }
    };
    let api = match GitHub::new(cfg.token) {
        Ok(a) => a,
        Err(e) => {
            error!("http client: {e}");
            return ExitCode::FAILURE;
        }
    };
    let mut doc_shas = HashMap::new();
    let mut db = match Db::open(&cfg.db_path) {
        Ok(db) => db,
        Err(e) => {
            error!(path = %cfg.db_path.display(), "database open failed: {e:#}");
            return ExitCode::FAILURE;
        }
    };
    loop {
        let repos = if cfg.repos.is_empty() {
            match api.org_repos(&cfg.org).await {
                Ok(names) => names
                    .into_iter()
                    .map(|repo| RepoTarget {
                        project: rules::project_of(repo.split('/').nth(1).unwrap_or(&repo)),
                        repo,
                    })
                    .collect(),
                Err(e) => {
                    warn!(org = %cfg.org, "org repo list failed: {e:#}");
                    Vec::new()
                }
            }
        } else {
            cfg.repos.clone()
        };
        info!(repos = repos.len(), "sweep start");
        for t in &repos {
            let mut s = Summary::default();
            match sweep_repo(&api, &mut db, t, &mut s).await {
                Ok(()) => info!(
                    repo = %t.repo,
                    stored = s.stored,
                    unchanged = s.unchanged,
                    failed = s.failed,
                    "repo sweep done"
                ),
                // Network, permissions or rate limits: the next sweep retries.
                Err(e) => warn!(repo = %t.repo, stored = s.stored, "repo sweep failed: {e:#}"),
            }
            let mut d = Summary::default();
            match sweep_docs(&api, &mut db, t, &mut d, &mut doc_shas).await {
                Ok(()) => info!(
                    repo = %t.repo,
                    stored = d.stored,
                    unchanged = d.unchanged,
                    removed = d.removed,
                    failed = d.failed,
                    "docs sweep done"
                ),
                Err(e) => warn!(repo = %t.repo, "docs sweep failed: {e:#}"),
            }
        }
        if once {
            return ExitCode::SUCCESS;
        }
        tokio::select! {
            () = tokio::time::sleep(INTERVAL) => {}
            () = shutdown() => {
                info!("shutdown signal received");
                return ExitCode::SUCCESS;
            }
        }
    }
}

// shortcut: unix only (SIGTERM), like the other collectors.
async fn shutdown() {
    use tokio::signal::unix::{SignalKind, signal};
    match signal(SignalKind::terminate()) {
        Ok(mut term) => {
            tokio::select! {
                _ = term.recv() => {}
                _ = tokio::signal::ctrl_c() => {}
            }
        }
        Err(_) => {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}
