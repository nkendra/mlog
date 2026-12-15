//! The table view: rows of cells under a pinned header, for CSV and TSV files (and, later, XML
//! objects). Only the rows on screen are read and drawn, so a table of any length scrolls as
//! fast as the text view.

use std::sync::Arc;

use eframe::egui::{
    self, Align2, Color32, CursorIcon, FontId, Id, Key, Modifiers, Pos2, Rect, Sense, Stroke,
    TextFormat, Ui, Vec2, text::LayoutJob,
};
use mlog_core::table_query::SortKey;
use mlog_core::view::Viewport;

use crate::format;
use crate::log_view::ViewStyle;

const SCROLLBAR: f32 = 10.0;
const MIN_THUMB: f32 = 24.0;
const CELL_PAD: f32 = 6.0;
const GUTTER_PAD: f32 = 8.0;
/// Characters of a cell laid out; the rest can't be on screen.
const MAX_CELL_CHARS: usize = 400;
/// Narrowest column, in characters.
pub const MIN_COLUMN: usize = 3;

/// Where a table's rows come from.
pub trait TableSource {
    fn row_count(&self) -> u64;
    fn column_names(&self) -> &[String];
    /// Rows `first..first + count` (fewer at the end).
    fn rows(&self, first: u64, count: u64) -> Vec<TableRow>;
    /// Rows before any filter, for the width of the row numbers.
    fn total_rows(&self) -> u64 {
        self.row_count()
    }
}

/// One row, its cells in column order.
#[derive(Clone, Debug, Default)]
pub struct TableRow {
    /// Row number in the view, from 0.
    pub number: u64,
    /// Row number in the file, from 0: what the gutter shows.
    pub original: u64,
    /// The file line it starts on, from 0.
    pub line: u64,
    pub cells: Vec<String>,
}

/// A column as shown.
#[derive(Clone, Debug, PartialEq)]
pub struct Column {
    /// Index into the source's columns.
    pub index: usize,
    /// Width in characters.
    pub width: usize,
    pub visible: bool,
}

/// Everything the view remembers between frames.
#[derive(Debug, Default)]
pub struct TableView {
    pub viewport: Viewport,
    pub h_offset: f32,
    /// The current row.
    pub cursor: Option<u64>,
    /// Display order.
    pub columns: Vec<Column>,
    drag: Option<Drag>,
    pub want_focus: bool,
    /// The order shown in the header, set by the owner.
    pub sort: Option<SortKey>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Drag {
    VThumb {
        grab: f32,
    },
    HThumb {
        grab: f32,
    },
    /// Resizing the column at this display position.
    Resize {
        at: usize,
        start_x: f32,
        start_width: usize,
    },
}

/// What happened in the view this frame.
#[derive(Default)]
pub struct TableResponse {
    /// The cursor moved to this row (by the user).
    pub cursor_moved: Option<u64>,
    /// Enter or a double click on a row.
    pub activated: bool,
    /// Text to put on the clipboard.
    pub copy: Option<String>,
    /// Mark or unmark this line (`m`, or a click in the gutter).
    pub toggle_mark: Option<u64>,
    /// `]` or `[`: go to the next or previous mark.
    pub goto_mark: Option<bool>,
    pub has_focus: bool,
    /// Sort by this key, or (`Some(None)`) stop sorting.
    pub sort: Option<Option<SortKey>>,
    /// Keep (or exclude) the rows with this value in this column.
    pub filter_value: Option<FilterValue>,
    /// Show this column's statistics.
    pub stats: Option<usize>,
}

/// "Filter to" or "Exclude" a value, from a column's menu.
#[derive(Clone, Debug, PartialEq)]
pub struct FilterValue {
    pub column: usize,
    pub value: String,
    pub exclude: bool,
}

impl TableView {
    /// A view that takes keyboard focus when first shown.
    pub fn focused() -> TableView {
        TableView {
            want_focus: true,
            ..TableView::default()
        }
    }

