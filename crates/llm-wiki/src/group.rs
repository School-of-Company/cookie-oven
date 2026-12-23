//! Groups change records into conversation batches for one LLM call each.
//!
//! Deleted records are not grouped. They go to [`Batch::deletions`], so the note step can
//! remove their sources. `Batch::max_seq` counts deleted records too.

use std::collections::{BTreeMap, HashSet};

use llm_verify::SourceId;

use crate::input::{ChangeRecord, InputError};

/// Limits for grouping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupConfig {
    /// A gap longer than this (seconds) between two messages starts a new group.
    pub gap_secs: i64,
    /// Maximum messages in one group.
    pub max_messages: usize,
    /// Maximum total characters of message bodies in one group.
    pub max_chars: usize,
}

impl Default for GroupConfig {
    fn default() -> Self {
        Self {
            gap_secs: 1800,
            max_messages: 50,
            max_chars: 12000,
        }
    }
}

/// Key of a conversation: the source and the channel (the parent channel for threads).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct GroupKey {
    pub source: String,
    pub channel_id: String,
}

/// One conversation chunk, ordered by `ts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group {
    pub key: GroupKey,
    pub records: Vec<ChangeRecord>,
}

/// Result of grouping one input set.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Batch {
    pub groups: Vec<Group>,
    /// Sources of deleted messages, ordered by `seq`.
    pub deletions: Vec<SourceId>,
    /// Largest `seq` in the whole input, deleted records included. `None` for empty input.
    pub max_seq: Option<u64>,
}

/// Groups `records` with `config`.
///
/// Returns [`InputError::BadSourceId`] when a record's `source_id` does not parse.
pub fn group(records: &[ChangeRecord], config: &GroupConfig) -> Result<Batch, InputError> {
    let max_seq = records.iter().map(|r| r.seq).max();

    let mut ordered: Vec<&ChangeRecord> = records.iter().collect();
    ordered.sort_by_key(|r| r.seq);

    // Earlier versions of a deleted message are left out too: its text must not reach a model.
    let deleted_ids: HashSet<SourceId> = records
        .iter()
        .filter(|r| r.deleted)
        .filter_map(|r| SourceId::parse(&r.source_id))
        .collect();
    let mut deletions = Vec::new();
    let mut buckets: BTreeMap<GroupKey, Vec<&ChangeRecord>> = BTreeMap::new();
    for record in ordered {
        let id = SourceId::parse(&record.source_id)
            .ok_or(InputError::BadSourceId { seq: record.seq })?;
        if record.deleted {
            deletions.push(id);
            continue;
        }
        if deleted_ids.contains(&id) {
            continue;
        }
        let channel_id = record
            .parent_channel_id
            .as_deref()
            .unwrap_or(&record.channel_id)
            .to_owned();
        let key = GroupKey {
            source: id.source,
            channel_id,
        };
        buckets.entry(key).or_default().push(record);
    }

    let mut groups = Vec::new();
    for (key, mut messages) in buckets {
        messages.sort_by_key(|r| (r.ts, r.seq));
        groups.extend(split_bucket(&key, &messages, config));
    }

    Ok(Batch {
        groups,
        deletions,
        max_seq,
    })
}

