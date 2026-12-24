//! Change records from the collector side.
//!
//! The collector exports changed messages as JSONL with `collector export --after <seq>`.
//! Each new, edited or deleted message gets a new `seq`.
//!
//! The record shape below is a draft: BE export 형식 초안, BE 와 합의 전.
//! Unknown fields are ignored.
//!
//! Logs and errors never contain `text`. Errors name line numbers and `seq` values only.

use std::collections::HashSet;
use std::io;
use std::path::PathBuf;

use llm_verify::SourceId;
use serde::Deserialize;

/// One changed message from the export.
///
/// BE export 형식 초안, BE 와 합의 전.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ChangeRecord {
    /// Export sequence number. Unique within one export file.
    pub seq: u64,
    /// `<source>:<external_id>`, checked with [`SourceId::parse`].
    pub source_id: String,
    pub channel_id: String,
    pub channel_name: String,
    /// Parent channel for a thread. Threads are grouped under this id.
    pub parent_channel_id: Option<String>,
    pub author_name: String,
    /// Unix time in seconds.
    pub ts: i64,
    /// Message body. Never log or print it.
    pub text: String,
    pub url: String,
    /// Unix time in seconds of the last edit, if any.
    pub edited_at: Option<i64>,
    /// `true` when the message was deleted. Deleted records are not grouped.
    pub deleted: bool,
    /// Upload batch of a Kakao import, if any.
    pub batch_id: Option<String>,
    /// Project of the channel, from `cookie-export`. Missing in older exports.
    #[serde(default)]
    pub project: Option<String>,
}

/// Error while reading change records.
#[derive(Debug, thiserror::Error)]
pub enum InputError {
    /// The export file could not be read.
    #[error("cannot read export file: {0}")]
    Io(#[from] io::Error),
    /// A line is not valid JSON for [`ChangeRecord`], or its `source_id` is invalid.
    /// `line` is 1-based.
    #[error("bad record at line {line}")]
    BadLine { line: usize },
    /// Two records share the same `seq`.
    #[error("duplicate seq {seq}")]
    DuplicateSeq { seq: u64 },
    /// A record in grouping input has an invalid `source_id`. `seq` is the record's `seq`.
    #[error("invalid source_id at seq {seq}")]
    BadSourceId { seq: u64 },
}

/// Gives change records after a sequence number.
pub trait ChangeSource {
    /// Returns records with `seq > after_seq`, sorted by `seq` ascending, at most `limit`.
    fn fetch(&self, after_seq: u64, limit: usize) -> Result<Vec<ChangeRecord>, InputError>;
}

/// Reads a JSONL export file. One record per line. Blank lines are skipped.
#[derive(Debug, Clone)]
pub struct JsonlFileSource {
    path: PathBuf,
}

impl JsonlFileSource {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }
}

impl ChangeSource for JsonlFileSource {
    fn fetch(&self, after_seq: u64, limit: usize) -> Result<Vec<ChangeRecord>, InputError> {
        let text = std::fs::read_to_string(&self.path)?;
        let mut records = parse_jsonl(&text, after_seq)?;
        records.sort_by_key(|r| r.seq);
        Ok(records
            .into_iter()
            .filter(|r| r.seq > after_seq)
            .take(limit)
            .collect())
    }
}

/// Parses the whole export text. Checks every line.
///
/// A leading byte order mark is skipped. A `seq` of 0 is refused, because the export starts at
/// one. `seq` uniqueness is checked only for records after `after_seq`. Records at or below it are
/// never read again, so a repeat there must not block every later run.
fn parse_jsonl(text: &str, after_seq: u64) -> Result<Vec<ChangeRecord>, InputError> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut seen = HashSet::new();
    let mut records = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line_no = index + 1;
        if line.trim().is_empty() {
            continue;
        }
        let record: ChangeRecord =
            serde_json::from_str(line).map_err(|_| InputError::BadLine { line: line_no })?;
        if SourceId::parse(&record.source_id).is_none() || record.seq == 0 {
            return Err(InputError::BadLine { line: line_no });
        }
        if record.seq > after_seq && !seen.insert(record.seq) {
            return Err(InputError::DuplicateSeq { seq: record.seq });
        }
        records.push(record);
    }
    Ok(records)
}

// TODO: Kakao uploads can repeat the same messages under a different `batch_id`.
// Deduplication is not done in step A.

#[cfg(test)]
mod tests {
    use super::*;

    fn line(seq: u64) -> String {
        serde_json::json!({
            "seq": seq,
            "source_id": "discord:100",
            "channel_id": "c1",
            "channel_name": "general",
            "author_name": "a",
            "ts": 1000,
            "text": "hi",
            "url": "https://example.invalid/1",
            "deleted": false,
        })
        .to_string()
    }

    fn write_export(dir: &tempfile::TempDir, lines: &[String]) -> PathBuf {
        let path = dir.path().join("export.jsonl");
        std::fs::write(&path, lines.join("\n")).expect("write test export");
        path
    }

