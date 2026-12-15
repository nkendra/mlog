//! Search: find the lines that match a pattern, in the background, in parallel, progressively
//! and cancellably (`docs/architecture.md`, section 5.3).
//!
//! The search is buffer-oriented, as in ripgrep: a regex runs over a large chunk of the file at
//! once, and newlines are counted only to turn match positions into line numbers. A match that
//! crosses a newline (possible with patterns such as `\s`) is checked again against its first
//! line alone, so results are always per line.
//!
//! - [`Matcher`] compiles a [`Query`]: regex, wildcard or fixed string, with case and invert
//!   options.
//! - [`Job`] searches a byte range of a file on several threads, split at index checkpoints so
//!   every part knows its first line number.
//! - [`Session`] keeps one search up to date as the file is indexed and grows: it searches only
//!   what's new.
//! - [`Find`] looks for the next or previous match from a line, for Quick Find and `n`/`N`.
//!
//! Results are [`MatchSet`]s, built from [`LineSet`]s, so they stay compact even when most
//! lines match.

use std::io;
use std::ops::{ControlFlow, Range};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::document::{Notifier, Snapshot};
use crate::lineset::LineSet;
use crate::source::Source;

/// Bytes read per step.
const CHUNK: usize = 4 * 1024 * 1024;
/// Target size of the parts a search is split into for parallel work.
const PART_BYTES: u64 = 32 * 1024 * 1024;
/// Lines per step when searching backwards.
const BACK_WINDOW_LINES: u64 = 64 * 4096;

#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Regex,
    /// `*` is any text, `?` any character, `[...]` a character class. Matches anywhere in the
    /// line.
    Wildcard,
    Fixed,
}

impl Mode {
    pub const ALL: [Mode; 3] = [Mode::Regex, Mode::Wildcard, Mode::Fixed];

    pub fn name(self) -> &'static str {
        match self {
            Mode::Regex => "Regex",
            Mode::Wildcard => "Wildcard",
            Mode::Fixed => "Fixed string",
        }
    }
}

/// What to search for.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Query {
    pub pattern: String,
    pub mode: Mode,
    pub ignore_case: bool,
    /// Report the lines that don't match.
    pub invert: bool,
}

impl Query {
    pub fn new(pattern: &str) -> Self {
        Query {
            pattern: pattern.to_string(),
            ..Default::default()
        }
    }

    /// The query as a regular expression.
    pub fn to_regex(&self) -> String {
        match self.mode {
            Mode::Regex => self.pattern.clone(),
            Mode::Fixed => regex::escape(&self.pattern),
            Mode::Wildcard => wildcard_to_regex(&self.pattern),
        }
    }
}

/// Turns a wildcard pattern into a regex: `*` → `.*`, `?` → `.`, `[...]` kept (with `[!...]`
/// meaning "not"), everything else literal.
pub fn wildcard_to_regex(pattern: &str) -> String {
    let mut out = String::new();
    let mut chars = pattern.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '*' => out.push_str(".*"),
            '?' => out.push('.'),
            '[' => {
                // A complete class is kept; an unclosed `[` is literal. A `]` right after `[`
                // or `[!` belongs to the class.
                let rest: Vec<char> = chars.clone().collect();
                let mut body_start = usize::from(rest.first() == Some(&'!'));
                if rest.get(body_start) == Some(&']') {
                    body_start += 1;
                }
                match rest[body_start.min(rest.len())..]
                    .iter()
                    .position(|&c| c == ']')
                {
                    Some(p) => {
                        let close = body_start + p;
                        for _ in 0..=close {
                            chars.next();
                        }
                        let negate = rest.first() == Some(&'!');
                        out.push('[');
                        if negate {
                            out.push('^');
                        }
                        for &c in &rest[usize::from(negate)..close] {
                            if matches!(c, '\\' | '[' | ']' | '^' | '&' | '~') {
                                out.push('\\');
                            }
                            out.push(c);
                        }
                        out.push(']');
                    }
                    None => out.push_str("\\["),
                }
            }
            c => out.push_str(&regex::escape(&c.to_string())),
        }
    }
    out
}

/// A compiled [`Query`].
#[derive(Debug)]
pub struct Matcher {
    query: Query,
    /// Searches file bytes.
    bytes: regex::bytes::Regex,
    /// Finds match spans in decoded text, for highlighting.
    text: regex::Regex,
}

