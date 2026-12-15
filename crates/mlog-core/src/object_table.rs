//! Object tables: every object of one class as a row, its path and attributes as columns
//! (`docs/architecture.md`, section 7).
//!
//! - [`class_objects`] lists a class's objects in document order: one pass over the index's
//!   records.
//! - [`sample_columns`] names the columns from the attributes of objects spread over the class.
//! - [`ObjectTable`] reads the rows on screen, and filters and sorts all of them on several
//!   threads, as an [`Engine`]. Rows are positions in the class's list.
//!
//! An attribute that repeats in an object (a list) shows its values joined with "; ".

use std::borrow::Cow;
use std::collections::HashSet;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use crate::column_stats::{ColumnStats, Counter, Merger};
use crate::decode;
use crate::document::Snapshot;
use crate::lineset::LineSet;
use crate::objects::{Object, ObjectIndex};
use crate::query::AttributeNames;
use crate::table::{ScanProgress, threads};
use crate::table_query::{
    Cells, Engine, Filter, KeyBuilder, MAX_SORT_ROWS, Rows, SortKey, sort_values,
};

/// The first column: the object's path.
pub const PATH_COLUMN: &str = "path";
/// Most of an object's own XML read, in bytes.
const MAX_OWN: u64 = 256 * 1024;
/// Most bytes read at once for objects near each other.
const REGION: u64 = 1 << 20;

/// The objects of `class`, by number, in document order.
pub fn class_objects(
    index: &ObjectIndex,
    class: u16,
    progress: &ScanProgress,
    cancel: &AtomicBool,
) -> io::Result<Vec<u32>> {
    progress
        .total
        .store(u64::from(index.len()), Ordering::Relaxed);
    let mut out = Vec::new();
    index.scan_records(0, cancel, |o| {
        if o.class == class {
            out.push(o.index);
        }
        if o.index % 65_536 == 0 {
            progress.bytes.store(u64::from(o.index), Ordering::Relaxed);
        }
        true
    })?;
    progress
        .bytes
        .store(u64::from(index.len()), Ordering::Relaxed);
    out.shrink_to_fit();
    Ok(out)
}

/// An object's own XML: from its start tag to its first child object (or its end), at most
/// 256 KiB.
pub fn own_text(index: &ObjectIndex, snapshot: &Snapshot, object: &Object) -> io::Result<String> {
    let end = own_end(index, object)?;
    let mut buf = vec![0u8; (end - object.start) as usize];
    let n = snapshot.source.read_at(object.start, &mut buf)?;
    buf.truncate(n);
    Ok(decode::decode_line(&buf, snapshot.encoding()).into_owned())
}

fn own_end(index: &ObjectIndex, object: &Object) -> io::Result<u64> {
    let end = index.own_end(object)?;
    let end = if end == 0 {
        object.start + MAX_OWN
    } else {
        end
    };
    Ok(end.min(object.start + MAX_OWN).max(object.start))
}

/// The table's columns: [`PATH_COLUMN`], then the attributes of up to `sample` objects spread
/// over `objects` (each at a different offset in its stretch, so that a repeating pattern of
/// objects can't hide an attribute), in the order first seen.
pub fn sample_columns(
    index: &ObjectIndex,
    snapshot: &Snapshot,
    names: &AttributeNames,
    objects: &[u32],
    sample: usize,
) -> io::Result<Vec<String>> {
    let mut columns = vec![PATH_COLUMN.to_string()];
    let mut seen = HashSet::new();
    let step = (objects.len() / sample.max(1)).max(1);
    for i in 0..sample.min(objects.len()) {
        let at = (i * step + (i * 7919) % step).min(objects.len() - 1);
        let o = index.get(objects[at])?;
        let text = own_text(index, snapshot, &o)?;
        for (name, _) in names.object_attributes(&text) {
            if seen.insert(name.clone()) {
                columns.push(name);
            }
        }
    }
    Ok(columns)
}

