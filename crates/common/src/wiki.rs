//! Reading the generated wiki (`WIKI_DIR`, e.g. `/opt/cookie/wiki`). Readers only; the wiki
//! generator is the one writer.

use std::path::Path;
use std::time::SystemTime;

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

/// A top-level list field, quotes trimmed. Two forms are read:
/// a flow list on the key line (`key: []`, `key: [a, "b"]`, a trailing `# comment` is ignored),
/// or a block list (`key:` then `  - item` or `- item` lines, ending at the first non-blank line
/// that is not an item). Any other inline value gives an empty list.
pub fn list_field<'a>(fm: &'a str, key: &str) -> Vec<&'a str> {
    let mut lines = fm.lines();
    let Some(inline) = lines.find_map(|l| l.strip_prefix(key)?.strip_prefix(':')) else {
        return Vec::new();
    };
    let inline = inline.trim();
    if let Some(flow) = inline.strip_prefix('[') {
        let Some(end) = flow.find(']') else {
            return Vec::new();
        };
        return flow[..end]
            .split(',')
            .map(|item| item.trim().trim_matches(['"', '\'']))
            .filter(|item| !item.is_empty())
            .collect();
    }
    if !inline.is_empty() {
        return Vec::new();
    }
    let mut items = Vec::new();
    for line in lines {
        let trimmed = line.trim_start();
        if trimmed.is_empty() {
            continue;
        }
        let Some(item) = trimmed.strip_prefix("- ") else {
            break;
        };
        let item = item.trim().trim_matches(['"', '\'']);
        if !item.is_empty() {
            items.push(item);
        }
    }
    items
}

/// True for notes every team member may read: `status: active` and `visibility: team`.
pub fn is_team_active(fm: &str) -> bool {
    field(fm, "status") == Some("active") && field(fm, "visibility") == Some("team")
}

/// True for notes every team member may read: `visibility: team` and `status` `active` or `draft`.
pub fn is_team_readable(fm: &str) -> bool {
    field(fm, "visibility") == Some("team")
        && matches!(field(fm, "status"), Some("active" | "draft"))
}

/// True for notes with `status: draft`. Their content is not confirmed yet.
pub fn is_draft(fm: &str) -> bool {
    field(fm, "status") == Some("draft")
}

/// Every `.md` under `<wiki>/notes`, as `(path relative to wiki, text)`.
pub fn read_notes(wiki: &Path) -> Vec<(String, String)> {
    read_notes_dated(wiki)
        .into_iter()
        .map(|(path, text, _)| (path, text))
        .collect()
}

/// Like `read_notes`, plus each note's file modified time (`None` when the OS gives no time).
// shortcut: reads all notes per call; fine for hundreds of notes, index them past ~5k.
pub fn read_notes_dated(wiki: &Path) -> Vec<(String, String, Option<SystemTime>)> {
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
                let modified = std::fs::metadata(&p).and_then(|m| m.modified()).ok();
                out.push((rel, text, modified));
            }
        }
    }
    out
}

/// Formats seconds since the Unix epoch as `YYYY-MM-DD` in KST (UTC+9).
pub fn format_date_kst(secs_since_epoch: u64) -> String {
    // Days since 1970-01-01 in KST, then Howard Hinnant's civil-from-days.
    let days = ((secs_since_epoch + 9 * 3600) / 86_400) as i64;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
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

    #[test]
    fn team_readable_takes_active_and_draft_only() {
        assert!(is_team_readable("status: active\nvisibility: team"));
        assert!(is_team_readable("status: draft\nvisibility: team"));
        assert!(!is_team_readable("status: superseded\nvisibility: team"));
        assert!(!is_team_readable("status: draft\nvisibility: private"));
        assert!(!is_team_readable("visibility: team"));
    }

    #[test]
    fn draft_is_status_draft_only() {
        assert!(is_draft("status: draft\nvisibility: team"));
        assert!(!is_draft("status: active\nvisibility: team"));
        assert!(!is_draft("title: draft"));
    }

    #[test]
    fn list_field_reads_block_items_and_quotes() {
        let fm = "title: \"T\"\ncode_paths:\n  - \"crates/a/\"\n  - 'expo/x.kt'\n- src/b.rs\nstatus: active\n";
        assert_eq!(
            list_field(fm, "code_paths"),
            vec!["crates/a/", "expo/x.kt", "src/b.rs"]
        );
    }

    #[test]
    fn list_field_empty_and_missing() {
        assert!(list_field("code_paths: []\n", "code_paths").is_empty());
        assert!(list_field("title: x\n", "code_paths").is_empty());
        assert!(list_field("code_paths:\nstatus: active\n", "code_paths").is_empty());
        assert!(list_field("code_paths: a.rs\n", "code_paths").is_empty());
    }

    #[test]
    fn list_field_reads_flow_list() {
        assert_eq!(
            list_field("code_paths: [\"crates/a/\", 'b.rs', c.rs]\n", "code_paths"),
            vec!["crates/a/", "b.rs", "c.rs"]
        );
        assert!(list_field("code_paths: []  # 없으면 []\n", "code_paths").is_empty());
        assert!(list_field("code_paths: [a.rs\n", "code_paths").is_empty());
    }

    #[test]
    fn list_field_stops_at_next_key() {
        let fm = "code_paths:\n  - a.rs\n\n  - b.rs\nvisibility: team\n  - not-mine.rs\n";
        assert_eq!(list_field(fm, "code_paths"), vec!["a.rs", "b.rs"]);
        // A key that only starts with the same text is a different key.
        assert!(list_field("code_paths_old:\n  - a.rs\n", "code_paths").is_empty());
    }

    #[test]
    fn date_is_kst_not_utc() {
        assert_eq!(format_date_kst(0), "1970-01-01");
        // 2001-09-08 14:59:59 UTC is still 2001-09-08 in KST; 15:00 UTC is 2001-09-09 KST.
        assert_eq!(format_date_kst(999_961_199), "2001-09-08");
        assert_eq!(format_date_kst(999_961_200), "2001-09-09");
    }

    #[test]
    fn date_handles_leap_day_and_recent_year() {
        // 2024-02-29 00:00 UTC.
        assert_eq!(format_date_kst(1_709_164_800), "2024-02-29");
        // 2026-12-21 09:00 KST, and 2026-12-20 23:59:59 KST.
        assert_eq!(format_date_kst(1_797_811_200), "2026-12-21");
        assert_eq!(format_date_kst(1_797_811_199), "2026-12-21");
        assert_eq!(format_date_kst(1_797_778_799), "2026-12-20");
    }
}
