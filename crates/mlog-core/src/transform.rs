//! Find and replace into a new file (`docs/architecture.md`, section 10).
//!
//! A [`Transform`] applies rules (find a pattern, put a replacement) to every line, like
//! `sed 's/…/…/g'` with each rule in turn, and can redact values (IP addresses, emails, MAC
//! addresses, tokens, custom patterns) as pseudonyms such as `<ip-1>`. In a CSV or TSV file it
//! can change one column's fields only, quoting a field when the new text needs it.
//!
//! [`Transform::run`] reads the file in parts on several threads and writes the parts in order
//! to `OUTPUT.partial`, which becomes the output only when everything is written. Lines with no
//! match are copied as they are. Pseudonyms are numbered in file order as parts are written, so
//! the same input gives the same output, and the preview's first changes match the file's.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::hash::{BuildHasher, RandomState};
use std::io::{self, BufWriter, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use regex::bytes::{Captures, Regex, RegexBuilder};

use crate::decode;
use crate::document::Snapshot;
use crate::redact::{self, RedactSettings};
use crate::search::{Mode, Query};
use crate::table::{Dialect, Records, ScanProgress, threads};
use crate::table_query;

/// Bytes per part of the parallel pass.
const PART_BYTES: u64 = 8 << 20;
/// Longest text kept for one line of the preview.
const PREVIEW_TEXT: usize = 2000;

/// Find a pattern and put a replacement in its place.
#[derive(Clone, Debug)]
pub struct Rule {
    /// The pattern, its mode (regex, fixed string, wildcard) and case. `invert` is ignored.
    pub query: Query,
    /// In regex mode `$1` or `${name}` stand for a group and `$$` for a dollar sign; in the
    /// other modes the text is put in as it is.
    pub replacement: String,
}

/// What to change.
#[derive(Clone, Default)]
pub struct Spec {
    /// Applied to each line (or field) in turn.
    pub rules: Vec<Rule>,
    /// Values to replace with pseudonyms.
    pub redact: Option<RedactSettings>,
    /// In a CSV or TSV file, only this column's fields change.
    pub column: Option<Column>,
}

/// One column of a CSV or TSV file.
#[derive(Clone)]
pub struct Column {
    pub dialect: Dialect,
    pub records: Arc<Records>,
    /// From 0.
    pub index: usize,
}

/// A changed line (or record), for the preview.
#[derive(Clone, Debug, PartialEq)]
pub struct Change {
    /// From 0.
    pub line: u64,
    pub before: String,
    pub after: String,
}

/// What a run changed.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Summary {
    /// Lines read.
    pub lines: u64,
    /// Lines (or records) changed.
    pub changed: u64,
    /// Rule matches replaced.
    pub replacements: u64,
    /// Values redacted, and how many different ones.
    pub redacted: u64,
    pub distinct: u64,
    pub bytes_in: u64,
    pub bytes_out: u64,
}

/// A compiled [`Spec`].
pub struct Transform {
    rules: Vec<Compiled>,
    kinds: Vec<Kind>,
    /// Pseudonym prefixes, indexed by `Kind::name`.
    kind_names: Vec<&'static str>,
    /// Any rule's or kind's pattern, with `^` and `$` at line ends: lines where it finds
    /// nothing are copied as they are.
    any: Regex,
    column: Option<Column>,
    /// Bytes per part ([`PART_BYTES`]; smaller in tests).
    part_bytes: u64,
}

struct Compiled {
    regex: Regex,
    replacement: Vec<u8>,
    expand: bool,
}

struct Kind {
    name: u8,
    regex: Regex,
    token: bool,
}

/// A part's output: bytes, with pseudonyms still to be put in.
#[derive(Default)]
struct Out {
    data: Vec<u8>,
    /// (offset in `data`, kind, value), in offset order.
    names: Vec<(usize, u8, Vec<u8>)>,
    lines: u64,
    changed: u64,
    replacements: u64,
    redacted: u64,
    /// The first changes: line, text before, and where the text after is in `data`.
    preview: Vec<(u64, Vec<u8>, Range<usize>)>,
}

/// A part of the file to read: its bytes, its first line, and (for a column) its records.
struct Piece {
    bytes: Range<u64>,
    first_line: u64,
    records: Option<Range<u64>>,
}

