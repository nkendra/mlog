//! What CSV and object tables share: filters, sorting and column statistics in the background
//! (`mlog_core::table_query`), the filter bar, the statistics window, and the row detail pane.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{self, RichText, Ui};
use mlog_core::column_stats::ColumnStats;
use mlog_core::document::Notifier;
use mlog_core::lineset::LineSet;
use mlog_core::table::ScanProgress;
use mlog_core::table_query::{self, Engine, Filter, MAX_SORT_ROWS, RowOrder, Rows, SortKey};

use crate::format;
use crate::table_view::{FilterValue, TableView};

/// Work on another thread, with progress and a way to stop it.
pub struct Job<T> {
    progress: Arc<ScanProgress>,
    cancel: Arc<AtomicBool>,
    result: Arc<Mutex<Option<io::Result<T>>>>,
    pub started: Instant,
}

impl<T: Send + 'static> Job<T> {
    pub fn start(
        notifier: &Notifier,
        work: impl FnOnce(&ScanProgress, &AtomicBool) -> io::Result<T> + Send + 'static,
    ) -> Job<T> {
        let job = Job {
            progress: Arc::default(),
            cancel: Arc::default(),
            result: Arc::default(),
            started: Instant::now(),
        };
        let (progress, cancel, result, notifier) = (
            job.progress.clone(),
            job.cancel.clone(),
            job.result.clone(),
            notifier.clone(),
        );
        std::thread::spawn(move || {
            let r = work(&progress, &cancel);
            *result.lock().unwrap() = Some(r);
            notifier();
        });
        job
    }
}

impl<T> Job<T> {
    /// The result, once there is one.
    pub fn take(&self) -> Option<io::Result<T>> {
        self.result.lock().unwrap().take()
    }

    pub fn fraction(&self) -> f32 {
        let total = self.progress.total.load(Ordering::Relaxed).max(1);
        self.progress.bytes.load(Ordering::Relaxed) as f32 / total as f32
    }
}

impl<T> Drop for Job<T> {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// Most common values the statistics window lists.
const STATS_TOP: usize = 50;

/// The statistics window's column, and its statistics over the rows shown.
pub struct Stats {
    pub column: usize,
    job: Option<Job<ColumnStats>>,
    pub result: Option<ColumnStats>,
    pub error: Option<String>,
    /// The rows counted, and whether a filter chose them.
    rows: u64,
    filtered: bool,
}

impl Stats {
    #[cfg(test)]
    pub fn busy(&self) -> bool {
        self.job.is_some()
    }
}

/// A table's filter and order, and the work that applies them.
pub struct TableQuery {
    notifier: Notifier,
    engine: Option<Arc<dyn Engine>>,
    /// Every row.
    all: Rows,
    /// The filter box.
    pub filter_text: String,
    /// The filter in force.
    filter: Option<Filter>,
    filter_job: Option<Job<LineSet>>,
    pub filter_error: Option<String>,
    /// The order asked for.
    sort: Option<SortKey>,
    sort_job: Option<(Job<Vec<u32>>, SortKey)>,
    pub sort_error: Option<String>,
    /// The rows shown.
    order: RowOrder,
    /// How long the last filter or sort took.
    pub last_took: Option<Duration>,
    /// The statistics window, when open. Its statistics follow the rows shown.
    pub stats: Option<Stats>,
}

impl TableQuery {
    pub fn new(notifier: Notifier) -> TableQuery {
        TableQuery {
            notifier,
            engine: None,
            all: Rows::default(),
            filter_text: String::new(),
            filter: None,
            filter_job: None,
            filter_error: None,
            sort: None,
            sort_job: None,
            sort_error: None,
            order: RowOrder::default(),
            last_took: None,
            stats: None,
        }
    }

