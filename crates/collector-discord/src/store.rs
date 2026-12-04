//! Decides which Discord messages may be stored, and stores only those.

use std::sync::Mutex;

use common::{Attachment, Db, UpsertOutcome};

pub const SOURCE: &str = "discord";

/// What the decision needs to know about a message, already read off the Discord payload.
#[derive(Debug, Clone, Copy)]
pub struct MsgFacts {
    pub author_is_bot: bool,
    /// Plain message or reply. Joins, pins, boosts and other system messages are not.
    pub is_user_content: bool,
    pub has_text: bool,
    pub has_attachments: bool,
    pub in_guild: bool,
}

/// Which channel's allow status decides. A thread is decided by its parent channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AllowTarget<'a> {
    Channel(&'a str),
    Thread {
        parent: Option<&'a str>,
    },
    /// The channel could not be looked up, so it is unknown whether it is a thread.
    Unknown,
}

impl<'a> AllowTarget<'a> {
    fn channel_to_check(self) -> Option<&'a str> {
        match self {
            Self::Channel(id) => Some(id),
            Self::Thread { parent } => parent,
            Self::Unknown => None,
        }
    }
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
    /// Thread parent or channel kind could not be looked up.
    UnknownChannel,
}

/// Checks that need no lookup. The handler runs these before it looks up the channel.
pub fn precheck(f: &MsgFacts) -> Option<SkipReason> {
    if f.author_is_bot {
        Some(SkipReason::Bot)
    } else if !f.is_user_content {
        Some(SkipReason::System)
    } else if !f.has_text && !f.has_attachments {
        Some(SkipReason::Empty)
    } else if !f.in_guild {
        Some(SkipReason::DirectMessage)
    } else {
        None
    }
}

/// Cheap checks first; `is_allowed` (a DB lookup) runs only when they all pass and the
/// channel to check is known.
pub fn decide(
    f: &MsgFacts,
    target: AllowTarget,
    is_allowed: impl FnOnce(&str) -> bool,
) -> Decision {
    match precheck(f) {
        Some(reason) => Decision::Skip(reason),
        None => decide_channel(target, is_allowed),
    }
}

/// The channel part of `decide` alone. Delete events use it: they carry no message to check.
pub fn decide_channel(target: AllowTarget, is_allowed: impl FnOnce(&str) -> bool) -> Decision {
    match target.channel_to_check() {
        None => Decision::Skip(SkipReason::UnknownChannel),
        Some(id) if !is_allowed(id) => Decision::Skip(SkipReason::NotAllowed),
        Some(_) => Decision::Store(Approved(())),
    }
}

pub const BACKFILL_DEFAULT: u32 = 1000;
pub const BACKFILL_MAX: u32 = 50_000;

/// `/읽기 과거` count: default 1000, clamped to 1..=50000.
pub fn backfill_count(requested: Option<u32>) -> u32 {
    requested.unwrap_or(BACKFILL_DEFAULT).clamp(1, BACKFILL_MAX)
}

