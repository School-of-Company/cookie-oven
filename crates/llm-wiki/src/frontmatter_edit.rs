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
            let inline = lines[at]
                .split_once(':')
                .is_some_and(|(_, value)| !value.trim().is_empty());
            let mut end = at + 1;
            if !inline {
                while end < close && (lines[end].starts_with(' ') || lines[end].starts_with('-')) {
                    end += 1;
                }
            }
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
