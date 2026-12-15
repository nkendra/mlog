//! Checks (`docs/architecture.md`, section 7, and `docs/packs.md`): problems in an XML file's
//! objects, found with the object index.
//!
//! - **Built in:** XML errors (found while building the index), objects that share a path,
//!   and references to objects that aren't in the file.
//! - **From packs** (`[[checks]]`): allowed parent classes, required attributes, allowed
//!   values, number ranges, patterns, and references that must be returned.
//!
//! **How.** A table of path hashes, sorted and kept with the index (`<base>.paths`), finds
//! duplicate paths and resolves references without searching. One sequential pass over the
//! index's records checks parents and collects the objects that have attribute rules; their
//! XML is read and checked in parallel, in batches. References are found by a parallel scan of
//! the file. Memory stays small: the table is on disk, and only the first examples of each
//! check are kept.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;

use regex::Regex;
use serde::Serialize;

use crate::findings::Severity;
use crate::objects::{ObjectIndex, unescape};
use crate::pack::CheckRule;
use crate::platform;
use crate::query::AttributeNames;

/// Examples kept per check, by default.
pub const DEFAULT_EXAMPLES: usize = 200;
/// Objects read and checked per batch.
const BATCH: usize = 256 * 1024;
/// Objects a thread takes at a time.
const CHUNK_TASKS: usize = 512;
/// Most of an object's own XML that is read.
const MAX_OWN_BYTES: u64 = 256 * 1024;
/// A chunk of objects within this many bytes is read in one go.
const MAX_REGION: u64 = 8 << 20;
/// File parts for the reference scan, and how far past its end a part reads.
const PART: u64 = 4 << 20;
const TAIL: usize = 64 << 10;
/// Top-level paths remembered to resolve references that carry a prefix.
const MAX_ROOTS: usize = 100_000;

#[derive(Clone, Debug)]
pub struct Options {
    pub examples: usize,
    /// How attributes are named, as in the pack.
    pub names: AttributeNames,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            examples: DEFAULT_EXAMPLES,
            names: AttributeNames::default(),
        }
    }
}

/// What a run is doing, for a progress display.
#[derive(Debug, Default)]
pub struct Progress {
    phase: AtomicUsize,
    pub done: AtomicU64,
    pub total: AtomicU64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Paths = 0,
    Objects = 1,
    References = 2,
}

impl Progress {
    fn start(&self, phase: Phase, total: u64) {
        self.phase.store(phase as usize, Ordering::Relaxed);
        self.done.store(0, Ordering::Relaxed);
        self.total.store(total, Ordering::Relaxed);
    }

    /// Such as "Checking objects, 45%".
    pub fn describe(&self) -> String {
        let what = match self.phase.load(Ordering::Relaxed) {
            0 => "Sorting paths",
            1 => "Checking objects",
            _ => "Checking references",
        };
        let total = self.total.load(Ordering::Relaxed).max(1);
        let done = self.done.load(Ordering::Relaxed).min(total);
        format!("{what}, {}%", done * 100 / total)
    }
}

/// The result of a run.
#[derive(Clone, Debug, Serialize)]
pub struct Report {
    pub results: Vec<CheckResult>,
    pub objects: u64,
    /// References looked up.
    pub references: u64,
    /// What limits the results, such as a check for a class the file doesn't have.
    pub notes: Vec<String>,
    pub seconds: f64,
    /// Seconds per phase, for benchmarks.
    #[serde(skip)]
    pub timings: Vec<(&'static str, f64)>,
}

#[derive(Clone, Debug, Serialize)]
pub struct CheckResult {
    pub id: String,
    pub title: String,
    pub severity: Severity,
    /// Objects that fail it (references for `missing-references`, problems for `xml-errors`,
    /// paths for `duplicate-paths`).
    pub count: u64,
    /// The first, in file order.
    pub examples: Vec<Violation>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Violation {
    /// Where: the object's start, or the reference or tag concerned.
    pub offset: u64,
    #[serde(skip)]
    pub object: Option<u32>,
    /// The object's path.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub message: String,
}

/// Runs the built-in checks and `checks` on the file `source`, whose object index is `index`.
pub fn run(
    index: &ObjectIndex,
    source: &Path,
    checks: &[CheckRule],
    options: &Options,
    progress: &Progress,
    cancel: &AtomicBool,
) -> io::Result<Report> {
    let started = Instant::now();
    let mut timings = Vec::new();
    let mut lap = Instant::now();
    let mut time = |name: &'static str| {
        timings.push((name, lap.elapsed().as_secs_f64()));
        lap = Instant::now();
    };
    let limit = options.examples;
    let mut notes = Vec::new();
    let table = PathTable::open_or_build(index, progress, cancel)?;
    time("path table");
    let file = File::open(source)?;
    let file_len = file.metadata()?.len();

    // Compile the pack's checks.
    let mut compiled = Vec::new();
    for rule in checks {
        match Compiled::new(rule, index) {
            Ok(c) => compiled.push(c),
            Err(note) => notes.push(note),
        }
    }
    let mut parent_rules: HashMap<u16, Vec<usize>> = HashMap::new();
    let mut attr_rules: HashMap<u16, Vec<usize>> = HashMap::new();
    for (i, c) in compiled.iter().enumerate() {
        let by_class = match c.test {
            Test::Parent(_) => &mut parent_rules,
            _ => &mut attr_rules,
        };
        for &class in &c.classes {
            by_class.entry(class).or_default().push(i);
        }
    }
    let mut tallies = vec![Tally::default(); compiled.len()];