    /// Sets the columns, in file order, with these widths in characters.
    pub fn set_columns(&mut self, widths: &[usize]) {
        self.columns = widths
            .iter()
            .enumerate()
            .map(|(index, &width)| Column {
                index,
                width,
                visible: true,
            })
            .collect();
    }

    /// Makes `row` current and puts it in the middle of the view.
    pub fn jump_to_row(&mut self, row: u64) {
        self.cursor = Some(row);
        self.viewport.center_on(row);
    }

    pub fn show_all_columns(&mut self) {
        for c in &mut self.columns {
            c.visible = true;
        }
    }

    pub fn hidden_columns(&self) -> usize {
        self.columns.iter().filter(|c| !c.visible).count()
    }
}

struct Layout {
    row_height: f32,
    char_width: f32,
    header: Rect,
    gutter: Rect,
    body: Rect,
    vbar: Rect,
    hbar: Rect,
}

/// Draws the table filling the available space, and handles its input. `marked` says whether a
/// line is marked.
pub fn show(
    ui: &mut Ui,
    id: Id,
    view: &mut TableView,
    source: &dyn TableSource,
    style: &ViewStyle,
    marked: &dyn Fn(u64) -> bool,
) -> TableResponse {
    let mut out = TableResponse::default();
    let rect = ui.available_rect_before_wrap();
    ui.advance_cursor_after_rect(rect);
    let response = ui.interact(rect, id, Sense::click_and_drag());
    if view.want_focus {
        response.request_focus();
        view.want_focus = false;
    }
    let has_focus = response.has_focus();
    out.has_focus = has_focus;
    if has_focus {
        ui.memory_mut(|m| {
            m.set_focus_lock_filter(
                id,
                egui::EventFilter {
                    tab: false,
                    horizontal_arrows: true,
                    vertical_arrows: true,
                    escape: false,
                },
            );
        });
    }
    let names = source.column_names();
    if view.columns.len() < names.len() {
        // Columns a later row added, or none set yet.
        let known = view.columns.len();
        for (index, name) in names.iter().enumerate().skip(known) {
            view.columns.push(Column {
                index,
                width: name.chars().count().clamp(MIN_COLUMN + 5, 30),
                visible: true,
            });
        }
    }
    let row_count = source.row_count();
    let layout = measure(ui, rect, source.total_rows(), style);
    view.viewport
        .resize(row_count, (layout.body.height() / layout.row_height) as f64);
    let widths: Vec<(usize, f32)> = view
        .columns
        .iter()
        .enumerate()
        .filter(|(_, c)| c.visible)
        .map(|(at, c)| (at, column_px(c.width, layout.char_width)))
        .collect();
    let content_width: f32 = widths.iter().map(|(_, w)| w).sum();
    let max_h = (content_width - layout.body.width()).max(0.0);

    // Wheel and trackpad.
    if response.hovered() || ui.rect_contains_pointer(rect) {
        let (delta, shift) = ui.input(|i| (i.smooth_scroll_delta, i.modifiers.shift));
        if shift && delta.x == 0.0 {
            view.h_offset -= delta.y;
        } else {
            if delta.y != 0.0 {
                view.viewport
                    .scroll_by(-(delta.y / layout.row_height) as f64);
            }
            view.h_offset -= delta.x;
        }
    }
    if has_focus {
        handle_keys(ui, view, row_count, &layout, max_h, &mut out);
    }
    view.h_offset = view.h_offset.clamp(0.0, max_h);

    let painter = ui.painter_at(rect);
    let visuals = ui.visuals().clone();
    let text_color = visuals.text_color();
    let weak = visuals.weak_text_color();
    let grid = visuals
        .widgets
        .noninteractive
        .bg_stroke
        .color
        .gamma_multiply(0.6);
    let font = style.font.clone();

    painter.rect_filled(rect, 0.0, visuals.extreme_bg_color);
    // Header.
    painter.rect_filled(
        layout.header.union(Rect::from_min_max(
            Pos2::new(rect.left(), layout.header.top()),
            layout.header.max,
        )),
        0.0,
        visuals.faint_bg_color,
    );
    let mut x = layout.body.left() - view.h_offset;
    let header_clip = Rect::from_min_max(
        Pos2::new(layout.body.left(), layout.header.top()),
        Pos2::new(layout.body.right(), layout.header.bottom()),
    );
    let mut edges: Vec<(usize, f32)> = Vec::new();
    let pointer = ui.input(|i| i.pointer.interact_pos());
    for &(at, w) in &widths {
        let cell = Rect::from_min_size(
            Pos2::new(x, layout.header.top()),
            Vec2::new(w, layout.header.height()),
        );
        if cell.right() >= header_clip.left() && cell.left() <= header_clip.right() {
            let index = view.columns[at].index;
            let name = names.get(index).map_or("", String::as_str);
            let sorted = view.sort.filter(|k| k.column == index);
            let arrow = if sorted.is_some() { 12.0 } else { 0.0 };
            let galley = cell_galley(ui, name, &font, text_color, w - 2.0 * CELL_PAD - arrow);
            if let Some(key) = sorted {
                let c = Pos2::new(cell.right() - CELL_PAD - 4.0, cell.center().y);
                let (tip, base) = if key.descending {
                    (3.0, -3.0)
                } else {
                    (-3.0, 3.0)
                };
                let points = vec![
                    Pos2::new(c.x - 4.0, c.y + base),
                    Pos2::new(c.x + 4.0, c.y + base),
                    Pos2::new(c.x, c.y + tip),
                ];
                painter
                    .with_clip_rect(header_clip)
                    .add(egui::Shape::convex_polygon(
                        points,
                        visuals.strong_text_color(),
                        Stroke::NONE,
                    ));
            }
            painter.with_clip_rect(cell.intersect(header_clip)).galley(
                Pos2::new(
                    cell.left() + CELL_PAD,
                    cell.center().y - galley.size().y / 2.0,
                ),
                galley,
                text_color,
            );
            painter.with_clip_rect(header_clip).vline(
                cell.right(),
                layout.header.y_range(),
                Stroke::new(1.0, grid),
            );
            let hit = ui.interact(
                cell.intersect(header_clip),
                id.with(("header", view.columns[at].index)),
                Sense::click(),
            );
            let label = name.to_string();
            hit.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, &label));
            let on_edge = pointer.is_some_and(|p| {
                (p.x - cell.right()).abs() <= 4.0 || (p.x - cell.left()).abs() <= 4.0
            });
            if hit.clicked() && !on_edge {
                // Ascending, then descending, then the file's order.
                out.sort = Some(match sorted {
                    None => Some(SortKey {
                        column: index,
                        descending: false,
                    }),
                    Some(k) if !k.descending => Some(SortKey {
                        column: index,
                        descending: true,
                    }),
                    Some(_) => None,
                });
            }
            hit.on_hover_text("Click to sort; right-click for more")
                .context_menu(|ui| column_menu(ui, view, at, source, &mut out));
        }
        edges.push((at, cell.right()));
        x += w;
    }
    painter.hline(
        rect.x_range(),
        layout.header.bottom(),
        Stroke::new(1.0, grid),
    );

    // Resizing: drag a header edge.
    let near_edge = pointer.and_then(|p| {
        (header_clip.expand2(Vec2::new(4.0, 0.0)).contains(p))
            .then(|| {
                edges
                    .iter()
                    .find(|(_, ex)| (p.x - ex).abs() <= 4.0)
                    .copied()
            })
            .flatten()
    });
    if near_edge.is_some() || matches!(view.drag, Some(Drag::Resize { .. })) {
        ui.ctx().set_cursor_icon(CursorIcon::ResizeHorizontal);
    }
    let (pressed, down, released) = ui.input(|i| {
        (
            i.pointer.primary_pressed(),
            i.pointer.primary_down(),
            i.pointer.primary_released(),
        )
    });
    if pressed && let (Some((at, _)), Some(p)) = (near_edge, pointer) {
        view.drag = Some(Drag::Resize {
            at,
            start_x: p.x,
            start_width: view.columns[at].width,
        });
    }
    if let Some(Drag::Resize {
        at,
        start_x,
        start_width,
    }) = view.drag
        && let Some(p) = pointer
        && down
    {
        let chars = ((p.x - start_x) / layout.char_width).round() as i64;
        view.columns[at].width = (start_width as i64 + chars).max(MIN_COLUMN as i64) as usize;
    }

    // Rows.
    let first = view.viewport.first_row();
    let rows = source.rows(first, view.viewport.rows_to_draw());
    let top_offset = (view.viewport.top - first as f64) as f32 * layout.row_height;
    let body_painter = painter.with_clip_rect(layout.body.union(layout.gutter));
    for (i, row) in rows.iter().enumerate() {
        let y = layout.body.top() + i as f32 * layout.row_height - top_offset;
        let row_rect = Rect::from_min_max(
            Pos2::new(layout.gutter.left(), y),
            Pos2::new(layout.body.right(), y + layout.row_height),
        );
        if view.cursor == Some(row.number) {
            let fill = if has_focus {
                visuals.selection.bg_fill.gamma_multiply(0.35)
            } else {
                visuals.widgets.hovered.bg_fill.gamma_multiply(0.6)
            };
            body_painter.rect_filled(row_rect, 0.0, fill);
        } else if row.number % 2 == 1 {
            body_painter.rect_filled(row_rect, 0.0, visuals.faint_bg_color);
        }
        // Gutter: row number and mark.
        let gutter_painter = painter.with_clip_rect(layout.gutter);
        gutter_painter.text(
            Pos2::new(layout.gutter.right() - GUTTER_PAD, row_rect.center().y),
            Align2::RIGHT_CENTER,
            format::count(row.original + 1),
            font.clone(),
            weak,
        );
        if marked(row.line) {
            gutter_painter.circle_filled(
                Pos2::new(layout.gutter.left() + 7.0, row_rect.center().y),
                3.5,
                visuals.hyperlink_color,
            );
        }
        let mut x = layout.body.left() - view.h_offset;
        for &(at, w) in &widths {
            let cell = Rect::from_min_size(Pos2::new(x, y), Vec2::new(w, layout.row_height));
            x += w;
            if cell.right() < layout.body.left() || cell.left() > layout.body.right() {
                continue;
            }
            let text = row
                .cells
                .get(view.columns[at].index)
                .map_or("", String::as_str);
            if text.is_empty() {
                continue;
            }
            let numeric = looks_numeric(text);
            let galley = cell_galley(ui, text, &font, text_color, w - 2.0 * CELL_PAD);
            let pos = if numeric {
                Pos2::new(
                    cell.right() - CELL_PAD - galley.size().x,
                    cell.center().y - galley.size().y / 2.0,
                )
            } else {
                Pos2::new(
                    cell.left() + CELL_PAD,
                    cell.center().y - galley.size().y / 2.0,
                )
            };
            painter
                .with_clip_rect(cell.intersect(layout.body))
                .galley(pos, galley, text_color);
        }
    }
    // Column lines in the body.
    let mut x = layout.body.left() - view.h_offset;
    for &(_, w) in &widths {
        x += w;
        if x > layout.body.left() && x < layout.body.right() {
            body_painter.vline(
                x,
                layout.body.y_range(),
                Stroke::new(1.0, grid.gamma_multiply(0.5)),
            );
        }
    }
    painter.vline(
        layout.gutter.right(),
        layout.gutter.y_range().union(layout.header.y_range()),
        Stroke::new(1.0, grid),
    );

    // Scrollbars.
    let vbar = ui.interact(layout.vbar, id.with("vbar"), Sense::click_and_drag());
    let hbar = ui.interact(layout.hbar, id.with("hbar"), Sense::click_and_drag());
    let vthumb = v_thumb(&layout, &view.viewport);
    let hthumb = h_thumb(&layout, view.h_offset, max_h);
    if let Some(pos) = vbar.interact_pointer_pos() {
        if vbar.drag_started() || vbar.clicked() {
            view.drag = Some(Drag::VThumb {
                grab: if vthumb.contains(pos) {
                    pos.y - vthumb.top()
                } else {
                    vthumb.height() / 2.0
                },
            });
        }
        if let Some(Drag::VThumb { grab }) = view.drag {
            let travel = (layout.vbar.height() - vthumb.height()).max(1.0);
            view.viewport
                .set_fraction(((pos.y - grab - layout.vbar.top()) / travel) as f64);
        }
    }
    if let (Some(pos), Some(hthumb)) = (hbar.interact_pointer_pos(), hthumb) {
        if hbar.drag_started() || hbar.clicked() {
            view.drag = Some(Drag::HThumb {
                grab: if hthumb.contains(pos) {
                    pos.x - hthumb.left()
                } else {
                    hthumb.width() / 2.0
                },
            });
        }
        if let Some(Drag::HThumb { grab }) = view.drag {
            let travel = (layout.hbar.width() - hthumb.width()).max(1.0);
            view.h_offset = ((pos.x - grab - layout.hbar.left()) / travel).clamp(0.0, 1.0) * max_h;
        }
    }
    let thumb_color = visuals.widgets.inactive.bg_fill;
    painter.rect_filled(layout.vbar, 0.0, visuals.extreme_bg_color);
    painter.rect_filled(vthumb.shrink(2.0), 3.0, thumb_color);
    painter.rect_filled(layout.hbar, 0.0, visuals.extreme_bg_color);
    if let Some(h) = hthumb {
        painter.rect_filled(h.shrink(2.0), 3.0, thumb_color);
    }

    // Clicks in the body pick a row; in the gutter's left part, mark it.
    let row_at = |p: Pos2| -> Option<u64> {
        let r = ((p.y - layout.body.top()) / layout.row_height) as f64 + view.viewport.top;
        (r >= 0.0 && (r as u64) < row_count).then_some(r as u64)
    };
    if view.drag.is_none()
        && (response.clicked() || response.double_clicked())
        && let Some(p) = response.interact_pointer_pos()
        && (layout.body.contains(p) || layout.gutter.contains(p))
        && let Some(r) = row_at(p)
    {
        response.request_focus();
        if layout.gutter.contains(p) && p.x < layout.gutter.left() + 14.0 {
            if let Some(row) = rows.iter().find(|row| row.number == r) {
                out.toggle_mark = Some(row.line);
            }
        } else {
            view.cursor = Some(r);
            out.cursor_moved = Some(r);
            out.activated = response.double_clicked();
        }
    }
    if released || !down {
        view.drag = None;
    }
    if view.cursor.is_some_and(|c| c >= row_count) {
        view.cursor = row_count.checked_sub(1);
    }
    // `m` and copy act on the cursor row.
    if has_focus && let Some(c) = view.cursor {
        let row = rows
            .iter()
            .find(|r| r.number == c)
            .cloned()
            .or_else(|| source.rows(c, 1).pop());
        if let Some(row) = row {
            if ui.input(|i| i.key_pressed(Key::M) && i.modifiers.is_none()) {
                out.toggle_mark = Some(row.line);
            }
            let copied = ui.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Copy)));
            if copied {
                out.copy = Some(row_text(&row, view));
            }
        }
    }
    out
}

