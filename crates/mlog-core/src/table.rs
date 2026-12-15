//! Delimited tables: CSV, TSV and the like (`docs/architecture.md` section 7).
//!
//! - **Dialect.** The delimiter, quote character and whether the first record is a header,
//!   guessed from the start of the file (`sniff`) and changeable by the user.
//! - **Records.** A record is a line, except where a quoted field holds a newline. `scan` finds
//!   the lines that continue a record (`Records`), in parallel; the file's line index does the
//!   rest, so a table costs nothing more than its text view when no field spans lines.
//! - **Fields.** `split` cuts one record into fields, removing the quotes.

use std::io;
use std::ops::Range;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use serde::{Deserialize, Serialize};

use crate::document::Snapshot;
use crate::source::Source;

/// Delimiters tried when guessing, most likely first.
pub const DELIMITERS: [u8; 4] = *b",\t;|";
/// A quoted field holding more lines than this is taken to start at a stray quote.
pub const MAX_RECORD_LINES: u64 = 10_000;
/// Bytes per part when scanning.
const PART: u64 = 16 << 20;

/// How a delimited file is written.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dialect {
    pub delimiter: u8,
    /// Usually `"`; `None` when fields are never quoted.
    pub quote: Option<u8>,
    /// The first record names the columns.
    pub header: bool,
}

impl Default for Dialect {
    fn default() -> Self {
        Dialect {
            delimiter: b',',
            quote: Some(b'"'),
            header: true,
        }
    }
}

impl Dialect {
    /// The delimiter's name, for menus.
    pub fn delimiter_name(&self) -> String {
        delimiter_name(self.delimiter)
    }
}

pub fn delimiter_name(d: u8) -> String {
    match d {
        b',' => "Comma".into(),
        b'\t' => "Tab".into(),
        b';' => "Semicolon".into(),
        b'|' => "Pipe".into(),
        b' ' => "Space".into(),
        _ => format!("{:?}", char::from(d)),
    }
}

/// The delimiter a file name suggests: `.csv`, `.tsv`, `.tab` (also before `.gz`).
pub fn delimiter_for_name(path: &Path) -> Option<u8> {
    let name = path.file_name()?.to_string_lossy().to_ascii_lowercase();
    let name = name.strip_suffix(".gz").unwrap_or(&name);
    if name.ends_with(".csv") {
        Some(b',')
    } else if name.ends_with(".tsv") || name.ends_with(".tab") {
        Some(b'\t')
    } else {
        None
    }
}

/// True if `path` should open as a table: a `.csv` or `.tsv` name whose start looks like one.
pub fn opens_as_table(path: &Path, sample: &[u8]) -> Option<Dialect> {
    let hint = delimiter_for_name(path)?;
    let dialect = sniff(sample, Some(hint));
    (column_count(sample, &dialect) > 1).then_some(dialect)
}

/// Guesses the dialect from the start of a file. `hint` is the delimiter the name suggests,
/// preferred when others fit as well.
pub fn sniff(sample: &[u8], hint: Option<u8>) -> Dialect {
    let quote = Some(b'"');
    let mut best: Option<(u64, u8)> = None;
    let mut candidates = DELIMITERS.to_vec();
    if let Some(h) = hint {
        candidates.retain(|&d| d != h);
        candidates.insert(0, h);
    }
    for d in candidates {
        let dialect = Dialect {
            delimiter: d,
            quote,
            header: false,
        };
        let counts = field_counts(sample, &dialect, 200);
        if counts.is_empty() {
            continue;
        }
        // Records that have the commonest number of fields, if that number is above one.
        let mut tally: Vec<(usize, u64)> = Vec::new();
        for &n in &counts {
            match tally.iter_mut().find(|(m, _)| *m == n) {
                Some((_, c)) => *c += 1,
                None => tally.push((n, 1)),
            }
        }
        let (fields, agree) = tally.iter().copied().max_by_key(|&(n, c)| (c, n)).unwrap();
        if fields < 2 {
            continue;
        }
        // Consistency first, then more columns.
        let score = agree * 1000 / counts.len() as u64 * 100 + fields.min(99) as u64;
        if best.is_none_or(|(s, _)| score > s) {
            best = Some((score, d));
        }
    }
    let delimiter = best.map_or(hint.unwrap_or(b','), |(_, d)| d);
    let mut dialect = Dialect {
        delimiter,
        quote,
        header: false,
    };
    dialect.header = looks_like_header(sample, &dialect);
    dialect
}

