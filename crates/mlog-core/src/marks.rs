//! Marks: lines the user picked out. Marked lines always appear in the filtered view, merged in
//! file order with the search matches (`docs/features.md`, Marks).

use std::collections::BTreeSet;

use crate::search::MatchSet;

/// The marked lines of one file. Marks are made by hand, so there are few of them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Marks {
    lines: BTreeSet<u64>,
}

impl Marks {
    pub fn from_lines(lines: impl IntoIterator<Item = u64>) -> Marks {
        Marks {
            lines: lines.into_iter().collect(),
        }
    }

    /// Marks `line`, or unmarks it if it was marked. Returns true if it is now marked.
    pub fn toggle(&mut self, line: u64) -> bool {
        if self.lines.remove(&line) {
            false
        } else {
            self.lines.insert(line);
            true
        }
    }

    /// Marks `line`. Returns false if it was already marked.
    pub fn insert(&mut self, line: u64) -> bool {
        self.lines.insert(line)
    }

    pub fn contains(&self, line: u64) -> bool {
        self.lines.contains(&line)
    }

    pub fn len(&self) -> usize {
        self.lines.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    pub fn clear(&mut self) {
        self.lines.clear();
    }

    pub fn iter(&self) -> impl DoubleEndedIterator<Item = u64> + '_ {
        self.lines.iter().copied()
    }

    /// The first mark after `line`.
    pub fn next_after(&self, line: u64) -> Option<u64> {
        self.lines.range(line.saturating_add(1)..).next().copied()
    }

    /// The last mark before `line`.
    pub fn prev_before(&self, line: u64) -> Option<u64> {
        self.lines.range(..line).next_back().copied()
    }

    /// Marks in `from..to`, for the overview bar.
    pub fn any_in(&self, from: u64, to: u64) -> bool {
        self.lines.range(from..to).next().is_some()
    }
}

/// The lines of a filtered view: search matches and marked lines, in file order, each once.
#[derive(Clone, Default)]
pub struct Filtered {
    matches: Option<MatchSet>,
    /// Marked lines that aren't matches, in order.
    extra: Vec<u64>,
}

impl Filtered {
    pub fn new(matches: Option<MatchSet>, marks: &Marks) -> Filtered {
        let extra = marks
            .iter()
            .filter(|&line| !matches.as_ref().is_some_and(|m| m.contains(line)))
            .collect();
        Filtered { matches, extra }
    }

    pub fn matches(&self) -> Option<&MatchSet> {
        self.matches.as_ref()
    }

    fn match_count(&self) -> u64 {
        self.matches.as_ref().map_or(0, MatchSet::len)
    }

    fn match_rank(&self, line: u64) -> u64 {
        self.matches.as_ref().map_or(0, |m| m.rank(line))
    }

    pub fn len(&self) -> u64 {
        self.match_count() + self.extra.len() as u64
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The number of lines in the view before `line`.
    pub fn rank(&self, line: u64) -> u64 {
        self.match_rank(line) + self.extra.partition_point(|&e| e < line) as u64
    }

    /// The line in row `i`.
    pub fn nth(&self, i: u64) -> Option<u64> {
        if i >= self.len() {
            return None;
        }
        // An extra line's row is the matches before it plus the extras before it. Rows rise
        // with j, so the extras at rows before i are a prefix.
        let row_of = |j: usize| self.match_rank(self.extra[j]) + j as u64;
        let (mut lo, mut hi) = (0, self.extra.len());
        while lo < hi {
            let mid = (lo + hi) / 2;
            if row_of(mid) < i {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        // `lo` extras come before row i.
        if lo < self.extra.len() && row_of(lo) == i {
            return Some(self.extra[lo]);
        }
        self.matches.as_ref()?.nth(i - lo as u64)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::lineset::LineSet;

    fn match_set(lines: &[u64]) -> MatchSet {
        let mut set = LineSet::default();
        for &l in lines {
            set.push(l);
        }
        let mut m = MatchSet::default();
        m.insert(0, Arc::new(set));
        m
    }

    #[test]
    fn toggling_and_stepping() {
        let mut marks = Marks::default();
        assert!(marks.toggle(10));
        assert!(marks.toggle(3));
        assert!(marks.toggle(7));
        assert!(!marks.toggle(7));
        assert_eq!(marks.iter().collect::<Vec<_>>(), [3, 10]);
        assert_eq!(marks.next_after(3), Some(10));
        assert_eq!(marks.next_after(10), None);
        assert_eq!(marks.prev_before(10), Some(3));
        assert_eq!(marks.prev_before(3), None);
        assert!(marks.any_in(0, 4));
        assert!(!marks.any_in(4, 10));
    }

    #[test]
    fn filtered_merges_matches_and_marks() {
        let matches = match_set(&[2, 5, 9, 20]);
        let marks = Marks::from_lines([0, 5, 6, 30]);
        let f = Filtered::new(Some(matches), &marks);
        let expected = [0, 2, 5, 6, 9, 20, 30];
        assert_eq!(f.len(), expected.len() as u64);
        for (i, &line) in expected.iter().enumerate() {
            assert_eq!(f.nth(i as u64), Some(line), "row {i}");
            assert_eq!(f.rank(line), i as u64, "line {line}");
        }
        assert_eq!(f.nth(7), None);
        assert_eq!(f.rank(100), 7);

        // Marks alone.
        let f = Filtered::new(None, &marks);
        assert_eq!(
            (0..4).map(|i| f.nth(i).unwrap()).collect::<Vec<_>>(),
            [0, 5, 6, 30]
        );
        // Matches alone.
        let f = Filtered::new(Some(match_set(&[1, 4])), &Marks::default());
        assert_eq!(f.nth(1), Some(4));
        assert!(Filtered::default().is_empty());
    }
}
