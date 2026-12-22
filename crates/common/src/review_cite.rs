//! Wiki notes to cite as related past decisions in a review comment. The review bot that calls
//! this lives outside this repo. `related_decisions` and `render` are pure. `related_decisions_in`
//! only reads the wiki dir. Nothing here writes files or makes a network call.

use std::fmt::Write as _;
use std::path::Path;

use crate::wiki::{field, is_team_active, list_field, read_notes, split_note};

/// One note whose `code_paths` cover a changed file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Citation {
    /// Note path relative to the wiki, e.g. `notes/decision/2026-11-02-x.md`.
    pub path: String,
    /// The frontmatter `title`, or `path` when the note has none.
    pub title: String,
    /// Changed files that a `code_paths` entry covers. Sorted, no repeats.
    pub matched: Vec<String>,
}

/// `related_decisions` over the notes under `wiki` (`<wiki>/notes`). Reads files, writes none.
pub fn related_decisions_in(wiki: &Path, changed: &[&str]) -> Vec<Citation> {
    related_decisions(read_notes(wiki), changed)
}

/// Team-active notes whose `code_paths` cover a changed file, sorted by note path.
///
/// `notes` are `(path, text)` pairs, as `wiki::read_notes` returns them. Only `is_team_active`
/// notes count, so draft, superseded and restricted notes are never cited.
pub fn related_decisions(notes: Vec<(String, String)>, changed: &[&str]) -> Vec<Citation> {
    let mut cites: Vec<Citation> = notes
        .into_iter()
        .filter_map(|(path, text)| {
            let (fm, _) = split_note(&text);
            if !is_team_active(fm) {
                return None;
            }
            let code_paths = list_field(fm, "code_paths");
            let mut matched: Vec<String> = changed
                .iter()
                .filter(|file| code_paths.iter().any(|note| covers(note, file)))
                .map(|file| norm(file).to_owned())
                .collect();
            if matched.is_empty() {
                return None;
            }
            matched.sort();
            matched.dedup();
            let title = field(fm, "title").unwrap_or(&path).to_owned();
            Some(Citation {
                path,
                title,
                matched,
            })
        })
        .collect();
    cites.sort_by(|a, b| a.path.cmp(&b.path));
    cites
}

/// Markdown for the review comment. The text is hedged: a note may not apply to the PR, so the
/// reader is asked to check. Empty input gives an empty string.
pub fn render(cites: &[Citation]) -> String {
    if cites.is_empty() {
        return String::new();
    }
    let mut out = String::from("### 이 PR 과 관련될 수 있는 기존 결정\n\n");
    for c in cites {
        let files: Vec<String> = c.matched.iter().map(|f| format!("`{f}`")).collect();
        let _ = writeln!(
            out,
            "- **{}** (`{}`): 관련 변경 파일 {}. 확인이 필요할 수 있습니다.",
            c.title,
            c.path,
            files.join(", ")
        );
    }
    out
}

/// Drops leading `./` so `./crates/a.rs` and `crates/a.rs` compare equal.
fn norm(path: &str) -> &str {
    path.trim_start_matches("./")
}

