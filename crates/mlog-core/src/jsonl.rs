//! JSON Lines structure profiles (`docs/architecture.md`, section 5.5): which key paths the
//! lines' JSON objects have, how often, with which types and values, and which keys are rare,
//! sometimes missing or of mixed types.
//!
//! Every line is read, on several threads. A line is either a JSON object, or text with a JSON
//! object at its end (`2026-01-02 INFO {"user": …}`), which counts as embedded. Each object is
//! walked as it's parsed, without building a tree. Key paths join keys with `.`, and `[]`
//! stands for an array's elements: `items[].price`.
//!
//! Memory is bounded: up to [`MAX_KEYS`] key paths are profiled (more usually means the keys
//! are data, such as ids), and up to [`MAX_VALUES`] different values per key path are counted.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::io;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;

use serde::Serialize;
use serde::de::{self, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};

use crate::document::Snapshot;
use crate::table::{Records, ScanProgress};

/// Key paths profiled; occurrences of others are only counted.
pub const MAX_KEYS: usize = 1000;
/// Different values counted per key path; past this, only that there are more.
pub const MAX_VALUES: usize = 1000;
/// Common values kept per key path.
const TOP: usize = 5;
const NONE: u64 = u64::MAX;

/// A JSON value's type.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum JsonType {
    Object,
    Array,
    String,
    Number,
    Bool,
    Null,
}

const TYPES: [JsonType; 6] = [
    JsonType::Object,
    JsonType::Array,
    JsonType::String,
    JsonType::Number,
    JsonType::Bool,
    JsonType::Null,
];

/// The whole file's profile.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Profile {
    /// Lines read.
    pub lines: u64,
    /// Lines that are a JSON object, or end with one (`embedded`).
    pub objects: u64,
    pub embedded: u64,
    /// Empty lines.
    pub blank: u64,
    /// Other lines: not JSON, or JSON that isn't an object.
    pub not_json: u64,
    /// The first of them, from 0.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_not_json: Option<u64>,
    /// Key paths in text order.
    pub keys: Vec<KeyProfile>,
    /// Values at key paths past the first [`MAX_KEYS`], not profiled.
    pub untracked: u64,
}

/// One key path.
#[derive(Clone, Debug, Serialize)]
pub struct KeyProfile {
    pub path: String,
    /// Lines that have it, and the first one, from 0.
    pub lines: u64,
    pub first_line: u64,
    /// Lines that have the object it's in (all objects, for a top-level key).
    pub parent_lines: u64,
    /// Values of each type, with the first line of each.
    pub types: Vec<TypeCount>,
    /// Over the numbers: where the smallest and largest are (the first of equal ones).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min: Option<NumberAt>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max: Option<NumberAt>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mean: Option<f64>,
    /// Different strings, numbers and booleans, when no more than [`MAX_VALUES`] (left out
    /// when there are none).
    #[serde(skip_serializing_if = "none_or_zero")]
    pub distinct: Option<u64>,
    /// More than [`MAX_VALUES`] different values: `distinct` and `top` are left out.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub many_values: bool,
    /// The most common of them, with counts, when `distinct` is known.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub top: Vec<(String, u64)>,
    /// `rare`, `sometimes missing`, `mixed types`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub flags: Vec<&'static str>,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct TypeCount {
    #[serde(rename = "type")]
    pub kind: JsonType,
    pub count: u64,
    pub first_line: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct NumberAt {
    pub value: f64,
    pub line: u64,
}

/// Profiles every line of `snapshot`'s indexed part.
pub fn profile(
    snapshot: &Snapshot,
    progress: &ScanProgress,
    cancel: &AtomicBool,
) -> io::Result<Profile> {
    let (lines, bytes) = {
        let index = snapshot.index.read().unwrap();
        (index.len(), index.scanned_to())
    };
    let mut records = Records::lines_only(lines);
    records.bytes = bytes;
    let merger = Mutex::new(Merger::default());
    crate::table_query::pass_with(
        snapshot,
        &records,
        0,
        records.len(),
        None,
        progress,
        cancel,
        |_| Part::default(),
        |part, line, text| part.line(line, text),
        |i, part| {
            merger.lock().unwrap().add(i, part);
            None
        },
    )?;
    Ok(merger.into_inner().unwrap().total.finish())
}

/// One part's counts.
#[derive(Default)]
struct Part {
    lines: u64,
    objects: u64,
    embedded: u64,
    blank: u64,
    not_json: u64,
    first_not_json: Option<u64>,
    keys: HashMap<String, KeyTally>,
    untracked: u64,
    path: String,
}

impl Part {
    fn line(&mut self, line: u64, text: &str) {
        self.lines += 1;
        let trimmed = text.trim();
        if trimmed.is_empty() {
            self.blank += 1;
            return;
        }
        if trimmed.starts_with('{') && self.object(line, trimmed, false) {
            self.objects += 1;
            return;
        }
        // JSON at the end of a log line: from the first `{` that parses to the end.
        if trimmed.ends_with('}') {
            let mut from = 1;
            while let Some(i) = trimmed[from..].find('{') {
                let at = from + i;
                if self.object(line, &trimmed[at..], true) {
                    self.objects += 1;
                    self.embedded += 1;
                    return;
                }
                from = at + 1;
            }
        }
        self.not_json += 1;
        self.first_not_json.get_or_insert(line);
    }