    // The records pass: parents, top-level paths, and objects whose attributes are checked.
    let mut roots: HashSet<String> = HashSet::new();
    let mut too_many_roots = false;
    {
        let resolver = Resolver {
            index,
            table: &table,
            roots: None,
        };
        let ctx = Ctx {
            names: &options.names,
            index,
            file: &file,
            resolver: &resolver,
            compiled: &compiled,
            limit,
        };
        progress.start(Phase::Objects, u64::from(index.len()));
        let mut class_stack: Vec<u16> = Vec::with_capacity(64);
        let mut pending: Option<Task> = None;
        let mut tasks: Vec<Task> = Vec::new();
        let mut failed = None;
        index.scan(cancel, |o, id| {
            let d = (o.depth as usize).min(class_stack.len());
            class_stack.truncate(d);
            if d > 0
                && let Some(rules) = parent_rules.get(&o.class)
            {
                let parent = class_stack[d - 1];
                for &r in rules {
                    if let Test::Parent(allowed) = &compiled[r].test
                        && !allowed.contains(&parent)
                    {
                        tallies[r].add(
                            Violation::at(
                                o.start,
                                o.index,
                                format!("Under {}", class(index, parent)),
                            ),
                            limit,
                        );
                    }
                }
            }
            class_stack.push(o.class);
            if d == 0 && !too_many_roots {
                let id = String::from_utf8_lossy(id);
                roots.insert(index.rules.component(index.class_name(o), &id));
                too_many_roots = roots.len() > MAX_ROOTS;
            }
            if let Some(mut p) = pending.take() {
                if o.parent == Some(p.index) {
                    p.own_end = o.start;
                }
                tasks.push(p);
            }
            if attr_rules.contains_key(&o.class) {
                pending = Some(Task {
                    index: o.index,
                    class: o.class,
                    start: o.start,
                    own_end: if o.end == 0 {
                        o.start + MAX_OWN_BYTES
                    } else {
                        o.end
                    },
                });
            }
            if tasks.len() >= BATCH {
                if let Err(e) = check_batch(&ctx, &tasks, &attr_rules, &mut tallies, cancel) {
                    failed = Some(e);
                    return false;
                }
                tasks.clear();
            }
            if o.index % 65_536 == 0 {
                progress.done.store(u64::from(o.index), Ordering::Relaxed);
            }
            true
        })?;
        if let Some(e) = failed {
            return Err(e);
        }
        tasks.extend(pending);
        check_batch(&ctx, &tasks, &attr_rules, &mut tallies, cancel)?;
    }
    time("objects");

    let resolver = Resolver {
        index,
        table: &table,
        roots: (!too_many_roots).then_some(roots),
    };
    let mut results = Vec::new();

    // XML errors, from building the index.
    let meta = &index.meta;
    results.push(CheckResult {
        id: "xml-errors".into(),
        title: "XML errors: end tags that don't match, elements never closed".into(),
        severity: Severity::Error,
        count: meta.xml_error_count,
        examples: meta
            .xml_errors
            .iter()
            .take(limit)
            .map(|e| Violation {
                offset: e.offset,
                object: None,
                path: None,
                message: e.message.clone(),
            })
            .collect(),
    });

    // Duplicate paths.
    let mut groups: Vec<(u64, u32, usize)> = Vec::new();
    let mut duplicate_paths = 0u64;
    table.duplicates(cancel, |group| {
        duplicate_paths += 1;
        if groups.len() < 100_000
            && let Ok(second) = index.get(group[1])
        {
            groups.push((second.start, second.index, group.len()));
        }
    })?;
    groups.sort_unstable();
    let mut duplicates = Tally {
        count: duplicate_paths,
        ..Tally::default()
    };
    for (offset, object, n) in groups {
        if duplicates.examples.len() >= limit {
            break;
        }
        duplicates.examples.push(Violation::at(
            offset,
            object,
            format!("{n} objects have this path"),
        ));
    }
    results.push(duplicates.into_result(
        "duplicate-paths",
        "Objects that share a path with another".into(),
        Severity::Error,
    ));
    time("duplicates");

    // References.
    let mut references = 0;
    if !index.rules.xml.references.is_empty() {
        let (tally, n) =
            scan_references(index, &resolver, &file, file_len, limit, progress, cancel)?;
        references = n;
        results.push(tally.into_result(
            "missing-references",
            "References to objects that aren't in the file".into(),
            Severity::Warning,
        ));
    }
    time("references");

    for (c, tally) in compiled.iter().zip(tallies) {
        // A check that never found its attribute checked nothing: most likely the name is
        // wrong for this file.
        if let Some(name) = c.test.attribute()
            && tally.objects > 0
            && tally.with_attribute == 0
        {
            notes.push(format!(
                "{}: none of the {} objects it applies to has {name}, so it checked nothing. \
                 Check the name with profile_class (or the pack's attribute_containers).",
                c.id,
                grouped(tally.objects)
            ));
        }
        results.push(tally.into_result(&c.id, c.title.clone(), c.severity));
    }
    // Paths, for the examples.
    for r in &mut results {
        for v in &mut r.examples {
            if v.object.is_none() && r.id == "missing-references" {
                v.object = index.at_offset(v.offset).ok().flatten().map(|o| o.index);
            }
            if let Some(o) = v.object {
                v.path = index.path(o).ok();
            }
        }
    }
    time("paths of examples");
    Ok(Report {
        results,
        objects: u64::from(index.len()),
        references,
        notes,
        seconds: started.elapsed().as_secs_f64(),
        timings,
    })
}

fn class(index: &ObjectIndex, number: u16) -> &str {
    index
        .meta
        .classes
        .get(number as usize)
        .map_or("?", String::as_str)
}

// ---------------------------------------------------------------------------------------------
// Results

#[derive(Clone, Debug, Default)]
struct Tally {
    count: u64,
    examples: Vec<Violation>,
    /// For attribute checks: objects checked, and those that had the attribute.
    objects: u64,
    with_attribute: u64,
}

impl Tally {
    /// Adds a violation. A tally is filled in file order, so the first `limit` are kept.
    fn add(&mut self, v: Violation, limit: usize) {
        self.count += 1;
        if self.examples.len() < limit {
            self.examples.push(v);
        }
    }

