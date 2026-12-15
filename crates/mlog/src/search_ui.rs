//! Search in the GUI: the search bar and filtered view, Quick Find, and the overview bar.

use std::sync::Arc;

use eframe::egui::{
    self, Color32, CornerRadius, Id, Key, Rect, RichText, Sense, Stroke, StrokeKind, Ui, Vec2,
};
use mlog_core::document::{Notifier, Snapshot};
use mlog_core::marks::{Filtered, Marks};
use mlog_core::search::{Find, MatchSet, Matcher, Mode, Query, Session};
use mlog_core::view::Viewport;

use crate::format;
use crate::log_view::{MARK_COLOR, MAX_LAYOUT_BYTES, Row, RowSource};

/// Colours of search matches and Quick Find matches.
pub const MATCH_BG: Color32 = Color32::from_rgb(0xf2, 0xc5, 0x3d);
pub const QUICK_BG: Color32 = Color32::from_rgb(0xff, 0x8c, 0x2a);
pub const MATCH_FG: Color32 = Color32::from_rgb(0x10, 0x10, 0x10);

/// The search bar's state and the search it runs.
#[derive(Default)]
pub struct SearchState {
    pub text: String,
    pub mode: Mode,
    pub ignore_case: bool,
    pub invert: bool,
    /// Why the text can't be searched for, shown under the field while typing.
    pub error: Option<String>,
    pub session: Option<Session>,
    /// Give the field keyboard focus on the next frame.
    pub focus: bool,
    checked: Option<Query>,
    history_pos: Option<usize>,
}

impl SearchState {
    pub fn query(&self) -> Query {
        Query {
            pattern: self.text.clone(),
            mode: self.mode,
            ignore_case: self.ignore_case,
            invert: self.invert,
        }
    }

    /// Checks the pattern when it changes, for the inline error.
    fn validate(&mut self) {
        let query = self.query();
        if self.checked.as_ref() == Some(&query) {
            return;
        }
        self.error = if query.pattern.is_empty() {
            None
        } else {
            Matcher::new(&query).err()
        };
        self.checked = Some(query);
    }

    /// Starts searching for the current text.
    /// Starts searching for the current text. Returns false if it can't be searched for.
    pub fn run(&mut self, notifier: Notifier) -> bool {
        match Matcher::new(&self.query()) {
            Ok(matcher) => {
                self.session = Some(Session::new(Arc::new(matcher), notifier));
                self.error = None;
                self.history_pos = None;
                true
            }
            Err(err) => {
                self.error = Some(err);
                false
            }
        }
    }

    /// Sets the bar to `query`, as when a file's last search is restored.
    pub fn set_query(&mut self, query: &Query) {
        self.text = query.pattern.clone();
        self.mode = query.mode;
        self.ignore_case = query.ignore_case;
        self.invert = query.invert;
    }

    /// The query of the running search, if any.
    pub fn active_query(&self) -> Option<Query> {
        self.session.as_ref().map(|s| s.matcher().query().clone())
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.session = None;
        self.error = None;
        self.history_pos = None;
    }

    pub fn results(&self) -> Option<MatchSet> {
        self.session.as_ref().map(Session::results)
    }

    pub fn matcher(&self) -> Option<Arc<Matcher>> {
        self.session.as_ref().map(|s| s.matcher().clone())
    }

    /// "1,234 matches", with progress while searching.
    pub fn status(&self, file_len: u64) -> Option<String> {
        let session = self.session.as_ref()?;
        let results = session.results();
        let what = if session.matcher().query().invert {
            "lines don't match"
        } else {
            "matches"
        };
        let mut text = if results.len() == 1 && !session.matcher().query().invert {
            "1 match".to_string()
        } else {
            format!("{} {what}", format::count(results.len()))
        };
        if session.is_running() {
            text.push_str(&format!(
                ", searching {}",
                format::percent(session.searched_bytes(), file_len)
            ));
        } else if let Some(elapsed) = session.first_pass {
            text.push_str(&format!(" in {:.1} s", elapsed.as_secs_f64()));
        }
        if let Some(err) = session.error() {
            text.push_str(&format!(" (stopped: {err})"));
        }
        Some(text)
    }
}

