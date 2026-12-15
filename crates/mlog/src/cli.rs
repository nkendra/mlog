//! Command-line subcommands. They never prompt: anything that needs a decision takes a flag.

use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::RwLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use clap::Subcommand;
use mlog_core::decode;
use mlog_core::document::{Document, DocumentOptions};
use mlog_core::gzip;
use mlog_core::index::{self, Extended, RecordIndex};
use mlog_core::search;
use mlog_core::source::Source;

#[derive(Subcommand)]
pub enum Command {
    /// Index a file and report its line count, longest line and indexing speed.
    Index { file: PathBuf },
    /// Print lines from a file. Line numbers start at 1.
    Lines {
        file: PathBuf,
        /// First line to print.
        first: u64,
        /// Number of lines to print.
        #[arg(default_value_t = 10)]
        count: u64,
        /// Cut lines longer than this many bytes.
        #[arg(long, default_value_t = 4096)]
        max_bytes: usize,
    },
    /// Search a file and print matching lines with their line numbers, or just count them.
    Search {
        file: PathBuf,
        pattern: String,
        /// Print only the number of matching lines, and timings.
        #[arg(short, long)]
        count: bool,
        /// Ignore case.
        #[arg(short, long)]
        ignore_case: bool,
        /// Select lines that don't match.
        #[arg(short = 'v', long)]
        invert: bool,
        /// Treat the pattern as a fixed string.
        #[arg(short = 'F', long, conflicts_with = "wildcard")]
        fixed: bool,
        /// Treat the pattern as a wildcard (`*`, `?`, `[...]`).
        #[arg(short = 'W', long)]
        wildcard: bool,
        /// Print at most this many lines.
        #[arg(long, default_value_t = 1000)]
        max: u64,
    },
    /// Decompress a .gz file to a visible file next to it (or to --out), via a .partial file.
    Gunzip {
        file: PathBuf,
        /// Output path. Default: the input without its .gz extension.
        #[arg(short, long)]
        out: Option<PathBuf>,
        /// Delete an existing output or leftover .partial file first, and ignore a low-disk
        /// warning.
        #[arg(long)]
        force: bool,
    },
}

pub fn run(command: Command) -> ExitCode {
    let result = match command {
        Command::Index { file } => index_file(&file),
        Command::Lines {
            file,
            first,
            count,
            max_bytes,
        } => print_lines(&file, first, count, max_bytes),
        Command::Gunzip { file, out, force } => gunzip(&file, out, force),
        Command::Search {
            file,
            pattern,
            count,
            ignore_case,
            invert,
            fixed,
            wildcard,
            max,
        } => {
            let mode = if fixed {
                search::Mode::Fixed
            } else if wildcard {
                search::Mode::Wildcard
            } else {
                search::Mode::Regex
            };
            let query = search::Query {
                pattern,
                mode,
                ignore_case,
                invert,
            };
            search_file(&file, &query, count, max)
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("mlog: {err}");
            ExitCode::FAILURE
        }
    }
}

fn open_plain(path: &Path) -> io::Result<Source> {
    if gzip::is_gzip(path)? {
        return Err(io::Error::other(format!(
            "{} is gzip-compressed. Decompress it first: mlog gunzip {}",
            path.display(),
            path.display()
        )));
    }
    Source::open(path)
}

fn index_file(path: &Path) -> io::Result<()> {
    let source = open_plain(path)?;
    let len = source.len()?;
    let mut sample = vec![0u8; 64 * 1024];
    let n = source.read_uncached(0, &mut sample)?;
    let encoding = decode::detect(&sample[..n]);

    let index = RwLock::new(RecordIndex::new());
    let started = Instant::now();
    let show_progress = io::stderr().is_terminal();
    let mut last = Instant::now();
    index::extend(&index, &source, len, &AtomicBool::new(false), |done| {
        if show_progress && last.elapsed() > Duration::from_millis(250) {
            last = Instant::now();
            eprint!(
                "\rindexing: {:.0}%",
                done as f64 * 100.0 / len.max(1) as f64
            );
        }
    })?;
    let seconds = started.elapsed().as_secs_f64();
    if show_progress {
        eprint!("\r              \r");
    }
    let index = index.into_inner().unwrap();
    let gib = len as f64 / (1u64 << 30) as f64;
    let mut out = io::stdout().lock();
    writeln!(out, "file:          {}", path.display())?;
    writeln!(out, "size:          {len} bytes ({gib:.2} GiB)")?;
    writeln!(out, "lines:         {}", index.len())?;
    writeln!(out, "longest line:  {} bytes", index.longest())?;
    writeln!(out, "encoding:      {}", encoding.encoding.name())?;
    writeln!(
        out,
        "index memory:  {:.1} MiB",
        index.memory_bytes() as f64 / (1 << 20) as f64
    )?;
    writeln!(
        out,
        "time:          {seconds:.3} s ({:.2} GiB/s)",
        gib / seconds.max(f64::EPSILON)
    )?;
    Ok(())
}