impl Transform {
    pub fn new(spec: Spec) -> Result<Transform, String> {
        let mut alternatives = Vec::new();
        let mut rules = Vec::new();
        for r in &spec.rules {
            if r.query.pattern.is_empty() {
                return Err("Give a pattern to find".into());
            }
            let pattern = r.query.to_regex();
            let regex = RegexBuilder::new(&pattern)
                .case_insensitive(r.query.ignore_case)
                .build()
                .map_err(|e| format!("The pattern isn't valid: {e}"))?;
            alternatives.push(if r.query.ignore_case {
                format!("(?i:{pattern})")
            } else {
                format!("(?:{pattern})")
            });
            rules.push(Compiled {
                regex,
                replacement: r.replacement.clone().into_bytes(),
                expand: r.query.mode == Mode::Regex,
            });
        }
        let mut kinds = Vec::new();
        let mut kind_names: Vec<&'static str> = Vec::new();
        if let Some(settings) = &spec.redact {
            for (name, pattern) in redact::patterns(settings) {
                let regex = Regex::new(pattern)
                    .map_err(|e| format!("Redaction pattern {pattern:?}: {e}"))?;
                let index = match kind_names.iter().position(|n| *n == name) {
                    Some(i) => i,
                    None => {
                        kind_names.push(name);
                        kind_names.len() - 1
                    }
                };
                alternatives.push(format!("(?:{pattern})"));
                kinds.push(Kind {
                    name: index as u8,
                    regex,
                    token: name == "token",
                });
            }
        }
        if alternatives.is_empty() {
            return Err("Nothing to change: give a pattern, or pick values to redact".into());
        }
        let any = RegexBuilder::new(&alternatives.join("|"))
            .multi_line(true)
            .size_limit(64 << 20)
            .build()
            .map_err(|e| format!("The patterns can't be combined: {e}"))?;
        Ok(Transform {
            rules,
            kinds,
            kind_names,
            any,
            column: spec.column,
            part_bytes: PART_BYTES,
        })
    }

    /// Applies the transform to `snapshot`'s indexed lines. Writes the result to `output`
    /// (through `OUTPUT.partial`, renamed when done) unless it is `None`, which only counts.
    /// The first `max_preview` changes go to `preview` as they are found, in file order.
    pub fn run(
        &self,
        snapshot: &Snapshot,
        output: Option<&Path>,
        max_preview: usize,
        progress: &ScanProgress,
        preview: &Mutex<Vec<Change>>,
        cancel: &AtomicBool,
    ) -> io::Result<Summary> {
        let pieces = self.plan(snapshot)?;
        progress.total.store(
            pieces.iter().map(|p| p.bytes.end - p.bytes.start).sum(),
            Ordering::Relaxed,
        );
        progress.bytes.store(0, Ordering::Relaxed);
        let partial = output.map(partial_path);
        let file = match &partial {
            Some(p) => Some(BufWriter::with_capacity(1 << 20, File::create(p)?)),
            None => None,
        };
        let mut writer = Writer {
            file,
            names: HashMap::new(),
            hashers: (RandomState::new(), RandomState::new()),
            counts: vec![0; self.kind_names.len()],
            kind_names: &self.kind_names,
            summary: Summary::default(),
            encoding: snapshot.encoding(),
            max_preview,
            preview,
        };
        let result = self
            .pass(
                snapshot,
                &pieces,
                &mut writer,
                max_preview,
                progress,
                cancel,
            )
            .and_then(|()| writer.finish());
        match (result, partial, output) {
            (Ok(summary), Some(partial), Some(output)) => {
                if let Ok(meta) = std::fs::metadata(output) {
                    // Writing over a file (in place) keeps its permissions.
                    let _ = std::fs::set_permissions(&partial, meta.permissions());
                }
                std::fs::rename(&partial, output)?;
                Ok(summary)
            }
            (Ok(summary), _, _) => Ok(summary),
            (Err(e), partial, _) => {
                if let Some(p) = partial {
                    let _ = std::fs::remove_file(p);
                }
                Err(e)
            }
        }
    }

    /// Parts of about [`PART_BYTES`], cut at line starts (or record starts for a column).
    fn plan(&self, snapshot: &Snapshot) -> io::Result<Vec<Piece>> {
        if let Some(c) = &self.column {
            let records = &c.records;
            return Ok(table_query::plan(snapshot, records, 0, records.len())?
                .into_iter()
                .map(|p| Piece {
                    first_line: records.first_line(p.records.start),
                    bytes: p.bytes,
                    records: Some(p.records),
                })
                .collect());
        }
        let len = snapshot.index.read().unwrap().scanned_to();
        let mut pieces = Vec::new();
        let (mut start, mut first_line) = (0, 0);
        let mut target = self.part_bytes;
        while target < len {
            if let Some(line) = snapshot.line_at_offset(target)?
                && let Some(next) = snapshot.line_start(line + 1)?
                && next > start
                && next < len
            {
                pieces.push(Piece {
                    bytes: start..next,
                    first_line,
                    records: None,
                });
                (start, first_line) = (next, line + 1);
            }
            target += self.part_bytes;
        }
        pieces.push(Piece {
            bytes: start..len,
            first_line,
            records: None,
        });
        Ok(pieces)
    }

