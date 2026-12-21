//! Pure rules for the Notion collector: which pages to skip, how blocks become text, which
//! time a page gets, and how the project map is read. No I/O here.

use std::collections::{HashMap, HashSet};

pub use common::secret::secret_body;
pub use common::time::parse_time;
use serde_json::Value;

/// One configured project root: every page under `root_id` belongs to `project`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectRoot {
    pub project: String,
    pub root_id: String,
}

/// `NOTION_PROJECTS=expo:<page id or url>,gwangtalfae:<...>`. A URL is accepted; the page id
/// is its trailing 32 hex characters.
pub fn parse_projects(raw: &str) -> Result<Vec<ProjectRoot>, String> {
    let mut out = Vec::new();
    for entry in raw.split(',').map(str::trim).filter(|e| !e.is_empty()) {
        let (project, page) = entry
            .split_once(':')
            .ok_or_else(|| format!("NOTION_PROJECTS entry {entry:?} needs <project>:<page id>"))?;
        let project = project.trim();
        if project.is_empty() {
            return Err(format!(
                "NOTION_PROJECTS entry {entry:?} has no project name"
            ));
        }
        let root_id = page_id(page.trim())
            .ok_or_else(|| format!("NOTION_PROJECTS entry for {project:?} has no page id"))?;
        out.push(ProjectRoot {
            project: project.to_owned(),
            root_id,
        });
    }
    Ok(out)
}

/// Without `NOTION_PROJECTS`: every titled page or database with no titled ancestor is a root,
/// and its title is the project. Blocks between pages have no title, so they do not count.
fn has_titled_ancestor(id: &str, nodes: &HashMap<String, Node>) -> bool {
    let mut seen = HashSet::from([id.to_owned()]);
    let mut cur = nodes.get(id).and_then(|n| n.parent.clone());
    while let Some(p) = cur {
        if !seen.insert(p.clone()) {
            return false;
        }
        match nodes.get(&p) {
            Some(n) if !n.title.trim().is_empty() => return true,
            Some(n) => cur = n.parent.clone(),
            None => return false,
        }
    }
    false
}

pub fn auto_roots(nodes: &HashMap<String, Node>) -> Vec<ProjectRoot> {
    let mut out: Vec<ProjectRoot> = nodes
        .iter()
        .filter(|(id, n)| !n.title.trim().is_empty() && !has_titled_ancestor(id, nodes))
        .map(|(id, n)| ProjectRoot {
            project: n.title.trim().to_owned(),
            root_id: id.clone(),
        })
        .collect();
    out.sort_by(|a, b| a.root_id.cmp(&b.root_id));
    out
}

/// The dashed page id from a bare id or a Notion URL (last 32 hex characters).
fn page_id(s: &str) -> Option<String> {
    let s = s.split(['?', '#']).next().unwrap_or("");
    let hex: String = s.chars().filter(char::is_ascii_hexdigit).collect();
    let tail = hex.get(hex.len().checked_sub(32)?..)?.to_ascii_lowercase();
    Some(format!(
        "{}-{}-{}-{}-{}",
        &tail[0..8],
        &tail[8..12],
        &tail[12..16],
        &tail[16..20],
        &tail[20..32]
    ))
}

const TITLE_WORDS: &[&str] = &[
    "secret",
    ".env",
    "account",
    "password",
    "passwd",
    "token",
    "credential",
    "google-services",
    "bastion",
    "계정",
    "접속",
    "비밀번호",
    "시크릿",
    "인증키",
];
/// Matched only as whole words, because they appear inside ordinary words.
const TITLE_TOKENS: &[&str] = &["env", "key", "keys", "pem"];

/// Why a page title marks the page (and its subtree) as secret, if it does.
pub fn secret_title(title: &str) -> Option<&'static str> {
    let lower = title.to_lowercase();
    if let Some(w) = TITLE_WORDS.iter().find(|w| lower.contains(**w)) {
        return Some(w);
    }
    lower
        .split(|c: char| !c.is_alphanumeric())
        .find_map(|t| TITLE_TOKENS.iter().find(|w| **w == t).copied())
}

