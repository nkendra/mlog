//! The query layer (`docs/architecture.md`, section 9.2): bounded, read-only questions about
//! files, for Claude (through `mlog mcp`) and for tests.
//!
//! - **Bounded.** Every answer is capped (about 20 KB of text by default), long lines are cut,
//!   and lists page with `offset` and `limit`, saying where the next page starts.
//! - **Redacted.** All text from files passes through [`Redactor`]. Pseudonyms in requests are
//!   turned back into their values, so Claude can search for `<ip-3>`.
//! - **Read-only,** except for findings and marks, which go to the findings store.
//! - **Lines count from 1** here, as people number them. (The engine counts from 0.)

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::checks;
use crate::column_stats::ColumnStats;
use crate::decode;
use crate::document::{Document, DocumentOptions, Snapshot, Status};
use crate::findings::{self, Finding, Kind, Severity};
use crate::gzip;
use crate::jsonl;
use crate::lineset::LineSet;
use crate::object_table::{self, ObjectTable};
use crate::objects::{self, Object, ObjectIndex, PathQuery, Progress, Rules};
use crate::pack::{self, Pack, Packs};
use crate::redact::{RedactSettings, Redactor};
use crate::search::{MatchSet, Matcher, Mode, Query, Session};
use crate::table::{self, ScanProgress};
use crate::table_query::{self, CsvEngine, Engine, Filter, RowOrder, Rows, SortKey};

pub type Result<T> = std::result::Result<T, String>;

#[derive(Clone, Debug)]
pub struct Limits {
    /// Most text in one answer, in bytes (roughly; a single item can go over).
    pub max_bytes: usize,
    /// Longest line returned; longer ones are cut and marked.
    pub max_line: usize,
    /// Most items in one list.
    pub max_items: usize,
}

impl Limits {
    /// For plugins on the user's own machine: pages of up to 100,000 items, 64 MiB answers.
    pub fn for_plugins() -> Limits {
        Limits {
            max_bytes: 64 << 20,
            max_line: 1 << 20,
            max_items: 100_000,
        }
    }
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_bytes: 20_000,
            max_line: 2_000,
            max_items: 200,
        }
    }
}

pub struct Options {
    pub packs: Packs,
    /// Where object indexes are kept (shared with the GUI).
    pub objects_cache: PathBuf,
    pub findings: findings::Store,
    pub redact: RedactSettings,
    pub limits: Limits,
    /// How long to wait for a file to be indexed before answering with what is ready.
    pub index_wait: Duration,
    /// Files the user has open in mlog, then recent ones, for `list_files`.
    pub known_files: Vec<PathBuf>,
}

/// The files a client has asked about, opened on first use and kept open.
pub struct Workspace {
    options: Options,
    redactor: Redactor,
    /// Shared with the workspace `for_plugins` makes.
    files: Arc<Mutex<HashMap<PathBuf, Arc<OpenFile>>>>,
}

struct OpenFile {
    path: PathBuf,
    doc: FileLines,
    pack: Option<Pack>,
    xml_like: bool,
    objects: Mutex<Option<Arc<ObjectIndex>>>,
    class_counts: Mutex<Option<Arc<Vec<u64>>>>,
    /// The objects of the classes asked for lately, by class number.
    class_objects: Mutex<HashMap<u16, Arc<Vec<u32>>>>,
    /// The table asked for last, and its last filter and sort.
    table: Mutex<Option<TableState>>,
    /// The last checks run.
    checks: Mutex<Option<Arc<checks::Report>>>,
    /// The last JSON structure profile, the bytes it covered, and how long it took.
    profile: Mutex<Option<(u64, Arc<jsonl::Profile>, f64)>>,
    /// Recent complete searches, newest last.
    searches: Mutex<Vec<(Query, MatchSet)>>,
}

/// A file's table, kept between pages.
struct TableState {
    /// The objects' class, for an XML file.
    class: Option<u16>,
    source: TableSource,
    names: Vec<String>,
    /// Every row, unfiltered and in file order.
    all: Rows,
    /// The last filter (as given) and sort, and the rows they gave.
    last: Option<(String, Option<SortKey>, RowOrder)>,
}

enum TableSource {
    Csv(Arc<CsvEngine>),
    Objects(Arc<ObjectTable>),
}

impl TableSource {
    fn engine(&self) -> &dyn Engine {
        match self {
            TableSource::Csv(e) => e.as_ref(),
            TableSource::Objects(t) => t.as_ref(),
        }
    }
}

/// Where an open file's lines come from.
enum FileLines {
    /// A document the workspace opened, indexed in the background.
    Open(Document),
    /// A snapshot the app already has, with every line indexed.
    Fixed(Arc<Snapshot>),
}

impl FileLines {
    fn snapshot(&self) -> Arc<Snapshot> {
        match self {
            FileLines::Open(d) => d.snapshot(),
            FileLines::Fixed(s) => s.clone(),
        }
    }

    fn status(&self) -> Status {
        match self {
            FileLines::Open(d) => d.status(),
            FileLines::Fixed(s) => Status {
                file_len: s.source.len().unwrap_or(0),
                indexing: false,
                event: None,
            },
        }
    }
}

const SEARCH_CACHE: usize = 4;
/// Matching lines read for an error summary, at most (spread over all matches).
const SUMMARY_SAMPLE: u64 = 100_000;
/// Default pattern for error summaries.
pub const ERROR_PATTERN: &str =
    r"(?i)\b(error|err|fatal|critical|crit|severe|exception|panic|fail(ed|ure)?)\b";

// ---------------------------------------------------------------------------------------------
// Answers

#[derive(Debug, Serialize)]
pub struct KnownFile {
    pub path: PathBuf,
    pub bytes: Option<u64>,
    /// Opened by this server already (so answers come at once).
    pub open: bool,
}

#[derive(Debug, Serialize)]
pub struct FileInfo {
    pub path: PathBuf,
    pub bytes: u64,
    pub lines: u64,
    /// False while the file is still being indexed: `lines` is what's counted so far.
    pub indexed: bool,
    pub longest_line_bytes: u64,
    pub encoding: String,
    /// The pack mlog chose for the file, if any.
    pub pack: Option<PackInfo>,
    /// Object index, for XML: built on first use by an object tool.
    pub objects: Option<u32>,
    pub xml: bool,
}

#[derive(Debug, Serialize)]
pub struct PackInfo {
    pub id: String,
    pub name: String,
    /// A Claude Code skill that knows this format.
    pub skill: Option<String>,
    /// Analyzers the pack's plugins offer (run_analyzer).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub analyzers: Vec<AnalyzerInfo>,
}

#[derive(Debug, Serialize)]
pub struct AnalyzerInfo {
    pub name: String,
    pub title: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub description: String,
}

#[derive(Debug, Serialize)]
pub struct NumberedLine {
    pub line: u64,
    pub text: String,
    /// The line was longer and has been cut.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub cut: bool,
}

#[derive(Debug, Serialize)]
pub struct Lines {
    pub lines: Vec<NumberedLine>,
    pub total_lines: u64,
    /// Where the next page starts, if the answer was cut short.
    pub next: Option<u64>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct SearchArgs {
    pub pattern: String,
    #[serde(default)]
    pub mode: Option<Mode>,
    #[serde(default)]
    pub ignore_case: bool,
    #[serde(default)]
    pub invert: bool,
}

#[derive(Debug, Serialize)]
pub struct SearchAnswer {
    pub total: u64,
    pub lines: Vec<NumberedLine>,
    /// The `offset` for the next page of matches, if there are more.
    pub next_offset: Option<u64>,
    pub indexed: bool,
}

#[derive(Debug, Serialize)]
pub struct CountAnswer {
    pub total: u64,
    pub buckets: Vec<Bucket>,
    pub indexed: bool,
}

#[derive(Debug, Serialize)]
pub struct Bucket {
    pub first_line: u64,
    pub last_line: u64,
    pub count: u64,
}

#[derive(Debug, Serialize)]
pub struct Summary {
    pub pattern: String,
    pub matching_lines: u64,
    /// Lines read to build the templates (all of them, up to 100,000 spread over the file).
    pub sampled_lines: u64,
    pub templates: Vec<Template>,
    /// Templates left out of the list.
    pub more_templates: usize,
}

#[derive(Debug, Serialize)]
pub struct Template {
    /// The message with numbers, ids, addresses and quoted text replaced by `<…>`.
    pub template: String,
    /// Sampled lines with this template.
    pub count: u64,
    pub first_line: u64,
    pub last_line: u64,
    pub example: String,
}

#[derive(Debug, Serialize)]
pub struct Table {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<serde_json::Value>>,
    /// Pass as `after` for the next page.
    pub next: Option<u32>,
    /// Objects of the class in the file.
    pub total: u64,
}

/// A page of a table: a CSV or TSV file's rows, or one class's objects.
#[derive(Debug, Serialize)]
pub struct TablePage {
    /// `line` (where the row starts, from 1), then the columns asked for.
    pub columns: Vec<String>,
    /// Every column of the table, on the first page when only some were asked for.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub other_columns: Vec<String>,
    pub rows: Vec<Vec<serde_json::Value>>,
    /// Rows in the table, and those that pass the filter.
    pub total: u64,
    pub matching: u64,
    /// Pass as `offset` for the next page.
    pub next_offset: Option<u64>,
}

/// A JSON Lines file's structure: its key paths, a page at a time.
#[derive(Debug, Serialize)]
pub struct ProfileAnswer {
    pub lines: u64,
    /// Lines that are a JSON object, or end with one (`embedded`).
    pub objects: u64,
    pub embedded: u64,
    pub blank: u64,
    pub not_json: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_not_json_line: Option<u64>,
    /// Key paths found, and values under further key paths that weren't profiled.
    pub key_paths: u64,
    pub untracked: u64,
    pub seconds: f64,
    /// Key paths in text order (`a.b`, `items[].price`). `lines` have the key, of
    /// `parent_lines` that have the object it's in. Lines count from 1.
    pub keys: Vec<jsonl::KeyProfile>,
    pub next_offset: Option<u64>,
}

/// Statistics of a table's columns, over the rows that pass a filter.
#[derive(Debug, Serialize)]
pub struct TableStats {
    /// Rows in the table, and those that pass the filter.
    pub total: u64,
    pub matching: u64,
    pub columns: Vec<ColumnSummary>,
}

#[derive(Debug, Serialize)]
pub struct ColumnSummary {
    pub column: String,
    #[serde(flatten)]
    pub stats: ColumnStats,
}

#[derive(Debug, Serialize)]
pub struct ChecksAnswer {
    pub objects: u64,
    pub references: u64,
    pub seconds: f64,
    /// True if these are the results of an earlier run (pass `rerun` to run again).
    pub earlier_run: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    /// Checks with problems first, then those that passed.
    pub failed: Vec<CheckSummary>,
    pub passed: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct CheckSummary {
    pub id: String,
    pub title: String,
    pub severity: Severity,
    pub count: u64,
    pub examples: Vec<CheckExample>,
}

#[derive(Debug, Serialize)]
pub struct CheckExample {
    pub line: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub object: Option<String>,
    pub problem: String,
}

#[derive(Debug, Serialize)]
pub struct ClassCounts {
    pub objects: u32,
    pub classes: Vec<ClassCount>,
    pub more_classes: usize,
}

#[derive(Debug, Serialize)]
pub struct ClassCount {
    pub class: String,
    pub count: u64,
}

#[derive(Debug, Serialize)]
pub struct ObjectRef {
    pub path: String,
    pub class: String,
    pub line: u64,
}

#[derive(Debug, Serialize)]
pub struct ObjectList {
    pub total: u64,
    pub objects: Vec<ObjectRef>,
    pub next_offset: Option<u64>,
}

#[derive(Debug, Serialize)]
pub struct ObjectDetail {
    pub path: String,
    pub class: String,
    pub first_line: u64,
    pub last_line: Option<u64>,
    pub bytes: u64,
    pub children: u64,
    /// The object's XML, cut at the size limit.
    pub xml: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub cut: bool,
}

#[derive(Debug, Serialize)]
pub struct Profile {
    pub class: String,
    pub objects: u64,
    pub sampled: usize,
    /// Attributes whose value differs between objects, or that some objects lack.
    pub varying: Vec<AttributeStats>,
    /// Attributes every sampled object has with the same value: (name, value).
    pub constant: Vec<(String, String)>,
    /// Attributes left out to keep the answer small (constant ones go first).
    pub more_attributes: usize,
}

#[derive(Debug, Serialize)]
pub struct AttributeStats {
    /// The attribute's element name; nested ones are joined with `.`.
    pub name: String,
    /// Sampled objects that have it.
    pub present: u64,
    /// Different values seen (up to 1,000 are counted).
    pub distinct: usize,
    /// Every sampled object has a different value (like an id), so `top` is left out.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub unique: bool,
    /// The commonest values, with counts.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub top: Vec<(String, u64)>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct NewFinding {
    pub title: String,
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
    pub severity: Severity,
    /// Line number, from 1.
    #[serde(default)]
    pub line: Option<u64>,
    /// An object's path.
    #[serde(default)]
    pub object: Option<String>,
}

// ---------------------------------------------------------------------------------------------
// The workspace

impl Workspace {
    pub fn new(options: Options) -> Result<Workspace> {
        let redactor = Redactor::new(&options.redact)?;
        Ok(Workspace {
            options,
            redactor,
            files: Arc::default(),
        })
    }

