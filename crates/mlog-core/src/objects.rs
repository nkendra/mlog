//! The XML object index (`docs/architecture.md`, section 5.4): every object in an XML file,
//! with where it starts and ends, its parent, class and id, so mlog can show the path of the
//! object at the cursor, find objects by path, and follow references.
//!
//! Which elements are objects, and how they are named, comes from a pack's `[xml]` rules
//! ([`crate::pack::XmlRules`]), or a generic default.
//!
//! **Size.** Exports can hold tens of millions of objects, so the index lives on disk, in
//! mlog's cache folder, and is read through a block cache like the file itself:
//!
//! - `<key>.rec`: one 24-byte record per object, in document order (start offset order).
//! - `<key>.ids`: the ids, one after another.
//! - `<key>.meta`: counts, class names and what the index was built from. Written last, so a
//!   `.meta` means the index is complete.
//!
//! **Building** is one pass with a small tag scanner written for the job: it reads start and
//! end tags, the attributes of start tags, and only the text that names a class. Comments,
//! CDATA, processing instructions and DOCTYPE are skipped. It checks that end tags match start
//! tags, and records the first problems it finds (`Meta::xml_errors`); after a mismatched end
//! tag it recovers the way a lenient parser would.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Instant, SystemTime};

use serde::{Deserialize, Serialize};

use crate::pack::{OverrideSource, XmlRules, name_matches};
use crate::platform;
use crate::source::Source;

/// Version of the on-disk format. A change makes old indexes be rebuilt.
const FORMAT: u32 = 2;
/// XML errors kept in `Meta`; more are only counted.
const MAX_XML_ERRORS: usize = 100;
const RECORD: usize = 24;
const NONE: u32 = u32::MAX;
const MAX_U40: u64 = (1 << 40) - 1;
/// Read size while building.
const CHUNK: usize = 4 << 20;
/// Records kept in memory before writing, while building.
const PENDING_RECORDS: usize = 64 * 1024;
/// Longest class text taken from an override element.
const MAX_CLASS_TEXT: usize = 256;
const CACHE_BYTES: usize = 32 << 20;

// ---------------------------------------------------------------------------------------------
// Rules

/// The pack's XML rules, prepared for the scanner.
#[derive(Clone, Debug)]
pub struct Rules {
    pub xml: XmlRules,
    match_attrs: Vec<Vec<u8>>,
    id_attrs: Vec<Vec<u8>>,
    /// Local names of elements that are objects whatever their attributes.
    elements: Vec<Vec<u8>>,
    overrides: Vec<Override>,
}

#[derive(Clone, Debug)]
struct Override {
    element: Vec<u8>,
    path: Vec<Vec<u8>>,
    strip_prefix: Option<String>,
}

impl Rules {
    pub fn new(xml: &XmlRules) -> Rules {
        let bytes = |v: &[String]| v.iter().map(|s| s.as_bytes().to_vec()).collect::<Vec<_>>();
        let match_attrs = bytes(&xml.objects.matches.has_attribute);
        let id_attrs = if xml.objects.id.name.is_empty() {
            match_attrs.clone()
        } else {
            bytes(&xml.objects.id.name)
        };
        let overrides = xml
            .objects
            .class_overrides
            .iter()
            .filter(|o| o.class.from == OverrideSource::ChildText)
            .map(|o| Override {
                element: o.element.as_bytes().to_vec(),
                path: o
                    .class
                    .path
                    .split('/')
                    .filter(|p| !p.is_empty())
                    .map(|p| p.as_bytes().to_vec())
                    .collect(),
                strip_prefix: o.class.strip_prefix.clone(),
            })
            .filter(|o| !o.path.is_empty())
            .collect();
        Rules {
            xml: xml.clone(),
            match_attrs,
            id_attrs,
            elements: bytes(&xml.objects.matches.element),
            overrides,
        }
    }

    /// A fingerprint of the rules, part of the index's cache key.
    fn fingerprint(&self) -> u64 {
        fnv(format!("{:?}", self.xml).as_bytes())
    }

    /// True if an element with this local name holds a reference.
    pub fn is_reference(&self, local_name: &str) -> bool {
        self.xml
            .references
            .iter()
            .any(|r| r.elements.iter().any(|p| name_matches(p, local_name)))
    }

    pub fn separator(&self) -> &str {
        &self.xml.path.separator
    }

    /// One path component: the format with `{class}` and `{id}` filled in.
    pub fn component(&self, class: &str, id: &str) -> String {
        self.xml
            .path
            .format
            .replace("{class}", class)
            .replace("{id}", id)
    }

    /// `class` without a prefix that a class override strips, if it has one. References often
    /// keep the prefix (`vsDataFoo=1` for the class shown as `Foo`), so matching accepts both.
    pub(crate) fn without_stripped_prefix<'a>(&self, class: &'a str) -> Option<&'a str> {
        self.overrides.iter().find_map(|o| {
            let rest = class.strip_prefix(o.strip_prefix.as_deref()?)?;
            (!rest.is_empty()).then_some(rest)
        })
    }

    /// If the format is `{class}<literal>{id}`, the literal, so a component can be matched as
    /// class and id separately.
    pub(crate) fn class_id_split(&self) -> Option<&str> {
        let f = &self.xml.path.format;
        let rest = f.strip_prefix("{class}")?;
        let lit = rest.strip_suffix("{id}")?;
        (!lit.is_empty() && !lit.contains('{')).then_some(lit)
    }
}

pub(crate) fn fnv(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

// ---------------------------------------------------------------------------------------------
// Records

/// One object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Object {
    pub index: u32,
    /// Offset of the `<` of its start tag.
    pub start: u64,
    /// Offset just past the `>` of its end tag; 0 if it never closed.
    pub end: u64,
    pub parent: Option<u32>,
    pub class: u16,
    /// Objects above it (0 at the top), up to 255.
    pub depth: u8,
    id_off: u64,
    id_len: u16,
}

impl Object {
    fn decode(index: u32, b: &[u8]) -> Object {
        let u40 = |o: usize| {
            let mut v = [0u8; 8];
            v[..5].copy_from_slice(&b[o..o + 5]);
            u64::from_le_bytes(v)
        };
        let parent = u32::from_le_bytes(b[17..21].try_into().unwrap());
        Object {
            index,
            start: u40(0),
            end: u40(5),
            id_off: u40(10),
            id_len: u16::from_le_bytes([b[15], b[16]]),
            parent: (parent != NONE).then_some(parent),
            class: u16::from_le_bytes([b[21], b[22]]),
            depth: b[23],
        }
    }

    fn encode(&self, b: &mut [u8]) {
        b[0..5].copy_from_slice(&self.start.min(MAX_U40).to_le_bytes()[..5]);
        b[5..10].copy_from_slice(&self.end.min(MAX_U40).to_le_bytes()[..5]);
        b[10..15].copy_from_slice(&self.id_off.min(MAX_U40).to_le_bytes()[..5]);
        b[15..17].copy_from_slice(&self.id_len.to_le_bytes());
        b[17..21].copy_from_slice(&self.parent.unwrap_or(NONE).to_le_bytes());
        b[21..23].copy_from_slice(&self.class.to_le_bytes());
        b[23] = self.depth;
    }

    /// True if `offset` is inside the object.
    pub fn contains(&self, offset: u64) -> bool {
        offset >= self.start && (self.end == 0 || offset < self.end)
    }
}

/// What an index was built from, and its counts. Saved as `<key>.meta`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Meta {
    pub format: u32,
    pub source: PathBuf,
    pub source_len: u64,
    pub source_modified_ns: u128,
    pub rules: u64,
    pub objects: u64,
    pub classes: Vec<String>,
    pub build_seconds: f64,
    /// XML errors found while building, how many, and the first of them.
    #[serde(default)]
    pub xml_error_count: u64,
    #[serde(default)]
    pub xml_errors: Vec<XmlError>,
}

/// A problem with the XML: an end tag that doesn't match, or an element never closed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct XmlError {
    /// Where: the `<` of the tag concerned.
    pub offset: u64,
    pub message: String,
}

// ---------------------------------------------------------------------------------------------
// Building

/// Progress of a build, shared with the thread doing it.
#[derive(Debug, Default)]
pub struct Progress {
    pub bytes: AtomicU64,
    pub objects: AtomicU64,
}