/// Plain text of a rich-text array.
pub fn rich_text(v: &Value) -> String {
    v.as_array()
        .map(|a| a.iter().filter_map(|x| x["plain_text"].as_str()).collect())
        .unwrap_or_default()
}

/// One block as one Markdown line, without its children. `None` drops the block.
/// Files, images and other uploads are never fetched; they become a placeholder.
pub fn block_line(block: &Value) -> Option<String> {
    let kind = block["type"].as_str()?;
    let body = &block[kind];
    let text = rich_text(&body["rich_text"]);
    Some(match kind {
        "paragraph" => text,
        "heading_1" => format!("# {text}"),
        "heading_2" => format!("## {text}"),
        "heading_3" => format!("### {text}"),
        "bulleted_list_item" | "toggle" => format!("- {text}"),
        "numbered_list_item" => format!("1. {text}"),
        "to_do" => {
            let mark = if body["checked"].as_bool() == Some(true) {
                "x"
            } else {
                " "
            };
            format!("- [{mark}] {text}")
        }
        "quote" | "callout" => format!("> {text}"),
        "code" => format!("```\n{text}\n```"),
        "divider" => "---".to_owned(),
        "table_row" => body["cells"]
            .as_array()
            .map(|cells| cells.iter().map(rich_text).collect::<Vec<_>>().join(" | "))
            .map(|row| format!("| {row} |"))?,
        "child_page" => format!("[하위 페이지: {}]", body["title"].as_str().unwrap_or("")),
        "child_database" => format!("[하위 DB: {}]", body["title"].as_str().unwrap_or("")),
        "image" | "file" | "pdf" | "video" | "audio" => {
            format!("[첨부 파일: {}]", file_name(block).unwrap_or_default())
        }
        "bookmark" | "embed" | "link_preview" => body["url"].as_str().unwrap_or("").to_owned(),
        _ => return None,
    })
}

/// A file block that Notion hosts (uploaded, not an external link): its id, name and a
/// short-lived download URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotionFile {
    pub block_id: String,
    pub kind: String,
    pub name: String,
    pub url: String,
}

/// The uploaded file of a file-like block. External links are not files we may fetch.
pub fn notion_file(block: &Value) -> Option<NotionFile> {
    let kind = block["type"].as_str()?;
    if !matches!(kind, "image" | "file" | "pdf" | "video" | "audio") {
        return None;
    }
    let body = &block[kind];
    if body["type"] != "file" {
        return None;
    }
    Some(NotionFile {
        block_id: block["id"].as_str()?.to_owned(),
        kind: kind.to_owned(),
        name: file_name(block)?,
        url: body["file"]["url"].as_str()?.to_owned(),
    })
}

/// The name a file block shows: its `name`, else the last URL path segment.
fn file_name(block: &Value) -> Option<String> {
    let kind = block["type"].as_str()?;
    let body = &block[kind];
    if let Some(n) = body["name"].as_str().filter(|n| !n.is_empty()) {
        return Some(n.to_owned());
    }
    let url = body["file"]["url"]
        .as_str()
        .or(body["external"]["url"].as_str())?;
    let path = url.split(['?', '#']).next()?;
    path.rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// What to do with an uploaded file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileAction {
    /// Download and keep the file (`data/attachments/`). Images are not masked.
    KeepImage,
    /// Download, check for secrets, mask, store the text.
    ReadText,
    /// Record only the file name.
    NameOnly(&'static str),
}

const IMAGE_EXT: &[&str] = &["png", "jpg", "jpeg", "gif", "webp", "heic"];
const TEXT_EXT: &[&str] = &["txt", "md", "csv"];
/// Config and key files: the usual home of secrets. Never downloaded.
const KEY_EXT: &[&str] = &[
    "json",
    "pem",
    "p12",
    "pfx",
    "key",
    "env",
    "properties",
    "yml",
    "yaml",
    "jks",
    "keystore",
    "crt",
    "cer",
    "der",
    "plist",
    "p8",
    "mobileprovision",
    "ppk",
];

pub fn file_action(file: &NotionFile) -> FileAction {
    let lower = file.name.to_lowercase();
    let ext = lower.rsplit_once('.').map_or("", |(_, e)| e);
    if secret_title(&file.name).is_some() || KEY_EXT.contains(&ext) || lower.starts_with(".env") {
        FileAction::NameOnly("key or config file")
    } else if file.kind == "image" || IMAGE_EXT.contains(&ext) {
        FileAction::KeepImage
    } else if TEXT_EXT.contains(&ext) {
        FileAction::ReadText
    } else {
        FileAction::NameOnly("unsupported type")
    }
}

/// A page's title from its `properties` (the one property of type `title`).
pub fn page_title(page: &Value) -> String {
    page["properties"]
        .as_object()
        .and_then(|props| props.values().find(|p| p["type"] == "title"))
        .map(|p| rich_text(&p["title"]))
        .unwrap_or_default()
}

/// Meeting time: the first `date` property when set, else the page's creation time.
/// Unix seconds, UTC.
pub fn page_ts(page: &Value) -> Option<i64> {
    let date = page["properties"].as_object().and_then(|props| {
        props
            .values()
            .filter(|p| p["type"] == "date")
            .find_map(|p| p["date"]["start"].as_str())
    });
    match date {
        Some(d) => parse_time(d),
        None => parse_time(page["created_time"].as_str()?),
    }
}

/// What the search result says about one page, database or block: its parent and title.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    pub parent: Option<String>,
    pub title: String,
}