/// Fields per record for the first `max` complete records of `sample`.
fn field_counts(sample: &[u8], d: &Dialect, max: usize) -> Vec<usize> {
    let mut counts = Vec::new();
    let mut fields = Vec::new();
    for record in sample_records(sample, d).take(max) {
        split(&String::from_utf8_lossy(record), d, &mut fields);
        counts.push(fields.len());
    }
    counts
}

/// Fields in the first complete record of `sample`.
pub fn column_count(sample: &[u8], d: &Dialect) -> usize {
    let mut fields = Vec::new();
    match sample_records(sample, d).next() {
        Some(r) => {
            split(&String::from_utf8_lossy(r), d, &mut fields);
            fields.len()
        }
        None => 0,
    }
}

/// Complete records at the start of `sample` (a cut-off last record is left out).
fn sample_records<'a>(sample: &'a [u8], d: &Dialect) -> impl Iterator<Item = &'a [u8]> + 'a {
    let d = *d;
    let mut at = 0;
    std::iter::from_fn(move || {
        if at >= sample.len() {
            return None;
        }
        let end = record_end(&sample[at..], &d)?;
        let record = &sample[at..at + end];
        at += end + 1;
        Some(record)
    })
}

/// Where the record at the start of `bytes` ends (its newline), if it ends within them.
fn record_end(bytes: &[u8], d: &Dialect) -> Option<usize> {
    let mut inside = false;
    let mut field_start = true;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if inside {
            if Some(b) == d.quote {
                if bytes.get(i + 1) == Some(&b) {
                    i += 1;
                } else {
                    inside = false;
                }
            }
        } else if b == b'\n' {
            return Some(i);
        } else if field_start && Some(b) == d.quote {
            inside = true;
        }
        field_start = !inside && b == d.delimiter;
        i += 1;
    }
    None
}

/// A header row has distinct, non-empty names that aren't numbers, and differs from the rows
/// after it: some column holds numbers below, or its names don't recur.
fn looks_like_header(sample: &[u8], d: &Dialect) -> bool {
    let mut records = sample_records(sample, d);
    let Some(first) = records.next() else {
        return false;
    };
    let mut names = Vec::new();
    split(&String::from_utf8_lossy(first), d, &mut names);
    let number = |s: &str| s.trim().parse::<f64>().is_ok();
    if names.iter().any(|n| n.trim().is_empty() || number(n)) {
        return false;
    }
    let mut sorted: Vec<&String> = names.iter().collect();
    sorted.sort();
    sorted.dedup();
    if sorted.len() != names.len() {
        return false;
    }
    let rows: Vec<Vec<String>> = records
        .take(50)
        .map(|r| {
            let mut fields = Vec::new();
            split(&String::from_utf8_lossy(r), d, &mut fields);
            fields
        })
        .collect();
    if rows.is_empty() {
        return true;
    }
    let numeric_below = (0..names.len()).any(|c| {
        let values: Vec<&String> = rows.iter().filter_map(|r| r.get(c)).collect();
        !values.is_empty() && values.iter().filter(|v| number(v)).count() * 2 > values.len()
    });
    let repeated = rows
        .iter()
        .any(|r| r.iter().zip(&names).any(|(v, n)| v == n));
    numeric_below || !repeated
}

