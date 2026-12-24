//! Wiki note generator (library part).
//!
//! Step A: input records, conversation grouping and the `last_seq` state file.
//! The LLM side never opens the raw DB. It reads change records from a JSONL export
//! (see [`input`]). The last processed `seq` lives in the wiki repository (see [`state`]).
//!
//! Step B: parsing wiki notes ([`note`]), indexing the wiki folder ([`index`]) and checking
//! a new note against the rules in `CLAUDE.md` ([`validate`]).

pub mod action_items;
pub mod deletions;
pub mod edits;
pub mod frontmatter_edit;
pub mod generate;
pub mod gitops;
pub mod group;
pub mod index;
pub mod input;
pub mod lock;
pub mod model;
pub mod note;
pub mod prompt;
pub mod run;
pub mod runs;
pub mod state;
pub mod supersede;
pub mod todo_outbox;
pub mod tools;
pub mod validate;
pub mod write;

pub use deletions::{DeletionError, DeletionReport, SourceNotes, apply_deletions};
pub use edits::{EditError, EditReport, apply_edits};
pub use gitops::{CommitInfo, GitError, commit_wiki};
pub use group::{Batch, Group, GroupConfig, GroupKey, group};
pub use index::{NoteMeta, ScanError, ScanErrorKind, SourceSet, StemMap, WikiIndex};
pub use input::{ChangeRecord, ChangeSource, InputError, JsonlFileSource};
pub use lock::{LockError, RunLock};
pub use note::{NoteParseError, ParsedNote, parse_note};
pub use runs::{ErrorKind, Outcome, RunId, RunSummary, Runs, RunsError};
pub use state::{StateError, read_last_seq, write_last_seq};
pub use supersede::{SupersedeError, SupersedeReport, apply_supersessions};
pub use validate::{ValidationContext, Violation, validate_note};
pub use write::{WriteError, write_notes};

pub use generate::{
    CHECK_RESPONSE, GenerateConfig, GenerateError, GroupOutcome, ProposedNote, RunContext,
    generate_group,
};
pub use model::{ModelError, NoteModel};
pub use prompt::{build_system_prompt, render_group, render_index, with_meeting_rules};
pub use run::{
    DEFAULT_INPUT_LIMIT, RunConfig, RunDeps, RunError, RunReport, Stop, run_once, utc_date,
    utc_timestamp,
};
pub use tools::{Proposal, ProposalError, SkipReason, parse_proposal, tool_definitions};