/// Where a page belongs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    /// Under the configured root with this index; collect it.
    Project(usize),
    /// The page or an ancestor has a secret title; skip it and everything under it.
    Secret { reason: &'static str, title: String },
    /// Not under any configured root (or the chain could not be followed).
    Outside,
}

/// Walks up from `id` until a root. The first secret title on the way wins, so a secret page
/// hides its whole subtree.
pub fn classify(id: &str, nodes: &HashMap<String, Node>, roots: &[ProjectRoot]) -> Place {
    let mut cur = id.to_owned();
    let mut seen = HashSet::new();
    while seen.insert(cur.clone()) {
        let Some(node) = nodes.get(&cur) else {
            return Place::Outside;
        };
        if let Some(reason) = secret_title(&node.title) {
            return Place::Secret {
                reason,
                title: node.title.clone(),
            };
        }
        if let Some(i) = roots.iter().position(|r| r.root_id == cur) {
            return Place::Project(i);
        }
        match &node.parent {
            Some(p) => cur = p.clone(),
            None => return Place::Outside,
        }
    }
    Place::Outside
}

/// The parent id of a search result or block, if it is a page, database or block.
pub fn parent_id(obj: &Value) -> Option<String> {
    let p = &obj["parent"];
    let kind = p["type"].as_str()?;
    p[kind].as_str().map(str::to_owned)
}

