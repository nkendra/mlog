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
use mlog_core::objects::{self, ObjectIndex, PathQuery, Rules};
use mlog_core::pack::{self, Pack};
use mlog_core::search;
use mlog_core::source::Source;

use crate::config::Store;
use crate::format;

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
    /// Index the objects in an XML file, then find objects by path or show the path at an
    /// offset. The index is kept in mlog's cache, so later runs start at once.
    Objects {
        file: PathBuf,
        /// Use this pack folder's rules instead of the pack mlog would pick.
        #[arg(long)]
        pack: Option<PathBuf>,
        /// Find objects whose path ends with this pattern (`*`, `?`, and `**` for any number
        /// of components).
        #[arg(short, long)]
        find: Option<String>,
        /// Match the pattern from the top of the path, not just its end.
        #[arg(long)]
        anchored: bool,
        /// Ignore case when finding.
        #[arg(short, long)]
        ignore_case: bool,
        /// Print the path of the object at this byte offset.
        #[arg(long)]
        at: Option<u64>,
        /// Print at most this many objects.
        #[arg(long, default_value_t = 50)]
        max: usize,
        /// Build the index again even if one is cached.
        #[arg(long)]
        rebuild: bool,
    },
    /// Check an XML file's objects: XML errors, duplicate paths, references to missing
    /// objects, and the pack's [[checks]].
    Check {
        file: PathBuf,
        /// Use this pack folder's rules instead of the pack mlog would pick.
        #[arg(long)]
        pack: Option<PathBuf>,
        /// Examples to print for each check.
        #[arg(long, default_value_t = 5)]
        examples: usize,
    },
    /// Code plugins and tools in packs: list them, trust one, run an analyzer, or test a
    /// pack's plugins.
    Plugins {
        #[command(subcommand)]
        command: PluginsCommand,
    },
    /// A CSV or TSV file as a table: its dialect, record count, and some rows.
    Table {
        file: PathBuf,
        /// The first row to print, from 1 (not counting the header).
        #[arg(default_value_t = 1)]
        first: u64,
        #[arg(default_value_t = 10)]
        count: u64,
        /// The delimiter: a character, or tab, comma, semicolon or pipe. Guessed if not given.
        #[arg(long, short)]
        delimiter: Option<String>,
        /// The first record is data, not column names.
        #[arg(long, conflicts_with = "header")]
        no_header: bool,
        /// The first record names the columns.
        #[arg(long)]
        header: bool,
        /// Only rows that pass this filter, such as 'status = DOWN and value > 500'.
        #[arg(long = "where", short = 'w', value_name = "FILTER")]
        filter: Option<String>,
        /// Sort by this column (a name, or #N).
        #[arg(long, value_name = "COLUMN")]
        sort: Option<String>,
        /// Sort in descending order.
        #[arg(long, requires = "sort")]
        desc: bool,
        /// XML: a table of this class's objects (its path and attributes), not CSV rows.
        #[arg(long, value_name = "CLASS")]
        class: Option<String>,
        /// XML: use this pack folder's rules instead of the pack mlog would pick.
        #[arg(long, requires = "class")]
        pack: Option<PathBuf>,
        /// Print statistics of these columns (comma-separated; all when none are given) over
        /// the rows that pass the filter, instead of rows.
        #[arg(
            long,
            value_name = "COLUMNS",
            num_args = 0..=1,
            default_missing_value = "",
            conflicts_with = "sort"
        )]
        stats: Option<String>,
        /// With --stats: the most common values to print per column.
        #[arg(long, default_value_t = 5, requires = "stats")]
        top: usize,
    },
    /// The structure of a JSON Lines file (or of JSON at the end of log lines): each key path,
    /// how many lines have it, its types and values, and which keys are rare, sometimes
    /// missing or of mixed types.
    Profile {
        file: PathBuf,
        /// Only key paths with a flag (rare, sometimes missing, mixed types).
        #[arg(long)]
        flagged: bool,
    },
    /// Packs: list the ones mlog finds, or check one.
    Packs {
        #[command(subcommand)]
        command: PacksCommand,
    },
    /// Serve mlog's tools to Claude Code over MCP (stdin and stdout). Claude Code starts this;
    /// set it up with `mlog setup claude`.
    Mcp,
    /// Set up an integration. `mlog setup claude` explains what Claude can see, and with
    /// --apply turns Claude on in mlog's settings and registers `mlog mcp` with Claude Code.
    Setup {
        #[command(subcommand)]
        target: SetupTarget,
    },
    /// Find and replace, or redact, into a new file: NAME.replaced.EXT next to FILE unless
    /// --out or --in-place. Each line is changed on its own, like `sed 's/…/…/g'`.
    Replace {
        file: PathBuf,
        /// What to find: a regex, unless -F or -W. Leave out to only redact.
        pattern: Option<String>,
        /// What to put in its place. In a regex, `$1` or `${name}` is a group and `$$` a dollar
        /// sign.
        #[arg(requires = "pattern")]
        replacement: Option<String>,
        /// Another find and replace, applied after PATTERN and the rules before it, like
        /// `sed -e … -e …`: a rule sees the text the ones before it made. Repeat for more. -i,
        /// -F and -W apply to every rule.
        #[arg(long = "rule", num_args = 2, value_names = ["PAT", "REP"], action = clap::ArgAction::Append)]
        rules: Vec<String>,
        /// Ignore case.
        #[arg(short, long)]
        ignore_case: bool,
        /// The pattern is a fixed string.
        #[arg(short = 'F', long, conflicts_with = "wildcard")]
        fixed: bool,
        /// The pattern is a wildcard (`*`, `?`, `[...]`).
        #[arg(short = 'W', long)]
        wildcard: bool,
        /// Replace these values with pseudonyms such as <ip-1>, numbered in file order: any of
        /// ip, email, mac, tokens, or all.
        #[arg(long, value_delimiter = ',', value_name = "KINDS")]
        redact: Vec<String>,
        /// CSV or TSV: change only this column's fields (a name, or #N).
        #[arg(long)]
        column: Option<String>,
        /// CSV or TSV: the delimiter (guessed if not given).
        #[arg(long, short, requires = "column")]
        delimiter: Option<String>,
        /// CSV or TSV: the first record is data, not column names.
        #[arg(long, requires = "column")]
        no_header: bool,
        /// Where to write.
        #[arg(short, long)]
        out: Option<PathBuf>,
        /// Write over FILE itself, through a .partial file and a rename.
        #[arg(long, conflicts_with = "out")]
        in_place: bool,
        /// Write over an existing output.
        #[arg(long)]
        force: bool,
        /// Only count the changes (and show the first ones with --show); write nothing.
        #[arg(short = 'n', long)]
        dry_run: bool,
        /// Print the first N changed lines, before and after.
        #[arg(long, value_name = "N", default_value_t = 0)]
        show: usize,
    },
    /// Decode a binary file to text with a pack's decoder: FILE.txt next to it (or --out), via
    /// a .partial file.
    Decode {
        file: PathBuf,
        /// Use this pack folder's decoder. Naming the folder is the permission: it needn't be
        /// trusted.
        #[arg(long)]
        pack: Option<PathBuf>,
        /// Output path. Default: FILE.txt.
        #[arg(short, long)]
        out: Option<PathBuf>,
        /// Delete an existing output or leftover .partial file first.
        #[arg(long)]
        force: bool,
        /// Trust the decoder first, as it is now.
        #[arg(long, conflicts_with = "pack")]
        trust: bool,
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

#[derive(Subcommand)]
pub enum SetupTarget {
    Claude {
        /// Make the changes, rather than only saying what they would be.
        #[arg(long)]
        apply: bool,
        /// Claude Code's scope for the server: user (all projects), project or local.
        #[arg(long, default_value = "user")]
        scope: String,
    },
}

#[derive(Subcommand)]
pub enum PluginsCommand {
    /// The plugins, tools and decoders of the packs mlog finds, and whether each is trusted.
    List,
    /// Trust a plugin, tool or decoder as it is now: PACK/ID, as `mlog plugins list` shows them.
    Trust { name: String },
    /// Run an analyzer on a file. Its findings are saved, as from the app, and printed.
    Run {
        file: PathBuf,
        analyzer: String,
        /// Trust the analyzer's plugin first, as it is now.
        #[arg(long)]
        trust: bool,
    },
    /// For pack authors: run every analyzer of the pack in DIR on sample files (those in
    /// DIR/samples when none are given), printing what they find. Nothing is saved, and the
    /// plugins needn't be trusted: naming the folder is the permission.
    Test { dir: PathBuf, samples: Vec<PathBuf> },
}

#[derive(Subcommand)]
pub enum PacksCommand {
    /// List the packs found on the pack paths, and any problems.
    List,
    /// Check a pack folder, and optionally which sample files it detects.
    Check { dir: PathBuf, samples: Vec<PathBuf> },
}

pub fn run(command: Command) -> ExitCode {
    let result = match command {
        Command::Objects {
            file,
            pack,
            find,
            anchored,
            ignore_case,
            at,
            max,
            rebuild,
        } => objects_cmd(&file, pack, find, anchored, ignore_case, at, max, rebuild),
        Command::Packs { command } => packs_cmd(command),
        Command::Profile { file, flagged } => profile_cmd(&file, flagged),
        Command::Plugins { command } => plugins_cmd(command),
        Command::Check {
            file,
            pack,
            examples,
        } => check_cmd(&file, pack, examples),
        Command::Mcp => mcp(),
        Command::Setup {
            target: SetupTarget::Claude { apply, scope },
        } => setup_claude(apply, &scope),
        Command::Index { file } => index_file(&file),
        Command::Lines {
            file,
            first,
            count,
            max_bytes,
        } => print_lines(&file, first, count, max_bytes),
        Command::Gunzip { file, out, force } => gunzip(&file, out, force),
        Command::Decode {
            file,
            pack,
            out,
            force,
            trust,
        } => decode_cmd(&file, pack, out, force, trust),
        Command::Replace {
            file,
            pattern,
            replacement,
            rules,
            ignore_case,
            fixed,
            wildcard,
            redact,
            column,
            delimiter,
            no_header,
            out,
            in_place,
            force,
            dry_run,
            show,
        } => {
            let mode = if fixed {
                search::Mode::Fixed
            } else if wildcard {
                search::Mode::Wildcard
            } else {
                search::Mode::Regex
            };
            let rule = |pattern: String, replacement: String| mlog_core::transform::Rule {
                query: search::Query {
                    pattern,
                    mode,
                    ignore_case,
                    invert: false,
                },
                replacement,
            };
            let mut all: Vec<_> = pattern
                .map(|p| rule(p, replacement.unwrap_or_default()))
                .into_iter()
                .collect();
            for pair in rules.chunks(2) {
                all.push(rule(pair[0].clone(), pair[1].clone()));
            }
            replace_cmd(
                &file,
                ReplaceArgs {
                    rules: all,
                    redact,
                    column,
                    delimiter,
                    no_header,
                    out,
                    in_place,
                    force,
                    dry_run,
                    show,
                },
            )
        }
        Command::Table {
            file,
            first,
            count,
            filter,
            sort,
            desc,
            class: Some(class),
            pack,
            stats,
            top,
            ..
        } => object_table_cmd(
            &file,
            &class,
            pack,
            TableArgs {
                first,
                count,
                delimiter: None,
                no_header: false,
                header: false,
                filter,
                sort,
                desc,
                stats: stats.map(|s| stats_columns(&s)),
                top,
            },
        ),
        Command::Table {
            file,
            first,
            count,
            delimiter,
            no_header,
            header,
            filter,
            sort,
            desc,
            stats,
            top,
            ..
        } => table_cmd(
            &file,
            TableArgs {
                first,
                count,
                delimiter,
                no_header,
                header,
                filter,
                sort,
                desc,
                stats: stats.map(|s| stats_columns(&s)),
                top,
            },
        ),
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

/// `mlog profile FILE`: a JSON Lines structure profile.
fn profile_cmd(path: &Path, flagged: bool) -> io::Result<()> {
    use mlog_core::document::{Document, DocumentOptions};
    use mlog_core::jsonl::{self, JsonType};
    open_plain(path)?;
    let started = Instant::now();
    let doc = Document::open(path, DocumentOptions::default(), std::sync::Arc::new(|| {}))?;
    while doc.status().indexing {
        std::thread::sleep(Duration::from_millis(5));
    }
    let lines_seconds = started.elapsed().as_secs_f64();
    let started = Instant::now();
    let p = jsonl::profile(
        &doc.snapshot(),
        &mlog_core::table::ScanProgress::default(),
        &AtomicBool::new(false),
    )?;
    let mut out = io::stdout().lock();
    let line_no = |l: u64| format::count(l + 1);
    writeln!(
        out,
        "lines:    {} (indexed in {lines_seconds:.2} s), profiled in {:.2} s",
        format::count(p.lines),
        started.elapsed().as_secs_f64()
    )?;
    let mut what = format!("{} JSON objects", format::count(p.objects));
    if p.embedded > 0 {
        what.push_str(&format!(
            ", {} of them at the end of a line of text",
            format::count(p.embedded)
        ));
    }
    if p.blank > 0 {
        what.push_str(&format!("; {} blank", format::count(p.blank)));
    }
    if let Some(first) = p.first_not_json {
        what.push_str(&format!(
            "; {} not JSON (the first at line {})",
            format::count(p.not_json),
            line_no(first)
        ));
    }
    writeln!(out, "objects:  {what}")?;
    let mut keys = format!("{} key paths", format::count(p.keys.len() as u64));
    if p.untracked > 0 {
        keys.push_str(&format!(
            "; {} values under further keys not profiled (keys that are data, such as ids?)",
            format::count(p.untracked)
        ));
    }
    writeln!(out, "keys:     {keys}")?;
    let name = |t: JsonType| match t {
        JsonType::Object => "object",
        JsonType::Array => "array",
        JsonType::String => "string",
        JsonType::Number => "number",
        JsonType::Bool => "bool",
        JsonType::Null => "null",
    };
    for k in &p.keys {
        if flagged && k.flags.is_empty() {
            continue;
        }
        writeln!(out)?;
        let mut head = format!(
            "{}: in {} of {} lines ({})",
            k.path,
            format::count(k.lines),
            format::count(k.parent_lines),
            format::share(k.lines, k.parent_lines.max(k.lines))
        );
        if !k.flags.is_empty() {
            head.push_str(&format!("  [{}]", k.flags.join(", ")));
        }
        writeln!(out, "{head}")?;
        let types: Vec<String> = k
            .types
            .iter()
            .map(|t| {
                if k.types.len() == 1 {
                    name(t.kind).to_string()
                } else {
                    format!(
                        "{} {} (first at line {})",
                        name(t.kind),
                        format::count(t.count),
                        line_no(t.first_line)
                    )
                }
            })
            .collect();
        writeln!(out, "    {}", types.join(", "))?;
        if let (Some(min), Some(max), Some(mean)) = (k.min, k.max, k.mean) {
            writeln!(
                out,
                "    min {} (line {})  max {} (line {})  mean {}",
                format::number(min.value),
                line_no(min.line),
                format::number(max.value),
                line_no(max.line),
                format::number(mean)
            )?;
        }
        match k.distinct {
            Some(n) if n > 0 => {
                let top: Vec<String> = k
                    .top
                    .iter()
                    .map(|(v, c)| format!("{} ×{}", short(v, 30), format::count(*c)))
                    .collect();
                writeln!(
                    out,
                    "    {} different: {}",
                    format::count(n),
                    top.join(", ")
                )?;
            }
            _ if k.many_values => writeln!(
                out,
                "    more than {} different values",
                format::count(jsonl::MAX_VALUES as u64)
            )?,
            _ => {}
        }
    }
    Ok(())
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

/// `mlog decode FILE`: a pack decoder's text, written next to the file.
fn decode_cmd(
    path: &Path,
    pack_dir: Option<PathBuf>,
    out: Option<PathBuf>,
    force: bool,
    trust_it: bool,
) -> io::Result<()> {
    use mlog_core::decoder;
    use mlog_core::plugin::Runnable;
    let store = Store::default_location();
    let packs = match &pack_dir {
        Some(dir) => {
            let settings = store.load_settings().0;
            let chosen = Pack::load(dir).map_err(io::Error::other)?;
            let chosen = store
                .discover_packs(&settings)
                .resolve_with(chosen)
                .map_err(io::Error::other)?;
            pack::Packs {
                packs: vec![chosen],
                problems: Vec::new(),
            }
        }
        None => store.discover_packs(&store.load_settings().0),
    };
    let Some((pack, decl)) = decoder::find(&packs, path)? else {
        return Err(io::Error::other(format!(
            "no pack decoder is for {}{}",
            path.display(),
            if pack_dir.is_some() {
                " in that pack"
            } else {
                " (`mlog plugins list` shows the decoders mlog finds)"
            }
        )));
    };
    let runnable = Runnable::decoder(pack, decl);
    if pack_dir.is_none() {
        let trust = store.trust();
        if trust_it {
            trust.trust(&runnable)?;
        } else if !trust.is_trusted(&runnable) {
            return Err(io::Error::other(format!(
                "{}/{} isn't trusted. It runs {}. Trust it with --trust, or `mlog plugins trust {}/{}`",
                pack.id,
                decl.id,
                runnable.describe(),
                pack.id,
                decl.id
            )));
        }
    }
    let output = out.unwrap_or_else(|| decoder::default_output(path));
    let partial = gzip::partial_path(&output);
    for existing in [&output, &partial] {
        if existing.exists() {
            if !force {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!(
                        "{} already exists. Open it directly, or use --force to decode again.",
                        existing.display()
                    ),
                ));
            }
            std::fs::remove_file(existing)?;
        }
    }
    eprintln!(
        "{} -> {} with {}/{} ({})",
        path.display(),
        output.display(),
        pack.id,
        decl.id,
        decl.title
    );
    let started = Instant::now();
    let progress = gzip::Progress::default();
    match decoder::run(
        decl,
        path,
        &output,
        &AtomicBool::new(false),
        &progress,
        |_| {},
    ) {
        Ok(gzip::Outcome::Complete { bytes }) => {
            let seconds = started.elapsed().as_secs_f64();
            println!(
                "wrote:    {} ({}) in {seconds:.2} s",
                output.display(),
                format::bytes(bytes)
            );
            Ok(())
        }
        Ok(gzip::Outcome::Cancelled) => Err(io::Error::other("cancelled")),
        Err(e) => {
            if partial.exists() {
                eprintln!("What was decoded is in {}.", partial.display());
            }
            Err(e)
        }
    }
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

/// The XML rules for a file: from `--pack`, or the pack that detects it, or generic rules.
fn rules_for(path: &Path, pack_dir: Option<PathBuf>) -> io::Result<(Rules, String)> {
    let pack = pack_for(path, pack_dir)?;
    Ok(rules_of(pack.as_ref(), path))
}

/// The pack's rules, or generic ones for `path` (which may take a repeated element as the
/// objects; see `objects::generic_rules`).
fn rules_of(pack: Option<&Pack>, path: &Path) -> (Rules, String) {
    match pack {
        Some(p) if p.xml.is_some() => {
            let title = format!("pack {}", p.id);
            (Rules::new(p.xml.as_ref().unwrap()), title)
        }
        _ => {
            let xml = mlog_core::objects::generic_rules_for(path).unwrap_or_default();
            let title = match xml.objects.matches.element.first() {
                Some(e) => format!("generic rules, with each <{e}> as a record"),
                None => "generic rules".into(),
            };
            (Rules::new(&xml), title)
        }
    }
}

/// The pack for `path`: the one in `pack_dir`, or the one mlog would pick.
fn pack_for(path: &Path, pack_dir: Option<PathBuf>) -> io::Result<Option<Pack>> {
    let store = Store::default_location();
    let settings = store.load_settings().0;
    let packs = store.discover_packs(&settings);
    Ok(match pack_dir {
        Some(dir) => {
            let chosen = Pack::load(&dir).map_err(io::Error::other)?;
            Some(packs.resolve_with(chosen).map_err(io::Error::other)?)
        }
        None => {
            let mut sample = vec![0u8; pack::DETECT_SAMPLE];
            let n = Source::open(path)?.read_uncached(0, &mut sample)?;
            packs.for_file(path, &sample[..n]).cloned()
        }
    })
}

#[allow(clippy::too_many_arguments)]
fn objects_cmd(
    path: &Path,
    pack_dir: Option<PathBuf>,
    find: Option<String>,
    anchored: bool,
    ignore_case: bool,
    at: Option<u64>,
    max: usize,
    rebuild: bool,
) -> io::Result<()> {
    open_plain(path)?;
    let (rules, rules_name) = rules_for(path, pack_dir)?;
    let cache = Store::default_location().objects_cache();
    if rebuild {
        let base = objects::index_base(&cache, path, &rules)?;
        for ext in ["meta", "rec", "ids"] {
            let _ = std::fs::remove_file(base.with_extension(ext));
            let mut p = base.as_os_str().to_owned();
            p.push(format!(".{ext}"));
            let _ = std::fs::remove_file(PathBuf::from(p));
        }
    }
    let started = Instant::now();
    let index = open_index(path, &rules, &cache)?;
    let elapsed = started.elapsed().as_secs_f64();
    let mut out = io::stdout().lock();
    writeln!(out, "rules:      {rules_name}")?;
    writeln!(out, "objects:    {}", index.len())?;
    writeln!(out, "classes:    {}", index.meta.classes.len())?;
    writeln!(
        out,
        "index:      {:.1} MiB on disk, built in {:.1} s{}",
        index.disk_bytes() as f64 / (1 << 20) as f64,
        index.meta.build_seconds,
        if elapsed + 0.5 < index.meta.build_seconds {
            format!(" (cached; opened in {:.2} s)", elapsed)
        } else {
            String::new()
        }
    )?;
    if let Some(offset) = at {
        match index.at_offset(offset)? {
            Some(o) => writeln!(out, "at {offset}:    {}", index.path(o.index)?)?,
            None => writeln!(out, "at {offset}:    (no object)")?,
        }
    }
    if let Some(pattern) = find {
        find_objects(&mut out, &index, &pattern, anchored, ignore_case, max)?;
    }
    Ok(())
}

/// Opens the object index from the cache or builds it, showing progress on a terminal.
fn open_index(path: &Path, rules: &Rules, cache: &Path) -> io::Result<ObjectIndex> {
    let progress = std::sync::Arc::new(objects::Progress::default());
    let cancel = AtomicBool::new(false);
    let total = std::fs::metadata(path)?.len();
    let show = io::stderr().is_terminal();
    let index = std::thread::scope(|scope| {
        let p = progress.clone();
        let done = std::sync::Arc::new(AtomicBool::new(false));
        let d = done.clone();
        if show {
            scope.spawn(move || {
                while !d.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(500));
                    let bytes = p.bytes.load(Ordering::Relaxed);
                    if bytes > 0 {
                        eprint!(
                            "\rindexing objects: {:5.1}%  {} objects ",
                            bytes as f64 * 100.0 / total.max(1) as f64,
                            p.objects.load(Ordering::Relaxed)
                        );
                    }
                }
            });
        }
        let r = objects::open_or_build(cache, path, rules, &progress, &cancel);
        done.store(true, Ordering::Relaxed);
        r
    })?;
    if show {
        eprint!("\r{:60}\r", "");
    }
    Ok(index)
}

/// `mlog check`: runs the checks and prints a summary with examples.
fn check_cmd(path: &Path, pack_dir: Option<PathBuf>, examples: usize) -> io::Result<()> {
    open_plain(path)?;
    let pack = pack_for(path, pack_dir)?;
    let (rules, rules_name) = rules_of(pack.as_ref(), path);
    let cache = Store::default_location().objects_cache();
    let index = open_index(path, &rules, &cache)?;
    let checks = pack.as_ref().map_or(&[][..], |p| p.checks.as_slice());
    let progress = std::sync::Arc::new(mlog_core::checks::Progress::default());
    let cancel = AtomicBool::new(false);
    let show = io::stderr().is_terminal();
    let options = mlog_core::checks::Options {
        examples: examples.max(1),
        names: mlog_core::query::AttributeNames::for_pack(pack.as_ref()),
    };
    let report = std::thread::scope(|scope| {
        let done = std::sync::Arc::new(AtomicBool::new(false));
        if show {
            let (p, d) = (progress.clone(), done.clone());
            scope.spawn(move || {
                while !d.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(500));
                    eprint!("\r{:40}", p.describe());
                }
            });
        }
        let r = mlog_core::checks::run(&index, path, checks, &options, &progress, &cancel);
        done.store(true, Ordering::Relaxed);
        r
    })?;
    if show {
        eprint!("\r{:40}\r", "");
    }
    let mut out = io::stdout().lock();
    writeln!(out, "rules:       {rules_name}, {} checks", checks.len())?;
    writeln!(
        out,
        "checked:     {} objects, {} references, in {:.1} s",
        format::count(report.objects),
        format::count(report.references),
        report.seconds
    )?;
    let phases: Vec<String> = report
        .timings
        .iter()
        .map(|(name, s)| format!("{name} {s:.1} s"))
        .collect();
    writeln!(out, "phases:      {}", phases.join(", "))?;
    for note in &report.notes {
        writeln!(out, "note:        {note}")?;
    }
    for r in &report.results {
        let severity = format!("{:?}", r.severity).to_lowercase();
        writeln!(
            out,
            "\n{severity:<8} {:<24} {:>10}  {}",
            r.id,
            format::count(r.count),
            r.title
        )?;
        for v in r.examples.iter().take(examples) {
            let at = v
                .path
                .as_deref()
                .map_or(format!("@{}", v.offset), |p| p.to_string());
            writeln!(out, "         {at}\n           {}", v.message)?;
        }
    }
    Ok(())
}

