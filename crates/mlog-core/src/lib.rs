//! GUI-independent engine for mlog.
//!
//! Everything that isn't drawing: file access through positional reads and a block cache, the
//! sparse record index, change detection, text decoding, gzip, search, marks, highlighters,
//! settings, the XML object index, packs, checks, plugins, and the query layer for Claude with its redaction and
//! findings. This crate never depends on a GUI, async or network crate. See
//! `docs/architecture.md`, section 5.

pub mod checks;
pub mod column_stats;
pub mod decode;
pub mod decoder;
pub mod document;
pub mod findings;
pub mod gzip;
pub mod highlight;
pub mod index;
pub mod jsonl;
pub mod lineset;
pub mod marks;
pub mod object_table;
pub mod objects;
pub mod pack;
pub mod platform;
pub mod plugin;
pub mod query;
pub mod redact;
pub mod search;
pub mod settings;
pub mod source;
pub mod table;
pub mod table_query;
pub mod transform;
pub mod view;

pub use document::{Document, DocumentOptions, FileEvent, Line, Notifier, Snapshot, Status};
pub use index::RecordIndex;
pub use source::Source;

/// The version of mlog, as set in the workspace `Cargo.toml`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_is_set() {
        assert!(!VERSION.is_empty());
    }
}