/// Cuts a record into fields: quotes removed, doubled quotes made single, a trailing CR
/// dropped. A quote opens a field only at its start; elsewhere it is text.
pub fn split(record: &str, d: &Dialect, out: &mut Vec<String>) {
    out.clear();
    let record = record.strip_suffix('\r').unwrap_or(record);
    let b = record.as_bytes();
    let mut i = 0;
    loop {
        let mut field = String::new();
        if let Some(q) = d.quote
            && b.get(i) == Some(&q)
        {
            // Quoted: up to the closing quote, then anything before the delimiter.
            i += 1;
            let mut from = i;
            loop {
                match memchr::memchr(q, &b[i..]) {
                    Some(p) => {
                        field.push_str(&record[from..i + p]);
                        if b.get(i + p + 1) == Some(&q) {
                            field.push(char::from(q));
                            i += p + 2;
                            from = i;
                        } else {
                            i += p + 1;
                            break;
                        }
                    }
                    None => {
                        // Unclosed: the rest of the record.
                        field.push_str(&record[from..]);
                        i = b.len();
                        break;
                    }
                }
            }
            let end = memchr::memchr(d.delimiter, &b[i..]).map_or(b.len(), |p| i + p);
            field.push_str(&record[i..end]);
            i = end;
        } else {
            let end = memchr::memchr(d.delimiter, &b[i..]).map_or(b.len(), |p| i + p);
            field.push_str(&record[i..end]);
            i = end;
        }
        out.push(field);
        if i >= b.len() {
            return;
        }
        i += 1; // the delimiter
        if i == b.len() {
            out.push(String::new());
            return;
        }
    }
}

/// The record boundaries of a file: which lines continue the record above them.
#[derive(Clone, Debug, Default)]
pub struct Records {
    /// Lines (from 0) inside a quoted field that began on an earlier line, sorted.
    pub(crate) continuation: Vec<u64>,
    /// Lines in the part of the file scanned.
    lines: u64,
    /// Bytes scanned: where the last record ends.
    pub bytes: u64,
    /// Quotes taken as text because the field they opened never closed.
    pub stray_quotes: u64,
}

impl Records {
    /// Every line is a record (no field spans lines).
    pub fn lines_only(lines: u64) -> Records {
        Records {
            lines,
            ..Records::default()
        }
    }