fn find_objects(
    out: &mut impl Write,
    index: &ObjectIndex,
    pattern: &str,
    anchored: bool,
    ignore_case: bool,
    max: usize,
) -> io::Result<()> {
    let query = PathQuery::new(pattern, index.rules.separator(), anchored, ignore_case);
    let started = Instant::now();
    let mut hits = Vec::new();
    let mut total = 0u64;
    let looked = index.search(
        &query,
        &AtomicBool::new(false),
        &std::sync::atomic::AtomicU64::new(0),
        |i| {
            total += 1;
            if hits.len() < max {
                hits.push(i);
            }
            true
        },
    )?;
    let elapsed = started.elapsed();
    for i in hits {
        let o = index.get(i)?;
        writeln!(out, "{:>14}  {}", o.start, index.path(i)?)?;
    }
    writeln!(
        out,
        "{total} objects match {pattern:?}; looked at {looked} in {:.2} s",
        elapsed.as_secs_f64()
    )?;
    Ok(())
}

fn packs_cmd(command: PacksCommand) -> io::Result<()> {
    let mut out = io::stdout().lock();
    match command {
        PacksCommand::List => {
            let store = Store::default_location();
            let settings = store.load_settings().0;
            let paths = store.pack_paths(&settings);
            writeln!(out, "Pack paths:")?;
            for p in &paths {
                writeln!(
                    out,
                    "  {}{}",
                    p.display(),
                    if p.exists() { "" } else { "  (missing)" }
                )?;
            }
            let packs = pack::Packs::discover(&paths);
            writeln!(out, "Packs:")?;
            if packs.packs.is_empty() {
                writeln!(out, "  (none)")?;
            }
            for p in &packs.packs {
                writeln!(
                    out,
                    "  {:<24} {}{}",
                    p.id,
                    p.dir.display(),
                    p.extends
                        .as_ref()
                        .map(|e| format!("  (extends {e})"))
                        .unwrap_or_default()
                )?;
            }
            for problem in &packs.problems {
                writeln!(out, "Problem: {problem}")?;
            }
            Ok(())
        }
        PacksCommand::Check { dir, samples } => {
            let pack = Pack::load(&dir).map_err(io::Error::other)?;
            writeln!(out, "{}: schema {} OK", pack.id, pack.schema_version)?;
            for sample in samples {
                let mut bytes = vec![0u8; pack::DETECT_SAMPLE];
                let n = Source::open(&sample)?.read_uncached(0, &mut bytes)?;
                let yes = pack.detects(&sample, &bytes[..n]);
                writeln!(
                    out,
                    "  {}: {}",
                    sample.display(),
                    if yes { "detected" } else { "not detected" }
                )?;
            }
            Ok(())
        }
    }
}