    /// New rows: `engine` reads them and `all` numbers them. The filter and order are applied
    /// again. With `keep` (the rows shown are still valid, as when a file grows), they stay
    /// until the new ones are ready. `names` are the columns, to read the filter again.
    /// Returns whether the rows shown changed.
    pub fn set_engine(
        &mut self,
        engine: Arc<dyn Engine>,
        all: Rows,
        keep: bool,
        names: &[String],
        view: &mut TableView,
    ) -> bool {
        self.engine = Some(engine);
        self.all = all.clone();
        let mut changed = false;
        if !keep || self.filter.is_none() {
            changed = self.set_order(RowOrder::new(all), view);
        }
        if !keep {
            self.sort_job = None;
        }
        if let Some(text) = self.filter.as_ref().map(|f| f.text().to_string()) {
            match Filter::parse(&text, names) {
                Ok(f) => self.start_filter(f),
                Err(e) => {
                    self.filter = None;
                    self.filter_error = Some(e);
                    changed |= self.set_order(RowOrder::new(self.all.clone()), view);
                    self.start_sort(view);
                }
            }
        } else {
            self.start_sort(view);
        }
        changed
    }

    /// Reads rows with `engine` from now on, without filtering or sorting again: for an
    /// engine that differs only in knowing more columns.
    pub fn replace_engine(&mut self, engine: Arc<dyn Engine>) {
        self.engine = Some(engine);
    }

    /// No rows until the next `set_engine`; the filter and order are kept for it. With
    /// `keep_sort` false, the order is dropped (its column may be gone).
    pub fn reset(&mut self, keep_sort: bool) {
        self.engine = None;
        self.all = Rows::default();
        self.order = RowOrder::default();
        self.filter_job = None;
        self.sort_job = None;
        if let Some(st) = &mut self.stats {
            st.job = None;
            st.result = None;
        }
        if !keep_sort {
            self.sort = None;
        }
    }

