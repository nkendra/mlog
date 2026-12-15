//! An open file plus its index, kept current by a background worker: index what's there, then
//! poll for changes, extend the index when the file grows, and start over when it is truncated
//! or replaced. This is the engine object the GUI and CLI use for one open file.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::decode::{self, Detected, Encoding};
use crate::index::{self, Extended, RecordIndex};
use crate::source::{Change, DEFAULT_CACHE_BYTES, Source};

/// Wakes the UI after a change. The GUI passes a closure that calls `request_repaint`, so the
/// engine never depends on egui.
pub type Notifier = Arc<dyn Fn() + Send + Sync>;

/// Bytes sampled from the start of a file to detect its encoding.
const ENCODING_SAMPLE: usize = 64 * 1024;
/// Bytes remembered from the end of the indexed region, to notice a file rewritten in place.
const PROBE_LEN: usize = 64;
/// Minimum time between progress notifications while indexing.
const NOTIFY_EVERY: Duration = Duration::from_millis(50);

#[derive(Clone, Debug)]
pub struct DocumentOptions {
    pub poll_interval: Duration,
    pub cache_bytes: usize,
    /// Decode as this encoding instead of the detected one.
    pub encoding: Option<Encoding>,
}

impl Default for DocumentOptions {
    fn default() -> Self {
        DocumentOptions {
            poll_interval: Duration::from_millis(250),
            cache_bytes: DEFAULT_CACHE_BYTES,
            encoding: None,
        }
    }
}

/// Something that happened to the file, for the status bar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileEvent {
    /// The file got shorter, or was rewritten in place. It was reloaded.
    Truncated,
    /// The path now names a different file, as after log rotation. The new file was loaded.
    Replaced,
    /// The file was deleted or renamed away. Its last contents are still shown.
    Missing,
    /// Reading failed. The worker keeps retrying at the poll interval.
    Error(String),
}

/// One consistent view of the file: a source and the index built from it. A reload creates a
/// new snapshot with a higher generation, so views know to reset.
pub struct Snapshot {
    pub source: Source,
    pub index: RwLock<RecordIndex>,
    /// What the start of the file looks like. See [`Snapshot::encoding`] for the encoding in use.
    pub detected: Detected,
    /// An encoding chosen by the user, as [`Encoding::to_u8`], or 0. Changing it needs no new
    /// index: line ends are found the same way in every supported encoding.
    forced: AtomicU8,
    pub generation: u64,
}

#[derive(Clone, Debug, Default)]
pub struct Status {
    /// File length at the last poll.
    pub file_len: u64,
    /// True while the worker is indexing.
    pub indexing: bool,
    /// The most recent event, cleared when the situation resolves (for `Missing`) or when a
    /// later reload replaces it.
    pub event: Option<FileEvent>,
}

/// A line ready for display.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    /// Zero-based line number.
    pub number: u64,
    pub text: String,
    /// The line is longer than the requested maximum, and `text` holds only its start.
    pub truncated: bool,
    /// Length of the whole line in bytes, without its line ending.
    pub len: u64,
}

struct Shared {
    snapshot: RwLock<Arc<Snapshot>>,
    /// The user's encoding choice, kept for snapshots made by later reloads.
    forced: Mutex<Option<Encoding>>,
    status: Mutex<Status>,
    cancel: AtomicBool,
}

enum Control {
    Stop,
    PathChanged(PathBuf),
    PollNow,
}

pub struct Document {
    shared: Arc<Shared>,
    control: Sender<Control>,
    worker: Option<JoinHandle<()>>,
}

impl Document {
    /// Opens `path` and starts indexing it in the background.
    pub fn open(path: &Path, options: DocumentOptions, notifier: Notifier) -> io::Result<Self> {
        let snapshot = load(path, options.cache_bytes, 0, options.encoding)?;
        let file_len = snapshot.source.len()?;
        let shared = Arc::new(Shared {
            snapshot: RwLock::new(Arc::new(snapshot)),
            forced: Mutex::new(options.encoding),
            status: Mutex::new(Status {
                file_len,
                indexing: true,
                event: None,
            }),
            cancel: AtomicBool::new(false),
        });
        let (control, receiver) = mpsc::channel();
        let worker_shared = shared.clone();
        let worker = std::thread::Builder::new()
            .name("mlog-document".into())
            .spawn(move || Worker::new(worker_shared, options, notifier).run(receiver))?;
        Ok(Document {
            shared,
            control,
            worker: Some(worker),
        })
    }

    /// The current snapshot. Hold on to it for the duration of a frame or a query.
    pub fn snapshot(&self) -> Arc<Snapshot> {
        self.shared.snapshot.read().unwrap().clone()
    }

    pub fn status(&self) -> Status {
        self.shared.status.lock().unwrap().clone()
    }

