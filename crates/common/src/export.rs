//! Read side for the wiki generator: messages in change order (`seq`), as JSONL rows.
//!
//! The JSON shape of `FeedRow` is the contract with the wiki generator. Change it only with a
//! version bump announced on issue #21.

use anyhow::Result;
use rusqlite::{ToSql, params};
use serde::Serialize;

use crate::db::Db;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FeedRow {
    pub seq: i64,
    /// `<source>:<external_id>`; notes cite this and `--ids` looks it up.
    pub source_id: String,
    pub source: String,
    pub channel_id: String,
    pub parent_channel_id: Option<String>,
    pub channel_name: String,
    pub author_name: String,
    /// Unix seconds, UTC.
    pub ts: i64,
    pub edited_at: Option<i64>,
    pub deleted: bool,
    /// Masked body; empty when deleted.
    pub text: String,
    pub url: String,
    pub batch_id: Option<String>,
    /// Project of the channel (the parent channel, for a thread), read at export time.
    pub project: Option<String>,
    pub attachments: Vec<FeedAttachment>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FeedAttachment {
    pub filename: String,
    pub content_type: Option<String>,
    /// Masked text of a non-chat `.txt`/`.csv`. Images are never included as content.
    pub text: Option<String>,
}

/// One row of `Db::project_counts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectCount {
    pub project: Option<String>,
    pub source: String,
    pub records: u64,
    /// Unix seconds of the newest live message.
    pub newest: Option<i64>,
}

/// Optional narrowing for `export_after`. A filtered run needs its own `last_seq`.
#[derive(Debug, Default, Clone)]
pub struct FeedFilter {
    /// Channel id; also matches messages in its threads.
    pub channel: Option<String>,
    pub project: Option<String>,
    /// Unix seconds, inclusive.
    pub since: Option<i64>,
    /// Unix seconds, exclusive.
    pub until: Option<i64>,
}

// A message's project comes from its channel row; a thread uses its parent channel's row.
// KakaoTalk lines live in the Discord channel they were uploaded to.
const FROM: &str = "SELECT m.seq, m.source, m.external_id, m.channel_id, m.parent_channel_id,
                           m.channel_name, m.author_name, m.ts, m.edited_at, m.deleted, m.text,
                           m.url, m.batch_id, c.project
                    FROM messages m
                    LEFT JOIN channels c
                         ON c.source = CASE m.source WHEN 'kakao' THEN 'discord' ELSE m.source END
                         AND c.channel_id = COALESCE(m.parent_channel_id, m.channel_id)";

impl Db {
    /// Up to `limit` rows with `seq > after`, in `seq` order.
    pub fn export_after(&self, after: i64, limit: usize, f: &FeedFilter) -> Result<Vec<FeedRow>> {
        let mut sql = format!("{FROM} WHERE m.seq > ?");
        let mut args: Vec<Box<dyn ToSql>> = vec![Box::new(after)];
        if let Some(c) = &f.channel {
            sql.push_str(" AND (m.channel_id = ? OR m.parent_channel_id = ?)");
            args.push(Box::new(c.clone()));
            args.push(Box::new(c.clone()));
        }
        if let Some(p) = &f.project {
            sql.push_str(" AND c.project = ?");
            args.push(Box::new(p.clone()));
        }
        if let Some(s) = f.since {
            sql.push_str(" AND m.ts >= ?");
            args.push(Box::new(s));
        }
        if let Some(u) = f.until {
            sql.push_str(" AND m.ts < ?");
            args.push(Box::new(u));
        }
        sql.push_str(" ORDER BY m.seq LIMIT ?");
        args.push(Box::new(limit as i64));
        self.feed_rows(
            &sql,
            rusqlite::params_from_iter(args.iter().map(|a| a.as_ref())),
        )
    }

    /// Current state of the given `source_id`s, deleted ones included. Unknown ids are left out.
    pub fn export_ids(&self, source_ids: &[String]) -> Result<Vec<FeedRow>> {
        let sql = format!("{FROM} WHERE m.source = ?1 AND m.external_id = ?2");
        let mut out = Vec::new();
        for id in source_ids {
            let Some((source, external_id)) = id.trim().split_once(':') else {
                continue;
            };
            out.extend(self.feed_rows(&sql, params![source, external_id])?);
        }
        Ok(out)
    }