    /// Takes finished work. Returns whether the rows shown changed.
    pub fn update(&mut self, view: &mut TableView) -> bool {
        let mut changed = false;
        let filtered = self
            .filter_job
            .as_ref()
            .and_then(|j| j.take().map(|r| (r, j.started)));
        if let Some((result, started)) = filtered {
            self.filter_job = None;
            match result {
                Ok(set) => {
                    self.last_took = Some(started.elapsed());
                    changed |= self.set_order(RowOrder::new(Rows::Matching(Arc::new(set))), view);
                    self.start_sort(view);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => self.filter_error = Some(format!("The filter stopped: {e}")),
            }
        }
        let sorted = self
            .sort_job
            .as_ref()
            .and_then(|(j, key)| j.take().map(|r| (r, *key, j.started)));
        if let Some((result, key, started)) = sorted {
            self.sort_job = None;
            match result {
                Ok(order) => {
                    self.last_took = Some(started.elapsed());
                    let mut next = self.order.clone();
                    next.sorted = Some((key, Arc::new(order)));
                    changed |= self.set_order(next, view);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => {
                    self.sort_error = Some(e.to_string());
                    self.sort = None;
                }
            }
        }
        if let Some(st) = &mut self.stats
            && let Some(result) = st.job.as_ref().and_then(Job::take)
        {
            st.job = None;
            match result {
                Ok(stats) => st.result = Some(stats),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => st.error = Some(e.to_string()),
            }
        }
        view.sort = self.sort;
        changed
    }

    /// Shows `order`, keeping the cursor on its row when it's still shown.
    fn set_order(&mut self, order: RowOrder, view: &mut TableView) -> bool {
        let record = view.cursor.and_then(|c| self.order.record(c));
        let same_rows = match (&self.order.rows, &order.rows) {
            (Rows::All { first: a, end: b }, Rows::All { first: c, end: d }) => (a, b) == (c, d),
            (Rows::Matching(a), Rows::Matching(b)) => Arc::ptr_eq(a, b),
            _ => false,
        };
        self.order = order;
        if !same_rows {
            self.start_stats();
        }
        view.cursor = record.and_then(|r| self.order.row_of(r));
        match view.cursor {
            Some(row) => view.viewport.center_on(row),
            None => view.viewport.top = 0.0,
        }
        true
    }

    /// Filters by the filter box, or shows every row when it's empty.
    pub fn apply_filter(&mut self, names: &[String], view: &mut TableView) -> bool {
        self.filter_error = None;
        let text = self.filter_text.trim().to_string();
        if text.is_empty() {
            return self.clear_filter(view);
        }
        match Filter::parse(&text, names) {
            Ok(f) => self.start_filter(f),
            Err(e) => self.filter_error = Some(e),
        }
        false
    }

    pub fn clear_filter(&mut self, view: &mut TableView) -> bool {
        self.filter_text.clear();
        self.filter_error = None;
        let had = self.filter.take().is_some() | self.filter_job.take().is_some();
        if !had {
            return false;
        }
        let changed = self.set_order(RowOrder::new(self.all.clone()), view);
        self.start_sort(view);
        changed
    }

    fn start_filter(&mut self, filter: Filter) {
        self.sort_job = None;
        self.filter = Some(filter.clone());
        let Some(engine) = self.engine.clone() else {
            return;
        };
        self.filter_job = Some(Job::start(&self.notifier, move |progress, cancel| {
            engine.filter(&filter, progress, cancel)
        }));
    }

    /// Keeps (or drops) the rows with this value, on top of the filter in force.
    pub fn filter_to(&mut self, names: &[String], f: FilterValue, view: &mut TableView) -> bool {
        let Some(name) = names.get(f.column) else {
            return false;
        };
        let clause = format!(
            "{} {} {}",
            table_query::quote(name),
            if f.exclude { "!=" } else { "=" },
            table_query::quote(&f.value)
        );
        self.filter_text = match &self.filter {
            Some(current) if table_query::has_or(current.text()) => {
                format!("({}) and {clause}", current.text())
            }
            Some(current) => format!("{} and {clause}", current.text()),
            None => clause,
        };
        self.apply_filter(names, view)
    }

    /// Sorts by `key`, or shows rows in file order for `None`.
    pub fn set_sort(&mut self, key: Option<SortKey>, view: &mut TableView) -> bool {
        self.sort = key;
        self.sort_error = None;
        view.sort = key;
        if key.is_none() {
            self.sort_job = None;
            if self.order.sorted.is_some() {
                let mut next = self.order.clone();
                next.sorted = None;
                return self.set_order(next, view);
            }
            return false;
        }
        if self.filter_job.is_none() {
            self.start_sort(view);
        }
        false
    }

    fn start_sort(&mut self, view: &mut TableView) {
        let Some(key) = self.sort else {
            self.order.sorted = None;
            return;
        };
        if self.order.len() > MAX_SORT_ROWS {
            self.sort_error = Some(format!(
                "Sorting is limited to {} rows. Filter the table first.",
                format::count(MAX_SORT_ROWS)
            ));
            self.sort = None;
            view.sort = None;
            return;
        }
        let Some(engine) = self.engine.clone() else {
            return;
        };
        let rows = self.order.rows.clone();
        let job = Job::start(&self.notifier, move |progress, cancel| {
            engine.sort(&rows, key, progress, cancel)
        });
        self.sort_job = Some((job, key));
    }

    /// Opens the statistics window on `column`, or moves it there.
    pub fn show_stats(&mut self, column: usize) {
        self.stats = Some(Stats {
            column,
            job: None,
            result: None,
            error: None,
            rows: 0,
            filtered: false,
        });
        self.start_stats();
    }

    /// Counts the statistics window's column over the rows shown.
    fn start_stats(&mut self) {
        let Some(st) = &mut self.stats else { return };
        let Some(engine) = self.engine.clone() else {
            st.job = None;
            return;
        };
        let rows = self.order.rows.clone();
        let column = st.column;
        st.rows = rows.len();
        st.filtered = self.filter.is_some();
        st.error = None;
        st.job = Some(Job::start(&self.notifier, move |progress, cancel| {
            let mut stats = engine.stats(&rows, &[column], STATS_TOP, progress, cancel)?;
            Ok(stats.pop().unwrap_or_default())
        }));
    }

    pub fn order(&self) -> &RowOrder {
        &self.order
    }

    /// Rows shown.
    pub fn row_count(&self) -> u64 {
        self.order.len()
    }

    pub fn filtered(&self) -> bool {
        self.filter.is_some()
    }

    /// The order the rows are in.
    #[cfg(test)]
    pub fn sort_key(&self) -> Option<SortKey> {
        self.order.sort_key()
    }

    /// What runs in the background, and how far it has got.
    pub fn busy(&self) -> Option<(&'static str, f32)> {
        if let Some(job) = &self.filter_job {
            return Some(("Filtering", job.fraction()));
        }
        if let Some((job, _)) = &self.sort_job {
            return Some(("Sorting", job.fraction()));
        }
        None
    }
}

/// The filter bar: the filter box, and what the filter and sort found. Returns whether the
/// rows shown changed.
pub fn filter_bar(
    ui: &mut Ui,
    q: &mut TableQuery,
    view: &mut TableView,
    names: &[String],
    total: u64,
    busy: Option<(&'static str, f32)>,
) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        ui.label("Filter");
        let width = (ui.available_width() * 0.45).clamp(160.0, 640.0);
        let edit = ui.add(
            egui::TextEdit::singleline(&mut q.filter_text)
                .id_salt("table-filter")
                .desired_width(width)
                .hint_text("status = DOWN and value > 500, or text to find in the row"),
        );
        let entered = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        if edit.changed() {
            q.filter_error = None;
        }
        // An error stays under the box until the filter is changed.
        if let Some(e) = &q.filter_error {
            let width = edit.rect.width();
            egui::Area::new(egui::Id::unique("table-filter-error"))
                .order(egui::Order::Foreground)
                .fixed_pos(edit.rect.left_bottom() + egui::vec2(0.0, 4.0))
                .show(ui.ctx(), |ui| {
                    egui::Frame::popup(ui.style())
                        .stroke(egui::Stroke::new(1.0, ui.visuals().error_fg_color))
                        .show(ui, |ui| {
                            ui.set_max_width(width);
                            ui.label(RichText::new(e).color(ui.visuals().error_fg_color));
                        });
                });
        }
        edit.on_hover_text(
            "Columns: = != < <= > >= contains ~ (regex) !~\n\
             Combine with and, or, not and parentheses.\n\
             Other text is a regex over the whole row; text in quotes is found as written.\n\
             #3 is the third column.",
        );
        let applied = q.filter.as_ref().map(Filter::text);
        let edited = applied != Some(q.filter_text.trim());
        if entered
            || ui
                .add_enabled(
                    edited && !q.filter_text.trim().is_empty(),
                    egui::Button::new("Apply"),
                )
                .clicked()
        {
            changed |= q.apply_filter(names, view);
        }
        if ui
            .add_enabled(
                q.filter.is_some() || !q.filter_text.is_empty(),
                egui::Button::new("Clear"),
            )
            .clicked()
        {
            changed |= q.clear_filter(view);
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if let Some(key) = q.sort {
                if ui
                    .small_button("×")
                    .on_hover_text("Back to file order")
                    .clicked()
                {
                    changed |= q.set_sort(None, view);
                } else {
                    let name = names.get(key.column).cloned().unwrap_or_default();
                    let text = format!(
                        "sorted by {name}{}",
                        if key.descending { ", descending" } else { "" }
                    );
                    ui.add(egui::Label::new(RichText::new(&text).small()).truncate())
                        .on_hover_text(text);
                }
            }
            if let Some((what, fraction)) = busy.or_else(|| q.busy()) {
                ui.add(
                    egui::ProgressBar::new(fraction)
                        .desired_width(120.0)
                        .text(what),
                );
            } else if q.filter.is_some() {
                let mut text = format!(
                    "{} of {} rows",
                    format::count(q.row_count()),
                    format::count(total)
                );
                if let Some(t) = q.last_took {
                    text.push_str(&format!(" · {:.2} s", t.as_secs_f64()));
                }
                ui.add(egui::Label::new(RichText::new(&text).small()).truncate())
                    .on_hover_text(text);
            }
            if let Some(e) = &q.sort_error {
                ui.add(
                    egui::Label::new(RichText::new(e).color(ui.visuals().error_fg_color).small())
                        .truncate(),
                )
                .on_hover_text(e);
            }
        });
    });
    changed
}

