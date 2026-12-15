//! View logic shared by the GUI's scrolling views, kept free of GUI types so it can be unit
//! tested: the vertical position, vi-style key counts, and text selection.
//!
//! Positions are in rows. A row is a line of the file in the main view, or one entry of a
//! filtered view. Row positions are `f64`, not egui's `f32`: at 16 px per row, `f32` can no
//! longer tell neighbouring rows apart beyond about ten million rows (decision D3).

use std::ops::Range;

/// The vertical position of a view: which row is at the top, and how far it is scrolled.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Viewport {
    /// The row at the top edge, with a fractional part for smooth scrolling.
    pub top: f64,
    /// Rows in the view's content.
    pub rows: u64,
    /// How many rows fit on screen, possibly fractional.
    pub visible: f64,
}

impl Viewport {
    /// Updates the content and screen size, keeping the position valid.
    pub fn resize(&mut self, rows: u64, visible: f64) {
        self.rows = rows;
        self.visible = visible.max(1.0);
        self.clamp();
    }

    /// The largest `top` that still fills the screen: the last row sits at the bottom edge.
    pub fn max_top(&self) -> f64 {
        (self.rows as f64 - self.visible).max(0.0)
    }

    pub fn clamp(&mut self) {
        self.top = self.top.clamp(0.0, self.max_top());
    }

    pub fn scroll_by(&mut self, rows: f64) {
        self.top += rows;
        self.clamp();
    }

    pub fn to_start(&mut self) {
        self.top = 0.0;
    }

    pub fn to_end(&mut self) {
        self.top = self.max_top();
    }

    /// True if the last row is on screen.
    pub fn at_end(&self) -> bool {
        self.top >= self.max_top() - 0.01
    }

    /// The first row at least partly on screen.
    pub fn first_row(&self) -> u64 {
        self.top.floor() as u64
    }

    /// How many rows to draw from [`first_row`](Self::first_row), counting partial rows.
    pub fn rows_to_draw(&self) -> u64 {
        let end = (self.top + self.visible).ceil() as u64;
        end.min(self.rows).saturating_sub(self.first_row())
    }

    /// Scrolls the least distance that brings `row` fully on screen.
    pub fn ensure_visible(&mut self, row: u64) {
        let row = row as f64;
        if row < self.top {
            self.top = row;
        } else if row + 1.0 > self.top + self.visible {
            self.top = row + 1.0 - self.visible;
        }
        self.clamp();
    }

    /// Puts `row` near the middle of the screen, as after a jump.
    pub fn center_on(&mut self, row: u64) {
        self.top = (row as f64 - (self.visible / 2.0).floor()).max(0.0);
        self.clamp();
    }

    /// Scrollbar position, from 0 (top) to 1 (end).
    pub fn fraction(&self) -> f64 {
        let max = self.max_top();
        if max <= 0.0 { 0.0 } else { self.top / max }
    }

    pub fn set_fraction(&mut self, fraction: f64) {
        self.top = fraction.clamp(0.0, 1.0) * self.max_top();
        self.clamp();
    }

    /// Scrollbar thumb length as a share of the track. Never too small to grab: the caller
    /// applies a minimum in pixels.
    pub fn thumb_share(&self) -> f64 {
        if self.rows == 0 {
            1.0
        } else {
            (self.visible / self.rows as f64).min(1.0)
        }
    }
}

/// The count typed before a vi-style command, as in `25j` or `100g`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KeyCount {
    value: Option<u64>,
}

impl KeyCount {
    /// Adds a typed digit. Returns false for anything else.
    pub fn push(&mut self, c: char) -> bool {
        let Some(digit) = c.to_digit(10) else {
            return false;
        };
        // A leading 0 is not a count (vi uses `0` for "start of line").
        if self.value.is_none() && digit == 0 {
            return false;
        }
        let value = self.value.unwrap_or(0);
        self.value = Some(value.saturating_mul(10).saturating_add(u64::from(digit)));
        true
    }

    /// The count, if one was typed, and resets it.
    pub fn take(&mut self) -> Option<u64> {
        self.value.take()
    }

    pub fn peek(&self) -> Option<u64> {
        self.value
    }

    pub fn clear(&mut self) {
        self.value = None;
    }
}

/// A position in a view's text: a row and a character index within it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TextPos {
    pub row: u64,
    /// Index in characters (not bytes) of the displayed text.
    pub col: usize,
}

impl TextPos {
    pub fn new(row: u64, col: usize) -> Self {
        TextPos { row, col }
    }
}

/// Selected text, from where the drag started (`anchor`) to where it is now (`head`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection {
    pub anchor: TextPos,
    pub head: TextPos,
}

impl Selection {
    pub fn new(at: TextPos) -> Self {
        Selection {
            anchor: at,
            head: at,
        }
    }

