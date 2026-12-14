//! GUI-independent engine for mlog.
//!
//! This crate will hold everything that is not drawing: memory-mapped file access, the line
//! index, search and filtering, marks, highlighters and follow/tail handling. It must not
//! depend on any GUI crate. See `docs/architecture.md`.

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