/// Where an index for `source` built with `rules` lives: (`<dir>/<path hash>-<state hash>`).
pub fn index_base(cache_dir: &Path, source: &Path, rules: &Rules) -> io::Result<PathBuf> {
    let meta = std::fs::metadata(source)?;
    let path = std::fs::canonicalize(source).unwrap_or_else(|_| source.to_path_buf());
    let path_hash = fnv(path.to_string_lossy().as_bytes());
    let state = format!(
        "{}|{}|{}|{FORMAT}",
        meta.len(),
        modified_ns(&meta),
        rules.fingerprint()
    );
    Ok(cache_dir.join(format!("{path_hash:016x}-{:016x}", fnv(state.as_bytes()))))
}

fn modified_ns(meta: &std::fs::Metadata) -> u128 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos())
}

fn with_ext(base: &Path, ext: &str) -> PathBuf {
    let mut s = base.as_os_str().to_owned();
    s.push(".");
    s.push(ext);
    PathBuf::from(s)
}

/// Opens the index for `source` from the cache, or builds it there. Other indexes of the same
/// file (from before it changed) are deleted.
pub fn open_or_build(
    cache_dir: &Path,
    source: &Path,
    rules: &Rules,
    progress: &Progress,
    cancel: &AtomicBool,
) -> io::Result<ObjectIndex> {
    let base = index_base(cache_dir, source, rules)?;
    if let Ok(index) = ObjectIndex::open(&base, rules) {
        return Ok(index);
    }
    std::fs::create_dir_all(cache_dir)?;
    remove_stale(&base);
    build(source, rules, &base, progress, cancel)?;
    ObjectIndex::open(&base, rules)
}