/// A row's visible cells, tab-separated.
pub fn row_text(row: &TableRow, view: &TableView) -> String {
    view.columns
        .iter()
        .filter(|c| c.visible)
        .map(|c| row.cells.get(c.index).map_or("", String::as_str))
        .collect::<Vec<_>>()
        .join("\t")
}

fn column_menu(
    ui: &mut Ui,
    view: &mut TableView,
    at: usize,
    source: &dyn TableSource,
    out: &mut TableResponse,
) {
    let count = view.columns.len();
    let index = view.columns[at].index;
    let sorted = view.sort.filter(|k| k.column == index);
    for (label, descending) in [("Sort Ascending", false), ("Sort Descending", true)] {
        let on = sorted.is_some_and(|k| k.descending == descending);
        if ui.add(egui::Button::selectable(on, label)).clicked() {
            out.sort = Some(Some(SortKey {
                column: index,
                descending,
            }));
            ui.close();
        }
    }
    if view.sort.is_some() && ui.button("File Order").clicked() {
        out.sort = Some(None);
        ui.close();
    }
    ui.separator();
    let current = view
        .cursor
        .and_then(|c| source.rows(c, 1).pop())
        .and_then(|r| r.cells.get(index).cloned());
    match current {
        Some(value) => {
            let shown: String = value.chars().take(24).collect();
            let shown = if shown.len() < value.len() {
                format!("{shown}…")
            } else {
                shown
            };
            for (label, exclude) in [("Filter to", false), ("Exclude", true)] {
                if ui.button(format!("{label} \"{shown}\"")).clicked() {
                    out.filter_value = Some(FilterValue {
                        column: index,
                        value: value.clone(),
                        exclude,
                    });
                    ui.close();
                }
            }
        }
        None => {
            ui.add_enabled(
                false,
                egui::Button::new("Filter to the Current Row's Value"),
            );
        }
    }
    if ui.button("Column Statistics…").clicked() {
        out.stats = Some(index);
        ui.close();
    }
    ui.separator();
    let visible = view.columns.iter().filter(|c| c.visible).count();
    if ui
        .add_enabled(visible > 1, egui::Button::new("Hide Column"))
        .clicked()
    {
        view.columns[at].visible = false;
        ui.close();
    }
    if ui
        .add_enabled(at > 0, egui::Button::new("Move Left"))
        .clicked()
    {
        view.columns.swap(at, at - 1);
        ui.close();
    }
    if ui
        .add_enabled(at + 1 < count, egui::Button::new("Move Right"))
        .clicked()
    {
        view.columns.swap(at, at + 1);
        ui.close();
    }
    if ui.button("Fit Width").clicked() {
        let index = view.columns[at].index;
        let first = view.viewport.first_row();
        let rows = source.rows(first, view.viewport.rows_to_draw().max(1));
        let widest = rows
            .iter()
            .filter_map(|r| r.cells.get(index))
            .map(|c| c.lines().next().unwrap_or("").chars().count())
            .chain(source.column_names().get(index).map(|n| n.chars().count()))
            .max()
            .unwrap_or(MIN_COLUMN);
        view.columns[at].width = widest.clamp(MIN_COLUMN, 200);
        ui.close();
    }
    if view.hidden_columns() > 0 && ui.button("Show All Columns").clicked() {
        view.show_all_columns();
        ui.close();
    }
}

