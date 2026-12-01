//! Decides which Discord messages may be stored, and stores only those.

use std::sync::Mutex;

use common::{ChannelStatus, Db, UpsertOutcome};

pub const SOURCE: &str = "discord";

/// What the decision needs to know about a message, already read off the Discord payload.
#[derive(Debug, Clone, Copy)]
pub struct MsgFacts<'a> {
    pub author_is_bot: bool,
    /// Plain message or reply. Joins, pins, boosts and other system messages are not.
    pub is_user_content: bool,
    pub has_text: bool,
    pub in_guild: bool,
    /// Thread and forum posts use the thread id here.
    pub channel_id: &'a str,
}

/// Proof that a message passed every check. Only `decide` can make one, and `save` needs one,
/// so no write can happen for a message that was skipped.
#[derive(Debug, PartialEq, Eq)]
pub struct Approved(());

#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    Store(Approved),
    Skip(SkipReason),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    Bot,
    System,
    Empty,
    DirectMessage,
    NotAllowed,
}

/// Cheap checks first; `is_allowed` (a DB lookup) runs only when they all pass.
pub fn decide(f: &MsgFacts, is_allowed: impl FnOnce(&str) -> bool) -> Decision {
    let reason = if f.author_is_bot {
        SkipReason::Bot
    } else if !f.is_user_content {
        SkipReason::System
    } else if !f.has_text {
        SkipReason::Empty
    } else if !f.in_guild {
        SkipReason::DirectMessage
    } else if !is_allowed(f.channel_id) {
        SkipReason::NotAllowed
    } else {
        return Decision::Store(Approved(()));
    };
    Decision::Skip(reason)
}

/// Checks the channel against the DB. A lookup error counts as not allowed.
pub fn is_allowed(db: &Mutex<Db>, channel_id: &str) -> bool {
    match lock(db).channel_status(SOURCE, channel_id) {
        Ok(status) => status == Some(ChannelStatus::Allowed),
        Err(e) => {
            tracing::warn!(channel_id, error = %e, "channel status lookup failed");
            false
        }
    }
}

pub fn save(
    db: &Mutex<Db>,
    _approved: Approved,
    record: &common::Message,
) -> anyhow::Result<UpsertOutcome> {
    lock(db).upsert_message(record)
}

pub fn allowed_channel_count(db: &Mutex<Db>) -> anyhow::Result<usize> {
    Ok(lock(db).allowed_channel_counts(SOURCE)?.len())
}

// A panic while holding the lock cannot leave half a write: every write is one SQLite statement
// or transaction. So keep serving instead of failing every later event.
fn lock(db: &Mutex<Db>) -> std::sync::MutexGuard<'_, Db> {
    db.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user_post(channel_id: &str) -> MsgFacts<'_> {
        MsgFacts {
            author_is_bot: false,
            is_user_content: true,
            has_text: true,
            in_guild: true,
            channel_id,
        }
    }

    fn record(channel_id: &str) -> common::Message {
        common::Message {
            source: SOURCE.into(),
            channel_id: channel_id.into(),
            channel_name: "general".into(),
            author_id: "7".into(),
            author_name: "baker".into(),
            ts: 1_700_000_000,
            text: "hi".into(),
            url: "https://discord.com/channels/1/100/1".into(),
            external_id: "1".into(),
            edited_at: None,
        }
    }

    fn db_allowing(channel_id: &str) -> Mutex<Db> {
        let db = Db::open_in_memory().unwrap();
        db.set_channel_status(
            SOURCE,
            channel_id,
            "general",
            ChannelStatus::Allowed,
            "7",
            1,
        )
        .unwrap();
        Mutex::new(db)
    }

    #[test]
    fn rejected_messages_never_reach_the_allow_lookup() {
        let cases = [
            (
                MsgFacts {
                    author_is_bot: true,
                    ..user_post("100")
                },
                SkipReason::Bot,
            ),
            (
                MsgFacts {
                    is_user_content: false,
                    ..user_post("100")
                },
                SkipReason::System,
            ),
            (
                MsgFacts {
                    has_text: false,
                    ..user_post("100")
                },
                SkipReason::Empty,
            ),
            (
                MsgFacts {
                    in_guild: false,
                    ..user_post("100")
                },
                SkipReason::DirectMessage,
            ),
        ];
        for (facts, want) in cases {
            let d = decide(&facts, |_| panic!("lookup must not run for {want:?}"));
            assert_eq!(d, Decision::Skip(want));
        }
    }

    #[test]
    fn not_allowed_channel_is_skipped_and_nothing_is_written() {
        let db = db_allowing("100");
        let d = decide(&user_post("200"), |id| is_allowed(&db, id));
        assert_eq!(d, Decision::Skip(SkipReason::NotAllowed));
        // A blocked channel is skipped the same way.
        lock(&db)
            .set_channel_status(SOURCE, "200", "x", ChannelStatus::Blocked, "7", 2)
            .unwrap();
        let d = decide(&user_post("200"), |id| is_allowed(&db, id));
        assert_eq!(d, Decision::Skip(SkipReason::NotAllowed));
        assert_eq!(allowed_channel_count(&db).unwrap(), 1);
        assert_eq!(lock(&db).allowed_channel_counts(SOURCE).unwrap()[0].1, 0);
    }

    #[test]
    fn plain_post_in_allowed_channel_is_stored() {
        let db = db_allowing("100");
        let Decision::Store(ok) = decide(&user_post("100"), |id| is_allowed(&db, id)) else {
            panic!("allowed post must be stored");
        };
        assert_eq!(
            save(&db, ok, &record("100")).unwrap(),
            UpsertOutcome::Inserted
        );
        assert_eq!(lock(&db).allowed_channel_counts(SOURCE).unwrap()[0].1, 1);
    }
}