    pub fn len(&self) -> u64 {
        self.lines - self.continuation.len() as u64
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Lines that hold records.
    pub fn lines(&self) -> u64 {
        self.lines
    }

    /// Records with more than one line.
    pub fn multiline(&self) -> bool {
        !self.continuation.is_empty()
    }

    /// Continuation lines at or before `line`.
    fn continued_through(&self, line: u64) -> u64 {
        self.continuation.partition_point(|&c| c <= line) as u64
    }

    /// The first line of record `record`.
    pub fn first_line(&self, record: u64) -> u64 {
        // The line L with L - (continuations at or before L) == record that isn't one.
        let mut k = 0;
        loop {
            let l = record + k;
            let n = self.continued_through(l);
            if n == k {
                return l;
            }
            k = n;
        }
    }

    /// The lines of record `record`.
    pub fn lines_of(&self, record: u64) -> Range<u64> {
        let first = self.first_line(record);
        let mut end = first + 1;
        let mut i = self.continuation.partition_point(|&c| c <= first);
        while self.continuation.get(i) == Some(&end) {
            end += 1;
            i += 1;
        }
        first..end.min(self.lines.max(first + 1))
    }

    /// The record that `line` is part of.
    pub fn record_of_line(&self, line: u64) -> u64 {
        line - self.continued_through(line)
    }

    pub fn memory_bytes(&self) -> usize {
        self.continuation.capacity() * 8
    }
}

/// How far a scan has got.
#[derive(Default)]
pub struct ScanProgress {
    pub bytes: AtomicU64,
    pub total: AtomicU64,
}

/// What one part of the file holds, scanned as if it began outside a quoted field.
struct Part {
    start: u64,
    end: u64,
    newlines: u64,
    /// Continuation lines, counted from the part's first line.
    continuation: Vec<u64>,
    ends_inside: bool,
    stray: u64,
    /// Scanned as starting inside a field, which didn't close within `MAX_RECORD_LINES`.
    gave_up: bool,
}

/// Finds the record boundaries of the first `len` bytes of `source` (which should end at a line
/// end, or at the end of the file). Parts are scanned in parallel; one that turns out to start
/// inside a quoted field is scanned again.
pub fn scan(
    source: &Source,
    len: u64,
    d: &Dialect,
    progress: &ScanProgress,
    cancel: &AtomicBool,
) -> io::Result<Records> {
    progress.total.store(len, Ordering::Relaxed);
    let Some(q) = d.quote else {
        // Without quotes every line is a record.
        let mut lines = 0u64;
        let mut buf = vec![0u8; 4 << 20];
        let mut at = 0;
        while at < len {
            let n = source.read_uncached(at, &mut buf[..(len - at).min(4 << 20) as usize])?;
            if n == 0 {
                break;
            }
            lines += count(&buf[..n], b'\n');
            at += n as u64;
            progress.bytes.store(at, Ordering::Relaxed);
        }
        let last_unterminated = len > 0 && {
            let mut b = [0u8];
            source.read_uncached(len - 1, &mut b)? == 1 && b[0] != b'\n'
        };
        let mut records = Records::lines_only(lines + u64::from(last_unterminated));
        records.bytes = len;
        return Ok(records);
    };
    // Parts end just after a newline.
    let mut bounds = vec![0u64];
    let mut probe = vec![0u8; 64 << 10];
    let mut at = PART;
    while at < len {
        let n = source.read_uncached(at, &mut probe)?;
        match memchr::memchr(b'\n', &probe[..n]) {
            Some(p) => {
                let b = at + p as u64 + 1;
                if b < len {
                    bounds.push(b);
                }
                at = b + PART;
            }
            None => at += n.max(1) as u64,
        }
    }
    bounds.push(len);
    let ranges: Vec<(u64, u64)> = bounds.windows(2).map(|w| (w[0], w[1])).collect();
    let next = AtomicUsize::new(0);
    let parts: Mutex<Vec<Part>> = Mutex::default();
    let error: Mutex<Option<io::Error>> = Mutex::default();
    std::thread::scope(|s| {
        for _ in 0..threads().min(ranges.len()) {
            s.spawn(|| {
                let mut buf = Vec::new();
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= ranges.len() || cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    let (start, end) = ranges[i];
                    match read_part(source, start, end, &mut buf) {
                        Ok(()) => {
                            let part = scan_part(&buf, start, end, q, d.delimiter, false);
                            progress.bytes.fetch_add(end - start, Ordering::Relaxed);
                            parts.lock().unwrap().push(part);
                        }
                        Err(e) => {
                            error.lock().unwrap().get_or_insert(e);
                            return;
                        }
                    }
                }
            });
        }
    });
    if let Some(e) = error.into_inner().unwrap() {
        return Err(e);
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
    }
    let mut parts = parts.into_inner().unwrap();
    parts.sort_by_key(|p| p.start);
    let mut records = Records::default();
    let mut line = 0u64;
    let mut inside = false;
    let mut buf = Vec::new();
    for mut part in parts {
        if inside {
            read_part(source, part.start, part.end, &mut buf)?;
            let again = scan_part(&buf, part.start, part.end, q, d.delimiter, true);
            if again.gave_up {
                records.stray_quotes += 1;
            } else {
                part = again;
            }
        }
        records
            .continuation
            .extend(part.continuation.iter().map(|c| line + c));
        records.stray_quotes += part.stray;
        line += part.newlines;
        inside = part.ends_inside;
    }
    let last_unterminated = len > 0 && {
        let mut b = [0u8];
        source.read_uncached(len - 1, &mut b)? == 1 && b[0] != b'\n'
    };
    records.lines = line + u64::from(last_unterminated);
    records.bytes = len;
    records.continuation.shrink_to_fit();
    Ok(records)
}

fn read_part(source: &Source, start: u64, end: u64, buf: &mut Vec<u8>) -> io::Result<()> {
    buf.resize((end - start) as usize, 0);
    let mut got = 0;
    while got < buf.len() {
        let n = source.read_uncached(start + got as u64, &mut buf[got..])?;
        if n == 0 {
            break;
        }
        got += n;
    }
    buf.truncate(got);
    Ok(())
}

