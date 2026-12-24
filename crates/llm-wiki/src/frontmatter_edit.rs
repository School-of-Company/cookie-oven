//! Line-based edits of a note's frontmatter, shared by the deletion and supersession steps.
//!
//! These helpers change single `key: value` lines. They never parse and write the whole YAML
//! again, so every other byte of the note stays as it was.

/// Index of the line that closes the frontmatter, or `None`.
pub(crate) fn closing_index(lines: &[String]) -> Option<usize> {
    lines
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, line)| matches!(line.trim_end(), "---" | "..."))
        .map(|(i, _)| i)
}

/// Index of a top-level `key:` line before `close`. Indented lines are not top-level.
pub(crate) fn top_key_index(lines: &[String], close: usize, key: &str) -> Option<usize> {
    (1..close).find(|&i| {
        lines[i]
            .strip_prefix(key)
            .is_some_and(|rest| rest.starts_with(':'))
    })
}

/// Sets a top-level key to `value`, replacing its line or adding one before the closing line.
/// Returns the new index of the closing line.
pub(crate) fn set_top_key(
    lines: &mut Vec<String>,
    close: usize,
    key: &str,
    value: &str,
    eol: &str,
) -> usize {
    match top_key_index(lines, close, key) {
        Some(at) => {
            let ending = line_ending(&lines[at], eol).to_owned();
            lines[at] = format!("{key}: {value}{ending}");
            close
        }
        None => {
            lines.insert(close, format!("{key}: {value}{eol}"));
            close + 1
        }
    }
}

/// The line ending of `line`, or `fallback` when the line has none.
pub(crate) fn line_ending<'a>(line: &str, fallback: &'a str) -> &'a str {
    if line.ends_with("\r\n") {
        "\r\n"
    } else if line.ends_with('\n') {
        "\n"
    } else {
        fallback
    }
}

pub(crate) fn strip_eol(line: &str) -> &str {
    line.trim_end_matches(['\r', '\n'])
}

/// True when some line after the closing line is `marker`. Trailing spaces are ignored.
pub(crate) fn carries_line(body: &str, marker: &str) -> bool {
    body.lines().any(|line| line.trim_end() == marker)
}

/// Appends `marker` as the last body line, after the closing line `close`. Returns `false` and
/// changes nothing when the body already has the line. Earlier lines are not changed.
pub(crate) fn append_body_line(
    lines: &mut Vec<String>,
    close: usize,
    marker: &str,
    eol: &str,
) -> bool {
    let body_start = close + 1;
    let already = lines[body_start.min(lines.len())..]
        .iter()
        .any(|line| line.trim_end() == marker);
    if already {
        return false;
    }
    if let Some(last) = lines.last_mut().filter(|line| !line.ends_with('\n')) {
        last.push_str(eol);
    }
    if lines.len() > body_start {
        lines.push(eol.to_owned());
    }
    lines.push(format!("{marker}{eol}"));
    true
}

/// Replaces the top-level block of `key` with `block`. A block is the key line plus the lines
/// after it that are indented or start with `-`. An inline value (`key: []`) is one line. When the
/// key is missing, the block is added before the closing line. `block` lines carry no line ending.
/// Returns the new index of the closing line.
pub(crate) fn set_top_block(
    lines: &mut Vec<String>,
    close: usize,
    key: &str,
    block: &[String],
    eol: &str,
) -> usize {
    let new: Vec<String> = block.iter().map(|line| format!("{line}{eol}")).collect();
    match top_key_index(lines, close, key) {
        Some(at) => {
            let end = block_end(lines, at, close);
            let old_len = end - at;
            lines.splice(at..end, new.iter().cloned());
            close + new.len() - old_len
        }
        None => {
            lines.splice(close..close, new.iter().cloned());
            close + new.len()
        }
    }
}

/// One past the last line of the block whose key is on line `at`. Returns `at + 1` when the value
/// is on the key line. A value that is only a YAML comment (`key: # note`) is not a value. Blank
/// and comment lines do not end the block. The block ends at the last indented or `-` line
/// before the next other line, so blank or comment lines after that line stay.
fn block_end(lines: &[String], at: usize, close: usize) -> usize {
    let value = lines[at]
        .split_once(':')
        .map_or("", |(_, value)| value.trim());
    if !value.is_empty() && !value.starts_with('#') {
        return at + 1;
    }
    let mut last = at;
    for (i, line) in lines.iter().enumerate().take(close).skip(at + 1) {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if line.starts_with(' ') || line.starts_with('-') {
            last = i;
        } else {
            break;
        }
    }
    last + 1
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines_of(text: &str) -> Vec<String> {
        text.split_inclusive('\n').map(str::to_owned).collect()
    }

    /// Replaces `action_items` in `text` and returns the result.
    fn replace(text: &str, block: &[&str]) -> String {
        let mut lines = lines_of(text);
        let close = closing_index(&lines).expect("closing line");
        let block: Vec<String> = block.iter().map(|s| (*s).to_owned()).collect();
        set_top_block(&mut lines, close, "action_items", &block, "\n");
        lines.concat()
    }

    #[test]
    fn comment_only_value_is_not_inline() {
        let text = "---\naction_items: # 코드가 쓴다\n  - task: 옛\nvisibility: team\n---\n";
        let out = replace(text, &["action_items: []"]);
        assert_eq!(out, "---\naction_items: []\nvisibility: team\n---\n");
    }

    #[test]
    fn inline_value_is_one_line() {
        let text = "---\naction_items: []\n  - task: x\nvisibility: team\n---\n";
        let out = replace(text, &["action_items: [1]"]);
        assert_eq!(
            out,
            "---\naction_items: [1]\n  - task: x\nvisibility: team\n---\n"
        );
    }

    #[test]
    fn blank_line_inside_block_does_not_end_it() {
        let text = "---\naction_items:\n  - task: a\n\n  - task: b\nvisibility: team\n---\n";
        let out = replace(text, &["action_items: []"]);
        assert_eq!(out, "---\naction_items: []\nvisibility: team\n---\n");
    }

    #[test]
    fn comment_line_inside_block_does_not_end_it() {
        let text = "---\naction_items:\n  # 옛 행\n  - task: a\n# 설명\n  - task: b\nvisibility: team\n---\n";
        let out = replace(text, &["action_items: []"]);
        assert_eq!(out, "---\naction_items: []\nvisibility: team\n---\n");
    }

    #[test]
    fn blank_and_comment_lines_after_the_block_stay() {
        let text = "---\naction_items:\n  - task: a\n\n# 끝\nvisibility: team\n---\n";
        let out = replace(text, &["action_items: []"]);
        assert_eq!(
            out,
            "---\naction_items: []\n\n# 끝\nvisibility: team\n---\n"
        );
    }

    #[test]
    fn missing_key_is_added_before_the_closing_line() {
        let text = "---\nvisibility: team\n---\nbody\n";
        let out = replace(text, &["action_items: []"]);
        assert_eq!(out, "---\nvisibility: team\naction_items: []\n---\nbody\n");
    }
}