    /// Adds another tally, keeping the first examples of both.
    fn merge(&mut self, other: Tally, limit: usize) {
        self.count += other.count;
        self.objects += other.objects;
        self.with_attribute += other.with_attribute;
        self.examples.extend(other.examples);
        self.examples.sort_by_key(|v| v.offset);
        self.examples.truncate(limit);
    }

    fn into_result(self, id: &str, title: String, severity: Severity) -> CheckResult {
        CheckResult {
            id: id.to_string(),
            title,
            severity,
            count: self.count,
            examples: self.examples,
        }
    }
}

impl Violation {
    fn at(offset: u64, object: u32, message: String) -> Violation {
        Violation {
            offset,
            object: Some(object),
            path: None,
            message,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Pack checks

struct Compiled {
    id: String,
    title: String,
    severity: Severity,
    classes: Vec<u16>,
    test: Test,
}

enum Test {
    Parent(HashSet<u16>),
    Required(Vec<String>),
    Values(String, HashSet<String>),
    Range(String, f64, f64),
    Pattern(String, Regex),
    RefersBack(String, String),
}

impl Test {
    /// The attribute a value test looks at.
    fn attribute(&self) -> Option<&str> {
        match self {
            Test::Values(name, _)
            | Test::Range(name, ..)
            | Test::Pattern(name, _)
            | Test::RefersBack(name, _) => Some(name),
            Test::Parent(_) | Test::Required(_) => None,
        }
    }
}

impl Compiled {
    fn new(rule: &CheckRule, index: &ObjectIndex) -> Result<Compiled, String> {
        let number = |name: &str| {
            index.class_number(name).or_else(|| {
                index
                    .rules
                    .without_stripped_prefix(name)
                    .and_then(|n| index.class_number(n))
            })
        };
        let classes: Vec<u16> = rule.class.iter().filter_map(|c| number(c)).collect();
        if classes.is_empty() {
            return Err(format!(
                "Check {:?}: the file has no objects of class {}",
                rule.id,
                rule.class.join(" or ")
            ));
        }
        let what = rule.class.join(" and ");
        let list = |v: &[String]| {
            if v.len() > 8 {
                format!("{}, …", v[..8].join(", "))
            } else {
                v.join(", ")
            }
        };
        let attribute = rule.attribute.clone().unwrap_or_default();
        let (test, title) = if !rule.parent.is_empty() {
            let allowed = rule.parent.iter().filter_map(|c| number(c)).collect();
            (
                Test::Parent(allowed),
                format!("{what} must be under {}", rule.parent.join(" or ")),
            )
        } else if !rule.required.is_empty() {
            (
                Test::Required(rule.required.clone()),
                format!("{what} must have {}", list(&rule.required)),
            )
        } else if !rule.values.is_empty() {
            (
                Test::Values(attribute.clone(), rule.values.iter().cloned().collect()),
                format!("{what} {attribute} must be one of {}", list(&rule.values)),
            )
        } else if let Some([min, max]) = rule.range {
            (
                Test::Range(attribute.clone(), min, max),
                format!("{what} {attribute} must be from {min} to {max}"),
            )
        } else if let Some(pattern) = &rule.pattern {
            let re = Regex::new(&format!("^(?:{pattern})$"))
                .map_err(|e| format!("Check {:?}: {e}", rule.id))?;
            (
                Test::Pattern(attribute.clone(), re),
                format!("{what} {attribute} must match {pattern}"),
            )
        } else if let Some(back) = &rule.refers_back {
            (
                Test::RefersBack(attribute.clone(), back.clone()),
                format!("The object that {what} {attribute} names must name it in {back}"),
            )
        } else {
            return Err(format!("Check {:?} has nothing to check", rule.id));
        };
        Ok(Compiled {
            id: rule.id.clone(),
            title: rule.title.clone().unwrap_or(title),
            severity: rule.severity.unwrap_or(Severity::Warning),
            classes,
            test,
        })
    }
}

/// An object whose attributes are checked.
#[derive(Clone, Copy)]
struct Task {
    index: u32,
    class: u16,
    start: u64,
    /// Where its own XML ends (its first child object, or its end).
    own_end: u64,
}

/// What the threads checking objects share.
struct Ctx<'a> {
    names: &'a AttributeNames,
    index: &'a ObjectIndex,
    file: &'a File,
    resolver: &'a Resolver<'a>,
    compiled: &'a [Compiled],
    limit: usize,
}

#[derive(Default)]
struct Scratch {
    xml: Vec<u8>,
    table: Vec<u8>,
    hits: Vec<u32>,
}

impl Ctx<'_> {
    /// An object's attributes, from `start` to `own_end`.
    fn attributes(
        &self,
        start: u64,
        own_end: u64,
        buf: &mut Vec<u8>,
    ) -> io::Result<Vec<(String, String)>> {
        let len = own_end.saturating_sub(start).min(MAX_OWN_BYTES) as usize;
        buf.resize(len, 0);
        let n = read_full_at(self.file, buf, start)?;
        Ok(parse(self.names, &buf[..n]))
    }

    fn check<'a>(
        &self,
        rule: &'a Compiled,
        t: &Task,
        attrs: &'a [(String, String)],
        s: &mut Scratch,
    ) -> io::Result<Option<String>> {
        let values = |name: &'a str| values_of(attrs, name);
        Ok(match &rule.test {
            Test::Parent(_) => None,
            Test::Required(names) => {
                let missing: Vec<&str> = names
                    .iter()
                    .filter(|n| !attrs.iter().any(|(a, _)| a == *n))
                    .map(String::as_str)
                    .collect();
                (!missing.is_empty()).then(|| format!("No {}", missing.join(", ")))
            }
            Test::Values(name, allowed) => values(name)
                .find(|v| !allowed.contains(*v))
                .map(|v| format!("{name} is {}", quoted(v))),
            Test::Range(name, min, max) => values(name).find_map(|v| match v.parse::<f64>() {
                Ok(x) if x >= *min && x <= *max => None,
                Ok(_) => Some(format!("{name} is {v}")),
                Err(_) => Some(format!("{name} is {}, not a number", quoted(v))),
            }),
            Test::Pattern(name, re) => values(name)
                .find(|v| !re.is_match(v))
                .map(|v| format!("{name} is {}", quoted(v))),
            Test::RefersBack(name, back) => {
                let mut problem = None;
                for v in values(name).filter(|v| !v.is_empty()) {
                    // A reference to a missing object is reported by `missing-references`.
                    let Some(target) = self.resolver.resolve(v, s)? else {
                        continue;
                    };
                    let o = self.index.get(target)?;
                    let own_end = self.index.own_end(&o)?;
                    let end = if own_end == 0 {
                        o.start + MAX_OWN_BYTES
                    } else {
                        own_end
                    };
                    let target_attrs = self.attributes(o.start, end, &mut s.xml)?;
                    let backs: Vec<&str> = target_attrs
                        .iter()
                        .filter(|(a, _)| a == back)
                        .map(|(_, v)| v.trim())
                        .collect();
                    let mut returned = false;
                    for b in &backs {
                        if self.resolver.resolve(b, s)? == Some(t.index) {
                            returned = true;
                            break;
                        }
                    }
                    if !returned {
                        problem = Some(if backs.is_empty() {
                            format!("{name} names {}, which has no {back}", quoted(v))
                        } else {
                            format!(
                                "{name} names {}, whose {back} names {}",
                                quoted(v),
                                quoted(backs[0])
                            )
                        });
                        break;
                    }
                }
                problem
            }
        })
    }
}

fn parse(names: &AttributeNames, xml: &[u8]) -> Vec<(String, String)> {
    names.object_attributes(&String::from_utf8_lossy(xml))
}

/// Where a task's own XML ends, capped.
fn task_end(t: &Task) -> u64 {
    t.own_end.min(t.start + MAX_OWN_BYTES).max(t.start)
}

/// The values of attribute `name` (an attribute can repeat).
fn values_of<'a>(attrs: &'a [(String, String)], name: &'a str) -> impl Iterator<Item = &'a str> {
    attrs
        .iter()
        .filter(move |(a, _)| a == name)
        .map(|(_, v)| v.trim())
}

/// 1234567 as "1,234,567".
fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn quoted(v: &str) -> String {
    if v.chars().count() > 200 {
        let cut: String = v.chars().take(200).collect();
        format!("\"{cut}…\"")
    } else {
        format!("{v:?}")
    }
}

/// Reads and checks a batch of objects in parallel, adding to `tallies`.
fn check_batch(
    ctx: &Ctx,
    tasks: &[Task],
    rules: &HashMap<u16, Vec<usize>>,
    tallies: &mut [Tally],
    cancel: &AtomicBool,
) -> io::Result<()> {
    if tasks.is_empty() {
        return Ok(());
    }
    let next = AtomicUsize::new(0);
    let merged: Mutex<Vec<Vec<Tally>>> = Mutex::default();
    let error: Mutex<Option<io::Error>> = Mutex::default();
    std::thread::scope(|scope| {
        for _ in 0..threads() {
            scope.spawn(|| {
                let mut local = vec![Tally::default(); ctx.compiled.len()];
                let mut s = Scratch::default();
                let mut buf = Vec::new();
                let mut region = Vec::new();
                let result = (|| -> io::Result<()> {
                    loop {
                        let from = next.fetch_add(1, Ordering::Relaxed) * CHUNK_TASKS;
                        if from >= tasks.len() || cancel.load(Ordering::Relaxed) {
                            return Ok(());
                        }
                        let chunk = &tasks[from..(from + CHUNK_TASKS).min(tasks.len())];
                        // Objects close together are read with one read.
                        let first = chunk[0].start;
                        let last = chunk.iter().map(task_end).max().unwrap_or(first);
                        let together = last - first <= MAX_REGION;
                        if together {
                            region.resize((last - first) as usize, 0);
                            let n = read_full_at(ctx.file, &mut region, first)?;
                            region.truncate(n);
                        }
                        for t in chunk {
                            let attrs = if together {
                                let a = ((t.start - first) as usize).min(region.len());
                                let b = ((task_end(t) - first) as usize).clamp(a, region.len());
                                parse(ctx.names, &region[a..b])
                            } else {
                                ctx.attributes(t.start, t.own_end, &mut buf)?
                            };
                            for &r in rules.get(&t.class).into_iter().flatten() {
                                let rule = &ctx.compiled[r];
                                if let Some(name) = rule.test.attribute() {
                                    local[r].objects += 1;
                                    if attrs.iter().any(|(a, _)| a == name) {
                                        local[r].with_attribute += 1;
                                    }
                                }
                                if let Some(message) =
                                    ctx.check(&ctx.compiled[r], t, &attrs, &mut s)?
                                {
                                    local[r]
                                        .add(Violation::at(t.start, t.index, message), ctx.limit);
                                }
                            }
                        }
                    }
                })();
                if let Err(e) = result {
                    error.lock().unwrap().get_or_insert(e);
                }
                merged.lock().unwrap().push(local);
            });
        }
    });
    if let Some(e) = error.into_inner().unwrap() {
        return Err(e);
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
    }
    for local in merged.into_inner().unwrap() {
        for (total, t) in tallies.iter_mut().zip(local) {
            total.merge(t, ctx.limit);
        }
    }
    Ok(())
}

fn threads() -> usize {
    std::thread::available_parallelism()
        .map_or(4, |n| n.get())
        .clamp(1, 16)
}

fn read_full_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match platform::read_at(file, &mut buf[n..], offset + n as u64) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

// ---------------------------------------------------------------------------------------------
// References

/// Turns a reference's text into the object it names.
struct Resolver<'a> {
    index: &'a ObjectIndex,
    table: &'a PathTable,
    /// Paths of the objects at the top. A reference may start with a prefix the file doesn't
    /// hold, so its path is also tried from each part that names a top-level object. `None`:
    /// too many to remember, so every part is tried.
    roots: Option<HashSet<String>>,
}