/// `mlog mcp`: the MCP server on stdin and stdout. Nothing else may write to stdout.
fn mcp() -> io::Result<()> {
    let store = Store::default_location();
    let (settings, problem) = store.load_settings();
    if let Some(problem) = problem {
        eprintln!("mlog: {problem}");
    }
    if !settings.claude.enabled {
        return Err(io::Error::other(
            "Claude is off in mlog's settings. Run `mlog setup claude` to see what turning it on \
             means, then `mlog setup claude --apply`.",
        ));
    }
    let state = store.load_state();
    let mut known = state.open.clone();
    known.extend(state.recent.iter().map(|r| r.path.clone()));
    let workspace = mlog_core::query::Workspace::new(mlog_core::query::Options {
        packs: store.discover_packs(&settings),
        objects_cache: store.objects_cache(),
        findings: store.findings(),
        redact: settings.claude.redact.clone(),
        limits: mlog_core::query::Limits::default(),
        index_wait: Duration::from_secs(120),
        known_files: known,
    })
    .map_err(io::Error::other)?;
    let audit = if settings.claude.no_audit {
        None
    } else {
        store.audit_log().map(mlog_ai::Audit::new)
    };
    let server = mlog_ai::MlogServer::new(workspace, audit).with_trust(store.trust());
    mlog_ai::serve_stdio(server).map_err(io::Error::other)
}

