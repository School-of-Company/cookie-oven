//! SQLite store for collected messages and per-channel collection policy.

use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS messages (
    id           INTEGER PRIMARY KEY,
    source       TEXT NOT NULL,
    channel_id   TEXT NOT NULL,
    channel_name TEXT NOT NULL,
    author_id    TEXT NOT NULL,
    author_name  TEXT NOT NULL,
    ts           INTEGER NOT NULL,
    text         TEXT NOT NULL,
    url          TEXT NOT NULL,
    external_id  TEXT NOT NULL,
    edited_at    INTEGER,
    deleted      INTEGER NOT NULL DEFAULT 0,
    batch_id     TEXT,
    processed_at INTEGER,
    UNIQUE(source, external_id)
);
CREATE TABLE IF NOT EXISTS channels (
    source     TEXT NOT NULL,
    channel_id TEXT NOT NULL,
    name       TEXT NOT NULL,
    status     TEXT NOT NULL CHECK (status IN ('allowed', 'blocked')),
    allowed_by TEXT,
    allowed_at INTEGER,
    cursor     TEXT,
    PRIMARY KEY (source, channel_id)
);
CREATE TABLE IF NOT EXISTS attachments (
    id                  INTEGER PRIMARY KEY,
    source              TEXT NOT NULL,
    attachment_id       TEXT NOT NULL,
    message_external_id TEXT NOT NULL,
    filename            TEXT NOT NULL,
    content_type        TEXT,
    size                INTEGER NOT NULL,
    local_path          TEXT,
    text                TEXT,
    UNIQUE(source, attachment_id)
);
";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub source: String,
    pub channel_id: String,
    pub channel_name: String,
    pub author_id: String,
    pub author_name: String,
    /// Unix seconds, UTC.
    pub ts: i64,
    pub text: String,
    pub url: String,
    pub external_id: String,
    pub edited_at: Option<i64>,
    /// Groups rows that came from one upload (e.g. a KakaoTalk export file).
    pub batch_id: Option<String>,
}

/// A file attached to a message. Images keep a `local_path`; non-chat text keeps masked `text`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    pub source: String,
    pub attachment_id: String,
    pub message_external_id: String,
    pub filename: String,
    pub content_type: Option<String>,
    pub size: i64,
    pub local_path: Option<String>,
    pub text: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpsertOutcome {
    Inserted,
    Updated,
    Unchanged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelStatus {
    Allowed,
    Blocked,
}

impl ChannelStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Allowed => "allowed",
            Self::Blocked => "blocked",
        }
    }
}

pub struct Db {
    conn: Connection,
}