/// Database-row properties other than the title, as `- name: value` lines.
pub fn property_lines(page: &Value) -> Vec<String> {
    let Some(props) = page["properties"].as_object() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (name, p) in props {
        let v = &p[p["type"].as_str().unwrap_or("")];
        let value = match p["type"].as_str().unwrap_or("") {
            "rich_text" => rich_text(v),
            "select" | "status" => v["name"].as_str().unwrap_or("").to_owned(),
            "multi_select" => v
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x["name"].as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default(),
            "date" => v["start"].as_str().unwrap_or("").to_owned(),
            "people" => v
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x["name"].as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default(),
            "number" => v.as_f64().map(|n| n.to_string()).unwrap_or_default(),
            "checkbox" => v
                .as_bool()
                .map(|b| if b { "예" } else { "아니오" }.to_owned())
                .unwrap_or_default(),
            "url" => v.as_str().unwrap_or("").to_owned(),
            _ => String::new(),
        };
        if !value.is_empty() {
            out.push(format!("- {name}: {value}"));
        }
    }
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_roots_are_tops_with_titles() {
        let n = |parent: Option<&str>, title: &str| Node {
            parent: parent.map(str::to_owned),
            title: title.to_owned(),
        };
        let nodes: HashMap<String, Node> = [
            ("a".to_owned(), n(None, " 박람회 ")),
            ("b".to_owned(), n(Some("a"), "회의록")),
            ("c".to_owned(), n(Some("hidden"), "광산")),
            ("d".to_owned(), n(None, "")),
            // A page under an untitled block at the top is still a root.
            ("e".to_owned(), n(Some("d"), "러시")),
        ]
        .into_iter()
        .collect();
        let r = auto_roots(&nodes);
        let got: Vec<_> = r
            .iter()
            .map(|r| (r.root_id.as_str(), r.project.as_str()))
            .collect();
        assert_eq!(got, [("a", "박람회"), ("c", "광산"), ("e", "러시")]);
    }
    use serde_json::json;

    #[test]
    fn projects_accept_ids_and_urls() {
        let got = parse_projects(
            "expo:https://www.notion.so/x-1a2b3c4d5e6f7a8b9c0d1e2f3a4b5c6d?pvs=4, cookie: 11112222333344445555666677778888",
        )
        .unwrap();
        assert_eq!(got[0].project, "expo");
        assert_eq!(got[0].root_id, "1a2b3c4d-5e6f-7a8b-9c0d-1e2f3a4b5c6d");
        assert_eq!(got[1].root_id, "11112222-3333-4444-5555-666677778888");
        assert!(parse_projects("").unwrap().is_empty());
        assert!(parse_projects("expo").is_err());
        assert!(parse_projects(":1111222233334444555566667777888a").is_err());
        assert!(parse_projects("expo:abc").is_err());
    }

    #[test]
    fn secret_titles_are_caught_and_plain_titles_pass() {
        for t in [
            "Secret",
            "secret",
            ".env",
            "env",
            "AWS 계정 접속",
            "학교 서버 계정",
            "bastion 접속",
            "Grafana 접속 주소",
            "google-services.json",
            "Hosting.kr Account",
            "API Key",
        ] {
            assert!(secret_title(t).is_some(), "{t}");
        }
        for t in [
            "API 명세서",
            "회의록",
            "개발 환경 설정",
            "Keyboard 단축키",
            "2026-09-28",
            "기획안",
        ] {
            assert_eq!(secret_title(t), None, "{t}");
        }
    }

    #[test]
    fn blocks_become_markdown_lines() {
        let rt = |s: &str| json!([{ "plain_text": s }]);
        let b = |kind: &str, body: Value| {
            let mut v = json!({ "type": kind });
            v[kind] = body;
            v
        };
        assert_eq!(
            block_line(&b("heading_2", json!({"rich_text": rt("안건")}))).unwrap(),
            "## 안건"
        );
        assert_eq!(
            block_line(&b(
                "to_do",
                json!({"rich_text": rt("확인"), "checked": true})
            ))
            .unwrap(),
            "- [x] 확인"
        );
        assert_eq!(
            block_line(&b("table_row", json!({"cells": [rt("a"), rt("b")]}))).unwrap(),
            "| a | b |"
        );
        assert_eq!(
            block_line(&b(
                "file",
                json!({"type": "file", "name": "회의.txt", "file": {"url": "https://s3/x"}})
            ))
            .unwrap(),
            "[첨부 파일: 회의.txt]"
        );
        assert_eq!(block_line(&b("unsupported", json!({}))), None);
    }

    fn node(parent: Option<&str>, title: &str) -> Node {
        Node {
            parent: parent.map(str::to_owned),
            title: title.to_owned(),
        }
    }

    #[test]
    fn classify_follows_parents_and_hides_secret_subtrees() {
        let roots = vec![ProjectRoot {
            project: "expo".into(),
            root_id: "root".into(),
        }];
        let nodes: HashMap<String, Node> = [
            ("top", node(None, "스타트업 동아리")),
            ("root", node(Some("top"), "박람회")),
            ("db", node(Some("root"), "회의록")),
            ("meeting", node(Some("db"), "개선 사항 2")),
            ("secret", node(Some("root"), "AWS 계정 접속")),
            ("under-secret", node(Some("secret"), "메모")),
            ("account", node(Some("top"), "계정")),
            ("loop-a", node(Some("loop-b"), "a")),
            ("loop-b", node(Some("loop-a"), "b")),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect();
        assert_eq!(classify("meeting", &nodes, &roots), Place::Project(0));
        assert_eq!(classify("root", &nodes, &roots), Place::Project(0));
        assert!(matches!(
            classify("under-secret", &nodes, &roots),
            Place::Secret { .. }
        ));
        assert!(matches!(
            classify("account", &nodes, &roots),
            Place::Secret { .. }
        ));
        assert_eq!(classify("top", &nodes, &roots), Place::Outside);
        assert_eq!(classify("missing", &nodes, &roots), Place::Outside);
        assert_eq!(classify("loop-a", &nodes, &roots), Place::Outside);
    }

    #[test]
    fn row_properties_become_lines() {
        let page = json!({"properties": {
            "주제": {"type": "title", "title": [{"plain_text": "x"}]},
            "회의 내용": {"type": "rich_text", "rich_text": [{"plain_text": "UI 개편"}]},
            "상태": {"type": "status", "status": {"name": "완료"}},
            "참석자": {"type": "people", "people": [{"name": "종윤"}, {"name": "박하민"}]},
            "빈 값": {"type": "rich_text", "rich_text": []}
        }});
        assert_eq!(
            property_lines(&page),
            vec![
                "- 상태: 완료",
                "- 참석자: 종윤, 박하민",
                "- 회의 내용: UI 개편"
            ]
        );
        assert_eq!(
            parent_id(&json!({"parent": {"type": "database_id", "database_id": "d1"}})),
            Some("d1".into())
        );
        assert_eq!(
            parent_id(&json!({"parent": {"type": "workspace", "workspace": true}})),
            None
        );
    }

    #[test]
    fn files_are_sorted_by_risk() {
        let file = |kind: &str, name: &str| NotionFile {
            block_id: "b".into(),
            kind: kind.into(),
            name: name.into(),
            url: "u".into(),
        };
        assert_eq!(
            file_action(&file("image", "스크린샷.PNG")),
            FileAction::KeepImage
        );
        assert_eq!(file_action(&file("image", "image")), FileAction::KeepImage);
        assert_eq!(
            file_action(&file("file", "회의록.md")),
            FileAction::ReadText
        );
        for name in [
            "google-services.json",
            "key.p8",
            "app.yml",
            ".env.local",
            "secret.txt",
            "인증키.txt",
        ] {
            assert!(
                matches!(file_action(&file("file", name)), FileAction::NameOnly(_)),
                "{name}"
            );
        }
        assert!(matches!(
            file_action(&file("pdf", "기획서.pdf")),
            FileAction::NameOnly(_)
        ));

        let hosted = json!({"id": "b1", "type": "file", "file": {"type": "file", "name": "a.txt", "file": {"url": "https://s3/a.txt?sig=1"}}});
        assert_eq!(notion_file(&hosted).unwrap().name, "a.txt");
        let unnamed = json!({"id": "b2", "type": "image", "image": {"type": "file", "file": {"url": "https://s3/dir/shot.png?sig=1"}}});
        assert_eq!(notion_file(&unnamed).unwrap().name, "shot.png");
        let external = json!({"id": "b3", "type": "image", "image": {"type": "external", "external": {"url": "https://x/y.png"}}});
        assert_eq!(notion_file(&external), None);
    }

    #[test]
    fn page_time_prefers_the_date_property() {
        let page = json!({
            "created_time": "2026-11-24T05:00:00.000Z",
            "properties": {
                "이름": {"type": "title", "title": [{"plain_text": "개선 사항 2"}]},
                "일자": {"type": "date", "date": {"start": "2026-09-09"}}
            }
        });
        assert_eq!(page_title(&page), "개선 사항 2");
        assert_eq!(page_ts(&page), Some(1_788_879_600)); // 2026-09-09 00:00 KST
        let no_date = json!({"created_time": "2026-11-24T05:00:00.000Z", "properties": {}});
        assert_eq!(page_ts(&no_date), Some(1_795_496_400));
        assert_eq!(parse_time("2026-11-24T14:00:00+09:00"), Some(1_795_496_400));
        assert_eq!(parse_time("2026-11-24"), Some(1_795_496_400 - 14 * 3600));
        assert_eq!(parse_time("junk"), None);
    }
}