/// `mlog setup claude`: explains, and with `apply`, turns Claude on and registers the server.
fn setup_claude(apply: bool, scope: &str) -> io::Result<()> {
    if !["user", "project", "local"].contains(&scope) {
        return Err(io::Error::other("--scope is user, project or local"));
    }
    let exe = std::env::current_exe()?;
    let store = Store::default_location();
    let (mut settings, _) = store.load_settings();
    let redact = &settings.claude.redact;
    let mut masked = Vec::new();
    for (on, what) in [
        (redact.ip, "IP addresses"),
        (redact.email, "email addresses"),
        (redact.mac, "MAC addresses"),
        (redact.tokens, "long tokens and keys"),
    ] {
        if on {
            masked.push(what.to_string());
        }
    }
    if !redact.custom.is_empty() {
        masked.push(format!("{} custom patterns", redact.custom.len()));
    }
    let mut out = io::stdout().lock();
    writeln!(
        out,
        "With Claude on, Claude Code can ask mlog about files through MCP tools: search, count, \
         read lines, summarise errors, and look up XML objects. mlog never sends a whole file. \
         Each answer is at most about 20 KB, and it goes to Claude only when Claude asks for it.\n"
    )?;
    writeln!(
        out,
        "Replaced by pseudonyms before sending: {}.",
        if masked.is_empty() {
            "nothing".to_string()
        } else {
            masked.join(", ")
        }
    )?;
    if let Some(audit) = store.audit_log().filter(|_| !settings.claude.no_audit) {
        writeln!(out, "Every tool call is logged in {}.", audit.display())?;
    }
    writeln!(
        out,
        "Claude can write findings and marks, which mlog shows; nothing else is changed.\n"
    )?;
    let args = [
        "mcp",
        "add",
        "--scope",
        scope,
        "mlog",
        "--",
        &exe.to_string_lossy(),
        "mcp",
    ];
    if !apply {
        writeln!(
            out,
            "To turn Claude on and register mlog with Claude Code, run:"
        )?;
        writeln!(out, "  mlog setup claude --apply")?;
        writeln!(
            out,
            "which sets [claude] enabled = true in mlog's settings and runs:"
        )?;
        writeln!(out, "  claude {}", args.join(" "))?;
        return Ok(());
    }
    settings.claude.enabled = true;
    store.save_settings(&settings).map_err(io::Error::other)?;
    writeln!(out, "Claude is on in mlog's settings.")?;
    match std::process::Command::new("claude").args(args).status() {
        Ok(status) if status.success() => {
            writeln!(
                out,
                "mlog is registered with Claude Code. Start `claude` and ask it about a file."
            )?;
        }
        Ok(status) => {
            writeln!(out, "`claude mcp add` failed ({status}). Run it yourself:")?;
            writeln!(out, "  claude {}", args.join(" "))?;
        }
        Err(_) => {
            writeln!(
                out,
                "Claude Code (`claude`) wasn't found. Once it is installed, run:"
            )?;
            writeln!(out, "  claude {}", args.join(" "))?;
        }
    }
    Ok(())
}