/// What the statistics window asks for.
enum StatsAction {
    Close,
    Stop,
    Column(usize),
    Filter(String, bool),
}

/// The statistics window, when open: one column's counts over the rows shown, and its most
/// common values, which filter the table when clicked. Returns whether the rows shown changed.
pub fn stats_window(
    ctx: &egui::Context,
    q: &mut TableQuery,
    view: &mut TableView,
    names: &[String],
) -> bool {
    let Some(st) = &q.stats else { return false };
    let mut action = None;
    let mut open = true;
    let name = names
        .get(st.column)
        .cloned()
        .unwrap_or_else(|| (st.column + 1).to_string());
    egui::Window::new("Column Statistics")
        .id(egui::Id::unique("column-stats"))
        .open(&mut open)
        .collapsible(false)
        .resizable(true)
        .default_width(420.0)
        .pivot(egui::Align2::RIGHT_TOP)
        .default_pos(ctx.content_rect().right_top() + egui::vec2(-24.0, 96.0))
        .show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label("Column");
                egui::ComboBox::from_id_salt("stats-column")
                    .selected_text(&name)
                    .width(220.0)
                    .show_ui(ui, |ui| {
                        for (i, n) in names.iter().enumerate() {
                            if ui.selectable_label(i == st.column, n).clicked() {
                                action = Some(StatsAction::Column(i));
                            }
                        }
                    });
            });
            let scope = if st.filtered {
                format!(
                    "Over the {} rows that pass the filter",
                    format::count(st.rows)
                )
            } else {
                format!("Over all {} rows", format::count(st.rows))
            };
            ui.label(RichText::new(scope).weak().small());
            if let Some(job) = &st.job {
                ui.horizontal(|ui| {
                    ui.add(
                        egui::ProgressBar::new(job.fraction())
                            .desired_width(220.0)
                            .text("Counting"),
                    );
                    if ui.button("Stop").clicked() {
                        action = Some(StatsAction::Stop);
                    }
                });
            }
            if let Some(e) = &st.error {
                ui.label(RichText::new(e).color(ui.visuals().error_fg_color));
            }
            let Some(s) = &st.result else { return };
            ui.separator();
            stats_grid(ui, s);
            ui.separator();
            ui.strong("Most common");
            if s.top.is_empty() {
                ui.label(RichText::new("Every value is empty").weak());
                return;
            }
            egui::ScrollArea::vertical()
                .max_height(320.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    let value_width = (ui.available_width() - 190.0).max(100.0);
                    egui::Grid::new("stats-top")
                        .num_columns(3)
                        .striped(true)
                        .spacing([10.0, 3.0])
                        .show(ui, |ui| {
                            for (value, n) in &s.top {
                                if let Some(a) = top_row(ui, value, *n, s.rows, value_width) {
                                    action = Some(a);
                                }
                                ui.end_row();
                            }
                        });
                });
            if !s.exact {
                ui.label(
                    RichText::new(
                        "Too many different values to count exactly: counts may be low, and \
                         the number of different values is an estimate.",
                    )
                    .weak()
                    .small(),
                );
            }
            ui.label(
                RichText::new("Click a value to show only its rows; right-click to exclude it.")
                    .weak()
                    .small(),
            );
        });
    if !open {
        action = Some(StatsAction::Close);
    }
    match action {
        Some(StatsAction::Close) => q.stats = None,
        Some(StatsAction::Stop) => {
            if let Some(st) = &mut q.stats {
                st.job = None;
            }
        }
        Some(StatsAction::Column(column)) => q.show_stats(column),
        Some(StatsAction::Filter(value, exclude)) => {
            let column = q.stats.as_ref().map_or(0, |st| st.column);
            return q.filter_to(
                names,
                FilterValue {
                    column,
                    value,
                    exclude,
                },
                view,
            );
        }
        None => {}
    }
    false
}

