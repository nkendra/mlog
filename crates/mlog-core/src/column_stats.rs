//! Column statistics (`docs/tables.md`): how many values are empty, numbers, and different;
//! the minimum and maximum; and the most common values, over a table's rows.
//!
//! A pass over the rows gives each part of the table a [`Counter`], and a [`Merger`] adds the
//! parts up in table order as they finish, so only a few parts are held at once. Counting is
//! exact while a column has a moderate number of different values (about 100,000 within a
//! part and 500,000 in all, fewer when many columns are counted at once). Past that, value
//! counts are trimmed as in the Misra–Gries summary: values that are common in the whole
//! table still show, with counts that may be a little low, and the number of different values
//! is estimated (HyperLogLog). [`ColumnStats::exact`] says which.
//!
//! Values are compared after trimming spaces, as filters and sorting compare them.

use std::cmp::Ordering as Cmp;
use std::collections::{BTreeMap, HashMap};
use std::hash::Hasher;

use serde::Serialize;

use crate::table_query::number;

/// Different values counted exactly per column, in all and within one part, for one column.
const TOTAL_VALUES: usize = 500_000;
const PART_VALUES: usize = 100_000;
/// The least either limit gets when many columns share it.
const MIN_TOTAL_VALUES: usize = 65_536;
const MIN_PART_VALUES: usize = 16_384;

/// One column's statistics.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct ColumnStats {
    /// Rows read.
    pub rows: u64,
    /// Rows whose value is empty (or only spaces).
    pub empty: u64,
    /// Values that are numbers.
    pub numbers: u64,
    /// Over the values that are numbers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_number: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_number: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mean: Option<f64>,
    /// Over the values that aren't empty, in the order the table sorts text (ignoring case);
    /// left out when every one is a number.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_text: Option<String>,
    /// Different values, empty excluded: exact, or an estimate (within about 1%).
    pub distinct: u64,
    /// Whether `distinct` and the counts in `top` are exact. When not, the counts in `top`
    /// may be low.
    pub exact: bool,
    /// The most common values that aren't empty, with their counts: most common first, then
    /// in text order.
    pub top: Vec<(String, u64)>,
}

impl ColumnStats {
    /// Whether every value that isn't empty is a number.
    pub fn numeric(&self) -> bool {
        self.numbers > 0 && self.numbers == self.rows - self.empty
    }
}

/// The value-count limits (per part, in all) for `columns` columns counted together.
fn limits(columns: usize) -> (usize, usize) {
    let n = columns.max(1);
    (
        (PART_VALUES / n).max(MIN_PART_VALUES),
        (TOTAL_VALUES / n).max(MIN_TOTAL_VALUES),
    )
}

/// One part's counts, for each column counted.
pub struct Counter {
    tallies: Vec<Tally>,
}

impl Counter {
    pub fn new(columns: usize) -> Counter {
        let (part, _) = limits(columns);
        Counter {
            tallies: (0..columns).map(|_| Tally::new(part)).collect(),
        }
    }

    /// Counts `value` for the `k`-th column counted.
    pub fn push(&mut self, k: usize, value: &str) {
        self.tallies[k].push(value);
    }
}

/// Adds up the parts' counters in part order, whatever order they finish in.
pub struct Merger {
    next: usize,
    waiting: BTreeMap<usize, Counter>,
    total: Vec<Tally>,
}

impl Merger {
    pub fn new(columns: usize) -> Merger {
        let (_, total) = limits(columns);
        Merger {
            next: 0,
            waiting: BTreeMap::new(),
            total: (0..columns).map(|_| Tally::new(total)).collect(),
        }
    }

    /// Adds part `part`'s counter. Parts are numbered from 0 in table order, with no gaps.
    pub fn add(&mut self, part: usize, counter: Counter) {
        self.waiting.insert(part, counter);
        while let Some(counter) = self.waiting.remove(&self.next) {
            for (total, tally) in self.total.iter_mut().zip(counter.tallies) {
                total.absorb(tally);
            }
            self.next += 1;
        }
    }

    /// The statistics, with up to `top` common values per column.
    pub fn finish(self, top: usize) -> Vec<ColumnStats> {
        debug_assert!(self.waiting.is_empty(), "a part is missing");
        self.total.into_iter().map(|t| t.finish(top)).collect()
    }
}

/// One column's counts.
struct Tally {
    /// Most different values kept; past it, counts are trimmed.
    limit: usize,
    rows: u64,
    empty: u64,
    numbers: u64,
    sum: f64,
    min_number: f64,
    max_number: f64,
    min_text: Option<String>,
    max_text: Option<String>,
    counts: HashMap<Box<str>, u64>,
    /// Whether counts were trimmed.
    trimmed: bool,
    sketch: Sketch,
}

