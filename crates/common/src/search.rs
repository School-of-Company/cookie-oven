//! Full-text index over message text (FTS5, trigram tokenizer), so `search_feed` finds words
//! inside Korean text ("사전등록은" matches "사전등록") and ranks hits by relevance.
//!
//! The index is an external-content table over `messages(text)`, kept in step by triggers, so
//! every writer (collectors, edits, tombstones) updates it without code changes. A trigram index
//! cannot look up terms shorter than 3 characters; `search_feed` checks those with LIKE.

use anyhow::{Context, Result};
use rusqlite::Connection;

const SCHEMA: &str = "
CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts
    USING fts5(text, content='messages', content_rowid='id', tokenize='trigram');
CREATE TRIGGER IF NOT EXISTS messages_fts_ai AFTER INSERT ON messages BEGIN
    INSERT INTO messages_fts(rowid, text) VALUES (new.id, new.text);
END;
CREATE TRIGGER IF NOT EXISTS messages_fts_ad AFTER DELETE ON messages BEGIN
    INSERT INTO messages_fts(messages_fts, rowid, text) VALUES ('delete', old.id, old.text);
END;
CREATE TRIGGER IF NOT EXISTS messages_fts_au AFTER UPDATE OF text ON messages BEGIN
    INSERT INTO messages_fts(messages_fts, rowid, text) VALUES ('delete', old.id, old.text);
    INSERT INTO messages_fts(rowid, text) VALUES (new.id, new.text);
END;
";

/// Creates the index and its triggers. A database that had messages before the index existed
/// gets it built once from the stored text.
pub(crate) fn init(conn: &Connection) -> Result<()> {
    let existed: bool = conn.query_row(
        "SELECT count(*) > 0 FROM sqlite_master WHERE name = 'messages_fts'",
        [],
        |r| r.get(0),
    )?;
    conn.execute_batch(SCHEMA).context("create search index")?;
    if !existed {
        conn.execute(
            "INSERT INTO messages_fts(messages_fts) VALUES ('rebuild')",
            [],
        )
        .context("build search index")?;
    }
    Ok(())
}

/// Splits a query into FTS phrases (3+ characters, quoted) and short terms (checked with LIKE).
pub(crate) fn split_query(query: &str) -> (Vec<String>, Vec<String>) {
    let (mut long, mut short) = (Vec::new(), Vec::new());
    for word in query.split_whitespace() {
        if word.chars().count() >= 3 {
            long.push(format!("\"{}\"", word.replace('"', "\"\"")));
        } else {
            short.push(word.to_owned());
        }
    }
    (long, short)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Db, Message};

    fn msg(id: &str, text: &str, ts: i64) -> Message {
        Message {
            source: "discord".into(),
            channel_id: "c".into(),
            channel_name: "c".into(),
            author_id: "a".into(),
            author_name: "a".into(),
            ts,
            text: text.into(),
            url: String::new(),
            external_id: id.into(),
            edited_at: None,
            batch_id: None,
            parent_channel_id: None,
        }
    }

    fn ids(db: &Db, q: &str) -> Vec<String> {
        db.search_feed(q, None, 10)
            .unwrap()
            .into_iter()
            .map(|r| r.source_id)
            .collect()
    }

    #[test]
    fn korean_substrings_edits_and_tombstones() {
        let mut db = Db::open_in_memory().unwrap();
        db.upsert_message(&msg("1", "사전등록은 300명으로 정했어요", 1))
            .unwrap();
        db.upsert_message(&msg("2", "점심 메뉴 정해요", 2)).unwrap();
        // Particles attached: "사전등록은" is found by "사전등록".
        assert_eq!(ids(&db, "사전등록"), ["discord:1"]);
        // A 2-character word goes through LIKE; combined with a phrase both must hold.
        assert_eq!(ids(&db, "사전등록 정했"), ["discord:1"]);
        assert_eq!(ids(&db, "점심"), ["discord:2"]);
        // An edit re-indexes the new text.
        let mut edited = msg("2", "저녁 메뉴 사전등록", 2);
        edited.edited_at = Some(3);
        db.upsert_message(&edited).unwrap();
        assert_eq!(ids(&db, "사전등록").len(), 2);
        assert!(ids(&db, "점심").is_empty());
        // A tombstone drops out of results.
        db.mark_deleted("discord", "c", "1").unwrap();
        assert_eq!(ids(&db, "사전등록"), ["discord:2"]);
        // Quotes and FTS syntax in the query are literal, not operators.
        assert!(ids(&db, "\"OR\" NEAR(").is_empty());
    }

    #[test]
    fn an_existing_database_gets_its_index_built() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE messages (id INTEGER PRIMARY KEY, text TEXT NOT NULL);
             INSERT INTO messages (id, text) VALUES (7, '박람회 사전등록 마감');",
        )
        .unwrap();
        init(&conn).unwrap();
        init(&conn).unwrap();
        let n: i64 = conn
            .query_row(
                "SELECT count(*) FROM messages_fts WHERE messages_fts MATCH '\"사전등록\"'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn queries_split_by_length_and_quote() {
        let (long, short) = split_query("사전등록 인원 300명 a\"b\"c");
        assert_eq!(long, ["\"사전등록\"", "\"300명\"", "\"a\"\"b\"\"c\""]);
        assert_eq!(short, ["인원"]);
    }
}