impl Matcher {
    /// Compiles `query`. The error is a short, readable message for the search bar.
    pub fn new(query: &Query) -> Result<Matcher, String> {
        if query.pattern.is_empty() {
            return Err("Type something to search for".into());
        }
        let source = query.to_regex();
        let bytes = regex::bytes::RegexBuilder::new(&source)
            .case_insensitive(query.ignore_case)
            .multi_line(true)
            .crlf(true)
            .size_limit(64 << 20)
            .build()
            .map_err(|e| regex_error(&e))?;
        let text = regex::RegexBuilder::new(&source)
            .case_insensitive(query.ignore_case)
            .multi_line(true)
            .crlf(true)
            .size_limit(64 << 20)
            .build()
            .map_err(|e| regex_error(&e))?;
        Ok(Matcher {
            query: query.clone(),
            bytes,
            text,
        })
    }

    pub fn query(&self) -> &Query {
        &self.query
    }

    /// True if one line (without its newline) matches, before inversion.
    pub fn is_match(&self, line: &[u8]) -> bool {
        self.bytes.is_match(line)
    }

    /// True if decoded text matches, before inversion.
    pub fn matches_text(&self, text: &str) -> bool {
        self.text.is_match(text)
    }

    /// Byte ranges of the matches in `text`, for highlighting. None for an inverted search.
    pub fn spans(&self, text: &str) -> Vec<Range<usize>> {
        if self.query.invert {
            return Vec::new();
        }
        self.text
            .find_iter(text)
            .filter(|m| !m.is_empty())
            .map(|m| m.range())
            .take(1000)
            .collect()
    }
}

/// The last line of the regex crate's error, which says what is wrong.
fn regex_error(err: &regex::Error) -> String {
    match err {
        regex::Error::Syntax(text) => text
            .lines()
            .rev()
            .find(|l| l.starts_with("error:"))
            .map(|l| l.trim_start_matches("error:").trim().to_string())
            .unwrap_or_else(|| text.clone()),
        regex::Error::CompiledTooBig(_) => "The pattern is too big".into(),
        _ => err.to_string(),
    }
}

/// Receives the lines a scan reports.
trait Sink {
    fn line(&mut self, line: u64) -> ControlFlow<()>;
    /// Every line in `lines` (used by inverted searches, where most lines are reported).
    fn lines(&mut self, lines: Range<u64>) -> ControlFlow<()>;
}

impl Sink for LineSet {
    fn line(&mut self, line: u64) -> ControlFlow<()> {
        self.push(line);
        ControlFlow::Continue(())
    }

    fn lines(&mut self, lines: Range<u64>) -> ControlFlow<()> {
        self.push_range(lines);
        ControlFlow::Continue(())
    }
}

fn count_newlines(bytes: &[u8]) -> u64 {
    memchr::memchr_iter(b'\n', bytes).count() as u64
}

/// Reports the lines of `chunk` that match (or, inverted, don't). `chunk` starts at a line
/// start, holds whole lines, and its first line is `first_line`. Returns the number of lines in
/// the chunk, or `Break` if the sink asked to stop.
fn scan_chunk(
    chunk: &[u8],
    first_line: u64,
    matcher: &Matcher,
    sink: &mut dyn Sink,
) -> ControlFlow<(), u64> {
    let total = count_newlines(chunk) + u64::from(chunk.last().is_some_and(|&b| b != b'\n'));
    let invert = matcher.query.invert;
    let re = &matcher.bytes;
    let mut pos = 0; // always at a line start
    let mut line = first_line; // the line at `pos`
    let mut unreported = first_line; // inverted: first line not yet reported
    while pos < chunk.len() {
        let Some(m) = re.find_at(chunk, pos) else {
            break;
        };
        // The line containing the start of the match.
        let line_start =
            memchr::memrchr(b'\n', &chunk[pos..m.start()]).map_or(pos, |i| pos + i + 1);
        line += count_newlines(&chunk[pos..line_start]);
        let line_end =
            memchr::memchr(b'\n', &chunk[line_start..]).map_or(chunk.len(), |i| line_start + i);
        let matched = m.end() <= line_end || re.is_match(&chunk[line_start..line_end]);
        if matched {
            if invert {
                if unreported < line {
                    sink.lines(unreported..line)?;
                }
                unreported = line + 1;
            } else {
                sink.line(line)?;
            }
        }
        pos = line_end + 1;
        line += 1;
    }
    if invert && unreported < first_line + total {
        sink.lines(unreported..first_line + total)?;
    }
    ControlFlow::Continue(total)
}

/// How a scan ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScanEnd {
    Done,
    Stopped,
    Cancelled,
}