    /// Profiles `text` if it's exactly one JSON object; false if not. With `check`, `text`
    /// is parsed once first, so text that only looks like JSON (a `{` in a log message) adds
    /// nothing. Without it, a line that breaks off halfway keeps the counts of its first part.
    fn object(&mut self, line: u64, text: &str, check: bool) -> bool {
        if check && serde_json::from_str::<de::IgnoredAny>(text).is_err() {
            return false;
        }
        let mut path = std::mem::take(&mut self.path);
        path.clear();
        let mut d = serde_json::Deserializer::from_str(text);
        let kind = Walk {
            part: self,
            path: &mut path,
            line,
        }
        .deserialize(&mut d);
        self.path = path;
        matches!(kind, Ok(JsonType::Object)) && d.end().is_ok()
    }

    fn add(&mut self, path: &str, line: u64, kind: JsonType, value: Value) {
        if path.is_empty() {
            return;
        }
        if let Some(t) = self.keys.get_mut(path) {
            t.add(line, kind, value);
            return;
        }
        if self.keys.len() >= MAX_KEYS {
            self.untracked += 1;
            return;
        }
        let mut t = KeyTally::default();
        t.add(line, kind, value);
        self.keys.insert(path.to_string(), t);
    }
}

/// A scalar's value, as the profile keeps it.
enum Value<'a> {
    None,
    Text(&'a str),
    Number(f64),
}

/// Walks a JSON value as it's parsed, adding what it finds at `path` and below.
struct Walk<'a> {
    part: &'a mut Part,
    path: &'a mut String,
    line: u64,
}

impl<'de> DeserializeSeed<'de> for Walk<'_> {
    type Value = JsonType;

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<JsonType, D::Error> {
        d.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Walk<'_> {
    type Value = JsonType;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("JSON")
    }

    fn visit_bool<E: de::Error>(self, v: bool) -> Result<JsonType, E> {
        let text = if v { "true" } else { "false" };
        self.part
            .add(self.path, self.line, JsonType::Bool, Value::Text(text));
        Ok(JsonType::Bool)
    }

    fn visit_i64<E: de::Error>(self, v: i64) -> Result<JsonType, E> {
        self.visit_f64(v as f64)
    }

    fn visit_u64<E: de::Error>(self, v: u64) -> Result<JsonType, E> {
        self.visit_f64(v as f64)
    }

    fn visit_f64<E: de::Error>(self, v: f64) -> Result<JsonType, E> {
        self.part
            .add(self.path, self.line, JsonType::Number, Value::Number(v));
        Ok(JsonType::Number)
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<JsonType, E> {
        self.part
            .add(self.path, self.line, JsonType::String, Value::Text(v));
        Ok(JsonType::String)
    }

    fn visit_unit<E: de::Error>(self) -> Result<JsonType, E> {
        self.part
            .add(self.path, self.line, JsonType::Null, Value::None);
        Ok(JsonType::Null)
    }

    fn visit_none<E: de::Error>(self) -> Result<JsonType, E> {
        self.visit_unit()
    }

    fn visit_some<D: Deserializer<'de>>(self, d: D) -> Result<JsonType, D::Error> {
        d.deserialize_any(self)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<JsonType, A::Error> {
        let Walk { part, path, line } = self;
        part.add(path, line, JsonType::Object, Value::None);
        let base = path.len();
        while map.next_key_seed(Key { path, base })?.is_some() {
            map.next_value_seed(Walk {
                part: &mut *part,
                path: &mut *path,
                line,
            })?;
            path.truncate(base);
        }
        Ok(JsonType::Object)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<JsonType, A::Error> {
        let Walk { part, path, line } = self;
        part.add(path, line, JsonType::Array, Value::None);
        let base = path.len();
        path.push_str("[]");
        while seq
            .next_element_seed(Walk {
                part: &mut *part,
                path: &mut *path,
                line,
            })?
            .is_some()
        {}
        path.truncate(base);
        Ok(JsonType::Array)
    }
}

/// An object's key: appended to the path.
struct Key<'a> {
    path: &'a mut String,
    base: usize,
}

