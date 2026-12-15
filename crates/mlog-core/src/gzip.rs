//! gzip v1: decompress to an ordinary file next to the `.gz` (or wherever the user chooses), so
//! mlog keeps no hidden copies (`docs/architecture.md`, section 5.1, decision D13).
//!
//! Output goes to `<output>.partial` and is renamed when complete. This module never prompts and
//! never overwrites: the caller asks the user what to do about existing files first.

use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::SystemTime;

use flate2::bufread::MultiGzDecoder;

use crate::platform;

/// Output sampled to estimate the decompressed size.
const ESTIMATE_SAMPLE: u64 = 8 * 1024 * 1024;
const COPY_CHUNK: usize = 1024 * 1024;

/// The default output for `gz`: `app.log.gz` → `app.log`, `logs.tgz` → `logs.tar`, and any other
/// name gets `.out` appended.
pub fn default_output(gz: &Path) -> PathBuf {
    let name = gz
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let lower = name.to_ascii_lowercase();
    let new_name = if lower.ends_with(".gz") && name.len() > 3 {
        name[..name.len() - 3].to_string()
    } else if lower.ends_with(".tgz") && name.len() > 4 {
        format!("{}.tar", &name[..name.len() - 4])
    } else {
        format!("{name}.out")
    };
    gz.with_file_name(new_name)
}

/// Where output is written until it is complete.
pub fn partial_path(output: &Path) -> PathBuf {
    let mut name = output.file_name().unwrap_or_default().to_os_string();
    name.push(".partial");
    output.with_file_name(name)
}

/// True if `path` looks gzip-compressed (checks the magic bytes, not the name).
pub fn is_gzip(path: &Path) -> io::Result<bool> {
    let mut magic = [0u8; 2];
    let n = File::open(path)?.read(&mut magic)?;
    Ok(n == 2 && magic == [0x1F, 0x8B])
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExistingFile {
    pub len: u64,
    pub modified: Option<SystemTime>,
}

/// Everything the "open a .gz" prompt needs to show.
#[derive(Clone, Debug)]
pub struct Inspection {
    pub compressed_len: u64,
    /// Estimated decompressed size, from the compression ratio of the first few MiB. Exact if
    /// the whole file fitted in the sample (`estimate_is_exact`).
    pub estimated_len: u64,
    pub estimate_is_exact: bool,
    /// The size recorded in the gzip trailer: the last member's size modulo 4 GiB.
    pub trailer_size: u32,
    /// Free space on the output's volume, if known.
    pub available_space: Option<u64>,
    /// A file already at the output path.
    pub existing_output: Option<ExistingFile>,
    /// True if the existing output's size agrees with the trailer. That makes it very likely a
    /// complete copy. False proves nothing for multi-member files.
    pub existing_output_matches_trailer: bool,
    /// A `.partial` left behind by an interrupted run.
    pub leftover_partial: Option<ExistingFile>,
}

pub fn inspect(gz: &Path, output: &Path) -> io::Result<Inspection> {
    let mut file = File::open(gz)?;
    let compressed_len = file.metadata()?.len();
    if compressed_len < 18 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "too short to be a gzip file",
        ));
    }
    let mut trailer = [0u8; 4];
    file.seek_read_exact(compressed_len - 4, &mut trailer)?;
    let trailer_size = u32::from_le_bytes(trailer);

    // Decompress a sample and extrapolate from the compressed bytes it consumed.
    let counter = CountingReader::new(File::open(gz)?);
    let consumed = counter.count.clone();
    let mut decoder = MultiGzDecoder::new(BufReader::with_capacity(64 * 1024, counter));
    let sampled = io::copy(&mut (&mut decoder).take(ESTIMATE_SAMPLE), &mut io::sink())?;
    let mut probe = [0u8; 1];
    let estimate_is_exact = decoder.read(&mut probe)? == 0;
    let estimated_len = if estimate_is_exact {
        sampled
    } else {
        let read = consumed.load(Ordering::Relaxed).max(1);
        (sampled as f64 / read as f64 * compressed_len as f64) as u64
    };

    let existing_output = existing(output);
    let existing_output_matches_trailer = existing_output
        .as_ref()
        .is_some_and(|e| e.len as u32 == trailer_size);
    let space_dir = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    Ok(Inspection {
        compressed_len,
        estimated_len,
        estimate_is_exact,
        trailer_size,
        available_space: platform::available_space(space_dir),
        existing_output,
        existing_output_matches_trailer,
        leftover_partial: existing(&partial_path(output)),
    })
}

