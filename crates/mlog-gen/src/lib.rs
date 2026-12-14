//! Generates fictional test data for mlog: application logs, CSV and TSV tables, JSON Lines, and
//! nested object XML. Output is deterministic for a given seed and options, so tests and
//! benchmarks can regenerate the same files. Run `mlog-gen --help` for usage.
//!
//! All data is invented. Never add real or vendor data here (see CLAUDE.md).

pub mod common;
pub mod csv;
pub mod jsonl;
pub mod log;
pub mod output;
pub mod rng;
pub mod xml;