impl Tally {
    fn new(limit: usize) -> Tally {
        Tally {
            limit,
            rows: 0,
            empty: 0,
            numbers: 0,
            sum: 0.0,
            min_number: f64::INFINITY,
            max_number: f64::NEG_INFINITY,
            min_text: None,
            max_text: None,
            counts: HashMap::new(),
            trimmed: false,
            sketch: Sketch::default(),
        }
    }

    fn push(&mut self, value: &str) {
        self.rows += 1;
        let value = value.trim();
        if value.is_empty() {
            self.empty += 1;
            return;
        }
        if let Some(n) = number(value) {
            self.numbers += 1;
            self.sum += n;
            self.min_number = self.min_number.min(n);
            self.max_number = self.max_number.max(n);
        }
        if self
            .min_text
            .as_deref()
            .is_none_or(|m| text_cmp(value, m) == Cmp::Less)
        {
            self.min_text = Some(value.to_string());
        }
        if self
            .max_text
            .as_deref()
            .is_none_or(|m| text_cmp(value, m) == Cmp::Greater)
        {
            self.max_text = Some(value.to_string());
        }
        if let Some(c) = self.counts.get_mut(value) {
            *c += 1;
        } else {
            // A value the sketch has seen before changes nothing in it, so values already
            // counted needn't be hashed again.
            self.sketch.add(value);
            self.counts.insert(value.into(), 1);
            if self.counts.len() > self.limit {
                self.trim();
            }
        }
    }

    /// Keeps at most half the limit: takes the count of the value just past that from every
    /// count, and drops the values left with none.
    fn trim(&mut self) {
        let keep = self.limit / 2;
        let mut counts: Vec<u64> = self.counts.values().copied().collect();
        if counts.len() <= keep {
            return;
        }
        let (_, &mut cut, _) = counts.select_nth_unstable_by(keep, |a, b| b.cmp(a));
        self.counts.retain(|_, c| {
            *c = c.saturating_sub(cut);
            *c > 0
        });
        self.trimmed = true;
    }

    /// Adds the counts of the rows after this tally's.
    fn absorb(&mut self, other: Tally) {
        self.rows += other.rows;
        self.empty += other.empty;
        self.numbers += other.numbers;
        self.sum += other.sum;
        self.min_number = self.min_number.min(other.min_number);
        self.max_number = self.max_number.max(other.max_number);
        if let Some(m) = other.min_text
            && self
                .min_text
                .as_deref()
                .is_none_or(|s| text_cmp(&m, s) == Cmp::Less)
        {
            self.min_text = Some(m);
        }
        if let Some(m) = other.max_text
            && self
                .max_text
                .as_deref()
                .is_none_or(|s| text_cmp(&m, s) == Cmp::Greater)
        {
            self.max_text = Some(m);
        }
        self.trimmed |= other.trimmed;
        self.sketch.merge(&other.sketch);
        if self.counts.is_empty() {
            self.counts = other.counts;
        } else {
            for (value, c) in other.counts {
                *self.counts.entry(value).or_insert(0) += c;
            }
        }
        if self.counts.len() > self.limit {
            self.trim();
        }
    }

    fn finish(self, top: usize) -> ColumnStats {
        let numbers = self.numbers > 0;
        let numeric = numbers && self.numbers == self.rows - self.empty;
        let distinct = if self.trimmed {
            // An estimate, but never fewer than the values kept or more than the values seen.
            self.sketch
                .estimate()
                .max(self.counts.len() as u64)
                .min(self.rows - self.empty)
        } else {
            self.counts.len() as u64
        };
        let mut common: Vec<(Box<str>, u64)> = self.counts.into_iter().collect();
        let order = |a: &(Box<str>, u64), b: &(Box<str>, u64)| {
            b.1.cmp(&a.1).then_with(|| text_cmp(&a.0, &b.0))
        };
        if common.len() > top && top > 0 {
            common.select_nth_unstable_by(top - 1, order);
        }
        common.truncate(top);
        common.sort_unstable_by(order);
        ColumnStats {
            rows: self.rows,
            empty: self.empty,
            numbers: self.numbers,
            min_number: numbers.then_some(self.min_number),
            max_number: numbers.then_some(self.max_number),
            mean: numbers.then(|| self.sum / self.numbers as f64),
            min_text: self.min_text.filter(|_| !numeric),
            max_text: self.max_text.filter(|_| !numeric),
            distinct,
            exact: !self.trimmed,
            top: common.into_iter().map(|(v, c)| (v.into(), c)).collect(),
        }
    }
}

/// Text order ignoring ASCII case, then by bytes.
fn text_cmp(a: &str, b: &str) -> Cmp {
    a.bytes()
        .map(|c| c.to_ascii_lowercase())
        .cmp(b.bytes().map(|c| c.to_ascii_lowercase()))
        .then_with(|| a.cmp(b))
}

/// A HyperLogLog sketch of the different values seen: 2^14 registers, about 0.8% error.
struct Sketch {
    registers: Vec<u8>,
}

const SKETCH_BITS: u32 = 14;

