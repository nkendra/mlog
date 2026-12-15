//! `LineSet`: an ordered set of line numbers that stays small however many lines it holds.
//!
//! A search over a billion-line file can match a handful of lines or most of them. A plain
//! `Vec<u64>` would need 8 GB for the latter. `LineSet` splits line numbers into blocks of
//! 65,536 and stores each block as a sorted array of 16-bit offsets while it is sparse, or as a
//! bitmap (8 KiB) once it is dense: at most 2 bytes per line held, or 1 bit per line in range,
//! whichever is less. Blocks keep running counts, so `nth` (the i-th line, for drawing row i
//! of a filtered view) and `rank` (how many lines come before a line, to find a line's row) are
//! two binary searches plus a short scan.
//!
//! Sets are built by appending lines in increasing order, which is how searches produce them.

/// Lines per block.
const BLOCK_LEN: u64 = 1 << 16;
/// Above this many entries, a block becomes a bitmap (4096 × 2 bytes = 8 KiB = the bitmap).
const ARRAY_MAX: usize = 4096;
const WORDS: usize = (BLOCK_LEN / 64) as usize;

#[derive(Clone, Debug)]
enum Container {
    /// Sorted offsets within the block.
    Array(Vec<u16>),
    /// One bit per line of the block, and how many are set.
    Bitmap(Box<[u64; WORDS]>, u32),
}

impl Container {
    fn last(&self) -> u16 {
        match self {
            Container::Array(a) => *a.last().expect("blocks are never empty"),
            Container::Bitmap(words, _) => {
                let (i, w) = words
                    .iter()
                    .enumerate()
                    .rev()
                    .find(|(_, w)| **w != 0)
                    .expect("blocks are never empty");
                (i * 64 + 63 - w.leading_zeros() as usize) as u16
            }
        }
    }

    fn first(&self) -> u16 {
        match self {
            Container::Array(a) => a[0],
            Container::Bitmap(words, _) => {
                let (i, w) = words
                    .iter()
                    .enumerate()
                    .find(|(_, w)| **w != 0)
                    .expect("blocks are never empty");
                (i * 64 + w.trailing_zeros() as usize) as u16
            }
        }
    }

    /// Adds `low`, which must be greater than every entry.
    fn push(&mut self, low: u16) {
        match self {
            Container::Array(a) => {
                a.push(low);
                if a.len() > ARRAY_MAX {
                    let mut words = Box::new([0u64; WORDS]);
                    for &v in a.iter() {
                        words[v as usize / 64] |= 1 << (v % 64);
                    }
                    *self = Container::Bitmap(words, a.len() as u32);
                }
            }
            Container::Bitmap(words, n) => {
                words[low as usize / 64] |= 1 << (low % 64);
                *n += 1;
            }
        }
    }

    /// Adds every offset in `from..=to`, all greater than every entry.
    fn push_range(&mut self, from: u16, to: u16) {
        let count = usize::from(to - from) + 1;
        if let Container::Array(a) = self
            && a.len() + count <= ARRAY_MAX
        {
            a.extend(from..=to);
            return;
        }
        if let Container::Array(a) = self {
            let mut words = Box::new([0u64; WORDS]);
            for &v in a.iter() {
                words[v as usize / 64] |= 1 << (v % 64);
            }
            *self = Container::Bitmap(words, a.len() as u32);
        }
        let Container::Bitmap(words, n) = self else {
            unreachable!()
        };
        let (from, to) = (usize::from(from), usize::from(to));
        let (first_word, last_word) = (from / 64, to / 64);
        for w in first_word..=last_word {
            let lo = if w == first_word { from % 64 } else { 0 };
            let hi = if w == last_word { to % 64 } else { 63 };
            let mask = if hi - lo == 63 {
                u64::MAX
            } else {
                ((1u64 << (hi - lo + 1)) - 1) << lo
            };
            words[w] |= mask;
        }
        *n += count as u32;
    }

    fn contains(&self, low: u16) -> bool {
        match self {
            Container::Array(a) => a.binary_search(&low).is_ok(),
            Container::Bitmap(words, _) => words[low as usize / 64] & (1 << (low % 64)) != 0,
        }
    }

    /// Entries less than `low`.
    fn rank(&self, low: u16) -> u64 {
        match self {
            Container::Array(a) => a.partition_point(|&v| v < low) as u64,
            Container::Bitmap(words, _) => {
                let word = low as usize / 64;
                let full: u64 = words[..word]
                    .iter()
                    .map(|w| u64::from(w.count_ones()))
                    .sum();
                let partial = words[word] & ((1u64 << (low % 64)) - 1);
                full + u64::from(partial.count_ones())
            }
        }
    }

