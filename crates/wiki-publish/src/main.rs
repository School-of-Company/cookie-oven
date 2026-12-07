//! Pushes the wiki's new commits to its GitHub repository. Runs after the wiki generator.
//!
//!   wiki-publish --wiki <dir> [--remote origin] [--branch main]
//!
//! The generator (`llm-wiki`) commits but never pushes; this is the only writer to the remote.
//! Never force-pushes. Prints commit counts only, never wiki content.
//! Env: `WIKI_DEPLOY_KEY` (optional) is the SSH key that may push; nothing else may.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use anyhow::{Context, Result, bail};
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

/// What one run does, from how the local branch and the remote branch differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Plan {
    /// Nothing new locally.
    UpToDate,
    /// The remote has commits the wiki folder lacks and the folder has none of its own.
    /// Someone pushed to the wiki repo directly; nothing is pushed, a person looks.
    RemoteAhead,
    /// Both sides have their own commits. Never force; a person merges.
    Diverged,
    Push,
}

fn plan(remote_exists: bool, ahead: u32, behind: u32) -> Plan {
    match (remote_exists, ahead, behind) {
        (false, 0, _) => Plan::UpToDate,
        (false, _, _) => Plan::Push,
        (true, 0, 0) => Plan::UpToDate,
        (true, 0, _) => Plan::RemoteAhead,
        (true, _, 0) => Plan::Push,
        (true, _, _) => Plan::Diverged,
    }
}

#[derive(Debug, PartialEq)]
struct Args {
    wiki: PathBuf,
    remote: String,
    branch: String,
}

fn parse(args: &[String]) -> Result<Args> {
    let (mut wiki, mut remote, mut branch) = (None, "origin".to_owned(), "main".to_owned());
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let value = it.next().with_context(|| format!("{flag} needs a value"))?;
        match flag.as_str() {
            "--wiki" => wiki = Some(PathBuf::from(value)),
            "--remote" => remote = value.clone(),
            "--branch" => branch = value.clone(),
            other => bail!("unknown argument {other}"),
        }
    }
    let wiki =
        wiki.context("usage: wiki-publish --wiki <dir> [--remote origin] [--branch main]")?;
    // Names go into git arguments; keep them to plain ref characters.
    let plain = |s: &str| {
        !s.is_empty()
            && !s.starts_with('-')
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/'))
    };
    if !plain(&remote) || !plain(&branch) {
        bail!("--remote and --branch must be plain names");
    }
    Ok(Args {
        wiki,
        remote,
        branch,
    })
}

/// Runs git in the wiki folder. With `WIKI_DEPLOY_KEY`, ssh uses only that key.
fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(dir).args(args);
    if let Ok(key) = std::env::var("WIKI_DEPLOY_KEY") {
        cmd.env(
            "GIT_SSH_COMMAND",
            format!("ssh -i {key} -o IdentitiesOnly=yes -o StrictHostKeyChecking=accept-new"),
        );
    }
    let out = cmd.output().context("run git")?;
    if !out.status.success() {
        // git's stderr names refs and hosts, not file contents.
        bail!(
            "git {} failed: {}",
            args.first().unwrap_or(&""),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn count(dir: &Path, range: &str) -> Result<u32> {
    git(dir, &["rev-list", "--count", range])?
        .parse()
        .context("rev-list count")
}

/// One run. `Ok(false)` means nothing went wrong but a person must look (diverged).
fn run(a: &Args) -> Result<bool> {
    // The generator holds this file while it runs; a half-finished run must not be pushed.
    if a.wiki.join(".llm-wiki").join("run.lock").exists() {
        info!("wiki generator is running; skipped, the next run pushes");
        return Ok(true);
    }
    if git(&a.wiki, &["rev-parse", "--is-inside-work-tree"])? != "true" {
        bail!("{} is not a git work tree", a.wiki.display());
    }
    let remote_ref = format!("refs/heads/{}", a.branch);
    let remote_exists =
        !git(&a.wiki, &["ls-remote", "--heads", &a.remote, &remote_ref])?.is_empty();
    let tracking = format!("{}/{}", a.remote, a.branch);
    let (ahead, behind) = if remote_exists {
        git(&a.wiki, &["fetch", "--quiet", &a.remote, &a.branch])?;
        (
            count(&a.wiki, &format!("{tracking}..HEAD"))?,
            count(&a.wiki, &format!("HEAD..{tracking}"))?,
        )
    } else {
        (count(&a.wiki, "HEAD")?, 0)
    };
    match plan(remote_exists, ahead, behind) {
        Plan::UpToDate => info!("up to date"),
        Plan::RemoteAhead => warn!(
            behind,
            "remote has commits the wiki folder lacks; nothing pushed"
        ),
        Plan::Diverged => {
            error!(
                ahead,
                behind, "local and remote diverged; nothing pushed, a person must merge"
            );
            return Ok(false);
        }
        Plan::Push => {
            // No --force: a rejected push stays rejected.
            git(
                &a.wiki,
                &["push", "--quiet", &a.remote, &format!("HEAD:{remote_ref}")],
            )?;
            info!(commits = ahead, "pushed");
        }
    }
    Ok(true)
}

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with_writer(std::io::stderr)
        .init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    match parse(&args).and_then(|a| run(&a)) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(2),
        // Network or auth: the next scheduled run tries again.
        Err(e) => {
            error!("publish failed: {e:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plans() {
        assert_eq!(plan(false, 0, 0), Plan::UpToDate);
        assert_eq!(plan(false, 3, 0), Plan::Push);
        assert_eq!(plan(true, 0, 0), Plan::UpToDate);
        assert_eq!(plan(true, 2, 0), Plan::Push);
        assert_eq!(plan(true, 0, 1), Plan::RemoteAhead);
        assert_eq!(plan(true, 2, 1), Plan::Diverged);
    }

    #[test]
    fn args() {
        let a = |s: &str| s.split_whitespace().map(str::to_owned).collect::<Vec<_>>();
        assert_eq!(
            parse(&a("--wiki /srv/wiki")).unwrap(),
            Args {
                wiki: "/srv/wiki".into(),
                remote: "origin".into(),
                branch: "main".into()
            }
        );
        assert_eq!(
            parse(&a("--wiki w --branch wiki/main")).unwrap().branch,
            "wiki/main"
        );
        assert!(parse(&a("")).is_err());
        assert!(parse(&a("--wiki w --remote --upload-pack=x")).is_err());
        assert!(parse(&a("--wiki w --branch a;b")).is_err());
        assert!(parse(&a("--wiki")).is_err());
    }
}
