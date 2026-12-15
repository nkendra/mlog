//! The background worker: initial indexing, growth, truncation, rotation, renames.

use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use mlog_core::{Document, DocumentOptions, FileEvent, Notifier};

fn options() -> DocumentOptions {
    DocumentOptions {
        poll_interval: Duration::from_millis(10),
        ..Default::default()
    }
}

fn counting_notifier() -> (Notifier, Arc<AtomicUsize>) {
    let count = Arc::new(AtomicUsize::new(0));
    let c = count.clone();
    (
        Arc::new(move || _ = c.fetch_add(1, Ordering::Relaxed)),
        count,
    )
}

/// Waits up to five seconds for `condition`.
fn wait_for(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn texts(doc: &Document, first: u64, count: u64) -> Vec<String> {
    doc.lines(first, count, 1024)
        .unwrap()
        .into_iter()
        .map(|line| line.text)
        .collect()
}

fn append(path: &Path, text: &str) {
    let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
    file.write_all(text.as_bytes()).unwrap();
}

#[test]
fn indexes_then_follows_growth() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.log");
    let initial: String = (0..10_000).map(|i| format!("line {i}\n")).collect();
    std::fs::write(&path, &initial).unwrap();

    let (notifier, notified) = counting_notifier();
    let doc = Document::open(&path, options(), notifier).unwrap();
    wait_for("initial index", || {
        doc.snapshot().line_count() == 10_000 && !doc.status().indexing
    });
    assert!(notified.load(Ordering::Relaxed) > 0);
    assert_eq!(texts(&doc, 9_998, 5), ["line 9998", "line 9999"]);

    // A partial line is shown, then completed.
    append(&path, "partial");
    wait_for("partial line", || doc.snapshot().line_count() == 10_001);
    assert_eq!(texts(&doc, 10_000, 1), ["partial"]);
    append(&path, " done\r\nnext\n");
    wait_for("growth", || doc.snapshot().line_count() == 10_002);
    assert_eq!(texts(&doc, 10_000, 2), ["partial done", "next"]);
    assert_eq!(doc.snapshot().generation, 0);
    assert_eq!(doc.status().event, None);
}

#[test]
fn reloads_after_truncation_and_rewrite() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.log");
    std::fs::write(&path, "one\ntwo\nthree\n").unwrap();
    let (notifier, _) = counting_notifier();
    let doc = Document::open(&path, options(), notifier).unwrap();
    wait_for("index", || doc.snapshot().line_count() == 3);

    // Truncate to zero, as `> app.log` does.
    std::fs::write(&path, "").unwrap();
    wait_for("truncation", || doc.snapshot().generation == 1);
    assert_eq!(doc.status().event, Some(FileEvent::Truncated));
    assert_eq!(doc.snapshot().line_count(), 0);

    // Rewritten in place with *more* data than before: size alone looks like growth.
    std::fs::write(&path, "alpha\nbeta\n").unwrap();
    wait_for("regrowth", || doc.snapshot().line_count() == 2);
    let generation = doc.snapshot().generation;
    std::fs::write(&path, "ALPHA\nBETA\nGAMMA\nDELTA\n").unwrap();
    wait_for("rewrite", || doc.snapshot().generation > generation);
    wait_for("reindex", || doc.snapshot().line_count() == 4);
    assert_eq!(texts(&doc, 0, 4), ["ALPHA", "BETA", "GAMMA", "DELTA"]);
}

#[test]
fn follows_rotation_to_the_new_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.log");
    std::fs::write(&path, "old 1\nold 2\n").unwrap();
    let (notifier, _) = counting_notifier();
    let doc = Document::open(&path, options(), notifier).unwrap();
    wait_for("index", || doc.snapshot().line_count() == 2);

    std::fs::rename(&path, dir.path().join("app.log.1")).unwrap();
    wait_for("missing", || doc.status().event == Some(FileEvent::Missing));
    assert_eq!(texts(&doc, 0, 2), ["old 1", "old 2"]); // still readable

    std::fs::write(&path, "new 1\n").unwrap();
    wait_for("replaced", || {
        doc.status().event == Some(FileEvent::Replaced)
    });
    wait_for("reindex", || doc.snapshot().line_count() == 1);
    assert_eq!(texts(&doc, 0, 1), ["new 1"]);
}

#[test]
fn set_path_follows_a_rename_without_a_reload() {
    let dir = tempfile::tempdir().unwrap();
    let partial = dir.path().join("app.log.partial");
    let done = dir.path().join("app.log");
    std::fs::write(&partial, "a\nb\n").unwrap();
    let (notifier, _) = counting_notifier();
    let doc = Document::open(&partial, options(), notifier).unwrap();
    wait_for("index", || doc.snapshot().line_count() == 2);

    std::fs::rename(&partial, &done).unwrap();
    doc.set_path(&done);
    append(&done, "c\n");
    wait_for("growth after rename", || doc.snapshot().line_count() == 3);
    assert_eq!(doc.snapshot().generation, 0);
    assert_ne!(doc.status().event, Some(FileEvent::Missing));
}

#[test]
fn long_lines_are_cut_and_latin1_decodes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.log");
    let mut data = "\u{e9}".repeat(100).into_bytes(); // 200 bytes of two-byte characters
    data.extend_from_slice(b"\ncaf\xe9\n"); // invalid UTF-8 later in the file
    std::fs::write(&path, &data).unwrap();
    let (notifier, _) = counting_notifier();
    let doc = Document::open(&path, options(), notifier).unwrap();
    wait_for("index", || doc.snapshot().line_count() == 2);

    // The sample is not valid UTF-8, so the file is treated as Latin-1 throughout.
    let lines = doc.lines(0, 1, 5).unwrap();
    assert!(lines[0].truncated);
    assert_eq!(lines[0].text.chars().count(), 5);

    let utf8 = dir.path().join("utf8.log");
    std::fs::write(&utf8, "\u{feff}\u{e9}\u{e9}\u{e9}\nx\n").unwrap();
    let doc = Document::open(&utf8, options(), counting_notifier().0).unwrap();
    wait_for("index", || doc.snapshot().line_count() == 2);
    let lines = doc.lines(0, 2, 5).unwrap();
    // BOM skipped; cut at 5 bytes is mid-character, so only two characters remain.
    assert_eq!(lines[0].text, "\u{e9}\u{e9}");
    assert!(lines[0].truncated);
    assert_eq!(lines[1].text, "x");
}

#[test]
fn the_encoding_can_be_chosen_and_survives_a_reload() {
    use mlog_core::decode::Encoding;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.log");
    std::fs::write(&path, b"caf\xe9\n").unwrap();
    let doc = Document::open(
        &path,
        DocumentOptions {
            encoding: Some(Encoding::Utf8),
            ..options()
        },
        counting_notifier().0,
    )
    .unwrap();
    wait_for("index", || doc.snapshot().line_count() == 1);
    assert_eq!(doc.snapshot().detected.encoding, Encoding::Latin1);
    assert_eq!(texts(&doc, 0, 1), ["caf\u{fffd}"]);
    doc.set_encoding(None);
    assert_eq!(texts(&doc, 0, 1), ["caf\u{e9}"]);
    doc.set_encoding(Some(Encoding::Utf8));
    // A rewrite reloads the file; the choice stays.
    std::fs::write(&path, b"x\xe9\n").unwrap();
    wait_for("reload", || {
        doc.snapshot().generation == 1 && doc.snapshot().line_count() == 1
    });
    assert_eq!(doc.snapshot().forced_encoding(), Some(Encoding::Utf8));
    assert_eq!(texts(&doc, 0, 1), ["x\u{fffd}"]);
}
