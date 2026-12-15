//! `LogView`: the scrolling view of rows used by the main view (every line of the file) and,
//! from M3, the filtered view (matching lines only).
//!
//! egui's own `ScrollArea` positions content in `f32` pixels, which can't address single rows in
//! files with hundreds of millions of lines. This view keeps its position in rows as `f64`
//! (`mlog_core::view::Viewport`), draws only the visible rows, and paints its own scrollbars
//! (`docs/architecture.md`, section 6, decision D3).

use std::sync::Arc;

use eframe::egui::{
    Align2, Color32, CornerRadius, CursorIcon, Event, EventFilter, FontId, Galley, Id, Key, Pos2,
    Rect, Sense, Stroke, StrokeKind, TextFormat, Ui, Vec2, text::CCursor, text::LayoutJob,
};
use mlog_core::highlight::{Highlighters, LineStyle, Rgb};
use mlog_core::marks::Marks;
use mlog_core::search::Matcher;
use mlog_core::view::{KeyCount, Selection, TextPos, Viewport, selection_text};

use crate::format;

/// Lines are laid out up to this many bytes; the rest is shown in the detail pane (D6).
pub const MAX_LAYOUT_BYTES: usize = 64 * 1024;
/// The most text "Copy" puts on the clipboard.
pub const MAX_COPY_BYTES: usize = 64 * 1024 * 1024;

const SCROLLBAR: f32 = 10.0;
const MIN_THUMB: f32 = 24.0;
const GUTTER_PAD: f32 = 8.0;
const TEXT_PAD: f32 = 6.0;
/// The colour of marks, in the gutter and the overview bar.
pub const MARK_COLOR: Color32 = Color32::from_rgb(0x3d, 0x8b, 0xfd);

pub fn color(rgb: Rgb) -> Color32 {
    Color32::from_rgb(rgb.0, rgb.1, rgb.2)
}

/// Near-black or near-white, whichever reads better on `bg`.
pub fn contrast(bg: Rgb) -> Color32 {
    let luma = 0.299 * f32::from(bg.0) + 0.587 * f32::from(bg.1) + 0.114 * f32::from(bg.2);
    if luma > 140.0 {
        Color32::from_rgb(0x14, 0x14, 0x14)
    } else {
        Color32::from_rgb(0xee, 0xee, 0xee)
    }
}

/// The text colour for a line: the highlighter's, or one that reads on its background, or
/// the theme's.
fn line_color(style: Option<LineStyle>, theme: Color32) -> Color32 {
    match style {
        Some(LineStyle {
            foreground: Some(fg),
            ..
        }) => color(fg),
        Some(LineStyle {
            background: Some(bg),
            ..
        }) => contrast(bg),
        _ => theme,
    }
}

/// One row ready to draw.
#[derive(Clone, Debug)]
pub struct Row {
    /// Zero-based line number in the file.
    pub line: u64,
    pub text: String,
    /// Bytes in the full line, when `text` holds only its start.
    pub truncated_from: Option<u64>,
}

/// Where a view's rows come from.
pub trait RowSource {
    fn row_count(&self) -> u64;
    /// Rows `first..first + count` (fewer at the end).
    fn rows(&self, first: u64, count: u64) -> Vec<Row>;
    /// The longest line, in bytes, for the horizontal scroll range.
    fn longest_line(&self) -> u64;
    /// The row that shows `line`, or the nearest row to it.
    fn row_for_line(&self, line: u64) -> u64;
    /// Lines in the file (not rows in the view), for jumps to a line number.
    fn line_count(&self) -> u64;
    /// The largest line number shown, for the gutter width.
    fn last_line(&self) -> u64;
}

/// Text to highlight wherever it appears in a row.
#[derive(Clone)]
pub struct Highlight {
    pub matcher: Arc<Matcher>,
    pub foreground: Color32,
    pub background: Color32,
}

/// Decorations for the rows of a view.
#[derive(Clone, Default)]
pub struct Decor {
    /// Matches to colour within lines. Later highlights win where they overlap.
    pub highlights: Vec<Highlight>,
    /// Whole-line colours.
    pub lines: Option<Arc<Highlighters>>,
    /// Marked lines, shown with a bullet in the gutter.
    pub marks: Option<Arc<Marks>>,
}