/// Scans bytes `start..end` of `source`, where `start` is the start of line `first_line`. The
/// range must end at a line start or at the end of the indexed data, where an unterminated last
/// line counts as a line.
#[allow(clippy::too_many_arguments)]
fn scan(
    source: &Source,
    matcher: &Matcher,
    first_line: u64,
    start: u64,
    mut end: u64,
    cancel: &AtomicBool,
    progress: &AtomicU64,
    sink: &mut dyn Sink,
) -> io::Result<ScanEnd> {
    let mut buf = vec![0u8; CHUNK];
    let mut carry = 0; // bytes at the front of `buf` left from the previous read
    let mut offset = start; // where the next read starts
    let mut line = first_line; // the line at buf[0]
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Ok(ScanEnd::Cancelled);
        }
        let want = ((end - offset) as usize).min(buf.len() - carry);
        let n = if want > 0 {
            source.read_uncached(offset, &mut buf[carry..carry + want])?
        } else {
            0
        };
        if n < want {
            end = offset + n as u64; // the file shrank
        }
        offset += n as u64;
        let len = carry + n;
        let at_end = offset >= end;
        let cut = if at_end {
            len
        } else {
            match memchr::memrchr(b'\n', &buf[..len]) {
                Some(i) => i + 1,
                None => {
                    // A line longer than the buffer: read more of it.
                    buf.resize(buf.len() * 2, 0);
                    carry = len;
                    continue;
                }
            }
        };
        let flow = scan_chunk(&buf[..cut], line, matcher, sink);
        progress.fetch_add(n as u64, Ordering::Relaxed);
        match flow {
            ControlFlow::Continue(lines) => line += lines,
            ControlFlow::Break(()) => return Ok(ScanEnd::Stopped),
        }
        if at_end {
            return Ok(ScanEnd::Done);
        }
        buf.copy_within(cut..len, 0);
        carry = len - cut;
    }
}

/// The lines found by a search, possibly still growing. Made of parts, one per piece of the
/// file searched, ordered by line.
#[derive(Clone, Debug, Default)]
pub struct MatchSet {
    parts: Vec<(u64, Arc<LineSet>)>,
    before: Vec<u64>,
    len: u64,
}

impl MatchSet {
    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Adds the results for the part of the file starting at line `from_line`. Parts must not
    /// overlap.
    pub(crate) fn insert(&mut self, from_line: u64, set: Arc<LineSet>) {
        let at = self.parts.partition_point(|(from, _)| *from < from_line);
        self.parts.insert(at, (from_line, set));
        self.recount();
    }

    fn recount(&mut self) {
        self.before.clear();
        let mut total = 0;
        for (_, set) in &self.parts {
            self.before.push(total);
            total += set.len();
        }
        self.len = total;
    }

    /// Appends every part of `other`, whose lines all follow ours.
    fn extend(&mut self, other: &MatchSet) {
        self.parts.extend(other.parts.iter().cloned());
        self.recount();
    }

    /// Drops every line from `line` on.
    fn truncate_from(&mut self, line: u64) {
        self.parts.retain(|(from, _)| *from < line);
        if let Some((_, last)) = self.parts.last_mut()
            && last.last().is_some_and(|l| l >= line)
        {
            *last = Arc::new(last.truncated(line));
        }
        self.recount();
    }

    /// The `i`-th matching line.
    pub fn nth(&self, i: u64) -> Option<u64> {
        if i >= self.len {
            return None;
        }
        let p = self.before.partition_point(|&n| n <= i) - 1;
        // Skip empty parts that share the same count.
        let p = (p..self.parts.len()).find(|&p| i - self.before[p] < self.parts[p].1.len())?;
        self.parts[p].1.nth(i - self.before[p])
    }

    /// How many matching lines come before `line`.
    pub fn rank(&self, line: u64) -> u64 {
        let p = self.parts.partition_point(|(from, _)| *from <= line);
        if p == 0 {
            return 0;
        }
        self.before[p - 1] + self.parts[p - 1].1.rank(line)
    }

    pub fn contains(&self, line: u64) -> bool {
        self.nth(self.rank(line)) == Some(line)
    }

    /// The first matching line after `line`.
    pub fn next_after(&self, line: u64) -> Option<u64> {
        self.nth(self.rank(line.saturating_add(1)))
    }

    /// The last matching line before `line`.
    pub fn prev_before(&self, line: u64) -> Option<u64> {
        self.rank(line).checked_sub(1).and_then(|i| self.nth(i))
    }

    /// Heap memory used by the line sets.
    pub fn memory_bytes(&self) -> usize {
        self.parts.iter().map(|(_, s)| s.memory_bytes()).sum()
    }
}