/// What the search bar asks the app to do.
#[derive(Default)]
pub struct BarResponse {
    pub run: bool,
    pub clear: bool,
    /// Escape: give focus back to the main view.
    pub leave: bool,
}

/// The search bar: pattern, mode, options, search and clear buttons, history and status.
pub fn search_bar(
    ui: &mut Ui,
    state: &mut SearchState,
    history: &[String],
    file_len: u64,
) -> BarResponse {
    let mut out = BarResponse::default();
    state.validate();
    ui.horizontal(|ui| {
        ui.label("Search");
        let edit = egui::TextEdit::singleline(&mut state.text)
            .id(Id::unique("search-field"))
            .desired_width((ui.available_width() - 560.0).clamp(140.0, 700.0))
            .font(egui::TextStyle::Monospace)
            .hint_text("pattern, then Enter");
        let field = ui.add(edit);
        if state.focus {
            field.request_focus();
            state.focus = false;
        }
        if field.has_focus() {
            // Up and Down step through earlier searches.
            let (up, down) =
                ui.input(|i| (i.key_pressed(Key::ArrowUp), i.key_pressed(Key::ArrowDown)));
            if (up || down) && !history.is_empty() {
                let pos = match (state.history_pos, up) {
                    (None, true) => Some(0),
                    (None, false) => None,
                    (Some(p), true) => Some((p + 1).min(history.len() - 1)),
                    (Some(0), false) => None,
                    (Some(p), false) => Some(p - 1),
                };
                state.history_pos = pos;
                state.text = pos.map(|p| history[p].clone()).unwrap_or_default();
            }
        }
        if field.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
            out.run = true;
            state.focus = true; // keep typing
        }
        if field.lost_focus() && ui.input(|i| i.key_pressed(Key::Escape)) {
            out.leave = true;
        }
        ui.menu_button(state.mode.name(), |ui| {
            for mode in Mode::ALL {
                if ui
                    .selectable_label(state.mode == mode, mode.name())
                    .clicked()
                {
                    state.mode = mode;
                    ui.close();
                }
            }
        })
        .response
        .on_hover_text("How the pattern is read");
        ui.toggle_value(&mut state.ignore_case, "Aa")
            .on_hover_text("Ignore case");
        ui.toggle_value(&mut state.invert, "Not")
            .on_hover_text("Show lines that don't match");
        if ui.button("Search").clicked() {
            out.run = true;
        }
        if ui
            .add_enabled(
                !state.text.is_empty() || state.session.is_some(),
                egui::Button::new("×"),
            )
            .on_hover_text("Clear the search")
            .clicked()
        {
            out.clear = true;
        }
        ui.menu_button("History", |ui| {
            if history.is_empty() {
                ui.label(RichText::new("No searches yet").weak());
            }
            for h in history.iter().take(20) {
                if ui.button(RichText::new(h).monospace()).clicked() {
                    state.text = h.clone();
                    out.run = true;
                }
            }
        });
        if let Some(status) = state.status(file_len) {
            ui.label(status);
        }
    });
    if let Some(err) = &state.error {
        ui.colored_label(ui.visuals().error_fg_color, err);
    }
    out
}

/// The rows of the filtered view: matching and marked lines, in file order.
pub struct FilteredRows {
    pub snapshot: Arc<Snapshot>,
    pub results: Filtered,
    pub line_count: u64,
    pub longest: u64,
}

impl RowSource for FilteredRows {
    fn row_count(&self) -> u64 {
        self.results.len()
    }

    fn rows(&self, first: u64, count: u64) -> Vec<Row> {
        let mut out = Vec::new();
        for row in first..first.saturating_add(count).min(self.results.len()) {
            let Some(line) = self.results.nth(row) else {
                break;
            };
            if let Ok(lines) = self.snapshot.lines(line, 1, MAX_LAYOUT_BYTES) {
                out.extend(lines.into_iter().map(|l| Row {
                    line: l.number,
                    text: l.text,
                    truncated_from: l.truncated.then_some(l.len),
                }));
            }
        }
        out
    }