    fn seqs(records: &[ChangeRecord]) -> Vec<u64> {
        records.iter().map(|r| r.seq).collect()
    }

    #[test]
    fn parses_valid_line() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_export(&dir, &[line(1)]);
        let records = JsonlFileSource::new(path).fetch(0, 10).expect("fetch");
        assert_eq!(seqs(&records), vec![1]);
        assert_eq!(records[0].text, "hi");
        assert_eq!(records[0].source_id, "discord:100");
        assert_eq!(records[0].parent_channel_id, None);
        assert_eq!(records[0].edited_at, None);
    }

    #[test]
    fn ignores_unknown_fields() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut value: serde_json::Value = serde_json::from_str(&line(1)).expect("json");
        value["extra"] = serde_json::json!(1);
        let path = write_export(&dir, &[value.to_string()]);
        let records = JsonlFileSource::new(path).fetch(0, 10).expect("fetch");
        assert_eq!(seqs(&records), vec![1]);
    }

    #[test]
    fn bad_json_reports_line_number() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_export(&dir, &[line(1), "{not json".to_owned()]);
        let err = JsonlFileSource::new(path).fetch(0, 10).unwrap_err();
        assert!(matches!(err, InputError::BadLine { line: 2 }));
    }

    #[test]
    fn invalid_source_id_reports_line_number() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut value: serde_json::Value = serde_json::from_str(&line(1)).expect("json");
        value["source_id"] = serde_json::json!("discord");
        let path = write_export(&dir, &[line(1), value.to_string()]);
        let err = JsonlFileSource::new(path).fetch(0, 10).unwrap_err();
        assert!(matches!(err, InputError::BadLine { line: 2 }));
    }

    #[test]
    fn duplicate_seq_is_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_export(&dir, &[line(7), line(7)]);
        let err = JsonlFileSource::new(path).fetch(0, 10).unwrap_err();
        assert!(matches!(err, InputError::DuplicateSeq { seq: 7 }));
    }

    #[test]
    fn after_seq_is_exclusive() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_export(&dir, &[line(1), line(2), line(3), line(4)]);
        let records = JsonlFileSource::new(path).fetch(2, 10).expect("fetch");
        assert_eq!(seqs(&records), vec![3, 4]);
    }

    #[test]
    fn limit_caps_count() {
        let dir = tempfile::tempdir().expect("tempdir");
        let lines: Vec<String> = (1..=5).map(line).collect();
        let path = write_export(&dir, &lines);
        let records = JsonlFileSource::new(path).fetch(0, 2).expect("fetch");
        assert_eq!(seqs(&records), vec![1, 2]);
    }

    #[test]
    fn output_is_sorted_by_seq() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_export(&dir, &[line(3), line(1), line(2)]);
        let records = JsonlFileSource::new(path).fetch(0, 10).expect("fetch");
        assert_eq!(seqs(&records), vec![1, 2, 3]);
    }

    #[test]
    fn blank_lines_are_skipped() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_export(&dir, &[line(1), "   ".to_owned(), line(2)]);
        let records = JsonlFileSource::new(path).fetch(0, 10).expect("fetch");
        assert_eq!(seqs(&records), vec![1, 2]);
    }

    #[test]
    fn repeated_seq_at_or_below_after_seq_is_ignored() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_export(&dir, &[line(1), line(1), line(2)]);
        let records = JsonlFileSource::new(path).fetch(1, 10).expect("fetch");
        assert_eq!(seqs(&records), vec![2]);
    }

    #[test]
    fn repeated_seq_after_after_seq_is_still_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_export(&dir, &[line(1), line(5), line(5)]);
        let err = JsonlFileSource::new(path).fetch(1, 10).unwrap_err();
        assert!(matches!(err, InputError::DuplicateSeq { seq: 5 }));
    }

    #[test]
    fn seq_zero_is_refused_not_dropped() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_export(&dir, &[line(1), line(0)]);
        let err = JsonlFileSource::new(path).fetch(0, 10).unwrap_err();
        assert!(matches!(err, InputError::BadLine { line: 2 }));
    }

    #[test]
    fn byte_order_mark_before_first_line_is_skipped() {
        let dir = tempfile::tempdir().expect("tempdir");
        let text = format!("\u{feff}{}\n{}", line(1), line(2));
        let path = dir.path().join("export.jsonl");
        std::fs::write(&path, text).expect("write test export");
        let records = JsonlFileSource::new(path).fetch(0, 10).expect("fetch");
        assert_eq!(seqs(&records), vec![1, 2]);
    }

    #[test]
    fn missing_file_is_io_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = JsonlFileSource::new(dir.path().join("absent.jsonl"));
        let err = source.fetch(0, 10).unwrap_err();
        assert!(matches!(err, InputError::Io(_)));
    }
}
