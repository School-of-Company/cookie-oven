//! Notion collector: every 10 minutes, stores changed pages under the configured project roots.
//!
//!   collector-notion                 poll every 10 minutes until SIGTERM or Ctrl-C
//!   collector-notion --once          one sweep, then exit
//!   collector-notion --list-skipped  print what would be skipped and why; writes nothing
//!
//! Env: NOTION_TOKEN, NOTION_PROJECTS (optional `project:<page id or url>,...`; without it every
//! top page the integration sees is a project named by its title), DATABASE_PATH.

mod notion;
mod rules;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, Result};
use common::{Attachment, Db, Message, UpsertOutcome, mask_sensitive};
use serde_json::Value;
use tracing::{debug, error, info, warn};
use tracing_subscriber::EnvFilter;

use notion::Notion;
use rules::{FileAction, Node, NotionFile, Place, ProjectRoot};

const SOURCE: &str = "notion";
const INTERVAL: Duration = Duration::from_secs(600);
// Same limits as Discord attachments.
const MAX_IMAGE_BYTES: usize = 25 * 1024 * 1024;
const MAX_TEXT_BYTES: usize = 20 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Loop,
    Once,
    ListSkipped,
}

struct Settings {
    token: String,
    roots: Vec<ProjectRoot>,
    db_path: PathBuf,
    /// Next to the DB, shared with the Discord collector: `<page id>/<block id>.<ext>`.
    attachments_dir: PathBuf,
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
        get("NOTION_TOKEN").context("missing or empty environment variable: NOTION_TOKEN")?;
    let roots = rules::parse_projects(&get("NOTION_PROJECTS").unwrap_or_default())
        .map_err(anyhow::Error::msg)?;
    let db_path: PathBuf = get("DATABASE_PATH")
        .unwrap_or_else(|| "data/cookie.db".to_owned())
        .into();
    let attachments_dir = db_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("attachments");
    Ok(Settings {
        token,
        roots,
        db_path,
        attachments_dir,
    })
}

/// One search result reduced to what the sweep needs.
struct Item {
    obj: Value,
    is_page: bool,
    gone: bool,
}

#[derive(Default, Debug)]
struct Summary {
    seen: usize,
    stored: usize,
    unchanged: usize,
    skipped_secret: usize,
    removed: usize,
    failed: usize,
    files_kept: usize,
    files_name_only: usize,
}