    /// The `i`-th entry.
    fn nth(&self, i: u64) -> u16 {
        match self {
            Container::Array(a) => a[i as usize],
            Container::Bitmap(words, _) => {
                let mut left = i;
                for (w, &bits) in words.iter().enumerate() {
                    let ones = u64::from(bits.count_ones());
                    if left < ones {
                        // Clear the lowest `left` set bits, then take the lowest remaining.
                        let mut b = bits;
                        for _ in 0..left {
                            b &= b - 1;
                        }
                        return (w * 64 + b.trailing_zeros() as usize) as u16;
                    }
                    left -= ones;
                }
                unreachable!("nth past the end of a block")
            }
        }
    }

    fn for_each(&self, mut f: impl FnMut(u16)) {
        match self {
            Container::Array(a) => a.iter().copied().for_each(f),
            Container::Bitmap(words, _) => {
                for (w, &bits) in words.iter().enumerate() {
                    let mut b = bits;
                    while b != 0 {
                        f((w * 64 + b.trailing_zeros() as usize) as u16);
                        b &= b - 1;
                    }
                }
            }
        }
    }

    fn len(&self) -> u64 {
        match self {
            Container::Array(a) => a.len() as u64,
            Container::Bitmap(_, n) => u64::from(*n),
        }
    }

    /// Entries less than `low`, in order.
    fn below(&self, low: u16) -> Vec<u16> {
        match self {
            Container::Array(a) => a.iter().copied().take_while(|&v| v < low).collect(),
            Container::Bitmap(words, _) => (0..low)
                .filter(|&v| words[v as usize / 64] & (1 << (v % 64)) != 0)
                .collect(),
        }
    }