fn existing(path: &Path) -> Option<ExistingFile> {
    let metadata = std::fs::metadata(path).ok()?;
    Some(ExistingFile {
        len: metadata.len(),
        modified: metadata.modified().ok(),
    })
}

/// Live progress, readable from other threads.
#[derive(Debug, Default)]
pub struct Progress {
    pub compressed_read: AtomicU64,
    pub written: AtomicU64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The output is complete and has its final name.
    Complete { bytes: u64 },
    /// Cancelled. The partial file was deleted.
    Cancelled,
}

/// Decompresses `gz` to `output`, writing `<output>.partial` and renaming it at the end.
///
/// - Fails with `AlreadyExists` if `output` or the `.partial` exists: ask the user, delete,
///   and call again.
/// - `on_started` receives the partial path as soon as it exists, so a view can open it and
///   show the top while the rest decompresses.
/// - On cancel, the partial file is deleted. On an error (corrupt data, disk full), it is left
///   in place so what was written stays viewable. The caller deletes it when the view closes.
pub fn decompress(
    gz: &Path,
    output: &Path,
    cancel: &AtomicBool,
    progress: &Progress,
    on_started: impl FnOnce(&Path),
) -> io::Result<Outcome> {
    let partial = partial_path(output);
    for path in [output, partial.as_path()] {
        if path.exists() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} already exists", path.display()),
            ));
        }
    }
    let counter = CountingReader::new(File::open(gz)?);
    let consumed = counter.count.clone();
    let mut decoder = MultiGzDecoder::new(BufReader::with_capacity(256 * 1024, counter));
    let mut out = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&partial)?;
    on_started(&partial);

    let mut buf = vec![0u8; COPY_CHUNK];
    let mut written = 0u64;
    loop {
        if cancel.load(Ordering::Relaxed) {
            drop(out);
            std::fs::remove_file(&partial)?;
            return Ok(Outcome::Cancelled);
        }
        let n = match decoder.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        out.write_all(&buf[..n])?;
        written += n as u64;
        progress.written.store(written, Ordering::Relaxed);
        progress
            .compressed_read
            .store(consumed.load(Ordering::Relaxed), Ordering::Relaxed);
    }
    out.flush()?;
    drop(out);
    if output.exists() {
        // Something appeared at the output path while we worked. Never overwrite it.
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "{} appeared during decompression; the result is in {}",
                output.display(),
                partial.display()
            ),
        ));
    }
    std::fs::rename(&partial, output)?;
    Ok(Outcome::Complete { bytes: written })
}

/// What a [`Job`] reports.
#[derive(Debug)]
pub enum JobEvent {
    /// The partial file exists and can be opened.
    Started { partial: PathBuf },
    /// Decompression ended. On success the output has its final name.
    Finished(io::Result<Outcome>),
}