/// The cells for `columns` (after the path) from an object's attributes. Repeated values are
/// joined with "; ".
pub fn cells(attributes: &[(String, String)], path: String, columns: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(columns.len());
    out.push(path);
    for column in &columns[1..] {
        out.push(join_values(attributes, column));
    }
    out
}

fn join_values(attributes: &[(String, String)], column: &str) -> String {
    let mut values = attributes
        .iter()
        .filter(|(n, _)| n == column)
        .map(|(_, v)| v.trim());
    let Some(first) = values.next() else {
        return String::new();
    };
    let mut joined = first.to_string();
    for v in values {
        joined.push_str("; ");
        joined.push_str(v);
    }
    joined
}

/// One row: an object.
#[derive(Clone, Debug, Default)]
pub struct ObjectRow {
    /// Position in the class's list.
    pub position: u64,
    pub object: u32,
    /// The file line its start tag is on, from 0.
    pub line: u64,
    pub cells: Vec<String>,
}

/// One class's objects as a table.
pub struct ObjectTable {
    pub index: Arc<ObjectIndex>,
    pub snapshot: Arc<Snapshot>,
    pub names: AttributeNames,
    pub class: u16,
    /// Object numbers, in document order.
    pub objects: Arc<Vec<u32>>,
    /// [`PATH_COLUMN`], then attribute names.
    pub columns: Vec<String>,
}

impl ObjectTable {
    pub fn rows(&self) -> Rows {
        Rows::All {
            first: 0,
            end: self.objects.len() as u64,
        }
    }

    /// The position of object `number` in the list, or of the first object after it.
    pub fn position_of(&self, number: u32) -> u64 {
        self.objects.partition_point(|&o| o < number) as u64
    }

    /// Reads the rows at these positions, and the names of attributes that aren't columns.
    pub fn read(&self, positions: &[u64]) -> io::Result<(Vec<ObjectRow>, Vec<String>)> {
        let known: HashSet<&str> = self.columns.iter().map(String::as_str).collect();
        let mut extra: Vec<String> = Vec::new();
        let mut rows = Vec::with_capacity(positions.len());
        let mut parent_path = None;
        for &position in positions {
            let Some(&number) = self.objects.get(position as usize) else {
                continue;
            };
            let o = self.index.get(number)?;
            let text = own_text(&self.index, &self.snapshot, &o)?;
            let attributes = self.names.object_attributes(&text);
            for (name, _) in &attributes {
                if !known.contains(name.as_str()) && !extra.contains(name) {
                    extra.push(name.clone());
                }
            }
            let path = path_of(&self.index, &o, &mut parent_path)?;
            let line = self.snapshot.line_at_offset(o.start)?.unwrap_or(0);
            rows.push(ObjectRow {
                position,
                object: number,
                line,
                cells: cells(&attributes, path, &self.columns),
            });
        }
        Ok((rows, extra))
    }

    /// Reads the objects at `positions` (all when `None`) on several threads, calling
    /// `visit(state, position, object, own XML, cells)` for each. Each thread's state covers
    /// a run of positions; states are returned in position order.
    pub fn pass<S, F, G>(
        &self,
        only: Option<&LineSet>,
        progress: &ScanProgress,
        cancel: &AtomicBool,
        start: F,
        visit: G,
    ) -> io::Result<Vec<S>>
    where
        S: Send,
        F: Fn() -> S + Sync,
        G: Fn(&mut S, u64, &Object, &str, &mut dyn Cells) + Sync,
    {
        self.pass_with(only, progress, cancel, start, visit, |_, s| Some(s))
    }