struct JobShared {
    matcher: Arc<Matcher>,
    snapshot: Arc<Snapshot>,
    /// `(first line, start, end)` of each part.
    ranges: Vec<(u64, u64, u64)>,
    next_range: AtomicUsize,
    running: AtomicUsize,
    cancel: AtomicBool,
    scanned: AtomicU64,
    results: Mutex<MatchSet>,
    error: Mutex<Option<String>>,
    notifier: Notifier,
}

/// A search of one byte range of a file, running on background threads. Dropping it cancels
/// it without waiting: the threads stop at their next chunk.
pub struct Job {
    shared: Arc<JobShared>,
    total: u64,
}

impl Job {
    /// Searches lines from `from_line`, which starts at byte `from`, up to byte `to` (a line
    /// start, or the end of the indexed data).
    pub fn start(
        snapshot: Arc<Snapshot>,
        matcher: Arc<Matcher>,
        from_line: u64,
        from: u64,
        to: u64,
        notifier: Notifier,
    ) -> Job {
        let ranges = plan(&snapshot, from_line, from, to);
        let threads = std::thread::available_parallelism()
            .map_or(4, |n| n.get())
            .min(ranges.len().max(1));
        let shared = Arc::new(JobShared {
            matcher,
            snapshot,
            ranges,
            next_range: AtomicUsize::new(0),
            running: AtomicUsize::new(threads),
            cancel: AtomicBool::new(false),
            scanned: AtomicU64::new(0),
            results: Mutex::new(MatchSet::default()),
            error: Mutex::new(None),
            notifier,
        });
        for i in 0..threads {
            let worker = shared.clone();
            let spawned = std::thread::Builder::new()
                .name(format!("mlog-search-{i}"))
                .spawn(move || work(&worker));
            if spawned.is_err() {
                // Couldn't start a thread: the others pick up its share.
                shared_running_done(&shared);
            }
        }
        Job {
            shared,
            total: to.saturating_sub(from),
        }
    }

    /// Matches found so far.
    pub fn results(&self) -> MatchSet {
        self.shared.results.lock().unwrap().clone()
    }

    pub fn is_done(&self) -> bool {
        self.shared.running.load(Ordering::Acquire) == 0
    }

    /// Bytes searched so far, and the total.
    pub fn progress(&self) -> (u64, u64) {
        (self.shared.scanned.load(Ordering::Relaxed), self.total)
    }

    pub fn error(&self) -> Option<String> {
        self.shared.error.lock().unwrap().clone()
    }

    pub fn cancel(&self) {
        self.shared.cancel.store(true, Ordering::Relaxed);
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.cancel();
    }
}

fn shared_running_done(shared: &JobShared) {
    if shared.running.fetch_sub(1, Ordering::AcqRel) == 1 {
        (shared.notifier)();
    }
}

fn work(shared: &JobShared) {
    loop {
        let i = shared.next_range.fetch_add(1, Ordering::Relaxed);
        let Some(&(first_line, start, end)) = shared.ranges.get(i) else {
            break;
        };
        let mut set = LineSet::new();
        let result = scan(
            &shared.snapshot.source,
            &shared.matcher,
            first_line,
            start,
            end,
            &shared.cancel,
            &shared.scanned,
            &mut set,
        );
        match result {
            Ok(ScanEnd::Done) => {
                shared
                    .results
                    .lock()
                    .unwrap()
                    .insert(first_line, Arc::new(set));
                (shared.notifier)();
            }
            Ok(_) => break,
            Err(err) => {
                *shared.error.lock().unwrap() = Some(err.to_string());
                shared.cancel.store(true, Ordering::Relaxed);
                break;
            }
        }
    }
    shared_running_done(shared);
}

/// Splits `from..to` into parts of about [`PART_BYTES`], cut at index checkpoints so each
/// part's first line number is known.
fn plan(snapshot: &Snapshot, from_line: u64, from: u64, to: u64) -> Vec<(u64, u64, u64)> {
    let index = snapshot.index.read().unwrap();
    let mut ranges = Vec::new();
    let (mut line, mut start) = (from_line, from);
    while start < to {
        let target = start.saturating_add(PART_BYTES);
        let (cut_line, cut) = if target >= to {
            (u64::MAX, to)
        } else {
            match index.checkpoint_before(target) {
                (l, c) if c > start => (l, c),
                // Lines so long that no checkpoint falls in the part: take the next one.
                _ => index.checkpoint_after(start).unwrap_or((u64::MAX, to)),
            }
        };
        if cut >= to {
            ranges.push((line, start, to));
            break;
        }
        ranges.push((line, start, cut));
        (line, start) = (cut_line, cut);
    }
    ranges
}