/// Deletes other indexes of the same file: same path hash, different state.
fn remove_stale(base: &Path) {
    let (Some(dir), Some(name)) = (base.parent(), base.file_name()) else {
        return;
    };
    let name = name.to_string_lossy();
    let Some((path_hash, _)) = name.split_once('-') else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let n = entry.file_name().to_string_lossy().into_owned();
        if n.starts_with(&format!("{path_hash}-")) && !n.starts_with(name.as_ref()) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Builds the index of `source` into `<base>.rec`, `.ids` and `.meta`.
pub fn build(
    source: &Path,
    rules: &Rules,
    base: &Path,
    progress: &Progress,
    cancel: &AtomicBool,
) -> io::Result<Meta> {
    let started = Instant::now();
    let file_meta = std::fs::metadata(source)?;
    let mut input = File::open(source)?;
    let rec_path = with_ext(base, "rec");
    let ids_path = with_ext(base, "ids");
    let meta_path = with_ext(base, "meta");
    let _ = std::fs::remove_file(&meta_path);
    let rec = File::create(&rec_path)?;
    let ids = BufWriter::with_capacity(1 << 20, File::create(&ids_path)?);
    let mut b = Builder {
        rules,
        rec,
        pending: Vec::with_capacity(PENDING_RECORDS * RECORD),
        flushed: 0,
        ids,
        ids_len: 0,
        count: 0,
        classes: Vec::new(),
        class_ids: HashMap::new(),
        stack: Vec::with_capacity(64),
        positions: vec![(NONE, Vec::new())],
        capture: Vec::new(),
        capturing: false,
        xml_errors: Vec::new(),
        xml_error_count: 0,
    };
    let result = b.scan(&mut input, progress, cancel);
    let result = result.and_then(|()| b.finish());
    if let Err(err) = result {
        let _ = std::fs::remove_file(&rec_path);
        let _ = std::fs::remove_file(&ids_path);
        return Err(err);
    }
    let meta = Meta {
        format: FORMAT,
        source: source.to_path_buf(),
        source_len: file_meta.len(),
        source_modified_ns: modified_ns(&file_meta),
        rules: rules.fingerprint(),
        objects: u64::from(b.count),
        classes: b.classes.clone(),
        build_seconds: started.elapsed().as_secs_f64(),
        xml_error_count: b.xml_error_count,
        xml_errors: std::mem::take(&mut b.xml_errors),
    };
    let text = toml::to_string(&meta).map_err(io::Error::other)?;
    let tmp = with_ext(base, "meta.tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, &meta_path)?;
    Ok(meta)
}

/// One open element.
#[derive(Clone, Copy)]
struct Frame {
    /// Hash of its local name, to match its end tag.
    name: u64,
    /// Offset of its start tag.
    start: u64,
    /// The object this element starts, or NONE.
    obj: u32,
    /// The nearest object at or above this element, or NONE.
    owner: u32,
    owner_depth: u8,
    /// An object whose class comes from text below it, and how far down its override path
    /// this element is.
    ov_obj: u32,
    ov_rule: u16,
    ov_depth: u8,
}

struct Builder<'a> {
    rules: &'a Rules,
    rec: File,
    /// Records from `flushed` on, not yet written.
    pending: Vec<u8>,
    flushed: u32,
    ids: BufWriter<File>,
    ids_len: u64,
    count: u32,
    classes: Vec<String>,
    class_ids: HashMap<Vec<u8>, u16>,
    stack: Vec<Frame>,
    /// With `element` rules: for each open object, innermost last (after the file's top level
    /// as `NONE`), the last position given to an object of each class directly below it.
    positions: Vec<(u32, Vec<(u16, u32)>)>,
    capture: Vec<u8>,
    capturing: bool,
    xml_errors: Vec<XmlError>,
    xml_error_count: u64,
}

/// What the scanner found at a `<`.
enum Tag {
    /// Not complete in the buffer.
    Incomplete,
    /// Skipped (comment, PI, CDATA, DOCTYPE); the next position.
    Skip(usize),
    End(usize),
    Start(usize),
}

impl Builder<'_> {
    fn scan(
        &mut self,
        input: &mut File,
        progress: &Progress,
        cancel: &AtomicBool,
    ) -> io::Result<()> {
        let mut buf = vec![0u8; CHUNK];
        let mut filled = 0; // bytes in buf
        let mut base = 0u64; // file offset of buf[0]
        let mut pos = 0; // next byte to look at
        let mut eof = false;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
            }
            // Keep what's left, and fill the rest of the buffer.
            if pos > 0 {
                buf.copy_within(pos..filled, 0);
                filled -= pos;
                base += pos as u64;
                pos = 0;
            }
            if filled == buf.len() {
                // A single construct fills the buffer: make room.
                buf.resize(buf.len() * 2, 0);
            }
            if !eof {
                let n = read_full(input, &mut buf[filled..])?;
                eof = n == 0;
                filled += n;
            }
            if base == 0 && buf[..filled].starts_with(&[0xEF, 0xBB, 0xBF]) {
                pos = 3;
            }
            progress
                .bytes
                .store(base + filled as u64, Ordering::Relaxed);
            progress
                .objects
                .store(u64::from(self.count), Ordering::Relaxed);
            let data = &buf[..filled];
            loop {
                let Some(lt) = memchr::memchr(b'<', &data[pos..]).map(|i| pos + i) else {
                    if self.capturing {
                        self.add_text(&data[pos..filled]);
                    }
                    pos = filled;
                    break;
                };
                if self.capturing && lt > pos {
                    self.add_text(&data[pos..lt]);
                }
                match self.tag(data, lt, base)? {
                    Tag::Incomplete => {
                        pos = lt;
                        break;
                    }
                    Tag::Skip(next) | Tag::End(next) | Tag::Start(next) => pos = next,
                }
            }
            if eof {
                break;
            }
        }
        // Elements still open at the end: report the outermost.
        if let Some(outer) = self.stack.first() {
            let n = self.stack.len();
            self.xml_error(
                outer.start,
                if n == 1 {
                    "This element is never closed".to_string()
                } else {
                    format!("This element and {} inside it are never closed", n - 1)
                },
            );
        }
        Ok(())
    }

    fn xml_error(&mut self, offset: u64, message: String) {
        self.xml_error_count += 1;
        if self.xml_errors.len() < MAX_XML_ERRORS {
            self.xml_errors.push(XmlError { offset, message });
        }
    }

    /// Handles the markup starting at `data[lt] == b'<'`.
    fn tag(&mut self, data: &[u8], lt: usize, base: u64) -> io::Result<Tag> {
        let rest = &data[lt..];
        let Some(&c) = rest.get(1) else {
            return Ok(Tag::Incomplete);
        };
        match c {
            b'/' => {
                let Some(gt) = memchr::memchr(b'>', &rest[2..]) else {
                    return Ok(Tag::Incomplete);
                };
                let next = lt + 2 + gt + 1;
                let name = trim(&rest[2..2 + gt]);
                self.end_element(local(name), base + lt as u64, base + next as u64)?;
                Ok(Tag::End(next))
            }
            b'?' => Ok(find(rest, b"?>").map_or(Tag::Incomplete, |e| Tag::Skip(lt + e + 2))),
            b'!' => {
                if rest.len() < 4 {
                    return Ok(Tag::Incomplete);
                }
                if rest.starts_with(b"<!--") {
                    Ok(find(&rest[4..], b"-->")
                        .map_or(Tag::Incomplete, |e| Tag::Skip(lt + 4 + e + 3)))
                } else if rest.starts_with(b"<![CDATA[")
                    || (rest.len() < 9 && b"<![CDATA[".starts_with(rest))
                {
                    if rest.len() < 9 {
                        return Ok(Tag::Incomplete);
                    }
                    Ok(find(&rest[9..], b"]]>")
                        .map_or(Tag::Incomplete, |e| Tag::Skip(lt + 9 + e + 3)))
                } else {
                    // DOCTYPE or another declaration, maybe with an internal subset.
                    Ok(skip_declaration(rest).map_or(Tag::Incomplete, |e| Tag::Skip(lt + e)))
                }
            }
            _ => {
                let Some(end) = tag_end(rest) else {
                    return Ok(Tag::Incomplete);
                };
                let inner = &rest[1..end];
                let self_closing = inner.last() == Some(&b'/');
                let inner = if self_closing {
                    &inner[..inner.len() - 1]
                } else {
                    inner
                };
                let name_end = inner
                    .iter()
                    .position(|b| b.is_ascii_whitespace())
                    .unwrap_or(inner.len());
                let name = local(&inner[..name_end]);
                let attrs = &inner[name_end..];
                let next = lt + end + 1;
                self.start_element(
                    name,
                    attrs,
                    base + lt as u64,
                    base + next as u64,
                    self_closing,
                )?;
                Ok(Tag::Start(next))
            }
        }
    }

    fn start_element(
        &mut self,
        name: &[u8],
        attrs: &[u8],
        start: u64,
        tag_end: u64,
        self_closing: bool,
    ) -> io::Result<()> {
        let parent = self.stack.last().copied();
        let mut frame = Frame {
            name: fnv(name),
            start,
            obj: NONE,
            owner: parent.map_or(NONE, |p| p.owner),
            owner_depth: parent.map_or(0, |p| p.owner_depth),
            ov_obj: NONE,
            ov_rule: 0,
            ov_depth: 0,
        };
        // Following an override path from an object above?
        if let Some(p) = parent
            && p.ov_obj != NONE
        {
            let path = &self.rules.overrides[p.ov_rule as usize].path;
            if (p.ov_depth as usize) < path.len() && path[p.ov_depth as usize] == name {
                frame.ov_obj = p.ov_obj;
                frame.ov_rule = p.ov_rule;
                frame.ov_depth = p.ov_depth + 1;
            }
        }
        // An object? One with an id attribute, or a named element.
        let id = if attrs.is_empty() {
            None
        } else {
            object_id(attrs, &self.rules.match_attrs, &self.rules.id_attrs)
        };
        let named = id.is_none() && self.rules.elements.iter().any(|e| e == name);
        if id.is_some() || named {
            let index = self.count;
            let depth = if frame.owner == NONE {
                0
            } else {
                frame.owner_depth.saturating_add(1)
            };
            let class = self.intern(name);
            let id = match id {
                Some(id) => unescape(&id),
                None => self.position(class).to_string().into_bytes(),
            };
            let id_len = id.len().min(u16::MAX as usize);
            self.ids.write_all(&id[..id_len])?;
            let object = Object {
                index,
                start,
                end: if self_closing { tag_end } else { 0 },
                parent: (frame.owner != NONE).then_some(frame.owner),
                class,
                depth,
                id_off: self.ids_len,
                id_len: id_len as u16,
            };
            self.ids_len += id_len as u64;
            let mut bytes = [0u8; RECORD];
            object.encode(&mut bytes);
            self.pending.extend_from_slice(&bytes);
            self.count = self
                .count
                .checked_add(1)
                .filter(|&c| c != NONE)
                .ok_or_else(|| io::Error::other("too many objects"))?;
            if self.pending.len() >= PENDING_RECORDS * RECORD {
                self.flush_pending()?;
            }
            frame.obj = index;
            frame.owner = index;
            frame.owner_depth = depth;
            if !self.rules.elements.is_empty() && !self_closing {
                self.positions.push((index, Vec::new()));
            }
            if let Some(r) = self.rules.overrides.iter().position(|o| o.element == name) {
                frame.ov_obj = index;
                frame.ov_rule = r as u16;
                frame.ov_depth = 0;
            }
        }
        if self_closing {
            return Ok(());
        }
        let capture = frame.ov_obj != NONE
            && frame.ov_depth as usize == self.rules.overrides[frame.ov_rule as usize].path.len();
        if capture {
            self.capturing = true;
            self.capture.clear();
        }
        self.stack.push(frame);
        Ok(())
    }

    fn end_element(&mut self, name: &[u8], tag_start: u64, end: u64) -> io::Result<()> {
        let hash = fnv(name);
        match self.stack.iter().rposition(|f| f.name == hash) {
            Some(pos) if pos + 1 == self.stack.len() => {}
            Some(pos) => {
                // Elements inside the one this closes were never closed: close them here.
                let unclosed = self.stack.len() - pos - 1;
                self.xml_error(
                    tag_start,
                    format!(
                        "</{}> closes an element with {unclosed} still open inside it",
                        String::from_utf8_lossy(name)
                    ),
                );
                for _ in 0..unclosed {
                    self.close_top(end)?;
                }
            }
            None => {
                let message = format!(
                    "</{}> has no matching start tag",
                    String::from_utf8_lossy(name)
                );
                self.xml_error(tag_start, message);
                return Ok(());
            }
        }
        self.close_top(end)
    }

    /// Closes the innermost open element, which ends at `end`.
    fn close_top(&mut self, end: u64) -> io::Result<()> {
        let Some(frame) = self.stack.pop() else {
            return Ok(());
        };
        if self.capturing
            && frame.ov_obj != NONE
            && frame.ov_depth as usize == self.rules.overrides[frame.ov_rule as usize].path.len()
        {
            self.capturing = false;
            let text = unescape(trim(&self.capture));
            let mut text: &[u8] = &text;
            if let Some(prefix) = &self.rules.overrides[frame.ov_rule as usize].strip_prefix
                && text.len() > prefix.len()
            {
                text = text.strip_prefix(prefix.as_bytes()).unwrap_or(text);
            }
            if !text.is_empty() {
                let class = self.intern(text);
                self.patch(frame.ov_obj, 21, &class.to_le_bytes())?;
            }
        }
        if frame.obj != NONE {
            self.patch(frame.obj, 5, &end.min(MAX_U40).to_le_bytes()[..5])?;
            if self.positions.last().is_some_and(|(o, _)| *o == frame.obj) {
                self.positions.pop();
            }
        }
        Ok(())
    }

    /// The next position for an object of `class` in the innermost open object.
    fn position(&mut self, class: u16) -> u32 {
        let counts = &mut self.positions.last_mut().expect("the top level").1;
        match counts.iter_mut().find(|(c, _)| *c == class) {
            Some((_, n)) => {
                *n += 1;
                *n
            }
            None => {
                counts.push((class, 1));
                1
            }
        }
    }

    fn add_text(&mut self, text: &[u8]) {
        let room = MAX_CLASS_TEXT.saturating_sub(self.capture.len());
        self.capture
            .extend_from_slice(&text[..text.len().min(room)]);
    }

    fn intern(&mut self, name: &[u8]) -> u16 {
        if let Some(&id) = self.class_ids.get(name) {
            return id;
        }
        if self.classes.len() >= u16::MAX as usize {
            return u16::MAX; // shown as "?"
        }
        let id = self.classes.len() as u16;
        self.classes
            .push(String::from_utf8_lossy(name).into_owned());
        self.class_ids.insert(name.to_vec(), id);
        id
    }

    /// Overwrites part of a record already added.
    fn patch(&mut self, index: u32, at: usize, bytes: &[u8]) -> io::Result<()> {
        if index >= self.flushed {
            let o = (index - self.flushed) as usize * RECORD + at;
            self.pending[o..o + bytes.len()].copy_from_slice(bytes);
            Ok(())
        } else {
            platform::write_at(
                &self.rec,
                bytes,
                u64::from(index) * RECORD as u64 + at as u64,
            )
        }
    }

    fn flush_pending(&mut self) -> io::Result<()> {
        platform::write_at(
            &self.rec,
            &self.pending,
            u64::from(self.flushed) * RECORD as u64,
        )?;
        self.flushed += (self.pending.len() / RECORD) as u32;
        self.pending.clear();
        Ok(())
    }

    fn finish(&mut self) -> io::Result<()> {
        self.flush_pending()?;
        self.ids.flush()?;
        self.rec.sync_data().ok();
        Ok(())
    }
}