/// What the user did in a view during one frame, for the owner to act on.
#[derive(Debug, Default)]
pub struct ViewResponse {
    /// A status message, such as "Copied 12 lines".
    pub message: Option<String>,
    /// The user asked to go to a line by number (`g` with no count opens the dialog).
    pub open_goto: bool,
    /// The user typed `f`.
    pub toggle_follow: bool,
    /// The current row changed because of the user (a click or a key).
    pub cursor_moved: bool,
    /// The user typed `/`.
    pub open_quick_find: bool,
    /// `n` (true, forward) or `N` (false, backward): repeat the last Quick Find.
    pub find_again: Option<bool>,
    /// `*` (true) or `#` (false): find the selected text forward or backward.
    pub find_selection: Option<(String, bool)>,
    /// Mark or unmark this line (a click on the gutter bullet, or `m`).
    pub toggle_mark: Option<u64>,
    /// `]` (true) or `[` (false): go to the next or previous mark.
    pub goto_mark: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Drag {
    Text,
    VThumb { grab: f32 },
    HThumb { grab: f32 },
}

/// Everything a view remembers between frames.
#[derive(Debug, Default)]
pub struct LogViewState {
    pub viewport: Viewport,
    /// Horizontal scroll, in points.
    pub h_offset: f32,
    /// The current row: highlighted, moved by the arrow keys, used by `n`/`N` and copy.
    pub cursor: Option<u64>,
    pub selection: Option<Selection>,
    /// Stick to the end as rows are added (`tail -f`).
    pub follow: bool,
    count: KeyCount,
    drag: Option<Drag>,
    /// A line the user asked for that isn't indexed yet. The jump happens when it is.
    pub pending_goto: Option<u64>,
    /// A row to scroll to the top once it exists, as when a file's position is restored.
    pub pending_top: Option<u64>,
    /// Ask for keyboard focus on the next frame.
    pub want_focus: bool,
}

impl LogViewState {
    /// A new view that takes keyboard focus when first shown.
    pub fn focused() -> Self {
        LogViewState {
            want_focus: true,
            ..Default::default()
        }
    }

    /// Resets the position, as after the file was reloaded.
    pub fn reset(&mut self) {
        let follow = self.follow;
        *self = LogViewState {
            follow,
            want_focus: self.want_focus,
            ..Default::default()
        };
    }

    /// Makes `row` current and scrolls it to the middle of the view.
    pub fn jump_to_row(&mut self, row: u64) {
        self.cursor = Some(row);
        self.selection = None;
        self.viewport.center_on(row);
    }

    /// Jumps to a zero-based line, now if it is indexed, or as soon as it is.
    pub fn goto_line(&mut self, line: u64, rows: &dyn RowSource) {
        if line < rows.line_count() {
            self.pending_goto = None;
            let row = rows.row_for_line(line);
            self.jump_to_row(row);
        } else {
            self.pending_goto = Some(line);
        }
    }

