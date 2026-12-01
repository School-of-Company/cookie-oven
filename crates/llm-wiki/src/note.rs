//! Parses a wiki note into its YAML frontmatter and its body.
//!
//! A note starts with a `---` line, has a YAML mapping, and closes with a `---` (or `...`) line.
//! The frontmatter split is written here, because `llm_verify` keeps its helper private.
//! Note text is never copied into an error message.

use serde_yaml_ng::{Mapping, Value};

/// A note split into frontmatter and body.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedNote {
    /// The frontmatter mapping. Empty when the frontmatter has no keys.
    pub frontmatter: Mapping,
    /// Text after the closing delimiter line.
    pub body: String,
}

/// Why a note could not be split into frontmatter and body.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum NoteParseError {
    /// The note does not start with a `---` line.
    #[error("no frontmatter")]
    NoFrontmatter,
    /// The frontmatter has no closing `---` or `...` line.
    #[error("frontmatter is not closed")]
    Unterminated,
    /// The frontmatter is not a YAML mapping.
    #[error("frontmatter is not a YAML mapping")]
    NotMapping,
}

/// Splits a note into frontmatter and body.
///
/// A UTF-8 BOM and CRLF line endings are accepted.
pub fn parse_note(text: &str) -> Result<ParsedNote, NoteParseError> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines = text.split_inclusive('\n');
    match lines.next() {
        Some(first) if first.trim_end() == "---" => {}
        _ => return Err(NoteParseError::NoFrontmatter),
    }
    let yaml_start = text.find('\n').map_or(text.len(), |i| i + 1);
    let mut pos = yaml_start;
    for line in lines {
        pos += line.len();
        if matches!(line.trim_end(), "---" | "...") {
            let yaml = &text[yaml_start..pos - line.len()];
            let frontmatter = parse_mapping(yaml)?;
            return Ok(ParsedNote {
                frontmatter,
                body: text[pos..].to_owned(),
            });
        }
    }
    Err(NoteParseError::Unterminated)
}

fn parse_mapping(yaml: &str) -> Result<Mapping, NoteParseError> {
    if yaml.trim().is_empty() {
        return Ok(Mapping::new());
    }
    match serde_yaml_ng::from_str::<Value>(yaml) {
        Ok(Value::Mapping(map)) => Ok(map),
        Ok(Value::Null) => Ok(Mapping::new()),
        _ => Err(NoteParseError::NotMapping),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(name: &str) -> String {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("testdata")
            .join(name);
        std::fs::read_to_string(path).expect("read testdata sample")
    }

    #[test]
    fn splits_sample_note_into_mapping_and_body() {
        let parsed = parse_note(&sample("2026-11-02-source-id-format.md")).expect("parse");
        assert_eq!(
            parsed.frontmatter.get("type").and_then(Value::as_str),
            Some("decision")
        );
        assert!(parsed.body.starts_with("\n# 위키 노트 출처 ID 형식"));
    }

    #[test]
    fn accepts_bom_and_crlf() {
        let text = "\u{feff}---\r\ntitle: x\r\n---\r\n# 제목\r\n";
        let parsed = parse_note(text).expect("parse");
        assert_eq!(
            parsed.frontmatter.get("title").and_then(Value::as_str),
            Some("x")
        );
        assert_eq!(parsed.body, "# 제목\r\n");
    }

    #[test]
    fn accepts_dots_as_closing_line() {
        let parsed = parse_note("---\ntitle: x\n...\nbody\n").expect("parse");
        assert_eq!(parsed.body, "body\n");
    }

    #[test]
    fn empty_frontmatter_is_empty_mapping() {
        let parsed = parse_note("---\n---\nbody\n").expect("parse");
        assert!(parsed.frontmatter.is_empty());
    }

    #[test]
    fn missing_opening_line_is_an_error() {
        assert_eq!(
            parse_note("# 제목\n---\n"),
            Err(NoteParseError::NoFrontmatter)
        );
        assert_eq!(parse_note(""), Err(NoteParseError::NoFrontmatter));
    }

    #[test]
    fn unclosed_frontmatter_is_an_error() {
        assert_eq!(
            parse_note("---\ntitle: x\nbody\n"),
            Err(NoteParseError::Unterminated)
        );
    }

    #[test]
    fn non_mapping_frontmatter_is_an_error() {
        assert_eq!(
            parse_note("---\n- a\n- b\n---\n"),
            Err(NoteParseError::NotMapping)
        );
        assert_eq!(
            parse_note("---\nsource: [a\n---\n"),
            Err(NoteParseError::NotMapping)
        );
    }
}