fn read_full(input: &mut File, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match input.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    memchr::memmem::find(hay, needle)
}

/// The index of the `>` that ends a start tag, skipping `>` inside quoted values.
fn tag_end(rest: &[u8]) -> Option<usize> {
    let gt = memchr::memchr(b'>', rest)?;
    // Fast path: no quotes before the first `>`.
    if memchr::memchr2(b'"', b'\'', &rest[..gt]).is_none() {
        return Some(gt);
    }
    let mut quote = 0u8;
    for (i, &b) in rest.iter().enumerate().skip(1) {
        match (quote, b) {
            (0, b'"' | b'\'') => quote = b,
            (0, b'>') => return Some(i),
            (q, b) if q == b => quote = 0,
            _ => {}
        }
    }
    None
}

/// Past the end of `<!...>`, allowing a `[...]` internal subset.
fn skip_declaration(rest: &[u8]) -> Option<usize> {
    let mut depth = 0i32;
    for (i, &b) in rest.iter().enumerate() {
        match b {
            b'[' => depth += 1,
            b']' => depth -= 1,
            b'>' if depth <= 0 => return Some(i + 1),
            _ => {}
        }
    }
    None
}

/// The name without its namespace prefix.
fn local(name: &[u8]) -> &[u8] {
    match memchr::memrchr(b':', name) {
        Some(i) => &name[i + 1..],
        None => name,
    }
}

/// Rules for an XML file with no pack: elements with an `id` or `name` attribute are objects.
/// When none of the elements in `sample` (the start of the file) has one, the element that
/// repeats nearest the top, such as each `<event>` of a log or `<row>` of an export, is an
/// object too, named by its position, so the file still has records for a table.
pub fn generic_rules(sample: &[u8]) -> XmlRules {
    let mut rules = XmlRules::default();
    if let Some(element) = repeated_element(sample, &rules.objects.matches.has_attribute) {
        rules.objects.matches.element = vec![element];
    }
    rules
}

/// [`generic_rules`] for the file at `path`, from its first 256 KiB.
pub fn generic_rules_for(path: &Path) -> io::Result<XmlRules> {
    let mut sample = vec![0u8; 256 << 10];
    let mut file = File::open(path)?;
    let n = read_full(&mut file, &mut sample)?;
    sample.truncate(n);
    Ok(generic_rules(&sample))
}

/// The local name of the element that repeats at the shallowest depth of `sample`, if no
/// element there has one of `id_attrs`.
fn repeated_element(sample: &[u8], id_attrs: &[String]) -> Option<String> {
    // Start tags per (depth, local name).
    let mut counts: HashMap<(usize, &[u8]), u32> = HashMap::new();
    let mut depth = 0usize;
    let mut i = 0;
    while let Some(lt) = memchr::memchr(b'<', &sample[i..]) {
        let at = i + lt;
        let rest = &sample[at..];
        if rest.starts_with(b"<!--") {
            let Some(e) = find(&rest[4..], b"-->") else {
                break;
            };
            i = at + 4 + e + 3;
            continue;
        }
        if rest.starts_with(b"<![CDATA[") {
            let Some(e) = find(&rest[9..], b"]]>") else {
                break;
            };
            i = at + 9 + e + 3;
            continue;
        }
        if rest.starts_with(b"<?") || rest.starts_with(b"<!") {
            i = at + 2;
            continue;
        }
        let Some(end) = tag_end(rest) else { break };
        let inner = &rest[1..end];
        i = at + end + 1;
        if inner.first() == Some(&b'/') {
            depth = depth.saturating_sub(1);
            continue;
        }
        let self_closing = inner.last() == Some(&b'/');
        let inner = if self_closing {
            &inner[..inner.len() - 1]
        } else {
            inner
        };
        let name_end = inner
            .iter()
            .position(|b| b.is_ascii_whitespace())
            .unwrap_or(inner.len());
        let name = local(&inner[..name_end]);
        if name.is_empty() {
            continue;
        }
        if Attributes(&inner[name_end..])
            .any(|(n, _)| id_attrs.iter().any(|a| a.as_bytes() == local(n)))
        {
            return None;
        }
        *counts.entry((depth, name)).or_default() += 1;
        if !self_closing {
            depth += 1;
        }
    }
    let shallowest = counts
        .iter()
        .filter(|(_, n)| **n >= 2)
        .map(|((d, _), _)| *d)
        .min()?;
    counts
        .iter()
        .filter(|((d, _), _)| *d == shallowest)
        .max_by(|a, b| a.1.cmp(b.1).then_with(|| b.0.1.cmp(a.0.1)))
        .map(|((_, name), _)| String::from_utf8_lossy(name).into_owned())
}

/// If the attributes include one of `match_attrs`, the value of the first of `id_attrs`
/// present (or of the matching attribute).
fn object_id(attrs: &[u8], match_attrs: &[Vec<u8>], id_attrs: &[Vec<u8>]) -> Option<Vec<u8>> {
    let mut matched = false;
    let mut best: Option<(usize, &[u8])> = None;
    let mut first_match: Option<&[u8]> = None;
    for (name, value) in Attributes(attrs) {
        let name = local(name);
        if match_attrs.iter().any(|m| m == name) {
            matched = true;
            first_match.get_or_insert(value);
        }
        if let Some(rank) = id_attrs.iter().position(|m| m == name)
            && best.is_none_or(|(r, _)| rank < r)
        {
            best = Some((rank, value));
        }
    }
    if !matched {
        return None;
    }
    Some(
        best.map(|(_, v)| v)
            .or(first_match)
            .unwrap_or_default()
            .to_vec(),
    )
}

/// Iterates `name="value"` pairs.
struct Attributes<'a>(&'a [u8]);

impl<'a> Iterator for Attributes<'a> {
    type Item = (&'a [u8], &'a [u8]);

    fn next(&mut self) -> Option<Self::Item> {
        let s = self.0;
        let start = s.iter().position(|b| !b.is_ascii_whitespace())?;
        let eq = start + memchr::memchr(b'=', &s[start..])?;
        let name = trim(&s[start..eq]);
        let after = eq + 1 + s[eq + 1..].iter().position(|b| !b.is_ascii_whitespace())?;
        let quote = s[after];
        if quote != b'"' && quote != b'\'' {
            self.0 = &[];
            return None;
        }
        let close = after + 1 + memchr::memchr(quote, &s[after + 1..])?;
        self.0 = &s[close + 1..];
        Some((name, &s[after + 1..close]))
    }
}

fn trim(s: &[u8]) -> &[u8] {
    let start = s
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(s.len());
    let end = s
        .iter()
        .rposition(|b| !b.is_ascii_whitespace())
        .map_or(start, |i| i + 1);
    &s[start..end]
}