/// One search kept up to date with its file: the first search covers what's indexed, and
/// later ones cover what was indexed or appended since. A reload of the file starts over.
pub struct Session {
    matcher: Arc<Matcher>,
    notifier: Notifier,
    generation: Option<u64>,
    /// Results of finished jobs.
    done: MatchSet,
    job: Option<Job>,
    /// Where the next search starts: a line and its byte offset.
    next: (u64, u64),
    /// Bytes searched or being searched.
    covered_to: u64,
    /// Bytes searched by finished jobs.
    searched: u64,
    started: Instant,
    /// How long the search took to catch up with the index the first time.
    pub first_pass: Option<Duration>,
    error: Option<String>,
}

impl Session {
    pub fn new(matcher: Arc<Matcher>, notifier: Notifier) -> Session {
        Session {
            matcher,
            notifier,
            generation: None,
            done: MatchSet::default(),
            job: None,
            next: (0, 0),
            covered_to: 0,
            searched: 0,
            started: Instant::now(),
            first_pass: None,
            error: None,
        }
    }

    pub fn matcher(&self) -> &Arc<Matcher> {
        &self.matcher
    }

    /// Call often (every frame): collects finished work and searches anything new.
    pub fn update(&mut self, snapshot: &Arc<Snapshot>) {
        if self.generation != Some(snapshot.generation) {
            // A new file, or the file was reloaded: start over.
            self.generation = Some(snapshot.generation);
            self.done = MatchSet::default();
            self.job = None;
            self.next = (0, 0);
            self.covered_to = 0;
            self.searched = 0;
            self.started = Instant::now();
            self.first_pass = None;
        }
        if let Some(job) = &self.job
            && job.is_done()
        {
            if let Some(err) = job.error() {
                self.error = Some(err);
            }
            let results = job.results();
            self.searched += job.progress().1;
            self.done.extend(&results);
            self.job = None;
        }
        if self.job.is_some() {
            return;
        }
        let (scanned, complete_lines, complete_end, indexing_done) = {
            let index = snapshot.index.read().unwrap();
            (
                index.scanned_to(),
                index.complete_lines(),
                index.complete_end(),
                snapshot
                    .source
                    .len()
                    .is_ok_and(|len| len <= index.scanned_to()),
            )
        };
        if scanned > self.covered_to {
            // Search from the last unsearched line start. An unterminated last line searched
            // before is searched again, since it may have grown.
            let (line, offset) = self.next;
            self.done.truncate_from(line);
            self.searched = offset;
            self.job = Some(Job::start(
                snapshot.clone(),
                self.matcher.clone(),
                line,
                offset,
                scanned,
                self.notifier.clone(),
            ));
            self.next = (complete_lines, complete_end);
            self.covered_to = scanned;
        } else if self.first_pass.is_none() && indexing_done {
            self.first_pass = Some(self.started.elapsed());
        }
    }

    /// Every match found so far.
    pub fn results(&self) -> MatchSet {
        let mut all = self.done.clone();
        if let Some(job) = &self.job {
            all.extend(&job.results());
        }
        all
    }

    pub fn is_running(&self) -> bool {
        self.job.is_some()
    }

    /// Bytes searched so far, counting the running job.
    pub fn searched_bytes(&self) -> u64 {
        self.searched + self.job.as_ref().map_or(0, |j| j.progress().0)
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }
}

/// A one-off search for the next or previous matching line, for Quick Find and `n`/`N`.
/// Runs on a background thread; dropping it cancels it.
pub struct Find {
    cancel: Arc<AtomicBool>,
    result: Receiver<io::Result<Option<u64>>>,
    pub forward: bool,
    pub from_line: u64,
}

impl Find {
    /// Looks for the first match after `from_line` (forward) or the last before it.
    pub fn start(
        snapshot: Arc<Snapshot>,
        matcher: Arc<Matcher>,
        from_line: u64,
        forward: bool,
        notifier: Notifier,
    ) -> Find {
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, result) = mpsc::channel();
        let thread_cancel = cancel.clone();
        let spawned = std::thread::Builder::new()
            .name("mlog-find".into())
            .spawn(move || {
                let found = if forward {
                    find_forward(&snapshot, &matcher, from_line, &thread_cancel)
                } else {
                    find_backward(&snapshot, &matcher, from_line, &thread_cancel)
                };
                if !thread_cancel.load(Ordering::Relaxed) {
                    let _ = tx.send(found);
                    notifier();
                }
            });
        if let Err(err) = spawned {
            let (tx, rx) = mpsc::channel();
            let _ = tx.send(Err(err));
            return Find {
                cancel,
                result: rx,
                forward,
                from_line,
            };
        }
        Find {
            cancel,
            result,
            forward,
            from_line,
        }
    }

    /// The result, once there is one: the matching line, or `None` if there is no match in
    /// that direction.
    pub fn poll(&self) -> Option<io::Result<Option<u64>>> {
        self.result.try_recv().ok()
    }
}

