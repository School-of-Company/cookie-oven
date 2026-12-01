//! Wiki note generator (library part).
//!
//! Step A: input records, conversation grouping and the `last_seq` state file.
//! The LLM side never opens the raw DB. It reads change records from a JSONL export.
//! The last processed `seq` lives in the wiki repository.