impl<'de> DeserializeSeed<'de> for Key<'_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_str(self)
    }
}

impl<'de> Visitor<'de> for Key<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a key")
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<(), E> {
        self.path.truncate(self.base);
        if self.base > 0 {
            self.path.push('.');
        }
        self.path.push_str(v);
        Ok(())
    }
}

/// One key path's counts.
struct KeyTally {
    lines: u64,
    last_line: u64,
    first_line: u64,
    /// Lines where the value is an object, or an array: what its children's presence counts
    /// against.
    object_lines: u64,
    last_object_line: u64,
    array_lines: u64,
    last_array_line: u64,
    types: [u64; 6],
    type_first: [u64; 6],
    numbers: u64,
    sum: f64,
    min: Option<NumberAt>,
    max: Option<NumberAt>,
    values: HashMap<Box<str>, u64>,
    /// More than [`MAX_VALUES`] different values.
    many: bool,
}

impl Default for KeyTally {
    fn default() -> Self {
        KeyTally {
            lines: 0,
            last_line: NONE,
            first_line: NONE,
            object_lines: 0,
            last_object_line: NONE,
            array_lines: 0,
            last_array_line: NONE,
            types: [0; 6],
            type_first: [NONE; 6],
            numbers: 0,
            sum: 0.0,
            min: None,
            max: None,
            values: HashMap::new(),
            many: false,
        }
    }
}

impl KeyTally {
    fn add(&mut self, line: u64, kind: JsonType, value: Value) {
        if line != self.last_line {
            self.lines += 1;
            self.last_line = line;
            if self.first_line == NONE {
                self.first_line = line;
            }
        }
        match kind {
            JsonType::Object if line != self.last_object_line => {
                self.object_lines += 1;
                self.last_object_line = line;
            }
            JsonType::Array if line != self.last_array_line => {
                self.array_lines += 1;
                self.last_array_line = line;
            }
            _ => {}
        }
        let k = kind as usize;
        self.types[k] += 1;
        if self.type_first[k] == NONE {
            self.type_first[k] = line;
        }
        match value {
            Value::None => {}
            Value::Text(t) => self.count(t, 1),
            Value::Number(n) => {
                self.numbers += 1;
                self.sum += n;
                if self.min.is_none_or(|m| n < m.value) {
                    self.min = Some(NumberAt { value: n, line });
                }
                if self.max.is_none_or(|m| n > m.value) {
                    self.max = Some(NumberAt { value: n, line });
                }
                if !self.many {
                    self.count(&n.to_string(), 1);
                }
            }
        }
    }

    fn count(&mut self, text: &str, n: u64) {
        if self.many {
            return;
        }
        if let Some(c) = self.values.get_mut(text) {
            *c += n;
        } else if self.values.len() < MAX_VALUES {
            self.values.insert(text.into(), n);
        } else {
            self.many = true;
            self.values = HashMap::new();
        }
    }

    /// Adds the counts of a later part.
    fn absorb(&mut self, other: KeyTally) {
        self.lines += other.lines;
        self.object_lines += other.object_lines;
        self.array_lines += other.array_lines;
        if self.first_line == NONE {
            self.first_line = other.first_line;
        }
        for k in 0..6 {
            self.types[k] += other.types[k];
            if self.type_first[k] == NONE {
                self.type_first[k] = other.type_first[k];
            }
        }
        self.numbers += other.numbers;
        self.sum += other.sum;
        if let Some(m) = other.min
            && self.min.is_none_or(|s| m.value < s.value)
        {
            self.min = Some(m);
        }
        if let Some(m) = other.max
            && self.max.is_none_or(|s| m.value > s.value)
        {
            self.max = Some(m);
        }
        if other.many {
            self.many = true;
            self.values = HashMap::new();
        }
        for (v, n) in other.values {
            self.count(&v, n);
        }
    }
}