    /// A workspace for plugins on the user's machine, sharing this one's open files and
    /// indexes: with no redaction and large pages.
    pub fn for_plugins(&self) -> Workspace {
        let options = Options {
            packs: self.options.packs.clone(),
            objects_cache: self.options.objects_cache.clone(),
            findings: self.options.findings.clone(),
            redact: RedactSettings::none(),
            limits: Limits::for_plugins(),
            index_wait: self.options.index_wait.max(Duration::from_secs(3600)),
            known_files: self.options.known_files.clone(),
        };
        Workspace {
            redactor: Redactor::new(&options.redact).expect("no redaction"),
            options,
            files: self.files.clone(),
        }
    }

    /// The pack mlog chose for `path`.
    pub fn pack_of(&self, path: &str) -> Result<Option<Pack>> {
        Ok(self.file(path)?.pack.clone())
    }

    /// `text` with values replaced by pseudonyms, as in answers.
    pub fn redact_text(&self, text: &str) -> String {
        self.redact(text)
    }

    pub fn limits(&self) -> &Limits {
        &self.options.limits
    }

    fn redact(&self, text: &str) -> String {
        self.redactor.redact(text)
    }

    /// Opens `path` if needed, and waits a while for it to be indexed.
    fn file(&self, path: &str) -> Result<Arc<OpenFile>> {
        let path = self.redactor.restore(path, false);
        let canonical =
            std::fs::canonicalize(&path).map_err(|e| format!("Can't open {path}: {e}"))?;
        let found = self.files.lock().unwrap().get(&canonical).cloned();
        let file = match found {
            Some(f) => f,
            None => {
                let f = Arc::new(self.open(&canonical)?);
                self.files
                    .lock()
                    .unwrap()
                    .entry(canonical)
                    .or_insert(f)
                    .clone()
            }
        };
        let deadline = Instant::now() + self.options.index_wait;
        while file.doc.status().indexing && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(file)
    }

    fn open(&self, path: &Path) -> Result<OpenFile> {
        if !path.is_file() {
            return Err(format!("{} isn't a file", path.display()));
        }
        if gzip::is_gzip(path).unwrap_or(false) {
            return Err(format!(
                "{} is gzip-compressed. Decompress it first, with `mlog gunzip` or by opening it \
                 in mlog.",
                path.display()
            ));
        }
        let doc = Document::open(path, DocumentOptions::default(), Arc::new(|| {}))
            .map_err(|e| format!("Can't open {}: {e}", path.display()))?;
        Ok(self.open_with(path, FileLines::Open(doc)))
    }

    /// Uses `snapshot`, which the app already has with every line indexed, for `path`, rather
    /// than opening and indexing it again.
    pub fn adopt(&self, path: &Path, snapshot: Arc<Snapshot>) -> Result<()> {
        let canonical = std::fs::canonicalize(path)
            .map_err(|e| format!("Can't open {}: {e}", path.display()))?;
        let file = Arc::new(self.open_with(&canonical, FileLines::Fixed(snapshot)));
        self.files.lock().unwrap().insert(canonical, file);
        Ok(())
    }

    fn open_with(&self, path: &Path, doc: FileLines) -> OpenFile {
        let mut sample = vec![0u8; pack::DETECT_SAMPLE];
        let n = doc
            .snapshot()
            .source
            .read_uncached(0, &mut sample)
            .unwrap_or(0);
        sample.truncate(n);
        let pack = self.options.packs.for_file(path, &sample).cloned();
        OpenFile {
            path: path.to_path_buf(),
            doc,
            pack,
            xml_like: looks_like_xml(&sample),
            objects: Mutex::default(),
            class_counts: Mutex::default(),
            class_objects: Mutex::default(),
            table: Mutex::default(),
            checks: Mutex::default(),
            profile: Mutex::default(),
            searches: Mutex::default(),
        }
    }

    pub fn list_files(&self) -> Vec<KnownFile> {
        let open = self.files.lock().unwrap();
        let mut seen = Vec::new();
        let mut out = Vec::new();
        for path in self.options.known_files.iter().chain(open.keys()) {
            let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.clone());
            if seen.contains(&canonical) {
                continue;
            }
            seen.push(canonical.clone());
            out.push(KnownFile {
                bytes: std::fs::metadata(&canonical).ok().map(|m| m.len()),
                open: open.contains_key(&canonical),
                path: canonical,
            });
        }
        out
    }

    pub fn file_info(&self, path: &str) -> Result<FileInfo> {
        let f = self.file(path)?;
        let snapshot = f.doc.snapshot();
        let status = f.doc.status();
        let (lines, longest) = {
            let index = snapshot.index.read().unwrap();
            (index.len(), index.longest())
        };
        Ok(FileInfo {
            path: f.path.clone(),
            bytes: status.file_len,
            lines,
            indexed: !status.indexing,
            longest_line_bytes: longest,
            encoding: snapshot.encoding().name().to_string(),
            pack: f.pack.as_ref().map(|p| PackInfo {
                id: p.id.clone(),
                name: p.title().to_string(),
                skill: p.skill.clone(),
                analyzers: p
                    .plugins
                    .iter()
                    .flat_map(|plugin| &plugin.analyzers)
                    .map(|a| AnalyzerInfo {
                        name: a.name.clone(),
                        title: a.title.clone(),
                        description: a.description.clone(),
                    })
                    .collect(),
            }),
            objects: f.objects.lock().unwrap().as_ref().map(|o| o.len()),
            xml: f.xml_like,
        })
    }

    /// `count` lines from line `first` (from 1).
    pub fn read_lines(&self, path: &str, first: u64, count: u64) -> Result<Lines> {
        let f = self.file(path)?;
        let snapshot = f.doc.snapshot();
        let total = snapshot.line_count();
        let first = first.max(1);
        let count = count.clamp(1, self.options.limits.max_items as u64 * 5);
        let mut lines = Vec::new();
        let mut bytes = 0;
        let mut next = None;
        for l in snapshot
            .lines(first - 1, count, self.options.limits.max_line)
            .map_err(|e| e.to_string())?
        {
            if bytes > self.options.limits.max_bytes {
                next = Some(l.number + 1);
                break;
            }
            let text = self.redact(&l.text);
            bytes += text.len() + 8;
            lines.push(NumberedLine {
                line: l.number + 1,
                text,
                cut: l.truncated,
            });
        }
        if next.is_none() && first - 1 + count < total {
            next = Some(first + count);
        }
        Ok(Lines {
            lines,
            total_lines: total,
            next,
        })
    }

    /// Line `line` with `before` and `after` lines around it.
    pub fn context(&self, path: &str, line: u64, before: u64, after: u64) -> Result<Lines> {
        let first = line.saturating_sub(before).max(1);
        self.read_lines(path, first, line + after + 1 - first)
    }

    fn query(&self, args: &SearchArgs) -> Query {
        let mode = args.mode.unwrap_or(Mode::Regex);
        Query {
            pattern: self.redactor.restore(&args.pattern, mode == Mode::Regex),
            mode,
            ignore_case: args.ignore_case,
            invert: args.invert,
        }
    }