    /// The pending count, for the status bar.
    pub fn typed_count(&self) -> Option<u64> {
        self.count.peek()
    }
}

/// Font and spacing for a view.
pub struct ViewStyle {
    pub font: FontId,
    /// Extra height per row, in points.
    pub row_padding: f32,
}

/// Measurements for one frame.
struct Layout {
    full: Rect,
    row_height: f32,
    char_width: f32,
    /// The whole gutter, including the mark column.
    gutter: Rect,
    /// The left part of the gutter, where marks are shown and toggled.
    mark_col: Rect,
    text: Rect,
    vbar: Rect,
    hbar: Rect,
}

/// Draws a view filling the available space, and handles its input.
pub fn show(
    ui: &mut Ui,
    id: Id,
    state: &mut LogViewState,
    rows: &dyn RowSource,
    style: &ViewStyle,
    decor: &Decor,
) -> ViewResponse {
    let mut out = ViewResponse::default();
    let rect = ui.available_rect_before_wrap();
    ui.advance_cursor_after_rect(rect);
    let response = ui.interact(rect, id, Sense::click_and_drag());
    if state.want_focus {
        response.request_focus();
        state.want_focus = false;
    }
    let has_focus = response.has_focus();
    if has_focus {
        ui.memory_mut(|m| {
            m.set_focus_lock_filter(
                id,
                EventFilter {
                    tab: false,
                    horizontal_arrows: true,
                    vertical_arrows: true,
                    escape: true,
                },
            );
        });
    }

    let layout = measure(ui, rect, rows, style);
    let row_count = rows.row_count();
    state
        .viewport
        .resize(row_count, (layout.text.height() / layout.row_height) as f64);
    if let Some(line) = state.pending_goto
        && line < rows.line_count()
    {
        state.goto_line(line, rows);
    }
    if let Some(top) = state.pending_top
        && top < row_count
    {
        state.pending_top = None;
        state.viewport.top = top as f64;
        state.viewport.clamp();
    }
    if state.follow {
        state.viewport.to_end();
    }
    let content_width = rows.longest_line().min(MAX_LAYOUT_BYTES as u64) as f32 * layout.char_width
        + TEXT_PAD * 2.0
        + layout.char_width * 34.0; // room for the "truncated" marker
    let max_h = (content_width - layout.text.width()).max(0.0);

    // Mouse wheel and trackpad.
    if response.hovered() {
        let delta = ui.input(|i| i.smooth_scroll_delta);
        if delta.y != 0.0 {
            state
                .viewport
                .scroll_by(-(delta.y / layout.row_height) as f64);
            if delta.y > 0.0 {
                state.follow = false;
            }
        }
        if delta.x != 0.0 {
            state.h_offset -= delta.x;
        }
    }

    let cursor_before = state.cursor;
    if has_focus {
        handle_keys(ui, state, rows, &layout, max_h, &mut out);
    }
    state.h_offset = state.h_offset.clamp(0.0, max_h);

    // Lay out the visible rows. Hit-testing below needs the galleys.
    let first = state.viewport.first_row();
    let fetched = rows.rows(first, state.viewport.rows_to_draw());
    let text_color = ui.visuals().text_color();
    let styles: Vec<Option<LineStyle>> = fetched
        .iter()
        .map(|row| decor.lines.as_ref().and_then(|h| h.style(&row.text)))
        .collect();
    let window = WindowCols {
        from: (state.h_offset / layout.char_width) as usize,
        cols: (layout.text.width() / layout.char_width).ceil() as usize,
    };
    let galleys: Vec<RowText> = fetched
        .iter()
        .zip(&styles)
        .map(|(row, line_style)| {
            let color = line_color(*line_style, text_color);
            RowText::layout(
                ui,
                &row.text,
                window,
                layout.char_width,
                &style.font,
                color,
                decor,
            )
        })
        .collect();
    let text_x = layout.text.left() + TEXT_PAD - state.h_offset;
    let hit = |pos: Pos2, top: f64| hit_test(pos, top, &layout, first, &galleys, text_x, row_count);

    // Scrollbars take the pointer first.
    let vbar_resp = ui.interact(layout.vbar, id.with("vbar"), Sense::click_and_drag());
    let hbar_resp = ui.interact(layout.hbar, id.with("hbar"), Sense::click_and_drag());
    let vthumb = v_thumb(&layout, &state.viewport);
    let hthumb = h_thumb(&layout, state.h_offset, max_h);
    if let Some(pos) = vbar_resp.interact_pointer_pos() {
        if vbar_resp.drag_started() || vbar_resp.clicked() {
            response.request_focus();
            state.drag = Some(Drag::VThumb {
                grab: if vthumb.contains(pos) {
                    pos.y - vthumb.top()
                } else {
                    vthumb.height() / 2.0
                },
            });
        }
        if let Some(Drag::VThumb { grab }) = state.drag {
            let travel = (layout.vbar.height() - vthumb.height()).max(1.0);
            let fraction = (pos.y - grab - layout.vbar.top()) / travel;
            state.viewport.set_fraction(fraction as f64);
            state.follow = state.follow && state.viewport.at_end();
        }
    }
    if let Some(pos) = hbar_resp.interact_pointer_pos()
        && let Some(hthumb) = hthumb
    {
        if hbar_resp.drag_started() || hbar_resp.clicked() {
            state.drag = Some(Drag::HThumb {
                grab: if hthumb.contains(pos) {
                    pos.x - hthumb.left()
                } else {
                    hthumb.width() / 2.0
                },
            });
        }
        if let Some(Drag::HThumb { grab }) = state.drag {
            let travel = (layout.hbar.width() - hthumb.width()).max(1.0);
            state.h_offset = ((pos.x - grab - layout.hbar.left()) / travel).clamp(0.0, 1.0) * max_h;
        }
    }

    // A click on the mark column marks or unmarks the line.
    if response.clicked()
        && let Some(pos) = response.interact_pointer_pos()
        && layout.mark_col.contains(pos)
    {
        let at = hit(pos, state.viewport.top);
        if let Some(row) = at
            .row
            .checked_sub(first)
            .and_then(|i| fetched.get(i as usize))
        {
            out.toggle_mark = Some(row.line);
        }
    }

    // Clicks and drags in the text select.
    let in_text = |pos: Pos2| {
        (layout.text.contains(pos) || layout.gutter.contains(pos)) && !layout.mark_col.contains(pos)
    };
    if response.is_pointer_button_down_on()
        && state.drag.is_none()
        && let Some(pos) = ui.input(|i| i.pointer.press_origin())
        && in_text(pos)
        && row_count > 0
        && ui.input(|i| i.pointer.primary_pressed())
    {
        response.request_focus();
        let at = hit(pos, state.viewport.top);
        let shift = ui.input(|i| i.modifiers.shift);
        match (&mut state.selection, shift) {
            (Some(sel), true) => sel.head = at,
            _ => state.selection = Some(Selection::new(at)),
        }
        state.cursor = Some(at.row);
        state.drag = Some(Drag::Text);
        state.count.clear();
    }
    if state.drag == Some(Drag::Text)
        && let Some(pos) = ui.input(|i| i.pointer.interact_pos())
        && ui.input(|i| i.pointer.primary_down())
    {
        // Dragging past the top or bottom edge scrolls.
        if pos.y < layout.text.top() {
            state.viewport.scroll_by(-1.0);
            ui.request_repaint();
        } else if pos.y > layout.text.bottom() {
            state.viewport.scroll_by(1.0);
            ui.request_repaint();
        }
        let at = hit(
            pos.clamp(layout.text.min, layout.text.max),
            state.viewport.top,
        );
        if let Some(sel) = &mut state.selection {
            sel.head = at;
        }
        state.cursor = Some(at.row);
    }
    if response.double_clicked()
        && let Some(pos) = response.interact_pointer_pos()
        && layout.text.contains(pos)
    {
        // Select the word under the pointer.
        let at = hit(pos, state.viewport.top);
        if let Some(row) = fetched.get((at.row - first) as usize) {
            let chars: Vec<char> = row.text.chars().collect();
            let word = |c: char| c.is_alphanumeric() || c == '_';
            if chars.get(at.col).is_some_and(|&c| word(c)) {
                let start = (0..at.col)
                    .rev()
                    .take_while(|&i| word(chars[i]))
                    .last()
                    .unwrap_or(at.col);
                let end = (at.col..chars.len())
                    .take_while(|&i| word(chars[i]))
                    .last()
                    .map_or(at.col, |i| i + 1);
                state.selection = Some(Selection {
                    anchor: TextPos::new(at.row, start),
                    head: TextPos::new(at.row, end),
                });
            }
        }
    }
    if !ui.input(|i| i.pointer.any_down()) {
        state.drag = None;
    }
    if matches!(state.drag, Some(Drag::VThumb { .. })) || response.dragged() {
        ui.set_cursor_icon(CursorIcon::Default);
    } else if response.hovered()
        && ui
            .input(|i| i.pointer.hover_pos())
            .is_some_and(|p| layout.text.contains(p))
    {
        ui.set_cursor_icon(CursorIcon::Text);
    }

    // Copy.
    if has_focus && ui.input(|i| i.events.iter().any(|e| matches!(e, Event::Copy))) {
        out.message = Some(copy(ui, state, rows));
    }

    out.cursor_moved = state.cursor != cursor_before;
    let hover_row = ui
        .input(|i| i.pointer.hover_pos())
        .filter(|&p| response.hovered() && layout.mark_col.contains(p))
        .map(|p| hit(p, state.viewport.top).row);
    paint(
        ui,
        state,
        &layout,
        rows,
        Painted {
            rows: &fetched,
            galleys: &galleys,
            styles: &styles,
            first,
            marks: decor.marks.as_deref(),
            hover_mark: hover_row,
            has_focus,
            max_h,
        },
        style,
    );
    out
}

/// Lines longer than this many characters are laid out only around the visible columns.
const LONG_LINE_CHARS: usize = 2000;
/// Extra columns laid out on each side of the visible ones.
const WINDOW_MARGIN: usize = 200;

/// The columns on screen.
#[derive(Clone, Copy)]
struct WindowCols {
    from: usize,
    cols: usize,
}

/// A row's laid-out text. A long line is laid out only around the visible columns, assuming
/// every character is one column wide (true for the monospace font, except for wide
/// characters such as CJK).
struct RowText {
    galley: Arc<Galley>,
    /// Index of the galley's first character in the row.
    first_char: usize,
    total_chars: usize,
    /// Where the galley starts, relative to the start of the row's text.
    x: f32,
    char_width: f32,
}

impl RowText {
    #[allow(clippy::too_many_arguments)]
    fn layout(
        ui: &Ui,
        text: &str,
        window: WindowCols,
        char_width: f32,
        font: &FontId,
        color: Color32,
        decor: &Decor,
    ) -> RowText {
        let display = mlog_core::decode::display_text(text);
        let total_chars = display.chars().count();
        let (first_char, shown) = if total_chars > LONG_LINE_CHARS {
            let first = window.from.saturating_sub(WINDOW_MARGIN).min(total_chars);
            let take = window.cols + 2 * WINDOW_MARGIN;
            (
                first,
                display.chars().skip(first).take(take).collect::<String>(),
            )
        } else {
            (0, display.into_owned())
        };
        let job = highlighted_job(shown, font, color, decor);
        RowText {
            galley: ui.fonts_mut(|f| f.layout_job(job)),
            first_char,
            total_chars,
            x: first_char as f32 * char_width,
            char_width,
        }
    }

