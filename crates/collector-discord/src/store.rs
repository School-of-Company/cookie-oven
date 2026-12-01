//! Decides which Discord messages may be stored, and stores only those.

use std::sync::Mutex;

use common::{Attachment, ChannelStatus, Db, UpsertOutcome};

pub const SOURCE: &str = "discord";

/// What the decision needs to know about a message, already read off the Discord payload.
#[derive(Debug, Clone, Copy)]
pub struct MsgFacts<'a> {
    pub author_is_bot: bool,
    /// Plain message or reply. Joins, pins, boosts and other system messages are not.
    pub is_user_content: bool,
    pub has_text: bool,
    pub has_attachments: bool,
    pub in_guild: bool,
    /// Thread and forum posts use the thread id here.
    pub channel_id: &'a str,
}

/// Proof that a message passed every check. Only `decide` can make one, and `save` needs one,
/// so no write can happen for a message that was skipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
    } else if !f.has_text && !f.has_attachments {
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

/// Stores many records under one lock; returns how many were new.
pub fn save_many(
    db: &Mutex<Db>,
    _approved: Approved,
    records: &[common::Message],
) -> anyhow::Result<usize> {
    let mut db = lock(db);
    let mut inserted = 0;
    for r in records {
        if db.upsert_message(r)? == UpsertOutcome::Inserted {
            inserted += 1;
        }
    }
    Ok(inserted)
}

pub fn save_attachment(
    db: &Mutex<Db>,
    _approved: Approved,
    attachment: &Attachment,
) -> anyhow::Result<bool> {
    lock(db).insert_attachment(attachment)
}

pub const MAX_IMAGE_BYTES: u32 = 25 * 1024 * 1024;
pub const MAX_TEXT_BYTES: u32 = 20 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachmentKind {
    Image,
    /// `.txt` or `.csv`: parsed as a KakaoTalk export, else kept as masked text.
    Text,
    TooLarge,
    Unsupported,
}

pub fn classify(filename: &str, content_type: Option<&str>, size: u32) -> AttachmentKind {
    let lower = filename.to_ascii_lowercase();
    let (kind, limit) = if content_type.is_some_and(|t| t.starts_with("image/")) {
        (AttachmentKind::Image, MAX_IMAGE_BYTES)
    } else if lower.ends_with(".txt") || lower.ends_with(".csv") {
        (AttachmentKind::Text, MAX_TEXT_BYTES)
    } else {
        return AttachmentKind::Unsupported;
    };
    if size > limit {
        AttachmentKind::TooLarge
    } else {
        kind
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachmentOutcome {
    Image,
    Kakao { lines: usize },
    Text,
    Skipped(AttachmentKind),
    Failed,
}

/// The reply shown to the uploader: one line per file.
pub fn upload_report(results: &[(&str, AttachmentOutcome)]) -> String {
    let mut out = String::from("저장 결과");
    for (name, outcome) in results {
        let name: String = name.chars().take(80).collect();
        let line = match outcome {
            AttachmentOutcome::Image => "사진 저장".to_owned(),
            AttachmentOutcome::Kakao { lines } => format!("카톡 대화 {lines}줄 저장"),
            AttachmentOutcome::Text => "텍스트 저장".to_owned(),
            AttachmentOutcome::Skipped(AttachmentKind::TooLarge) => {
                "저장 안 됨 (용량 초과: 사진 25MB, 텍스트 20MB까지)".to_owned()
            }
            AttachmentOutcome::Skipped(_) => {
                "저장 안 됨 (지원하지 않는 형식: 사진, .txt, .csv만)".to_owned()
            }
            AttachmentOutcome::Failed => "저장 안 됨 (처리 실패, 다시 올려 주세요)".to_owned(),
        };
        out.push_str(&format!("\n- {}: {line}", name.replace('`', "'")));
    }
    out
}

/// File name safe to join under the attachments dir: no separators, no `..`, ASCII only.
pub fn safe_file_name(attachment_id: &str, filename: &str) -> String {
    let base = filename.rsplit(['/', '\\']).next().unwrap_or("");
    let ext: String = base
        .rsplit_once('.')
        .map(|(_, e)| e)
        .unwrap_or("")
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(8)
        .collect();
    if ext.is_empty() {
        attachment_id.to_owned()
    } else {
        format!("{attachment_id}.{}", ext.to_ascii_lowercase())
    }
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
            has_attachments: false,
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
            batch_id: None,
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
    fn attachment_only_post_is_not_empty() {
        let facts = MsgFacts {
            has_text: false,
            has_attachments: true,
            ..user_post("100")
        };
        assert!(matches!(decide(&facts, |_| true), Decision::Store(_)));
        assert_eq!(
            decide(&facts, |_| false),
            Decision::Skip(SkipReason::NotAllowed)
        );
    }

    #[test]
    fn classify_by_type_extension_and_size() {
        assert_eq!(
            classify("a.PNG", Some("image/png"), 10),
            AttachmentKind::Image
        );
        assert_eq!(
            classify("chat.txt", Some("text/plain; charset=utf-8"), 10),
            AttachmentKind::Text
        );
        assert_eq!(classify("chat.CSV", None, 10), AttachmentKind::Text);
        assert_eq!(
            classify("a.pdf", Some("application/pdf"), 10),
            AttachmentKind::Unsupported
        );
        assert_eq!(
            classify("a.png", Some("image/png"), MAX_IMAGE_BYTES + 1),
            AttachmentKind::TooLarge
        );
    }

    #[test]
    fn upload_report_lists_each_file() {
        let report = upload_report(&[
            ("a.png", AttachmentOutcome::Image),
            ("chat.txt", AttachmentOutcome::Kakao { lines: 3 }),
            (
                "big.png",
                AttachmentOutcome::Skipped(AttachmentKind::TooLarge),
            ),
            (
                "a.pdf",
                AttachmentOutcome::Skipped(AttachmentKind::Unsupported),
            ),
        ]);
        assert_eq!(
            report,
            "저장 결과\n- a.png: 사진 저장\n- chat.txt: 카톡 대화 3줄 저장\n\
             - big.png: 저장 안 됨 (용량 초과: 사진 25MB, 텍스트 20MB까지)\n\
             - a.pdf: 저장 안 됨 (지원하지 않는 형식: 사진, .txt, .csv만)"
        );
    }

    #[test]
    fn safe_file_name_blocks_traversal() {
        assert_eq!(safe_file_name("9", "../../etc/passwd"), "9");
        assert_eq!(safe_file_name("9", "사진.JPG"), "9.jpg");
        assert_eq!(safe_file_name("9", "x.png/evil"), "9");
        assert_eq!(safe_file_name("9", "dir\\a.b.PnG"), "9.png");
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