    fn memory_bytes(&self) -> usize {
        match self {
            Container::Array(a) => a.capacity() * 2,
            Container::Bitmap(..) => WORDS * 8,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct LineSet {
    /// Block number (line / 65,536) of each block, increasing.
    keys: Vec<u64>,
    containers: Vec<Container>,
    /// Lines held in all blocks before each block.
    before: Vec<u64>,
    len: u64,
}

impl LineSet {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn first(&self) -> Option<u64> {
        let c = self.containers.first()?;
        Some(self.keys[0] * BLOCK_LEN + u64::from(c.first()))
    }

    pub fn last(&self) -> Option<u64> {
        let c = self.containers.last()?;
        Some(self.keys[self.keys.len() - 1] * BLOCK_LEN + u64::from(c.last()))
    }

    /// Adds `line`. Lines must be added in increasing order; a line not greater than the last
    /// one is ignored.
    pub fn push(&mut self, line: u64) {
        if self.last().is_some_and(|last| line <= last) {
            return;
        }
        let (key, low) = (line / BLOCK_LEN, (line % BLOCK_LEN) as u16);
        match self.keys.last() {
            Some(&k) if k == key => self.containers.last_mut().unwrap().push(low),
            _ => {
                self.keys.push(key);
                self.before.push(self.len);
                self.containers.push(Container::Array(vec![low]));
            }
        }
        self.len += 1;
    }

    /// Adds every line of `other`, whose lines must all come after this set's.
    pub fn append(&mut self, other: LineSet) {
        let mut blocks = other.keys.into_iter().zip(other.containers);
        if let Some((key, container)) = blocks.next() {
            if self.keys.last() == Some(&key) {
                container.for_each(|low| self.push(key * BLOCK_LEN + u64::from(low)));
            } else {
                self.push_block(key, container);
            }
        }
        for (key, container) in blocks {
            self.push_block(key, container);
        }
    }

    fn push_block(&mut self, key: u64, container: Container) {
        debug_assert!(self.keys.last().is_none_or(|&k| k < key));
        self.keys.push(key);
        self.before.push(self.len);
        self.len += container.len();
        self.containers.push(container);
    }

    /// Adds every line in `range`, which must start after the last line.
    pub fn push_range(&mut self, range: std::ops::Range<u64>) {
        let mut start = range.start;
        if let Some(last) = self.last() {
            start = start.max(last + 1);
        }
        while start < range.end {
            let key = start / BLOCK_LEN;
            let block_end = ((key + 1) * BLOCK_LEN).min(range.end);
            let (from, to) = (
                (start % BLOCK_LEN) as u16,
                ((block_end - 1) % BLOCK_LEN) as u16,
            );
            match self.keys.last() {
                Some(&k) if k == key => self.containers.last_mut().unwrap().push_range(from, to),
                _ => {
                    self.keys.push(key);
                    self.before.push(self.len);
                    let mut c = Container::Array(Vec::new());
                    c.push_range(from, to);
                    self.containers.push(c);
                }
            }
            self.len += block_end - start;
            start = block_end;
        }
    }

    pub fn contains(&self, line: u64) -> bool {
        let key = line / BLOCK_LEN;
        match self.keys.binary_search(&key) {
            Ok(b) => self.containers[b].contains((line % BLOCK_LEN) as u16),
            Err(_) => false,
        }
    }

    /// How many lines in the set are less than `line`.
    pub fn rank(&self, line: u64) -> u64 {
        let key = line / BLOCK_LEN;
        let b = self.keys.partition_point(|&k| k < key);
        if b == self.keys.len() {
            return self.len;
        }
        if self.keys[b] == key {
            self.before[b] + self.containers[b].rank((line % BLOCK_LEN) as u16)
        } else {
            self.before[b]
        }
    }

    /// The `i`-th line (zero-based), if there is one.
    pub fn nth(&self, i: u64) -> Option<u64> {
        if i >= self.len {
            return None;
        }
        let b = self.before.partition_point(|&n| n <= i) - 1;
        let low = self.containers[b].nth(i - self.before[b]);
        Some(self.keys[b] * BLOCK_LEN + u64::from(low))
    }

    /// A copy holding only the lines before `line`.
    pub fn truncated(&self, line: u64) -> LineSet {
        let key = line / BLOCK_LEN;
        // Blocks wholly before `line` are copied as they are.
        let whole = self.keys.partition_point(|&k| k < key);
        let mut out = LineSet {
            keys: self.keys[..whole].to_vec(),
            containers: self.containers[..whole].to_vec(),
            before: self.before[..whole].to_vec(),
            len: self.before.get(whole).copied().unwrap_or(self.len),
        };
        if self.keys.get(whole) == Some(&key) {
            for low in self.containers[whole].below((line % BLOCK_LEN) as u16) {
                out.push(key * BLOCK_LEN + u64::from(low));
            }
        }
        out
    }

    /// Heap memory used, in bytes.
    pub fn memory_bytes(&self) -> usize {
        self.keys.capacity() * 8
            + self.before.capacity() * 8
            + self.containers.capacity() * std::mem::size_of::<Container>()
            + self
                .containers
                .iter()
                .map(Container::memory_bytes)
                .sum::<usize>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::collections::BTreeSet;

    fn check(set: &LineSet, model: &BTreeSet<u64>) {
        let all: Vec<u64> = model.iter().copied().collect();
        assert_eq!(set.len(), all.len() as u64);
        assert_eq!(set.first(), all.first().copied());
        assert_eq!(set.last(), all.last().copied());
        // Every entry of small sets; a spread of entries (with neighbours) of big ones.
        let step = (all.len() / 3000).max(1);
        for (i, &line) in all.iter().enumerate().filter(|(i, _)| i % step < 2) {
            assert_eq!(set.nth(i as u64), Some(line), "nth({i})");
            assert_eq!(set.rank(line), i as u64, "rank({line})");
            assert!(set.contains(line));
        }
        assert_eq!(set.nth(all.len() as u64), None);
    }

    #[test]
    fn sparse_dense_and_ranges() {
        let mut set = LineSet::new();
        let mut model = BTreeSet::new();
        for line in (0..200_000).step_by(7) {
            set.push(line);
            model.insert(line);
        }
        // Dense: every line of several blocks, through push_range.
        set.push_range(300_000..500_000);
        model.extend(300_000..500_000);
        set.push(1_000_000_000_000);
        model.insert(1_000_000_000_000);
        check(&set, &model);
        assert!(!set.contains(1));
        assert_eq!(set.rank(400_000), model.range(..400_000).count() as u64);
        assert_eq!(set.rank(u64::MAX), set.len());
        // A fully dense million lines fits in about 2 MB, not 8.
        let mut dense = LineSet::new();
        dense.push_range(0..1_000_000);
        assert!(dense.memory_bytes() < 200_000, "{}", dense.memory_bytes());
    }

    #[test]
    fn truncation() {
        let mut set = LineSet::new();
        set.push_range(0..100_000);
        set.push(150_000);
        set.push(150_001);
        let cut = set.truncated(150_001);
        assert_eq!(cut.len(), 100_001);
        assert_eq!(cut.last(), Some(150_000));
        let none = set.truncated(0);
        assert!(none.is_empty());
        let all = set.truncated(u64::MAX);
        assert_eq!(all.len(), set.len());
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]

        #[test]
        fn matches_a_btreeset(steps in prop::collection::vec((1u64..9000, 0u64..3, 1u64..6000), 1..60)) {
            // Gaps of various sizes, sometimes followed by a run, crossing block edges.
            let mut set = LineSet::new();
            let mut model = BTreeSet::new();
            let mut line = 0u64;
            for (gap, kind, run) in steps {
                line += gap;
                if kind == 0 {
                    set.push_range(line..line + run);
                    model.extend(line..line + run);
                    line += run;
                } else {
                    set.push(line);
                    model.insert(line);
                }
            }
            check(&set, &model);
            let cut_at = line / 2;
            let cut = set.truncated(cut_at);
            let model_cut: BTreeSet<u64> = model.range(..cut_at).copied().collect();
            check(&cut, &model_cut);
        }
    }
}