impl Drop for Find {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// Stops at the first reported line at or after `from`.
struct FirstFrom {
    from: u64,
    found: Option<u64>,
}

impl Sink for FirstFrom {
    fn line(&mut self, line: u64) -> ControlFlow<()> {
        if line >= self.from {
            self.found = Some(line);
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    }

    fn lines(&mut self, lines: Range<u64>) -> ControlFlow<()> {
        if lines.end > self.from {
            self.found = Some(lines.start.max(self.from));
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    }
}

/// Remembers the last reported line before `before`.
struct LastBefore {
    before: u64,
    found: Option<u64>,
}

impl Sink for LastBefore {
    fn line(&mut self, line: u64) -> ControlFlow<()> {
        if line >= self.before {
            return ControlFlow::Break(());
        }
        self.found = Some(line);
        ControlFlow::Continue(())
    }

    fn lines(&mut self, lines: Range<u64>) -> ControlFlow<()> {
        if lines.start >= self.before {
            return ControlFlow::Break(());
        }
        self.found = Some((lines.end - 1).min(self.before - 1));
        ControlFlow::Continue(())
    }
}

fn find_forward(
    snapshot: &Snapshot,
    matcher: &Matcher,
    from_line: u64,
    cancel: &AtomicBool,
) -> io::Result<Option<u64>> {
    let want = from_line.saturating_add(1);
    let (line, start, end) = {
        let index = snapshot.index.read().unwrap();
        if want >= index.len() {
            return Ok(None);
        }
        let (line, start) = index.checkpoint_for_line(want);
        (line, start, index.scanned_to())
    };
    let mut sink = FirstFrom {
        from: want,
        found: None,
    };
    scan(
        &snapshot.source,
        matcher,
        line,
        start,
        end,
        cancel,
        &AtomicU64::new(0),
        &mut sink,
    )?;
    Ok(sink.found)
}

fn find_backward(
    snapshot: &Snapshot,
    matcher: &Matcher,
    from_line: u64,
    cancel: &AtomicBool,
) -> io::Result<Option<u64>> {
    let mut before = from_line;
    while before > 0 {
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let (line, start, end) = {
            let index = snapshot.index.read().unwrap();
            let (line, start) = index.checkpoint_for_line(before.saturating_sub(BACK_WINDOW_LINES));
            // End at the checkpoint after `before`, or the end of the indexed data.
            let after = before.saturating_add(crate::index::CHECKPOINT_INTERVAL);
            let (end_line, end) = index.checkpoint_for_line(after);
            let end = if end_line < after {
                index.scanned_to()
            } else {
                end
            };
            (line, start, end)
        };
        let mut sink = LastBefore {
            before,
            found: None,
        };
        scan(
            &snapshot.source,
            matcher,
            line,
            start,
            end,
            cancel,
            &AtomicU64::new(0),
            &mut sink,
        )?;
        if sink.found.is_some() {
            return Ok(sink.found);
        }
        before = line;
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::{Document, DocumentOptions};
    use std::io::Write;

    fn matcher(pattern: &str) -> Matcher {
        Matcher::new(&Query::new(pattern)).unwrap()
    }

    /// The reference: split into lines and test each one.
    fn naive(data: &[u8], matcher: &Matcher) -> Vec<u64> {
        let mut lines: Vec<&[u8]> = data.split(|&b| b == b'\n').collect();
        if data.last() == Some(&b'\n') || data.is_empty() {
            lines.pop();
        }
        lines
            .iter()
            .enumerate()
            .filter(|(_, l)| matcher.is_match(l) != matcher.query.invert)
            .map(|(i, _)| i as u64)
            .collect()
    }

    fn scan_all(data: &[u8], matcher: &Matcher) -> Vec<u64> {
        let mut set = LineSet::new();
        let flow = scan_chunk(data, 0, matcher, &mut set);
        assert!(flow.is_continue());
        (0..set.len()).map(|i| set.nth(i).unwrap()).collect()
    }

    #[test]
    fn modes_and_options() {
        let q = |pattern: &str, mode, ignore_case, invert| Query {
            pattern: pattern.into(),
            mode,
            ignore_case,
            invert,
        };
        let data = b"alpha 1.5\nBeta two\ngamma [x]\nalphabet\n";
        let lines = |query: Query| scan_all(data, &Matcher::new(&query).unwrap());
        assert_eq!(lines(q("alpha", Mode::Regex, false, false)), [0, 3]);
        assert_eq!(
            lines(q("^alpha$", Mode::Regex, false, false)),
            Vec::<u64>::new()
        );
        assert_eq!(lines(q("^alpha", Mode::Regex, false, false)), [0, 3]);
        assert_eq!(lines(q("1.5", Mode::Fixed, false, false)), [0]);
        assert_eq!(lines(q("1.5", Mode::Regex, false, false)), [0]);
        assert_eq!(lines(q("[x]", Mode::Fixed, false, false)), [2]);
        assert_eq!(
            lines(q("beta", Mode::Regex, false, false)),
            Vec::<u64>::new()
        );
        assert_eq!(lines(q("beta", Mode::Regex, true, false)), [1]);
        assert_eq!(lines(q("alpha", Mode::Regex, false, true)), [1, 2]);
        assert_eq!(lines(q("a*t", Mode::Wildcard, false, false)), [1, 3]);
        assert_eq!(lines(q("g?mma", Mode::Wildcard, false, false)), [2]);
        assert_eq!(lines(q("[ab]eta", Mode::Wildcard, true, false)), [1]);
        assert_eq!(
            lines(q("[!B]eta", Mode::Wildcard, false, false)),
            Vec::<u64>::new()
        );
    }

    #[test]
    fn wildcards() {
        assert_eq!(wildcard_to_regex("a*b?c"), "a.*b.c");
        assert_eq!(wildcard_to_regex("1.5 (x)"), "1\\.5 \\(x\\)");
        assert_eq!(wildcard_to_regex("[!0-9]x"), "[^0-9]x");
        assert_eq!(wildcard_to_regex("a[b"), "a\\[b");
        assert_eq!(wildcard_to_regex("[]x]"), "[\\]x]");
    }

    #[test]
    fn bad_patterns_explain_themselves() {
        let err = Matcher::new(&Query::new("a(b")).unwrap_err();
        assert!(err.contains("unclosed"), "{err}");
        assert!(Matcher::new(&Query::new("")).is_err());
    }

    #[test]
    fn matches_never_span_lines() {
        // `\s` can match a newline, but results are per line.
        let data = b"a\nab\na b\n";
        assert_eq!(scan_all(data, &matcher(r"a\s*b")), [1, 2]);
        assert_eq!(scan_all(data, &matcher(r"a\sb")), [2]);
        // Empty matches match every line, including empty ones.
        assert_eq!(scan_all(b"x\n\ny\n", &matcher("^")), [0, 1, 2]);
        // CRLF: `$` matches before the CR.
        assert_eq!(scan_all(b"end\r\nmix\r\n", &matcher("d$")), [0]);
        // An unterminated last line is a line.
        assert_eq!(scan_all(b"one\ntwo", &matcher("o")), [0, 1]);
    }

    #[test]
    fn spans_for_highlighting() {
        let m = matcher("o+");
        assert_eq!(m.spans("foo boo x"), [1..3, 5..7]);
        let inv = Matcher::new(&Query {
            invert: true,
            ..Query::new("o")
        })
        .unwrap();
        assert!(inv.spans("foo").is_empty());
    }

    fn generated(lines: usize) -> Vec<u8> {
        let mut data = Vec::new();
        for i in 0..lines {
            let level = ["INFO", "WARN", "ERROR", "DEBUG"][(i * 7 + i / 3) % 4];
            writeln!(
                data,
                "{i:08} {level} request {} took {}ms",
                i % 97,
                (i * 31) % 1000
            )
            .unwrap();
        }
        data
    }

    fn open(data: &[u8]) -> (tempfile::NamedTempFile, Document) {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(data).unwrap();
        file.flush().unwrap();
        let doc = Document::open(file.path(), DocumentOptions::default(), Arc::new(|| {})).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while doc.status().indexing {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(2));
        }
        (file, doc)
    }

    fn wait(session: &mut Session, snapshot: &Arc<Snapshot>) -> Vec<u64> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            session.update(snapshot);
            if !session.is_running() {
                break;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        }
        let results = session.results();
        (0..results.len())
            .map(|i| results.nth(i).unwrap())
            .collect()
    }

    #[test]
    fn a_parallel_job_matches_the_naive_search() {
        // About 100 MB, so the search is split into several parts.
        let data = generated(2_200_000);
        assert!(data.len() as u64 > 2 * PART_BYTES);
        let (_file, doc) = open(&data);
        let snapshot = doc.snapshot();
        for (pattern, invert) in [("ERROR", false), ("took 9\\d\\dms", false), ("INFO", true)] {
            let matcher = Arc::new(
                Matcher::new(&Query {
                    invert,
                    ..Query::new(pattern)
                })
                .unwrap(),
            );
            let mut session = Session::new(matcher.clone(), Arc::new(|| {}));
            let found = wait(&mut session, &snapshot);
            assert_eq!(found, naive(&data, &matcher), "{pattern} invert={invert}");
            let results = session.results();
            let some = found[found.len() / 2];
            assert_eq!(results.rank(some), (found.len() / 2) as u64);
            assert!(results.contains(some));
            assert_eq!(
                results.next_after(some),
                found.get(found.len() / 2 + 1).copied()
            );
            assert_eq!(
                results.prev_before(some),
                found.get(found.len() / 2 - 1).copied()
            );
        }
    }

    #[test]
    fn a_session_follows_growth_and_partial_last_lines() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(b"match 0\nskip\nmatch 2\npartial ma")
            .unwrap();
        file.flush().unwrap();
        let doc = Document::open(
            file.path(),
            DocumentOptions {
                poll_interval: Duration::from_millis(10),
                ..Default::default()
            },
            Arc::new(|| {}),
        )
        .unwrap();
        let ready = |doc: &Document, len: u64| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while doc.snapshot().index.read().unwrap().scanned_to() < len {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(2));
            }
        };
        ready(&doc, 31);
        let mut session = Session::new(Arc::new(matcher("match")), Arc::new(|| {}));
        assert_eq!(wait(&mut session, &doc.snapshot()), [0, 2]);
        // The unterminated last line grows into a match, then more lines arrive.
        file.write_all(b"tch\nskip\nmatch 5\n").unwrap();
        file.flush().unwrap();
        ready(&doc, 48);
        assert_eq!(wait(&mut session, &doc.snapshot()), [0, 2, 3, 5]);
    }

    /// How quickly a running search stops: `MLOG_BIG_FILE=<path> cargo test --release -p
    /// mlog-core cancel_latency -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn cancel_latency() {
        let Some(path) = std::env::var_os("MLOG_BIG_FILE") else {
            return;
        };
        let doc = Document::open(
            std::path::Path::new(&path),
            DocumentOptions::default(),
            Arc::new(|| {}),
        )
        .unwrap();
        while doc.status().indexing {
            std::thread::sleep(Duration::from_millis(20));
        }
        let snapshot = doc.snapshot();
        let end = snapshot.index.read().unwrap().scanned_to();
        let mut worst = Duration::ZERO;
        for _ in 0..10 {
            let job = Job::start(
                snapshot.clone(),
                Arc::new(matcher("zzzz-no-such-text")),
                0,
                0,
                end,
                Arc::new(|| {}),
            );
            std::thread::sleep(Duration::from_millis(200));
            let t = Instant::now();
            job.cancel();
            while !job.is_done() {
                std::thread::sleep(Duration::from_micros(200));
            }
            worst = worst.max(t.elapsed());
        }
        eprintln!(
            "cancel: worst {:.1} ms over 10 searches",
            worst.as_secs_f64() * 1000.0
        );
    }

    #[test]
    fn find_next_and_previous() {
        let data = generated(300_000);
        let (_file, doc) = open(&data);
        let snapshot = doc.snapshot();
        let m = Arc::new(matcher("request 42 "));
        let all = naive(&data, &m);
        let run = |from: u64, forward: bool| {
            let find = Find::start(snapshot.clone(), m.clone(), from, forward, Arc::new(|| {}));
            loop {
                if let Some(result) = find.poll() {
                    return result.unwrap();
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        assert_eq!(run(0, true), Some(all[0]));
        assert_eq!(run(all[0], true), Some(all[1]));
        assert_eq!(run(all[1], false), Some(all[0]));
        assert_eq!(run(all[0], false), None);
        let last = *all.last().unwrap();
        assert_eq!(run(last, true), None);
        assert_eq!(run(299_999, false), Some(last));
        // Backwards across many windows.
        assert_eq!(run(all[all.len() / 2], false), Some(all[all.len() / 2 - 1]));
    }
}