fn plugins_cmd(command: PluginsCommand) -> io::Result<()> {
    use mlog_core::plugin::{self, Runnable};
    let store = Store::default_location();
    let settings = store.load_settings().0;
    let packs = store.discover_packs(&settings);
    let trust = store.trust();
    let mut out = io::stdout().lock();
    match command {
        PluginsCommand::List => {
            let mut any = false;
            for p in &packs.packs {
                for plugin_decl in &p.plugins {
                    any = true;
                    let r = Runnable::plugin(p, plugin_decl);
                    writeln!(
                        out,
                        "{}/{}  plugin, {}\n  {}",
                        p.id,
                        plugin_decl.id,
                        if trust.is_trusted(&r) {
                            "trusted"
                        } else {
                            "not trusted"
                        },
                        r.describe()
                    )?;
                    for a in &plugin_decl.analyzers {
                        writeln!(out, "    {:<24} {}", a.name, a.title)?;
                    }
                }
                for d in &p.decoders {
                    any = true;
                    let r = Runnable::decoder(p, d);
                    let mut handles: Vec<String> =
                        d.extensions.iter().map(|e| format!("*.{e}")).collect();
                    if let Some(m) = &d.magic {
                        handles.push(format!("starting {m}"));
                    }
                    writeln!(
                        out,
                        "{}/{}  decoder, {}\n  {}\n    {} ({})",
                        p.id,
                        d.id,
                        if trust.is_trusted(&r) {
                            "trusted"
                        } else {
                            "not trusted"
                        },
                        r.describe(),
                        d.title,
                        handles.join(", ")
                    )?;
                }
                for tool in &p.tools {
                    any = true;
                    let r = Runnable::tool(p, tool);
                    writeln!(
                        out,
                        "{}/{}  tool, {}\n  {}\n    {}",
                        p.id,
                        tool.id,
                        if trust.is_trusted(&r) {
                            "trusted"
                        } else {
                            "not trusted"
                        },
                        r.describe(),
                        tool.title
                    )?;
                }
            }
            if !any {
                writeln!(out, "No packs with plugins, tools or decoders.")?;
            }
            Ok(())
        }
        PluginsCommand::Trust { name } => {
            let (pack_id, id) = name
                .split_once('/')
                .ok_or_else(|| io::Error::other("give PACK/ID, as `mlog plugins list` shows"))?;
            let pack = packs
                .packs
                .iter()
                .find(|p| p.id == pack_id)
                .ok_or_else(|| io::Error::other(format!("no pack {pack_id:?}")))?;
            let r = if let Some(p) = pack.plugins.iter().find(|p| p.id == id) {
                Runnable::plugin(pack, p)
            } else if let Some(t) = pack.tools.iter().find(|t| t.id == id) {
                Runnable::tool(pack, t)
            } else if let Some(d) = pack.decoders.iter().find(|d| d.id == id) {
                Runnable::decoder(pack, d)
            } else {
                return Err(io::Error::other(format!(
                    "{pack_id} has no plugin, tool or decoder {id:?}"
                )));
            };
            trust.trust(&r)?;
            writeln!(out, "Trusted: {}", r.describe())?;
            Ok(())
        }
        PluginsCommand::Run {
            file,
            analyzer,
            trust: trust_it,
        } => {
            open_plain(&file)?;
            let pack = pack_for(&file, None)?
                .ok_or_else(|| io::Error::other("no pack applies to this file"))?;
            let pack = std::sync::Arc::new(pack);
            let found = plugin::analyzers(&pack)
                .into_iter()
                .find(|a| a.analyzer.name == analyzer)
                .ok_or_else(|| {
                    io::Error::other(format!("pack {} has no analyzer {analyzer:?}", pack.id))
                })?;
            let r = Runnable::plugin(&pack, &found.plugin);
            if !trust.is_trusted(&r) {
                if !trust_it {
                    return Err(io::Error::other(format!(
                        "plugin {}/{} isn't trusted. It runs: {}\nRun again with --trust to \
                         trust it, or use `mlog plugins trust {}/{}`.",
                        pack.id,
                        found.plugin.id,
                        r.describe(),
                        pack.id,
                        found.plugin.id
                    )));
                }
                trust.trust(&r)?;
            }
            let workspace = store.plugin_workspace(packs).map_err(io::Error::other)?;
            let started = findings_now();
            let outcome = run_with_progress(&workspace, &found, &file)?;
            let canonical = std::fs::canonicalize(&file)?;
            let added: Vec<_> = store
                .findings()
                .list(&canonical)?
                .into_iter()
                .filter(|f| f.id >= started && f.source == found.plugin.id)
                .collect();
            print_outcome(&mut out, &outcome, &added)
        }
        PluginsCommand::Test { dir, samples } => {
            let pack = Pack::load(&dir).map_err(io::Error::other)?;
            let pack = std::sync::Arc::new(packs.resolve_with(pack).map_err(io::Error::other)?);
            let samples = if samples.is_empty() {
                let mut found: Vec<PathBuf> = std::fs::read_dir(dir.join("samples"))
                    .map(|d| {
                        d.flatten()
                            .map(|e| e.path())
                            .filter(|p| p.is_file())
                            .collect()
                    })
                    .unwrap_or_default();
                found.sort();
                found
            } else {
                samples
            };
            if samples.is_empty() {
                return Err(io::Error::other(
                    "no sample files: give some, or put them in the pack's samples folder",
                ));
            }
            let analyzers = plugin::analyzers(&pack);
            if analyzers.is_empty() {
                return Err(io::Error::other(format!("pack {} has no plugins", pack.id)));
            }
            // Findings go to a temporary folder; the pack is the only one, so it applies.
            let scratch =
                std::env::temp_dir().join(format!("mlog-plugin-test-{}", std::process::id()));
            let test_store = Store {
                data: Some(scratch.clone()),
                ..store.clone()
            };
            let only = mlog_core::pack::Packs {
                packs: vec![(*pack).clone()],
                problems: Vec::new(),
            };
            let workspace = test_store
                .plugin_workspace(only)
                .map_err(io::Error::other)?;
            let mut failures = 0;
            for sample in &samples {
                let mut bytes = vec![0u8; pack::DETECT_SAMPLE];
                let n = Source::open(sample)?.read_uncached(0, &mut bytes)?;
                let detected = pack.detects(sample, &bytes[..n]);
                writeln!(
                    out,
                    "{}{}",
                    sample.display(),
                    if detected {
                        ""
                    } else {
                        "  (the pack doesn't detect it)"
                    }
                )?;
                for a in &analyzers {
                    write!(out, "  {}: ", a.analyzer.name)?;
                    out.flush()?;
                    let started = findings_now();
                    match run_with_progress(&workspace, a, sample) {
                        Ok(outcome) => {
                            let canonical = std::fs::canonicalize(sample)?;
                            let added: Vec<_> = test_store
                                .findings()
                                .list(&canonical)?
                                .into_iter()
                                .filter(|f| f.id >= started)
                                .collect();
                            print_outcome(&mut out, &outcome, &added)?;
                        }
                        Err(e) => {
                            failures += 1;
                            writeln!(out, "FAILED\n    {}", e.to_string().replace('\n', "\n    "))?;
                        }
                    }
                }
            }
            let _ = std::fs::remove_dir_all(&scratch);
            if failures > 0 {
                return Err(io::Error::other(format!("{failures} analyzer runs failed")));
            }
            Ok(())
        }
    }
}

