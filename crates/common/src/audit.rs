//! Who changed collection settings, and when (`/읽기 이력`). Ids and action names only:
//! never message text or command input beyond the channel id.

use anyhow::Result;
use rusqlite::params;

use crate::db::Db;

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS audit_log (
    id         INTEGER PRIMARY KEY,
    at         INTEGER NOT NULL,
    actor_id   TEXT NOT NULL,
    action     TEXT NOT NULL,
    channel_id TEXT
);
";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditEntry {
    pub at: i64,
    pub actor_id: String,
    pub action: String,
    pub channel_id: Option<String>,
}

impl Db {
    pub fn audit(
        &self,
        actor_id: &str,
        action: &str,
        channel_id: Option<&str>,
        at: i64,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO audit_log (at, actor_id, action, channel_id) VALUES (?1, ?2, ?3, ?4)",
            params![at, actor_id, action, channel_id],
        )?;
        Ok(())
    }

    /// Newest first.
    pub fn recent_audit(&self, limit: u32) -> Result<Vec<AuditEntry>> {
        let mut stmt = self.conn.prepare(
            "SELECT at, actor_id, action, channel_id FROM audit_log ORDER BY id DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map([limit], |r| {
            Ok(AuditEntry {
                at: r.get(0)?,
                actor_id: r.get(1)?,
                action: r.get(2)?,
                channel_id: r.get(3)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Database file size in bytes (pages in use, not counting the WAL file).
    pub fn size_bytes(&self) -> Result<i64> {
        Ok(self.conn.query_row(
            "SELECT page_count * page_size FROM pragma_page_count(), pragma_page_size()",
            [],
            |r| r.get(0),
        )?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audit_is_newest_first() {
        let db = Db::open_in_memory().unwrap();
        db.audit("1", "읽기 시작", Some("10"), 100).unwrap();
        db.audit("2", "읽기 중단", Some("10"), 200).unwrap();
        let rows = db.recent_audit(1).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].actor_id.as_str(), rows[0].at), ("2", 200));
        assert!(db.size_bytes().unwrap() > 0);
    }
}