fn column_px(chars: usize, char_width: f32) -> f32 {
    chars.max(MIN_COLUMN) as f32 * char_width + 2.0 * CELL_PAD
}

/// A cell's text on one line, cut with "…" to fit `width`.
fn cell_galley(
    ui: &Ui,
    text: &str,
    font: &FontId,
    color: Color32,
    width: f32,
) -> Arc<egui::Galley> {
    let mut one: String = text.chars().take(MAX_CELL_CHARS).collect();
    if one.contains(['\n', '\r', '\t']) {
        one = one
            .replace("\r\n", "¶")
            .replace(['\n', '\r'], "¶")
            .replace('\t', " ");
    }
    let mut job = LayoutJob::single_section(
        one,
        TextFormat {
            font_id: font.clone(),
            color,
            ..Default::default()
        },
    );
    job.wrap = egui::text::TextWrapping {
        max_width: width.max(1.0),
        max_rows: 1,
        break_anywhere: true,
        overflow_character: Some('…'),
    };
    ui.fonts_mut(|f| f.layout_job(job))
}

fn looks_numeric(text: &str) -> bool {
    let t = text.trim();
    !t.is_empty()
        && t.len() < 32
        && t.bytes()
            .next()
            .is_some_and(|b| b.is_ascii_digit() || b == b'-' || b == b'+' || b == b'.')
        && t.parse::<f64>().is_ok()
}

