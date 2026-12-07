//! Pure rules for the GitHub collector: repo config, record ids, and the stored text.
//! Diffs are never part of the text; only changed file paths are.

use common::secret::secret_body;
use serde_json::Value;

/// One configured repository and the project it belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoTarget {
    pub project: String,
    /// `owner/name`
    pub repo: String,
}

/// `GITHUB_REPOS=expo:School-of-Company/Expo-Client,cookie:https://github.com/o/r`.
pub fn parse_repos(raw: &str) -> Result<Vec<RepoTarget>, String> {
    let mut out = Vec::new();
    for entry in raw.split(',').map(str::trim).filter(|e| !e.is_empty()) {
        let (project, repo) = entry.split_once(':').ok_or_else(|| {
            format!("GITHUB_REPOS entry {entry:?} needs <project>:<owner>/<repo>")
        })?;
        let project = project.trim();
        let repo = repo
            .trim()
            .trim_start_matches("//")
            .trim_start_matches("https://")
            .trim_start_matches("github.com/")
            .trim_end_matches('/')
            .trim_end_matches(".git");
        let valid = |s: &str| {
            !s.is_empty()
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        };
        match repo.split_once('/') {
            Some((o, n)) if !project.is_empty() && valid(o) && valid(n) => out.push(RepoTarget {
                project: project.to_owned(),
                repo: format!("{o}/{n}"),
            }),
            _ => {
                return Err(format!(
                    "GITHUB_REPOS entry {entry:?} needs <project>:<owner>/<repo>"
                ));
            }
        }
    }
    Ok(out)
}

/// The project of an org repo found without `GITHUB_REPOS`: the first word of its name,
/// lower-cased, after an org-name prefix. `Expo-Client` → `expo`,
/// `school-of-company-team-server` → `team`, `cookie-oven` → `cookie`.
pub fn project_of(name: &str) -> String {
    let n = name.to_ascii_lowercase();
    let n = n.strip_prefix("school-of-company-").unwrap_or(&n);
    n.split(['-', '_', '.'])
        .find(|w| !w.is_empty())
        .unwrap_or(n)
        .to_owned()
}

/// `owner/name#12` for issues and pull requests (they share numbers).
pub fn issue_id(repo: &str, number: u64) -> String {
    format!("{repo}#{number}")
}

/// `owner/name@<sha>` for commits.
pub fn commit_id(repo: &str, sha: &str) -> String {
    format!("{repo}@{sha}")
}

/// The stored text of an issue or pull request. `files` are a PR's changed paths.
/// A body that looks secret is left out; the title and metadata stay as the record.
pub fn issue_text(issue: &Value, files: &[String]) -> String {
    let is_pr = issue.get("pull_request").is_some_and(|p| !p.is_null());
    let kind = if is_pr { "PR" } else { "Issue" };
    let number = issue["number"].as_u64().unwrap_or(0);
    let title = issue["title"].as_str().unwrap_or("");
    let merged = issue["pull_request"]["merged_at"].is_string();
    let state = match (issue["state"].as_str().unwrap_or(""), merged) {
        (_, true) => "merged",
        (s, false) => s,
    };
    let labels: Vec<&str> = issue["labels"]
        .as_array()
        .map(|a| a.iter().filter_map(|l| l["name"].as_str()).collect())
        .unwrap_or_default();
    let mut text = format!("# {kind} #{number} {title}\n- 상태: {state}");
    if !labels.is_empty() {
        text.push_str(&format!("\n- 라벨: {}", labels.join(", ")));
    }
    let body = issue["body"].as_str().unwrap_or("").trim();
    if !body.is_empty() {
        text.push_str("\n\n");
        text.push_str(&safe_body(body));
    }
    push_files(&mut text, files);
    text
}

/// The stored text of a commit: its message and changed paths.
pub fn commit_text(sha: &str, message: &str, files: &[String]) -> String {
    let short = sha.get(..7).unwrap_or(sha);
    let mut text = format!("# 커밋 {short}\n\n{}", safe_body(message.trim()));
    push_files(&mut text, files);
    text
}

fn safe_body(body: &str) -> String {
    match secret_body(body) {
        Some(reason) => format!("[본문 생략: 비밀로 보이는 내용 ({reason})]"),
        None => body.to_owned(),
    }
}

/// At most this many paths per record; big refactors would otherwise flood the text.
pub const MAX_FILES: usize = 200;

fn push_files(text: &mut String, files: &[String]) {
    if files.is_empty() {
        return;
    }
    text.push_str("\n\n변경 파일:");
    for f in files.iter().take(MAX_FILES) {
        text.push_str("\n- ");
        text.push_str(f);
    }
    if files.len() > MAX_FILES {
        text.push_str(&format!("\n- … 외 {}개", files.len() - MAX_FILES));
    }
}

/// Documentation files kept per repository: the root `README*` and Markdown under `docs/`.
/// Code, config and key files never are.
pub fn is_doc_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let root_readme = !lower.contains('/') && lower.starts_with("readme");
    let in_docs = lower.starts_with("docs/") && (lower.ends_with(".md") || lower.ends_with(".mdx"));
    root_readme || in_docs
}

/// Largest doc file stored; bigger ones are generated or pasted dumps.
pub const MAX_DOC_BYTES: u64 = 200 * 1024;
/// Doc files stored per repository.
pub const MAX_DOCS: usize = 300;

/// `owner/name:path` for documentation files.
pub fn doc_id(repo: &str, path: &str) -> String {
    format!("{repo}:{path}")
}

