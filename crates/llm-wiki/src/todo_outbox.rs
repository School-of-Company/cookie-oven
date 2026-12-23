//! To-do judgments for the BE, kept in the `todo_outbox` table of `llm.db` (#36).
//!
//! After the wiki commit, the generator writes one row per judgment (`new`, `update`, `cancel`).
//! The BE command (#113) reads the rows with `committed = 1`. The generator never reads the
//! original DB. Rows hold note paths and source ids. They never hold message text in logs.
//!
//! Decisions: `docs/llm-decisions.md` 15.1, 15.2, 15.6.

/// The kind of judgment a row carries. Stored as `new`, `update` or `cancel`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutboxOp {
    New,
    Update,
    Cancel,
}

impl OutboxOp {
    /// The value stored in `todo_outbox.op`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Update => "update",
            Self::Cancel => "cancel",
        }
    }

    /// Accepts only the exact values of [`OutboxOp::as_str`].
    pub fn parse(s: &str) -> Option<Self> {
        [Self::New, Self::Update, Self::Cancel]
            .into_iter()
            .find(|op| op.as_str() == s)
    }
}

/// One row to write to `todo_outbox`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboxItem {
    /// Note path, relative to the wiki folder, with `/` separators.
    pub note: String,
    /// `<note path>#<action item id>`. The id is never reused in the note.
    pub item_key: String,
    pub op: OutboxOp,
    /// The row's `task`.
    pub title: String,
    /// `원문 언급: <mentioned>` and `출처 노트: <note path>`, one per line.
    pub description: String,
    /// Project of the group that wrote the note. `None` when unknown.
    pub project: Option<String>,
    /// Source ids of the row (`<source>:<external_id>`).
    pub evidence: Vec<String>,
    /// Fixed Korean text per op. Never the message text.
    pub reason: String,
}

/// The last committed row of one item key. Read back for the diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LastEmitted {
    pub op: OutboxOp,
    pub title: String,
    pub description: String,
    pub evidence: Vec<String>,
}