/// [`decompress`] (or another producer of a file, such as a decoder) on a background thread,
/// for the GUI. Poll [`Job::events`] each frame. Dropping the job cancels it and waits for the
/// thread, which deletes the partial file.
pub struct Job {
    pub gz: PathBuf,
    pub output: PathBuf,
    pub progress: std::sync::Arc<Progress>,
    cancel: std::sync::Arc<AtomicBool>,
    events: std::sync::mpsc::Receiver<JobEvent>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Job {
    /// Starts decompressing. `wake` is called after each event, to repaint the UI.
    pub fn start(
        gz: &Path,
        output: &Path,
        wake: std::sync::Arc<dyn Fn() + Send + Sync>,
    ) -> io::Result<Self> {
        let (from, to) = (gz.to_path_buf(), output.to_path_buf());
        Job::spawn(
            gz,
            output,
            wake,
            "mlog-gunzip",
            move |cancel, progress, started| decompress(&from, &to, cancel, progress, started),
        )
    }

    /// Starts `work`, which writes `output` from `input` with the contract of [`decompress`]:
    /// through the partial file, calling `started` once it exists.
    pub fn spawn<W>(
        input: &Path,
        output: &Path,
        wake: std::sync::Arc<dyn Fn() + Send + Sync>,
        name: &str,
        work: W,
    ) -> io::Result<Self>
    where
        W: FnOnce(&AtomicBool, &Progress, &mut dyn FnMut(&Path)) -> io::Result<Outcome>
            + Send
            + 'static,
    {
        let progress = std::sync::Arc::new(Progress::default());
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let (tx, events) = std::sync::mpsc::channel();
        let thread = std::thread::Builder::new().name(name.into()).spawn({
            let (progress, cancel) = (progress.clone(), cancel.clone());
            move || {
                let mut started = |partial: &Path| {
                    let _ = tx.send(JobEvent::Started {
                        partial: partial.to_path_buf(),
                    });
                    wake();
                };
                let result = work(&cancel, &progress, &mut started);
                let _ = tx.send(JobEvent::Finished(result));
                wake();
            }
        })?;
        Ok(Job {
            gz: input.to_path_buf(),
            output: output.to_path_buf(),
            progress,
            cancel,
            events,
            thread: Some(thread),
        })
    }

    /// Events since the last call.
    pub fn events(&self) -> Vec<JobEvent> {
        self.events.try_iter().collect()
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    pub fn written(&self) -> u64 {
        self.progress.written.load(Ordering::Relaxed)
    }

    /// Share of the compressed input consumed, from 0 to 1.
    pub fn fraction(&self, compressed_len: u64) -> f64 {
        let read = self.progress.compressed_read.load(Ordering::Relaxed);
        (read as f64 / compressed_len.max(1) as f64).min(1.0)
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.cancel();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Counts bytes read from the inner reader, readable from other threads.
struct CountingReader<R> {
    inner: R,
    count: std::sync::Arc<AtomicU64>,
}

impl<R> CountingReader<R> {
    fn new(inner: R) -> Self {
        CountingReader {
            inner,
            count: Default::default(),
        }
    }
}

impl<R: Read> Read for CountingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.count.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

trait ReadExactAt {
    fn seek_read_exact(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()>;
}

impl ReadExactAt for File {
    fn seek_read_exact(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        if platform::read_at(self, buf, offset)? == buf.len() {
            Ok(())
        } else {
            Err(io::ErrorKind::UnexpectedEof.into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;

    fn gzip(data: &[u8]) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    fn sample(lines: usize) -> Vec<u8> {
        (0..lines)
            .flat_map(|i| format!("2026-01-15 INFO line {i}\n").into_bytes())
            .collect()
    }

    #[test]
    fn output_names() {
        assert_eq!(
            default_output(Path::new("/x/app.log.gz")),
            Path::new("/x/app.log")
        );
        assert_eq!(
            default_output(Path::new("/x/APP.LOG.GZ")),
            Path::new("/x/APP.LOG")
        );
        assert_eq!(
            default_output(Path::new("/x/logs.tgz")),
            Path::new("/x/logs.tar")
        );
        assert_eq!(
            default_output(Path::new("/x/blob")),
            Path::new("/x/blob.out")
        );
        assert_eq!(default_output(Path::new("/x/.gz")), Path::new("/x/.gz.out"));
        assert_eq!(
            partial_path(Path::new("/x/app.log")),
            Path::new("/x/app.log.partial")
        );
    }

    #[test]
    fn decompresses_multi_member_files_and_renames_at_the_end() {
        let dir = tempfile::tempdir().unwrap();
        let gz = dir.path().join("app.log.gz");
        let (a, b) = (sample(1000), sample(50));
        let mut both = gzip(&a);
        both.extend(gzip(&b));
        std::fs::write(&gz, &both).unwrap();
        assert!(is_gzip(&gz).unwrap());

        let output = default_output(&gz);
        let progress = Progress::default();
        let mut started = None;
        let outcome = decompress(&gz, &output, &AtomicBool::new(false), &progress, |p| {
            started = Some(p.to_path_buf());
            assert!(p.exists());
        })
        .unwrap();
        let expected = [a, b].concat();
        assert_eq!(
            outcome,
            Outcome::Complete {
                bytes: expected.len() as u64
            }
        );
        assert_eq!(started.unwrap(), partial_path(&output));
        assert!(!partial_path(&output).exists());
        assert_eq!(std::fs::read(&output).unwrap(), expected);
        assert_eq!(
            progress.written.load(Ordering::Relaxed),
            expected.len() as u64
        );
    }

    #[test]
    fn never_overwrites_and_reports_leftovers() {
        let dir = tempfile::tempdir().unwrap();
        let gz = dir.path().join("app.log.gz");
        let data = sample(100);
        std::fs::write(&gz, gzip(&data)).unwrap();
        let output = default_output(&gz);

        std::fs::write(&output, b"someone else's file").unwrap();
        let err = decompress(
            &gz,
            &output,
            &AtomicBool::new(false),
            &Progress::default(),
            |_| {},
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&output).unwrap(), b"someone else's file");

        std::fs::remove_file(&output).unwrap();
        std::fs::write(partial_path(&output), b"half").unwrap();
        let inspection = inspect(&gz, &output).unwrap();
        assert!(inspection.existing_output.is_none());
        assert_eq!(inspection.leftover_partial.unwrap().len, 4);
        let err = decompress(
            &gz,
            &output,
            &AtomicBool::new(false),
            &Progress::default(),
            |_| {},
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
    }

    #[test]
    fn cancelling_deletes_the_partial_file() {
        let dir = tempfile::tempdir().unwrap();
        let gz = dir.path().join("app.log.gz");
        std::fs::write(&gz, gzip(&sample(10_000))).unwrap();
        let output = default_output(&gz);
        let outcome = decompress(
            &gz,
            &output,
            &AtomicBool::new(true),
            &Progress::default(),
            |_| {},
        )
        .unwrap();
        assert_eq!(outcome, Outcome::Cancelled);
        assert!(!output.exists());
        assert!(!partial_path(&output).exists());
    }

    #[test]
    fn inspection_estimates_size_and_checks_existing_output() {
        let dir = tempfile::tempdir().unwrap();
        let gz = dir.path().join("app.log.gz");
        let small = sample(1000);
        std::fs::write(&gz, gzip(&small)).unwrap();
        let output = default_output(&gz);

        let inspection = inspect(&gz, &output).unwrap();
        assert!(inspection.estimate_is_exact);
        assert_eq!(inspection.estimated_len, small.len() as u64);
        assert_eq!(inspection.trailer_size, small.len() as u32);
        assert!(inspection.existing_output.is_none());

        std::fs::write(&output, &small).unwrap();
        assert!(
            inspect(&gz, &output)
                .unwrap()
                .existing_output_matches_trailer
        );
        std::fs::write(&output, &small[..10]).unwrap();
        assert!(
            !inspect(&gz, &output)
                .unwrap()
                .existing_output_matches_trailer
        );

        // Larger than the sample: the estimate is extrapolated, so allow some error.
        let big = sample(800_000); // about 23 MB
        std::fs::write(&gz, gzip(&big)).unwrap();
        let inspection = inspect(&gz, &output).unwrap();
        assert!(!inspection.estimate_is_exact);
        let ratio = inspection.estimated_len as f64 / big.len() as f64;
        assert!((0.7..1.3).contains(&ratio), "estimate ratio {ratio}");
    }

    #[test]
    fn a_background_job_reports_start_and_finish() {
        let dir = tempfile::tempdir().unwrap();
        let gz = dir.path().join("app.log.gz");
        let data = sample(50_000);
        std::fs::write(&gz, gzip(&data)).unwrap();
        let output = default_output(&gz);
        let job = Job::start(&gz, &output, std::sync::Arc::new(|| {})).unwrap();
        let mut events = Vec::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !events.iter().any(|e| matches!(e, JobEvent::Finished(_))) {
            assert!(std::time::Instant::now() < deadline, "job never finished");
            events.extend(job.events());
            std::thread::yield_now();
        }
        assert!(
            matches!(&events[0], JobEvent::Started { partial } if *partial == partial_path(&output))
        );
        assert!(matches!(
            events.last(),
            Some(JobEvent::Finished(Ok(Outcome::Complete { bytes }))) if *bytes == data.len() as u64
        ));
        assert_eq!(std::fs::read(&output).unwrap(), data);
        assert_eq!(job.written(), data.len() as u64);
    }

    #[test]
    fn a_corrupt_file_leaves_the_partial_for_viewing() {
        let dir = tempfile::tempdir().unwrap();
        let gz = dir.path().join("app.log.gz");
        let mut data = gzip(&sample(50_000));
        let middle = data.len() / 2;
        data.truncate(middle); // cut off mid-stream
        std::fs::write(&gz, &data).unwrap();
        let output = default_output(&gz);
        let result = decompress(
            &gz,
            &output,
            &AtomicBool::new(false),
            &Progress::default(),
            |_| {},
        );
        assert!(result.is_err());
        assert!(!output.exists());
        assert!(partial_path(&output).metadata().unwrap().len() > 0);
    }
}