fn measure(ui: &Ui, rect: Rect, rows: u64, style: &ViewStyle) -> Layout {
    let (row_height, char_width) =
        ui.fonts_mut(|f| (f.row_height(&style.font), f.glyph_width(&style.font, '0')));
    let row_height = row_height.ceil() + style.row_padding.max(2.0);
    let digits = format::count(rows.max(1)).len().max(3) as f32;
    let gutter_width = 14.0 + digits * char_width + GUTTER_PAD;
    let header_height = row_height + 4.0;
    let header = Rect::from_min_max(
        Pos2::new(rect.left() + gutter_width, rect.top()),
        Pos2::new(rect.right() - SCROLLBAR, rect.top() + header_height),
    );
    let vbar = Rect::from_min_max(
        Pos2::new(rect.right() - SCROLLBAR, header.bottom()),
        Pos2::new(rect.right(), rect.bottom() - SCROLLBAR),
    );
    let hbar = Rect::from_min_max(
        Pos2::new(rect.left() + gutter_width, rect.bottom() - SCROLLBAR),
        Pos2::new(rect.right() - SCROLLBAR, rect.bottom()),
    );
    let gutter = Rect::from_min_max(
        Pos2::new(rect.left(), header.bottom()),
        Pos2::new(rect.left() + gutter_width, hbar.top()),
    );
    let body = Rect::from_min_max(
        Pos2::new(gutter.right(), header.bottom()),
        Pos2::new(vbar.left(), hbar.top()),
    );
    Layout {
        row_height,
        char_width,
        header,
        gutter,
        body,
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
    let visible = layout.body.width();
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
    view: &mut TableView,
    rows: u64,
    layout: &Layout,
    max_h: f32,
    out: &mut TableResponse,
) {
    if rows == 0 {
        return;
    }
    let page = (view.viewport.visible.floor() as u64).max(1);
    let current = view.cursor.unwrap_or_else(|| view.viewport.first_row());
    let mut target: Option<u64> = None;
    ui.input_mut(|i| {
        let cmd = Modifiers::COMMAND;
        if i.consume_key(cmd, Key::ArrowUp) || i.consume_key(Modifiers::NONE, Key::Home) {
            target = Some(0);
        } else if i.consume_key(cmd, Key::ArrowDown) || i.consume_key(Modifiers::NONE, Key::End) {
            target = Some(rows - 1);
        } else if i.consume_key(Modifiers::NONE, Key::ArrowDown)
            || i.consume_key(Modifiers::NONE, Key::J)
        {
            target = Some((current + u64::from(view.cursor.is_some())).min(rows - 1));
        } else if i.consume_key(Modifiers::NONE, Key::ArrowUp)
            || i.consume_key(Modifiers::NONE, Key::K)
        {
            target = Some(current.saturating_sub(u64::from(view.cursor.is_some())));
        } else if i.consume_key(Modifiers::NONE, Key::PageDown)
            || i.consume_key(Modifiers::NONE, Key::Space)
        {
            target = Some((current + page).min(rows - 1));
            view.viewport.scroll_by(page as f64);
        } else if i.consume_key(Modifiers::NONE, Key::PageUp) {
            target = Some(current.saturating_sub(page));
            view.viewport.scroll_by(-(page as f64));
        } else if i.consume_key(Modifiers::NONE, Key::ArrowRight)
            || i.consume_key(Modifiers::NONE, Key::L)
        {
            view.h_offset = (view.h_offset + layout.char_width * 8.0).min(max_h);
        } else if i.consume_key(Modifiers::NONE, Key::ArrowLeft)
            || i.consume_key(Modifiers::NONE, Key::H)
        {
            view.h_offset = (view.h_offset - layout.char_width * 8.0).max(0.0);
        } else if i.consume_key(Modifiers::NONE, Key::Enter) {
            out.activated = true;
        } else if i.consume_key(Modifiers::NONE, Key::CloseBracket) {
            out.goto_mark = Some(true);
        } else if i.consume_key(Modifiers::NONE, Key::OpenBracket) {
            out.goto_mark = Some(false);
        }
    });
    if let Some(t) = target {
        view.cursor = Some(t);
        view.viewport.ensure_visible(t);
        out.cursor_moved = Some(t);
    }
}