/// Counts, numbers and text bounds.
fn stats_grid(ui: &mut Ui, s: &ColumnStats) {
    egui::Grid::new("stats-grid")
        .num_columns(2)
        .spacing([16.0, 3.0])
        .show(ui, |ui| {
            let row = |ui: &mut Ui, label: &str, value: String| {
                ui.label(RichText::new(label).weak());
                ui.add(egui::Label::new(RichText::new(value).monospace()).truncate());
                ui.end_row();
            };
            let distinct = if s.exact {
                format::count(s.distinct)
            } else {
                format!("about {}", format::count(s.distinct))
            };
            row(ui, "Different values", distinct);
            row(
                ui,
                "Empty",
                if s.empty == 0 {
                    "none".into()
                } else {
                    format!(
                        "{} ({})",
                        format::count(s.empty),
                        format::share(s.empty, s.rows)
                    )
                },
            );
            if s.numeric() {
                row(ui, "Numbers", "all".into());
            } else if s.numbers > 0 {
                row(
                    ui,
                    "Numbers",
                    format!(
                        "{} ({})",
                        format::count(s.numbers),
                        format::share(s.numbers, s.rows)
                    ),
                );
            }
            if let (Some(min), Some(max), Some(mean)) = (s.min_number, s.max_number, s.mean) {
                row(ui, "Minimum", format::number(min));
                row(ui, "Maximum", format::number(max));
                row(ui, "Mean", format::number(mean));
            }
            if !s.numeric()
                && let (Some(first), Some(last)) = (&s.min_text, &s.max_text)
            {
                row(ui, "First in order", one_line(first));
                row(ui, "Last in order", one_line(last));
            }
        });
}