/// Replaces the five predefined entities and numeric character references.
pub fn unescape(s: &[u8]) -> Vec<u8> {
    if !s.contains(&b'&') {
        return s.to_vec();
    }
    let text = String::from_utf8_lossy(s);
    let mut out = String::with_capacity(text.len());
    let mut rest = text.as_ref();
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        let Some(semi) = rest[..rest.len().min(12)].find(';') else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let entity = &rest[1..semi];
        let ch = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => entity
                .strip_prefix("#x")
                .and_then(|h| u32::from_str_radix(h, 16).ok())
                .or_else(|| entity.strip_prefix('#').and_then(|d| d.parse().ok()))
                .and_then(char::from_u32),
        };
        match ch {
            Some(c) => {
                out.push(c);
                rest = &rest[semi + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out.into_bytes()
}

// ---------------------------------------------------------------------------------------------
// Reading

/// An index on disk, ready for lookups. Cheap to share between threads.
pub struct ObjectIndex {
    rec: Source,
    ids: Source,
    rec_path: PathBuf,
    base: PathBuf,
    pub meta: Meta,
    pub rules: Rules,
    count: u32,
}

impl ObjectIndex {
    /// Opens a complete index at `base`, if it was built from these rules in this format.
    pub fn open(base: &Path, rules: &Rules) -> io::Result<ObjectIndex> {
        let meta_text = std::fs::read_to_string(with_ext(base, "meta"))?;
        let meta: Meta = toml::from_str(&meta_text).map_err(io::Error::other)?;
        if meta.format != FORMAT || meta.rules != rules.fingerprint() {
            return Err(io::Error::other("index is out of date"));
        }
        let rec_path = with_ext(base, "rec");
        let rec = Source::open_with_cache(&rec_path, CACHE_BYTES)?;
        if rec.len()? != meta.objects * RECORD as u64 {
            return Err(io::Error::other("index is damaged"));
        }
        Ok(ObjectIndex {
            rec,
            ids: Source::open_with_cache(&with_ext(base, "ids"), CACHE_BYTES / 4)?,
            rec_path,
            base: base.to_path_buf(),
            count: meta.objects as u32,
            meta,
            rules: rules.clone(),
        })
    }

    pub fn len(&self) -> u32 {
        self.count
    }

    /// The cache path the index's files are named from; other files kept with the index
    /// (`<base>.<ext>`) are deleted with it.
    pub fn base(&self) -> &Path {
        &self.base
    }

    /// Calls `f` with every object and its id, in document order, until it returns false.
    /// Reads the records and ids in one sequential pass, without the block cache.
    pub fn scan(
        &self,
        cancel: &AtomicBool,
        f: impl FnMut(&Object, &[u8]) -> bool,
    ) -> io::Result<()> {
        self.scan_from(0, cancel, f)
    }

    /// Like `scan`, from object number `from`.
    pub fn scan_from(
        &self,
        from: u32,
        cancel: &AtomicBool,
        mut f: impl FnMut(&Object, &[u8]) -> bool,
    ) -> io::Result<()> {
        let mut records = RecordReader::new(&self.rec_path, self.count)?;
        let mut ids = BufReader::with_capacity(1 << 20, File::open(with_ext(&self.base, "ids"))?);
        let mut id = Vec::new();
        let mut at = 0u64;
        for i in from..self.count {
            if i % 65_536 == 0 && cancel.load(Ordering::Relaxed) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
            }
            let o = records.read(i)?;
            if o.id_off != at {
                ids.seek_relative(o.id_off as i64 - at as i64)?;
            }
            id.resize(o.id_len as usize, 0);
            ids.read_exact(&mut id)?;
            at = o.id_off + u64::from(o.id_len);
            if !f(&o, &id) {
                break;
            }
        }
        Ok(())
    }

    /// Calls `f` with every object from number `from`, in document order, until it returns
    /// false. Reads only the records (not the ids), sequentially.
    pub fn scan_records(
        &self,
        from: u32,
        cancel: &AtomicBool,
        mut f: impl FnMut(&Object) -> bool,
    ) -> io::Result<()> {
        let mut records = RecordReader::new(&self.rec_path, self.count)?;
        for i in from..self.count {
            if i % 65_536 == 0 && cancel.load(Ordering::Relaxed) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
            }
            if !f(&records.read(i)?) {
                break;
            }
        }
        Ok(())
    }

    /// Where the object's own content ends: at its first child object, or its end.
    pub fn own_end(&self, object: &Object) -> io::Result<u64> {
        if object.index + 1 < self.count {
            let next = self.get(object.index + 1)?;
            if next.parent == Some(object.index) {
                return Ok(next.start);
            }
        }
        Ok(object.end)
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Bytes on disk.
    pub fn disk_bytes(&self) -> u64 {
        self.rec.len().unwrap_or(0) + self.ids.len().unwrap_or(0)
    }

    pub fn get(&self, index: u32) -> io::Result<Object> {
        let mut b = [0u8; RECORD];
        let n = self.rec.read_at(u64::from(index) * RECORD as u64, &mut b)?;
        if n < RECORD {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "no such object",
            ));
        }
        Ok(Object::decode(index, &b))
    }

    pub fn class_name(&self, object: &Object) -> &str {
        self.meta
            .classes
            .get(object.class as usize)
            .map_or("?", String::as_str)
    }

    pub fn id(&self, object: &Object) -> io::Result<String> {
        let mut b = vec![0u8; object.id_len as usize];
        let n = self.ids.read_at(object.id_off, &mut b)?;
        b.truncate(n);
        Ok(String::from_utf8_lossy(&b).into_owned())
    }

    /// The object's path component, such as `Site=SITE0001`.
    pub fn component(&self, object: &Object) -> io::Result<String> {
        Ok(self
            .rules
            .component(self.class_name(object), &self.id(object)?))
    }

    /// The object and its ancestors, from the top down.
    pub fn ancestry(&self, index: u32) -> io::Result<Vec<Object>> {
        let mut chain = vec![self.get(index)?];
        while let Some(parent) = chain.last().and_then(|o| o.parent) {
            if chain.len() > 512 {
                break; // damaged index
            }
            chain.push(self.get(parent)?);
        }
        chain.reverse();
        Ok(chain)
    }

    /// The object's full path, such as `Region=R1,Site=SITE0001`.
    pub fn path(&self, index: u32) -> io::Result<String> {
        let parts = self
            .ancestry(index)?
            .iter()
            .map(|o| self.component(o))
            .collect::<io::Result<Vec<_>>>()?;
        Ok(parts.join(self.rules.separator()))
    }

    /// The first object that starts at or after `offset` (`len()` if none).
    pub fn first_at_or_after(&self, offset: u64) -> io::Result<u32> {
        let (mut lo, mut hi) = (0u32, self.count);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.get(mid)?.start < offset {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        Ok(lo)
    }

    /// The innermost object containing `offset`.
    pub fn at_offset(&self, offset: u64) -> io::Result<Option<Object>> {
        let after = self.first_at_or_after(offset.saturating_add(1))?;
        if after == 0 {
            return Ok(None);
        }
        let mut object = self.get(after - 1)?;
        loop {
            if object.contains(offset) {
                return Ok(Some(object));
            }
            match object.parent {
                Some(p) => object = self.get(p)?,
                None => return Ok(None),
            }
        }
    }

    /// The index of the first object after `object` and everything inside it.
    pub fn after_subtree(&self, object: &Object) -> io::Result<u32> {
        if object.end == 0 {
            return Ok(self.count);
        }
        self.first_at_or_after(object.end)
    }

    /// Objects directly inside `object`, up to `limit`.
    pub fn children(&self, object: &Object, limit: usize) -> io::Result<Vec<Object>> {
        let mut out = Vec::new();
        let mut i = object.index + 1;
        while i < self.count && out.len() < limit {
            let child = self.get(i)?;
            if child.parent != Some(object.index) {
                break;
            }
            out.push(child);
            i = self.after_subtree(&child)?;
        }
        Ok(out)
    }

    /// Finds objects whose path matches `query`. Calls `found` for each, in document order,
    /// until it returns false. Returns how many objects were looked at.
    pub fn search(
        &self,
        query: &PathQuery,
        cancel: &AtomicBool,
        progress: &AtomicU64,
        mut found: impl FnMut(u32) -> bool,
    ) -> io::Result<u64> {
        let n = query.components.len();
        if n == 0 || n > 63 {
            return Ok(0);
        }
        let comps: Vec<Compiled> = query
            .components
            .iter()
            .map(|c| Compiled::new(c, self, query.ignore_case))
            .collect();
        let closure = |mut s: u64| {
            for (k, comp) in comps.iter().enumerate() {
                if s & (1 << k) != 0 && matches!(comp, Compiled::Any) {
                    s |= 1 << (k + 1);
                }
            }
            s
        };
        let start_states = closure(1);
        let accept = 1u64 << n;

        let mut reader = RecordReader::new(&self.rec_path, self.count)?;
        let mut stack: Vec<(u32, u64)> = Vec::with_capacity(64); // (object, states)
        let mut looked = 0u64;
        let mut i = 0u32;
        while i < self.count {
            if looked.is_multiple_of(65_536) {
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                progress.store(u64::from(i), Ordering::Relaxed);
            }
            looked += 1;
            let object = reader.read(i)?;
            while let Some(&(top, _)) = stack.last() {
                if Some(top) == object.parent {
                    break;
                }
                stack.pop();
            }
            let parent_states = stack.last().map_or(start_states, |&(_, s)| s);
            let mut next = 0u64;
            let mut id: Option<String> = None;
            for (k, comp) in comps.iter().enumerate() {
                if parent_states & (1 << k) == 0 {
                    continue;
                }
                let ok = match comp {
                    Compiled::Any => {
                        next |= 1 << k;
                        continue;
                    }
                    Compiled::Match { class_ok, test } => {
                        if !class_ok
                            .get(object.class as usize)
                            .copied()
                            .unwrap_or(false)
                        {
                            false
                        } else {
                            let id = match &id {
                                Some(id) => id,
                                None => id.insert(self.id(&object)?),
                            };
                            test.matches(self, &object, id)
                        }
                    }
                };
                if ok {
                    next |= 1 << (k + 1);
                }
            }
            let next = closure(next);
            if next & accept != 0 && !found(i) {
                break;
            }
            // Only states that can still match something deeper matter.
            let live = next & !accept;
            if live == 0 {
                i = self.after_subtree(&object)?;
                continue;
            }
            stack.push((i, live));
            i += 1;
        }
        progress.store(u64::from(self.count), Ordering::Relaxed);
        Ok(looked)
    }

    /// A regex for references to an object: its path, ending at the end of a value (not
    /// continuing into a child's path), with any class prefix a class override strips made
    /// optional.
    pub fn reference_regex(&self, index: u32) -> io::Result<String> {
        let mut parts = Vec::new();
        for o in self.ancestry(index)? {
            let class = self.class_name(&o).to_string();
            let id = self.id(&o)?;
            let prefixes: Vec<&str> = self
                .rules
                .overrides
                .iter()
                .filter_map(|r| r.strip_prefix.as_deref())
                .filter(|p| !class.starts_with(p))
                .collect();
            let component = regex::escape(&self.rules.component(&class, &id));
            parts.push(if prefixes.is_empty() {
                component
            } else {
                let alternatives: Vec<String> = prefixes.iter().map(|p| regex::escape(p)).collect();
                format!("(?:{})?{component}", alternatives.join("|"))
            });
        }
        Ok(format!(
            "{}(?:[<\"'\\s]|$)",
            parts.join(&regex::escape(self.rules.separator()))
        ))
    }

    /// How many objects each class has, by class number (one pass over the records).
    pub fn class_counts(&self, cancel: &AtomicBool) -> io::Result<Vec<u64>> {
        let mut counts = vec![0u64; self.meta.classes.len()];
        let mut reader = RecordReader::new(&self.rec_path, self.count)?;
        for i in 0..self.count {
            if i % 65_536 == 0 && cancel.load(Ordering::Relaxed) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
            }
            let o = reader.read(i)?;
            if let Some(c) = counts.get_mut(o.class as usize) {
                *c += 1;
            }
        }
        Ok(counts)
    }

    /// The number of a class, by name.
    pub fn class_number(&self, name: &str) -> Option<u16> {
        self.meta
            .classes
            .iter()
            .position(|c| c == name)
            .map(|i| i as u16)
    }

    /// Objects of class `class`, in document order: up to `limit` of them, evenly spread if
    /// there are more, given how many there are (`total`, from `class_counts`).
    pub fn sample_class(&self, class: u16, total: u64, limit: usize) -> io::Result<Vec<Object>> {
        let step = (total / limit.max(1) as u64).max(1);
        let mut out = Vec::new();
        let mut seen = 0u64;
        let mut reader = RecordReader::new(&self.rec_path, self.count)?;
        for i in 0..self.count {
            let o = reader.read(i)?;
            if o.class != class {
                continue;
            }
            if seen.is_multiple_of(step) && out.len() < limit {
                out.push(o);
            }
            seen += 1;
        }
        Ok(out)
    }

    /// The object whose path is exactly `path`.
    pub fn find_path(&self, path: &str) -> io::Result<Option<u32>> {
        let query = PathQuery::exact(path, self.rules.separator());
        let mut hit = None;
        self.search(&query, &AtomicBool::new(false), &AtomicU64::new(0), |i| {
            hit = Some(i);
            false
        })?;
        Ok(hit)
    }
}