/// Microseconds since 1970, as finding ids are.
fn findings_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64)
}

fn run_with_progress(
    workspace: &mlog_core::query::Workspace,
    analyzer: &mlog_core::plugin::Analyzer,
    file: &Path,
) -> io::Result<mlog_core::plugin::Outcome> {
    let show = io::stderr().is_terminal();
    let events = |e: mlog_core::plugin::Event| match e {
        mlog_core::plugin::Event::Progress { message, .. } if show => {
            eprint!(
                "\r{:70}\r{}",
                "",
                message.chars().take(70).collect::<String>()
            );
        }
        mlog_core::plugin::Event::Log(message) => eprintln!("[{}] {message}", analyzer.plugin.id),
        _ => {}
    };
    let outcome =
        mlog_core::plugin::analyze(workspace, analyzer, file, &events, &AtomicBool::new(false))
            .map_err(io::Error::other);
    if show {
        eprint!("\r{:70}\r", "");
    }
    outcome
}

fn print_outcome(
    out: &mut impl Write,
    outcome: &mlog_core::plugin::Outcome,
    added: &[mlog_core::findings::Finding],
) -> io::Result<()> {
    writeln!(
        out,
        "{} ({} findings, {} calls answered in {:.2} s, {:.2} s in all)",
        outcome.summary,
        format::count(outcome.findings),
        format::count(outcome.calls),
        outcome.host_seconds,
        outcome.seconds
    )?;
    for f in added.iter().take(10) {
        let line = f.line.map_or(String::new(), |l| {
            format!("line {}: ", format::count(l + 1))
        });
        writeln!(out, "    {line}{}", f.title)?;
    }
    if added.len() > 10 {
        writeln!(out, "    and {} more", added.len() - 10)?;
    }
    Ok(())
}

/// Parses a delimiter given by name or as one character.
fn parse_delimiter(text: &str) -> io::Result<u8> {
    Ok(match text.to_ascii_lowercase().as_str() {
        "tab" | "\\t" | "\t" => b'\t',
        "comma" => b',',
        "semicolon" => b';',
        "pipe" => b'|',
        "space" => b' ',
        _ if text.len() == 1 && text.is_ascii() => text.as_bytes()[0],
        _ => {
            return Err(io::Error::other(format!(
                "a delimiter is one character, or tab, comma, semicolon, pipe or space: {text:?}"
            )));
        }
    })
}

/// `mlog table FILE --class CLASS`: the objects of one class as a table.
fn object_table_cmd(
    path: &Path,
    class: &str,
    pack_dir: Option<PathBuf>,
    args: TableArgs,
) -> io::Result<()> {
    use mlog_core::document::{Document, DocumentOptions};
    use mlog_core::object_table::{self, ObjectTable};
    use mlog_core::table::ScanProgress;
    use mlog_core::table_query::{self, Engine, Filter, RowOrder, Rows, SortKey};
    if args.first == 0 {
        return Err(io::Error::other("rows count from 1"));
    }
    open_plain(path)?;
    let pack = pack_for(path, pack_dir)?;
    let (rules, rules_name) = rules_of(pack.as_ref(), path);
    let cache = Store::default_location().objects_cache();
    let index = open_index(path, &rules, &cache)?;
    let number = index.class_number(class).ok_or_else(|| {
        io::Error::other(format!(
            "no class {class:?}; `mlog objects FILE` and the Objects panel list them"
        ))
    })?;
    let started = Instant::now();
    let doc = Document::open(path, DocumentOptions::default(), std::sync::Arc::new(|| {}))?;
    while doc.status().indexing {
        std::thread::sleep(Duration::from_millis(5));
    }
    let lines_seconds = started.elapsed().as_secs_f64();
    let (progress, cancel) = (ScanProgress::default(), AtomicBool::new(false));
    let started = Instant::now();
    let objects = object_table::class_objects(&index, number, &progress, &cancel)?;
    let list_seconds = started.elapsed().as_secs_f64();
    let snapshot = doc.snapshot();
    let names = mlog_core::query::AttributeNames::for_pack(pack.as_ref());
    let started = Instant::now();
    let columns = object_table::sample_columns(&index, &snapshot, &names, &objects, 400)?;
    let columns_seconds = started.elapsed().as_secs_f64();
    let table = ObjectTable {
        index: std::sync::Arc::new(index),
        snapshot,
        names,
        class: number,
        objects: std::sync::Arc::new(objects),
        columns,
    };
    let mut out = io::stdout().lock();
    writeln!(out, "rules:    {rules_name}")?;
    writeln!(
        out,
        "rows:     {} objects of {class} (lines indexed in {lines_seconds:.2} s, objects \
         listed in {list_seconds:.2} s, columns sampled in {columns_seconds:.2} s)",
        format::count(table.objects.len() as u64)
    )?;
    writeln!(out, "columns:  {}", table.columns.join(" | "))?;
    let mut order = RowOrder::new(table.rows());
    if let Some(text) = &args.filter {
        let f = Filter::parse(text, &table.columns).map_err(io::Error::other)?;
        let started = Instant::now();
        let set = table.filter(&f, &progress, &cancel)?;
        writeln!(
            out,
            "matching: {} rows in {:.2} s",
            format::count(set.len()),
            started.elapsed().as_secs_f64()
        )?;
        order = RowOrder::new(Rows::Matching(std::sync::Arc::new(set)));
    }
    if let Some(columns) = &args.stats {
        return print_stats(
            &mut out,
            &table,
            &order.rows,
            &table.columns,
            columns,
            args.top,
        );
    }
    if let Some(name) = &args.sort {
        let column = table_query::column(&table.columns, name).map_err(io::Error::other)?;
        let key = SortKey {
            column,
            descending: args.desc,
        };
        let started = Instant::now();
        let sorted = table.sort(&order.rows, key, &progress, &cancel)?;
        writeln!(
            out,
            "sorted:   by {}{} in {:.2} s",
            table.columns[column],
            if args.desc { ", descending" } else { "" },
            started.elapsed().as_secs_f64()
        )?;
        order.sorted = Some((key, std::sync::Arc::new(sorted)));
    }
    let positions: Vec<u64> = ((args.first - 1)..(args.first - 1 + args.count))
        .map_while(|row| order.record(row))
        .collect();
    let (rows, extra) = table.read(&positions)?;
    let cell = |s: &str| {
        if s.chars().count() > 40 {
            format!("{}…", s.chars().take(39).collect::<String>())
        } else {
            s.to_string()
        }
    };
    for row in rows {
        let cells: Vec<String> = row.cells.iter().map(|c| cell(c)).collect();
        writeln!(
            out,
            "{:>8}  line {}  {}",
            format::count(row.position + 1),
            format::count(row.line + 1),
            cells.join(" | ")
        )?;
    }
    if !extra.is_empty() {
        writeln!(out, "also seen: {}", extra.join(", "))?;
    }
    Ok(())
}

