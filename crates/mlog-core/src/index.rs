//! The sparse record index: the byte offset of every 64th record, enough to find any record
//! with one jump and a short forward scan (`docs/architecture.md`, section 5.2).
//!
//! Records are lines for now, ending in LF (CRLF works: callers strip the CR). The CSV and XML
//! boundary scanners (M9) will plug in here.

use std::io;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{RwLock, mpsc};

use crate::source::Source;

/// A checkpoint is stored for every `CHECKPOINT_INTERVAL`-th record: 0.125 bytes per line.
pub const CHECKPOINT_INTERVAL: u64 = 64;

/// Bytes read per step when indexing.
pub const SCAN_CHUNK: usize = 4 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct RecordIndex {
    /// `checkpoints[k]` is the byte offset where record `k * CHECKPOINT_INTERVAL` starts.
    checkpoints: Vec<u64>,
    /// Records ended by a newline.
    complete: u64,
    /// Every byte before this offset has been scanned.
    scanned_to: u64,
    /// Where the record after the last newline starts. Bytes from here to `scanned_to` are an
    /// unterminated last line, which is shown, and re-scanned when the file grows.
    tail_start: u64,
    /// The longest record seen, in bytes, excluding its newline.
    longest: u64,
}

impl Default for RecordIndex {
    fn default() -> Self {
        RecordIndex {
            checkpoints: vec![0],
            complete: 0,
            scanned_to: 0,
            tail_start: 0,
            longest: 0,
        }
    }
}

impl RecordIndex {
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of records, counting an unterminated last line.
    pub fn len(&self) -> u64 {
        self.complete + u64::from(self.scanned_to > self.tail_start)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn scanned_to(&self) -> u64 {
        self.scanned_to
    }

    pub fn longest(&self) -> u64 {
        self.longest
    }

    /// Lines ended by a newline. An unterminated last line is not counted.
    pub fn complete_lines(&self) -> u64 {
        self.complete
    }

    /// Where the line after the last newline starts: the end of the complete lines.
    pub fn complete_end(&self) -> u64 {
        self.tail_start
    }

    /// The last checkpoint at or before byte `offset`: a line number and where it starts.
    pub fn checkpoint_before(&self, offset: u64) -> (u64, u64) {
        let k = self
            .checkpoints
            .partition_point(|&start| start <= offset)
            .max(1)
            - 1;
        (k as u64 * CHECKPOINT_INTERVAL, self.checkpoints[k])
    }

    /// The first checkpoint after byte `offset`, if any.
    pub fn checkpoint_after(&self, offset: u64) -> Option<(u64, u64)> {
        let k = self.checkpoints.partition_point(|&start| start <= offset);
        self.checkpoints
            .get(k)
            .map(|&start| (k as u64 * CHECKPOINT_INTERVAL, start))
    }

    /// The checkpoint for line `line` rounded down to a multiple of the interval: a line
    /// number and where it starts.
    pub fn checkpoint_for_line(&self, line: u64) -> (u64, u64) {
        let k = ((line / CHECKPOINT_INTERVAL) as usize).min(self.checkpoints.len() - 1);
        (k as u64 * CHECKPOINT_INTERVAL, self.checkpoints[k])
    }

    /// Heap memory used by the index.
    pub fn memory_bytes(&self) -> usize {
        self.checkpoints.capacity() * std::mem::size_of::<u64>()
    }

    /// Adds the next `chunk` of the file, which must start where the previous one ended.
    pub fn absorb(&mut self, offset: u64, chunk: &[u8]) {
        assert_eq!(offset, self.scanned_to, "chunks must be contiguous");
        let mut tail_start = self.tail_start;
        let mut complete = self.complete;
        let mut longest = self.longest;
        for pos in memchr::memchr_iter(b'\n', chunk) {
            let end = offset + pos as u64;
            longest = longest.max(end - tail_start);
            tail_start = end + 1;
            complete += 1;
            if complete.is_multiple_of(CHECKPOINT_INTERVAL) {
                self.checkpoints.push(tail_start);
            }
        }
        self.scanned_to = offset + chunk.len() as u64;
        self.longest = longest.max(self.scanned_to - tail_start);
        self.tail_start = tail_start;
        self.complete = complete;
    }

    /// The byte range of record `n` (zero-based), excluding its newline. A trailing CR is
    /// included; display code strips it.
    pub fn range(&self, n: u64, source: &Source) -> io::Result<Option<Range<u64>>> {
        Ok(self.ranges(n, 1, source)?.pop())
    }

    /// The byte ranges of up to `count` records starting at record `first`. Costs one
    /// checkpoint jump plus a forward scan, so fetching a screenful at once is cheap.
    pub fn ranges(&self, first: u64, count: u64, source: &Source) -> io::Result<Vec<Range<u64>>> {
        let len = self.len();
        if first >= len || count == 0 {
            return Ok(Vec::new());
        }
        let count = count.min(len - first);
        let limit = self.scanned_to;
        let checkpoint = (first / CHECKPOINT_INTERVAL) as usize;
        let mut scanner = NewlineScanner::new(source, self.checkpoints[checkpoint], limit);
        for _ in 0..first % CHECKPOINT_INTERVAL {
            scanner.next_newline()?;
        }
        let mut ranges = Vec::with_capacity(count as usize);
        for _ in 0..count {
            let start = scanner.pos;
            let end = scanner.next_newline()?.unwrap_or(limit);
            ranges.push(start..end);
        }
        Ok(ranges)
    }

    /// The record that contains byte `offset`, if the offset has been indexed.
    pub fn record_at(&self, offset: u64, source: &Source) -> io::Result<Option<u64>> {
        if offset >= self.scanned_to {
            return Ok(None);
        }
        let checkpoint = self.checkpoints.partition_point(|&start| start <= offset) - 1;
        let mut record = checkpoint as u64 * CHECKPOINT_INTERVAL;
        let mut scanner = NewlineScanner::new(source, self.checkpoints[checkpoint], offset);
        while scanner.next_newline()?.is_some() {
            record += 1;
        }
        Ok(Some(record))
    }
}

/// Finds newlines forward from a position through the block cache, stopping at `limit`.
struct NewlineScanner<'a> {
    source: &'a Source,
    pos: u64,
    limit: u64,
    buf: [u8; 8192],
    /// The buffer holds bytes from `buf_start` to `buf_start + buf_len`.
    buf_start: u64,
    buf_len: usize,
}