/// True when a `code_paths` entry covers a changed file: the same path, or a directory that
/// holds it. `crates/foo` and `crates/foo/` both cover `crates/foo/x.rs`, but not
/// `crates/foobar/x.rs`. An empty entry covers nothing.
fn covers(note: &str, file: &str) -> bool {
    let note = norm(note);
    let file = norm(file);
    let dir = note.trim_end_matches('/');
    if dir.is_empty() {
        return false;
    }
    file == note
        || file
            .strip_prefix(dir)
            .is_some_and(|rest| rest.starts_with('/'))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A note as `(path, text)`. An empty `paths` writes `code_paths: []`.
    fn note(path: &str, status: &str, visibility: &str, paths: &[&str]) -> (String, String) {
        let mut text =
            format!("---\ntitle: \"{path}\"\nstatus: {status}\nvisibility: {visibility}\n");
        if paths.is_empty() {
            text.push_str("code_paths: []\n");
        } else {
            text.push_str("code_paths:\n");
            for p in paths {
                text.push_str(&format!("  - \"{p}\"\n"));
            }
        }
        text.push_str("---\n본문\n");
        (path.to_owned(), text)
    }

    #[test]
    fn restricted_note_is_never_cited() {
        let notes = vec![
            note(
                "notes/decision/restricted.md",
                "active",
                "restricted",
                &["crates/a.rs"],
            ),
            note("notes/decision/team.md", "active", "team", &["crates/a.rs"]),
        ];
        let cites = related_decisions(notes, &["crates/a.rs"]);
        let paths: Vec<&str> = cites.iter().map(|c| c.path.as_str()).collect();
        assert_eq!(paths, vec!["notes/decision/team.md"]);
    }

    #[test]
    fn draft_and_superseded_notes_are_not_cited() {
        let notes = vec![
            note("notes/decision/draft.md", "draft", "team", &["crates/a.rs"]),
            note(
                "notes/decision/old.md",
                "superseded",
                "team",
                &["crates/a.rs"],
            ),
        ];
        assert!(related_decisions(notes, &["crates/a.rs"]).is_empty());
    }

    #[test]
    fn exact_and_directory_paths_match() {
        let notes = vec![
            note(
                "notes/decision/exact.md",
                "active",
                "team",
                &["crates/foo/x.rs"],
            ),
            note("notes/decision/dir.md", "active", "team", &["crates/foo"]),
            note(
                "notes/decision/dir-slash.md",
                "active",
                "team",
                &["crates/bar/"],
            ),
        ];
        let cites = related_decisions(notes, &["crates/foo/x.rs", "crates/bar/y.rs"]);
        let paths: Vec<&str> = cites.iter().map(|c| c.path.as_str()).collect();
        assert_eq!(
            paths,
            vec![
                "notes/decision/dir-slash.md",
                "notes/decision/dir.md",
                "notes/decision/exact.md",
            ]
        );
    }

    #[test]
    fn prefix_must_end_at_a_path_segment() {
        let notes = vec![note(
            "notes/decision/foo.md",
            "active",
            "team",
            &["crates/foo"],
        )];
        assert!(related_decisions(notes, &["crates/foobar/x.rs"]).is_empty());
    }

    #[test]
    fn covers_rules() {
        assert!(covers("crates/foo", "crates/foo"));
        assert!(covers("crates/foo", "crates/foo/x.rs"));
        assert!(covers("crates/foo/", "crates/foo/x.rs"));
        assert!(covers("./crates/foo/", "crates/foo/x/y.rs"));
        assert!(covers("crates/foo/x.rs", "./crates/foo/x.rs"));
        assert!(!covers("crates/foo", "crates/foobar/x.rs"));
        assert!(!covers("crates/foo/", "crates/foo"));
        assert!(!covers("crates/foo/x.rs", "crates/foo/x.rsx"));
        assert!(!covers("", "crates/foo/x.rs"));
        assert!(!covers("./", "crates/foo/x.rs"));
        assert!(!covers("/", "crates/foo/x.rs"));
    }

    #[test]
    fn matched_lists_each_changed_file_once_in_order() {
        let notes = vec![note(
            "notes/decision/a.md",
            "active",
            "team",
            &["crates/a/", "crates/a/x.rs"],
        )];
        let cites = related_decisions(notes, &["crates/a/x.rs", "crates/a/x.rs", "crates/b.rs"]);
        assert_eq!(cites.len(), 1);
        assert_eq!(cites[0].matched, vec!["crates/a/x.rs"]);
    }

    #[test]
    fn no_matching_note_gives_empty_and_render_is_empty() {
        let notes = vec![note(
            "notes/decision/a.md",
            "active",
            "team",
            &["crates/a.rs"],
        )];
        let cites = related_decisions(notes, &["crates/other.rs"]);
        assert!(cites.is_empty());
        assert_eq!(render(&cites), "");
    }

    #[test]
    fn empty_code_paths_are_never_cited() {
        let notes = vec![note("notes/meeting/a.md", "active", "team", &[])];
        assert!(related_decisions(notes, &["crates/a.rs"]).is_empty());
    }

    #[test]
    fn title_falls_back_to_path() {
        let text = "---\nstatus: active\nvisibility: team\ncode_paths:\n  - \"a.rs\"\n---\n";
        let cites = related_decisions(
            vec![("notes/topic/untitled.md".to_owned(), text.to_owned())],
            &["a.rs"],
        );
        assert_eq!(cites[0].title, "notes/topic/untitled.md");
    }

    #[test]
    fn render_is_hedged_and_lists_each_note() {
        let cites = vec![Citation {
            path: "notes/decision/a.md".to_owned(),
            title: "A 결정".to_owned(),
            matched: vec!["crates/a.rs".to_owned(), "crates/a/b.rs".to_owned()],
        }];
        let out = render(&cites);
        assert!(out.starts_with("### 이 PR 과 관련될 수 있는 기존 결정\n\n"));
        assert!(out.contains(
            "- **A 결정** (`notes/decision/a.md`): 관련 변경 파일 `crates/a.rs`, `crates/a/b.rs`. 확인이 필요할 수 있습니다.\n"
        ));
        assert!(!out.contains("위반"));
        assert!(!out.contains("충돌합니다"));
    }
}