    /// Start and end, in order. The end is exclusive.
    pub fn ordered(&self) -> (TextPos, TextPos) {
        if self.anchor <= self.head {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }

    pub fn is_empty(&self) -> bool {
        self.anchor == self.head
    }

    pub fn first_row(&self) -> u64 {
        self.ordered().0.row
    }

    pub fn last_row(&self) -> u64 {
        self.ordered().1.row
    }

    /// The characters selected in `row`, whose text has `len` characters. A selection that
    /// continues onto the next row includes the row's end, reported as `len + 1` so the caller
    /// can draw the newline as selected.
    pub fn cols_in_row(&self, row: u64, len: usize) -> Option<Range<usize>> {
        if self.is_empty() {
            return None;
        }
        let (start, end) = self.ordered();
        if row < start.row || row > end.row {
            return None;
        }
        let from = if row == start.row {
            start.col.min(len)
        } else {
            0
        };
        let to = if row == end.row {
            end.col.min(len)
        } else {
            len + 1
        };
        (from < to).then_some(from..to)
    }
}

/// Builds the text of a selection from its rows' texts, `rows[0]` being the first selected
/// row. Rows are joined with `\n`.
pub fn selection_text(selection: &Selection, rows: &[String]) -> String {
    let (start, end) = selection.ordered();
    let mut out = String::new();
    for (i, text) in rows.iter().enumerate() {
        let row = start.row + i as u64;
        if row > end.row {
            break;
        }
        let len = text.chars().count();
        let from = if row == start.row {
            start.col.min(len)
        } else {
            0
        };
        let to = if row == end.row {
            end.col.min(len)
        } else {
            len
        };
        out.extend(text.chars().skip(from).take(to.saturating_sub(from)));
        if row < end.row {
            out.push('\n');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(rows: u64, visible: f64) -> Viewport {
        let mut v = Viewport::default();
        v.resize(rows, visible);
        v
    }

    #[test]
    fn scrolling_stays_in_range() {
        let mut v = view(100, 10.0);
        assert_eq!(v.max_top(), 90.0);
        v.scroll_by(-5.0);
        assert_eq!(v.top, 0.0);
        v.scroll_by(1000.0);
        assert_eq!(v.top, 90.0);
        assert!(v.at_end());
        assert_eq!(v.first_row(), 90);
        assert_eq!(v.rows_to_draw(), 10);

        // Fewer rows than fit: never scrolls.
        let mut short = view(3, 10.0);
        short.scroll_by(5.0);
        assert_eq!(short.top, 0.0);
        assert!(short.at_end());
        assert_eq!(short.rows_to_draw(), 3);
    }

    #[test]
    fn partial_rows_are_drawn() {
        let mut v = view(100, 10.5);
        v.top = 4.5;
        assert_eq!(v.first_row(), 4);
        assert_eq!(v.rows_to_draw(), 11); // rows 4..15, both ends partly visible
    }

    #[test]
    fn ensure_visible_moves_the_least() {
        let mut v = view(1000, 20.0);
        v.top = 100.0;
        v.ensure_visible(110);
        assert_eq!(v.top, 100.0);
        v.ensure_visible(125);
        assert_eq!(v.top, 106.0); // row 125 is now the last row on screen
        v.ensure_visible(50);
        assert_eq!(v.top, 50.0);
        v.center_on(500);
        assert_eq!(v.top, 490.0);
        v.center_on(2);
        assert_eq!(v.top, 0.0);
    }

    #[test]
    fn huge_row_counts_keep_row_precision() {
        // A billion rows: f64 still addresses single rows exactly.
        let mut v = view(1_000_000_000, 40.0);
        v.set_fraction(0.5);
        let row = v.first_row();
        v.scroll_by(1.0);
        assert_eq!(v.first_row(), row + 1);
        v.to_end();
        assert_eq!(v.first_row(), 1_000_000_000 - 40);
        assert!((v.fraction() - 1.0).abs() < 1e-12);
        assert!(v.thumb_share() < 1e-6);
    }

    #[test]
    fn key_counts() {
        let mut count = KeyCount::default();
        assert!(!count.push('0'));
        assert!(count.push('2'));
        assert!(count.push('0'));
        assert!(!count.push('j'));
        assert_eq!(count.peek(), Some(20));
        assert_eq!(count.take(), Some(20));
        assert_eq!(count.take(), None);
        for _ in 0..30 {
            count.push('9');
        }
        assert_eq!(count.take(), Some(u64::MAX));
    }

    #[test]
    fn selections() {
        let mut sel = Selection::new(TextPos::new(5, 3));
        assert!(sel.is_empty());
        assert_eq!(sel.cols_in_row(5, 10), None);

        sel.head = TextPos::new(3, 2); // dragged upwards
        assert_eq!(sel.ordered(), (TextPos::new(3, 2), TextPos::new(5, 3)));
        assert_eq!(sel.cols_in_row(2, 10), None);
        assert_eq!(sel.cols_in_row(3, 10), Some(2..11)); // to the end, newline included
        assert_eq!(sel.cols_in_row(4, 0), Some(0..1)); // empty middle row: just the newline
        assert_eq!(sel.cols_in_row(5, 10), Some(0..3));
        assert_eq!(sel.cols_in_row(5, 1), Some(0..1)); // column past a short row's end

        let rows = ["abcdef".to_string(), String::new(), "xyz123".to_string()];
        assert_eq!(selection_text(&sel, &rows), "cdef\n\nxyz");

        let one_row = Selection {
            anchor: TextPos::new(0, 1),
            head: TextPos::new(0, 4),
        };
        assert_eq!(
            selection_text(&one_row, &["h\u{e9}llo".to_string()]),
            "\u{e9}ll"
        );
    }
}