/// Adds up the parts in file order, whatever order they finish in.
#[derive(Default)]
struct Merger {
    next: usize,
    waiting: BTreeMap<usize, Part>,
    total: Part,
}

impl Merger {
    fn add(&mut self, i: usize, part: Part) {
        self.waiting.insert(i, part);
        while let Some(p) = self.waiting.remove(&self.next) {
            self.total.absorb(p);
            self.next += 1;
        }
    }
}

impl Part {
    fn absorb(&mut self, other: Part) {
        self.lines += other.lines;
        self.objects += other.objects;
        self.embedded += other.embedded;
        self.blank += other.blank;
        self.not_json += other.not_json;
        if self.first_not_json.is_none() {
            self.first_not_json = other.first_not_json;
        }
        self.untracked += other.untracked;
        // In the other part's order of first appearance, so the paths kept don't depend on
        // hashing.
        let mut keys: Vec<(String, KeyTally)> = other.keys.into_iter().collect();
        keys.sort_by_key(|(p, t)| (t.first_line, p.clone()));
        for (path, tally) in keys {
            if let Some(t) = self.keys.get_mut(&path) {
                t.absorb(tally);
            } else if self.keys.len() >= MAX_KEYS {
                self.untracked += tally.types.iter().sum::<u64>();
            } else {
                self.keys.insert(path, tally);
            }
        }
    }

    fn finish(self) -> Profile {
        let mut keys: Vec<KeyProfile> = self
            .keys
            .iter()
            .map(|(path, t)| {
                let parent_lines = match parent(path) {
                    Some((p, true)) => self.keys.get(p).map_or(0, |t| t.array_lines),
                    Some((p, false)) => self.keys.get(p).map_or(0, |t| t.object_lines),
                    None => self.objects,
                };
                let types: Vec<TypeCount> = TYPES
                    .iter()
                    .enumerate()
                    .filter(|(k, _)| t.types[*k] > 0)
                    .map(|(k, &kind)| TypeCount {
                        kind,
                        count: t.types[k],
                        first_line: t.type_first[k],
                    })
                    .collect();
                let mut flags = Vec::new();
                if parent_lines >= 100 && t.lines * 100 < parent_lines {
                    flags.push("rare");
                } else if parent_lines >= 20
                    && t.lines < parent_lines
                    && t.lines * 10 >= parent_lines * 9
                {
                    flags.push("sometimes missing");
                }
                if types.iter().filter(|c| c.kind != JsonType::Null).count() > 1 {
                    flags.push("mixed types");
                }
                let mut top: Vec<(String, u64)> = if t.many {
                    Vec::new()
                } else {
                    t.values.iter().map(|(v, n)| (v.to_string(), *n)).collect()
                };
                top.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                top.truncate(TOP);
                KeyProfile {
                    path: path.clone(),
                    lines: t.lines,
                    first_line: t.first_line,
                    parent_lines,
                    types,
                    min: t.min,
                    max: t.max,
                    mean: (t.numbers > 0).then(|| t.sum / t.numbers as f64),
                    distinct: (!t.many).then_some(t.values.len() as u64),
                    many_values: t.many,
                    top,
                    flags,
                }
            })
            .collect();
        keys.sort_by(|a, b| a.path.cmp(&b.path));
        Profile {
            lines: self.lines,
            objects: self.objects,
            embedded: self.embedded,
            blank: self.blank,
            not_json: self.not_json,
            first_not_json: self.first_not_json,
            keys,
            untracked: self.untracked,
        }
    }
}

fn none_or_zero(n: &Option<u64>) -> bool {
    n.is_none_or(|n| n == 0)
}