    /// Live messages whose text holds every word of `query`, best matches first (FTS5 bm25),
    /// at most `limit`. Optional `project` narrows by the channel's project. Words shorter than
    /// 3 characters are checked with LIKE (the trigram index cannot look them up); a query of
    /// only such words is ordered newest first.
    pub fn search_feed(
        &self,
        query: &str,
        project: Option<&str>,
        limit: usize,
    ) -> Result<Vec<FeedRow>> {
        let (phrases, short) = crate::search::split_query(query);
        let mut sql = FROM.to_owned();
        let mut args: Vec<Box<dyn ToSql>> = Vec::new();
        if !phrases.is_empty() {
            sql.push_str(" JOIN messages_fts ON messages_fts.rowid = m.id");
        }
        sql.push_str(" WHERE m.deleted = 0");
        if !phrases.is_empty() {
            sql.push_str(" AND messages_fts MATCH ?");
            args.push(Box::new(phrases.join(" AND ")));
        }
        for word in short {
            sql.push_str(" AND m.text LIKE ? ESCAPE '\\'");
            let escaped = word
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_");
            args.push(Box::new(format!("%{escaped}%")));
        }
        if let Some(p) = project {
            sql.push_str(" AND c.project = ?");
            args.push(Box::new(p.to_owned()));
        }
        sql.push_str(if phrases.is_empty() {
            " ORDER BY m.ts DESC LIMIT ?"
        } else {
            " ORDER BY bm25(messages_fts), m.ts DESC LIMIT ?"
        });
        args.push(Box::new(limit as i64));
        self.feed_rows(
            &sql,
            rusqlite::params_from_iter(args.iter().map(|a| a.as_ref())),
        )
    }