/// True for a `collect` channel that is allowed. A lookup error counts as not allowed.
pub fn is_allowed(db: &Mutex<Db>, channel_id: &str) -> bool {
    match lock(db).is_collecting(SOURCE, channel_id) {
        Ok(collecting) => collecting,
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

/// Marks a message deleted; returns image paths to remove from disk.
pub fn remove(
    db: &Mutex<Db>,
    _approved: Approved,
    channel_id: &str,
    message_id: &str,
) -> anyhow::Result<Vec<String>> {
    lock(db).mark_deleted(SOURCE, channel_id, message_id)
}

/// Records the newest message id seen in a collecting channel (restart catch-up starts there).
pub fn advance_cursor(db: &Mutex<Db>, _approved: Approved, channel_id: &str, message_id: &str) {
    if let Err(e) = lock(db).advance_cursor(SOURCE, channel_id, message_id) {
        tracing::warn!(channel_id, error = %e, "cursor update failed");
    }
}

pub fn collecting_cursors(db: &Mutex<Db>) -> anyhow::Result<Vec<(String, String)>> {
    lock(db).collecting_cursors(SOURCE)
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
pub fn lock(db: &Mutex<Db>) -> std::sync::MutexGuard<'_, Db> {
    db.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user_post() -> MsgFacts {
        MsgFacts {
            author_is_bot: false,
            is_user_content: true,
            has_text: true,
            has_attachments: false,
            in_guild: true,
        }
    }

    const CH100: AllowTarget = AllowTarget::Channel("100");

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
            parent_channel_id: None,
        }
    }

    fn db_allowing(channel_id: &str) -> Mutex<Db> {
        let db = Db::open_in_memory().unwrap();
        db.allow_channel(SOURCE, channel_id, "general", "7", 1, None)
            .unwrap();
        Mutex::new(db)
    }

    #[test]
    fn rejected_messages_never_reach_the_allow_lookup() {
        let cases = [
            (
                MsgFacts {
                    author_is_bot: true,
                    ..user_post()
                },
                SkipReason::Bot,
            ),
            (
                MsgFacts {
                    is_user_content: false,
                    ..user_post()
                },
                SkipReason::System,
            ),
            (
                MsgFacts {
                    has_text: false,
                    ..user_post()
                },
                SkipReason::Empty,
            ),
            (
                MsgFacts {
                    in_guild: false,
                    ..user_post()
                },
                SkipReason::DirectMessage,
            ),
        ];
        for (facts, want) in cases {
            let d = decide(&facts, CH100, |_| {
                panic!("lookup must not run for {want:?}")
            });
            assert_eq!(d, Decision::Skip(want));
        }
    }

    #[test]
    fn attachment_only_post_is_not_empty() {
        let facts = MsgFacts {
            has_text: false,
            has_attachments: true,
            ..user_post()
        };
        assert!(matches!(
            decide(&facts, CH100, |_| true),
            Decision::Store(_)
        ));
        assert_eq!(
            decide(&facts, CH100, |_| false),
            Decision::Skip(SkipReason::NotAllowed)
        );
    }

    #[test]
    fn thread_follows_its_parent_channel() {
        let db = db_allowing("100");
        lock(&db)
            .allow_channel(SOURCE, "200", "x", "7", 1, None)
            .unwrap();
        lock(&db).block_channel(SOURCE, "200").unwrap();
        let check = |target| decide(&user_post(), target, |id| is_allowed(&db, id));

        assert!(matches!(
            check(AllowTarget::Thread {
                parent: Some("100")
            }),
            Decision::Store(_)
        ));
        for (target, want) in [
            (
                AllowTarget::Thread {
                    parent: Some("200"),
                },
                SkipReason::NotAllowed,
            ),
            (
                AllowTarget::Thread {
                    parent: Some("999"),
                },
                SkipReason::NotAllowed,
            ),
            (
                AllowTarget::Thread { parent: None },
                SkipReason::UnknownChannel,
            ),
            (AllowTarget::Unknown, SkipReason::UnknownChannel),
        ] {
            assert_eq!(check(target), Decision::Skip(want), "{target:?}");
        }
    }

    #[test]
    fn delete_events_follow_the_same_channel_rule() {
        let db = db_allowing("100");
        let check = |t| decide_channel(t, |id| is_allowed(&db, id));
        assert!(matches!(
            check(AllowTarget::Channel("100")),
            Decision::Store(_)
        ));
        assert!(matches!(
            check(AllowTarget::Thread {
                parent: Some("100")
            }),
            Decision::Store(_)
        ));
        assert_eq!(
            check(AllowTarget::Channel("200")),
            Decision::Skip(SkipReason::NotAllowed)
        );
        assert_eq!(
            check(AllowTarget::Unknown),
            Decision::Skip(SkipReason::UnknownChannel)
        );
    }

    #[test]
    fn backfill_count_defaults_and_clamps() {
        assert_eq!(backfill_count(None), 1000);
        assert_eq!(backfill_count(Some(0)), 1);
        assert_eq!(backfill_count(Some(300)), 300);
        assert_eq!(backfill_count(Some(999_999)), 50_000);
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
        let ch200 = AllowTarget::Channel("200");
        let d = decide(&user_post(), ch200, |id| is_allowed(&db, id));
        assert_eq!(d, Decision::Skip(SkipReason::NotAllowed));
        // A blocked channel is skipped the same way.
        lock(&db)
            .allow_channel(SOURCE, "200", "x", "7", 2, None)
            .unwrap();
        lock(&db).block_channel(SOURCE, "200").unwrap();
        let d = decide(&user_post(), ch200, |id| is_allowed(&db, id));
        assert_eq!(d, Decision::Skip(SkipReason::NotAllowed));
        assert_eq!(allowed_channel_count(&db).unwrap(), 1);
        assert_eq!(lock(&db).allowed_channel_counts(SOURCE).unwrap()[0].1, 0);
    }

    #[test]
    fn plain_post_in_allowed_channel_is_stored() {
        let db = db_allowing("100");
        let Decision::Store(ok) = decide(&user_post(), CH100, |id| is_allowed(&db, id)) else {
            panic!("allowed post must be stored");
        };
        assert_eq!(
            save(&db, ok, &record("100")).unwrap(),
            UpsertOutcome::Inserted
        );
        assert_eq!(lock(&db).allowed_channel_counts(SOURCE).unwrap()[0].1, 1);
    }
}