    /// Every match of `query`, from the cache or by searching the whole file.
    fn matches(&self, f: &OpenFile, query: &Query) -> Result<MatchSet> {
        if let Some((_, m)) = f.searches.lock().unwrap().iter().find(|(q, _)| q == query) {
            return Ok(m.clone());
        }
        let matcher = Matcher::new(query)?;
        let snapshot = f.doc.snapshot();
        let mut session = Session::new(Arc::new(matcher), Arc::new(|| {}));
        loop {
            session.update(&snapshot);
            if !session.is_running() {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        if let Some(err) = session.error() {
            return Err(err.to_string());
        }
        let results = session.results();
        if !f.doc.status().indexing {
            let mut cache = f.searches.lock().unwrap();
            cache.push((query.clone(), results.clone()));
            if cache.len() > SEARCH_CACHE {
                cache.remove(0);
            }
        }
        Ok(results)
    }

    pub fn search(
        &self,
        path: &str,
        args: &SearchArgs,
        offset: u64,
        limit: u64,
    ) -> Result<SearchAnswer> {
        let f = self.file(path)?;
        let query = self.query(args);
        let results = self.matches(&f, &query)?;
        let snapshot = f.doc.snapshot();
        let limit = limit.clamp(1, self.options.limits.max_items as u64);
        let mut lines = Vec::new();
        let mut bytes = 0;
        let mut i = offset;
        while i < results.len() && (i - offset) < limit && bytes <= self.options.limits.max_bytes {
            let line = results.nth(i).unwrap_or(0);
            if let Some(l) = snapshot
                .lines(line, 1, self.options.limits.max_line)
                .map_err(|e| e.to_string())?
                .pop()
            {
                let text = self.redact(&l.text);
                bytes += text.len() + 8;
                lines.push(NumberedLine {
                    line: line + 1,
                    text,
                    cut: l.truncated,
                });
            }
            i += 1;
        }
        Ok(SearchAnswer {
            total: results.len(),
            lines,
            next_offset: (i < results.len()).then_some(i),
            indexed: !f.doc.status().indexing,
        })
    }

    /// How many lines match, and how they spread over the file in `buckets` equal parts.
    pub fn count(&self, path: &str, args: &SearchArgs, buckets: u64) -> Result<CountAnswer> {
        let f = self.file(path)?;
        let results = self.matches(&f, &self.query(args))?;
        let total_lines = f.doc.snapshot().line_count().max(1);
        let n = buckets.clamp(1, 100).min(total_lines);
        let mut out = Vec::new();
        for b in 0..n {
            let first = total_lines * b / n;
            let end = total_lines * (b + 1) / n;
            let count = results.rank(end) - results.rank(first);
            out.push(Bucket {
                first_line: first + 1,
                last_line: end,
                count,
            });
        }
        Ok(CountAnswer {
            total: results.len(),
            buckets: out,
            indexed: !f.doc.status().indexing,
        })
    }

    /// The commonest messages among lines matching `pattern` (by default, error words), with
    /// numbers, ids and addresses replaced so similar messages group together.
    pub fn error_summary(
        &self,
        path: &str,
        pattern: Option<&str>,
        limit: usize,
    ) -> Result<Summary> {
        let f = self.file(path)?;
        let pattern = pattern.unwrap_or(ERROR_PATTERN).to_string();
        let results = self.matches(
            &f,
            &self.query(&SearchArgs {
                pattern: pattern.clone(),
                ..SearchArgs::default()
            }),
        )?;
        let snapshot = f.doc.snapshot();
        let total = results.len();
        let step = total.div_ceil(SUMMARY_SAMPLE).max(1);
        let mut groups: HashMap<String, Template> = HashMap::new();
        let mut sampled = 0;
        let mut i = 0;
        while i < total {
            let line = results.nth(i).unwrap_or(0);
            if let Some(l) = snapshot
                .lines(line, 1, self.options.limits.max_line)
                .map_err(|e| e.to_string())?
                .pop()
            {
                sampled += 1;
                let key = template(&l.text);
                let entry = groups.entry(key.clone()).or_insert_with(|| Template {
                    template: key,
                    count: 0,
                    first_line: line + 1,
                    last_line: line + 1,
                    example: l.text.clone(),
                });
                entry.count += 1;
                entry.last_line = line + 1;
            }
            i += step;
        }
        let mut templates: Vec<Template> = groups.into_values().collect();
        templates.sort_by(|a, b| b.count.cmp(&a.count).then(a.first_line.cmp(&b.first_line)));
        let limit = limit.clamp(1, self.options.limits.max_items);
        let mut shown = Vec::new();
        let mut bytes = 0;
        let n = templates.len();
        for mut t in templates.into_iter().take(limit) {
            t.template = self.redact(&t.template);
            t.example = self.redact(&t.example);
            bytes += t.template.len() + t.example.len() + 40;
            shown.push(t);
            if bytes > self.options.limits.max_bytes {
                break;
            }
        }
        Ok(Summary {
            pattern,
            matching_lines: total,
            sampled_lines: sampled,
            more_templates: n - shown.len(),
            templates: shown,
        })
    }

    // -----------------------------------------------------------------------------------------
    // Objects

    /// The object index, opened from the cache or built (which reads the whole file).
    fn objects(&self, f: &OpenFile) -> Result<Arc<ObjectIndex>> {
        let mut slot = f.objects.lock().unwrap();
        if let Some(index) = slot.as_ref() {
            return Ok(index.clone());
        }
        let rules = match f.pack.as_ref().and_then(|p| p.xml.as_ref()) {
            Some(xml) => Rules::new(xml),
            None if f.xml_like => {
                Rules::new(&objects::generic_rules_for(&f.path).unwrap_or_default())
            }
            None => {
                return Err(format!(
                    "{} isn't XML, so it has no objects",
                    f.path.display()
                ));
            }
        };
        let index = objects::open_or_build(
            &self.options.objects_cache,
            &f.path,
            &rules,
            &Progress::default(),
            &AtomicBool::new(false),
        )
        .map_err(|e| format!("Can't index the objects: {e}"))?;
        let index = Arc::new(index);
        *slot = Some(index.clone());
        Ok(index)
    }

    fn line_of(&self, snapshot: &Snapshot, offset: u64) -> u64 {
        snapshot
            .line_at_offset(offset)
            .ok()
            .flatten()
            .map_or(0, |l| l + 1)
    }

    fn object_ref(&self, index: &ObjectIndex, snapshot: &Snapshot, o: &Object) -> ObjectRef {
        ObjectRef {
            path: self.redact(&index.path(o.index).unwrap_or_default()),
            class: index.class_name(o).to_string(),
            line: self.line_of(snapshot, o.start),
        }
    }

    /// The object with path `path` (exactly, or failing that as the end of a path).
    fn find_object(&self, index: &Arc<ObjectIndex>, path: &str) -> Result<Object> {
        let path = self.redactor.restore(path, false);
        let found = match index.find_path(&path).map_err(|e| e.to_string())? {
            Some(i) => Some(i),
            None => {
                let query = PathQuery::new(&path, index.rules.separator(), false, false);
                let mut hit = None;
                index
                    .search(&query, &AtomicBool::new(false), &AtomicU64::new(0), |i| {
                        hit = Some(i);
                        false
                    })
                    .map_err(|e| e.to_string())?;
                hit
            }
        };
        let i = found.ok_or_else(|| format!("No object has the path {}", self.redact(&path)))?;
        index.get(i).map_err(|e| e.to_string())
    }

    pub fn object_classes(&self, path: &str, limit: usize) -> Result<ClassCounts> {
        let f = self.file(path)?;
        let index = self.objects(&f)?;
        let counts = self.class_counts(&f, &index)?;
        let mut classes: Vec<ClassCount> = counts
            .iter()
            .enumerate()
            .filter(|(_, n)| **n > 0)
            .map(|(i, n)| ClassCount {
                class: index.meta.classes[i].clone(),
                count: *n,
            })
            .collect();
        classes.sort_by(|a, b| b.count.cmp(&a.count).then(a.class.cmp(&b.class)));
        let limit = limit.clamp(1, self.options.limits.max_items * 5);
        let more = classes.len().saturating_sub(limit);
        classes.truncate(limit);
        Ok(ClassCounts {
            objects: index.len(),
            classes,
            more_classes: more,
        })
    }

    fn class_counts(&self, f: &OpenFile, index: &ObjectIndex) -> Result<Arc<Vec<u64>>> {
        let mut slot = f.class_counts.lock().unwrap();
        if let Some(c) = slot.as_ref() {
            return Ok(c.clone());
        }
        let counts = Arc::new(
            index
                .class_counts(&AtomicBool::new(false))
                .map_err(|e| e.to_string())?,
        );
        *slot = Some(counts.clone());
        Ok(counts)
    }

    pub fn find_objects(
        &self,
        path: &str,
        pattern: &str,
        anchored: bool,
        ignore_case: bool,
        offset: u64,
        limit: u64,
    ) -> Result<ObjectList> {
        let f = self.file(path)?;
        let index = self.objects(&f)?;
        let snapshot = f.doc.snapshot();
        let pattern = self.redactor.restore(pattern, false);
        let query = PathQuery::new(&pattern, index.rules.separator(), anchored, ignore_case);
        if query.is_empty() {
            return Err("The pattern is empty".into());
        }
        let limit = limit.clamp(1, self.options.limits.max_items as u64);
        let mut hits = Vec::new();
        let mut total = 0u64;
        index
            .search(&query, &AtomicBool::new(false), &AtomicU64::new(0), |i| {
                if total >= offset && hits.len() < limit as usize {
                    hits.push(i);
                }
                total += 1;
                true
            })
            .map_err(|e| e.to_string())?;
        let mut objects = Vec::new();
        let mut bytes = 0;
        for i in hits {
            let o = index.get(i).map_err(|e| e.to_string())?;
            let r = self.object_ref(&index, &snapshot, &o);
            bytes += r.path.len() + 40;
            objects.push(r);
            if bytes > self.options.limits.max_bytes {
                break;
            }
        }
        let next = offset + objects.len() as u64;
        Ok(ObjectList {
            total,
            objects,
            next_offset: (next < total).then_some(next),
        })
    }

    /// One object: where it is, and its XML up to the size limit.
    pub fn get_object(&self, path: &str, object: &str) -> Result<ObjectDetail> {
        let f = self.file(path)?;
        let index = self.objects(&f)?;
        let snapshot = f.doc.snapshot();
        let o = self.find_object(&index, object)?;
        let end = if o.end == 0 {
            snapshot.source.len().unwrap_or(o.start)
        } else {
            o.end
        };
        let bytes = end - o.start;
        let take = bytes.min(self.options.limits.max_bytes as u64) as usize;
        let mut buf = vec![0u8; take];
        let n = snapshot
            .source
            .read_at(o.start, &mut buf)
            .map_err(|e| e.to_string())?;
        buf.truncate(n);
        let text = decode::decode_line(decode::trim_partial_utf8(&buf), snapshot.encoding());
        let children = index
            .children(&o, 100_000)
            .map_err(|e| e.to_string())?
            .len() as u64;
        Ok(ObjectDetail {
            path: self.redact(&index.path(o.index).map_err(|e| e.to_string())?),
            class: index.class_name(&o).to_string(),
            first_line: self.line_of(&snapshot, o.start),
            last_line: (o.end > 0).then(|| self.line_of(&snapshot, o.end.saturating_sub(1))),
            bytes,
            children,
            xml: self.redact(&text),
            cut: (take as u64) < bytes,
        })
    }

    pub fn object_children(
        &self,
        path: &str,
        object: &str,
        offset: u64,
        limit: u64,
    ) -> Result<ObjectList> {
        let f = self.file(path)?;
        let index = self.objects(&f)?;
        let snapshot = f.doc.snapshot();
        let parent = self.find_object(&index, object)?;
        let all = index
            .children(&parent, 1_000_000)
            .map_err(|e| e.to_string())?;
        let limit = limit.clamp(1, self.options.limits.max_items as u64) as usize;
        let mut objects = Vec::new();
        let mut bytes = 0;
        for o in all.iter().skip(offset as usize).take(limit) {
            let r = self.object_ref(&index, &snapshot, o);
            bytes += r.path.len() + 40;
            objects.push(r);
            if bytes > self.options.limits.max_bytes {
                break;
            }
        }
        let next = offset + objects.len() as u64;
        Ok(ObjectList {
            total: all.len() as u64,
            objects,
            next_offset: (next < all.len() as u64).then_some(next),
        })
    }

    /// Lines that refer to an object: its path, where it ends a value.
    pub fn object_references(
        &self,
        path: &str,
        object: &str,
        offset: u64,
        limit: u64,
    ) -> Result<SearchAnswer> {
        let f = self.file(path)?;
        let index = self.objects(&f)?;
        let o = self.find_object(&index, object)?;
        // The regex holds real values already: search without restoring pseudonyms.
        let regex = index.reference_regex(o.index).map_err(|e| e.to_string())?;
        let query = Query {
            pattern: regex,
            mode: Mode::Regex,
            ignore_case: false,
            invert: false,
        };
        let results = self.matches(&f, &query)?;
        let snapshot = f.doc.snapshot();
        let limit = limit.clamp(1, self.options.limits.max_items as u64);
        let mut lines = Vec::new();
        let mut i = offset;
        while i < results.len() && i - offset < limit {
            let line = results.nth(i).unwrap_or(0);
            if let Some(l) = snapshot
                .lines(line, 1, self.options.limits.max_line)
                .map_err(|e| e.to_string())?
                .pop()
            {
                lines.push(NumberedLine {
                    line: line + 1,
                    text: self.redact(&l.text),
                    cut: l.truncated,
                });
            }
            i += 1;
        }
        Ok(SearchAnswer {
            total: results.len(),
            lines,
            next_offset: (i < results.len()).then_some(i),
            indexed: !f.doc.status().indexing,
        })
    }

    /// How the attributes of a class's objects vary: for a sample of them, which attributes
    /// each has, how many values, the commonest ones, and numeric ranges.
    pub fn profile_class(&self, path: &str, class: &str, sample: usize) -> Result<Profile> {
        let f = self.file(path)?;
        let index = self.objects(&f)?;
        let names = AttributeNames::for_pack(f.pack.as_ref());
        let counts = self.class_counts(&f, &index)?;
        let number = index
            .class_number(class)
            .ok_or_else(|| format!("No class {class:?}; object_classes lists them"))?;
        let total = counts.get(number as usize).copied().unwrap_or(0);
        let sample = sample.clamp(1, 2_000);
        let objects = index
            .sample_class(number, total, sample)
            .map_err(|e| e.to_string())?;
        let snapshot = f.doc.snapshot();
        let mut stats: HashMap<String, Stats> = HashMap::new();
        for o in &objects {
            // The object's own attributes: its XML up to its first child object.
            let first_child = index.children(o, 1).map_err(|e| e.to_string())?;
            let end = match (first_child.first(), o.end) {
                (Some(c), _) => c.start,
                (None, 0) => o.start + 64 * 1024,
                (None, end) => end,
            };
            let len = (end - o.start).min(256 * 1024) as usize;
            let mut buf = vec![0u8; len];
            let n = snapshot
                .source
                .read_at(o.start, &mut buf)
                .map_err(|e| e.to_string())?;
            buf.truncate(n);
            let text = decode::decode_line(decode::trim_partial_utf8(&buf), snapshot.encoding());
            let mut seen_here: Vec<String> = Vec::new();
            for (name, value) in names.object_attributes(&text) {
                let s = stats.entry(name.clone()).or_default();
                if !seen_here.contains(&name) {
                    s.present += 1;
                    seen_here.push(name);
                }
                s.add(value.trim());
            }
        }
        let mut attributes: Vec<AttributeStats> = stats
            .into_iter()
            .map(|(name, s)| s.finish(name, |v| self.redact(v)))
            .collect();
        attributes.sort_by(|a, b| a.name.cmp(&b.name));
        let n = attributes.len();
        let sampled = objects.len() as u64;
        let (constant, varying): (Vec<_>, Vec<_>) = attributes
            .into_iter()
            .partition(|a| a.distinct == 1 && a.present == sampled);
        let mut bytes = 0;
        let mut shown_varying = Vec::new();
        for a in varying {
            bytes += a.name.len() + a.top.iter().map(|(v, _)| v.len() + 12).sum::<usize>() + 50;
            if bytes > self.options.limits.max_bytes {
                break;
            }
            shown_varying.push(a);
        }
        let mut shown_constant = Vec::new();
        for a in constant {
            let value = a.top.into_iter().next().map(|(v, _)| v).unwrap_or_default();
            bytes += a.name.len() + value.len() + 8;
            if bytes > self.options.limits.max_bytes {
                break;
            }
            shown_constant.push((a.name, value));
        }
        Ok(Profile {
            class: class.to_string(),
            objects: total,
            sampled: objects.len(),
            more_attributes: n - shown_varying.len() - shown_constant.len(),
            varying: shown_varying,
            constant: shown_constant,
        })
    }

    /// Runs the checks (built in, and the pack's), or returns the last results. `examples`
    /// per failed check, up to 50.
    pub fn run_checks(&self, path: &str, examples: usize, rerun: bool) -> Result<ChecksAnswer> {
        let f = self.file(path)?;
        let index = self.objects(&f)?;
        let earlier = if rerun {
            None
        } else {
            f.checks.lock().unwrap().clone()
        };
        let earlier_run = earlier.is_some();
        let report = match earlier {
            Some(r) => r,
            None => {
                let rules = f.pack.as_ref().map_or(&[][..], |p| p.checks.as_slice());
                let report = checks::run(
                    &index,
                    &f.path,
                    rules,
                    &checks::Options {
                        examples: 50,
                        names: AttributeNames::for_pack(f.pack.as_ref()),
                    },
                    &checks::Progress::default(),
                    &AtomicBool::new(false),
                )
                .map_err(|e| format!("Can't run the checks: {e}"))?;
                let report = Arc::new(report);
                *f.checks.lock().unwrap() = Some(report.clone());
                report
            }
        };
        let snapshot = f.doc.snapshot();
        let examples = examples.clamp(1, 50);
        let mut bytes = 0;
        let mut failed = Vec::new();
        let mut passed = Vec::new();
        for r in &report.results {
            if r.count == 0 {
                passed.push(r.id.clone());
                continue;
            }
            let mut shown = Vec::new();
            for v in r.examples.iter().take(examples) {
                let example = CheckExample {
                    line: self.line_of(&snapshot, v.offset),
                    object: v.path.as_deref().map(|p| self.redact(p)),
                    problem: self.redact(&cut(&v.message, self.options.limits.max_line)),
                };
                bytes +=
                    example.problem.len() + example.object.as_ref().map_or(0, String::len) + 40;
                if bytes > self.options.limits.max_bytes {
                    break;
                }
                shown.push(example);
            }
            bytes += r.title.len() + 60;
            failed.push(CheckSummary {
                id: r.id.clone(),
                title: r.title.clone(),
                severity: r.severity,
                count: r.count,
                examples: shown,
            });
        }
        Ok(ChecksAnswer {
            objects: report.objects,
            references: report.references,
            seconds: report.seconds,
            earlier_run,
            notes: report.notes.clone(),
            failed,
            passed,
        })
    }

    /// XML: an object's attributes (`object_attributes`), as (name, value).
    pub fn attributes_of(&self, path: &str, object: &str) -> Result<Vec<(String, String)>> {
        let f = self.file(path)?;
        let index = self.objects(&f)?;
        let o = self.find_object(&index, object)?;
        let own_end = index.own_end(&o).map_err(|e| e.to_string())?;
        let end = if own_end == 0 {
            o.start + 256 * 1024
        } else {
            own_end
        };
        let mut buf = vec![0u8; (end - o.start).min(256 * 1024) as usize];
        let snapshot = f.doc.snapshot();
        let n = snapshot
            .source
            .read_at(o.start, &mut buf)
            .map_err(|e| e.to_string())?;
        buf.truncate(n);
        let text = decode::decode_line(&buf, snapshot.encoding());
        Ok(AttributeNames::for_pack(f.pack.as_ref())
            .object_attributes(&text)
            .into_iter()
            .map(|(k, v)| (k, self.redact(&v)))
            .collect())
    }

    /// XML: one row per object of `class`, in file order, starting after object number
    /// `after`: its path, line and the first value of each of `attributes` (null if it has
    /// none). `next` continues the table.
    pub fn object_table(
        &self,
        path: &str,
        class: &str,
        attributes: &[String],
        after: Option<u32>,
        limit: usize,
    ) -> Result<Table> {
        let f = self.file(path)?;
        let index = self.objects(&f)?;
        let number = index
            .class_number(class)
            .ok_or_else(|| format!("No class {class:?}; object_classes lists them"))?;
        let objects = self.class_objects(&f, &index, number)?;
        let limit = limit.clamp(1, self.options.limits.max_items.max(1));
        let first = after.map_or(0, |a| objects.partition_point(|&o| o <= a));
        let end = (first + limit).min(objects.len());
        let snapshot = f.doc.snapshot();
        let names = AttributeNames::for_pack(f.pack.as_ref());
        let table = ObjectTable {
            index: index.clone(),
            snapshot: snapshot.clone(),
            names: names.clone(),
            class: number,
            objects: objects.clone(),
            columns: vec![object_table::PATH_COLUMN.into()],
        };
        let mut page = LineSet::new();
        page.push_range(first as u64..end as u64);
        // Read on several threads: objects of a class are often far apart.
        let parts = table
            .pass(
                Some(&page),
                &ScanProgress::default(),
                &AtomicBool::new(false),
                Vec::new,
                |rows: &mut Vec<Vec<serde_json::Value>>, _, o, text, cells| {
                    let mut row = vec![
                        serde_json::Value::from(self.redact(&cells.cell(0))),
                        serde_json::Value::from(self.line_of(&snapshot, o.start)),
                    ];
                    for value in names.object_values(text, attributes) {
                        row.push(value.map_or(serde_json::Value::Null, |v| {
                            serde_json::Value::from(self.redact(v.trim()))
                        }));
                    }
                    rows.push(row);
                },
            )
            .map_err(|e| e.to_string())?;
        let mut columns = vec!["path".to_string(), "line".to_string()];
        columns.extend(attributes.iter().cloned());
        Ok(Table {
            columns,
            next: (end < objects.len()).then(|| objects[end - 1]),
            total: objects.len() as u64,
            rows: parts.into_iter().flatten().collect(),
        })
    }

    /// A page of a table, filtered and sorted: a CSV or TSV file's rows, or (with `class`) an
    /// XML file's objects of that class, with their path and attributes as columns. The
    /// table, and the last filter and sort, are kept, so paging is quick.
    #[allow(clippy::too_many_arguments)]
    pub fn query_table(
        &self,
        path: &str,
        class: Option<&str>,
        filter: &str,
        sort: Option<&str>,
        descending: bool,
        columns: &[String],
        offset: u64,
        limit: usize,
    ) -> Result<TablePage> {
        let f = self.file(path)?;
        let mut slot = f.table.lock().unwrap();
        let state = self.table_state(&f, &mut slot, class)?;
        let key = sort
            .map(|name| {
                table_query::column(&state.names, name).map(|column| SortKey { column, descending })
            })
            .transpose()?;
        Self::find_rows(state, &self.redactor.restore(filter.trim(), false), key)?;
        let order = &state.last.as_ref().unwrap().2;

        // The columns.
        let wanted: Vec<usize> = if columns.is_empty() {
            (0..state.names.len()).collect()
        } else {
            columns
                .iter()
                .map(|c| table_query::column(&state.names, c))
                .collect::<Result<_>>()?
        };
        let mut names = vec!["line".to_string()];
        names.extend(wanted.iter().map(|&i| state.names[i].clone()));

        // The page, up to the size limit.
        let limits = &self.options.limits;
        let end = offset
            .saturating_add(limit.clamp(1, limits.max_items.max(1)) as u64)
            .min(order.len());
        let records: Vec<u64> = (offset..end).filter_map(|row| order.record(row)).collect();
        let read: Vec<(u64, Vec<String>)> = match &state.source {
            TableSource::Csv(e) => {
                let mut rows = Vec::with_capacity(records.len());
                for &r in &records {
                    let row = table::read_rows(&e.snapshot, &e.records, &e.dialect, r, 1, 1 << 20)
                        .map_err(|e| e.to_string())?;
                    rows.extend(row.into_iter().map(|r| (r.line, r.fields)));
                }
                rows
            }
            TableSource::Objects(t) => t
                .read(&records)
                .map_err(|e| e.to_string())?
                .0
                .into_iter()
                .map(|r| (r.line, r.cells))
                .collect(),
        };
        let mut rows = Vec::with_capacity(read.len());
        let mut bytes = 0;
        for (line, cells) in read {
            if bytes > limits.max_bytes && !rows.is_empty() {
                break;
            }
            let mut row = vec![serde_json::Value::from(line + 1)];
            for &i in &wanted {
                let cell = cells.get(i).map_or("", String::as_str);
                let cell = self.redact(&cut(cell, limits.max_line));
                bytes += cell.len() + 4;
                row.push(serde_json::Value::from(cell));
            }
            rows.push(row);
        }
        let shown = offset + rows.len() as u64;
        Ok(TablePage {
            columns: names,
            other_columns: if columns.is_empty() || offset > 0 {
                Vec::new()
            } else {
                state.names.clone()
            },
            rows,
            total: state.all.len(),
            matching: order.len(),
            next_offset: (shown < order.len()).then_some(shown),
        })
    }

    /// Statistics of a table's columns (all when `columns` is empty) over the rows that pass
    /// `filter`: empty values, numbers, different values, minimum and maximum, and up to `top`
    /// most common values each. The table is the one [`Workspace::query_table`] reads.
    pub fn table_stats(
        &self,
        path: &str,
        class: Option<&str>,
        filter: &str,
        columns: &[String],
        top: usize,
    ) -> Result<TableStats> {
        let f = self.file(path)?;
        let mut slot = f.table.lock().unwrap();
        let state = self.table_state(&f, &mut slot, class)?;
        let filter = self.redactor.restore(filter.trim(), false);
        // Any order of the same filter's rows will do.
        let key = state
            .last
            .as_ref()
            .filter(|(f, _, _)| *f == filter)
            .and_then(|(_, k, _)| *k);
        Self::find_rows(state, &filter, key)?;
        let rows = state.last.as_ref().unwrap().2.rows.clone();
        let wanted: Vec<usize> = if columns.is_empty() {
            (0..state.names.len()).collect()
        } else {
            columns
                .iter()
                .map(|c| table_query::column(&state.names, c))
                .collect::<Result<_>>()?
        };
        let (progress, cancel) = (ScanProgress::default(), AtomicBool::new(false));
        let stats = state
            .source
            .engine()
            .stats(&rows, &wanted, top.clamp(1, 100), &progress, &cancel)
            .map_err(|e| e.to_string())?;
        let max = self.options.limits.max_line;
        let text = |t: Option<String>| t.map(|t| self.redact(&cut(&t, max)));
        Ok(TableStats {
            total: state.all.len(),
            matching: rows.len(),
            columns: wanted
                .iter()
                .zip(stats)
                .map(|(&i, s)| ColumnSummary {
                    column: state.names[i].clone(),
                    stats: ColumnStats {
                        min_text: text(s.min_text),
                        max_text: text(s.max_text),
                        top: s
                            .top
                            .into_iter()
                            .map(|(v, n)| (self.redact(&cut(&v, max)), n))
                            .collect(),
                        ..s
                    },
                })
                .collect(),
        })
    }

    /// The structure of a JSON Lines file, or of JSON at the end of log lines: each key path,
    /// how many lines have it, its types, values and range, and flags for keys that are rare,
    /// sometimes missing or of mixed types. Reads every line the first time; later pages and
    /// calls reuse the result until the file grows. With `flagged`, only flagged key paths.
    pub fn structure_profile(
        &self,
        path: &str,
        flagged: bool,
        offset: u64,
        limit: usize,
    ) -> Result<ProfileAnswer> {
        let f = self.file(path)?;
        if f.doc.status().indexing {
            return Err("The file is still being indexed; try again in a little while".into());
        }
        let snapshot = f.doc.snapshot();
        let len = snapshot.index.read().unwrap().scanned_to();
        let cached = f
            .profile
            .lock()
            .unwrap()
            .clone()
            .filter(|(l, _, _)| *l == len);
        let (profile, seconds) = match cached {
            Some((_, p, s)) => (p, s),
            None => {
                let started = Instant::now();
                let p =
                    jsonl::profile(&snapshot, &ScanProgress::default(), &AtomicBool::new(false))
                        .map_err(|e| format!("Can't profile the file: {e}"))?;
                let p = Arc::new(p);
                let s = started.elapsed().as_secs_f64();
                *f.profile.lock().unwrap() = Some((len, p.clone(), s));
                (p, s)
            }
        };
        if profile.objects == 0 {
            return Err(format!(
                "No line of {} is a JSON object, or ends with one",
                f.path.display()
            ));
        }
        let limits = &self.options.limits;
        let wanted: Vec<&jsonl::KeyProfile> = profile
            .keys
            .iter()
            .filter(|k| !flagged || !k.flags.is_empty())
            .collect();
        let mut keys = Vec::new();
        let mut bytes = 0;
        let max = limit.clamp(1, limits.max_items.max(1));
        for k in wanted.iter().skip(offset as usize) {
            if keys.len() >= max || (bytes > limits.max_bytes && !keys.is_empty()) {
                break;
            }
            let mut k = (*k).clone();
            k.first_line += 1;
            for t in &mut k.types {
                t.first_line += 1;
            }
            for m in [&mut k.min, &mut k.max].into_iter().flatten() {
                m.line += 1;
            }
            for (v, _) in &mut k.top {
                *v = self.redact(&cut(v, 200));
            }
            bytes += serde_json::to_string(&k).map_or(0, |t| t.len());
            keys.push(k);
        }
        let shown = offset + keys.len() as u64;
        Ok(ProfileAnswer {
            lines: profile.lines,
            objects: profile.objects,
            embedded: profile.embedded,
            blank: profile.blank,
            not_json: profile.not_json,
            first_not_json_line: profile.first_not_json.map(|l| l + 1),
            key_paths: profile.keys.len() as u64,
            untracked: profile.untracked,
            seconds,
            keys,
            next_offset: (shown < wanted.len() as u64).then_some(shown),
        })
    }

    /// The file's table for `class` (none for CSV or TSV), opened if it isn't already.
    fn table_state<'s>(
        &self,
        f: &OpenFile,
        slot: &'s mut Option<TableState>,
        class: Option<&str>,
    ) -> Result<&'s mut TableState> {
        if f.doc.status().indexing {
            return Err("The file is still being indexed; try again in a little while".into());
        }
        let class_number = match class {
            Some(name) => {
                let index = self.objects(f)?;
                Some(
                    index
                        .class_number(name)
                        .ok_or_else(|| format!("No class {name:?}; object_classes lists them"))?,
                )
            }
            None => None,
        };
        if slot.as_ref().is_none_or(|s| s.class != class_number) {
            *slot = Some(self.open_table(f, class_number)?);
        }
        Ok(slot.as_mut().unwrap())
    }

