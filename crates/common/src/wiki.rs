//! Reading the generated wiki (`WIKI_DIR`, e.g. `/opt/cookie/wiki`). Readers only; the wiki
//! generator is the one writer.

use std::path::Path;

/// `(frontmatter, body)`; no frontmatter gives `("", text)`.
pub fn split_note(text: &str) -> (&str, &str) {
    text.strip_prefix("---\n")
        .and_then(|rest| rest.split_once("\n---\n"))
        .unwrap_or(("", text))
}

/// A top-level `key: value` frontmatter field, quotes trimmed.
pub fn field<'a>(fm: &'a str, key: &str) -> Option<&'a str> {
    fm.lines()
        .find_map(|l| l.strip_prefix(key)?.strip_prefix(':'))
        .map(|v| v.trim().trim_matches('"'))
}

/// True for notes every team member may read: `status: active` and `visibility: team`.
pub fn is_team_active(fm: &str) -> bool {
    field(fm, "status") == Some("active") && field(fm, "visibility") == Some("team")
}

/// Every `.md` under `<wiki>/notes`, as `(path relative to wiki, text)`.
// shortcut: reads all notes per call; fine for hundreds of notes, index them past ~5k.
pub fn read_notes(wiki: &Path) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut dirs = vec![wiki.join("notes")];
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                dirs.push(p);
            } else if p.extension().is_some_and(|x| x == "md")
                && let Ok(text) = std::fs::read_to_string(&p)
            {
                let rel = p.strip_prefix(wiki).unwrap_or(&p).display().to_string();
                out.push((rel, text));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frontmatter_fields() {
        let (fm, body) =
            split_note("---\ntitle: \"T\"\nstatus: active\nvisibility: team\n---\n# B\n");
        assert_eq!(field(fm, "title"), Some("T"));
        assert!(is_team_active(fm));
        assert_eq!(body, "# B\n");
        assert_eq!(split_note("no fm"), ("", "no fm"));
        assert!(!is_team_active("status: active\nvisibility: private"));
    }
}