/// The stored text of a doc file. Docs often show `NAME=value` examples, so a flagged line is
/// replaced, not the whole file dropped. A private key spans lines a line check cannot see
/// (only its header is flagged), so a file with one is left out whole: None.
pub fn doc_text(path: &str, content: &str) -> Option<String> {
    let mut lines = Vec::new();
    for line in content.trim().lines() {
        match secret_body(line) {
            Some("private key") => return None,
            Some(reason) => lines.push(format!("[줄 생략: 비밀로 보이는 내용 ({reason})]")),
            None => lines.push(line.to_owned()),
        }
    }
    Some(format!("# 문서 {path}\n\n{}", lines.join("\n")))
}

/// Unix seconds to `YYYY-MM-DDTHH:MM:SSZ`, the form of GitHub's `since` parameter.
pub fn iso_utc(unix: i64) -> String {
    let days = unix.div_euclid(86_400);
    let secs = unix.rem_euclid(86_400);
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        secs / 3600,
        secs % 3600 / 60,
        secs % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn doc_paths_and_secret_docs() {
        for ok in [
            "README.md",
            "readme",
            "README.ko.md",
            "docs/api.md",
            "docs/a/b.mdx",
        ] {
            assert!(is_doc_path(ok), "{ok}");
        }
        for no in [
            "src/README.md",
            "docs/a.json",
            ".env",
            "docs",
            "main.rs",
            "doc/a.md",
        ] {
            assert!(!is_doc_path(no), "{no}");
        }
        assert_eq!(
            doc_text("README.md", " 소개 ").unwrap(),
            "# 문서 README.md\n\n소개"
        );
        let t = doc_text("docs/env.md", "설정\nDB_PASSWORD=hunter2\n끝").unwrap();
        assert!(!t.contains("hunter2") && t.contains("설정") && t.contains("끝"));
        assert!(doc_text("docs/k.md", "-----BEGIN RSA PRIVATE KEY-----\nMIIE").is_none());
    }

    #[test]
    fn projects_from_repo_names() {
        for (name, want) in [
            ("Expo-Client", "expo"),
            ("Gwangju-talent-festival-Server-V2", "gwangju"),
            ("school-of-company-team-server", "team"),
            ("cookie-oven", "cookie"),
            (".github", "github"),
            ("JoyCenter-client", "joycenter"),
        ] {
            assert_eq!(project_of(name), want, "{name}");
        }
    }

    #[test]
    fn repos_accept_names_and_urls() {
        let got = parse_repos(
            "expo:School-of-Company/Expo-Client, cookie:https://github.com/School-of-Company/cookie-oven.git",
        )
        .unwrap();
        assert_eq!(got[0].repo, "School-of-Company/Expo-Client");
        assert_eq!(got[1].project, "cookie");
        assert_eq!(got[1].repo, "School-of-Company/cookie-oven");
        assert!(parse_repos("").unwrap().is_empty());
        for bad in ["expo", "expo:noslash", ":o/r", "expo:o/r/x", "expo:o/r?x"] {
            assert!(parse_repos(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn pr_text_has_state_labels_and_paths_but_no_diff() {
        let pr = json!({
            "number": 7, "title": "로그인 추가", "state": "closed", "body": "카카오만 지원",
            "labels": [{"name": "feature"}],
            "pull_request": {"merged_at": "2026-11-01T00:00:00Z"}
        });
        let text = issue_text(&pr, &["src/a.rs".into(), "src/b.rs".into()]);
        assert_eq!(
            text,
            "# PR #7 로그인 추가\n- 상태: merged\n- 라벨: feature\n\n카카오만 지원\n\n변경 파일:\n- src/a.rs\n- src/b.rs"
        );
        let issue = json!({"number": 3, "title": "버그", "state": "open", "body": null, "pull_request": null});
        assert_eq!(issue_text(&issue, &[]), "# Issue #3 버그\n- 상태: open");
    }

    #[test]
    fn secret_bodies_are_left_out() {
        let issue =
            json!({"number": 1, "title": "설정", "state": "open", "body": "DB_PASSWORD=hunter2"});
        let text = issue_text(&issue, &[]);
        assert!(text.contains("[본문 생략"));
        assert!(!text.contains("hunter2"));
        let c = commit_text("abcdef1234", "fix: SECRET_KEY=abc 제거", &[]);
        assert!(!c.contains("abc 제거"));
    }

    #[test]
    fn commit_text_and_file_cap() {
        let files: Vec<String> = (0..MAX_FILES + 3).map(|i| format!("f{i}")).collect();
        let text = commit_text("abcdef1234", "feat: 수집기\n\n본문", &files);
        assert!(text.starts_with("# 커밋 abcdef1\n\nfeat: 수집기\n\n본문\n\n변경 파일:\n- f0"));
        assert!(text.ends_with("- … 외 3개"));
    }

    #[test]
    fn iso_round_trips_with_parse_time() {
        for t in [
            0,
            1_795_496_400,
            1_700_000_123,
            951_782_400, /* 2000-02-29 */
        ] {
            assert_eq!(common::time::parse_time(&iso_utc(t)), Some(t), "{t}");
        }
        assert_eq!(iso_utc(1_795_496_400), "2026-11-24T05:00:00Z");
    }

    #[test]
    fn ids() {
        assert_eq!(issue_id("o/r", 12), "o/r#12");
        assert_eq!(commit_id("o/r", "abc"), "o/r@abc");
    }
}