    /// Makes `state.last` the rows that pass `filter` (pseudonyms already restored), in `key`'s
    /// order: the last ones again, or filtered and sorted afresh.
    fn find_rows(state: &mut TableState, filter: &str, key: Option<SortKey>) -> Result<()> {
        let reuse = state
            .last
            .as_ref()
            .is_some_and(|(f, k, _)| f == filter && *k == key);
        if !reuse {
            let (progress, cancel) = (ScanProgress::default(), AtomicBool::new(false));
            let mut order = RowOrder::new(state.all.clone());
            if !filter.is_empty() {
                let parsed = Filter::parse(filter, &state.names)?;
                let set = state
                    .source
                    .engine()
                    .filter(&parsed, &progress, &cancel)
                    .map_err(|e| e.to_string())?;
                order = RowOrder::new(Rows::Matching(Arc::new(set)));
            }
            if let Some(key) = key {
                let sorted = state
                    .source
                    .engine()
                    .sort(&order.rows, key, &progress, &cancel)
                    .map_err(|e| e.to_string())?;
                order.sorted = Some((key, Arc::new(sorted)));
            }
            state.last = Some((filter.to_string(), key, order));
        }
        Ok(())
    }

    /// A file's table: its CSV or TSV records, or the objects of `class`.
    fn open_table(&self, f: &OpenFile, class: Option<u16>) -> Result<TableState> {
        let snapshot = f.doc.snapshot();
        let (progress, cancel) = (ScanProgress::default(), AtomicBool::new(false));
        if let Some(class) = class {
            let index = self.objects(f)?;
            let objects = self.class_objects(f, &index, class)?;
            let names = AttributeNames::for_pack(f.pack.as_ref());
            let columns = object_table::sample_columns(&index, &snapshot, &names, &objects, 400)
                .map_err(|e| e.to_string())?;
            let table = Arc::new(ObjectTable {
                index,
                snapshot,
                names,
                class,
                objects,
                columns,
            });
            return Ok(TableState {
                class: Some(class),
                names: table.columns.clone(),
                all: table.rows(),
                source: TableSource::Objects(table),
                last: None,
            });
        }
        if f.xml_like {
            return Err(
                "This is an XML file: name a class to see its objects as a table \
                 (object_classes lists them)"
                    .into(),
            );
        }
        let mut sample = vec![0u8; 64 * 1024];
        let n = snapshot
            .source
            .read_uncached(0, &mut sample)
            .map_err(|e| e.to_string())?;
        sample.truncate(n);
        let dialect = table::sniff(&sample, table::delimiter_for_name(&f.path));
        if table::column_count(&sample, &dialect) < 2 {
            return Err(
                "This file doesn't look like CSV or TSV: its first line has one field".into(),
            );
        }
        let len = snapshot.index.read().unwrap().scanned_to();
        let records = Arc::new(
            table::scan(&snapshot.source, len, &dialect, &progress, &cancel)
                .map_err(|e| e.to_string())?,
        );
        let first = table::read_rows(&snapshot, &records, &dialect, 0, 1, 1 << 20)
            .map_err(|e| e.to_string())?
            .pop()
            .map(|r| r.fields)
            .unwrap_or_default();
        let names = if dialect.header {
            first
        } else {
            (1..=first.len()).map(|i| i.to_string()).collect()
        };
        let skip = u64::from(dialect.header).min(records.len());
        Ok(TableState {
            class: None,
            all: Rows::All {
                first: skip,
                end: records.len(),
            },
            names,
            source: TableSource::Csv(Arc::new(CsvEngine {
                snapshot,
                records,
                dialect,
            })),
            last: None,
        })
    }