    fn longest_line(&self) -> u64 {
        self.longest
    }

    fn row_for_line(&self, line: u64) -> u64 {
        self.results
            .rank(line)
            .min(self.results.len().saturating_sub(1))
    }

    fn line_count(&self) -> u64 {
        self.line_count
    }

    fn last_line(&self) -> u64 {
        self.results
            .nth(self.results.len().saturating_sub(1))
            .map_or(1, |l| l + 1)
    }
}

/// Quick Find (`/`): find text forward or backward from the current line of the main view,
/// without filtering.
#[derive(Default)]
pub struct QuickFind {
    pub open: bool,
    pub text: String,
    pub ignore_case: bool,
    pub regex: bool,
    pub focus: bool,
    pub matcher: Option<Arc<Matcher>>,
    pub error: Option<String>,
    pub find: Option<Find>,
    pub status: Option<String>,
    compiled: Option<Query>,
}

impl QuickFind {
    pub fn query(&self) -> Query {
        Query {
            pattern: self.text.clone(),
            mode: if self.regex { Mode::Regex } else { Mode::Fixed },
            ignore_case: self.ignore_case,
            invert: false,
        }
    }

    /// Recompiles the matcher when the text or options change, so matches are highlighted
    /// while typing.
    pub fn update_matcher(&mut self) {
        let query = self.query();
        if self.compiled.as_ref() == Some(&query) {
            return;
        }
        self.compiled = Some(query.clone());
        if query.pattern.is_empty() {
            self.matcher = None;
            self.error = None;
            return;
        }
        match Matcher::new(&query) {
            Ok(m) => {
                self.matcher = Some(Arc::new(m));
                self.error = None;
            }
            Err(err) => {
                self.matcher = None;
                self.error = Some(err);
            }
        }
    }

    /// Looks for the next (or previous) match from `from_line` in the background.
    pub fn start(
        &mut self,
        snapshot: Arc<Snapshot>,
        from_line: u64,
        forward: bool,
        notifier: Notifier,
    ) {
        self.update_matcher();
        let Some(matcher) = self.matcher.clone() else {
            self.status = Some("Type something to find".into());
            return;
        };
        self.status = Some("Searching…".into());
        self.find = Some(Find::start(snapshot, matcher, from_line, forward, notifier));
    }

    /// The finished search's result: `Some(Some(line))` for a match, `Some(None)` for none.
    pub fn poll(&mut self) -> Option<Option<u64>> {
        let find = self.find.as_ref()?;
        let result = find.poll()?;
        let forward = find.forward;
        self.find = None;
        match result {
            Ok(Some(line)) => {
                self.status = None;
                Some(Some(line))
            }
            Ok(None) => {
                self.status = Some(if forward {
                    "No more matches below".into()
                } else {
                    "No more matches above".into()
                });
                Some(None)
            }
            Err(err) => {
                self.status = Some(format!("Find failed: {err}"));
                Some(None)
            }
        }
    }
}

/// What the Quick Find bar asks for.
#[derive(Default)]
pub struct QuickResponse {
    /// Find forward (true) or backward (false).
    pub find: Option<bool>,
    pub close: bool,
}

pub fn quick_find_bar(ui: &mut Ui, q: &mut QuickFind) -> QuickResponse {
    let mut out = QuickResponse::default();
    ui.horizontal(|ui| {
        ui.label("Find");
        let field = ui.add(
            egui::TextEdit::singleline(&mut q.text)
                .id(Id::unique("quick-find-field"))
                .desired_width(260.0)
                .font(egui::TextStyle::Monospace)
                .hint_text("Enter: next, Shift+Enter: previous"),
        );
        if q.focus {
            field.request_focus();
            q.focus = false;
        }
        if field.lost_focus() {
            let (enter, shift, escape) = ui.input(|i| {
                (
                    i.key_pressed(Key::Enter),
                    i.modifiers.shift,
                    i.key_pressed(Key::Escape),
                )
            });
            if enter {
                out.find = Some(!shift);
                q.focus = true;
            }
            if escape {
                out.close = true;
            }
        }
        ui.toggle_value(&mut q.ignore_case, "Aa")
            .on_hover_text("Ignore case");
        ui.toggle_value(&mut q.regex, ".*")
            .on_hover_text("Regular expression");
        if ui
            .button("Previous")
            .on_hover_text("Shift+Enter, or N in the view")
            .clicked()
        {
            out.find = Some(false);
        }
        if ui
            .button("Next")
            .on_hover_text("Enter, or n in the view")
            .clicked()
        {
            out.find = Some(true);
        }
        if let Some(err) = &q.error {
            ui.colored_label(ui.visuals().error_fg_color, err);
        } else if let Some(status) = &q.status {
            ui.label(status);
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.button("×").on_hover_text("Close (Esc)").clicked() {
                out.close = true;
            }
        });
    });
    q.update_matcher();
    out
}