    /// [`pass`](Self::pass), handing each finished run's state to `done(run, state)` on its
    /// thread. Runs are numbered from 0 in position order; the states `done` returns are
    /// kept.
    pub fn pass_with<S, F, G, D>(
        &self,
        only: Option<&LineSet>,
        progress: &ScanProgress,
        cancel: &AtomicBool,
        start: F,
        visit: G,
        done: D,
    ) -> io::Result<Vec<S>>
    where
        S: Send,
        F: Fn() -> S + Sync,
        G: Fn(&mut S, u64, &Object, &str, &mut dyn Cells) + Sync,
        D: Fn(usize, S) -> Option<S> + Sync,
    {
        let n = self.objects.len() as u64;
        // Sized by the objects wanted, so a few thousand of a big class still use every thread.
        let wanted = only.map_or(n, LineSet::len);
        let chunk = (wanted / (threads() as u64 * 16)).clamp(512, 65_536);
        let chunks: Vec<(u64, u64)> = (0..n.div_ceil(chunk))
            .map(|i| (i * chunk, ((i + 1) * chunk).min(n)))
            .filter(|&(a, b)| only.is_none_or(|set| set.rank(a) < set.rank(b)))
            .collect();
        progress
            .total
            .store(chunks.iter().map(|(a, b)| b - a).sum(), Ordering::Relaxed);
        progress.bytes.store(0, Ordering::Relaxed);
        let next = AtomicUsize::new(0);
        let results: Mutex<Vec<(usize, S)>> = Mutex::default();
        let error: Mutex<Option<io::Error>> = Mutex::default();
        std::thread::scope(|s| {
            for _ in 0..threads().min(chunks.len()) {
                s.spawn(|| {
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        if i >= chunks.len() || cancel.load(Ordering::Relaxed) {
                            return;
                        }
                        let (a, b) = chunks[i];
                        let mut state = start();
                        if let Err(e) = self.chunk(a..b, only, cancel, &mut state, &visit) {
                            error.lock().unwrap().get_or_insert(e);
                            return;
                        }
                        progress.bytes.fetch_add(b - a, Ordering::Relaxed);
                        if let Some(state) = done(i, state) {
                            results.lock().unwrap().push((i, state));
                        }
                    }
                });
            }
        });
        if let Some(e) = error.into_inner().unwrap() {
            return Err(e);
        }
        if cancel.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        let mut results = results.into_inner().unwrap();
        results.sort_by_key(|(i, _)| *i);
        Ok(results.into_iter().map(|(_, s)| s).collect())
    }

    fn chunk<S>(
        &self,
        positions: std::ops::Range<u64>,
        only: Option<&LineSet>,
        cancel: &AtomicBool,
        state: &mut S,
        visit: &Visit<'_, S>,
    ) -> io::Result<()> {
        // Where each wanted object's own XML is.
        let mut picks: Vec<(u64, Object, u64)> = Vec::new();
        for p in positions {
            if only.is_some_and(|set| !set.contains(p)) {
                continue;
            }
            let o = self.index.get(self.objects[p as usize])?;
            let end = own_end(&self.index, &o)?;
            picks.push((p, o, end));
        }
        let encoding = self.snapshot.encoding();
        let mut region: Vec<u8> = Vec::new();
        let mut region_start = 0u64;
        let mut parent_path = None;
        for k in 0..picks.len() {
            if k % 4096 == 0 && cancel.load(Ordering::Relaxed) {
                return Ok(());
            }
            let (position, o, end) = picks[k];
            if o.start < region_start || end > region_start + region.len() as u64 {
                // This object and the next ones within 1 MiB, in one read.
                let mut region_end = end;
                for &(_, q, q_end) in &picks[k + 1..] {
                    if q_end - o.start > REGION || q.start < o.start {
                        break;
                    }
                    region_end = region_end.max(q_end);
                }
                region.resize((region_end - o.start) as usize, 0);
                let got = self.snapshot.source.read_uncached(o.start, &mut region)?;
                region.truncate(got);
                region_start = o.start;
            }
            let a = (o.start - region_start) as usize;
            let b = ((end - region_start) as usize).clamp(a, region.len());
            let text = decode::decode_line(&region[a..b], encoding);
            let mut cells = LazyCells {
                table: self,
                object: &o,
                text: &text,
                attributes: None,
                path: None,
                parent_path: &mut parent_path,
            };
            visit(state, position, &o, &text, &mut cells);
        }
        Ok(())
    }
}