    /// Transforms the pieces on several threads, and writes them in order.
    fn pass(
        &self,
        snapshot: &Snapshot,
        pieces: &[Piece],
        writer: &mut Writer,
        max_preview: usize,
        progress: &ScanProgress,
        cancel: &AtomicBool,
    ) -> io::Result<()> {
        let workers = threads().min(pieces.len()).max(1);
        // Pieces done but not yet written are held in memory: a few per thread at most.
        let window = workers + 2;
        let next = AtomicUsize::new(0);
        let stop = AtomicBool::new(false);
        let halted = || stop.load(Ordering::Relaxed) || cancel.load(Ordering::Relaxed);
        // Finished pieces by number, and how many have been written.
        let done: Mutex<(BTreeMap<usize, io::Result<Out>>, usize)> = Mutex::default();
        let changed = Condvar::new();
        let wait = Duration::from_millis(50);
        std::thread::scope(|s| {
            for _ in 0..workers {
                s.spawn(|| {
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        if i >= pieces.len() || halted() {
                            return;
                        }
                        let mut g = done.lock().unwrap();
                        while i >= g.1 + window && !halted() {
                            g = changed.wait_timeout(g, wait).unwrap().0;
                        }
                        drop(g);
                        let out = self.piece(snapshot, &pieces[i], max_preview);
                        done.lock().unwrap().0.insert(i, out);
                        changed.notify_all();
                    }
                });
            }
            let result = (|| {
                for (i, piece) in pieces.iter().enumerate() {
                    let out = {
                        let mut g = done.lock().unwrap();
                        loop {
                            if let Some(out) = g.0.remove(&i) {
                                break out;
                            }
                            if cancel.load(Ordering::Relaxed) {
                                return Err(io::Error::new(
                                    io::ErrorKind::Interrupted,
                                    "cancelled",
                                ));
                            }
                            g = changed.wait_timeout(g, wait).unwrap().0;
                        }
                    }?;
                    writer.write(&out)?;
                    writer.summary.bytes_in += piece.bytes.end - piece.bytes.start;
                    progress
                        .bytes
                        .fetch_add(piece.bytes.end - piece.bytes.start, Ordering::Relaxed);
                    done.lock().unwrap().1 = i + 1;
                    changed.notify_all();
                }
                Ok(())
            })();
            if result.is_err() {
                stop.store(true, Ordering::Relaxed);
                changed.notify_all();
            }
            result
        })
    }

    /// Reads and transforms one piece.
    fn piece(&self, snapshot: &Snapshot, piece: &Piece, max_preview: usize) -> io::Result<Out> {
        let mut buf = vec![0u8; (piece.bytes.end - piece.bytes.start) as usize];
        let mut got = 0;
        while got < buf.len() {
            let n = snapshot
                .source
                .read_uncached(piece.bytes.start + got as u64, &mut buf[got..])?;
            if n == 0 {
                break;
            }
            got += n;
        }
        buf.truncate(got);
        let mut out = Out {
            data: Vec::with_capacity(buf.len() + buf.len() / 8),
            ..Out::default()
        };
        match (&self.column, &piece.records) {
            (Some(c), Some(records)) => {
                self.records(
                    &buf,
                    c,
                    piece.first_line,
                    records.clone(),
                    max_preview,
                    &mut out,
                );
            }
            _ => self.lines(&buf, piece.first_line, max_preview, &mut out),
        }
        Ok(out)
    }

    /// Every line of `buf`: those where `any` finds something go through the rules.
    fn lines(&self, buf: &[u8], first_line: u64, max_preview: usize, out: &mut Out) {
        let mut line = first_line;
        let mut pos = 0;
        while pos < buf.len() {
            let Some(m) = self.any.find_at(buf, pos) else {
                line += newlines(&buf[pos..]);
                out.data.extend_from_slice(&buf[pos..]);
                break;
            };
            let at = m.start();
            let start = memchr::memrchr(b'\n', &buf[pos..at]).map_or(pos, |i| pos + i + 1);
            if start >= buf.len() {
                // The empty line after a final newline isn't a line.
                out.data.extend_from_slice(&buf[pos..]);
                line += newlines(&buf[pos..]);
                break;
            }
            let end = memchr::memchr(b'\n', &buf[at..]).map_or(buf.len(), |i| at + i);
            line += newlines(&buf[pos..start]);
            out.data.extend_from_slice(&buf[pos..start]);
            let from = out.data.len();
            if self.apply(&buf[start..end], out) {
                out.changed += 1;
                if out.preview.len() < max_preview {
                    out.preview
                        .push((line, buf[start..end].to_vec(), from..out.data.len()));
                }
            }
            if end < buf.len() {
                out.data.push(b'\n');
                line += 1;
            }
            pos = end + 1;
        }
        out.lines = line - first_line;
    }

    /// Every record of `buf` (records `records`, starting at `first_line`): the column's
    /// field goes through the rules.
    fn records(
        &self,
        buf: &[u8],
        c: &Column,
        first_line: u64,
        records: Range<u64>,
        max_preview: usize,
        out: &mut Out,
    ) {
        let continuation = &c.records.continuation;
        let mut ci = continuation.partition_point(|&l| l <= first_line);
        let mut line = first_line;
        let mut pos = 0;
        let mut spans = Vec::new();
        for record in records {
            if pos >= buf.len() {
                break;
            }
            let start_line = line;
            let mut end = memchr::memchr(b'\n', &buf[pos..]).map_or(buf.len(), |i| pos + i);
            line += 1;
            while continuation.get(ci) == Some(&line) && end < buf.len() {
                end = memchr::memchr(b'\n', &buf[end + 1..]).map_or(buf.len(), |i| end + 1 + i);
                line += 1;
                ci += 1;
            }
            let text = &buf[pos..end];
            let from = out.data.len();
            let header = c.dialect.header && record == 0;
            if !header && self.apply_field(text, c, &mut spans, out) {
                out.changed += 1;
                if out.preview.len() < max_preview {
                    out.preview
                        .push((start_line, text.to_vec(), from..out.data.len()));
                }
            } else if header {
                out.data.extend_from_slice(text);
            }
            if end < buf.len() {
                out.data.push(b'\n');
            }
            pos = end + 1;
        }
        if pos < buf.len() {
            out.data.extend_from_slice(&buf[pos..]);
        }
        out.lines = line - first_line;
    }

    /// Appends `record` to `out` with the column's field changed; false (and the record as it
    /// was) when nothing in the field matched.
    fn apply_field(
        &self,
        record: &[u8],
        c: &Column,
        spans: &mut Vec<Range<usize>>,
        out: &mut Out,
    ) -> bool {
        table_query::field_spans_bytes(record, &c.dialect, spans);
        let Some(span) = spans.get(c.index).cloned() else {
            out.data.extend_from_slice(record);
            return false;
        };
        let raw = &record[span.clone()];
        let quote = c.dialect.quote.filter(|&q| raw.first() == Some(&q));
        let text = match quote {
            Some(q) => unquote(raw, q),
            None => Cow::Borrowed(raw),
        };
        let mut field = Out::default();
        if !self.apply(&text, &mut field) {
            out.data.extend_from_slice(record);
            return false;
        }
        out.replacements += field.replacements;
        out.redacted += field.redacted;
        out.data.extend_from_slice(&record[..span.start]);
        let d = &c.dialect;
        let needs_quotes = quote.is_some()
            || field
                .data
                .iter()
                .any(|&b| b == d.delimiter || b == b'\n' || b == b'\r' || Some(b) == d.quote);
        match d.quote.filter(|_| needs_quotes) {
            Some(q) => {
                out.data.push(q);
                let mut names = field.names.into_iter().peekable();
                for (i, &b) in field.data.iter().enumerate() {
                    while let Some((_, kind, value)) = names.next_if(|n| n.0 == i) {
                        out.names.push((out.data.len(), kind, value));
                    }
                    if b == q {
                        out.data.push(q);
                    }
                    out.data.push(b);
                }
                for (_, kind, value) in names {
                    out.names.push((out.data.len(), kind, value));
                }
                out.data.push(q);
            }
            None => {
                let base = out.data.len();
                out.data.extend_from_slice(&field.data);
                out.names
                    .extend(field.names.into_iter().map(|(o, k, v)| (base + o, k, v)));
            }
        }
        out.data.extend_from_slice(&record[span.end..]);
        true
    }

    /// Appends `text` with the rules applied and values redacted to `out`; true if anything
    /// was found.
    fn apply(&self, text: &[u8], out: &mut Out) -> bool {
        let mut current = Cow::Borrowed(text);
        let mut found = 0u64;
        for rule in &self.rules {
            if !rule.regex.is_match(&current) {
                continue;
            }
            let mut n = 0u64;
            let next = if rule.expand {
                rule.regex
                    .replace_all(&current, |caps: &Captures| {
                        n += 1;
                        let mut put = Vec::new();
                        caps.expand(&rule.replacement, &mut put);
                        put
                    })
                    .into_owned()
            } else {
                rule.regex
                    .replace_all(&current, |_: &Captures| {
                        n += 1;
                        rule.replacement.as_slice()
                    })
                    .into_owned()
            };
            found += n;
            current = Cow::Owned(next);
        }
        out.replacements += found;
        let values = self.values(&current);
        out.redacted += values.len() as u64;
        let mut pos = 0;
        for &(start, end, kind) in &values {
            out.data.extend_from_slice(&current[pos..start]);
            out.names
                .push((out.data.len(), kind, current[start..end].to_vec()));
            pos = end;
        }
        out.data.extend_from_slice(&current[pos..]);
        found > 0 || !values.is_empty()
    }

    /// Values to redact in `text`, as (start, end, kind), in order. Each kind looks only
    /// between the values earlier kinds found, as if those were already replaced.
    fn values(&self, text: &[u8]) -> Vec<(usize, usize, u8)> {
        let mut values: Vec<(usize, usize, u8)> = Vec::new();
        for kind in &self.kinds {
            if !kind.regex.is_match(text) {
                continue;
            }
            let mut found = Vec::new();
            let mut from = 0;
            let ends = values
                .iter()
                .map(|&(s, e, _)| (s, e))
                .chain(std::iter::once((text.len(), text.len())));
            for (gap_end, next) in ends {
                for m in kind.regex.find_iter(&text[from..gap_end]) {
                    let value = &text[from + m.start()..from + m.end()];
                    if m.is_empty() || (kind.token && !redact::looks_like_token(value)) {
                        continue;
                    }
                    found.push((from + m.start(), from + m.end(), kind.name));
                }
                from = next;
            }
            if !found.is_empty() {
                values.extend(found);
                values.sort_unstable();
            }
        }
        values
    }
}