/// Splits one key's messages (sorted by time) into groups.
///
/// A single message longer than `max_chars` forms a group alone. It is not cut here.
fn split_bucket(key: &GroupKey, messages: &[&ChangeRecord], config: &GroupConfig) -> Vec<Group> {
    let mut groups: Vec<Group> = Vec::new();
    let mut current: Vec<ChangeRecord> = Vec::new();
    let mut current_chars = 0usize;
    let mut prev_ts: Option<i64> = None;

    for &record in messages {
        let chars = record.text.chars().count();
        let gap_too_big =
            prev_ts.is_some_and(|prev| record.ts.saturating_sub(prev) > config.gap_secs);
        let too_many = current.len() + 1 > config.max_messages;
        let too_long = current_chars + chars > config.max_chars;
        if !current.is_empty() && (gap_too_big || too_many || too_long) {
            groups.push(Group {
                key: key.clone(),
                records: std::mem::take(&mut current),
            });
            current_chars = 0;
        }
        current.push(record.clone());
        current_chars += chars;
        prev_ts = Some(record.ts);
    }

    if !current.is_empty() {
        groups.push(Group {
            key: key.clone(),
            records: current,
        });
    }
    groups
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(seq: u64, source: &str, channel: &str, ts: i64, text: &str) -> ChangeRecord {
        ChangeRecord {
            seq,
            source_id: format!("{source}:{seq}"),
            channel_id: channel.to_owned(),
            channel_name: "general".to_owned(),
            parent_channel_id: None,
            author_name: "a".to_owned(),
            ts,
            text: text.to_owned(),
            url: "https://example.invalid/x".to_owned(),
            edited_at: None,
            deleted: false,
            batch_id: None,
            project: None,
        }
    }

    fn cfg() -> GroupConfig {
        GroupConfig::default()
    }

    fn sizes(batch: &Batch) -> Vec<usize> {
        batch.groups.iter().map(|g| g.records.len()).collect()
    }

    #[test]
    fn empty_input_gives_empty_batch_and_no_max_seq() {
        let batch = group(&[], &cfg()).expect("group");
        assert!(batch.groups.is_empty());
        assert!(batch.deletions.is_empty());
        assert_eq!(batch.max_seq, None);
    }

    #[test]
    fn earlier_version_of_a_deleted_message_is_left_out_of_groups() {
        // The edit and the later deletion of one message are in the same batch. The text of the
        // deleted message must not reach a group.
        let mut edited = rec(1, "discord", "c1", 0, "old text");
        edited.edited_at = Some(5);
        let mut deleted = rec(2, "discord", "c1", 1, "");
        deleted.source_id = edited.source_id.clone();
        deleted.deleted = true;
        let kept = rec(3, "discord", "c1", 2, "other");
        let batch = group(&[edited.clone(), deleted, kept], &cfg()).expect("group");
        let ids: Vec<&str> = batch
            .groups
            .iter()
            .flat_map(|g| g.records.iter())
            .map(|r| r.source_id.as_str())
            .collect();
        assert!(!ids.contains(&edited.source_id.as_str()), "{ids:?}");
        assert_eq!(
            batch.deletions,
            vec![SourceId::parse(&edited.source_id).expect("id")]
        );
    }

    #[test]
    fn splits_when_gap_exceeds_limit() {
        let records = [
            rec(1, "discord", "c1", 0, "a"),
            rec(2, "discord", "c1", 1800, "b"),
            rec(3, "discord", "c1", 3601, "c"),
        ];
        let batch = group(&records, &cfg()).expect("group");
        assert_eq!(sizes(&batch), vec![2, 1]);
    }

    #[test]
    fn gap_equal_to_limit_does_not_split() {
        let records = [
            rec(1, "discord", "c1", 0, "a"),
            rec(2, "discord", "c1", 1800, "b"),
        ];
        let batch = group(&records, &cfg()).expect("group");
        assert_eq!(sizes(&batch), vec![2]);
    }

    #[test]
    fn splits_when_message_count_exceeds_max() {
        let records: Vec<ChangeRecord> = (1..=5)
            .map(|i| rec(i, "discord", "c1", i as i64, "x"))
            .collect();
        let config = GroupConfig {
            max_messages: 2,
            ..cfg()
        };
        let batch = group(&records, &config).expect("group");
        assert_eq!(sizes(&batch), vec![2, 2, 1]);
    }

    #[test]
    fn splits_when_chars_exceed_max() {
        let records = [
            rec(1, "discord", "c1", 0, "abcd"),
            rec(2, "discord", "c1", 1, "efgh"),
            rec(3, "discord", "c1", 2, "ij"),
        ];
        let config = GroupConfig {
            max_chars: 6,
            ..cfg()
        };
        let batch = group(&records, &config).expect("group");
        assert_eq!(sizes(&batch), vec![1, 2]);
    }

    #[test]
    fn counts_chars_not_bytes() {
        let records = [
            rec(1, "discord", "c1", 0, "가나다"),
            rec(2, "discord", "c1", 1, "라마"),
        ];
        let config = GroupConfig {
            max_chars: 5,
            ..cfg()
        };
        let batch = group(&records, &config).expect("group");
        assert_eq!(sizes(&batch), vec![2]);
    }

    #[test]
    fn oversized_single_message_forms_its_own_group() {
        let records = [rec(1, "discord", "c1", 0, "abcdefghij")];
        let config = GroupConfig {
            max_chars: 3,
            ..cfg()
        };
        let batch = group(&records, &config).expect("group");
        assert_eq!(sizes(&batch), vec![1]);
    }

    #[test]
    fn thread_groups_under_parent_channel() {
        let mut thread = rec(2, "discord", "thread-9", 10, "b");
        thread.parent_channel_id = Some("c1".to_owned());
        let records = [rec(1, "discord", "c1", 0, "a"), thread];
        let batch = group(&records, &cfg()).expect("group");
        assert_eq!(batch.groups.len(), 1);
        assert_eq!(batch.groups[0].key.channel_id, "c1");
        assert_eq!(sizes(&batch), vec![2]);
    }

    #[test]
    fn different_sources_stay_apart() {
        let records = [
            rec(1, "discord", "c1", 0, "a"),
            rec(2, "kakao", "c1", 0, "b"),
        ];
        let batch = group(&records, &cfg()).expect("group");
        assert_eq!(sizes(&batch), vec![1, 1]);
        assert_ne!(batch.groups[0].key.source, batch.groups[1].key.source);
    }

    #[test]
    fn different_channels_stay_apart() {
        let records = [
            rec(1, "discord", "c1", 0, "a"),
            rec(2, "discord", "c2", 0, "b"),
        ];
        let batch = group(&records, &cfg()).expect("group");
        assert_eq!(sizes(&batch), vec![1, 1]);
    }

    #[test]
    fn records_sorted_by_ts_within_group() {
        let records = [
            rec(1, "discord", "c1", 50, "late"),
            rec(2, "discord", "c1", 10, "early"),
        ];
        let batch = group(&records, &cfg()).expect("group");
        let texts: Vec<&str> = batch.groups[0]
            .records
            .iter()
            .map(|r| r.text.as_str())
            .collect();
        assert_eq!(texts, vec!["early", "late"]);
    }

    #[test]
    fn deleted_records_are_not_grouped_but_listed() {
        let mut gone = rec(2, "discord", "c1", 5, "x");
        gone.deleted = true;
        let records = [rec(1, "discord", "c1", 0, "a"), gone];
        let batch = group(&records, &cfg()).expect("group");
        assert_eq!(sizes(&batch), vec![1]);
        assert_eq!(batch.deletions.len(), 1);
        assert_eq!(batch.deletions[0].external_id, "2");
    }

    #[test]
    fn max_seq_includes_deleted_records() {
        let mut gone = rec(9, "discord", "c1", 0, "x");
        gone.deleted = true;
        let records = [rec(1, "discord", "c1", 0, "a"), gone];
        let batch = group(&records, &cfg()).expect("group");
        assert_eq!(batch.max_seq, Some(9));
    }

    #[test]
    fn max_seq_is_none_for_empty_input_only() {
        let batch = group(&[rec(4, "discord", "c1", 0, "a")], &cfg()).expect("group");
        assert_eq!(batch.max_seq, Some(4));
    }

    #[test]
    fn bad_source_id_is_error() {
        let mut bad = rec(3, "discord", "c1", 0, "a");
        bad.source_id = "nocolon".to_owned();
        let err = group(&[bad], &cfg()).unwrap_err();
        assert!(matches!(err, InputError::BadSourceId { seq: 3 }));
    }
}
