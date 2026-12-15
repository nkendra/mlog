//! Findings: notes about a file, written by Claude through the query layer (or later by
//! checks), and shown in mlog's findings panel. A mark is a finding with no text that the GUI
//! adds to the file's marks.
//!
//! Each file's findings are one JSON Lines file in the findings folder, named from a hash of the
//! file's path. Writers only append, so the GUI and an MCP server in another process can share
//! it: the GUI reads it again when it changes.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    #[default]
    Info,
    Warning,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    #[default]
    Finding,
    Mark,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Finding {
    /// Unique within the file: microseconds since 1970 when it was written.
    pub id: u64,
    /// The file it is about.
    pub file: PathBuf,
    #[serde(default)]
    pub kind: Kind,
    #[serde(default)]
    pub severity: Severity,
    /// Line number, from 0 (the query layer shows lines from 1).
    #[serde(default)]
    pub line: Option<u64>,
    /// An object's path, for findings about an XML object.
    #[serde(default)]
    pub object: Option<String>,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub detail: String,
    /// Who wrote it, such as "claude".
    #[serde(default)]
    pub source: String,
}

/// The findings folder.
#[derive(Clone, Debug)]
pub struct Store {
    dir: PathBuf,
}

impl Store {
    pub fn new(dir: impl Into<PathBuf>) -> Store {
        Store { dir: dir.into() }
    }

    /// The findings file for `file`.
    pub fn path_for(&self, file: &Path) -> PathBuf {
        let key = file.to_string_lossy();
        self.dir.join(format!(
            "{:016x}.jsonl",
            crate::objects::fnv(key.as_bytes())
        ))
    }

    /// Appends a finding, filling in its id. Returns it.
    pub fn add(&self, mut finding: Finding) -> io::Result<Finding> {
        fs::create_dir_all(&self.dir)?;
        finding.id = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_micros() as u64);
        let mut line = serde_json::to_string(&finding).map_err(io::Error::other)?;
        line.push('\n');
        let mut out = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.path_for(&finding.file))?;
        // One write per line, so lines from two writers don't interleave.
        out.write_all(line.as_bytes())?;
        Ok(finding)
    }

    /// The findings for `file`, oldest first. Lines that can't be read are skipped.
    pub fn list(&self, file: &Path) -> io::Result<Vec<Finding>> {
        let path = self.path_for(file);
        let f = match File::open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut out = Vec::new();
        for line in BufReader::new(f).lines() {
            if let Ok(finding) = serde_json::from_str::<Finding>(&line?)
                && finding.file == file
            {
                out.push(finding);
            }
        }
        Ok(out)
    }

    /// When `file`'s findings last changed, to know when to read them again.
    pub fn modified(&self, file: &Path) -> Option<SystemTime> {
        fs::metadata(self.path_for(file))
            .and_then(|m| m.modified())
            .ok()
    }

    /// Removes all findings for `file`.
    pub fn clear(&self, file: &Path) -> io::Result<()> {
        match fs::remove_file(self.path_for(file)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn findings_are_appended_and_listed_per_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("findings"));
        let a = PathBuf::from("/logs/a.log");
        let b = PathBuf::from("/logs/b.log");
        assert!(store.list(&a).unwrap().is_empty());
        let first = store
            .add(Finding {
                id: 0,
                file: a.clone(),
                kind: Kind::Finding,
                severity: Severity::Error,
                line: Some(41),
                object: None,
                title: "Disk full".into(),
                detail: "Writes fail from here on.".into(),
                source: "claude".into(),
            })
            .unwrap();
        assert!(first.id > 0);
        store
            .add(Finding {
                id: 0,
                file: b.clone(),
                kind: Kind::Mark,
                severity: Severity::Info,
                line: Some(7),
                object: None,
                title: String::new(),
                detail: String::new(),
                source: "claude".into(),
            })
            .unwrap();
        let listed = store.list(&a).unwrap();
        assert_eq!(listed, [first]);
        assert_eq!(store.list(&b).unwrap()[0].kind, Kind::Mark);
        assert!(store.modified(&a).is_some());
        // A broken line is skipped, not fatal.
        let mut f = OpenOptions::new()
            .append(true)
            .open(store.path_for(&a))
            .unwrap();
        writeln!(f, "{{not json").unwrap();
        assert_eq!(store.list(&a).unwrap().len(), 1);
        store.clear(&a).unwrap();
        assert!(store.list(&a).unwrap().is_empty());
    }
}
