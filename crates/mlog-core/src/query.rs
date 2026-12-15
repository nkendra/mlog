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
use crate::decode;
use crate::document::{Document, DocumentOptions, Snapshot};
use crate::findings::{self, Finding, Kind, Severity};
use crate::gzip;
use crate::objects::{self, Object, ObjectIndex, PathQuery, Progress, Rules};
use crate::pack::{self, Pack, Packs, XmlRules};
use crate::redact::{RedactSettings, Redactor};
use crate::search::{MatchSet, Matcher, Mode, Query, Session};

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
    files: Mutex<HashMap<PathBuf, Arc<OpenFile>>>,
}

struct OpenFile {
    path: PathBuf,
    doc: Document,
    pack: Option<Pack>,
    xml_like: bool,
    objects: Mutex<Option<Arc<ObjectIndex>>>,
    class_counts: Mutex<Option<Arc<Vec<u64>>>>,
    /// The last checks run.
    checks: Mutex<Option<Arc<checks::Report>>>,
    /// Recent complete searches, newest last.
    searches: Mutex<Vec<(Query, MatchSet)>>,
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
            files: Mutex::default(),
        })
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
        let mut sample = vec![0u8; pack::DETECT_SAMPLE];
        let n = doc
            .snapshot()
            .source
            .read_uncached(0, &mut sample)
            .unwrap_or(0);
        sample.truncate(n);
        let pack = self.options.packs.for_file(path, &sample).cloned();
        Ok(OpenFile {
            path: path.to_path_buf(),
            doc,
            pack,
            xml_like: looks_like_xml(&sample),
            objects: Mutex::default(),
            class_counts: Mutex::default(),
            checks: Mutex::default(),
            searches: Mutex::default(),
        })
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
            None if f.xml_like => Rules::new(&XmlRules::default()),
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
            for (name, value) in object_attributes(&text) {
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
                    &checks::Options { examples: 50 },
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

    // -----------------------------------------------------------------------------------------
    // Findings

    pub fn add_finding(&self, path: &str, new: NewFinding, kind: Kind) -> Result<Finding> {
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
                source: "claude".into(),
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
    static ATTR: OnceLock<Regex> = OnceLock::new();
    let attr = ATTR.get_or_init(|| {
        Regex::new(r#"([A-Za-z_][\w.:-]*)\s*=\s*(?:"([^"]*)"|'([^']*)')"#).unwrap()
    });
    let mut out = Vec::new();
    if let Some(start) = xml.find('<')
        && let Some(len) = xml[start..].find('>')
    {
        let tag = &xml[start + 1..start + len];
        let attrs = tag.find(char::is_whitespace).map_or("", |i| &tag[i..]);
        for caps in attr.captures_iter(attrs) {
            let name = &caps[1];
            if name == "xmlns" || name.starts_with("xmlns:") {
                continue;
            }
            let name = name.rsplit(':').next().unwrap_or(name);
            let value = caps.get(2).or(caps.get(3)).map_or("", |m| m.as_str());
            out.push((name.to_string(), unescape_text(value)));
        }
    }
    out.extend(leaf_values(xml));
    out
}

/// `(name, text)` for every element in `xml` that holds only text, named by its path below the
/// first element (namespace prefixes dropped, `attributes` containers left out, joined by `.`).
pub fn leaf_values(xml: &str) -> Vec<(String, String)> {
    let b = xml.as_bytes();
    let mut out = Vec::new();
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
            {
                let mut path = String::new();
                for n in stack[1..].iter().filter(|n| **n != "attributes") {
                    if !path.is_empty() {
                        path.push('.');
                    }
                    path.push_str(n);
                }
                if !path.is_empty() {
                    out.push((path, unescape_text(&xml[start..lt])));
                }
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
    out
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
    name.rsplit(':').next().unwrap_or(name)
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
}