impl Default for Sketch {
    fn default() -> Self {
        Sketch {
            registers: vec![0; 1 << SKETCH_BITS],
        }
    }
}

impl Sketch {
    fn add(&mut self, value: &str) {
        // Fixed keys: the same value always lands in the same register.
        let mut hasher = std::hash::DefaultHasher::new();
        hasher.write(value.as_bytes());
        let h = hasher.finish();
        let i = (h >> (64 - SKETCH_BITS)) as usize;
        let rest = (h << SKETCH_BITS) | (1 << (SKETCH_BITS - 1));
        let rank = rest.leading_zeros() as u8 + 1;
        if rank > self.registers[i] {
            self.registers[i] = rank;
        }
    }

    fn merge(&mut self, other: &Sketch) {
        for (a, &b) in self.registers.iter_mut().zip(&other.registers) {
            *a = (*a).max(b);
        }
    }

    fn estimate(&self) -> u64 {
        let m = self.registers.len() as f64;
        let alpha = 0.7213 / (1.0 + 1.079 / m);
        let sum: f64 = self.registers.iter().map(|&r| 2f64.powi(-(r as i32))).sum();
        let raw = alpha * m * m / sum;
        let zeros = self.registers.iter().filter(|&&r| r == 0).count();
        let e = if raw <= 2.5 * m && zeros > 0 {
            m * (m / zeros as f64).ln()
        } else {
            raw
        };
        e.round() as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stats_of(values: &[String], parts: usize, top: usize) -> ColumnStats {
        let mut merger = Merger::new(1);
        let size = values.len().div_ceil(parts.max(1)).max(1);
        let chunks: Vec<&[String]> = values.chunks(size).collect();
        // Finish out of order, as threads do.
        for (i, chunk) in chunks.iter().enumerate().rev() {
            let mut c = Counter::new(1);
            for v in *chunk {
                c.push(0, v);
            }
            merger.add(i, c);
        }
        merger.finish(top).pop().unwrap()
    }

    #[test]
    fn counts_numbers_text_and_common_values() {
        let values: Vec<String> = ["10", " 7 ", "", "x", "10", "Apple", "apple", "10", "  "]
            .iter()
            .map(|s| s.to_string())
            .collect();
        for parts in [1, 2, 4, 9] {
            let s = stats_of(&values, parts, 3);
            assert_eq!(s.rows, 9);
            assert_eq!(s.empty, 2);
            assert_eq!(s.numbers, 4);
            assert_eq!(s.min_number, Some(7.0));
            assert_eq!(s.max_number, Some(10.0));
            assert_eq!(s.mean, Some(37.0 / 4.0));
            assert_eq!(s.min_text.as_deref(), Some("10"));
            assert_eq!(s.max_text.as_deref(), Some("x"));
            assert_eq!(s.distinct, 5);
            assert!(s.exact);
            assert!(!s.numeric());
            assert_eq!(
                s.top,
                vec![("10".into(), 3), ("7".into(), 1), ("Apple".into(), 1)]
            );
        }
    }

    #[test]
    fn many_values_trim_but_keep_the_common_ones() {
        // 600,000 different values, and three common ones.
        let mut values = Vec::new();
        for i in 0..600_000u32 {
            values.push(format!("id-{i}"));
            if i % 12 == 0 {
                values.push("common-a".into());
            }
            if i % 15 == 4 {
                values.push("common-b".into());
            }
            if i % 30 == 8 {
                values.push("common-c".into());
            }
        }
        for parts in [1, 4, 16] {
            let s = stats_of(&values, parts, 3);
            assert_eq!(s.rows, values.len() as u64);
            assert!(!s.exact, "more different values than are counted exactly");
            let names: Vec<&str> = s.top.iter().map(|(v, _)| v.as_str()).collect();
            assert_eq!(names, ["common-a", "common-b", "common-c"]);
            // Counts can only be low, and by little for values this common.
            for ((_, got), want) in s.top.iter().zip([50_000, 40_000, 20_000]) {
                assert!(*got <= want && *got * 100 >= want * 99, "{got} for {want}");
            }
            let want = 600_003f64;
            let error = (s.distinct as f64 - want).abs() / want;
            assert!(error < 0.03, "estimated {} different values", s.distinct);
        }

        // Fewer different values: exact.
        let few = &values[..200_000];
        let s = stats_of(few, 4, 1);
        assert!(s.exact);
        let want: std::collections::HashSet<&String> = few.iter().collect();
        assert_eq!(s.distinct, want.len() as u64);
        assert_eq!(s.top[0].0, "common-a");
    }

    #[test]
    fn sketch_estimates() {
        for n in [10u64, 1_000, 30_000, 1_000_000] {
            let mut s = Sketch::default();
            for i in 0..n {
                s.add(&format!("value {i}"));
            }
            let error = (s.estimate() as f64 - n as f64).abs() / n as f64;
            assert!(error < 0.03, "{n}: estimated {}", s.estimate());
        }
    }
}