/// What `pass` calls for each object: state, position, object, own XML, cells.
type Visit<'a, S> = dyn Fn(&mut S, u64, &Object, &str, &mut dyn Cells) + Sync + 'a;

/// An object's path, reusing its parent's from the last call when they share a parent.
fn path_of(
    index: &ObjectIndex,
    o: &Object,
    parent_path: &mut Option<(u32, String)>,
) -> io::Result<String> {
    let component = index.component(o)?;
    let Some(parent) = o.parent else {
        return Ok(component);
    };
    if parent_path.as_ref().is_none_or(|(n, _)| *n != parent) {
        *parent_path = Some((parent, index.path(parent)?));
    }
    let (_, above) = parent_path.as_ref().unwrap();
    Ok(format!("{above}{}{component}", index.rules.separator()))
}

/// One object's cells, found when a filter or sort first asks.
struct LazyCells<'a> {
    table: &'a ObjectTable,
    object: &'a Object,
    text: &'a str,
    attributes: Option<Vec<(String, String)>>,
    path: Option<String>,
    parent_path: &'a mut Option<(u32, String)>,
}

impl Cells for LazyCells<'_> {
    fn cell(&mut self, column: usize) -> Cow<'_, str> {
        if column == 0 {
            if self.path.is_none() {
                self.path = Some(
                    path_of(&self.table.index, self.object, self.parent_path).unwrap_or_default(),
                );
            }
            return Cow::Borrowed(self.path.as_deref().unwrap_or(""));
        }
        let Some(name) = self.table.columns.get(column) else {
            return Cow::Borrowed("");
        };
        let attributes = self
            .attributes
            .get_or_insert_with(|| self.table.names.object_attributes(self.text));
        Cow::Owned(join_values(attributes, name))
    }
}

impl Engine for ObjectTable {
    fn filter(
        &self,
        filter: &Filter,
        progress: &ScanProgress,
        cancel: &AtomicBool,
    ) -> io::Result<LineSet> {
        let parts = self.pass(
            None,
            progress,
            cancel,
            LineSet::new,
            |set, position, _, text, cells| {
                if filter.matches_cells(text, cells) {
                    set.push(position);
                }
            },
        )?;
        let mut all = LineSet::new();
        for set in parts {
            all.append(set);
        }
        Ok(all)
    }

    fn sort(
        &self,
        rows: &Rows,
        key: SortKey,
        progress: &ScanProgress,
        cancel: &AtomicBool,
    ) -> io::Result<Vec<u32>> {
        if rows.len() > MAX_SORT_ROWS {
            return Err(io::Error::other(format!(
                "Sorting is limited to {MAX_SORT_ROWS} rows; filter the table first."
            )));
        }
        let only = match rows {
            Rows::All { .. } => None,
            Rows::Matching(set) => Some(set.as_ref()),
        };
        let parts = self.pass(
            only,
            progress,
            cancel,
            KeyBuilder::default,
            |keys, _, _, _, cells| keys.push(&cells.cell(key.column)),
        )?;
        let mut keys = KeyBuilder::default();
        for part in parts {
            keys.append(part);
        }
        if keys.len() as u64 != rows.len() {
            return Err(io::Error::other(
                "The objects changed while sorting. Sort again.",
            ));
        }
        sort_values(&keys.finish()?, key.descending, cancel)
    }