/// Writes pieces in order, numbering pseudonyms as they come.
struct Writer<'a> {
    file: Option<BufWriter<File>>,
    /// Each value's number, by a 128-bit hash of its kind and text: about 30 bytes a value,
    /// however long the values are. Two values with one hash would share a pseudonym, which
    /// hides more, never less; at 128 bits it doesn't happen in practice.
    names: HashMap<u128, u64>,
    hashers: (RandomState, RandomState),
    counts: Vec<u64>,
    kind_names: &'a [&'static str],
    summary: Summary,
    encoding: decode::Encoding,
    max_preview: usize,
    preview: &'a Mutex<Vec<Change>>,
}

impl Writer<'_> {
    fn write(&mut self, out: &Out) -> io::Result<()> {
        let s = &mut self.summary;
        s.lines += out.lines;
        s.changed += out.changed;
        s.replacements += out.replacements;
        s.redacted += out.redacted;
        // Each pseudonym, numbered the first time its value is seen.
        let mut resolved = Vec::with_capacity(out.names.len());
        for (_, kind, value) in &out.names {
            let key = u128::from(self.hashers.0.hash_one((kind, value)))
                | (u128::from(self.hashers.1.hash_one((kind, value))) << 64);
            let counts = &mut self.counts;
            let number = *self.names.entry(key).or_insert_with(|| {
                counts[*kind as usize] += 1;
                counts[*kind as usize]
            });
            resolved.push(format!("<{}-{number}>", self.kind_names[*kind as usize]).into_bytes());
        }
        let assemble = |range: Range<usize>| -> Vec<u8> {
            let mut text = Vec::with_capacity(range.len());
            let mut pos = range.start;
            for ((at, _, _), name) in out.names.iter().zip(&resolved) {
                if *at < range.start || *at > range.end {
                    continue;
                }
                text.extend_from_slice(&out.data[pos..*at]);
                text.extend_from_slice(name);
                pos = *at;
            }
            text.extend_from_slice(&out.data[pos..range.end]);
            text
        };
        let room = self
            .max_preview
            .saturating_sub(self.preview.lock().unwrap().len());
        if room > 0 && !out.preview.is_empty() {
            let changes: Vec<Change> = out
                .preview
                .iter()
                .take(room)
                .map(|(line, before, after)| Change {
                    line: *line,
                    before: preview_text(before, self.encoding),
                    after: preview_text(&assemble(after.clone()), self.encoding),
                })
                .collect();
            self.preview.lock().unwrap().extend(changes);
        }
        self.summary.bytes_out +=
            (out.data.len() + resolved.iter().map(Vec::len).sum::<usize>()) as u64;
        if let Some(file) = &mut self.file {
            let mut pos = 0;
            for ((at, _, _), name) in out.names.iter().zip(&resolved) {
                file.write_all(&out.data[pos..*at])?;
                file.write_all(name)?;
                pos = *at;
            }
            file.write_all(&out.data[pos..])?;
        }
        Ok(())
    }

    fn finish(&mut self) -> io::Result<Summary> {
        if let Some(file) = self.file.take() {
            let file = file.into_inner().map_err(|e| e.into_error())?;
            file.sync_all()?;
        }
        self.summary.distinct = self.names.len() as u64;
        Ok(self.summary.clone())
    }
}