struct TableArgs {
    first: u64,
    count: u64,
    delimiter: Option<String>,
    no_header: bool,
    header: bool,
    filter: Option<String>,
    sort: Option<String>,
    desc: bool,
    /// Print these columns' statistics (all when empty) instead of rows.
    stats: Option<Vec<String>>,
    top: usize,
}

/// `a,b` → `["a", "b"]`; empty for all columns.
fn stats_columns(text: &str) -> Vec<String> {
    text.split(',')
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map(String::from)
        .collect()
}

/// Prints `--stats`: each column's statistics, with timing.
fn print_stats(
    out: &mut impl Write,
    engine: &dyn mlog_core::table_query::Engine,
    rows: &mlog_core::table_query::Rows,
    names: &[String],
    columns: &[String],
    top: usize,
) -> io::Result<()> {
    use mlog_core::table::ScanProgress;
    let wanted: Vec<usize> = if columns.is_empty() {
        (0..names.len()).collect()
    } else {
        columns
            .iter()
            .map(|c| mlog_core::table_query::column(names, c))
            .collect::<Result<_, _>>()
            .map_err(io::Error::other)?
    };
    let started = Instant::now();
    let (progress, cancel) = (ScanProgress::default(), AtomicBool::new(false));
    let stats = engine.stats(rows, &wanted, top, &progress, &cancel)?;
    writeln!(
        out,
        "stats:    {} rows, {} column{} in {:.2} s",
        format::count(rows.len()),
        wanted.len(),
        if wanted.len() == 1 { "" } else { "s" },
        started.elapsed().as_secs_f64()
    )?;
    for (&i, s) in wanted.iter().zip(&stats) {
        writeln!(out)?;
        let distinct = if s.exact {
            format!("{} different", format::count(s.distinct))
        } else {
            format!("about {} different", format::count(s.distinct))
        };
        let mut head = format!("{}: {distinct}", names[i]);
        if s.empty > 0 {
            head.push_str(&format!(", {} empty", format::count(s.empty)));
        }
        if s.numeric() {
            head.push_str(", all numbers");
        } else if s.numbers > 0 {
            head.push_str(&format!(", {} numbers", format::count(s.numbers)));
        }
        writeln!(out, "{head}")?;
        if let (Some(min), Some(max), Some(mean)) = (s.min_number, s.max_number, s.mean) {
            writeln!(
                out,
                "    min {}  max {}  mean {}",
                format::number(min),
                format::number(max),
                format::number(mean)
            )?;
        }
        if !s.numeric()
            && let (Some(min), Some(max)) = (&s.min_text, &s.max_text)
        {
            writeln!(out, "    first {}  last {}", short(min, 40), short(max, 40))?;
        }
        let width = s.top.first().map_or(1, |(_, n)| format::count(*n).len());
        for (value, n) in &s.top {
            writeln!(
                out,
                "    {:>width$}  {:>6}  {}",
                format::count(*n),
                format::share(*n, s.rows),
                short(value, 60)
            )?;
        }
        if !s.exact {
            writeln!(
                out,
                "    (too many different values to count exactly: the number is an estimate, \
                 and counts may be low)"
            )?;
        }
    }
    Ok(())
}

/// `text` on one line, cut to `max` characters.
fn short(text: &str, max: usize) -> String {
    let one = text.replace('\n', "⏎");
    if one.chars().count() > max {
        format!("{}…", one.chars().take(max - 1).collect::<String>())
    } else {
        one
    }
}

fn table_cmd(path: &Path, args: TableArgs) -> io::Result<()> {
    use mlog_core::document::{Document, DocumentOptions};
    use mlog_core::table;
    use mlog_core::table_query::{self, Filter, RowOrder, Rows, SortKey};
    let TableArgs {
        first,
        count,
        delimiter,
        no_header,
        header,
        ..
    } = args;
    let delimiter = delimiter.as_deref();
    if first == 0 {
        return Err(io::Error::other("rows count from 1"));
    }
    let source = open_plain(path)?;
    let mut sample = vec![0u8; 64 * 1024];
    let n = source.read_uncached(0, &mut sample)?;
    sample.truncate(n);
    let started = Instant::now();
    let doc = Document::open(path, DocumentOptions::default(), std::sync::Arc::new(|| {}))?;
    let hint = delimiter
        .map(parse_delimiter)
        .transpose()?
        .or_else(|| table::delimiter_for_name(path));
    let mut dialect = table::sniff(&sample, hint);
    if let Some(d) = delimiter {
        dialect.delimiter = parse_delimiter(d)?;
    }
    if no_header || header {
        dialect.header = header;
    }
    while doc.status().indexing {
        std::thread::sleep(Duration::from_millis(5));
    }
    let lines_seconds = started.elapsed().as_secs_f64();
    let snapshot = doc.snapshot();
    let len = snapshot.index.read().unwrap().scanned_to();
    let scan_started = Instant::now();
    let records = table::scan(
        &snapshot.source,
        len,
        &dialect,
        &table::ScanProgress::default(),
        &AtomicBool::new(false),
    )?;
    let scan_seconds = scan_started.elapsed().as_secs_f64();
    let mut out = io::stdout().lock();
    let skip = u64::from(dialect.header);
    let rows = records.len().saturating_sub(skip);
    writeln!(
        out,
        "dialect:  {}, quote {}, {}",
        dialect.delimiter_name().to_lowercase(),
        dialect
            .quote
            .map_or("none".to_string(), |q| format!("{:?}", char::from(q))),
        if dialect.header {
            "header row"
        } else {
            "no header row"
        }
    )?;
    writeln!(
        out,
        "rows:     {} ({} lines; {}), lines indexed in {:.2} s, records in {:.2} s{}",
        format::count(rows),
        format::count(records.lines()),
        if records.multiline() {
            "some fields span lines"
        } else {
            "one line each"
        },
        lines_seconds,
        scan_seconds,
        if records.stray_quotes > 0 {
            format!(", {} stray quotes taken as text", records.stray_quotes)
        } else {
            String::new()
        }
    )?;
    let cell = |s: &str| {
        let one: String = s.replace('\n', "⏎");
        if one.chars().count() > 30 {
            format!("{}…", one.chars().take(29).collect::<String>())
        } else {
            one
        }
    };
    let names: Vec<String> = if dialect.header {
        table::read_rows(&snapshot, &records, &dialect, 0, 1, 64 * 1024)?
            .pop()
            .map(|r| r.fields)
            .unwrap_or_default()
    } else {
        let n = table::read_rows(&snapshot, &records, &dialect, 0, 1, 64 * 1024)?
            .pop()
            .map_or(0, |r| r.fields.len());
        (1..=n).map(|i| i.to_string()).collect()
    };
    if dialect.header {
        let shown: Vec<String> = names.iter().map(|f| cell(f)).collect();
        writeln!(out, "columns:  {}", shown.join(" | "))?;
    }
    let (progress, cancel) = (table::ScanProgress::default(), AtomicBool::new(false));
    let mut order = RowOrder::new(Rows::All {
        first: skip.min(records.len()),
        end: records.len(),
    });
    if let Some(text) = &args.filter {
        let f = Filter::parse(text, &names).map_err(io::Error::other)?;
        let started = Instant::now();
        let set = table_query::filter(&snapshot, &records, &dialect, &f, &progress, &cancel)?;
        writeln!(
            out,
            "matching: {} rows in {:.2} s",
            format::count(set.len()),
            started.elapsed().as_secs_f64()
        )?;
        order = RowOrder::new(Rows::Matching(std::sync::Arc::new(set)));
    }
    if let Some(columns) = &args.stats {
        let engine = table_query::CsvEngine {
            snapshot: snapshot.clone(),
            records: std::sync::Arc::new(records),
            dialect,
        };
        return print_stats(&mut out, &engine, &order.rows, &names, columns, args.top);
    }
    if let Some(name) = &args.sort {
        let column = table_query::column(&names, name).map_err(io::Error::other)?;
        let key = SortKey {
            column,
            descending: args.desc,
        };
        let started = Instant::now();
        let sorted = table_query::sort(
            &snapshot,
            &records,
            &dialect,
            &order.rows,
            key,
            &progress,
            &cancel,
        )?;
        writeln!(
            out,
            "sorted:   by {}{} in {:.2} s",
            names[column],
            if args.desc { ", descending" } else { "" },
            started.elapsed().as_secs_f64()
        )?;
        order.sorted = Some((key, std::sync::Arc::new(sorted)));
    }
    let mut shown = Vec::new();
    for row in (first - 1)..(first - 1 + count) {
        let Some(record) = order.record(row) else {
            break;
        };
        shown.extend(table::read_rows(
            &snapshot,
            &records,
            &dialect,
            record,
            1,
            64 * 1024,
        )?);
    }
    for row in shown {
        let fields: Vec<String> = row.fields.iter().map(|f| cell(f)).collect();
        writeln!(
            out,
            "{:>8}  {}",
            format::count(row.record + 1 - skip),
            fields.join(" | ")
        )?;
    }
    Ok(())
}