    fn galley_chars(&self) -> usize {
        self.galley.job.text.chars().count()
    }

    fn reaches_end(&self) -> bool {
        self.first_char + self.galley_chars() >= self.total_chars
    }

    /// x of the start of character `col`, relative to the start of the row's text.
    fn x_of(&self, col: usize) -> f32 {
        if col < self.first_char {
            return col as f32 * self.char_width;
        }
        let within = col - self.first_char;
        if within > self.galley_chars() {
            return self.x
                + self.galley.size().x
                + (within - self.galley_chars()) as f32 * self.char_width;
        }
        self.x + self.galley.pos_from_cursor(CCursor::new(within)).min.x
    }

    fn end_x(&self) -> f32 {
        self.x_of(self.total_chars)
    }

    /// The character at x, relative to the start of the row's text.
    fn col_at(&self, x: f32) -> usize {
        if x < self.x {
            return ((x / self.char_width).max(0.0)) as usize;
        }
        let within = self
            .galley
            .cursor_from_pos(Vec2::new(x - self.x, 0.0))
            .index
            .0;
        if within >= self.galley_chars() && !self.reaches_end() {
            let past = ((x - self.x - self.galley.size().x) / self.char_width).max(0.0) as usize;
            return (self.first_char + within + past).min(self.total_chars);
        }
        self.first_char + within
    }
}

/// A layout job for `text`, with every highlight's matches coloured.
fn highlighted_job(text: String, font: &FontId, color: Color32, decor: &Decor) -> LayoutJob {
    let plain = TextFormat::simple(font.clone(), color);
    // Paint spans in order onto a list of (end, format) segments covering the text.
    let mut segments: Vec<(usize, Option<usize>)> = vec![(text.len(), None)];
    for (h, highlight) in decor.highlights.iter().enumerate() {
        for span in highlight.matcher.spans(&text) {
            paint_span(&mut segments, span.start, span.end, h);
        }
    }
    if segments.len() == 1 && segments[0].1.is_none() {
        return LayoutJob::simple_singleline(text, font.clone(), color);
    }
    let mut job = LayoutJob {
        text: String::new(),
        ..Default::default()
    };
    let mut start = 0;
    for (end, h) in segments {
        if end > start {
            let format = match h {
                Some(h) => TextFormat {
                    color: decor.highlights[h].foreground,
                    background: decor.highlights[h].background,
                    ..plain.clone()
                },
                None => plain.clone(),
            };
            job.append(&text[start..end], 0.0, format);
        }
        start = end;
    }
    job.wrap.max_rows = 1;
    job.break_on_newline = false;
    job
}

/// Sets `start..end` to highlight `h` in a list of `(end, highlight)` segments.
fn paint_span(segments: &mut Vec<(usize, Option<usize>)>, start: usize, end: usize, h: usize) {
    let mut out = Vec::with_capacity(segments.len() + 2);
    let mut seg_start = 0;
    for &(seg_end, value) in segments.iter() {
        // The part of this segment before, inside and after the span.
        if seg_start < start.min(seg_end) {
            out.push((start.min(seg_end), value));
        }
        let (a, b) = (seg_start.max(start), seg_end.min(end));
        if a < b {
            out.push((b, Some(h)));
        }
        if end.max(seg_start) < seg_end {
            out.push((seg_end, value));
        }
        seg_start = seg_end;
    }
    // Merge neighbours with the same highlight.
    out.dedup_by(|next, prev| {
        if next.1 == prev.1 {
            prev.0 = next.0;
            true
        } else {
            false
        }
    });
    *segments = out;
}

/// The text position under a point on screen.
fn hit_test(
    pos: Pos2,
    top: f64,
    layout: &Layout,
    first: u64,
    galleys: &[RowText],
    text_x: f32,
    row_count: u64,
) -> TextPos {
    let row_f = top + ((pos.y - layout.text.top()) / layout.row_height) as f64;
    let row = row_f.floor().clamp(0.0, row_count.saturating_sub(1) as f64) as u64;
    let col = match row.checked_sub(first).and_then(|i| galleys.get(i as usize)) {
        Some(text) => text.col_at(pos.x - text_x),
        None => 0,
    };
    TextPos::new(row, col)
}

fn measure(ui: &Ui, rect: Rect, rows: &dyn RowSource, style: &ViewStyle) -> Layout {
    let (row_height, char_width) =
        ui.fonts_mut(|f| (f.row_height(&style.font), f.glyph_width(&style.font, '0')));
    let row_height = row_height.ceil() + style.row_padding;
    // Gutter wide enough for the largest line number shown, after the mark column.
    let digits = format::digits(rows.last_line().max(1)).max(3) as f32;
    let mark_width = (char_width * 1.6).max(row_height * 0.7).ceil();
    let gutter_width = mark_width + digits * char_width + GUTTER_PAD;
    let vbar = Rect::from_min_max(
        Pos2::new(rect.right() - SCROLLBAR, rect.top()),
        Pos2::new(rect.right(), rect.bottom() - SCROLLBAR),
    );
    let hbar = Rect::from_min_max(
        Pos2::new(rect.left() + gutter_width, rect.bottom() - SCROLLBAR),
        Pos2::new(rect.right() - SCROLLBAR, rect.bottom()),
    );
    let gutter = Rect::from_min_max(
        rect.min,
        Pos2::new(rect.left() + gutter_width, rect.bottom() - SCROLLBAR),
    );
    let text = Rect::from_min_max(
        Pos2::new(gutter.right(), rect.top()),
        Pos2::new(vbar.left(), hbar.top()),
    );
    let mark_col = Rect::from_min_max(
        gutter.min,
        Pos2::new(gutter.left() + mark_width, gutter.bottom()),
    );
    Layout {
        full: rect,
        row_height,
        char_width,
        gutter,
        mark_col,
        text,
        vbar,
        hbar,
    }
}

fn v_thumb(layout: &Layout, viewport: &Viewport) -> Rect {
    let track = layout.vbar;
    let height = (track.height() * viewport.thumb_share() as f32)
        .max(MIN_THUMB)
        .min(track.height());
    let top = track.top() + (track.height() - height) * viewport.fraction() as f32;
    Rect::from_min_size(
        Pos2::new(track.left(), top),
        Vec2::new(track.width(), height),
    )
}

fn h_thumb(layout: &Layout, offset: f32, max: f32) -> Option<Rect> {
    if max <= 0.0 {
        return None;
    }
    let track = layout.hbar;
    let visible = layout.text.width();
    let width = (track.width() * visible / (visible + max))
        .max(MIN_THUMB)
        .min(track.width());
    let left = track.left() + (track.width() - width) * (offset / max);
    Some(Rect::from_min_size(
        Pos2::new(left, track.top()),
        Vec2::new(width, track.height()),
    ))
}

fn handle_keys(
    ui: &Ui,
    state: &mut LogViewState,
    rows: &dyn RowSource,
    layout: &Layout,
    max_h: f32,
    out: &mut ViewResponse,
) {
    let events = ui.input(|i| i.events.clone());
    let row_count = rows.row_count();
    let page = (state.viewport.visible.floor() as u64)
        .saturating_sub(1)
        .max(1);
    let last = row_count.saturating_sub(1);
    for event in events {
        match event {
            Event::Key {
                key,
                pressed: true,
                modifiers,
                ..
            } => {
                let n = state.count.take().unwrap_or(1);
                match key {
                    Key::ArrowDown if modifiers.command => move_to(state, last),
                    Key::ArrowUp if modifiers.command => move_to(state, 0),
                    Key::ArrowDown => move_by(state, n as i64, row_count),
                    Key::ArrowUp => move_by(state, -(n as i64), row_count),
                    Key::PageDown => page_by(state, page as i64, row_count),
                    Key::PageUp => page_by(state, -(page as i64), row_count),
                    Key::Home => move_to(state, 0),
                    Key::End => move_to(state, last),
                    Key::ArrowRight => state.h_offset += layout.char_width * 4.0 * n as f32,
                    Key::ArrowLeft => state.h_offset -= layout.char_width * 4.0 * n as f32,
                    Key::Escape => state.selection = None,
                    _ => {}
                }
                if matches!(key, Key::ArrowUp | Key::PageUp | Key::Home) {
                    state.follow = false;
                }
            }
            Event::Text(text) => {
                for c in text.chars() {
                    if state.count.push(c) {
                        continue;
                    }
                    let count = state.count.take();
                    let n = count.unwrap_or(1);
                    match c {
                        'j' => move_by(state, n as i64, row_count),
                        'k' => {
                            move_by(state, -(n as i64), row_count);
                            state.follow = false;
                        }
                        ' ' => page_by(state, page as i64, row_count),
                        'b' => {
                            page_by(state, -(page as i64), row_count);
                            state.follow = false;
                        }
                        'l' => state.h_offset += layout.char_width * 4.0 * n as f32,
                        'h' => state.h_offset -= layout.char_width * 4.0 * n as f32,
                        '0' => state.h_offset = 0.0,
                        '$' => state.h_offset = max_h,
                        // `g` goes to line N with a count, or opens the dialog. `G` goes to line N
                        // with a count, or the last line.
                        'g' => match count {
                            Some(line) => state.goto_line(line.saturating_sub(1), rows),
                            None => out.open_goto = true,
                        },
                        'G' => match count {
                            Some(line) => state.goto_line(line.saturating_sub(1), rows),
                            None => move_to(state, last),
                        },
                        'f' => out.toggle_follow = true,
                        'm' => {
                            if let Some(row) = state.cursor
                                && let Some(r) = rows.rows(row, 1).pop()
                            {
                                out.toggle_mark = Some(r.line);
                            } else {
                                out.message =
                                    Some("Click a line first, then press m to mark it".into());
                            }
                        }
                        ']' => out.goto_mark = Some(true),
                        '[' => out.goto_mark = Some(false),
                        '/' => out.open_quick_find = true,
                        'n' => out.find_again = Some(true),
                        'N' => out.find_again = Some(false),
                        '*' | '#' => match selected_text(state, rows) {
                            Some(text) => out.find_selection = Some((text, c == '*')),
                            None => {
                                out.message = Some("Select some text on one line to find it".into())
                            }
                        },
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
}

/// The selected text, if the selection is on one line.
fn selected_text(state: &LogViewState, rows: &dyn RowSource) -> Option<String> {
    let selection = state.selection.filter(|s| !s.is_empty())?;
    if selection.first_row() != selection.last_row() {
        return None;
    }
    let row = rows.rows(selection.first_row(), 1).pop()?;
    let text = selection_text(&selection, &[row.text]);
    (!text.is_empty()).then_some(text)
}

/// Moves the current row by `delta`, starting from the top of the view if there is none.
fn move_by(state: &mut LogViewState, delta: i64, rows: u64) {
    if rows == 0 {
        return;
    }
    // With no current row, moving down starts just above the view and moving up just below
    // it, so the first press selects the top or bottom row on screen.
    let to = match state.cursor {
        Some(from) => from.saturating_add_signed(delta),
        None if delta > 0 => state.viewport.first_row() + delta as u64 - 1,
        None => {
            let below = state.viewport.first_row() + state.viewport.rows_to_draw();
            below.saturating_add_signed(delta)
        }
    }
    .min(rows - 1);
    state.cursor = Some(to);
    state.selection = None;
    state.viewport.ensure_visible(to);
}

fn move_to(state: &mut LogViewState, row: u64) {
    state.cursor = Some(row);
    state.selection = None;
    state.viewport.ensure_visible(row);
}

/// Scrolls a page and moves the current row with it.
fn page_by(state: &mut LogViewState, delta: i64, rows: u64) {
    state.viewport.scroll_by(delta as f64);
    if let Some(cursor) = state.cursor {
        state.cursor = Some(
            cursor
                .saturating_add_signed(delta)
                .min(rows.saturating_sub(1)),
        );
    }
    state.selection = None;
}

fn copy(ui: &Ui, state: &LogViewState, rows: &dyn RowSource) -> String {
    let selection = match state.selection {
        Some(sel) if !sel.is_empty() => sel,
        _ => match state.cursor {
            // No selection: copy the current line.
            Some(row) => Selection {
                anchor: TextPos::new(row, 0),
                head: TextPos::new(row, usize::MAX),
            },
            None => return "Nothing selected".into(),
        },
    };
    let (start, end) = selection.ordered();
    let mut texts = Vec::new();
    let mut bytes = 0usize;
    let mut row = start.row;
    while row <= end.row {
        let batch = rows.rows(row, (end.row - row + 1).min(10_000));
        if batch.is_empty() {
            break;
        }
        for r in batch {
            if r.truncated_from.is_some() {
                return format!(
                    "Line {} is too long to copy here ({}).",
                    format::count(r.line + 1),
                    format::bytes(r.truncated_from.unwrap_or(0))
                );
            }
            bytes += r.text.len() + 1;
            texts.push(r.text);
        }
        if bytes > MAX_COPY_BYTES {
            return format!(
                "The selection is too large to copy (over {}).",
                format::bytes(MAX_COPY_BYTES as u64)
            );
        }
        row += 10_000;
    }
    let text = selection_text(&selection, &texts);
    let lines = end.row - start.row + 1;
    ui.ctx().copy_text(text);
    if lines == 1 {
        "Copied 1 line".into()
    } else {
        format!("Copied {} lines", format::count(lines))
    }
}

/// The visible rows, laid out, for painting.
struct Painted<'a> {
    rows: &'a [Row],
    galleys: &'a [RowText],
    styles: &'a [Option<LineStyle>],
    first: u64,
    marks: Option<&'a Marks>,
    /// The row under the pointer in the mark column.
    hover_mark: Option<u64>,
    has_focus: bool,
    /// The horizontal scroll range.
    max_h: f32,
}

fn paint(
    ui: &Ui,
    state: &LogViewState,
    layout: &Layout,
    rows: &dyn RowSource,
    painted: Painted<'_>,
    style: &ViewStyle,
) {
    let Painted {
        rows: fetched,
        galleys,
        styles,
        first,
        marks,
        hover_mark,
        has_focus,
        max_h,
    } = painted;
    let visuals = ui.visuals();
    let painter = ui.painter();
    let full = layout.gutter.union(layout.text);
    painter.rect_filled(layout.full, CornerRadius::ZERO, visuals.extreme_bg_color);
    painter.rect_filled(layout.gutter, CornerRadius::ZERO, visuals.faint_bg_color);

    let text_painter = painter.with_clip_rect(layout.text);
    let gutter_painter = painter.with_clip_rect(layout.gutter);
    let text_x = layout.text.left() + TEXT_PAD - state.h_offset;
    let weak = visuals.weak_text_color();
    let selection_fill = visuals.selection.bg_fill;
    let cursor_fill = if has_focus {
        visuals.selection.bg_fill.gamma_multiply(0.35)
    } else {
        visuals.widgets.hovered.bg_fill.gamma_multiply(0.6)
    };

    for (i, (row, galley)) in fetched.iter().zip(galleys).enumerate() {
        let row_index = first + i as u64;
        let y = layout.text.top()
            + ((row_index as f64 - state.viewport.top) * layout.row_height as f64) as f32;
        let row_rect = Rect::from_min_size(
            Pos2::new(layout.text.left(), y),
            Vec2::new(layout.text.width(), layout.row_height),
        );
        if let Some(bg) = styles.get(i).copied().flatten().and_then(|s| s.background) {
            text_painter.rect_filled(row_rect, CornerRadius::ZERO, color(bg));
        }
        if state.cursor == Some(row_index) {
            text_painter.rect_filled(row_rect, CornerRadius::ZERO, cursor_fill);
        }
        // Selected text.
        if let Some(cols) = state
            .selection
            .and_then(|s| s.cols_in_row(row_index, galley.total_chars))
        {
            let x0 = text_x + galley.x_of(cols.start);
            let x1 = if cols.end > galley.total_chars {
                text_x + galley.end_x() + layout.char_width * 0.6
            } else {
                text_x + galley.x_of(cols.end)
            };
            text_painter.rect_filled(
                Rect::from_x_y_ranges(x0..=x1, y..=y + layout.row_height),
                CornerRadius::ZERO,
                selection_fill,
            );
        }
        let text_y = y + (layout.row_height - galley.galley.size().y) / 2.0;
        text_painter.galley(
            Pos2::new(text_x + galley.x, text_y),
            galley.galley.clone(),
            visuals.text_color(),
        );
        if let Some(full_len) = row.truncated_from
            && galley.reaches_end()
        {
            text_painter.text(
                Pos2::new(text_x + galley.end_x() + layout.char_width, text_y),
                Align2::LEFT_TOP,
                format!("[truncated: {} line]", format::bytes(full_len)),
                style.font.clone(),
                weak,
            );
        }
        // Line number.
        let number_color = if state.cursor == Some(row_index) {
            visuals.strong_text_color()
        } else {
            weak
        };
        gutter_painter.text(
            Pos2::new(layout.gutter.right() - GUTTER_PAD, text_y),
            Align2::RIGHT_TOP,
            format::count_plain(row.line + 1),
            style.font.clone(),
            number_color,
        );
        // Mark bullet: solid when marked, faint under the pointer to show it can be clicked.
        let marked = marks.is_some_and(|m| m.contains(row.line));
        if marked || hover_mark == Some(row_index) {
            let center = Pos2::new(layout.mark_col.center().x, y + layout.row_height / 2.0);
            let radius = (layout.row_height * 0.27).min(layout.mark_col.width() * 0.35);
            let fill = if marked {
                MARK_COLOR
            } else {
                MARK_COLOR.gamma_multiply(0.35)
            };
            gutter_painter.circle_filled(center, radius, fill);
        }
    }

    if rows.row_count() == 0 {
        text_painter.text(
            layout.text.left_top() + Vec2::new(TEXT_PAD, 4.0),
            Align2::LEFT_TOP,
            "(empty)",
            style.font.clone(),
            weak,
        );
    }

    // Scrollbars.
    let track = visuals.extreme_bg_color;
    let thumb = visuals.widgets.inactive.bg_fill;
    let thumb_active = visuals.widgets.active.bg_fill;
    painter.rect_filled(layout.vbar, CornerRadius::ZERO, track);
    painter.rect_filled(layout.hbar, CornerRadius::ZERO, track);
    if state.viewport.rows as f64 > state.viewport.visible {
        let color = if matches!(state.drag, Some(Drag::VThumb { .. })) {
            thumb_active
        } else {
            thumb
        };
        painter.rect_filled(
            v_thumb(layout, &state.viewport).shrink(2.0),
            CornerRadius::same(3),
            color,
        );
    }
    if let Some(h) = h_thumb(layout, state.h_offset, max_h) {
        let color = if matches!(state.drag, Some(Drag::HThumb { .. })) {
            thumb_active
        } else {
            thumb
        };
        painter.rect_filled(h.shrink(2.0), CornerRadius::same(3), color);
    }
    painter.line_segment(
        [layout.gutter.right_top(), layout.gutter.right_bottom()],
        Stroke::new(1.0, visuals.widgets.noninteractive.bg_stroke.color),
    );
    if has_focus {
        painter.rect_stroke(
            full,
            CornerRadius::ZERO,
            Stroke::new(1.0, visuals.selection.stroke.color.gamma_multiply(0.5)),
            StrokeKind::Inside,
        );
    }
}