/// Scans one part. `inside`: whether it begins inside a quoted field.
fn scan_part(b: &[u8], start: u64, end: u64, q: u8, delimiter: u8, inside: bool) -> Part {
    let mut part = Part {
        start,
        end,
        newlines: 0,
        continuation: Vec::new(),
        ends_inside: false,
        stray: 0,
        gave_up: false,
    };
    let started_inside = inside;
    let mut inside = inside;
    if inside {
        part.continuation.push(0);
    }
    // Where the open quoted field began: byte, line, continuations recorded before it.
    let mut opened: Option<(usize, u64, usize)> = inside.then_some((0, 0, 0));
    let mut i = 0;
    let mut line = 0u64;
    while i < b.len() {
        if !inside {
            let Some(p) = memchr::memchr(q, &b[i..]).map(|p| i + p) else {
                line += count(&b[i..], b'\n');
                break;
            };
            line += count(&b[i..p], b'\n');
            let field_start = p == 0 || b[p - 1] == delimiter || b[p - 1] == b'\n';
            if field_start {
                inside = true;
                opened = Some((p, line, part.continuation.len()));
            }
            i = p + 1;
        } else {
            let close = memchr::memchr(q, &b[i..]).map(|p| i + p);
            let upto = close.unwrap_or(b.len());
            for nl in memchr::memchr_iter(b'\n', &b[i..upto]) {
                line += 1;
                if i + nl + 1 < b.len() {
                    part.continuation.push(line);
                }
            }
            // A field this long most likely began at a stray quote: take it as text.
            if let Some((at, open_line, kept)) = opened
                && line - open_line > MAX_RECORD_LINES
            {
                if started_inside && kept == 0 {
                    // The field began in an earlier part; the caller keeps the plain scan.
                    part.gave_up = true;
                    return part;
                }
                part.continuation.truncate(kept);
                part.stray += 1;
                line = open_line;
                inside = false;
                opened = None;
                i = at + 1;
                continue;
            }
            match close {
                Some(p) if b.get(p + 1) == Some(&q) => i = p + 2,
                Some(p) => {
                    inside = false;
                    opened = None;
                    i = p + 1;
                }
                None => {
                    i = b.len();
                }
            }
        }
    }
    part.newlines = line;
    part.ends_inside = inside;
    part
}

/// Occurrences of `byte` in `bytes` (vectorised by the compiler).
fn count(bytes: &[u8], byte: u8) -> u64 {
    bytes.iter().filter(|&&b| b == byte).count() as u64
}

pub(crate) fn threads() -> usize {
    std::thread::available_parallelism()
        .map_or(4, |n| n.get())
        .clamp(1, 16)
}

/// One record cut into fields.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Row {
    /// Record number from 0, counting the header.
    pub record: u64,
    /// The record's first line, from 0.
    pub line: u64,
    pub fields: Vec<String>,
    /// A line of the record was longer than the limit, so its last field is cut.
    pub cut: bool,
}

/// Reads records `first..first + count` (fewer at the end), each line cut at `max_line` bytes.
pub fn read_rows(
    snapshot: &Snapshot,
    records: &Records,
    d: &Dialect,
    first: u64,
    count: u64,
    max_line: usize,
) -> io::Result<Vec<Row>> {
    let end = (first + count).min(records.len());
    if first >= end {
        return Ok(Vec::new());
    }
    let first_line = records.first_line(first);
    let last = records.lines_of(end - 1);
    let lines = snapshot.lines(first_line, last.end - first_line, max_line)?;
    let mut rows = Vec::with_capacity((end - first) as usize);
    let mut at = 0usize;
    let mut text = String::new();
    for record in first..end {
        let span = records.lines_of(record);
        let n = (span.end - span.start) as usize;
        let Some(part) = lines.get(at..(at + n).min(lines.len())) else {
            break;
        };
        at += n;
        text.clear();
        let mut cut = false;
        for (i, l) in part.iter().enumerate() {
            if i > 0 {
                text.push('\n');
            }
            text.push_str(&l.text);
            cut |= l.truncated;
        }
        let mut fields = Vec::new();
        split(&text, d, &mut fields);
        rows.push(Row {
            record,
            line: span.start,
            fields,
            cut,
        });
    }
    Ok(rows)
}