async fn sweep(
    api: &Notion,
    db: Option<&mut Db>,
    roots: &[ProjectRoot],
    attachments_dir: &Path,
) -> Result<Summary> {
    let found = api.search_all().await?;
    let mut nodes: HashMap<String, Node> = HashMap::new();
    let mut items: HashMap<String, Item> = HashMap::new();
    for obj in found {
        let Some(id) = obj["id"].as_str().map(str::to_owned) else {
            continue;
        };
        let is_page = obj["object"] == "page";
        let title = if is_page {
            rules::page_title(&obj)
        } else {
            rules::rich_text(&obj["title"])
        };
        nodes.insert(
            id.clone(),
            Node {
                parent: rules::parent_id(&obj),
                title,
            },
        );
        let gone = obj["archived"] == true || obj["in_trash"] == true;
        items.insert(id, Item { obj, is_page, gone });
    }
    resolve_block_parents(api, &mut nodes).await;

    let mut s = Summary::default();
    let mut keep: HashSet<String> = HashSet::new();
    let mut user_names: HashMap<String, String> = HashMap::new();
    let list_only = db.is_none();
    let mut db = db;
    let auto;
    let (roots, by) = if roots.is_empty() {
        auto = rules::auto_roots(&nodes);
        info!(roots = auto.len(), "project roots found (NOTION_PROJECTS unset)");
        (auto.as_slice(), "auto")
    } else {
        (roots, "NOTION_PROJECTS")
    };
    if let Some(db) = db.as_deref_mut() {
        for root in roots {
            let name = nodes.get(&root.root_id).map_or("", |n| n.title.as_str());
            if name.is_empty() {
                warn!(root = %root.root_id, project = %root.project, "root page not visible; is it shared with the integration?");
            }
            db.allow_channel(
                SOURCE,
                &root.root_id,
                name,
                by,
                now(),
                Some(&root.project),
            )?;
        }
    }

    for (id, item) in &items {
        if !item.is_page || item.gone {
            continue;
        }
        let root = match rules::classify(id, &nodes, roots) {
            Place::Project(i) => &roots[i],
            Place::Secret { reason, title } => {
                s.skipped_secret += 1;
                if list_only {
                    println!("SKIP title | {title} | {reason} | {id}");
                }
                continue;
            }
            Place::Outside => continue,
        };
        s.seen += 1;
        let page = &item.obj;
        let edited_at = page["last_edited_time"]
            .as_str()
            .and_then(rules::parse_time);
        if let Some(db) = db.as_deref()
            && db.stored_edited_at(SOURCE, id)? == Some(edited_at)
        {
            keep.insert(id.clone());
            s.unchanged += 1;
            continue;
        }
        let (body, files) = match api.page_markdown(id).await {
            Ok(b) => b,
            Err(e) => {
                warn!(page = %id, error = %e, "page body fetch failed");
                // Keep what is stored; the next sweep retries.
                keep.insert(id.clone());
                s.failed += 1;
                continue;
            }
        };
        let title = nodes.get(id).map_or(String::new(), |n| n.title.clone());
        let mut text = format!("# {title}");
        for line in rules::property_lines(page) {
            text.push('\n');
            text.push_str(&line);
        }
        if !body.is_empty() {
            text.push_str("\n\n");
            text.push_str(&body);
        }
        if let Some(reason) = rules::secret_body(&text) {
            s.skipped_secret += 1;
            if list_only {
                println!("SKIP body  | {title} | {reason} | {id}");
            } else {
                info!(page = %id, reason, "page skipped: secret-looking body");
            }
            continue;
        }
        let Some(db) = db.as_deref_mut() else {
            continue;
        };
        let author_id = page["created_by"]["id"].as_str().unwrap_or("").to_owned();
        let author_name = match user_names.get(&author_id) {
            Some(n) => n.clone(),
            None => {
                let n = api.user_name(&author_id).await.unwrap_or_default();
                user_names.insert(author_id.clone(), n.clone());
                n
            }
        };
        let record = Message {
            source: SOURCE.into(),
            channel_id: root.root_id.clone(),
            channel_name: nodes
                .get(&root.root_id)
                .map_or(String::new(), |n| n.title.clone()),
            author_id,
            author_name,
            ts: rules::page_ts(page).unwrap_or(0),
            text: mask_sensitive(&text),
            url: page["url"].as_str().unwrap_or("").to_owned(),
            external_id: id.clone(),
            edited_at,
            batch_id: None,
            parent_channel_id: None,
        };
        match db.upsert_message(&record) {
            Ok(UpsertOutcome::Unchanged) => s.unchanged += 1,
            Ok(_) => s.stored += 1,
            Err(e) => {
                warn!(page = %id, error = %e, "store failed");
                s.failed += 1;
                continue;
            }
        }
        keep.insert(id.clone());
        for f in &files {
            match store_file(api, db, attachments_dir, id, f).await {
                Ok(true) => s.files_kept += 1,
                Ok(false) => s.files_name_only += 1,
                Err(e) => warn!(page = %id, block = %f.block_id, error = %e, "attachment failed"),
            }
        }
    }

    // Stored pages that are no longer collectable: deleted, moved out, or now secret.
    if let Some(db) = db {
        for id in db.live_external_ids(SOURCE)? {
            if keep.contains(&id) {
                continue;
            }
            // Search can lag behind; confirm before removing a page it did not list.
            if !items.contains_key(&id) {
                match api.page(&id).await {
                    Ok(p) if p["archived"] != true && p["in_trash"] != true => continue,
                    Ok(_) => {}
                    Err(e) => {
                        if !e.to_string().contains("HTTP 404") {
                            debug!(page = %id, error = %e, "page check failed; kept");
                            continue;
                        }
                    }
                }
            }
            let paths = db.mark_deleted(SOURCE, "", &id)?;
            remove_files(attachments_dir, &paths);
            s.removed += 1;
            info!(page = %id, "page removed from collection");
        }
    }
    Ok(s)
}