    /// The objects of `class`, kept for the next pages.
    fn class_objects(
        &self,
        f: &OpenFile,
        index: &ObjectIndex,
        class: u16,
    ) -> Result<Arc<Vec<u32>>> {
        let mut slot = f.class_objects.lock().unwrap();
        if let Some(list) = slot.get(&class) {
            return Ok(list.clone());
        }
        let list = Arc::new(
            object_table::class_objects(
                index,
                class,
                &ScanProgress::default(),
                &AtomicBool::new(false),
            )
            .map_err(|e| e.to_string())?,
        );
        if slot.len() >= 8 {
            slot.clear();
        }
        slot.insert(class, list.clone());
        Ok(list)
    }

    // -----------------------------------------------------------------------------------------
    // Findings

    pub fn add_finding(&self, path: &str, new: NewFinding, kind: Kind) -> Result<Finding> {
        self.add_finding_from(path, new, kind, "claude")
    }

    /// Adds a finding written by `source`, such as a plugin's id.
    pub fn add_finding_from(
        &self,
        path: &str,
        new: NewFinding,
        kind: Kind,
        source: &str,
    ) -> Result<Finding> {
        let f = self.file(path)?;
        let lines = f.doc.snapshot().line_count();
        if let Some(line) = new.line
            && (line == 0 || line > lines)
        {
            return Err(format!("Line {line} is outside the file (1 to {lines})"));
        }
        if kind == Kind::Finding && new.title.trim().is_empty() {
            return Err("A finding needs a title".into());
        }
        self.options
            .findings
            .add(Finding {
                id: 0,
                file: f.path.clone(),
                kind,
                severity: new.severity,
                line: new.line.map(|l| l - 1),
                object: new.object.map(|o| self.redactor.restore(&o, false)),
                title: self.redactor.restore(&new.title, false),
                detail: self.redactor.restore(&new.detail, false),
                source: source.into(),
            })
            .map_err(|e| format!("Can't save the finding: {e}"))
    }