    /// Live messages per project and source.
    pub fn project_counts(&self) -> Result<Vec<ProjectCount>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT project, source, count(*), max(ts) FROM ({FROM} WHERE m.deleted = 0)
             GROUP BY project, source ORDER BY project, source"
        ))?;
        let rows = stmt.query_map([], |r| {
            Ok(ProjectCount {
                project: r.get(0)?,
                source: r.get(1)?,
                records: r.get::<_, i64>(2)? as u64,
                newest: r.get(3)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    fn feed_rows(&self, sql: &str, args: impl rusqlite::Params) -> Result<Vec<FeedRow>> {
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(args, |r| {
            let source: String = r.get(1)?;
            let external_id: String = r.get(2)?;
            Ok(FeedRow {
                seq: r.get(0)?,
                source_id: format!("{source}:{external_id}"),
                source,
                channel_id: r.get(3)?,
                parent_channel_id: r.get(4)?,
                channel_name: r.get(5)?,
                author_name: r.get(6)?,
                ts: r.get(7)?,
                edited_at: r.get(8)?,
                deleted: r.get(9)?,
                text: r.get(10)?,
                url: r.get(11)?,
                batch_id: r.get(12)?,
                project: r.get(13)?,
                attachments: Vec::new(),
            })
        })?;
        let mut rows = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        let mut stmt = self.conn.prepare(
            "SELECT filename, content_type, text FROM attachments
             WHERE source = ?1 AND message_external_id = ?2 ORDER BY id",
        )?;
        for row in rows.iter_mut().filter(|r| !r.deleted) {
            let external_id = &row.source_id[row.source.len() + 1..];
            let found = stmt.query_map(params![row.source, external_id], |r| {
                Ok(FeedAttachment {
                    filename: r.get(0)?,
                    content_type: r.get(1)?,
                    text: r.get(2)?,
                })
            })?;
            row.attachments = found.collect::<rusqlite::Result<_>>()?;
        }
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Attachment, Message};

    fn msg(id: &str, channel: &str, ts: i64) -> Message {
        Message {
            source: "discord".into(),
            channel_id: channel.into(),
            channel_name: "c".into(),
            author_id: "7".into(),
            author_name: "baker".into(),
            ts,
            text: format!("text {id}"),
            url: "u".into(),
            external_id: id.into(),
            edited_at: None,
            batch_id: None,
            parent_channel_id: None,
        }
    }

    fn seqs(rows: &[FeedRow]) -> Vec<(String, i64)> {
        rows.iter().map(|r| (r.source_id.clone(), r.seq)).collect()
    }

    #[test]
    fn seq_moves_on_insert_edit_delete_but_not_on_repeat() {
        let mut db = Db::open_in_memory().unwrap();
        db.upsert_message(&msg("1", "100", 10)).unwrap();
        db.upsert_message(&msg("2", "100", 20)).unwrap();
        db.upsert_message(&msg("1", "100", 10)).unwrap(); // unchanged
        let all = db.export_after(0, 10, &FeedFilter::default()).unwrap();
        assert_eq!(
            seqs(&all),
            vec![("discord:1".into(), 1), ("discord:2".into(), 2)]
        );

        let mut edited = msg("1", "100", 10);
        edited.text = "edited".into();
        db.upsert_message(&edited).unwrap();
        db.mark_deleted("discord", "100", "2").unwrap();
        db.mark_deleted("discord", "100", "2").unwrap(); // already deleted

        let changed = db.export_after(2, 10, &FeedFilter::default()).unwrap();
        assert_eq!(
            seqs(&changed),
            vec![("discord:1".into(), 3), ("discord:2".into(), 4)]
        );
        assert_eq!(changed[0].text, "edited");
        assert!(changed[1].deleted && changed[1].text.is_empty());
    }

    #[test]
    fn pages_by_limit_and_filters_by_channel_thread_and_time() {
        let mut db = Db::open_in_memory().unwrap();
        db.upsert_message(&msg("1", "100", 10)).unwrap();
        db.upsert_message(&Message {
            parent_channel_id: Some("100".into()),
            ..msg("2", "150", 20)
        })
        .unwrap();
        db.upsert_message(&msg("3", "200", 30)).unwrap();

        let page = db.export_after(0, 2, &FeedFilter::default()).unwrap();
        assert_eq!(page.len(), 2);
        let next = db
            .export_after(page[1].seq, 2, &FeedFilter::default())
            .unwrap();
        assert_eq!(seqs(&next), vec![("discord:3".into(), 3)]);

        let in_channel = FeedFilter {
            channel: Some("100".into()),
            ..Default::default()
        };
        let ids: Vec<_> = db.export_after(0, 10, &in_channel).unwrap();
        assert_eq!(
            seqs(&ids),
            vec![("discord:1".into(), 1), ("discord:2".into(), 2)]
        );

        let window = FeedFilter {
            since: Some(20),
            until: Some(30),
            ..Default::default()
        };
        assert_eq!(
            seqs(&db.export_after(0, 10, &window).unwrap()),
            vec![("discord:2".into(), 2)]
        );
    }

    #[test]
    fn channel_delete_leaves_tombstones_that_export_reports() {
        let mut db = Db::open_in_memory().unwrap();
        db.allow_channel("discord", "100", "c", "7", 1, None)
            .unwrap();
        db.upsert_message(&msg("1", "100", 10)).unwrap();
        db.upsert_message(&msg("2", "200", 20)).unwrap();
        db.block_channel("discord", "100").unwrap();
        db.delete_blocked_channel("discord", "100").unwrap();

        let changed = db.export_after(2, 10, &FeedFilter::default()).unwrap();
        assert_eq!(seqs(&changed), vec![("discord:1".into(), 3)]);
        let t = &changed[0];
        assert!(t.deleted && t.text.is_empty() && t.author_name.is_empty());
        // The other channel is untouched.
        assert_eq!(
            db.export_ids(&["discord:2".into()]).unwrap()[0].text,
            "text 2"
        );
    }

    #[test]
    fn project_comes_from_the_channel_and_filters() {
        let mut db = Db::open_in_memory().unwrap();
        db.allow_channel("discord", "100", "c", "7", 1, Some("gwangsan"))
            .unwrap();
        db.allow_channel("discord", "200", "c", "7", 1, None)
            .unwrap();
        db.upsert_message(&msg("1", "100", 10)).unwrap();
        db.upsert_message(&Message {
            parent_channel_id: Some("100".into()),
            ..msg("2", "150", 20)
        })
        .unwrap();
        db.upsert_message(&Message {
            source: "kakao".into(),
            ..msg("9:0", "100", 15)
        })
        .unwrap();
        db.upsert_message(&msg("3", "200", 30)).unwrap();

        let all = db.export_after(0, 10, &FeedFilter::default()).unwrap();
        let projects: Vec<_> = all.iter().map(|r| r.project.as_deref()).collect();
        assert_eq!(
            projects,
            vec![Some("gwangsan"), Some("gwangsan"), Some("gwangsan"), None]
        );

        let only = FeedFilter {
            project: Some("gwangsan".into()),
            ..Default::default()
        };
        assert_eq!(db.export_after(0, 10, &only).unwrap().len(), 3);

        // Re-allowing without a project keeps it; setting one relabels.
        db.block_channel("discord", "100").unwrap();
        db.allow_channel("discord", "100", "c", "7", 2, None)
            .unwrap();
        assert!(
            db.set_channel_project("discord", "200", "gwangtalfae")
                .unwrap()
        );
        assert!(!db.set_channel_project("discord", "999", "x").unwrap());
        let ids = db
            .export_ids(&["discord:1".into(), "discord:3".into()])
            .unwrap();
        assert_eq!(ids[0].project.as_deref(), Some("gwangsan"));
        assert_eq!(ids[1].project.as_deref(), Some("gwangtalfae"));
    }

    #[test]
    fn notion_pages_take_the_project_of_their_notion_root() {
        let mut db = Db::open_in_memory().unwrap();
        db.allow_channel("notion", "root", "박람회", "config", 1, Some("expo"))
            .unwrap();
        db.allow_channel("discord", "root", "same id", "7", 1, Some("other"))
            .unwrap();
        db.upsert_message(&Message {
            source: "notion".into(),
            ..msg("page-1", "root", 10)
        })
        .unwrap();
        let row = &db.export_after(0, 10, &FeedFilter::default()).unwrap()[0];
        assert_eq!(row.source_id, "notion:page-1");
        assert_eq!(row.project.as_deref(), Some("expo"));
    }

    #[test]
    fn ids_lookup_reports_current_state_and_skips_unknown() {
        let mut db = Db::open_in_memory().unwrap();
        db.upsert_message(&msg("1", "100", 10)).unwrap();
        db.upsert_message(&Message {
            source: "kakao".into(),
            ..msg("9:3", "100", 10)
        })
        .unwrap();
        db.mark_deleted("discord", "100", "1").unwrap();
        let rows = db
            .export_ids(&[
                "discord:1".into(),
                "kakao:9:3".into(),
                "discord:404".into(),
                "junk".into(),
            ])
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows[0].deleted);
        assert_eq!(rows[1].source_id, "kakao:9:3");
    }

    #[test]
    fn attachments_ride_along_and_rows_serialize() {
        let mut db = Db::open_in_memory().unwrap();
        db.upsert_message(&msg("1", "100", 10)).unwrap();
        db.insert_attachment(&Attachment {
            source: "discord".into(),
            attachment_id: "a".into(),
            message_external_id: "1".into(),
            filename: "memo.txt".into(),
            content_type: Some("text/plain".into()),
            size: 3,
            local_path: None,
            text: Some("[REDACTED]".into()),
        })
        .unwrap();
        let row = &db.export_after(0, 1, &FeedFilter::default()).unwrap()[0];
        assert_eq!(row.attachments[0].text.as_deref(), Some("[REDACTED]"));
        let json = serde_json::to_string(row).unwrap();
        assert!(json.contains(r#""source_id":"discord:1""#));
        assert!(json.contains(r#""deleted":false"#));
    }
}