impl<'a> NewlineScanner<'a> {
    fn new(source: &'a Source, pos: u64, limit: u64) -> Self {
        NewlineScanner {
            source,
            pos,
            limit,
            buf: [0; 8192],
            buf_start: pos,
            buf_len: 0,
        }
    }

    /// Returns the offset of the next newline before `limit` and moves past it, or `None` if
    /// there is none (the scanner then sits at `limit`).
    fn next_newline(&mut self) -> io::Result<Option<u64>> {
        loop {
            if self.pos >= self.limit {
                return Ok(None);
            }
            let buf_end = self.buf_start + self.buf_len as u64;
            if self.pos >= buf_end {
                let want = (self.limit - self.pos).min(self.buf.len() as u64) as usize;
                let n = self.source.read_at(self.pos, &mut self.buf[..want])?;
                if n == 0 {
                    // The file shrank under us. Treat what we have as the end.
                    self.limit = self.pos;
                    return Ok(None);
                }
                self.buf_start = self.pos;
                self.buf_len = n;
                continue;
            }
            let from = (self.pos - self.buf_start) as usize;
            match memchr::memchr(b'\n', &self.buf[from..self.buf_len]) {
                Some(i) => {
                    let newline = self.pos + i as u64;
                    self.pos = newline + 1;
                    return Ok(Some(newline));
                }
                None => self.pos = buf_end,
            }
        }
    }
}

/// Outcome of [`extend`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Extended {
    /// Indexed up to the requested end.
    Done,
    /// The file ended early: it shrank while being indexed.
    ShortRead,
    Cancelled,
}

/// Buffers in flight between the reading thread and the scanning thread.
const SCAN_BUFFERS: usize = 3;

/// A chunk read by the reader thread: its offset, the buffer, and how many bytes are valid.
type Chunk = io::Result<(u64, Vec<u8>, usize)>;