/// Width of the overview bar.
pub const OVERVIEW_WIDTH: f32 = 14.0;

/// The overview bar: where matches are in the whole file, and which part is on screen. Click
/// or drag to jump. Returns the line to jump to.
pub fn overview(
    ui: &mut Ui,
    rect: Rect,
    line_count: u64,
    results: Option<&MatchSet>,
    marks: &Marks,
    viewport: &Viewport,
) -> Option<u64> {
    let response = ui.interact(rect, Id::unique("overview"), Sense::click_and_drag());
    let painter = ui.painter_at(rect);
    let visuals = ui.visuals();
    // An opaque fill: `faint_bg_color` is a tint that shows whatever is underneath.
    painter.rect_filled(rect, CornerRadius::ZERO, visuals.extreme_bg_color);
    painter.line_segment(
        [rect.left_top(), rect.left_bottom()],
        Stroke::new(1.0, visuals.widgets.noninteractive.bg_stroke.color),
    );
    if line_count == 0 {
        return None;
    }
    let height = rect.height().max(1.0);
    let line_at = |y: f32| -> u64 {
        let f = ((y - rect.top()) / height).clamp(0.0, 1.0) as f64;
        ((f * line_count as f64) as u64).min(line_count - 1)
    };
    if let Some(results) = results
        && !results.is_empty()
    {
        // One tick per pixel row that holds at least one match.
        let rows = height.floor() as u64;
        for y in 0..rows {
            let from = y * line_count / rows;
            let to = ((y + 1) * line_count / rows).max(from + 1);
            if results.rank(to) > results.rank(from) {
                let top = rect.top() + y as f32;
                painter.rect_filled(
                    Rect::from_min_size(
                        egui::pos2(rect.left() + 2.0, top),
                        Vec2::new(rect.width() - 4.0, 1.0),
                    ),
                    CornerRadius::ZERO,
                    MATCH_BG,
                );
            }
        }
    }
    if !marks.is_empty() {
        // Marks on top, in their own colour, a little taller so a single one stands out.
        let rows = height.floor() as u64;
        for mark in marks.iter() {
            let y = (mark.min(line_count - 1) * rows / line_count) as f32;
            painter.rect_filled(
                Rect::from_min_size(
                    egui::pos2(rect.left() + 1.0, rect.top() + y - 1.0),
                    Vec2::new(rect.width() - 2.0, 3.0),
                ),
                CornerRadius::ZERO,
                MARK_COLOR,
            );
        }
    }
    // The part of the file on screen.
    let top = rect.top() + (viewport.top / line_count as f64) as f32 * height;
    let bottom = rect.top()
        + ((viewport.top + viewport.visible) / line_count as f64).min(1.0) as f32 * height;
    painter.rect_stroke(
        Rect::from_x_y_ranges(
            rect.left() + 1.0..=rect.right() - 1.0,
            top..=bottom.max(top + 3.0),
        ),
        CornerRadius::same(2),
        Stroke::new(1.0, visuals.strong_text_color().gamma_multiply(0.7)),
        StrokeKind::Inside,
    );
    if (response.clicked() || response.dragged())
        && let Some(pos) = response.interact_pointer_pos()
    {
        return Some(line_at(pos.y));
    }
    None
}