/// Reads records in order, with large reads, without filling the block cache.
struct RecordReader {
    file: BufReader<File>,
    next: u32,
    count: u32,
}

impl RecordReader {
    fn new(path: &Path, count: u32) -> io::Result<Self> {
        Ok(RecordReader {
            file: BufReader::with_capacity(1 << 20, File::open(path)?),
            next: 0,
            count,
        })
    }

    fn read(&mut self, index: u32) -> io::Result<Object> {
        if index >= self.count {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "no such object",
            ));
        }
        if index != self.next {
            let delta = i64::from(index) - i64::from(self.next);
            self.file.seek_relative(delta * RECORD as i64)?;
        }
        let mut b = [0u8; RECORD];
        self.file.read_exact(&mut b)?;
        self.next = index + 1;
        Ok(Object::decode(index, &b))
    }
}

// ---------------------------------------------------------------------------------------------
// Path queries

/// A pattern over object paths. Components are separated by the path separator. In a
/// component, `*` matches any text and `?` one character; a component that is just `**`
/// matches any number of components. Unless anchored, a pattern matches the end of a path:
/// `Cell=*` finds every cell.
#[derive(Clone, Debug)]
pub struct PathQuery {
    components: Vec<Comp>,
    pub ignore_case: bool,
}

#[derive(Clone, Debug)]
enum Comp {
    Any,
    Literal(String),
    Glob(Glob),
}

impl PathQuery {
    pub fn new(pattern: &str, separator: &str, anchored: bool, ignore_case: bool) -> PathQuery {
        let mut components: Vec<Comp> = Vec::new();
        if !anchored {
            components.push(Comp::Any);
        }
        for part in pattern
            .split(separator)
            .map(str::trim)
            .filter(|p| !p.is_empty())
        {
            if part == "**" {
                if !matches!(components.last(), Some(Comp::Any)) {
                    components.push(Comp::Any);
                }
            } else if part.contains(['*', '?']) {
                components.push(Comp::Glob(Glob::new(part)));
            } else {
                components.push(Comp::Literal(part.to_string()));
            }
        }
        if components.iter().all(|c| matches!(c, Comp::Any)) {
            components.clear();
        }
        PathQuery {
            components,
            ignore_case,
        }
    }

    /// A path, matched exactly.
    pub fn exact(path: &str, separator: &str) -> PathQuery {
        PathQuery {
            components: path
                .split(separator)
                .map(|p| Comp::Literal(p.trim().to_string()))
                .collect(),
            ignore_case: false,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.components.is_empty()
    }
}

/// A component prepared for one index: which classes can match, and how to test the rest.
enum Compiled {
    Any,
    Match { class_ok: Vec<bool>, test: Test },
}

enum Test {
    /// The id alone (the class was decided by `class_ok`).
    Id(Pattern),
    /// The whole formatted component, for formats that aren't `{class}<literal>{id}`.
    Whole(Pattern),
}

impl Compiled {
    fn new(comp: &Comp, index: &ObjectIndex, ignore_case: bool) -> Compiled {
        let classes = &index.meta.classes;
        let (text, glob) = match comp {
            Comp::Any => return Compiled::Any,
            Comp::Literal(t) => (t.as_str(), false),
            Comp::Glob(g) => (g.text.as_str(), true),
        };
        let pattern = |t: &str| Pattern::new(t, glob, ignore_case);
        match index
            .rules
            .class_id_split()
            .and_then(|sep| text.split_once(sep))
        {
            Some((class, id)) => {
                let alias = index.rules.without_stripped_prefix(class).map(pattern);
                let class = pattern(class);
                Compiled::Match {
                    class_ok: classes
                        .iter()
                        .map(|c| class.matches(c) || alias.as_ref().is_some_and(|a| a.matches(c)))
                        .collect(),
                    test: Test::Id(pattern(id)),
                }
            }
            None => Compiled::Match {
                class_ok: vec![true; classes.len()],
                test: Test::Whole(pattern(text)),
            },
        }
    }
}

impl Test {
    fn matches(&self, index: &ObjectIndex, object: &Object, id: &str) -> bool {
        match self {
            Test::Id(p) => p.matches(id),
            Test::Whole(p) => p.matches(&index.rules.component(index.class_name(object), id)),
        }
    }
}

/// Literal text or a `*`/`?` glob, maybe ignoring case.
struct Pattern {
    text: String,
    glob: bool,
    ignore_case: bool,
}

impl Pattern {
    fn new(text: &str, glob: bool, ignore_case: bool) -> Pattern {
        Pattern {
            text: if ignore_case {
                text.to_lowercase()
            } else {
                text.to_string()
            },
            glob: glob && text.contains(['*', '?']),
            ignore_case,
        }
    }

