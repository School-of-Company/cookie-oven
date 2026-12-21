//! SQLite store for collected messages and per-channel collection policy.

use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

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
    parent_channel_id TEXT,
    seq          INTEGER,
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
    purpose    TEXT NOT NULL DEFAULT 'collect' CHECK (purpose IN ('collect', 'talk')),
    project    TEXT,
    PRIMARY KEY (source, channel_id)
);
CREATE TABLE IF NOT EXISTS ask_usage (
    user_id TEXT NOT NULL,
    day     INTEGER NOT NULL,
    count   INTEGER NOT NULL,
    PRIMARY KEY (user_id, day)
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

/// Columns added after the first release. `init` adds any that an older database lacks.
const MIGRATIONS: &[(&str, &str, &str)] = &[
    ("messages", "parent_channel_id", "TEXT"),
    ("messages", "seq", "INTEGER"),
    (
        "channels",
        "purpose",
        "TEXT NOT NULL DEFAULT 'collect' CHECK (purpose IN ('collect', 'talk'))",
    ),
    ("channels", "project", "TEXT"),
];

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
    /// For a thread message: the channel the thread belongs to. Deleting a channel's data
    /// also deletes rows whose parent is that channel.
    pub parent_channel_id: Option<String>,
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
    pub(crate) conn: Connection,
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
        // WAL: an export can read while the collector writes.
        conn.pragma_update(None, "journal_mode", "WAL")?;
        Self::init(conn)
    }

    /// Opens an existing database for reading only (`cookie-export`). No schema changes.
    pub fn open_read_only(path: &Path) -> Result<Self> {
        let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| format!("open database read-only {}", path.display()))?;
        Ok(Self { conn })
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.execute_batch(SCHEMA).context("create schema")?;
        crate::todo::migrate(&conn).context("create todo candidates")?;
        conn.execute_batch(crate::todo::SCHEMA)
            .context("create todo schema")?;
        conn.execute_batch(crate::audit::SCHEMA)
            .context("create audit schema")?;
        for (table, column, decl) in MIGRATIONS {
            let exists: bool = conn.query_row(
                &format!("SELECT count(*) > 0 FROM pragma_table_info('{table}') WHERE name = ?1"),
                [column],
                |r| r.get(0),
            )?;
            if !exists {
                conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {decl}"))
                    .with_context(|| format!("add column {table}.{column}"))?;
            }
        }
        // Rows from before `seq` existed get one; ids are unique and below any new seq.
        conn.execute_batch(
            "UPDATE messages SET seq = id WHERE seq IS NULL;
             CREATE UNIQUE INDEX IF NOT EXISTS messages_seq ON messages(seq);",
        )?;
        crate::search::init(&conn)?;
        Ok(Self { conn })
    }

    /// Inserts a new message or applies an edit. A deleted message stays deleted.
    pub fn upsert_message(&mut self, m: &Message) -> Result<UpsertOutcome> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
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
                                           ts, text, url, external_id, edited_at, batch_id,
                                           parent_channel_id, seq)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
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
                        m.batch_id,
                        m.parent_channel_id,
                        next_seq(&tx)?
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
                    "UPDATE messages SET text = ?1, edited_at = ?2, processed_at = NULL, seq = ?5
                     WHERE source = ?3 AND external_id = ?4",
                    params![m.text, m.edited_at, m.source, m.external_id, next_seq(&tx)?],
                )?;
                UpsertOutcome::Updated
            }
        };
        tx.commit()?;
        Ok(outcome)
    }

    /// Whether an attachment is already recorded, so a poller can skip the download.
    pub fn has_attachment(&self, source: &str, attachment_id: &str) -> Result<bool> {
        Ok(self
            .conn
            .query_row(
                "SELECT 1 FROM attachments WHERE source = ?1 AND attachment_id = ?2",
                params![source, attachment_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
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

    /// Clears the body, flags the message as deleted and gives it a new `seq`, so the wiki
    /// generator sees the deletion. An unknown id leaves a tombstone, so a late delivery stays
    /// empty. Deletes the message's attachment rows and returns their image paths for the caller
    /// to remove from disk.
    pub fn mark_deleted(
        &mut self,
        source: &str,
        channel_id: &str,
        external_id: &str,
    ) -> Result<Vec<String>> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let seq = next_seq(&tx)?;
        tx.execute(
            "INSERT INTO messages (source, channel_id, channel_name, author_id, author_name,
                                   ts, text, url, external_id, deleted, seq)
             VALUES (?1, ?2, '', '', '', 0, '', '', ?3, 1, ?4)
             ON CONFLICT (source, external_id) DO UPDATE SET
                 text = '', deleted = 1, processed_at = NULL, seq = excluded.seq
             WHERE messages.deleted = 0",
            params![source, channel_id, external_id, seq],
        )?;
        let local_paths = {
            let mut stmt = tx.prepare(
                "SELECT local_path FROM attachments
                 WHERE source = ?1 AND message_external_id = ?2 AND local_path IS NOT NULL",
            )?;
            let rows = stmt.query_map(params![source, external_id], |r| r.get(0))?;
            rows.collect::<rusqlite::Result<Vec<String>>>()?
        };
        tx.execute(
            "DELETE FROM attachments WHERE source = ?1 AND message_external_id = ?2",
            params![source, external_id],
        )?;
        tx.commit()?;
        Ok(local_paths)
    }

    /// Moves a channel's cursor forward to `message_id` (numeric order). Never moves it back.
    /// Only touches an existing `channels` row.
    pub fn advance_cursor(&self, source: &str, channel_id: &str, message_id: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE channels SET cursor = ?3
             WHERE source = ?1 AND channel_id = ?2
               AND (cursor IS NULL OR CAST(cursor AS INTEGER) < CAST(?3 AS INTEGER))",
            params![source, channel_id, message_id],
        )?;
        Ok(())
    }

    /// `edited_at` of a stored, non-deleted message: `None` when there is no such row.
    /// Pollers use it to skip sources that did not change.
    pub fn stored_edited_at(&self, source: &str, external_id: &str) -> Result<Option<Option<i64>>> {
        Ok(self
            .conn
            .query_row(
                "SELECT edited_at FROM messages WHERE source = ?1 AND external_id = ?2 AND deleted = 0",
                params![source, external_id],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Latest `edited_at` among one channel's messages whose `external_id` starts with
    /// `id_prefix`. Pollers ask the source only for what changed after it.
    pub fn latest_edited_at(
        &self,
        source: &str,
        channel_id: &str,
        id_prefix: &str,
    ) -> Result<Option<i64>> {
        Ok(self.conn.query_row(
            "SELECT MAX(edited_at) FROM messages
             WHERE source = ?1 AND channel_id = ?2 AND substr(external_id, 1, length(?3)) = ?3",
            params![source, channel_id, id_prefix],
            |r| r.get(0),
        )?)
    }

    /// External ids of the non-deleted messages of one source.
    pub fn live_external_ids(&self, source: &str) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT external_id FROM messages WHERE source = ?1 AND deleted = 0 ORDER BY id",
        )?;
        let rows = stmt.query_map([source], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// `(channel_id, cursor)` of every collecting channel that has a cursor.
    pub fn collecting_cursors(&self, source: &str) -> Result<Vec<(String, String)>> {
        let mut stmt = self.conn.prepare(
            "SELECT channel_id, cursor FROM channels
             WHERE source = ?1 AND status = 'allowed' AND purpose = 'collect' AND cursor IS NOT NULL
             ORDER BY channel_id",
        )?;
        let rows = stmt.query_map([source], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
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
             WHERE c.source = ?1 AND c.status = 'allowed' AND c.purpose = 'collect'
             GROUP BY c.channel_id ORDER BY c.channel_id",
        )?;
        let rows = stmt.query_map(params![source], |r| {
            // COUNT is never negative.
            Ok((r.get(0)?, r.get::<_, i64>(1)? as u64))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

/// Result of `/읽기 시작` checks, before the notice is sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartCheck {
    Ready,
    AlreadyCollecting,
    TalkChannel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopOutcome {
    Stopped,
    AlreadyStopped,
    NeverAllowed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteCheck {
    /// Blocked; this many stored messages (channel and its threads) would be deleted.
    Ready {
        messages: u64,
    },
    StillCollecting,
    NeverAllowed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeleteOutcome {
    /// `local_paths` are image files the caller must remove from disk.
    Deleted {
        messages: u64,
        attachments: u64,
        local_paths: Vec<String>,
    },
    /// The channel was not blocked when the delete ran; nothing was deleted.
    NotBlocked,
}

/// One row of `/읽기 상태`. Never carries message text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelOverview {
    pub channel_id: String,
    pub status: ChannelStatus,
    pub allowed_by: Option<String>,
    pub allowed_at: Option<i64>,
    pub project: Option<String>,
    /// Non-deleted messages in the channel and its threads.
    pub messages: u64,
    /// Time of the newest stored message, if any.
    pub last_message_at: Option<i64>,
}

/// The next change number. Called inside the writing transaction; the collector is the only
/// writer, so no two writes get the same number.
fn next_seq(conn: &Connection) -> Result<i64> {
    Ok(
        conn.query_row("SELECT COALESCE(MAX(seq), 0) + 1 FROM messages", [], |r| {
            r.get(0)
        })?,
    )
}

// Every statement that removes rows is scoped to one channel and its threads by this filter.
const CHANNEL_SCOPE: &str = "(channel_id = ?1 OR parent_channel_id = ?1)";

impl Db {
    /// True only for a `collect` channel whose status is `allowed`.
    pub fn is_collecting(&self, source: &str, channel_id: &str) -> Result<bool> {
        Ok(self
            .conn
            .query_row(
                "SELECT 1 FROM channels WHERE source = ?1 AND channel_id = ?2
                   AND status = 'allowed' AND purpose = 'collect'",
                params![source, channel_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    fn channel_state(&self, source: &str, channel_id: &str) -> Result<Option<(String, String)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT status, purpose FROM channels WHERE source = ?1 AND channel_id = ?2",
                params![source, channel_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    pub fn check_start(&self, source: &str, channel_id: &str) -> Result<StartCheck> {
        Ok(match self.channel_state(source, channel_id)? {
            Some((_, purpose)) if purpose == "talk" => StartCheck::TalkChannel,
            Some((status, _)) if status == "allowed" => StartCheck::AlreadyCollecting,
            _ => StartCheck::Ready,
        })
    }

    /// Marks a channel allowed for collection. A blocked channel becomes allowed again.
    /// `project: None` keeps the project a re-allowed channel already had.
    /// A `talk` channel is left unchanged; call `check_start` first.
    pub fn allow_channel(
        &self,
        source: &str,
        channel_id: &str,
        name: &str,
        by: &str,
        at: i64,
        project: Option<&str>,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO channels (source, channel_id, name, status, allowed_by, allowed_at, project)
             VALUES (?1, ?2, ?3, 'allowed', ?4, ?5, ?6)
             ON CONFLICT (source, channel_id) DO UPDATE SET
                 name = excluded.name, status = 'allowed',
                 allowed_by = excluded.allowed_by, allowed_at = excluded.allowed_at,
                 project = COALESCE(excluded.project, channels.project)
             WHERE channels.purpose = 'collect'",
            params![source, channel_id, name, by, at, project.map(crate::project::canonical)],
        )?;
        Ok(())
    }

    /// Sets the project of a registered channel. Returns false when the channel is unknown.
    /// Export reads the project at export time, so this relabels the channel's history too.
    pub fn set_channel_project(
        &self,
        source: &str,
        channel_id: &str,
        project: &str,
    ) -> Result<bool> {
        let n = self.conn.execute(
            "UPDATE channels SET project = ?3 WHERE source = ?1 AND channel_id = ?2",
            params![source, channel_id, crate::project::canonical(project)],
        )?;
        Ok(n == 1)
    }

    /// Stops collection. Stored messages are kept.
    pub fn block_channel(&self, source: &str, channel_id: &str) -> Result<StopOutcome> {
        Ok(match self.channel_state(source, channel_id)? {
            None => StopOutcome::NeverAllowed,
            Some((status, _)) if status == "blocked" => StopOutcome::AlreadyStopped,
            Some(_) => {
                self.conn.execute(
                    "UPDATE channels SET status = 'blocked' WHERE source = ?1 AND channel_id = ?2",
                    params![source, channel_id],
                )?;
                StopOutcome::Stopped
            }
        })
    }

    fn scoped_message_count(&self, channel_id: &str) -> Result<u64> {
        let n: i64 = self.conn.query_row(
            &format!("SELECT count(*) FROM messages WHERE deleted = 0 AND {CHANNEL_SCOPE}"),
            [channel_id],
            |r| r.get(0),
        )?;
        Ok(n as u64)
    }

    pub fn check_delete(&self, source: &str, channel_id: &str) -> Result<DeleteCheck> {
        Ok(match self.channel_state(source, channel_id)? {
            None => DeleteCheck::NeverAllowed,
            Some((status, _)) if status != "blocked" => DeleteCheck::StillCollecting,
            Some(_) => DeleteCheck::Ready {
                messages: self.scoped_message_count(channel_id)?,
            },
        })
    }

    /// Turns every message (all sources) of a blocked channel and its threads into a tombstone:
    /// body and author cleared, `deleted = 1`, new `seq`. Deletes their attachment rows.
    /// Re-checks the block inside the transaction. The `channels` row stays.
    pub fn delete_blocked_channel(
        &mut self,
        source: &str,
        channel_id: &str,
    ) -> Result<DeleteOutcome> {
        anyhow::ensure!(
            !channel_id.trim().is_empty(),
            "channel id is required to delete"
        );
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let blocked = tx
            .query_row(
                "SELECT 1 FROM channels WHERE source = ?1 AND channel_id = ?2 AND status = 'blocked'",
                params![source, channel_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if !blocked {
            return Ok(DeleteOutcome::NotBlocked);
        }
        let scoped_ids =
            format!("SELECT external_id FROM messages WHERE source = ?2 AND {CHANNEL_SCOPE}");
        let local_paths = {
            let mut stmt = tx.prepare(&format!(
                "SELECT local_path FROM attachments
                 WHERE source = ?2 AND local_path IS NOT NULL AND message_external_id IN ({scoped_ids})"
            ))?;
            let rows = stmt.query_map(params![channel_id, source], |r| r.get(0))?;
            rows.collect::<rusqlite::Result<Vec<String>>>()?
        };
        let attachments = tx.execute(
            &format!(
                "DELETE FROM attachments WHERE source = ?2 AND message_external_id IN ({scoped_ids})"
            ),
            params![channel_id, source],
        )?;
        // Tombstones, not DELETE: each row gets a new seq so export tells the wiki generator.
        let ids: Vec<i64> = {
            let mut stmt = tx.prepare(&format!(
                "SELECT id FROM messages WHERE deleted = 0 AND {CHANNEL_SCOPE} ORDER BY id"
            ))?;
            let rows = stmt.query_map([channel_id], |r| r.get(0))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        for id in &ids {
            tx.execute(
                "UPDATE messages SET text = '', author_id = '', author_name = '', deleted = 1,
                        processed_at = NULL, seq = ?2
                 WHERE id = ?1",
                params![id, next_seq(&tx)?],
            )?;
        }
        let messages = ids.len();
        tx.commit()?;
        Ok(DeleteOutcome::Deleted {
            messages: messages as u64,
            attachments: attachments as u64,
            local_paths,
        })
    }

    /// Collect channels with their stored counts, allowed first, then by id.
    pub fn channel_overview(&self, source: &str) -> Result<Vec<ChannelOverview>> {
        let mut stmt = self.conn.prepare(
            "SELECT c.channel_id, c.status, c.allowed_by, c.allowed_at, c.project,
                    (SELECT count(*) FROM messages m WHERE m.deleted = 0
                       AND (m.channel_id = c.channel_id OR m.parent_channel_id = c.channel_id)),
                    (SELECT max(m.ts) FROM messages m WHERE m.deleted = 0
                       AND (m.channel_id = c.channel_id OR m.parent_channel_id = c.channel_id))
             FROM channels c
             WHERE c.source = ?1 AND c.purpose = 'collect'
             ORDER BY c.status = 'blocked', c.channel_id",
        )?;
        let rows = stmt.query_map([source], |r| {
            let status: String = r.get(1)?;
            Ok(ChannelOverview {
                channel_id: r.get(0)?,
                status: if status == "allowed" {
                    ChannelStatus::Allowed
                } else {
                    ChannelStatus::Blocked
                },
                allowed_by: r.get(2)?,
                allowed_at: r.get(3)?,
                project: r.get(4)?,
                messages: r.get::<_, i64>(5)? as u64,
                last_message_at: r.get(6)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

/// Result of `/대화 등록`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TalkOutcome {
    Registered,
    AlreadyTalk,
    /// The channel has a collect row (collecting or stopped); one room has one role.
    CollectChannel,
}

/// One row of `/대화 목록`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TalkChannel {
    pub channel_id: String,
    pub registered_by: Option<String>,
    pub registered_at: Option<i64>,
}

impl Db {
    /// Registers a talk room. A talk room is never collected: `is_collecting` needs `collect`.
    /// A stopped collect channel with no stored messages left (after `/읽기 삭제`) may become a
    /// talk room; any other collect channel is refused.
    pub fn register_talk(
        &self,
        source: &str,
        channel_id: &str,
        name: &str,
        by: &str,
        at: i64,
    ) -> Result<TalkOutcome> {
        Ok(match self.channel_state(source, channel_id)? {
            Some((_, purpose)) if purpose == "talk" => TalkOutcome::AlreadyTalk,
            Some((status, _))
                if status == "blocked" && self.scoped_message_count(channel_id)? == 0 =>
            {
                self.conn.execute(
                    "UPDATE channels SET purpose = 'talk', status = 'allowed', name = ?3,
                            allowed_by = ?4, allowed_at = ?5, project = NULL, cursor = NULL
                     WHERE source = ?1 AND channel_id = ?2",
                    params![source, channel_id, name, by, at],
                )?;
                TalkOutcome::Registered
            }
            Some(_) => TalkOutcome::CollectChannel,
            None => {
                self.conn.execute(
                    "INSERT INTO channels (source, channel_id, name, status, purpose, allowed_by, allowed_at)
                     VALUES (?1, ?2, ?3, 'allowed', 'talk', ?4, ?5)",
                    params![source, channel_id, name, by, at],
                )?;
                TalkOutcome::Registered
            }
        })
    }

    /// Removes a talk room registration. Returns false when the channel is not a talk room.
    /// Talk rooms store no messages, so nothing else needs cleaning.
    pub fn unregister_talk(&self, source: &str, channel_id: &str) -> Result<bool> {
        let n = self.conn.execute(
            "DELETE FROM channels WHERE source = ?1 AND channel_id = ?2 AND purpose = 'talk'",
            params![source, channel_id],
        )?;
        Ok(n == 1)
    }

    pub fn is_talk(&self, source: &str, channel_id: &str) -> Result<bool> {
        Ok(matches!(self.channel_state(source, channel_id)?, Some((_, p)) if p == "talk"))
    }

    pub fn talk_channels(&self, source: &str) -> Result<Vec<TalkChannel>> {
        let mut stmt = self.conn.prepare(
            "SELECT channel_id, allowed_by, allowed_at FROM channels
             WHERE source = ?1 AND purpose = 'talk' ORDER BY channel_id",
        )?;
        let rows = stmt.query_map([source], |r| {
            Ok(TalkChannel {
                channel_id: r.get(0)?,
                registered_by: r.get(1)?,
                registered_at: r.get(2)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Counts one `/질문` for `user_id` on `day` if the user is under `limit`. Returns whether
    /// the question may go ahead. Only counts are stored, never the question.
    pub fn take_ask_quota(&mut self, user_id: &str, day: i64, limit: u32) -> Result<bool> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let used: i64 = tx
            .query_row(
                "SELECT count FROM ask_usage WHERE user_id = ?1 AND day = ?2",
                params![user_id, day],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0);
        if used >= i64::from(limit) {
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO ask_usage (user_id, day, count) VALUES (?1, ?2, 1)
             ON CONFLICT (user_id, day) DO UPDATE SET count = count + 1",
            params![user_id, day],
        )?;
        tx.commit()?;
        Ok(true)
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
            parent_channel_id: None,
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
        assert!(!db.has_attachment("discord", "9").unwrap());
        assert!(db.insert_attachment(&a).unwrap());
        assert!(!db.insert_attachment(&a).unwrap());
        assert!(db.has_attachment("discord", "9").unwrap());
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
        // Windows keeps the SQLite file locked while the connection is open.
        drop(db);
        std::fs::remove_dir_all(dir).unwrap();
    }

    // ---- channel commands ----

    fn thread_msg(id: &str, thread: &str, parent: &str) -> Message {
        Message {
            channel_id: thread.into(),
            parent_channel_id: Some(parent.into()),
            ..msg(id, "in thread")
        }
    }

    fn in_channel(id: &str, channel: &str) -> Message {
        Message {
            channel_id: channel.into(),
            ..msg(id, "hi")
        }
    }

    fn make_talk(db: &Db, channel: &str) {
        db.conn
            .execute(
                "INSERT INTO channels (source, channel_id, name, status, purpose)
                 VALUES ('discord', ?1, 'talk', 'allowed', 'talk')",
                [channel],
            )
            .unwrap();
    }

    #[test]
    fn latest_edit_time_per_channel_and_prefix() {
        let mut db = Db::open_in_memory().unwrap();
        for (id, ch, at) in [
            ("o/r#1", "o/r", 10),
            ("o/r#2", "o/r", 30),
            ("o/r@abc", "o/r", 50),
            ("o/x#1", "o/x", 90),
        ] {
            db.upsert_message(&Message {
                source: "github".into(),
                edited_at: Some(at),
                ..in_channel(id, ch)
            })
            .unwrap();
        }
        assert_eq!(
            db.latest_edited_at("github", "o/r", "o/r#").unwrap(),
            Some(30)
        );
        assert_eq!(
            db.latest_edited_at("github", "o/r", "o/r@").unwrap(),
            Some(50)
        );
        assert_eq!(db.latest_edited_at("github", "o/y", "o/y#").unwrap(), None);
    }

    #[test]
    fn stored_edit_time_and_live_ids_ignore_deleted_rows() {
        let mut db = Db::open_in_memory().unwrap();
        db.upsert_message(&Message {
            source: "notion".into(),
            edited_at: Some(50),
            ..in_channel("p1", "root")
        })
        .unwrap();
        db.upsert_message(&Message {
            source: "notion".into(),
            ..in_channel("p2", "root")
        })
        .unwrap();
        assert_eq!(db.stored_edited_at("notion", "p1").unwrap(), Some(Some(50)));
        assert_eq!(db.stored_edited_at("notion", "p9").unwrap(), None);
        db.mark_deleted("notion", "root", "p2").unwrap();
        assert_eq!(db.stored_edited_at("notion", "p2").unwrap(), None);
        assert_eq!(
            db.live_external_ids("notion").unwrap(),
            vec!["p1".to_owned()]
        );
    }

    #[test]
    fn cursor_only_moves_forward_in_numeric_order() {
        let db = Db::open_in_memory().unwrap();
        db.allow_channel("discord", "100", "c", "7", 1, None)
            .unwrap();
        db.allow_channel("discord", "200", "c", "7", 1, None)
            .unwrap();
        db.advance_cursor("discord", "100", "99").unwrap();
        db.advance_cursor("discord", "100", "1000").unwrap();
        db.advance_cursor("discord", "100", "999").unwrap(); // older; ignored
        db.advance_cursor("discord", "999", "5").unwrap(); // unknown channel; no row created
        db.block_channel("discord", "200").unwrap();
        db.advance_cursor("discord", "200", "5").unwrap();
        assert_eq!(
            db.collecting_cursors("discord").unwrap(),
            vec![("100".to_owned(), "1000".to_owned())]
        );
        assert_eq!(db.channel_state("discord", "999").unwrap(), None);
    }

    #[test]
    fn deleting_a_message_removes_its_attachments() {
        let mut db = Db::open_in_memory().unwrap();
        db.upsert_message(&in_channel("1", "100")).unwrap();
        db.insert_attachment(&Attachment {
            source: "discord".into(),
            attachment_id: "a1".into(),
            message_external_id: "1".into(),
            filename: "a.png".into(),
            content_type: Some("image/png".into()),
            size: 1,
            local_path: Some("data/attachments/1/a1.png".into()),
            text: None,
        })
        .unwrap();
        assert_eq!(
            db.mark_deleted("discord", "100", "1").unwrap(),
            vec!["data/attachments/1/a1.png".to_owned()]
        );
        assert!(db.mark_deleted("discord", "100", "1").unwrap().is_empty());
    }

    #[test]
    fn talk_rooms_are_separate_from_collect_channels() {
        let db = Db::open_in_memory().unwrap();
        db.allow_channel("discord", "100", "c", "7", 1, None)
            .unwrap();
        assert_eq!(
            db.register_talk("discord", "100", "c", "7", 2).unwrap(),
            TalkOutcome::CollectChannel
        );
        assert_eq!(
            db.register_talk("discord", "300", "t", "7", 2).unwrap(),
            TalkOutcome::Registered
        );
        assert_eq!(
            db.register_talk("discord", "300", "t", "7", 3).unwrap(),
            TalkOutcome::AlreadyTalk
        );
        assert!(db.is_talk("discord", "300").unwrap());
        assert!(!db.is_collecting("discord", "300").unwrap());
        assert_eq!(
            db.check_start("discord", "300").unwrap(),
            StartCheck::TalkChannel
        );
        assert_eq!(db.talk_channels("discord").unwrap()[0].channel_id, "300");
        assert_eq!(db.channel_overview("discord").unwrap().len(), 1);

        // A stopped channel with stored messages stays a collect channel.
        let mut db = db;
        db.upsert_message(&in_channel("m1", "100")).unwrap();
        db.block_channel("discord", "100").unwrap();
        assert_eq!(
            db.register_talk("discord", "100", "c", "7", 4).unwrap(),
            TalkOutcome::CollectChannel
        );
        // Once its data is deleted, it may become a talk room.
        db.delete_blocked_channel("discord", "100").unwrap();
        assert_eq!(
            db.register_talk("discord", "100", "c", "7", 5).unwrap(),
            TalkOutcome::Registered
        );
        assert!(db.is_talk("discord", "100").unwrap());
        assert!(!db.is_collecting("discord", "100").unwrap());
        assert!(db.unregister_talk("discord", "100").unwrap());
        db.allow_channel("discord", "100", "c", "7", 6, None)
            .unwrap();

        assert!(!db.unregister_talk("discord", "100").unwrap()); // a collect channel stays
        assert!(db.unregister_talk("discord", "300").unwrap());
        assert!(db.talk_channels("discord").unwrap().is_empty());
        assert!(db.is_collecting("discord", "100").unwrap());
    }

    #[test]
    fn ask_quota_is_per_user_per_day() {
        let mut db = Db::open_in_memory().unwrap();
        assert!(db.take_ask_quota("7", 100, 2).unwrap());
        assert!(db.take_ask_quota("7", 100, 2).unwrap());
        assert!(!db.take_ask_quota("7", 100, 2).unwrap());
        assert!(db.take_ask_quota("8", 100, 2).unwrap());
        assert!(db.take_ask_quota("7", 101, 2).unwrap());
    }

    #[test]
    fn start_on_collecting_channel_changes_nothing() {
        let db = Db::open_in_memory().unwrap();
        assert_eq!(db.check_start("discord", "100").unwrap(), StartCheck::Ready);
        db.allow_channel("discord", "100", "general", "7", 1, None)
            .unwrap();
        assert_eq!(
            db.check_start("discord", "100").unwrap(),
            StartCheck::AlreadyCollecting
        );
        let before = db.channel_overview("discord").unwrap();
        assert_eq!(before[0].allowed_by.as_deref(), Some("7"));
        assert_eq!(before[0].allowed_at, Some(1));
    }

    #[test]
    fn blocked_channel_can_be_allowed_again() {
        let db = Db::open_in_memory().unwrap();
        db.allow_channel("discord", "100", "general", "7", 1, None)
            .unwrap();
        assert_eq!(
            db.block_channel("discord", "100").unwrap(),
            StopOutcome::Stopped
        );
        assert!(!db.is_collecting("discord", "100").unwrap());
        assert_eq!(db.check_start("discord", "100").unwrap(), StartCheck::Ready);
        db.allow_channel("discord", "100", "general", "8", 2, None)
            .unwrap();
        assert!(db.is_collecting("discord", "100").unwrap());
        assert_eq!(
            db.channel_overview("discord").unwrap()[0]
                .allowed_by
                .as_deref(),
            Some("8")
        );
    }

    #[test]
    fn stop_keeps_messages() {
        let mut db = Db::open_in_memory().unwrap();
        db.allow_channel("discord", "100", "general", "7", 1, None)
            .unwrap();
        db.upsert_message(&in_channel("1", "100")).unwrap();
        assert_eq!(
            db.block_channel("discord", "100").unwrap(),
            StopOutcome::Stopped
        );
        assert_eq!(
            db.block_channel("discord", "100").unwrap(),
            StopOutcome::AlreadyStopped
        );
        assert_eq!(
            db.block_channel("discord", "999").unwrap(),
            StopOutcome::NeverAllowed
        );
        let o = &db.channel_overview("discord").unwrap()[0];
        assert_eq!((o.status, o.messages), (ChannelStatus::Blocked, 1));
    }

    #[test]
    fn delete_refuses_collecting_and_unknown_channels() {
        let mut db = Db::open_in_memory().unwrap();
        db.allow_channel("discord", "100", "general", "7", 1, None)
            .unwrap();
        db.upsert_message(&in_channel("1", "100")).unwrap();
        assert_eq!(
            db.check_delete("discord", "100").unwrap(),
            DeleteCheck::StillCollecting
        );
        assert_eq!(
            db.check_delete("discord", "999").unwrap(),
            DeleteCheck::NeverAllowed
        );
        assert_eq!(
            db.delete_blocked_channel("discord", "100").unwrap(),
            DeleteOutcome::NotBlocked
        );
        assert_eq!(db.scoped_message_count("100").unwrap(), 1);
    }

    #[test]
    fn delete_blocked_channel_removes_only_its_rows() {
        let mut db = Db::open_in_memory().unwrap();
        for ch in ["100", "200"] {
            db.allow_channel("discord", ch, "c", "7", 1, None).unwrap();
        }
        db.upsert_message(&in_channel("1", "100")).unwrap();
        db.upsert_message(&thread_msg("2", "150", "100")).unwrap();
        db.upsert_message(&Message {
            source: "kakao".into(),
            batch_id: Some("1".into()),
            ..in_channel("1:0", "100")
        })
        .unwrap();
        db.upsert_message(&in_channel("3", "200")).unwrap();
        db.upsert_message(&thread_msg("4", "250", "200")).unwrap();
        let att = |id: &str, msg_id: &str| Attachment {
            source: "discord".into(),
            attachment_id: id.into(),
            message_external_id: msg_id.into(),
            filename: "a.png".into(),
            content_type: Some("image/png".into()),
            size: 1,
            local_path: Some(format!("data/attachments/{msg_id}/{id}.png")),
            text: None,
        };
        db.insert_attachment(&att("a1", "1")).unwrap();
        db.insert_attachment(&att("a3", "3")).unwrap();

        db.block_channel("discord", "100").unwrap();
        assert_eq!(
            db.check_delete("discord", "100").unwrap(),
            DeleteCheck::Ready { messages: 3 }
        );
        assert_eq!(
            db.delete_blocked_channel("discord", "100").unwrap(),
            DeleteOutcome::Deleted {
                messages: 3,
                attachments: 1,
                local_paths: vec!["data/attachments/1/a1.png".into()],
            }
        );
        assert_eq!(db.scoped_message_count("100").unwrap(), 0);
        assert_eq!(db.scoped_message_count("200").unwrap(), 2);
        let left: i64 = db
            .conn
            .query_row("SELECT count(*) FROM attachments", [], |r| r.get(0))
            .unwrap();
        assert_eq!(left, 1);
        assert_eq!(
            db.channel_status("discord", "100").unwrap(),
            Some(ChannelStatus::Blocked)
        );
    }

    #[test]
    fn delete_without_channel_id_is_refused() {
        let mut db = Db::open_in_memory().unwrap();
        db.upsert_message(&in_channel("1", "100")).unwrap();
        // A blocked row with an empty id must still not open an unscoped delete.
        db.conn
            .execute(
                "INSERT INTO channels (source, channel_id, name, status) VALUES ('discord', '', 'x', 'blocked')",
                [],
            )
            .unwrap();
        assert!(db.delete_blocked_channel("discord", "").is_err());
        assert!(db.delete_blocked_channel("discord", "  ").is_err());
        assert_eq!(db.scoped_message_count("100").unwrap(), 1);
    }

    #[test]
    fn talk_channel_is_refused_and_not_collected() {
        let db = Db::open_in_memory().unwrap();
        make_talk(&db, "300");
        assert_eq!(
            db.check_start("discord", "300").unwrap(),
            StartCheck::TalkChannel
        );
        db.allow_channel("discord", "300", "x", "7", 1, None)
            .unwrap();
        assert!(!db.is_collecting("discord", "300").unwrap());
        assert!(db.channel_overview("discord").unwrap().is_empty());
    }

    #[test]
    fn old_database_gets_new_columns() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE channels (source TEXT NOT NULL, channel_id TEXT NOT NULL, name TEXT NOT NULL,
               status TEXT NOT NULL, allowed_by TEXT, allowed_at INTEGER, cursor TEXT,
               PRIMARY KEY (source, channel_id));
             INSERT INTO channels VALUES ('discord', '100', 'g', 'allowed', '7', 1, NULL);
             CREATE TABLE messages (id INTEGER PRIMARY KEY, source TEXT NOT NULL, channel_id TEXT NOT NULL,
               channel_name TEXT NOT NULL, author_id TEXT NOT NULL, author_name TEXT NOT NULL,
               ts INTEGER NOT NULL, text TEXT NOT NULL, url TEXT NOT NULL, external_id TEXT NOT NULL,
               edited_at INTEGER, deleted INTEGER NOT NULL DEFAULT 0, batch_id TEXT, processed_at INTEGER,
               UNIQUE(source, external_id));
             INSERT INTO messages (source, channel_id, channel_name, author_id, author_name, ts, text, url, external_id)
               VALUES ('discord', '100', 'g', '7', 'b', 1, 'old', 'u', 'old1');",
        )
        .unwrap();
        let mut db = Db::init(conn).unwrap();
        assert!(db.is_collecting("discord", "100").unwrap());
        let backfilled: i64 = db
            .conn
            .query_row("SELECT count(*) FROM messages WHERE seq IS NULL", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(backfilled, 0);
        db.upsert_message(&thread_msg("1", "150", "100")).unwrap();
        assert_eq!(db.scoped_message_count("100").unwrap(), 2);
        let seqs: Vec<i64> = db
            .export_after(0, 10, &crate::FeedFilter::default())
            .unwrap()
            .iter()
            .map(|r| r.seq)
            .collect();
        assert_eq!(seqs, vec![1, 2]);
    }
}