/// Indexes from where `index` stopped up to byte `to`, reading large uncached chunks.
///
/// A helper thread reads the next chunk while this one scans the current chunk, so the cost
/// of copying from the page cache overlaps with scanning. The write lock is held only while
/// each chunk is absorbed, so readers see progress at once. `on_progress` receives the new
/// indexed length after each chunk.
pub fn extend(
    index: &RwLock<RecordIndex>,
    source: &Source,
    to: u64,
    cancel: &AtomicBool,
    mut on_progress: impl FnMut(u64),
) -> io::Result<Extended> {
    let start = index.read().unwrap().scanned_to();
    if start >= to {
        return Ok(Extended::Done);
    }
    std::thread::scope(|scope| {
        let (full_tx, full_rx) = mpsc::sync_channel::<Chunk>(SCAN_BUFFERS);
        let (empty_tx, empty_rx) = mpsc::channel::<Vec<u8>>();
        for _ in 0..SCAN_BUFFERS {
            empty_tx.send(vec![0u8; SCAN_CHUNK]).unwrap();
        }
        // The reader stops when it reaches `to`, on cancel, at end of file, on an error, or
        // when this function returns and drops its end of the channels.
        scope.spawn(move || {
            let mut offset = start;
            while offset < to && !cancel.load(Ordering::Relaxed) {
                let Ok(mut buf) = empty_rx.recv() else { return };
                let want = (to - offset).min(SCAN_CHUNK as u64) as usize;
                let chunk = source
                    .read_uncached(offset, &mut buf[..want])
                    .map(|n| (offset, buf, n));
                let stop = !matches!(chunk, Ok((_, _, n)) if n > 0);
                if let Ok((_, _, n)) = &chunk {
                    offset += *n as u64;
                }
                if full_tx.send(chunk).is_err() || stop {
                    return;
                }
            }
        });

        let mut reached = start;
        for chunk in full_rx {
            let (offset, buf, n) = chunk?;
            if n == 0 {
                return Ok(Extended::ShortRead);
            }
            index.write().unwrap().absorb(offset, &buf[..n]);
            reached = offset + n as u64;
            on_progress(reached);
            if cancel.load(Ordering::Relaxed) {
                return Ok(Extended::Cancelled);
            }
            let _ = empty_tx.send(buf);
        }
        Ok(if reached >= to {
            Extended::Done
        } else {
            Extended::Cancelled
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    use proptest::prelude::*;

    fn indexed(data: &[u8], chunk: usize) -> (tempfile::NamedTempFile, Source, RecordIndex) {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(data).unwrap();
        file.flush().unwrap();
        let source = Source::open(file.path()).unwrap();
        let mut index = RecordIndex::new();
        for (i, piece) in data.chunks(chunk.max(1)).enumerate() {
            index.absorb((i * chunk.max(1)) as u64, piece);
        }
        (file, source, index)
    }

    /// The reference: split on '\n', with an unterminated tail counted as a line.
    fn naive_ranges(data: &[u8]) -> Vec<Range<u64>> {
        let mut ranges = Vec::new();
        let mut start = 0;
        for (i, &b) in data.iter().enumerate() {
            if b == b'\n' {
                ranges.push(start as u64..i as u64);
                start = i + 1;
            }
        }
        if start < data.len() {
            ranges.push(start as u64..data.len() as u64);
        }
        ranges
    }

    #[test]
    fn small_cases() {
        for (data, lines) in [
            (&b""[..], 0),
            (b"\n", 1),
            (b"a", 1),
            (b"a\n", 1),
            (b"a\nb", 2),
            (b"a\r\nb\r\n", 2),
            (b"\n\n\n", 3),
        ] {
            let (_f, source, index) = indexed(data, 3);
            assert_eq!(index.len(), lines, "{data:?}");
            let all = index.ranges(0, u64::MAX, &source).unwrap();
            assert_eq!(all, naive_ranges(data), "{data:?}");
            assert_eq!(index.range(lines, &source).unwrap(), None);
        }
    }

    #[test]
    fn longest_line_and_memory() {
        let mut data = Vec::new();
        for i in 0..1000 {
            data.extend(std::iter::repeat_n(b'x', i % 37));
            data.push(b'\n');
        }
        data.extend_from_slice(&[b'y'; 50]); // unterminated tail is the longest
        let (_f, _source, index) = indexed(&data, 4096);
        assert_eq!(index.len(), 1001);
        assert_eq!(index.longest(), 50);
        assert!(index.memory_bytes() >= 16 * 8);
    }

    #[test]
    fn extend_reads_the_file_in_chunks_and_can_cancel() {
        let data: Vec<u8> = (0..200_000)
            .flat_map(|i| format!("line {i}\n").into_bytes())
            .collect();
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(&data).unwrap();
        let source = Source::open(file.path()).unwrap();

        let index = RwLock::new(RecordIndex::new());
        let mut calls = 0;
        let result = extend(
            &index,
            &source,
            data.len() as u64,
            &AtomicBool::new(false),
            |_| calls += 1,
        );
        assert_eq!(result.unwrap(), Extended::Done);
        assert_eq!(index.read().unwrap().len(), 200_000);
        assert!(calls >= 1);

        let cancelled = RwLock::new(RecordIndex::new());
        let result = extend(
            &cancelled,
            &source,
            data.len() as u64,
            &AtomicBool::new(true),
            |_| {},
        );
        assert_eq!(result.unwrap(), Extended::Cancelled);
        assert_eq!(cancelled.read().unwrap().scanned_to(), 0);

        let index = index.into_inner().unwrap();
        let r = index.range(123_456, &source).unwrap().unwrap();
        assert_eq!(&data[r.start as usize..r.end as usize], b"line 123456");
    }

    /// Lines of random lengths, including empty ones, long ones and CRLF, with an optional
    /// unterminated tail.
    fn content() -> impl Strategy<Value = Vec<u8>> {
        (
            prop::collection::vec((0usize..300, any::<bool>()), 0..600),
            prop::option::of(1usize..50),
        )
            .prop_map(|(lines, tail)| {
                let mut data = Vec::new();
                for (i, (len, crlf)) in lines.into_iter().enumerate() {
                    data.extend((0..len).map(|j| b'a' + ((i + j) % 26) as u8));
                    if crlf {
                        data.push(b'\r');
                    }
                    data.push(b'\n');
                }
                if let Some(tail) = tail {
                    data.extend(std::iter::repeat_n(b't', tail));
                }
                data
            })
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        #[test]
        fn matches_a_naive_split(data in content(), chunk in 1usize..5000) {
            let (_f, source, index) = indexed(&data, chunk);
            let expected = naive_ranges(&data);
            prop_assert_eq!(index.len(), expected.len() as u64);
            prop_assert_eq!(&index.ranges(0, u64::MAX, &source).unwrap(), &expected);
            for n in [0, 1, 63, 64, 65, 127, 128, 200].into_iter().chain([expected.len().saturating_sub(1)]) {
                prop_assert_eq!(index.range(n as u64, &source).unwrap(), expected.get(n).cloned());
            }
            let longest = expected.iter().map(|r| r.end - r.start).max().unwrap_or(0);
            prop_assert_eq!(index.longest(), longest);
        }

        #[test]
        fn record_at_inverts_range(data in content(), probes in prop::collection::vec(any::<prop::sample::Index>(), 1..20)) {
            prop_assume!(!data.is_empty());
            let (_f, source, index) = indexed(&data, 777);
            let expected = naive_ranges(&data);
            for probe in probes {
                let offset = probe.index(data.len()) as u64;
                // The record containing `offset`: its newline belongs to it.
                let want = expected.iter().position(|r| offset >= r.start && offset <= r.end).map(|i| i as u64);
                prop_assert_eq!(index.record_at(offset, &source).unwrap(), want);
            }
        }

        #[test]
        fn growing_in_pieces_matches_indexing_at_once(data in content(), cut in any::<prop::sample::Index>()) {
            // Index a prefix, then the rest, as when a log grows between polls.
            let cut = cut.index(data.len() + 1);
            let (_f, source, whole) = indexed(&data, 4096);
            let mut grown = RecordIndex::new();
            grown.absorb(0, &data[..cut]);
            grown.absorb(cut as u64, &data[cut..]);
            prop_assert_eq!(grown.len(), whole.len());
            prop_assert_eq!(grown.ranges(0, u64::MAX, &source).unwrap(), whole.ranges(0, u64::MAX, &source).unwrap());
        }
    }
}