impl Resolver<'_> {
    /// True if `value` can be a path (it has the text between class and id, such as `=`).
    fn looks_like_path(&self, value: &str) -> bool {
        self.index
            .rules
            .class_id_split()
            .is_none_or(|lit| value.contains(lit))
    }

    fn resolve(&self, value: &str, s: &mut Scratch) -> io::Result<Option<u32>> {
        let parts: Vec<String> = value
            .split(self.index.rules.separator())
            .map(|p| self.normalise(p.trim()))
            .collect();
        if parts.iter().any(String::is_empty) {
            return Ok(None);
        }
        for k in 0..parts.len() {
            if k > 0
                && let Some(roots) = &self.roots
                && !roots.contains(&parts[k])
            {
                continue;
            }
            let mut state = SEED;
            for p in &parts[k..] {
                state = step(state, p.as_bytes());
            }
            self.table
                .lookup(finish(state), &mut s.table, &mut s.hits)?;
            if let Some(&i) = s.hits.first() {
                return Ok(Some(i));
            }
        }
        Ok(None)
    }

    /// A part as the index names it: references may keep a class prefix the pack strips.
    fn normalise(&self, part: &str) -> String {
        let rules = &self.index.rules;
        if let Some(lit) = rules.class_id_split()
            && let Some((class, id)) = part.split_once(lit)
            && self.index.class_number(class).is_none()
            && let Some(stripped) = rules.without_stripped_prefix(class)
            && self.index.class_number(stripped).is_some()
        {
            return rules.component(stripped, id);
        }
        part.to_string()
    }
}

