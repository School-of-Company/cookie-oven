//! Wiki note generator (library part).
//!
//! Step A: input records, conversation grouping and the `last_seq` state file.
//! The LLM side never opens the raw DB. It reads change records from a JSONL export
//! (see [`input`]). The last processed `seq` lives in the wiki repository (see [`state`]).
//!
//! Step B: parsing wiki notes ([`note`]), indexing the wiki folder ([`index`]) and checking
//! a new note against the rules in `CLAUDE.md` ([`validate`]).

pub mod group;
pub mod index;
pub mod input;
pub mod model;
pub mod note;
pub mod prompt;
pub mod state;
pub mod tools;
pub mod validate;

pub use group::{Batch, Group, GroupConfig, GroupKey, group};
pub use index::{NoteMeta, ScanError, ScanErrorKind, SourceSet, StemMap, WikiIndex};
pub use input::{ChangeRecord, ChangeSource, InputError, JsonlFileSource};
pub use model::{ModelError, NoteModel};
pub use note::{NoteParseError, ParsedNote, parse_note};
pub use state::{StateError, read_last_seq, write_last_seq};
pub use validate::{ValidationContext, Violation, validate_note};