/// The path of the value that holds `path`'s, and whether it's an array: `a.b` → `a`,
/// `a[]` → `a` (an array), `a[].b` → `a[]`; none for a top-level key.
fn parent(path: &str) -> Option<(&str, bool)> {
    if let Some(p) = path.strip_suffix("[]") {
        return Some((p, true));
    }
    path.rfind('.').map(|i| (&path[..i], false))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::{Document, DocumentOptions};
    use std::sync::Arc;

    fn profile_of(text: &str) -> Profile {
        let mut part = Part::default();
        for (i, line) in text.lines().enumerate() {
            part.line(i as u64, line);
        }
        let mut m = Merger::default();
        m.add(0, part);
        m.total.finish()
    }

    fn key<'a>(p: &'a Profile, path: &str) -> &'a KeyProfile {
        p.keys
            .iter()
            .find(|k| k.path == path)
            .unwrap_or_else(|| panic!("no {path}"))
    }

    #[test]
    fn keys_types_values_and_flags() {
        let mut text = String::new();
        for i in 0..200 {
            let user = if i == 50 {
                r#""user": "anonymous""#.to_string()
            } else {
                format!(r#""user": {{"id": {i}, "name": "u{}"}}"#, i % 3)
            };
            let retry = if i == 7 { r#", "retry": true"# } else { "" };
            let status = if i == 199 { "" } else { r#", "status": "ok""# };
            text.push_str(&format!(
                r#"{{"ms": {}, {user}{retry}{status}, "tags": ["a", "b"], "items": [{{"price": 1.5}}, {{"price": {i}}}]}}"#,
                i % 10
            ));
            text.push('\n');
        }
        text.push_str("2026-01-01 INFO started {\"ms\": 900, \"note\": \"embedded\"}\n");
        text.push_str("not json at all\n\n");
        let p = profile_of(&text);
        assert_eq!((p.lines, p.objects, p.embedded), (203, 201, 1));
        assert_eq!((p.blank, p.not_json, p.first_not_json), (1, 1, Some(201)));

        let ms = key(&p, "ms");
        assert_eq!((ms.lines, ms.parent_lines), (201, 201));
        assert_eq!(
            ms.max,
            Some(NumberAt {
                value: 900.0,
                line: 200
            })
        );
        assert_eq!(
            ms.min,
            Some(NumberAt {
                value: 0.0,
                line: 0
            })
        );
        assert_eq!(ms.distinct, Some(11));
        assert!(ms.flags.is_empty());

        // The embedded line has no user.
        let user = key(&p, "user");
        assert_eq!(user.flags, ["sometimes missing", "mixed types"]);
        let kinds: Vec<(JsonType, u64, u64)> = user
            .types
            .iter()
            .map(|t| (t.kind, t.count, t.first_line))
            .collect();
        assert_eq!(
            kinds,
            [(JsonType::Object, 199, 0), (JsonType::String, 1, 50)]
        );
        // Below an object, presence counts against the object's lines.
        let id = key(&p, "user.id");
        assert_eq!((id.lines, id.parent_lines), (199, 199));
        assert_eq!(key(&p, "user.name").top[0], ("u0".to_string(), 67));

        assert_eq!(key(&p, "retry").flags, ["rare"]);
        let status = key(&p, "status");
        assert_eq!(status.flags, ["sometimes missing"]);
        assert_eq!(status.top, vec![("ok".to_string(), 199)]);

        // Arrays: `[]` for elements, counted once per line.
        assert_eq!(key(&p, "tags[]").lines, 200);
        assert_eq!(key(&p, "tags[]").top.len(), 2);
        let price = key(&p, "items[].price");
        assert_eq!(price.types[0].count, 400);
        assert_eq!(price.parent_lines, 200);
        assert_eq!(key(&p, "note").lines, 1);
    }

    #[test]
    fn many_values_and_many_keys_stay_bounded() {
        let mut text = String::new();
        for i in 0..3000 {
            text.push_str(&format!("{{\"id\": \"x{i}\", \"k{i}\": 1}}\n"));
        }
        let p = profile_of(&text);
        let id = key(&p, "id");
        assert_eq!(id.distinct, None);
        assert!(id.top.is_empty());
        assert_eq!(p.keys.len(), MAX_KEYS);
        assert_eq!(p.untracked, 3000 + 1 - MAX_KEYS as u64);
    }

    #[test]
    fn a_file_in_parts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.jsonl");
        let mut text = String::new();
        for i in 0..50_000 {
            text.push_str(&format!(
                "{{\"seq\": {i}, \"level\": \"{}\"}}\n",
                ["INFO", "WARN", "ERROR"][i % 3]
            ));
        }
        std::fs::write(&path, &text).unwrap();
        let doc = Document::open(&path, DocumentOptions::default(), Arc::new(|| {})).unwrap();
        while doc.status().indexing {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let p = profile(
            &doc.snapshot(),
            &ScanProgress::default(),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!((p.lines, p.objects), (50_000, 50_000));
        let seq = key(&p, "seq");
        assert_eq!(
            seq.max,
            Some(NumberAt {
                value: 49_999.0,
                line: 49_999
            })
        );
        assert_eq!(key(&p, "level").top[0], ("INFO".to_string(), 16_667));
    }
}