/// Finds reference elements in the file, in parallel parts, and reports those whose target
/// isn't in the file. Returns them and how many references were looked up.
fn scan_references(
    index: &ObjectIndex,
    resolver: &Resolver,
    file: &File,
    len: u64,
    limit: usize,
    progress: &Progress,
    cancel: &AtomicBool,
) -> io::Result<(Tally, u64)> {
    progress.start(Phase::References, len);
    let parts = len.div_ceil(PART);
    let next = AtomicU64::new(0);
    let looked_up = AtomicU64::new(0);
    let merged: Mutex<Tally> = Mutex::default();
    let error: Mutex<Option<io::Error>> = Mutex::default();
    std::thread::scope(|scope| {
        for _ in 0..threads() {
            scope.spawn(|| {
                let mut local = Tally::default();
                let mut names: HashMap<Vec<u8>, bool> = HashMap::new();
                let mut buf = vec![0u8; PART as usize + TAIL];
                let mut s = Scratch::default();
                let mut count = 0u64;
                let result = (|| -> io::Result<()> {
                    loop {
                        let part = next.fetch_add(1, Ordering::Relaxed);
                        if part >= parts || cancel.load(Ordering::Relaxed) {
                            return Ok(());
                        }
                        let start = part * PART;
                        let n = read_full_at(file, &mut buf, start)?;
                        let data = &buf[..n];
                        let mut failed = None;
                        references_in(
                            data,
                            (PART as usize).min(n),
                            |name| {
                                *names.entry(name.to_vec()).or_insert_with(|| {
                                    index.rules.is_reference(&String::from_utf8_lossy(name))
                                })
                            },
                            |at, name, text| {
                                if failed.is_some() {
                                    return;
                                }
                                let value =
                                    String::from_utf8_lossy(&unescape(text)).trim().to_string();
                                if value.is_empty() || !resolver.looks_like_path(&value) {
                                    return;
                                }
                                count += 1;
                                match resolver.resolve(&value, &mut s) {
                                    Ok(Some(_)) => {}
                                    Ok(None) => local.add(
                                        Violation {
                                            offset: start + at as u64,
                                            object: None,
                                            path: None,
                                            message: format!(
                                                "{} names {}",
                                                String::from_utf8_lossy(name),
                                                quoted(&value)
                                            ),
                                        },
                                        limit,
                                    ),
                                    Err(e) => failed = Some(e),
                                }
                            },
                        );
                        if let Some(e) = failed {
                            return Err(e);
                        }
                        progress
                            .done
                            .fetch_add(PART.min(len - start), Ordering::Relaxed);
                    }
                })();
                if let Err(e) = result {
                    error.lock().unwrap().get_or_insert(e);
                }
                looked_up.fetch_add(count, Ordering::Relaxed);
                merged.lock().unwrap().merge(local, limit);
            });
        }
    });
    if let Some(e) = error.into_inner().unwrap() {
        return Err(e);
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
    }
    Ok((merged.into_inner().unwrap(), looked_up.into_inner()))
}