    fn stats(
        &self,
        rows: &Rows,
        columns: &[usize],
        top: usize,
        progress: &ScanProgress,
        cancel: &AtomicBool,
    ) -> io::Result<Vec<ColumnStats>> {
        let only = match rows {
            Rows::All { .. } => None,
            Rows::Matching(set) => Some(set.as_ref()),
        };
        let merger = Mutex::new(Merger::new(columns.len()));
        self.pass_with(
            only,
            progress,
            cancel,
            || Counter::new(columns.len()),
            |counter, _, _, _, cells| {
                for (k, &column) in columns.iter().enumerate() {
                    counter.push(k, &cells.cell(column));
                }
            },
            |run, counter| {
                merger.lock().unwrap().add(run, counter);
                None
            },
        )?;
        Ok(merger.into_inner().unwrap().finish(top))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::{Document, DocumentOptions};
    use crate::objects::{self, Rules};
    use crate::pack::XmlRules;
    use crate::table_query::RowOrder;
    use std::io::Write;

    fn inventory(sites: usize) -> String {
        let mut x = String::from("<?xml version=\"1.0\"?>\n<inventory>\n");
        for s in 0..sites {
            x.push_str(&format!(
                "  <Site id=\"S{s}\">\n    <name>site {s}</name>\n"
            ));
            for c in 0..3 {
                let power = (s * 37 + c * 11) % 50;
                let state = if (s + c) % 4 == 0 {
                    "LOCKED"
                } else {
                    "UNLOCKED"
                };
                x.push_str(&format!(
                    "    <Cell id=\"C{c}\">\n      <attributes>\n        <power>{power}</power>\n        <state>{state}</state>\n"
                ));
                if c == 2 {
                    x.push_str("        <band>n78</band>\n        <band>n1</band>\n");
                }
                if s == sites - 1 && c == 0 {
                    x.push_str("        <rare>yes</rare>\n");
                }
                x.push_str("      </attributes>\n    </Cell>\n");
            }
            x.push_str("  </Site>\n");
        }
        x.push_str("</inventory>\n");
        x
    }

    fn open(text: &str) -> (tempfile::TempDir, Document, ObjectTable) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("inventory.xml");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
        let doc = Document::open(&path, DocumentOptions::default(), Arc::new(|| {})).unwrap();
        while doc.status().indexing {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let rules = Rules::new(&XmlRules::default());
        let cache = dir.path().join("cache");
        let index = objects::open_or_build(
            &cache,
            &path,
            &rules,
            &objects::Progress::default(),
            &AtomicBool::new(false),
        )
        .unwrap();
        let class = index.class_number("Cell").unwrap();
        let p = ScanProgress::default();
        let list = class_objects(&index, class, &p, &AtomicBool::new(false)).unwrap();
        let snapshot = doc.snapshot();
        let names = AttributeNames::default();
        let columns = sample_columns(&index, &snapshot, &names, &list, 50).unwrap();
        let table = ObjectTable {
            index: Arc::new(index),
            snapshot,
            names,
            class,
            objects: Arc::new(list),
            columns,
        };
        (dir, doc, table)
    }

    #[test]
    fn a_class_as_rows_and_columns() {
        let sites = 400;
        let (_dir, _doc, table) = open(&inventory(sites));
        assert_eq!(table.objects.len(), sites * 3);
        // Sampled columns miss the rare attribute; reading its row finds it.
        assert_eq!(table.columns, ["path", "id", "power", "state", "band"]);
        let last = table.objects.len() as u64 - 3;
        let (rows, extra) = table.read(&[0, 2, last]).unwrap();
        assert_eq!(extra, ["rare"]);
        assert_eq!(rows[0].cells, ["Site=S0,Cell=C0", "C0", "0", "LOCKED", ""]);
        assert_eq!(rows[1].cells[4], "n78; n1");
        assert_eq!(rows[0].line, 4);
        assert_eq!(table.position_of(table.objects[5]), 5);
    }

    #[test]
    fn object_tables_filter_and_sort() {
        let sites = 3000;
        let (_dir, _doc, table) = open(&inventory(sites));
        let (p, c) = (ScanProgress::default(), AtomicBool::new(false));
        let all: Vec<u64> = (0..table.objects.len() as u64).collect();
        let (rows, _) = table.read(&all).unwrap();
        let col = |name: &str| table.columns.iter().position(|c| c == name).unwrap();
        let (power, state) = (col("power"), col("state"));
        let f = Filter::parse("state = LOCKED and power > 20", &table.columns).unwrap();
        let set = table.filter(&f, &p, &c).unwrap();
        let want: Vec<u64> = rows
            .iter()
            .filter(|r| r.cells[state] == "LOCKED" && r.cells[power].parse::<u32>().unwrap() > 20)
            .map(|r| r.position)
            .collect();
        assert_eq!(
            (0..set.len())
                .map(|i| set.nth(i).unwrap())
                .collect::<Vec<_>>(),
            want
        );

        // By path, and by text in the object's XML.
        // Every site's third cell has the band, and Site=S12 adds its other two.
        let f = Filter::parse("path ~ Site=S12, or \"<band>n1<\"", &table.columns).unwrap();
        let set = table.filter(&f, &p, &c).unwrap();
        assert_eq!(set.len(), sites as u64 + 2);

        // Sorting the matches by power, descending; ties in document order.
        let f = Filter::parse("state = LOCKED", &table.columns).unwrap();
        let rows_shown = Rows::Matching(Arc::new(table.filter(&f, &p, &c).unwrap()));
        let key = SortKey {
            column: power,
            descending: true,
        };
        let order = table.sort(&rows_shown, key, &p, &c).unwrap();
        let view = RowOrder {
            rows: rows_shown,
            sorted: Some((key, Arc::new(order))),
        };
        let powers: Vec<(u32, u64)> = (0..view.len())
            .map(|r| {
                let pos = view.record(r).unwrap();
                (rows[pos as usize].cells[power].parse().unwrap(), pos)
            })
            .collect();
        let mut want = powers.clone();
        want.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        assert_eq!(powers, want);
    }

    #[test]
    fn object_table_statistics() {
        let sites = 3000;
        let (_dir, _doc, table) = open(&inventory(sites));
        let (p, c) = (ScanProgress::default(), AtomicBool::new(false));
        let all: Vec<u64> = (0..table.objects.len() as u64).collect();
        let (rows, _) = table.read(&all).unwrap();
        let col = |name: &str| table.columns.iter().position(|c| c == name).unwrap();
        let (power, state, band) = (col("power"), col("state"), col("band"));
        let stats = table
            .stats(&table.rows(), &[state, power, band], 2, &p, &c)
            .unwrap();
        let count = |k: usize, v: &str| rows.iter().filter(|r| r.cells[k] == v).count() as u64;
        let locked = count(state, "LOCKED");
        let unlocked = count(state, "UNLOCKED");
        assert_eq!(stats[0].rows, rows.len() as u64);
        assert_eq!(stats[0].distinct, 2);
        assert!(stats[0].exact);
        let mut want = vec![
            ("LOCKED".to_string(), locked),
            ("UNLOCKED".into(), unlocked),
        ];
        want.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        assert_eq!(stats[0].top, want);
        assert!(stats[1].numeric());
        let powers: Vec<f64> = rows
            .iter()
            .map(|r| r.cells[power].parse().unwrap())
            .collect();
        assert_eq!(stats[1].min_number, powers.iter().copied().reduce(f64::min));
        assert_eq!(stats[1].max_number, powers.iter().copied().reduce(f64::max));
        // A list's values, joined, count as one value.
        assert_eq!(stats[2].empty, rows.len() as u64 - sites as u64);
        assert_eq!(stats[2].top, vec![("n78; n1".to_string(), sites as u64)]);

        // Over a filter's rows.
        let f = Filter::parse("state = LOCKED", &table.columns).unwrap();
        let shown = Rows::Matching(Arc::new(table.filter(&f, &p, &c).unwrap()));
        let stats = table.stats(&shown, &[state], 5, &p, &c).unwrap();
        assert_eq!(stats[0].rows, locked);
        assert_eq!(stats[0].top, vec![("LOCKED".to_string(), locked)]);
    }
}