    fn matches(&self, text: &str) -> bool {
        if self.glob && self.text == "*" {
            return true;
        }
        let lowered;
        let text = if self.ignore_case {
            lowered = text.to_lowercase();
            &lowered
        } else {
            text
        };
        if self.glob {
            glob(&self.text, text)
        } else {
            self.text == text
        }
    }
}

/// A `*` and `?` pattern, as written.
#[derive(Clone, Debug)]
struct Glob {
    text: String,
}

impl Glob {
    fn new(text: &str) -> Glob {
        Glob {
            text: text.to_string(),
        }
    }
}

/// `*` matches any run of characters, `?` exactly one.
fn glob(pattern: &str, text: &str) -> bool {
    if pattern.is_ascii() && text.is_ascii() {
        return glob_units(pattern.as_bytes(), text.as_bytes());
    }
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    glob_units(&p, &t)
}

trait Unit: PartialEq + Copy {
    fn is(self, c: char) -> bool;
}

impl Unit for u8 {
    fn is(self, c: char) -> bool {
        char::from(self) == c
    }
}

impl Unit for char {
    fn is(self, c: char) -> bool {
        self == c
    }
}

fn glob_units<T: Unit>(p: &[T], t: &[T]) -> bool {
    let (mut pi, mut ti) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if pi < p.len() && (p[pi].is('?') || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi].is('*') {
            star = Some((pi, ti));
            pi += 1;
        } else if let Some((sp, st)) = star {
            pi = sp + 1;
            ti = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi].is('*') {
        pi += 1;
    }
    pi == p.len()
}

// ---------------------------------------------------------------------------------------------
// Background building

/// An index being opened or built on a background thread.
pub struct IndexJob {
    pub progress: Arc<Progress>,
    cancel: Arc<AtomicBool>,
    result: Arc<std::sync::Mutex<Option<io::Result<Arc<ObjectIndex>>>>>,
    pub source_len: u64,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl IndexJob {
    pub fn start(
        cache_dir: PathBuf,
        source: PathBuf,
        rules: Rules,
        notifier: crate::document::Notifier,
    ) -> IndexJob {
        let progress = Arc::new(Progress::default());
        let cancel = Arc::new(AtomicBool::new(false));
        let result = Arc::new(std::sync::Mutex::new(None));
        let source_len = std::fs::metadata(&source).map_or(0, |m| m.len());
        let (p, c, r) = (progress.clone(), cancel.clone(), result.clone());
        let thread = std::thread::Builder::new()
            .name("mlog-objects".into())
            .spawn(move || {
                let n = notifier.clone();
                let ticker_stop = Arc::new(AtomicBool::new(false));
                let ts = ticker_stop.clone();
                // Wake the UI now and then, for the progress bar.
                let ticker = std::thread::spawn(move || {
                    while !ts.load(Ordering::Relaxed) {
                        std::thread::sleep(std::time::Duration::from_millis(250));
                        n();
                    }
                });
                let out = open_or_build(&cache_dir, &source, &rules, &p, &c).map(Arc::new);
                *r.lock().unwrap() = Some(out);
                ticker_stop.store(true, Ordering::Relaxed);
                let _ = ticker.join();
                notifier();
            })
            .ok();
        IndexJob {
            progress,
            cancel,
            result,
            source_len,
            thread,
        }
    }

    /// The finished index, or the error, once.
    pub fn take(&self) -> Option<io::Result<Arc<ObjectIndex>>> {
        self.result.lock().unwrap().take()
    }

    /// Bytes read so far, of `source_len`.
    pub fn bytes_done(&self) -> u64 {
        self.progress.bytes.load(Ordering::Relaxed)
    }
}

impl Drop for IndexJob {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pack::{ClassOverride, OverrideClass, ReferenceRule};

    fn inventory_rules() -> Rules {
        let mut xml = XmlRules::default();
        xml.objects.matches.has_attribute = vec!["id".into()];
        xml.objects.class_overrides = vec![ClassOverride {
            element: "Container".into(),
            class: OverrideClass {
                from: OverrideSource::ChildText,
                path: "type".into(),
                strip_prefix: None,
            },
        }];
        xml.references = vec![ReferenceRule {
            elements: vec!["*Ref".into(), "reservedBy".into()],
        }];
        Rules::new(&xml)
    }

    const DOC: &str = r#"<?xml version="1.0"?>
<!DOCTYPE inventory [ <!ENTITY x "y"> ]>
<!-- a <comment> with <Region id="fake"> -->
<inventory xmlns="urn:example">
  <Region id="R1">
    <Site id="S&amp;1" note='a > b'>
      <Container id="1">
        <type>Controller</type>
        <Container id="C1"><type><![CDATA[ignored]]>Cell</type><carrierRef>Region=R1,Site=S&amp;1,Carrier=1</carrierRef></Container>
        <Container id="C2"><type>Cell</type></Container>
      </Container>
      <Carrier id="1"/>
      <x:Carrier xmlns:x="urn:x" x:id="2"></x:Carrier>
    </Site>
  </Region>
  <Region id="R2"/>
</inventory>
"#;

    fn build_doc(text: &str, rules: &Rules) -> (tempfile::TempDir, ObjectIndex) {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("doc.xml");
        std::fs::write(&src, text).unwrap();
        let cache = dir.path().join("cache");
        let index = open_or_build(
            &cache,
            &src,
            rules,
            &Progress::default(),
            &AtomicBool::new(false),
        )
        .unwrap();
        (dir, index)
    }

    #[test]
    fn a_stripped_prefix_is_optional_in_queries() {
        let mut xml = XmlRules::default();
        xml.objects.class_overrides = vec![ClassOverride {
            element: "Box".into(),
            class: OverrideClass {
                from: OverrideSource::ChildText,
                path: "attributes/kind".into(),
                strip_prefix: Some("x".into()),
            },
        }];
        let doc = "<root id=\"r\"><Box id=\"1\"><attributes><kind>xLid</kind></attributes>\
                   </Box><x id=\"2\"/></root>";
        let (_dir, index) = build_doc(doc, &Rules::new(&xml));
        assert_eq!(all_paths(&index), ["root=r", "root=r,Lid=1", "root=r,x=2"]);
        assert_eq!(index.find_path("root=r,Lid=1").unwrap(), Some(1));
        assert_eq!(index.find_path("root=r,xLid=1").unwrap(), Some(1));
        // A class that is only the prefix isn't changed.
        assert_eq!(index.find_path("root=r,x=2").unwrap(), Some(2));

        // References to an object, with or without the prefix, but not to its children or to
        // other ids that start the same.
        let refs =
            regex::Regex::new(&format!("(?m){}", index.reference_regex(1).unwrap())).unwrap();
        assert!(refs.is_match("<r>root=r,xLid=1</r>"));
        assert!(refs.is_match("<r>root=r,Lid=1</r>"));
        assert!(refs.is_match("list=\"root=r,Lid=1 root=r,x=2\""));
        assert!(refs.is_match("root=r,Lid=1"));
        assert!(!refs.is_match("<r>root=r,Lid=12</r>"));
        assert!(!refs.is_match("<r>root=r,Lid=1,Sub=2</r>"));
        assert!(!refs.is_match("<r>root=r,yLid=1</r>"));
    }

    fn all_paths(index: &ObjectIndex) -> Vec<String> {
        (0..index.len()).map(|i| index.path(i).unwrap()).collect()
    }