/// Stores one uploaded file of a page. Returns whether content was kept (`false`: name only).
/// A file already recorded is not downloaded again.
async fn store_file(
    api: &Notion,
    db: &mut Db,
    dir: &Path,
    page_id: &str,
    f: &NotionFile,
) -> Result<bool> {
    if db.has_attachment(SOURCE, &f.block_id)? {
        return Ok(true);
    }
    let mut row = Attachment {
        source: SOURCE.into(),
        attachment_id: f.block_id.clone(),
        message_external_id: page_id.to_owned(),
        filename: f.name.clone(),
        content_type: None,
        size: 0,
        local_path: None,
        text: None,
    };
    let kept = match rules::file_action(f) {
        FileAction::KeepImage => {
            let bytes = api.download(&f.url, MAX_IMAGE_BYTES).await?;
            let ext: String = f
                .name
                .rsplit_once('.')
                .map_or("", |(_, e)| e)
                .chars()
                .filter(char::is_ascii_alphanumeric)
                .take(8)
                .collect::<String>()
                .to_lowercase();
            let folder = dir.join(page_id);
            let path = folder.join(if ext.is_empty() {
                f.block_id.clone()
            } else {
                format!("{}.{ext}", f.block_id)
            });
            std::fs::create_dir_all(&folder)?;
            std::fs::write(&path, &bytes)?;
            row.size = bytes.len() as i64;
            row.local_path = Some(path.display().to_string());
            true
        }
        FileAction::ReadText => {
            let bytes = api.download(&f.url, MAX_TEXT_BYTES).await?;
            row.size = bytes.len() as i64;
            let text = String::from_utf8_lossy(&bytes);
            match rules::secret_body(&text) {
                Some(reason) => {
                    info!(page = %page_id, block = %f.block_id, reason, "attachment text not stored: secret-looking");
                    false
                }
                None => {
                    row.text = Some(mask_sensitive(&text));
                    true
                }
            }
        }
        FileAction::NameOnly(reason) => {
            debug!(page = %page_id, block = %f.block_id, reason, "attachment name only");
            false
        }
    };
    db.insert_attachment(&row)?;
    Ok(kept)
}

/// Removes image files of deleted pages, only under `dir`.
fn remove_files(dir: &Path, paths: &[String]) {
    for p in paths.iter().map(Path::new).filter(|p| p.starts_with(dir)) {
        if std::fs::remove_file(p).is_ok()
            && let Some(parent) = p.parent()
        {
            // Removed only once empty; an error means it is not.
            let _ = std::fs::remove_dir(parent);
        }
    }
}

/// Pages inside columns or toggles have a block parent the search does not list. Follow
/// those blocks up to a page or database so `classify` can reach a root.
async fn resolve_block_parents(api: &Notion, nodes: &mut HashMap<String, Node>) {
    for _ in 0..10 {
        let missing: Vec<String> = nodes
            .values()
            .filter_map(|n| n.parent.clone())
            .filter(|p| !nodes.contains_key(p))
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        if missing.is_empty() {
            return;
        }
        for id in missing {
            let parent = match api.block(&id).await {
                Ok(b) => rules::parent_id(&b),
                // Not visible: the chain ends here and the page counts as outside.
                Err(_) => None,
            };
            nodes.insert(
                id,
                Node {
                    parent,
                    title: String::new(),
                },
            );
        }
    }
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn parse_mode(args: &[String]) -> Result<Mode, String> {
    match args {
        [] => Ok(Mode::Loop),
        [a] if a == "--once" => Ok(Mode::Once),
        [a] if a == "--list-skipped" => Ok(Mode::ListSkipped),
        _ => Err("usage: collector-notion [--once | --list-skipped]".to_owned()),
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with_writer(std::io::stderr)
        .init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mode = match parse_mode(&args) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("{e}");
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
    let api = match Notion::new(cfg.token) {
        Ok(a) => a,
        Err(e) => {
            error!("http client: {e}");
            return ExitCode::FAILURE;
        }
    };

    if mode == Mode::ListSkipped {
        return match sweep(&api, None, &cfg.roots, &cfg.attachments_dir).await {
            Ok(s) => {
                println!(
                    "collectable pages: {} | skipped as secret: {}",
                    s.seen, s.skipped_secret
                );
                ExitCode::SUCCESS
            }
            Err(e) => {
                error!("sweep failed: {e:#}");
                ExitCode::FAILURE
            }
        };
    }

    let mut db = match Db::open(&cfg.db_path) {
        Ok(db) => db,
        Err(e) => {
            error!(path = %cfg.db_path.display(), "database open failed: {e:#}");
            return ExitCode::FAILURE;
        }
    };
    loop {
        match sweep(&api, Some(&mut db), &cfg.roots, &cfg.attachments_dir).await {
            Ok(s) => info!(
                seen = s.seen,
                stored = s.stored,
                unchanged = s.unchanged,
                skipped_secret = s.skipped_secret,
                removed = s.removed,
                failed = s.failed,
                files_kept = s.files_kept,
                files_name_only = s.files_name_only,
                "sweep done"
            ),
            // A failed sweep (network, Notion down) is retried at the next interval.
            Err(e) => warn!("sweep failed: {e:#}"),
        }
        if mode == Mode::Once {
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

// shortcut: unix only (SIGTERM), like collector-discord.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes() {
        assert_eq!(parse_mode(&[]), Ok(Mode::Loop));
        assert_eq!(parse_mode(&["--once".into()]), Ok(Mode::Once));
        assert_eq!(
            parse_mode(&["--list-skipped".into()]),
            Ok(Mode::ListSkipped)
        );
        assert!(parse_mode(&["--bogus".into()]).is_err());
    }
}