struct ReplaceArgs {
    rules: Vec<mlog_core::transform::Rule>,
    redact: Vec<String>,
    column: Option<String>,
    delimiter: Option<String>,
    no_header: bool,
    out: Option<PathBuf>,
    in_place: bool,
    force: bool,
    dry_run: bool,
    show: usize,
}

/// Redaction settings from `--redact` kinds.
fn redact_kinds(kinds: &[String]) -> io::Result<Option<mlog_core::redact::RedactSettings>> {
    use mlog_core::redact::RedactSettings;
    if kinds.is_empty() {
        return Ok(None);
    }
    let mut s = RedactSettings::none();
    for kind in kinds {
        match kind.trim() {
            "ip" => s.ip = true,
            "email" => s.email = true,
            "mac" => s.mac = true,
            "tokens" | "token" => s.tokens = true,
            "all" => s = RedactSettings::default(),
            other => {
                return Err(io::Error::other(format!(
                    "--redact takes ip, email, mac, tokens or all, not {other:?}"
                )));
            }
        }
    }
    Ok(Some(s))
}

fn replace_cmd(path: &Path, args: ReplaceArgs) -> io::Result<()> {
    use mlog_core::document::{Document, DocumentOptions};
    use mlog_core::table;
    use mlog_core::transform::{self, Spec, Transform};
    let redact = redact_kinds(&args.redact)?;
    let output = if args.dry_run {
        None
    } else if args.in_place {
        Some(path.to_path_buf())
    } else {
        let out = args.out.unwrap_or_else(|| transform::default_output(path));
        if std::fs::canonicalize(&out).ok() == std::fs::canonicalize(path).ok() {
            return Err(io::Error::other(
                "the output is the input; use --in-place to write over it",
            ));
        }
        if out.exists() && !args.force {
            return Err(io::Error::other(format!(
                "{} exists; --force writes over it",
                out.display()
            )));
        }
        Some(out)
    };
    let started = Instant::now();
    let doc = Document::open(path, DocumentOptions::default(), std::sync::Arc::new(|| {}))?;
    while doc.status().indexing {
        std::thread::sleep(Duration::from_millis(5));
    }
    let snapshot = doc.snapshot();
    let lines_seconds = started.elapsed().as_secs_f64();
    let column = match &args.column {
        None => None,
        Some(name) => {
            let mut sample = vec![0u8; 64 * 1024];
            let n = snapshot.source.read_uncached(0, &mut sample)?;
            sample.truncate(n);
            let hint = args
                .delimiter
                .as_deref()
                .map(parse_delimiter)
                .transpose()?
                .or_else(|| table::delimiter_for_name(path));
            let mut dialect = table::sniff(&sample, hint);
            if let Some(d) = &args.delimiter {
                dialect.delimiter = parse_delimiter(d)?;
            }
            if args.no_header {
                dialect.header = false;
            }
            let len = snapshot.index.read().unwrap().scanned_to();
            let records = std::sync::Arc::new(table::scan(
                &snapshot.source,
                len,
                &dialect,
                &table::ScanProgress::default(),
                &AtomicBool::new(false),
            )?);
            let first = table::read_rows(&snapshot, &records, &dialect, 0, 1, 1 << 20)?
                .pop()
                .map(|r| r.fields)
                .unwrap_or_default();
            let names: Vec<String> = if dialect.header {
                first
            } else {
                (1..=first.len()).map(|i| i.to_string()).collect()
            };
            let index = mlog_core::table_query::column(&names, name).map_err(io::Error::other)?;
            Some(transform::Column {
                dialect,
                records,
                index,
            })
        }
    };
    let t = Transform::new(Spec {
        rules: args.rules,
        redact,
        column,
    })
    .map_err(io::Error::other)?;
    let (progress, preview) = (table::ScanProgress::default(), std::sync::Mutex::default());
    let run_started = Instant::now();
    let summary = t.run(
        &snapshot,
        output.as_deref(),
        args.show,
        &progress,
        &preview,
        &AtomicBool::new(false),
    )?;
    let seconds = run_started.elapsed().as_secs_f64();
    let mut out = io::stdout().lock();
    for change in preview.into_inner().unwrap() {
        writeln!(
            out,
            "{:>10}- {}",
            format::count(change.line + 1),
            change.before
        )?;
        writeln!(out, "{:>10}+ {}", "", change.after)?;
    }
    writeln!(
        out,
        "read:     {} lines, {} (lines indexed in {:.2} s)",
        format::count(snapshot.line_count()),
        format::bytes(summary.bytes_in),
        lines_seconds
    )?;
    let mut changed = format!(
        "changed:  {} lines, {} replacements",
        format::count(summary.changed),
        format::count(summary.replacements)
    );
    if summary.redacted > 0 {
        changed.push_str(&format!(
            ", {} values redacted ({} different)",
            format::count(summary.redacted),
            format::count(summary.distinct)
        ));
    }
    writeln!(
        out,
        "{changed}, in {seconds:.2} s ({:.0} MB/s)",
        summary.bytes_in as f64 / seconds.max(1e-9) / 1e6
    )?;
    match output {
        Some(o) => writeln!(
            out,
            "wrote:    {} ({})",
            o.display(),
            format::bytes(summary.bytes_out)
        )?,
        None => writeln!(out, "wrote:    nothing (dry run)")?,
    }
    Ok(())
}