/// `OUTPUT.partial`, next to the output so the rename stays on one disk.
pub fn partial_path(output: &Path) -> PathBuf {
    let mut name = output.file_name().unwrap_or_default().to_os_string();
    name.push(".partial");
    output.with_file_name(name)
}

/// Where to write when no output is given: `NAME.replaced.EXT` next to `path` (without
/// `.gz`).
pub fn default_output(path: &Path) -> PathBuf {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let name = name.strip_suffix(".gz").unwrap_or(&name);
    let out = match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => format!("{stem}.replaced.{ext}"),
        _ => format!("{name}.replaced"),
    };
    path.with_file_name(out)
}

fn newlines(b: &[u8]) -> u64 {
    memchr::memchr_iter(b'\n', b).count() as u64
}

/// A quoted field's text: outer quotes removed and doubled quotes made single.
fn unquote(raw: &[u8], q: u8) -> Cow<'_, [u8]> {
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 1;
    loop {
        match memchr::memchr(q, &raw[i..]) {
            Some(p) => {
                out.extend_from_slice(&raw[i..i + p]);
                if raw.get(i + p + 1) == Some(&q) {
                    out.push(q);
                    i += p + 2;
                } else {
                    i += p + 1;
                    break;
                }
            }
            None => {
                out.extend_from_slice(&raw[i..]);
                i = raw.len();
                break;
            }
        }
    }
    out.extend_from_slice(&raw[i..]);
    Cow::Owned(out)
}