    #[test]
    fn builds_objects_with_classes_and_paths() {
        let rules = inventory_rules();
        let (_dir, index) = build_doc(DOC, &rules);
        assert_eq!(
            all_paths(&index),
            [
                "Region=R1",
                "Region=R1,Site=S&1",
                "Region=R1,Site=S&1,Controller=1",
                "Region=R1,Site=S&1,Controller=1,Cell=C1",
                "Region=R1,Site=S&1,Controller=1,Cell=C2",
                "Region=R1,Site=S&1,Carrier=1",
                "Region=R1,Site=S&1,Carrier=2",
                "Region=R2",
            ]
        );
        // Offsets: each object spans its element.
        for i in 0..index.len() {
            let o = index.get(i).unwrap();
            let text = &DOC[o.start as usize..o.end as usize];
            assert!(text.starts_with('<') && text.ends_with('>'), "{text}");
        }
        let cell = index.get(3).unwrap();
        assert!(DOC[cell.start as usize..].starts_with("<Container id=\"C1\">"));
        assert!(DOC[..cell.end as usize].ends_with("</Container>"));
        assert_eq!(index.get(3).unwrap().depth, 3);

        // The innermost object at an offset.
        let carrier_ref = DOC.find("<carrierRef>").unwrap() as u64;
        assert_eq!(index.at_offset(carrier_ref).unwrap().unwrap().index, 3);
        let before = DOC.find("<inventory").unwrap() as u64;
        assert!(index.at_offset(before).unwrap().is_none());
        let site_end = DOC.find("    </Site>").unwrap() as u64 + 2;
        assert_eq!(index.at_offset(site_end).unwrap().unwrap().index, 1);

        let site = index.get(1).unwrap();
        let children: Vec<u32> = index
            .children(&site, 10)
            .unwrap()
            .iter()
            .map(|o| o.index)
            .collect();
        assert_eq!(children, [2, 5, 6]);
        assert!(rules.is_reference("carrierRef"));
        assert!(!rules.is_reference("type"));
    }

    #[test]
    fn path_queries() {
        let (_dir, index) = build_doc(DOC, &inventory_rules());
        let find = |pattern: &str, anchored: bool| {
            let q = PathQuery::new(pattern, ",", anchored, false);
            let mut hits = Vec::new();
            index
                .search(&q, &AtomicBool::new(false), &AtomicU64::new(0), |i| {
                    hits.push(i);
                    true
                })
                .unwrap();
            hits
        };
        assert_eq!(find("Cell=*", false), [3, 4]);
        assert_eq!(find("Cell=C?", false), [3, 4]);
        assert_eq!(find("Controller=1,Cell=C2", false), [4]);
        assert_eq!(find("Region=R1,**,Cell=C1", true), [3]);
        assert_eq!(find("Region=*", true), [0, 7]);
        assert_eq!(find("Site=*", true), Vec::<u32>::new());
        assert_eq!(find("*=2", false), [6]);
        assert_eq!(find("carrier=*", false), Vec::<u32>::new());
        let q = PathQuery::new("carrier=*", ",", false, true);
        let mut n = 0;
        index
            .search(&q, &AtomicBool::new(false), &AtomicU64::new(0), |_| {
                n += 1;
                true
            })
            .unwrap();
        assert_eq!(n, 2);
        assert_eq!(
            index
                .find_path("Region=R1,Site=S&1,Controller=1,Cell=C1")
                .unwrap(),
            Some(3)
        );
        assert_eq!(
            index.find_path("Region=R1,Site=S&1,Carrier=9").unwrap(),
            None
        );
        assert_eq!(index.find_path("Region=R2").unwrap(), Some(7));
    }

    #[test]
    fn cached_index_is_reused_and_replaced_when_the_file_changes() {
        let rules = inventory_rules();
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("doc.xml");
        let cache = dir.path().join("cache");
        std::fs::write(&src, DOC).unwrap();
        let p = Progress::default();
        let stop = AtomicBool::new(false);
        let first = open_or_build(&cache, &src, &rules, &p, &stop).unwrap();
        assert_eq!(first.len(), 8);
        let files = || std::fs::read_dir(&cache).unwrap().count();
        assert_eq!(files(), 3);
        let again = open_or_build(&cache, &src, &rules, &p, &stop).unwrap();
        assert_eq!(again.meta.build_seconds, first.meta.build_seconds);
        std::fs::write(&src, "<a><b id=\"1\"/></a>").unwrap();
        let changed = open_or_build(&cache, &src, &rules, &p, &stop).unwrap();
        assert_eq!(changed.len(), 1);
        assert_eq!(files(), 3, "the old index is removed");
    }

    #[test]
    fn generic_rules_and_odd_input() {
        let rules = Rules::new(&XmlRules::default());
        let (_d, index) = build_doc(
            "\u{feff}<root><item name=\"a\"><item id=\"b\" name=\"ignored\"/></item><item>none</item>",
            &rules,
        );
        // `name` is an id attribute too, but `id` comes first in the list.
        assert_eq!(all_paths(&index), ["item=a", "item=a,item=b"]);
        assert_eq!(
            index.get(0).unwrap().end,
            "\u{feff}<root><item name=\"a\"><item id=\"b\" name=\"ignored\"/></item>".len() as u64
        );

        // A tag split across reads.
        let mut big = String::from("<r>");
        while big.len() < CHUNK - 5 {
            big.push_str("<x>text</x>\n");
        }
        big.push_str("<obj id=\"edge\" a='1'/></r>");
        let (_d, index) = build_doc(&big, &rules);
        assert_eq!(all_paths(&index), ["obj=edge"]);
    }

    #[test]
    fn repeated_elements_become_records() {
        let log = "<?xml version=\"1.0\"?>\n<log>\n  <!-- <fake id=\"x\"/> -->\n  \
            <event level=\"INFO\" time=\"1\"><message>start</message></event>\n  \
            <event level=\"ERROR\" time=\"2\"><message>disk full</message></event>\n  \
            <batch>\n    <event level=\"INFO\" time=\"3\"/>\n    <event level=\"WARN\" time=\"4\"/>\n  </batch>\n  \
            <event level=\"INFO\" time=\"5\"/>\n</log>\n";
        let xml = generic_rules(log.as_bytes());
        assert_eq!(xml.objects.matches.element, ["event"]);
        let (_d, index) = build_doc(log, &Rules::new(&xml));
        // Named by position; `batch` isn't an object, so its events count at the top level.
        assert_eq!(
            all_paths(&index),
            ["event=1", "event=2", "event=3", "event=4", "event=5"]
        );
        let second = index.get(1).unwrap();
        assert!(log[second.start as usize..].starts_with("<event level=\"ERROR\""));
        assert!(log[..second.end as usize].ends_with("</event>"));

        // Records below a container, and fragments with no root, prefixed names included.
        let rows = "<export><header><made>today</made></header><rows>\
                    <row><a>1</a></row><row><a>2</a></row></rows></export>";
        assert_eq!(
            generic_rules(rows.as_bytes()).objects.matches.element,
            ["row"]
        );
        let fragment = "<l4:event logger=\"x\"/>\n<l4:event logger=\"y\"/>\n<l4:eve";
        assert_eq!(
            generic_rules(fragment.as_bytes()).objects.matches.element,
            ["event"]
        );
        // Ids anywhere in the sample: the usual rules, no records.
        let with_ids = "<r><row/><row/><item id=\"a\"/></r>";
        assert!(
            generic_rules(with_ids.as_bytes())
                .objects
                .matches
                .element
                .is_empty()
        );
        assert!(
            generic_rules(b"<single/>")
                .objects
                .matches
                .element
                .is_empty()
        );

        // With an id-named object around them, positions start again below it.
        let mut xml = XmlRules::default();
        xml.objects.matches.element = vec!["event".into()];
        let nested = "<r><group id=\"g1\"><event/><event id=\"named\"/><event/></group>\
                      <group id=\"g2\"><event/></group><event/></r>";
        let (_d, index) = build_doc(nested, &Rules::new(&xml));
        assert_eq!(
            all_paths(&index),
            [
                "group=g1",
                "group=g1,event=1",
                "group=g1,event=named",
                "group=g1,event=2",
                "group=g2",
                "group=g2,event=1",
                "event=1",
            ]
        );
    }

    #[test]
    fn globs() {
        assert!(glob("a*c", "abbbc"));
        assert!(glob("a?c", "abc"));
        assert!(!glob("a?c", "abbc"));
        assert!(glob("*", ""));
        assert!(glob("*b*", "abc"));
        assert!(!glob("*d*", "abc"));
        assert_eq!(unescape(b"a&amp;b&lt;&#65;&#x42;&bogus;"), b"a&b<AB&bogus;");
    }
}