    /// Tells the worker the file now lives at `path`, for example after a `.partial` file was
    /// renamed to its final name.
    pub fn set_path(&self, path: &Path) {
        let _ = self.control.send(Control::PathChanged(path.to_path_buf()));
    }

    /// Decodes the file as `encoding` from now on, or as detected for `None`. Takes effect at
    /// once; the index is kept.
    pub fn set_encoding(&self, encoding: Option<Encoding>) {
        *self.shared.forced.lock().unwrap() = encoding;
        self.snapshot().force_encoding(encoding);
    }

    /// Asks the worker to check the file now instead of at the next poll.
    pub fn poll_now(&self) {
        let _ = self.control.send(Control::PollNow);
    }

    /// Reads up to `count` lines from `first`, each cut to at most `max_bytes` bytes.
    pub fn lines(&self, first: u64, count: u64, max_bytes: usize) -> io::Result<Vec<Line>> {
        self.snapshot().lines(first, count, max_bytes)
    }
}

impl Drop for Document {
    fn drop(&mut self) {
        self.shared.cancel.store(true, Ordering::Relaxed);
        let _ = self.control.send(Control::Stop);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Snapshot {
    /// The encoding lines are decoded with: the user's choice, or the detected one.
    pub fn encoding(&self) -> Encoding {
        Encoding::from_u8(self.forced.load(Ordering::Relaxed)).unwrap_or(self.detected.encoding)
    }

    /// The encoding the user chose, if any.
    pub fn forced_encoding(&self) -> Option<Encoding> {
        Encoding::from_u8(self.forced.load(Ordering::Relaxed))
    }

    fn force_encoding(&self, encoding: Option<Encoding>) {
        self.forced
            .store(encoding.map_or(0, Encoding::to_u8), Ordering::Relaxed);
    }

    pub fn line_count(&self) -> u64 {
        self.index.read().unwrap().len()
    }

    /// The line holding byte `offset`, once that part of the file is indexed.
    pub fn line_at_offset(&self, offset: u64) -> io::Result<Option<u64>> {
        self.index.read().unwrap().record_at(offset, &self.source)
    }

    /// Where line `line` starts.
    pub fn line_start(&self, line: u64) -> io::Result<Option<u64>> {
        let ranges = self.index.read().unwrap().ranges(line, 1, &self.source)?;
        Ok(ranges.first().map(|r| r.start))
    }

    /// Reads up to `count` lines from `first`, each cut to at most `max_bytes` bytes.
    pub fn lines(&self, first: u64, count: u64, max_bytes: usize) -> io::Result<Vec<Line>> {
        let ranges = self
            .index
            .read()
            .unwrap()
            .ranges(first, count, &self.source)?;
        let mut lines = Vec::with_capacity(ranges.len());
        let mut buf = Vec::new();
        let encoding = self.encoding();
        for (i, range) in ranges.into_iter().enumerate() {
            let number = first + i as u64;
            let mut start = range.start;
            if start == 0 {
                start += self.detected.bom_len as u64;
            }
            let len = range.end.saturating_sub(start);
            let truncated = len > max_bytes as u64;
            let take = len.min(max_bytes as u64) as usize;
            buf.resize(take, 0);
            let n = self.source.read_at(start, &mut buf)?;
            let mut bytes = &buf[..n];
            if truncated && encoding == Encoding::Utf8 {
                bytes = decode::trim_partial_utf8(bytes);
            }
            lines.push(Line {
                number,
                text: decode::decode_line(bytes, encoding).into_owned(),
                truncated,
                len,
            });
        }
        Ok(lines)
    }
}

fn load(
    path: &Path,
    cache_bytes: usize,
    generation: u64,
    forced: Option<Encoding>,
) -> io::Result<Snapshot> {
    let source = Source::open_with_cache(path, cache_bytes)?;
    let mut sample = vec![0u8; ENCODING_SAMPLE];
    let n = source.read_uncached(0, &mut sample)?;
    let snapshot = Snapshot {
        source,
        index: RwLock::new(RecordIndex::new()),
        detected: decode::detect(&sample[..n]),
        forced: AtomicU8::new(0),
        generation,
    };
    snapshot.force_encoding(forced);
    Ok(snapshot)
}

struct Worker {
    shared: Arc<Shared>,
    options: DocumentOptions,
    notifier: Notifier,
    /// The last bytes indexed, to tell appended data from a rewrite.
    probe: Vec<u8>,
    missing_polls: u32,
}

impl Worker {
    fn new(shared: Arc<Shared>, options: DocumentOptions, notifier: Notifier) -> Self {
        Worker {
            shared,
            options,
            notifier,
            probe: Vec::new(),
            missing_polls: 0,
        }
    }

    fn run(mut self, control: mpsc::Receiver<Control>) {
        loop {
            if let Err(err) = self.index_to_end() {
                self.set_event(Some(FileEvent::Error(err.to_string())));
            }
            if self.shared.cancel.load(Ordering::Relaxed) {
                return;
            }
            match control.recv_timeout(self.options.poll_interval) {
                Ok(Control::Stop) | Err(RecvTimeoutError::Disconnected) => return,
                Ok(Control::PathChanged(path)) => self.snapshot().source.set_path(&path),
                Ok(Control::PollNow) | Err(RecvTimeoutError::Timeout) => {}
            }
            if let Err(err) = self.poll() {
                self.set_event(Some(FileEvent::Error(err.to_string())));
            }
        }
    }

    fn snapshot(&self) -> Arc<Snapshot> {
        self.shared.snapshot.read().unwrap().clone()
    }

    fn index_to_end(&mut self) -> io::Result<()> {
        let snapshot = self.snapshot();
        let len = snapshot.source.len()?;
        if len == snapshot.index.read().unwrap().scanned_to() {
            if self.status().indexing {
                self.update_status(|status| status.indexing = false);
                (self.notifier)();
            }
            return Ok(());
        }
        self.update_status(|status| {
            status.file_len = len;
            status.indexing = true;
        });
        // The first chunk is reported at once, so the first screen appears quickly.
        let mut last_notify: Option<Instant> = None;
        let notifier = self.notifier.clone();
        let result = index::extend(
            &snapshot.index,
            &snapshot.source,
            len,
            &self.shared.cancel,
            |_| {
                if last_notify.is_none_or(|at| at.elapsed() >= NOTIFY_EVERY) {
                    last_notify = Some(Instant::now());
                    notifier();
                }
            },
        )?;
        self.remember_probe(&snapshot)?;
        self.update_status(|status| status.indexing = false);
        (self.notifier)();
        if result == Extended::ShortRead {
            // Shrank while indexing: the next poll sees it and reloads.
            self.poll()?;
        }
        Ok(())
    }

    fn remember_probe(&mut self, snapshot: &Snapshot) -> io::Result<()> {
        let end = snapshot.index.read().unwrap().scanned_to();
        let start = end.saturating_sub(PROBE_LEN as u64);
        self.probe.resize((end - start) as usize, 0);
        let n = snapshot.source.read_uncached(start, &mut self.probe)?;
        self.probe.truncate(n);
        Ok(())
    }

    /// True if the bytes at the end of the indexed region are still what was indexed.
    fn probe_matches(&self, snapshot: &Snapshot) -> io::Result<bool> {
        let end = snapshot.index.read().unwrap().scanned_to();
        let start = end - self.probe.len() as u64;
        let mut now = vec![0u8; self.probe.len()];
        let n = snapshot.source.read_uncached(start, &mut now)?;
        Ok(n == now.len() && now == self.probe)
    }

    fn poll(&mut self) -> io::Result<()> {
        let snapshot = self.snapshot();
        let known = snapshot.index.read().unwrap().scanned_to();
        match snapshot.source.check(known)? {
            Change::Unchanged | Change::Grew { .. } => {
                if self.missing_polls > 0 {
                    self.missing_polls = 0;
                    if self.status().event == Some(FileEvent::Missing) {
                        self.set_event(None);
                    }
                }
                if !self.probe_matches(&snapshot)? {
                    return self.reload(FileEvent::Truncated);
                }
                let len = snapshot.source.len()?;
                self.update_status(|status| status.file_len = len);
                Ok(()) // growth is indexed at the top of the loop
            }
            Change::Shrank { .. } => self.reload(FileEvent::Truncated),
            Change::Replaced => self.reload(FileEvent::Replaced),
            Change::Missing => {
                // Report only if it lasts: a rename followed by `set_path` passes through here.
                self.missing_polls += 1;
                if self.missing_polls == 2 {
                    self.set_event(Some(FileEvent::Missing));
                }
                Ok(())
            }
        }
    }

    fn reload(&mut self, event: FileEvent) -> io::Result<()> {
        let old = self.snapshot();
        let path = old.source.path();
        let forced = *self.shared.forced.lock().unwrap();
        let snapshot = load(&path, self.options.cache_bytes, old.generation + 1, forced)?;
        let len = snapshot.source.len()?;
        *self.shared.snapshot.write().unwrap() = Arc::new(snapshot);
        self.probe.clear();
        self.missing_polls = 0;
        self.update_status(|status| {
            status.file_len = len;
            status.event = Some(event);
        });
        (self.notifier)();
        Ok(())
    }

    fn status(&self) -> Status {
        self.shared.status.lock().unwrap().clone()
    }

    fn update_status(&self, change: impl FnOnce(&mut Status)) {
        change(&mut self.shared.status.lock().unwrap());
    }

    fn set_event(&self, event: Option<FileEvent>) {
        self.update_status(|status| status.event = event);
        (self.notifier)();
    }
}
