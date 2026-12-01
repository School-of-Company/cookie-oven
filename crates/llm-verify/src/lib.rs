//! Source verifier for wiki notes.
//!
//! Every note must list, in its YAML frontmatter `source` field, the ids of the `messages` rows
//! it was built from (`<source>:<external_id>`). A note passes only when that list is present,
//! non-empty, well formed, and every id is known to a [`MessageIndex`]. Only ids are handled;
//! message bodies are never read, logged or printed.
//!
//! # CLI
//!
//! ```text
//! llm-verify [--json] --sources <FILE> <WIKI_DIR>
//! ```
//!
//! `<FILE>` lists the known ids, one `<source>:<external_id>` per line (blank lines and `#`
//! comments are skipped). `.md` files under `<WIKI_DIR>` are found recursively; hidden entries
//! (`.obsidian`, `.git`) are skipped. Output: one `PASS`/`FAIL` line per note with failure
//! reasons, then `notes= passed= failed= pass_rate=`. `--json` prints the [`Report`] as JSON.
//! Results are not stored.
//!
//! Exit codes:
//! - `0`: every note passed.
//! - `1`: at least one note failed. The caller must not commit the wiki.
//! - `2`: usage, I/O or id-list error.