fn search_file(path: &Path, query: &search::Query, count_only: bool, max: u64) -> io::Result<()> {
    let matcher = search::Matcher::new(query).map_err(io::Error::other)?;
    open_plain(path)?;
    let started = Instant::now();
    let doc = Document::open(path, DocumentOptions::default(), std::sync::Arc::new(|| {}))?;
    while doc.status().indexing {
        std::thread::sleep(Duration::from_millis(2));
    }
    let indexed = started.elapsed().as_secs_f64();
    let snapshot = doc.snapshot();
    let len = snapshot.index.read().unwrap().scanned_to();
    let searching = Instant::now();
    let mut session =
        search::Session::new(std::sync::Arc::new(matcher), std::sync::Arc::new(|| {}));
    loop {
        session.update(&snapshot);
        if !session.is_running() {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    if let Some(err) = session.error() {
        return Err(io::Error::other(err.to_string()));
    }
    let searched = searching.elapsed().as_secs_f64();
    let results = session.results();
    let mut out = io::stdout().lock();
    if count_only {
        let gib = len as f64 / (1u64 << 30) as f64;
        writeln!(out, "matches:       {}", results.len())?;
        writeln!(
            out,
            "index:         {indexed:.3} s ({:.2} GiB/s)",
            gib / indexed.max(f64::EPSILON)
        )?;
        writeln!(
            out,
            "search:        {searched:.3} s ({:.2} GiB/s)",
            gib / searched.max(f64::EPSILON)
        )?;
        writeln!(
            out,
            "result memory: {:.1} MiB",
            results.memory_bytes() as f64 / (1 << 20) as f64
        )?;
        return Ok(());
    }
    let shown = results.len().min(max);
    let width = results
        .nth(shown.saturating_sub(1))
        .map_or(1, |l| (l + 1).max(1).ilog10() as usize + 1);
    for i in 0..shown {
        let line = results.nth(i).unwrap();
        for l in snapshot.lines(line, 1, 4096)? {
            let marker = if l.truncated { " [...]" } else { "" };
            writeln!(out, "{:>width$}  {}{marker}", line + 1, l.text)?;
        }
    }
    if results.len() > shown {
        eprintln!("({} more; use --max to show more)", results.len() - shown);
    }
    Ok(())
}

fn print_lines(path: &Path, first: u64, count: u64, max_bytes: usize) -> io::Result<()> {
    if first == 0 {
        return Err(io::Error::other("line numbers start at 1"));
    }
    let source = open_plain(path)?;
    let len = source.len()?;
    let mut sample = vec![0u8; 64 * 1024];
    let n = source.read_uncached(0, &mut sample)?;
    let encoding = decode::detect(&sample[..n]);

    // Index only as far as needed: whole chunks until the requested lines are covered.
    let first = first - 1;
    let needed = first.saturating_add(count).saturating_add(1);
    let index = RwLock::new(RecordIndex::new());
    let step = 64 * 1024 * 1024;
    loop {
        let (done, lines) = {
            let index = index.read().unwrap();
            (index.scanned_to(), index.len())
        };
        if done >= len || lines >= needed {
            break;
        }
        let to = (done + step).min(len);
        if index::extend(&index, &source, to, &AtomicBool::new(false), |_| {})? != Extended::Done {
            break;
        }
    }
    let index = index.into_inner().unwrap();
    let width = (first + count).max(1).ilog10() as usize + 1;
    let mut out = io::stdout().lock();
    let mut buf = Vec::new();
    for (i, range) in index.ranges(first, count, &source)?.into_iter().enumerate() {
        let number = first + i as u64;
        let start = if range.start == 0 {
            encoding.bom_len as u64
        } else {
            range.start
        };
        let len = range.end.saturating_sub(start);
        buf.resize(len.min(max_bytes as u64) as usize, 0);
        let n = source.read_at(start, &mut buf)?;
        let mut bytes = &buf[..n];
        if len > max_bytes as u64 && encoding.encoding == decode::Encoding::Utf8 {
            bytes = decode::trim_partial_utf8(bytes);
        }
        let text = decode::decode_line(bytes, encoding.encoding);
        let marker = if len > max_bytes as u64 { " [...]" } else { "" };
        writeln!(out, "{:>width$}  {text}{marker}", number + 1)?;
    }
    Ok(())
}

fn gunzip(gz: &Path, out: Option<PathBuf>, force: bool) -> io::Result<()> {
    if !gzip::is_gzip(gz)? {
        return Err(io::Error::other(format!(
            "{} is not gzip-compressed",
            gz.display()
        )));
    }
    let output = out.unwrap_or_else(|| gzip::default_output(gz));
    let inspection = gzip::inspect(gz, &output)?;
    let gib = |bytes: u64| bytes as f64 / (1u64 << 30) as f64;
    eprintln!(
        "{} -> {} ({}{:.2} GiB)",
        gz.display(),
        output.display(),
        if inspection.estimate_is_exact {
            ""
        } else {
            "about "
        },
        gib(inspection.estimated_len)
    );

    if let Some(existing) = &inspection.existing_output {
        if !force {
            let looks = if inspection.existing_output_matches_trailer {
                "its size matches the .gz, so it is probably a complete copy"
            } else {
                "it may be incomplete or a different file"
            };
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "{} already exists ({:.2} GiB; {looks}). Open it directly, or use --force to replace it.",
                    output.display(),
                    gib(existing.len)
                ),
            ));
        }
        std::fs::remove_file(&output)?;
    }
    let partial = gzip::partial_path(&output);
    if inspection.leftover_partial.is_some() {
        if !force {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "{} was left by an interrupted run. Delete it, or use --force.",
                    partial.display()
                ),
            ));
        }
        std::fs::remove_file(&partial)?;
    }
    if let Some(available) = inspection.available_space {
        // Leave some headroom: the estimate is approximate.
        if inspection
            .estimated_len
            .saturating_add(inspection.estimated_len / 10)
            > available
            && !force
        {
            return Err(io::Error::other(format!(
                "about {:.2} GiB needed but only {:.2} GiB free. Use --force to try anyway.",
                gib(inspection.estimated_len),
                gib(available)
            )));
        }
    }

    let progress = gzip::Progress::default();
    let done = AtomicBool::new(false);
    let started = Instant::now();
    let show_progress = io::stderr().is_terminal();
    let result = std::thread::scope(|scope| {
        if show_progress {
            scope.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    std::thread::park_timeout(Duration::from_millis(500));
                    let written = progress.written.load(Ordering::Relaxed);
                    let rate = written as f64 / started.elapsed().as_secs_f64() / (1 << 20) as f64;
                    eprint!("\rwritten {:.2} GiB ({rate:.0} MiB/s)   ", gib(written));
                }
            });
        }
        let result = gzip::decompress(gz, &output, &AtomicBool::new(false), &progress, |_| {});
        done.store(true, Ordering::Relaxed);
        result
    });
    if show_progress {
        eprintln!();
    }
    match result {
        Ok(gzip::Outcome::Complete { bytes }) => {
            let seconds = started.elapsed().as_secs_f64();
            eprintln!(
                "done: {:.2} GiB in {seconds:.1} s ({:.0} MiB/s)",
                gib(bytes),
                bytes as f64 / seconds.max(f64::EPSILON) / (1 << 20) as f64
            );
            Ok(())
        }
        Ok(gzip::Outcome::Cancelled) => Err(io::Error::other("cancelled")),
        Err(err) => Err(io::Error::new(
            err.kind(),
            format!(
                "{err}. What was decompressed so far is in {}.",
                partial.display()
            ),
        )),
    }
}