/// Column widths in characters for display: from the header and a sample of rows, the 90th
/// percentile of each column's lengths, widened to fit its longest value up to 16 characters,
/// between `min` and `max`.
pub fn column_widths(
    header: &[String],
    rows: &[Vec<String>],
    min: usize,
    max: usize,
) -> Vec<usize> {
    let columns = rows
        .iter()
        .map(Vec::len)
        .chain([header.len()])
        .max()
        .unwrap_or(0);
    (0..columns)
        .map(|c| {
            let mut lengths: Vec<usize> = rows
                .iter()
                .filter_map(|r| r.get(c))
                .map(|v| v.lines().next().unwrap_or("").chars().count())
                .collect();
            lengths.sort_unstable();
            let p90 = lengths
                .get(lengths.len().saturating_sub(1) * 9 / 10)
                .copied()
                .unwrap_or(0);
            // Short values (ids, codes) fit whole, however rare the longest.
            let longest = lengths.last().copied().unwrap_or(0).min(16);
            let name = header.get(c).map_or(0, |h| h.chars().count());
            p90.max(longest).max(name).clamp(min, max)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(record: &str, d: &Dialect) -> Vec<String> {
        let mut out = Vec::new();
        split(record, d, &mut out);
        out
    }

    #[test]
    fn splits_quoted_fields() {
        let d = Dialect::default();
        assert_eq!(fields("a,b,c", &d), ["a", "b", "c"]);
        assert_eq!(fields("a,,c,", &d), ["a", "", "c", ""]);
        assert_eq!(
            fields("\"x, y\",\"say \"\"hi\"\"\",z\r", &d),
            ["x, y", "say \"hi\"", "z"]
        );
        assert_eq!(fields("\"two\nlines\",2", &d), ["two\nlines", "2"]);
        // A quote inside a field is text.
        assert_eq!(fields("5\" screen,ok", &d), ["5\" screen", "ok"]);
        assert_eq!(fields("", &d), [""]);
        let tsv = Dialect {
            delimiter: b'\t',
            ..d
        };
        assert_eq!(fields("a\tb,c\t", &tsv), ["a", "b,c", ""]);
    }

    #[test]
    fn sniffs_dialects() {
        let csv = b"id,name,score\n1,alpha,3.5\n2,\"beta, gamma\",4\n3,delta,1\n";
        assert_eq!(
            sniff(csv, None),
            Dialect {
                delimiter: b',',
                quote: Some(b'"'),
                header: true
            }
        );
        let tsv = b"host\tstatus\tms\nweb1\tok\t12\nweb2\tslow, very\t900\n";
        let d = sniff(tsv, None);
        assert_eq!((d.delimiter, d.header), (b'\t', true));
        let semi = b"1;2;3\n4;5;6\n7;8;9\n";
        let d = sniff(semi, None);
        assert_eq!((d.delimiter, d.header), (b';', false));
        // Names repeated below aren't a header.
        let repeated = b"a|b\na|b\na|b\n";
        assert!(!sniff(repeated, None).header);
        assert_eq!(sniff(repeated, None).delimiter, b'|');
        // A log isn't a table.
        let log = b"2026-01-01 INFO started\n2026-01-01 WARN slow\n";
        assert!(opens_as_table(Path::new("app.log"), log).is_none());
        assert!(opens_as_table(Path::new("t.csv"), csv).is_some());
    }

    fn scan_text(text: &str, part: Option<usize>) -> Records {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.csv");
        std::fs::write(&path, text).unwrap();
        let source = Source::open(&path).unwrap();
        let d = Dialect::default();
        match part {
            None => scan(
                &source,
                text.len() as u64,
                &d,
                &ScanProgress::default(),
                &AtomicBool::new(false),
            )
            .unwrap(),
            // Cut into small parts at line ends, the way `scan` cuts big files.
            Some(size) => {
                let b = text.as_bytes();
                let mut bounds = vec![0];
                let mut at = size;
                while at < b.len() {
                    match memchr::memchr(b'\n', &b[at..]) {
                        Some(p) if at + p + 1 < b.len() => {
                            bounds.push(at + p + 1);
                            at += p + 1 + size;
                        }
                        _ => break,
                    }
                }
                bounds.push(b.len());
                let mut records = Records::default();
                let mut line = 0;
                let mut inside = false;
                for w in bounds.windows(2) {
                    let bytes = &b[w[0]..w[1]];
                    let mut p = scan_part(bytes, w[0] as u64, w[1] as u64, b'"', b',', false);
                    if inside {
                        p = scan_part(bytes, w[0] as u64, w[1] as u64, b'"', b',', true);
                    }
                    records
                        .continuation
                        .extend(p.continuation.iter().map(|c| line + c));
                    line += p.newlines;
                    inside = p.ends_inside;
                }
                records.lines = line + u64::from(!text.ends_with('\n') && !text.is_empty());
                records
            }
        }
    }

    #[test]
    fn records_span_quoted_newlines() {
        let text = "id,note\n1,plain\n2,\"two\nlines\"\n3,\"three\n\nlines\"\n4,\"a \"\"quote\"\"\nhere\"\n5,end";
        for part in [None, Some(3), Some(9)] {
            let r = scan_text(text, part);
            assert_eq!(r.lines(), 10, "{part:?}");
            assert_eq!(r.continuation, [3, 5, 6, 8], "{part:?}");
            assert_eq!(r.len(), 6);
            assert_eq!(r.lines_of(0), 0..1);
            assert_eq!(r.lines_of(2), 2..4);
            assert_eq!(r.lines_of(3), 4..7);
            assert_eq!(r.lines_of(4), 7..9);
            assert_eq!(r.lines_of(5), 9..10);
            assert_eq!(r.record_of_line(6), 3);
            assert_eq!(r.record_of_line(7), 4);
        }
        // Quotes inside an unquoted field don't open one.
        let r = scan_text("size,ok\n5\" screen,yes\n6\" screen,no\n", None);
        assert_eq!((r.len(), r.multiline()), (3, false));
    }

    #[test]
    fn a_stray_quote_does_not_swallow_the_file() {
        let mut text = String::from("a,b\n\"unclosed,1\n");
        for i in 0..(MAX_RECORD_LINES + 50) {
            text.push_str(&format!("{i},x\n"));
        }
        let r = scan_text(&text, None);
        assert_eq!(r.stray_quotes, 1);
        assert_eq!(r.len(), r.lines());
    }

    /// Records agree with the `csv` crate on generated data with quoted newlines.
    #[test]
    fn records_match_a_reference_reader() {
        let mut text = String::from("id,comment,value\n");
        for i in 0..3000u32 {
            let comment = match i % 7 {
                0 => "\"has, comma\"".to_string(),
                1 => format!("\"line one\nline {i}\""),
                2 => "\"say \"\"x\"\"\"".to_string(),
                3 => "\"a\n\nb\"".to_string(),
                _ => format!("plain {i}"),
            };
            text.push_str(&format!("{i},{comment},{}\n", i * 3));
        }
        let expected: Vec<csv::StringRecord> = csv::ReaderBuilder::new()
            .has_headers(false)
            .from_reader(text.as_bytes())
            .records()
            .map(Result::unwrap)
            .collect();
        for part in [None, Some(100), Some(1000)] {
            let r = scan_text(&text, part);
            assert_eq!(r.len(), expected.len() as u64);
            let lines: Vec<&str> = text.lines().collect();
            for (n, want) in expected.iter().enumerate().step_by(37) {
                let span = r.lines_of(n as u64);
                let record = lines[span.start as usize..span.end as usize].join("\n");
                let got = fields(&record, &Dialect::default());
                assert_eq!(got, want.iter().collect::<Vec<_>>(), "record {n}");
            }
        }
    }

    #[test]
    fn widths_from_samples() {
        let header = vec!["id".to_string(), "description".to_string()];
        let rows: Vec<Vec<String>> = (0..10)
            .map(|i| vec![i.to_string(), "x".repeat(if i == 9 { 200 } else { 5 })])
            .collect();
        assert_eq!(column_widths(&header, &rows, 3, 40), [3, 16]);
        let rows: Vec<Vec<String>> = (0..10).map(|i| vec![format!("{}", i * 1000)]).collect();
        assert_eq!(column_widths(&header, &rows, 3, 40)[0], 4);
    }
}