    pub fn list_findings(&self, path: &str) -> Result<Vec<Finding>> {
        let f = self.file(path)?;
        let mut list = self
            .options
            .findings
            .list(&f.path)
            .map_err(|e| e.to_string())?;
        for finding in &mut list {
            finding.title = self.redact(&finding.title);
            finding.detail = self.redact(&finding.detail);
            finding.object = finding.object.as_deref().map(|o| self.redact(o));
            finding.line = finding.line.map(|l| l + 1);
        }
        Ok(list)
    }
}

/// True if `sample` starts like XML (after a byte order mark and white space).
pub fn looks_like_xml(sample: &[u8]) -> bool {
    let sample = sample.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(sample);
    let Some(start) = sample.iter().position(|b| !b.is_ascii_whitespace()) else {
        return false;
    };
    match &sample[start..] {
        [b'<', next, ..] => {
            next.is_ascii_alphabetic() || matches!(next, b'_' | b':' | b'?' | b'!') || *next >= 0x80
        }
        _ => false,
    }
}

/// A message with its variable parts replaced, so similar messages group together.
pub fn template(line: &str) -> String {
    static RULES: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    let rules =
        RULES.get_or_init(|| {
            [
            (r#""[^"]*""#, r#""<s>""#),
            (r"'[^']*'", "'<s>'"),
            (
                r"\b[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}\b",
                "<uuid>",
            ),
            (r"\b(?:\d{1,3}\.){3}\d{1,3}(?::\d+)?\b", "<ip>"),
            (r"\b0x[0-9a-fA-F]+\b", "<hex>"),
            (r"\b[0-9a-fA-F]*\d[0-9a-fA-F]*[a-fA-F][0-9a-fA-F]*\b", "<hex>"),
            (r"\b[0-9a-fA-F]*[a-fA-F][0-9a-fA-F]*\d[0-9a-fA-F]*\b", "<hex>"),
            (r"\d+(?:[.,]\d+)*", "<n>"),
        ]
        .into_iter()
        .map(|(p, r)| (Regex::new(p).unwrap(), r))
        .collect()
        });
    let mut out = line.trim().to_string();
    for (re, with) in rules {
        if re.is_match(&out) {
            out = re.replace_all(&out, *with).into_owned();
        }
    }
    // Runs of placeholders and separators (timestamps, versions) collapse to one.
    static RUNS: OnceLock<Regex> = OnceLock::new();
    let runs = RUNS.get_or_init(|| Regex::new(r"<n>(?:[-:./T ]?<n>)+").unwrap());
    runs.replace_all(&out, "<n>").into_owned()
}

/// An object's attributes, from its own XML (up to its first child object): the XML attributes
/// of its start tag (namespace declarations left out), then its leaf elements as in
/// [`leaf_values`].
pub fn object_attributes(xml: &str) -> Vec<(String, String)> {
    AttributeNames::default().object_attributes(xml)
}

/// How child elements' values are named: by their path below the object, leaving out
/// container elements such as `attributes` (and those a pack adds in `attribute_containers`).
#[derive(Clone, Debug, PartialEq)]
pub struct AttributeNames {
    containers: Vec<String>,
}

impl Default for AttributeNames {
    fn default() -> Self {
        AttributeNames {
            containers: vec!["attributes".into()],
        }
    }
}

impl AttributeNames {
    /// `attributes`, and the pack's `attribute_containers` (`*` patterns).
    pub fn for_pack(pack: Option<&Pack>) -> AttributeNames {
        let mut names = AttributeNames::default();
        if let Some(p) = pack {
            names
                .containers
                .extend(p.attribute_containers.iter().cloned());
        }
        names
    }

    fn container(&self, name: &str) -> bool {
        self.containers
            .iter()
            .any(|p| crate::pack::name_matches(p, name))
    }

    /// The name of the element at the top of `stack`, written into `path`: the path below
    /// the object, containers left out (but never the element itself).
    fn leaf_path(&self, stack: &[&str], path: &mut String) {
        path.clear();
        let Some((leaf, above)) = stack.split_last() else {
            return;
        };
        for n in above.iter().skip(1).filter(|n| !self.container(n)) {
            path.push_str(n);
            path.push('.');
        }
        if stack.len() > 1 {
            path.push_str(leaf);
        }
    }

    /// The object's start-tag attributes (namespace declarations left out), then its
    /// `leaf_values`.
    pub fn object_attributes(&self, xml: &str) -> Vec<(String, String)> {
        let mut out = Vec::new();
        start_tag_attributes(xml, |name, value| {
            out.push((name.to_string(), unescape_text(value)));
            true
        });
        out.extend(self.leaf_values(xml));
        out
    }

    /// `(name, text)` for every element in `xml` that holds only text.
    pub fn leaf_values(&self, xml: &str) -> Vec<(String, String)> {
        let mut out = Vec::new();
        let mut path = String::new();
        leaf_scan(xml, |stack, text| {
            self.leaf_path(stack, &mut path);
            if !path.is_empty() {
                out.push((path.clone(), unescape_text(text)));
            }
            true
        });
        out
    }

    /// The first value of each of `wanted` (names as `object_attributes` gives them) in `xml`,
    /// or `None`. Faster than `object_attributes` when few are wanted: stops once all are found.
    pub fn object_values(&self, xml: &str, wanted: &[String]) -> Vec<Option<String>> {
        object_values_with(self, xml, wanted)
    }
}

/// `AttributeNames::object_values` with the default names.
pub fn object_values(xml: &str, wanted: &[String]) -> Vec<Option<String>> {
    AttributeNames::default().object_values(xml, wanted)
}

fn object_values_with(names: &AttributeNames, xml: &str, wanted: &[String]) -> Vec<Option<String>> {
    let mut out: Vec<Option<String>> = vec![None; wanted.len()];
    let mut missing = wanted.len();
    if missing == 0 {
        return out;
    }
    start_tag_attributes(xml, |name, value| {
        for (w, slot) in wanted.iter().zip(out.iter_mut()) {
            if slot.is_none() && w == name {
                *slot = Some(unescape_text(value));
                missing -= 1;
            }
        }
        missing > 0
    });
    if missing == 0 {
        return out;
    }
    // The last part of each wanted name, to rule out most leaves without building their path.
    let last: Vec<&str> = wanted
        .iter()
        .map(|w| w.rsplit('.').next().unwrap_or(w))
        .collect();
    let mut path = String::new();
    leaf_scan(xml, |stack, text| {
        let name = stack[stack.len() - 1];
        if !last.contains(&name) {
            return true;
        }
        names.leaf_path(stack, &mut path);
        for (w, slot) in wanted.iter().zip(out.iter_mut()) {
            if slot.is_none() && *w == path {
                *slot = Some(unescape_text(text));
                missing -= 1;
            }
        }
        missing > 0
    });
    out
}

/// Calls `f(local name, raw value)` for the attributes of the first start tag in `xml`, leaving
/// out namespace declarations, until it returns false.
fn start_tag_attributes(xml: &str, mut f: impl FnMut(&str, &str) -> bool) {
    static ATTR: OnceLock<Regex> = OnceLock::new();
    let attr = ATTR.get_or_init(|| {
        Regex::new(r#"([A-Za-z_][\w.:-]*)\s*=\s*(?:"([^"]*)"|'([^']*)')"#).unwrap()
    });
    let Some(start) = memchr::memchr(b'<', xml.as_bytes()) else {
        return;
    };
    let Some(len) = memchr::memchr(b'>', &xml.as_bytes()[start..]) else {
        return;
    };
    let tag = &xml[start + 1..start + len];
    if !tag.contains('=') {
        return;
    }
    let attrs = tag.find(char::is_whitespace).map_or("", |i| &tag[i..]);
    for caps in attr.captures_iter(attrs) {
        let name = &caps[1];
        if name == "xmlns" || name.starts_with("xmlns:") {
            continue;
        }
        let value = caps.get(2).or(caps.get(3)).map_or("", |m| m.as_str());
        if !f(local_name(name), value) {
            return;
        }
    }
}

/// `(name, text)` for every element in `xml` that holds only text, named by its path below the
/// first element (namespace prefixes dropped, `attributes` containers left out, joined by `.`).
pub fn leaf_values(xml: &str) -> Vec<(String, String)> {
    AttributeNames::default().leaf_values(xml)
}

/// Calls `f(open elements, raw text)` for every element in `xml` that holds only text, until it
/// returns false. The element is the last one in the stack.
fn leaf_scan(xml: &str, mut f: impl FnMut(&[&str], &str) -> bool) {
    let b = xml.as_bytes();
    let mut stack: Vec<&str> = Vec::new();
    // Where the text after the last start tag begins, and the depth of that element.
    let mut open_text: Option<(usize, usize)> = None;
    let mut i = 0;
    while let Some(p) = memchr::memchr(b'<', &b[i..]) {
        let lt = i + p;
        if b[lt + 1..].starts_with(b"!--") {
            match memchr::memmem::find(&b[lt..], b"-->") {
                Some(e) => i = lt + e + 3,
                None => break,
            }
            continue;
        }
        let Some(gt) = memchr::memchr(b'>', &b[lt..]).map(|e| lt + e) else {
            break;
        };
        i = gt + 1;
        let inner = &xml[lt + 1..gt];
        if inner.starts_with(['!', '?']) {
            continue;
        }
        if let Some(name) = inner.strip_prefix('/') {
            let name = local_name(name.trim_end());
            if let Some((start, depth)) = open_text.take()
                && depth == stack.len()
                && stack.last() == Some(&name)
                && !f(&stack, &xml[start..lt])
            {
                return;
            }
            if let Some(pos) = stack.iter().rposition(|n| *n == name) {
                stack.truncate(pos);
            }
        } else {
            let self_closing = inner.ends_with('/');
            let end = inner
                .find(|c: char| c.is_whitespace() || c == '/')
                .unwrap_or(inner.len());
            let name = local_name(&inner[..end]);
            if name.is_empty() || self_closing {
                open_text = None;
            } else {
                stack.push(name);
                open_text = Some((gt + 1, stack.len()));
            }
        }
    }
}

/// `text`, cut to at most `max` bytes at a character boundary.
fn cut(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

/// A tag name without its namespace prefix.
fn local_name(name: &str) -> &str {
    match name.bytes().rposition(|b| b == b':') {
        Some(i) => &name[i + 1..],
        None => name,
    }
}

fn unescape_text(text: &str) -> String {
    if !text.contains('&') {
        return text.to_string();
    }
    String::from_utf8_lossy(&objects::unescape(text.as_bytes())).into_owned()
}

#[derive(Default)]
struct Stats {
    present: u64,
    values: HashMap<String, u64>,
    overflow: bool,
    numeric: bool,
    seen: u64,
    min: f64,
    max: f64,
}

const MAX_DISTINCT: usize = 1_000;

impl Stats {
    fn add(&mut self, value: &str) {
        match value.parse::<f64>() {
            Ok(v) if v.is_finite() => {
                if self.seen == 0 {
                    self.numeric = true;
                    self.min = v;
                    self.max = v;
                } else {
                    self.min = self.min.min(v);
                    self.max = self.max.max(v);
                }
            }
            _ => self.numeric = false,
        }
        self.seen += 1;
        if let Some(n) = self.values.get_mut(value) {
            *n += 1;
        } else if self.values.len() < MAX_DISTINCT {
            self.values.insert(value.to_string(), 1);
        } else {
            self.overflow = true;
        }
    }

    fn finish(self, name: String, redact: impl Fn(&str) -> String) -> AttributeStats {
        let mut top: Vec<(String, u64)> = self.values.into_iter().collect();
        let distinct = top.len();
        let unique = !self.overflow && distinct as u64 == self.seen && distinct > 5;
        if unique {
            top.clear();
        }
        top.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        top.truncate(5);
        let top = top
            .into_iter()
            .map(|(v, n)| {
                let mut v = redact(&v);
                if v.len() > 120 {
                    let cut = (0..=120)
                        .rev()
                        .find(|&i| v.is_char_boundary(i))
                        .unwrap_or(0);
                    v.truncate(cut);
                    v.push('…');
                }
                (v, n)
            })
            .collect();
        AttributeStats {
            name,
            present: self.present,
            distinct: if self.overflow {
                MAX_DISTINCT
            } else {
                distinct
            },
            unique,
            top,
            min: self.numeric.then_some(self.min),
            max: self.numeric.then_some(self.max),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace(dir: &Path, packs: Packs) -> Workspace {
        Workspace::new(Options {
            packs,
            objects_cache: dir.join("cache"),
            findings: findings::Store::new(dir.join("findings")),
            redact: RedactSettings::default(),
            limits: Limits::default(),
            index_wait: Duration::from_secs(10),
            known_files: Vec::new(),
        })
        .unwrap()
    }

    #[test]
    fn templates_group_similar_messages() {
        let a = template(
            "2026-01-02T10:11:12.345Z ERROR conn 10.0.0.7:8080 id=4f3a9c2e1b failed after 30 ms user \"bob\"",
        );
        let b = template(
            "2026-01-03T00:00:01.000Z ERROR conn 10.9.8.7:443 id=aa00ff11cc failed after 5 ms user \"alice\"",
        );
        assert_eq!(a, b);
        assert_eq!(
            a,
            "<n>Z ERROR conn <ip> id=<hex> failed after <n> ms user \"<s>\""
        );
        assert_ne!(template("disk full on /var"), template("disk ok on /var"));
    }

    #[test]
    fn leaf_values_of_an_object() {
        let xml = r#"<x:Cell id="C1"><x:attributes><name>a &amp; b</name><power>20</power>
            <timers><t1>5</t1><t2/></timers><empty></empty></x:attributes><Child id="2">"#;
        assert_eq!(
            leaf_values(xml),
            [
                ("name".to_string(), "a & b".to_string()),
                ("power".to_string(), "20".to_string()),
                ("timers.t1".to_string(), "5".to_string()),
                ("empty".to_string(), String::new()),
            ]
        );
        let wanted = ["timers.t1", "id", "t1", "name", "power"].map(String::from);
        assert_eq!(
            object_values(xml, &wanted),
            [Some("5"), Some("C1"), None, Some("a & b"), Some("20")].map(|v| v.map(String::from))
        );
        assert_eq!(object_attributes(xml)[0], ("id".into(), "C1".into()));

        // A pack's containers are left out of names, but never the element itself.
        let pack = Pack {
            attribute_containers: vec!["wrap*".into()],
            ..Default::default()
        };
        let names = AttributeNames::for_pack(Some(&pack));
        let xml = "<Cell id=\"C1\"><attributes><wrapType>t</wrapType><wrapCell><power>5</power>\
                   <timers><t1>2</t1></timers></wrapCell></attributes></Cell>";
        assert_eq!(
            names.object_attributes(xml),
            [
                ("id", "C1"),
                ("wrapType", "t"),
                ("power", "5"),
                ("timers.t1", "2")
            ]
            .map(|(a, b)| (a.to_string(), b.to_string()))
        );
        assert_eq!(
            names.object_values(xml, &["timers.t1".into(), "power".into()]),
            [Some("2".to_string()), Some("5".to_string())]
        );
        assert_eq!(leaf_values(xml)[1].0, "wrapCell.power");
    }

    #[test]
    fn lines_search_and_redaction() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.log");
        let mut text = String::new();
        for i in 1..=500 {
            if i % 50 == 0 {
                text.push_str(&format!(
                    "{i} ERROR connection to 10.0.0.{} refused\n",
                    i / 50
                ));
            } else {
                text.push_str(&format!("{i} INFO request {i} ok\n"));
            }
        }
        std::fs::write(&path, &text).unwrap();
        let ws = workspace(dir.path(), Packs::default());
        let p = path.to_str().unwrap();

        let info = ws.file_info(p).unwrap();
        assert_eq!((info.lines, info.indexed, info.xml), (500, true, false));

        let lines = ws.read_lines(p, 49, 3).unwrap();
        assert_eq!(lines.lines.len(), 3);
        assert_eq!(lines.lines[1].line, 50);
        assert_eq!(lines.lines[1].text, "50 ERROR connection to <ip-1> refused");
        assert_eq!(lines.next, Some(52));

        let ctx = ws.context(p, 100, 1, 1).unwrap();
        assert_eq!(
            ctx.lines.iter().map(|l| l.line).collect::<Vec<_>>(),
            [99, 100, 101]
        );

        let args = SearchArgs {
            pattern: "ERROR".into(),
            ..SearchArgs::default()
        };
        let found = ws.search(p, &args, 0, 4).unwrap();
        assert_eq!(found.total, 10);
        assert_eq!(found.lines.len(), 4);
        assert_eq!(found.next_offset, Some(4));
        let page = ws.search(p, &args, 8, 4).unwrap();
        assert_eq!(
            page.lines.iter().map(|l| l.line).collect::<Vec<_>>(),
            [450, 500]
        );
        assert_eq!(page.next_offset, None);

        // A pseudonym in a pattern finds the real value.
        let by_ip = ws
            .search(
                p,
                &SearchArgs {
                    pattern: "to <ip-1> ".into(),
                    ..SearchArgs::default()
                },
                0,
                10,
            )
            .unwrap();
        assert_eq!(by_ip.total, 1);

        let count = ws.count(p, &args, 5).unwrap();
        assert_eq!(count.total, 10);
        assert_eq!(
            count.buckets.iter().map(|b| b.count).collect::<Vec<_>>(),
            [2; 5]
        );
        assert_eq!(
            (count.buckets[0].first_line, count.buckets[0].last_line),
            (1, 100)
        );

        let summary = ws.error_summary(p, None, 10).unwrap();
        assert_eq!(summary.matching_lines, 10);
        assert_eq!(summary.templates.len(), 1);
        assert_eq!(
            summary.templates[0].template,
            "<n> ERROR connection to <ip> refused"
        );
        assert_eq!(summary.templates[0].count, 10);

        assert!(ws.find_objects(p, "*", false, false, 0, 10).is_err());
        assert!(ws.file_info("/no/such/file").is_err());
    }

    #[test]
    fn objects_profiles_and_findings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("inv.xml");
        let mut xml = String::from("<?xml version=\"1.0\"?>\n<root id=\"r\">\n");
        for s in 1..=3 {
            xml.push_str(&format!("  <Site id=\"S{s}\">\n"));
            for c in 1..=4 {
                let power = if s == 3 && c == 4 { 99 } else { 20 };
                xml.push_str(&format!(
                    "    <Cell id=\"C{c}\">\n      <attributes>\n        <power>{power}</power>\n        \
                     <peer>root=r,Site=S{s},Cell=C{}</peer>\n      </attributes>\n    </Cell>\n",
                    c % 4 + 1
                ));
            }
            xml.push_str("  </Site>\n");
        }
        xml.push_str("</root>\n");
        std::fs::write(&path, &xml).unwrap();
        let ws = workspace(dir.path(), Packs::default());
        let p = path.to_str().unwrap();

        let classes = ws.object_classes(p, 10).unwrap();
        assert_eq!(classes.objects, 16);
        assert_eq!(classes.classes[0].class, "Cell");
        assert_eq!(classes.classes[0].count, 12);

        let found = ws.find_objects(p, "Cell=C2", false, false, 0, 2).unwrap();
        assert_eq!(found.total, 3);
        assert_eq!(found.objects.len(), 2);
        assert_eq!(found.objects[0].path, "root=r,Site=S1,Cell=C2");
        assert_eq!(found.next_offset, Some(2));

        let cell = ws.get_object(p, "root=r,Site=S2,Cell=C1").unwrap();
        assert_eq!(cell.class, "Cell");
        assert!(cell.xml.starts_with("<Cell id=\"C1\">"));
        assert!(cell.xml.trim_end().ends_with("</Cell>"));
        assert_eq!(cell.last_line.unwrap() - cell.first_line, 5);
        // The end of a path is enough.
        assert_eq!(ws.get_object(p, "Site=S2,Cell=C1").unwrap().path, cell.path);
        assert!(ws.get_object(p, "Site=S9").is_err());

        let kids = ws.object_children(p, "root=r,Site=S1", 0, 10).unwrap();
        assert_eq!(kids.total, 4);
        assert_eq!(kids.objects[3].path, "root=r,Site=S1,Cell=C4");

        let refs = ws
            .object_references(p, "root=r,Site=S1,Cell=C1", 0, 10)
            .unwrap();
        assert_eq!(refs.total, 1);
        assert!(
            refs.lines[0]
                .text
                .contains("<peer>root=r,Site=S1,Cell=C1</peer>")
        );

        let profile = ws.profile_class(p, "Cell", 100).unwrap();
        assert_eq!((profile.objects, profile.sampled), (12, 12));
        let power = profile.varying.iter().find(|a| a.name == "power").unwrap();
        assert_eq!(power.present, 12);
        assert_eq!(power.distinct, 2);
        assert_eq!(power.top, [("20".to_string(), 11), ("99".to_string(), 1)]);
        assert_eq!((power.min, power.max), (Some(20.0), Some(99.0)));
        // Each cell refers to a different peer.
        let peer = profile.varying.iter().find(|a| a.name == "peer").unwrap();
        assert!(peer.unique && peer.top.is_empty());
        assert!(profile.constant.is_empty());
        assert!(ws.profile_class(p, "Nope", 10).is_err());

        // A class's objects as rows, a page at a time, past the sites between them.
        let attrs = ["power".to_string(), "missing".to_string()];
        let mut rows = Vec::new();
        let mut after = None;
        loop {
            let page = ws.object_table(p, "Cell", &attrs, after, 5).unwrap();
            assert_eq!(page.columns, ["path", "line", "power", "missing"]);
            assert_eq!(page.total, 12);
            rows.extend(page.rows);
            match page.next {
                Some(next) => after = Some(next),
                None => break,
            }
        }
        assert_eq!(rows.len(), 12);
        let lines: Vec<&str> = xml.lines().collect();
        for (k, row) in rows.iter().enumerate() {
            let (s, c) = (k / 4 + 1, k % 4 + 1);
            assert_eq!(row[0], format!("root=r,Site=S{s},Cell=C{c}"));
            let line = row[1].as_u64().unwrap() as usize;
            assert_eq!(lines[line - 1].trim(), format!("<Cell id=\"C{c}\">"));
            assert_eq!(row[2], if k == 11 { "99" } else { "20" });
            assert!(row[3].is_null());
        }
        assert!(ws.object_table(p, "Nope", &attrs, None, 5).is_err());

        // The same objects through query_table: filtered, sorted, a column picked.
        let page = ws
            .query_table(
                p,
                Some("Cell"),
                "power > 20 or id = C2",
                Some("power"),
                true,
                &["path".into(), "power".into()],
                0,
                2,
            )
            .unwrap();
        assert_eq!(page.columns, ["line", "path", "power"]);
        assert_eq!((page.total, page.matching), (12, 4));
        assert_eq!(page.rows[0][1], "root=r,Site=S3,Cell=C4");
        assert_eq!(page.rows[0][2], "99");
        assert_eq!(page.rows[1][1], "root=r,Site=S1,Cell=C2");
        assert_eq!(page.next_offset, Some(2));
        assert!(page.other_columns.contains(&"peer".to_string()));
        assert!(ws.query_table(p, None, "", None, false, &[], 0, 5).is_err());

        let finding = ws
            .add_finding(
                p,
                NewFinding {
                    title: "Power out of line".into(),
                    detail: "Every other cell has 20.".into(),
                    severity: Severity::Warning,
                    line: Some(cell.first_line),
                    object: Some(cell.path.clone()),
                },
                Kind::Finding,
            )
            .unwrap();
        assert_eq!(finding.line, Some(cell.first_line - 1));
        let listed = ws.list_findings(p).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].line, Some(cell.first_line));
        assert!(
            ws.add_finding(
                p,
                NewFinding {
                    title: "x".into(),
                    line: Some(10_000),
                    ..NewFinding::default()
                },
                Kind::Finding
            )
            .is_err()
        );
        let info = ws.file_info(p).unwrap();
        assert_eq!(info.objects, Some(16));
        assert!(info.xml);
    }

    #[test]
    fn json_lines_structure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.jsonl");
        let mut text = String::new();
        for i in 0..300 {
            let status = if i == 120 {
                "\"500\"".to_string()
            } else {
                "200".to_string()
            };
            text.push_str(&format!(
                "{{\"seq\": {i}, \"status\": {status}, \"client\": \"10.0.0.{}\"}}\n",
                i % 2
            ));
        }
        std::fs::write(&path, &text).unwrap();
        let ws = workspace(dir.path(), Packs::default());
        let p = path.to_str().unwrap();
        let all = ws.structure_profile(p, false, 0, 50).unwrap();
        assert_eq!((all.lines, all.objects, all.key_paths), (300, 300, 3));
        let paths: Vec<&str> = all.keys.iter().map(|k| k.path.as_str()).collect();
        assert_eq!(paths, ["client", "seq", "status"]);
        // Values redacted, lines from 1.
        let client = &all.keys[0];
        assert_eq!(client.top.len(), 2);
        assert!(
            client.top.iter().all(|(v, _)| !v.contains("10.0.0")),
            "{:?}",
            client.top
        );
        let seq = &all.keys[1];
        assert_eq!(seq.max.unwrap().line, 300);
        let flagged = ws.structure_profile(p, true, 0, 50).unwrap();
        assert_eq!(flagged.keys.len(), 1);
        let status = &flagged.keys[0];
        assert_eq!(status.flags, ["mixed types"]);
        let string = status
            .types
            .iter()
            .find(|t| t.kind == jsonl::JsonType::String)
            .unwrap();
        assert_eq!((string.count, string.first_line), (1, 121));
        // Pages.
        let page = ws.structure_profile(p, false, 1, 1).unwrap();
        assert_eq!(page.keys[0].path, "seq");
        assert_eq!(page.next_offset, Some(2));
        // Not JSON.
        let log = dir.path().join("app.log");
        std::fs::write(&log, "plain text\nmore\n").unwrap();
        assert!(
            ws.structure_profile(log.to_str().unwrap(), false, 0, 5)
                .is_err()
        );
    }

    #[test]
    fn flat_xml_records_as_a_table() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.xml");
        let mut xml = String::from("<?xml version=\"1.0\"?>\n<events>\n");
        for i in 0..40 {
            let level = if i % 8 == 3 { "ERROR" } else { "INFO" };
            xml.push_str(&format!(
                "  <event level=\"{level}\" seq=\"{i}\">\n    <message>step {i}</message>\n  </event>\n"
            ));
        }
        xml.push_str("</events>\n");
        std::fs::write(&path, &xml).unwrap();
        let ws = workspace(dir.path(), Packs::default());
        let p = path.to_str().unwrap();
        let page = ws
            .query_table(
                p,
                Some("event"),
                "level = ERROR",
                Some("seq"),
                true,
                &[],
                0,
                10,
            )
            .unwrap();
        assert_eq!((page.total, page.matching), (40, 5));
        assert_eq!(page.columns, ["line", "path", "level", "seq", "message"]);
        assert_eq!(
            serde_json::json!(page.rows[0]),
            serde_json::json!([108, "event=36", "ERROR", "35", "step 35"])
        );
        let stats = ws
            .table_stats(p, Some("event"), "", &["level".into()], 5)
            .unwrap();
        assert_eq!(
            stats.columns[0].stats.top,
            vec![("INFO".to_string(), 35), ("ERROR".to_string(), 5)]
        );
    }

