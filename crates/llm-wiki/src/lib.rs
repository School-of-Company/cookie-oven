//! Wiki note generator (library part).
//!
//! Step A: input records, conversation grouping and the `last_seq` state file.
//! The LLM side never opens the raw DB. It reads change records from a JSONL export
//! (see [`input`]). The last processed `seq` lives in the wiki repository (see [`state`]).

pub mod group;
pub mod input;
pub mod note;
pub mod state;

pub use group::{Batch, Group, GroupConfig, GroupKey, group};
pub use input::{ChangeRecord, ChangeSource, InputError, JsonlFileSource};
pub use note::{NoteParseError, ParsedNote, parse_note};
pub use state::{StateError, read_last_seq, write_last_seq};