/// One common value: the value (click to filter), its count, and its share as a bar.
fn top_row(ui: &mut Ui, value: &str, n: u64, rows: u64, width: f32) -> Option<StatsAction> {
    let mut action = None;
    let height = ui.spacing().interact_size.y;
    let label = ui
        .allocate_ui_with_layout(
            egui::vec2(width, height),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.set_min_width(width);
                ui.add(
                    egui::Label::new(RichText::new(one_line(value)).monospace())
                        .sense(egui::Sense::click())
                        .truncate(),
                )
            },
        )
        .inner
        .on_hover_text(format!(
            "{value}\n\nClick to show only rows with this value"
        ));
    if label.clicked() {
        action = Some(StatsAction::Filter(value.to_string(), false));
    }
    label.context_menu(|ui| {
        if ui.button("Filter to This Value").clicked() {
            action = Some(StatsAction::Filter(value.to_string(), false));
        }
        if ui.button("Exclude This Value").clicked() {
            action = Some(StatsAction::Filter(value.to_string(), true));
        }
        if ui.button("Copy").clicked() {
            ui.ctx().copy_text(value.to_string());
        }
    });
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        ui.label(RichText::new(format::count(n)).monospace());
    });
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(egui::vec2(60.0, 8.0), egui::Sense::hover());
        let share = if rows == 0 {
            0.0
        } else {
            n as f32 / rows as f32
        };
        let painter = ui.painter();
        painter.rect_filled(rect, 2.0, ui.visuals().faint_bg_color);
        let mut filled = rect;
        filled.set_width((rect.width() * share).max(1.0));
        painter.rect_filled(filled, 2.0, ui.visuals().selection.bg_fill);
        ui.label(RichText::new(format::share(n, rows)).small().weak());
    });
    action
}

/// `text` on one line, cut to 80 characters.
fn one_line(text: &str) -> String {
    let one = text.replace('\n', "⏎");
    if one.chars().count() > 80 {
        format!("{}…", one.chars().take(79).collect::<String>())
    } else {
        one
    }
}

/// The Columns menu: show and hide columns.
pub fn columns_menu(ui: &mut Ui, view: &mut TableView, names: &[String]) {
    let hidden = view.hidden_columns();
    let label = if hidden > 0 {
        format!("Columns ({hidden} hidden)")
    } else {
        "Columns".to_string()
    };
    ui.menu_button(label, |ui| {
        if ui.button("Show All").clicked() {
            view.show_all_columns();
        }
        ui.separator();
        egui::ScrollArea::vertical()
            .max_height(360.0)
            .show(ui, |ui| {
                for c in &mut view.columns {
                    let name = names
                        .get(c.index)
                        .cloned()
                        .unwrap_or_else(|| (c.index + 1).to_string());
                    ui.checkbox(&mut c.visible, name);
                }
            });
    });
}

/// The detail pane: every field of one row.
pub fn detail(ui: &mut Ui, title: &str, subtitle: &str, names: &[String], cells: &[String]) {
    ui.horizontal(|ui| {
        ui.strong(title);
        ui.label(RichText::new(subtitle).weak().small());
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui
                .small_button("Copy")
                .on_hover_text("Copy the fields, tab-separated")
                .clicked()
            {
                ui.ctx().copy_text(cells.join("\t"));
            }
        });
    });
    ui.separator();
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            egui::Grid::new("table-detail")
                .num_columns(2)
                .striped(true)
                .spacing([10.0, 4.0])
                .show(ui, |ui| {
                    for i in 0..cells.len().max(names.len()) {
                        let name = names.get(i).cloned().unwrap_or_else(|| (i + 1).to_string());
                        ui.label(RichText::new(name).weak());
                        let value = cells.get(i).map_or("", String::as_str);
                        ui.add(
                            egui::Label::new(RichText::new(value).monospace())
                                .wrap()
                                .selectable(true),
                        );
                        ui.end_row();
                    }
                });
        });
}