    #[test]
    fn csv_tables_filter_sort_and_page() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts.csv");
        let mut csv = String::from("host,status,load,note\n");
        for i in 0..30 {
            let status = if i % 3 == 0 { "DOWN" } else { "UP" };
            let note = if i == 7 {
                "\"two\nlines, from 10.1.2.3\""
            } else {
                "ok"
            };
            csv.push_str(&format!("h{i:02},{status},{},{note}\n", (i * 7) % 30));
        }
        std::fs::write(&path, &csv).unwrap();
        let ws = workspace(dir.path(), Packs::default());
        let p = path.to_str().unwrap();

        let page = ws.query_table(p, None, "", None, false, &[], 0, 3).unwrap();
        assert_eq!(page.columns, ["line", "host", "status", "load", "note"]);
        assert_eq!((page.total, page.matching), (30, 30));
        assert_eq!(
            serde_json::json!(page.rows[1]),
            serde_json::json!([3, "h01", "UP", "7", "ok"])
        );
        assert_eq!(page.next_offset, Some(3));
        assert!(page.other_columns.is_empty());

        // Down hosts by load, highest first, a page at a time.
        let mut loads = Vec::new();
        let mut offset = 0;
        loop {
            let page = ws
                .query_table(
                    p,
                    None,
                    "status = DOWN",
                    Some("load"),
                    true,
                    &["host".into(), "#3".into()],
                    offset,
                    4,
                )
                .unwrap();
            assert_eq!(page.columns, ["line", "host", "load"]);
            assert_eq!(page.matching, 10);
            loads.extend(
                page.rows
                    .iter()
                    .map(|r| r[2].as_str().unwrap().parse::<u32>().unwrap()),
            );
            match page.next_offset {
                Some(next) => offset = next,
                None => break,
            }
        }
        let mut want: Vec<u32> = (0..30)
            .filter(|i| i % 3 == 0)
            .map(|i| (i * 7) % 30)
            .collect();
        want.sort_by(|a, b| b.cmp(a));
        assert_eq!(loads, want);