/// Calls `found(offset of '<', local name, text)` for each element in `data` that starts
/// before `limit`, holds only text, and has a name `is_ref` accepts. Comments and CDATA are
/// skipped; a part that starts inside one may report a stray reference.
fn references_in(
    data: &[u8],
    limit: usize,
    mut is_ref: impl FnMut(&[u8]) -> bool,
    mut found: impl FnMut(usize, &[u8], &[u8]),
) {
    let mut i = 0;
    while i < limit {
        let Some(p) = memchr::memchr(b'<', &data[i..limit]) else {
            break;
        };
        let lt = i + p;
        let rest = &data[lt + 1..];
        match rest.first() {
            None => break,
            Some(b'!') => {
                let skip = if rest.starts_with(b"!--") {
                    find(rest, b"-->").map(|e| e + 3)
                } else if rest.starts_with(b"![CDATA[") {
                    find(rest, b"]]>").map(|e| e + 3)
                } else {
                    Some(1)
                };
                match skip {
                    Some(e) => i = lt + 1 + e,
                    None => break,
                }
                continue;
            }
            Some(b'/' | b'?') => {
                i = lt + 1;
                continue;
            }
            _ => {}
        }
        let name_len = rest
            .iter()
            .position(|&b| b == b'>' || b == b'/' || b.is_ascii_whitespace())
            .unwrap_or(rest.len());
        let name = local(&rest[..name_len]);
        if name.is_empty() || !is_ref(name) {
            i = lt + 1;
            continue;
        }
        let Some(gt) = memchr::memchr(b'>', &rest[name_len..]) else {
            break;
        };
        let gt = lt + 1 + name_len + gt;
        if data[gt - 1] == b'/' {
            i = gt + 1;
            continue;
        }
        let Some(next) = memchr::memchr(b'<', &data[gt + 1..]) else {
            break;
        };
        let text_end = gt + 1 + next;
        if data.get(text_end + 1) == Some(&b'/') {
            found(lt, name, &data[gt + 1..text_end]);
        }
        i = text_end;
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    memchr::memmem::find(hay, needle)
}

fn local(name: &[u8]) -> &[u8] {
    match memchr::memrchr(b':', name) {
        Some(i) => &name[i + 1..],
        None => name,
    }
}

// ---------------------------------------------------------------------------------------------
// The path table

const SEED: u64 = 0xcbf2_9ce4_8422_2325;
const FAN_BITS: u32 = 16;
const FAN: usize = 1 << FAN_BITS;
const ENTRY: usize = 12;
const HEADER: u64 = ((FAN + 1) * 8) as u64;

/// Adds a path component to the hash of the path above it (FNV-1a, with a separator byte).
fn step(state: u64, component: &[u8]) -> u64 {
    let mut h = state;
    for &b in component.iter().chain(std::iter::once(&0x1e)) {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    h
}

/// Mixes a path hash so that its top bits spread evenly over the table.
fn finish(h: u64) -> u64 {
    let mut z = h;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

fn with_ext(base: &Path, ext: &str) -> PathBuf {
    let mut s = base.as_os_str().to_owned();
    s.push(".");
    s.push(ext);
    PathBuf::from(s)
}

/// Every object's path hash and number, sorted by hash: a header of 2^16 + 1 entry counts
/// (where each top-16-bit range starts), then 12-byte entries.
pub struct PathTable {
    file: File,
    fan: Vec<u64>,
}

impl PathTable {
    /// Opens the table kept with `index`, or builds it (one pass over the records, then a
    /// sort in 256 parts on disk).
    pub fn open_or_build(
        index: &ObjectIndex,
        progress: &Progress,
        cancel: &AtomicBool,
    ) -> io::Result<PathTable> {
        let path = with_ext(index.base(), "paths");
        if let Ok(table) = Self::open(&path, index.len()) {
            return Ok(table);
        }
        build_table(index, &path, progress, cancel)?;
        Self::open(&path, index.len())
    }

    fn open(path: &Path, count: u32) -> io::Result<PathTable> {
        let file = File::open(path)?;
        let mut head = vec![0u8; HEADER as usize];
        if read_full_at(&file, &mut head, 0)? < head.len() {
            return Err(io::Error::other("path table is damaged"));
        }
        let fan: Vec<u64> = head
            .as_chunks::<8>()
            .0
            .iter()
            .map(|c| u64::from_le_bytes(*c))
            .collect();
        if fan[FAN] != u64::from(count)
            || file.metadata()?.len() != HEADER + u64::from(count) * ENTRY as u64
        {
            return Err(io::Error::other("path table is damaged"));
        }
        Ok(PathTable { file, fan })
    }

    /// The objects whose path hash (after `finish`) is `hash`, into `out`.
    fn lookup(&self, hash: u64, buf: &mut Vec<u8>, out: &mut Vec<u32>) -> io::Result<()> {
        out.clear();
        let b = (hash >> (64 - FAN_BITS)) as usize;
        let (from, to) = (self.fan[b], self.fan[b + 1]);
        if from == to {
            return Ok(());
        }
        let n = (to - from) as usize;
        buf.resize(n * ENTRY, 0);
        if read_full_at(&self.file, buf, HEADER + from * ENTRY as u64)? < buf.len() {
            return Err(io::Error::other("path table is damaged"));
        }
        let key = |i: usize| u64::from_le_bytes(buf[i * ENTRY..i * ENTRY + 8].try_into().unwrap());
        let (mut lo, mut hi) = (0, n);
        while lo < hi {
            let mid = (lo + hi) / 2;
            if key(mid) < hash {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        while lo < n && key(lo) == hash {
            let at = lo * ENTRY + 8;
            out.push(u32::from_le_bytes(buf[at..at + 4].try_into().unwrap()));
            lo += 1;
        }
        Ok(())
    }

    /// Calls `f` with each group of objects whose paths have the same hash, in object order.
    fn duplicates(&self, cancel: &AtomicBool, mut f: impl FnMut(&[u32])) -> io::Result<()> {
        let mut file = self.file.try_clone()?;
        file.seek(SeekFrom::Start(HEADER))?;
        let mut r = BufReader::with_capacity(1 << 20, file);
        let mut group: Vec<u32> = Vec::new();
        let mut prev = None;
        let mut e = [0u8; ENTRY];
        for i in 0..self.fan[FAN] {
            if i % (1 << 20) == 0 && cancel.load(Ordering::Relaxed) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
            }
            r.read_exact(&mut e)?;
            let h = u64::from_le_bytes(e[..8].try_into().unwrap());
            let object = u32::from_le_bytes(e[8..].try_into().unwrap());
            if prev != Some(h) {
                if group.len() > 1 {
                    f(&group);
                }
                group.clear();
                prev = Some(h);
            }
            group.push(object);
        }
        if group.len() > 1 {
            f(&group);
        }
        Ok(())
    }
}

fn build_table(
    index: &ObjectIndex,
    path: &Path,
    progress: &Progress,
    cancel: &AtomicBool,
) -> io::Result<()> {
    let parts_dir = with_ext(path, "parts");
    let _ = std::fs::remove_dir_all(&parts_dir);
    std::fs::create_dir_all(&parts_dir)?;
    let part_path = |i: usize| parts_dir.join(format!("{i:02x}"));
    let result = (|| -> io::Result<()> {
        progress.start(Phase::Paths, u64::from(index.len()));
        // Hash every path into 256 parts by the top byte.
        let mut parts = (0..256)
            .map(|i| File::create(part_path(i)).map(|f| BufWriter::with_capacity(64 << 10, f)))
            .collect::<io::Result<Vec<_>>>()?;
        let mut states: Vec<u64> = Vec::with_capacity(64);
        let mut failed = None;
        index.scan(cancel, |o, id| {
            let component = index
                .rules
                .component(index.class_name(o), &String::from_utf8_lossy(id));
            let d = (o.depth as usize).min(states.len());
            let state = step(
                if d == 0 { SEED } else { states[d - 1] },
                component.as_bytes(),
            );
            states.truncate(d);
            states.push(state);
            let h = finish(state);
            let mut e = [0u8; ENTRY];
            e[..8].copy_from_slice(&h.to_le_bytes());
            e[8..].copy_from_slice(&o.index.to_le_bytes());
            if let Err(err) = parts[(h >> 56) as usize].write_all(&e) {
                failed = Some(err);
                return false;
            }
            if o.index % 65_536 == 0 {
                progress.done.store(u64::from(o.index), Ordering::Relaxed);
            }
            true
        })?;
        if let Some(err) = failed {
            return Err(err);
        }
        for p in &mut parts {
            p.flush()?;
        }
        drop(parts);
        // Sort each part, in order, into the table.
        let tmp = with_ext(path, "tmp");
        let mut out = BufWriter::with_capacity(1 << 20, File::create(&tmp)?);
        out.write_all(&vec![0u8; HEADER as usize])?;
        let mut counts = vec![0u64; FAN];
        for i in 0..256 {
            if cancel.load(Ordering::Relaxed) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
            }
            let bytes = std::fs::read(part_path(i))?;
            let mut entries: Vec<(u64, u32)> = bytes
                .as_chunks::<ENTRY>()
                .0
                .iter()
                .map(|e| {
                    (
                        u64::from_le_bytes(e[..8].try_into().unwrap()),
                        u32::from_le_bytes(e[8..].try_into().unwrap()),
                    )
                })
                .collect();
            entries.sort_unstable();
            for (h, object) in entries {
                counts[(h >> (64 - FAN_BITS)) as usize] += 1;
                out.write_all(&h.to_le_bytes())?;
                out.write_all(&object.to_le_bytes())?;
            }
            std::fs::remove_file(part_path(i))?;
        }
        let file = out.into_inner().map_err(|e| e.into_error())?;
        let mut fan = Vec::with_capacity(HEADER as usize);
        let mut sum = 0u64;
        for c in counts {
            fan.extend_from_slice(&sum.to_le_bytes());
            sum += c;
        }
        fan.extend_from_slice(&sum.to_le_bytes());
        platform::write_at(&file, &fan, 0)?;
        file.sync_data().ok();
        std::fs::rename(&tmp, path)
    })();
    let _ = std::fs::remove_dir_all(&parts_dir);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::objects::{self, Progress as BuildProgress, Rules};
    use crate::pack::{ReferenceRule, XmlRules};

    const XML: &str = r#"<?xml version="1.0"?>
<inventory>
  <Region id="R1">
    <Site id="S1">
      <Controller id="1">
        <Cell id="C1"><attributes><bandwidth>20</bandwidth><carrierRef>Region=R1,Site=S1,Carrier=1</carrierRef></attributes></Cell>
        <Cell id="C2"><attributes><bandwidth>30</bandwidth><carrierRef>Region=R1,Site=S1,Carrier=9</carrierRef></attributes></Cell>
      </Controller>
      <Cell id="C3"><attributes><bandwidth>abc</bandwidth></attributes></Cell>
      <Carrier id="1"><attributes><reservedBy>DC=x,Region=R1,Site=S1,Controller=1,Cell=C1</reservedBy></attributes></Carrier>
      <Carrier id="2"><attributes><reservedBy>Region=R1,Site=S1,Controller=1,Cell=C2</reservedBy></attributes></Carrier>
      <Carrier id="2"/>
      <!-- <carrierRef>Region=R1,Site=S1,Carrier=7</carrierRef> -->
    </Site>
  </Region>
  <Broken id="x"><a></b></Broken>
</inventory>
"#;

    fn rule(id: &str, class: &str) -> CheckRule {
        CheckRule {
            id: id.into(),
            class: vec![class.into()],
            ..Default::default()
        }
    }

    #[test]
    fn built_in_and_pack_checks() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("inventory.xml");
        std::fs::write(&file, XML).unwrap();
        let xml = XmlRules {
            references: vec![ReferenceRule {
                elements: vec!["*Ref".into(), "reservedBy".into()],
            }],
            ..Default::default()
        };
        let rules = Rules::new(&xml);
        let cancel = AtomicBool::new(false);
        let index = objects::open_or_build(
            &dir.path().join("cache"),
            &file,
            &rules,
            &BuildProgress::default(),
            &cancel,
        )
        .unwrap();
        let checks = vec![
            CheckRule {
                parent: vec!["Controller".into()],
                ..rule("cell-parent", "Cell")
            },
            CheckRule {
                required: vec!["bandwidth".into(), "carrierRef".into()],
                ..rule("cell-required", "Cell")
            },
            CheckRule {
                attribute: Some("bandwidth".into()),
                values: vec!["20".into(), "40".into()],
                ..rule("bandwidth-values", "Cell")
            },
            CheckRule {
                attribute: Some("bandwidth".into()),
                range: Some([10.0, 25.0]),
                ..rule("bandwidth-range", "Cell")
            },
            CheckRule {
                attribute: Some("id".into()),
                pattern: Some("C[0-9]+".into()),
                ..rule("cell-id", "Cell")
            },
            CheckRule {
                attribute: Some("reservedBy".into()),
                refers_back: Some("carrierRef".into()),
                ..rule("carrier-cell", "Carrier")
            },
            rule("nothing", "Antenna"),
            CheckRule {
                attribute: Some("power".into()),
                range: Some([0.0, 60.0]),
                ..rule("misnamed", "Cell")
            },
        ];
        let checks: Vec<CheckRule> = checks
            .into_iter()
            .map(|c| {
                if c.id == "nothing" {
                    CheckRule {
                        required: vec!["x".into()],
                        ..c
                    }
                } else {
                    c
                }
            })
            .collect();
        let report = run(
            &index,
            &file,
            &checks,
            &Options::default(),
            &Progress::default(),
            &cancel,
        )
        .unwrap();
        let get = |id: &str| report.results.iter().find(|r| r.id == id).unwrap();
        let messages = |id: &str| -> Vec<String> {
            get(id).examples.iter().map(|v| v.message.clone()).collect()
        };

        assert_eq!(get("xml-errors").count, 2, "{:?}", messages("xml-errors"));
        assert!(messages("xml-errors")[0].contains("</b> has no matching start tag"));
        assert_eq!(get("duplicate-paths").count, 1);
        assert_eq!(
            get("duplicate-paths").examples[0].path.as_deref(),
            Some("Region=R1,Site=S1,Carrier=2")
        );
        // Carrier=9 is missing; the prefixed reservedBy still resolves; the comment is skipped.
        assert_eq!(report.references, 4);
        assert_eq!(
            messages("missing-references"),
            ["carrierRef names \"Region=R1,Site=S1,Carrier=9\""]
        );
        assert_eq!(
            get("missing-references").examples[0].path.as_deref(),
            Some("Region=R1,Site=S1,Controller=1,Cell=C2")
        );
        assert_eq!(messages("cell-parent"), ["Under Site"]);
        assert_eq!(messages("cell-required"), ["No carrierRef"]);
        assert_eq!(
            messages("bandwidth-values"),
            ["bandwidth is \"30\"", "bandwidth is \"abc\""]
        );
        assert_eq!(
            messages("bandwidth-range"),
            ["bandwidth is 30", "bandwidth is \"abc\", not a number"]
        );
        assert_eq!(get("cell-id").count, 0);
        assert_eq!(
            messages("carrier-cell"),
            [
                "reservedBy names \"Region=R1,Site=S1,Controller=1,Cell=C2\", whose carrierRef names \"Region=R1,Site=S1,Carrier=9\""
            ]
        );
        assert!(report.notes[0].contains("no objects of class Antenna"));
        // No cell has `power`: the check ran but checked nothing, and says so.
        assert_eq!(get("misnamed").count, 0);
        assert!(
            report.notes[1].starts_with("misnamed: none of the 3 objects it applies to has power"),
            "{:?}",
            report.notes
        );

        // The table is kept with the index and used again.
        assert!(with_ext(index.base(), "paths").exists());
        let again = run(
            &index,
            &file,
            &checks,
            &Options::default(),
            &Progress::default(),
            &cancel,
        )
        .unwrap();
        assert_eq!(again.results.len(), report.results.len());
    }
}