fn preview_text(bytes: &[u8], encoding: decode::Encoding) -> String {
    let text = decode::decode_line(bytes, encoding);
    if text.len() <= PREVIEW_TEXT {
        return text.into_owned();
    }
    let mut end = PREVIEW_TEXT;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::{Document, DocumentOptions};
    use crate::redact::Redactor;
    use crate::table;

    fn open(path: &Path) -> (Document, Arc<Snapshot>) {
        let doc = Document::open(path, DocumentOptions::default(), Arc::new(|| {})).unwrap();
        while doc.status().indexing {
            std::thread::sleep(Duration::from_millis(5));
        }
        let snapshot = doc.snapshot();
        (doc, snapshot)
    }

    fn rule(pattern: &str, mode: Mode, ignore_case: bool, replacement: &str) -> Rule {
        Rule {
            query: Query {
                pattern: pattern.into(),
                mode,
                ignore_case,
                invert: false,
            },
            replacement: replacement.into(),
        }
    }

    /// Runs `t` on `snapshot` into a new file and returns its text and the summary.
    fn run_to_string(t: &Transform, snapshot: &Snapshot, dir: &Path) -> (String, Summary) {
        let out = dir.join("out.txt");
        let preview = Mutex::default();
        let summary = t
            .run(
                snapshot,
                Some(&out),
                0,
                &ScanProgress::default(),
                &preview,
                &AtomicBool::new(false),
            )
            .unwrap();
        assert!(!partial_path(&out).exists());
        (std::fs::read_to_string(&out).unwrap(), summary)
    }

    /// Lines of words, numbers, addresses and symbols; some empty, some ending in CR, and no
    /// newline at the end.
    fn sample_text(lines: usize) -> String {
        let words = [
            "alpha", "Error", "ERROR", "x", "$x", "id", "", "3.14", "42.7.9",
        ];
        let mut text = String::new();
        let mut seed = 7u64;
        let mut next = || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) as usize
        };
        for i in 0..lines {
            let n = next() % 6;
            let mut parts = Vec::new();
            for _ in 0..n {
                parts.push(match next() % 12 {
                    0 => format!("10.{}.{}.{}", next() % 3, next() % 256, next() % 256),
                    1 => format!("user{}@example.com", next() % 5),
                    2 => format!("00:1a:2b:3c:4d:{:02x}", next() % 4),
                    3 => format!("tok{:032x}", next() % 3),
                    4 => format!("{}", next() % 1000),
                    k => words[k % words.len()].to_string(),
                });
            }
            text.push_str(&parts.join(" "));
            if i % 17 == 0 {
                text.push(';');
            }
            if i % 23 == 0 {
                text.push('\r');
            }
            if i + 1 < lines {
                text.push('\n');
            }
        }
        text
    }

    #[test]
    fn rules_apply_like_a_line_by_line_reference() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.log");
        let text = sample_text(5000);
        std::fs::write(&path, &text).unwrap();
        let (_doc, snapshot) = open(&path);
        let rules = vec![
            rule(r"(\d+)\.(\d+)", Mode::Regex, false, "$2.$1"),
            rule("$x", Mode::Fixed, false, "y$1"),
            rule("error", Mode::Regex, true, "ERR"),
            rule(r"^(\w+)", Mode::Regex, false, "[$1]"),
            rule(";$", Mode::Regex, false, ""),
            rule("al*a", Mode::Wildcard, false, "A"),
        ];
        // The reference: each line on its own, each rule in turn.
        let reference: Vec<(regex::Regex, &str, bool)> = rules
            .iter()
            .map(|r| {
                let re = regex::RegexBuilder::new(&r.query.to_regex())
                    .case_insensitive(r.query.ignore_case)
                    .build()
                    .unwrap();
                (re, r.replacement.as_str(), r.query.mode == Mode::Regex)
            })
            .collect();
        let (mut want, mut changed, mut replaced) = (Vec::new(), 0, 0);
        for line in text.split('\n') {
            let mut current = line.to_string();
            let mut found = 0;
            for (re, rep, expand) in &reference {
                found += re.find_iter(&current).count();
                current = if *expand {
                    re.replace_all(&current, *rep).into_owned()
                } else {
                    re.replace_all(&current, regex::NoExpand(rep)).into_owned()
                };
            }
            changed += u64::from(found > 0);
            replaced += found as u64;
            want.push(current);
        }
        let want = want.join("\n");
        for part_bytes in [97, 4096, PART_BYTES] {
            let mut t = Transform::new(Spec {
                rules: rules.clone(),
                ..Spec::default()
            })
            .unwrap();
            t.part_bytes = part_bytes;
            let (got, summary) = run_to_string(&t, &snapshot, dir.path());
            assert!(got == want, "parts of {part_bytes} bytes differ");
            assert_eq!(summary.changed, changed);
            assert_eq!(summary.replacements, replaced);
            assert_eq!(summary.lines, 4999);
            assert_eq!(summary.bytes_in, text.len() as u64);
            assert_eq!(summary.bytes_out, want.len() as u64);
        }
    }

    #[test]
    fn redaction_numbers_values_in_file_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.log");
        let text = sample_text(3000);
        std::fs::write(&path, &text).unwrap();
        let (_doc, snapshot) = open(&path);
        let settings = RedactSettings::default();
        let redactor = Redactor::new(&settings).unwrap();
        let want: Vec<String> = text.split('\n').map(|l| redactor.redact(l)).collect();
        let want = want.join("\n");
        let mut t = Transform::new(Spec {
            redact: Some(settings),
            ..Spec::default()
        })
        .unwrap();
        t.part_bytes = 301;
        let (got, summary) = run_to_string(&t, &snapshot, dir.path());
        assert!(got == want, "the redacted text differs");
        assert!(got.contains("<ip-1>") && got.contains("<email-5>") && got.contains("<mac-4>"));
        assert!(got.contains("<token-3>") && !got.contains("<token-4>"));
        assert!(!got.contains("@example.com") && !got.contains("10.1."));
        let distinct: std::collections::HashSet<&str> = got
            .split(['<', '>'])
            .filter(|p| p.contains('-') && p.len() < 12)
            .collect();
        assert_eq!(summary.distinct, distinct.len() as u64);
    }

    #[test]
    fn counting_with_a_preview() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.log");
        std::fs::write(&path, "one\ntwo error\nthree\nError four\nfive ERROR\n").unwrap();
        let (_doc, snapshot) = open(&path);
        let mut t = Transform::new(Spec {
            rules: vec![rule("error", Mode::Fixed, true, "E")],
            ..Spec::default()
        })
        .unwrap();
        t.part_bytes = 8;
        let preview = Mutex::default();
        let summary = t
            .run(
                &snapshot,
                None,
                2,
                &ScanProgress::default(),
                &preview,
                &AtomicBool::new(false),
            )
            .unwrap();
        assert_eq!(
            (summary.lines, summary.changed, summary.replacements),
            (5, 3, 3)
        );
        let preview = preview.into_inner().unwrap();
        assert_eq!(
            preview,
            [
                Change {
                    line: 1,
                    before: "two error".into(),
                    after: "two E".into()
                },
                Change {
                    line: 3,
                    before: "Error four".into(),
                    after: "E four".into()
                },
            ]
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        assert!(Transform::new(Spec::default()).is_err());
        assert!(
            Transform::new(Spec {
                rules: vec![rule("(", Mode::Regex, false, "")],
                ..Spec::default()
            })
            .is_err()
        );
    }

    #[test]
    fn one_column_of_a_csv() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.csv");
        let mut text = String::from("id,note,host\n");
        for i in 0..2000 {
            let note = match i % 4 {
                0 => format!("\"line {i}\nnext line, with \"\"quotes\"\"\""),
                1 => format!("plain line {i}"),
                2 => String::new(),
                _ => format!("\"quoted line {i}\""),
            };
            text.push_str(&format!("{i},{note},line{i}.example.com\r\n"));
        }
        std::fs::write(&path, &text).unwrap();
        let (_doc, snapshot) = open(&path);
        let d = Dialect::default();
        let len = snapshot.index.read().unwrap().scanned_to();
        let records = Arc::new(
            table::scan(
                &snapshot.source,
                len,
                &d,
                &ScanProgress::default(),
                &AtomicBool::new(false),
            )
            .unwrap(),
        );
        let t = Transform::new(Spec {
            rules: vec![rule(r"line (\d+)", Mode::Regex, false, "row, $1")],
            column: Some(Column {
                dialect: d,
                records: records.clone(),
                index: 1,
            }),
            ..Spec::default()
        })
        .unwrap();
        let (got, summary) = run_to_string(&t, &snapshot, dir.path());
        assert_eq!(summary.changed, 1500);
        // Read both files back as tables: only the note column changed.
        let out = dir.path().join("out.txt");
        let (_doc2, snap2) = open(&out);
        let len2 = snap2.index.read().unwrap().scanned_to();
        let records2 = table::scan(
            &snap2.source,
            len2,
            &d,
            &ScanProgress::default(),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(records2.len(), records.len());
        let before = table::read_rows(&snapshot, &records, &d, 0, records.len(), 1 << 20).unwrap();
        let after = table::read_rows(&snap2, &records2, &d, 0, records2.len(), 1 << 20).unwrap();
        let re = regex::Regex::new(r"line (\d+)").unwrap();
        for (b, a) in before.iter().zip(&after) {
            assert_eq!(a.fields.len(), 3);
            assert_eq!(a.fields[0], b.fields[0]);
            assert_eq!(a.fields[2], b.fields[2], "other columns stay");
            let want = if b.record == 0 {
                b.fields[1].clone()
            } else {
                re.replace_all(&b.fields[1], "row, $1").into_owned()
            };
            assert_eq!(a.fields[1], want);
        }
        assert!(got.starts_with(
            "id,note,host\n0,\"row, 0\nnext line, with \"\"quotes\"\"\",line0.example.com\r\n\
             1,\"plain row, 1\",line1.example.com\r\n2,,line2"
        ));
    }

    #[cfg(unix)]
    #[test]
    fn in_place_keeps_permissions_and_cancelling_leaves_nothing() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.log");
        std::fs::write(&path, "a secret\nb\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        let (_doc, snapshot) = open(&path);
        let t = Transform::new(Spec {
            rules: vec![rule("secret", Mode::Fixed, false, "***")],
            ..Spec::default()
        })
        .unwrap();
        let (preview, progress) = (Mutex::default(), ScanProgress::default());
        let cancelled = t.run(
            &snapshot,
            Some(&path),
            0,
            &progress,
            &preview,
            &AtomicBool::new(true),
        );
        assert_eq!(cancelled.unwrap_err().kind(), io::ErrorKind::Interrupted);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "a secret\nb\n");
        t.run(
            &snapshot,
            Some(&path),
            0,
            &progress,
            &preview,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "a ***\nb\n");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o640);
        assert_eq!(progress.bytes.load(Ordering::Relaxed), 11);
    }

    #[test]
    fn output_names() {
        assert_eq!(
            default_output(Path::new("/d/app.log")),
            Path::new("/d/app.replaced.log")
        );
        assert_eq!(
            default_output(Path::new("/d/a.csv.gz")),
            Path::new("/d/a.replaced.csv")
        );
        assert_eq!(
            default_output(Path::new("/d/README")),
            Path::new("/d/README.replaced")
        );
        assert_eq!(
            partial_path(Path::new("/d/x.log")),
            Path::new("/d/x.log.partial")
        );
    }
}