        // A field across two lines, read whole, its IP address redacted; the row's line is
        // where it starts.
        let page = ws
            .query_table(p, None, "host = h07", None, false, &["note".into()], 0, 5)
            .unwrap();
        assert_eq!(page.rows.len(), 1);
        assert_eq!(page.rows[0][0], 9);
        let note = page.rows[0][1].as_str().unwrap();
        assert!(
            note.starts_with("two\nlines, from ") && !note.contains("10.1.2.3"),
            "{note}"
        );

        let bad = ws
            .query_table(p, None, "nope = 1", None, false, &[], 0, 5)
            .unwrap_err();
        assert!(bad.contains("nope"), "{bad}");
        assert!(
            ws.query_table(p, None, "", Some("nope"), false, &[], 0, 5)
                .is_err()
        );
        assert!(
            ws.query_table(p, None, "", None, false, &["nope".into()], 0, 5)
                .is_err()
        );

        // Statistics of the down hosts (the last filter, kept); the address redacted.
        let stats = ws.table_stats(p, None, "status = DOWN", &[], 2).unwrap();
        assert_eq!((stats.total, stats.matching), (30, 10));
        let names: Vec<&str> = stats.columns.iter().map(|c| c.column.as_str()).collect();
        assert_eq!(names, ["host", "status", "load", "note"]);
        let status = &stats.columns[1].stats;
        assert_eq!(status.top, vec![("DOWN".to_string(), 10)]);
        let load = &stats.columns[2].stats;
        assert!(load.numeric());
        assert_eq!((load.min_number, load.max_number), (Some(0.0), Some(27.0)));
        let notes = ws.table_stats(p, None, "", &["note".into()], 5).unwrap();
        let note = &notes.columns[0].stats;
        assert_eq!(notes.matching, 30);
        assert_eq!(note.distinct, 2);
        assert_eq!(note.top[0], ("ok".to_string(), 29));
        assert!(!note.top[1].0.contains("10.1.2.3"), "{:?}", note.top);
        let json = serde_json::to_value(&notes).unwrap();
        assert_eq!(json["columns"][0]["column"], "note");
        assert_eq!(json["columns"][0]["distinct"], 2);
    }
}