impl Db {
    /// Opens (creating parent directories and schema if needed) the database at `path`.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("create database directory {}", dir.display()))?;
        }
        let conn =
            Connection::open(path).with_context(|| format!("open database {}", path.display()))?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.execute_batch(SCHEMA).context("create schema")?;
        Ok(Self { conn })
    }

    /// Inserts a new message or applies an edit. A deleted message stays deleted.
    pub fn upsert_message(&mut self, m: &Message) -> Result<UpsertOutcome> {
        let tx = self.conn.transaction()?;
        let existing: Option<(String, Option<i64>, bool)> = tx
            .query_row(
                "SELECT text, edited_at, deleted FROM messages WHERE source = ?1 AND external_id = ?2",
                params![m.source, m.external_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;

        let outcome = match existing {
            None => {
                tx.execute(
                    "INSERT INTO messages (source, channel_id, channel_name, author_id, author_name,
                                           ts, text, url, external_id, edited_at, batch_id)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                    params![
                        m.source,
                        m.channel_id,
                        m.channel_name,
                        m.author_id,
                        m.author_name,
                        m.ts,
                        m.text,
                        m.url,
                        m.external_id,
                        m.edited_at,
                        m.batch_id
                    ],
                )?;
                UpsertOutcome::Inserted
            }
            Some((_, _, true)) => UpsertOutcome::Unchanged,
            Some((text, edited_at, false)) if text == m.text && edited_at == m.edited_at => {
                UpsertOutcome::Unchanged
            }
            Some(_) => {
                tx.execute(
                    "UPDATE messages SET text = ?1, edited_at = ?2, processed_at = NULL
                     WHERE source = ?3 AND external_id = ?4",
                    params![m.text, m.edited_at, m.source, m.external_id],
                )?;
                UpsertOutcome::Updated
            }
        };
        tx.commit()?;
        Ok(outcome)
    }

    /// Records an attachment once. Returns false when it was already recorded.
    pub fn insert_attachment(&self, a: &Attachment) -> Result<bool> {
        let n = self.conn.execute(
            "INSERT INTO attachments (source, attachment_id, message_external_id, filename,
                                      content_type, size, local_path, text)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT (source, attachment_id) DO NOTHING",
            params![
                a.source,
                a.attachment_id,
                a.message_external_id,
                a.filename,
                a.content_type,
                a.size,
                a.local_path,
                a.text
            ],
        )?;
        Ok(n == 1)
    }

    /// Clears the body, flags the message as deleted and resets `processed_at` so later
    /// stages see the deletion. An unknown id leaves a tombstone, so a late delivery stays empty.
    pub fn mark_deleted(&self, source: &str, channel_id: &str, external_id: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO messages (source, channel_id, channel_name, author_id, author_name,
                                   ts, text, url, external_id, deleted)
             VALUES (?1, ?2, '', '', '', 0, '', '', ?3, 1)
             ON CONFLICT (source, external_id) DO UPDATE SET
                 text = '', deleted = 1, processed_at = NULL",
            params![source, channel_id, external_id],
        )?;
        Ok(())
    }

    /// Sets a channel's status. `by` is the admin who decided; `at` is unix seconds.
    pub fn set_channel_status(
        &self,
        source: &str,
        channel_id: &str,
        name: &str,
        status: ChannelStatus,
        by: &str,
        at: i64,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO channels (source, channel_id, name, status, allowed_by, allowed_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT (source, channel_id) DO UPDATE SET
                 name = excluded.name, status = excluded.status,
                 allowed_by = excluded.allowed_by, allowed_at = excluded.allowed_at",
            params![source, channel_id, name, status.as_str(), by, at],
        )?;
        Ok(())
    }

    pub fn channel_status(&self, source: &str, channel_id: &str) -> Result<Option<ChannelStatus>> {
        let status: Option<String> = self
            .conn
            .query_row(
                "SELECT status FROM channels WHERE source = ?1 AND channel_id = ?2",
                params![source, channel_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(status.map(|s| match s.as_str() {
            "allowed" => ChannelStatus::Allowed,
            // The CHECK constraint leaves only 'blocked'.
            _ => ChannelStatus::Blocked,
        }))
    }

    /// Non-deleted message count for each allowed channel of `source`, ordered by channel id.
    pub fn allowed_channel_counts(&self, source: &str) -> Result<Vec<(String, u64)>> {
        let mut stmt = self.conn.prepare(
            "SELECT c.channel_id, COUNT(m.id) FROM channels c
             LEFT JOIN messages m
               ON m.source = c.source AND m.channel_id = c.channel_id AND m.deleted = 0
             WHERE c.source = ?1 AND c.status = 'allowed'
             GROUP BY c.channel_id ORDER BY c.channel_id",
        )?;
        let rows = stmt.query_map(params![source], |r| {
            // COUNT is never negative.
            Ok((r.get(0)?, r.get::<_, i64>(1)? as u64))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(id: &str, text: &str) -> Message {
        Message {
            source: "discord".into(),
            channel_id: "100".into(),
            channel_name: "general".into(),
            author_id: "7".into(),
            author_name: "baker".into(),
            ts: 1_700_000_000,
            text: text.into(),
            url: format!("https://discord.com/channels/1/100/{id}"),
            external_id: id.into(),
            edited_at: None,
            batch_id: None,
        }
    }

    fn db_with_allowed_channel() -> Db {
        let db = Db::open_in_memory().unwrap();
        db.set_channel_status("discord", "100", "general", ChannelStatus::Allowed, "7", 1)
            .unwrap();
        db
    }

    fn count(db: &Db) -> u64 {
        db.allowed_channel_counts("discord").unwrap()[0].1
    }

    fn stored(db: &Db, id: &str) -> (String, Option<i64>, bool, Option<i64>) {
        db.conn
            .query_row(
                "SELECT text, edited_at, deleted, processed_at FROM messages WHERE external_id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap()
    }

    #[test]
    fn same_message_twice_is_one_row() {
        let mut db = db_with_allowed_channel();
        assert_eq!(
            db.upsert_message(&msg("1", "hi")).unwrap(),
            UpsertOutcome::Inserted
        );
        assert_eq!(
            db.upsert_message(&msg("1", "hi")).unwrap(),
            UpsertOutcome::Unchanged
        );
        assert_eq!(count(&db), 1);
    }

    #[test]
    fn edit_updates_text_and_clears_processed_at() {
        let mut db = db_with_allowed_channel();
        db.upsert_message(&msg("1", "hi")).unwrap();
        db.conn
            .execute("UPDATE messages SET processed_at = 5", [])
            .unwrap();

        let mut edited = msg("1", "hello");
        edited.edited_at = Some(1_700_000_100);
        assert_eq!(db.upsert_message(&edited).unwrap(), UpsertOutcome::Updated);
        assert_eq!(
            stored(&db, "1"),
            ("hello".into(), Some(1_700_000_100), false, None)
        );
        assert_eq!(count(&db), 1);
    }

    #[test]
    fn delete_clears_text_and_drops_from_count_and_stays_deleted() {
        let mut db = db_with_allowed_channel();
        db.upsert_message(&msg("1", "secret")).unwrap();
        db.upsert_message(&msg("2", "keep")).unwrap();
        db.mark_deleted("discord", "100", "1").unwrap();

        assert_eq!(stored(&db, "1"), (String::new(), None, true, None));
        assert_eq!(count(&db), 1);
        // A late re-delivery must not bring the body back.
        assert_eq!(
            db.upsert_message(&msg("1", "secret")).unwrap(),
            UpsertOutcome::Unchanged
        );
        assert_eq!(stored(&db, "1").0, "");
    }

    #[test]
    fn attachment_is_recorded_once() {
        let db = Db::open_in_memory().unwrap();
        let a = Attachment {
            source: "discord".into(),
            attachment_id: "9".into(),
            message_external_id: "1".into(),
            filename: "a.png".into(),
            content_type: Some("image/png".into()),
            size: 3,
            local_path: Some("data/attachments/1/9_a.png".into()),
            text: None,
        };
        assert!(db.insert_attachment(&a).unwrap());
        assert!(!db.insert_attachment(&a).unwrap());
    }

    #[test]
    fn delete_resets_processed_at() {
        let mut db = db_with_allowed_channel();
        db.upsert_message(&msg("1", "hi")).unwrap();
        db.conn
            .execute("UPDATE messages SET processed_at = 5", [])
            .unwrap();
        db.mark_deleted("discord", "100", "1").unwrap();
        assert_eq!(stored(&db, "1").3, None);
    }

    #[test]
    fn delete_before_message_leaves_tombstone() {
        let mut db = db_with_allowed_channel();
        db.mark_deleted("discord", "100", "9").unwrap();
        assert_eq!(
            db.upsert_message(&msg("9", "late")).unwrap(),
            UpsertOutcome::Unchanged
        );
        assert_eq!(stored(&db, "9").0, "");
        assert_eq!(count(&db), 0);
    }

    #[test]
    fn channel_allow_block_and_counts() {
        let mut db = db_with_allowed_channel();
        assert_eq!(
            db.channel_status("discord", "100").unwrap(),
            Some(ChannelStatus::Allowed)
        );
        assert_eq!(db.channel_status("discord", "999").unwrap(), None);

        db.upsert_message(&msg("1", "hi")).unwrap();
        db.set_channel_status("discord", "200", "empty", ChannelStatus::Allowed, "7", 2)
            .unwrap();
        assert_eq!(
            db.allowed_channel_counts("discord").unwrap(),
            vec![("100".into(), 1), ("200".into(), 0)]
        );

        db.set_channel_status("discord", "100", "general", ChannelStatus::Blocked, "7", 3)
            .unwrap();
        assert_eq!(
            db.channel_status("discord", "100").unwrap(),
            Some(ChannelStatus::Blocked)
        );
        assert_eq!(
            db.allowed_channel_counts("discord").unwrap(),
            vec![("200".into(), 0)]
        );
    }

    #[test]
    fn open_creates_parent_dir_and_reopens() {
        let dir = std::env::temp_dir().join(format!("cookie-db-test-{}", std::process::id()));
        let path = dir.join("nested/cookie.db");
        {
            let mut db = Db::open(&path).unwrap();
            db.upsert_message(&msg("1", "hi")).unwrap();
        }
        let mut db = Db::open(&path).unwrap();
        assert_eq!(
            db.upsert_message(&msg("1", "hi")).unwrap(),
            UpsertOutcome::Unchanged
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
