//! CSV and TSV files as tables: finding the records in the background (`mlog_core::table`),
//! filtering and sorting them (`mlog_core::table_query`), the bars above the table, and the
//! row detail pane.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{self, RichText, Ui};
use mlog_core::document::{Notifier, Snapshot};
use mlog_core::lineset::LineSet;
use mlog_core::table::{self, Dialect, Records, ScanProgress};
use mlog_core::table_query::{self, Filter, MAX_SORT_ROWS, RowOrder, Rows, SortKey};

use crate::format;
use crate::table_view::{FilterValue, TableRow, TableSource, TableView};

/// Rows sampled for column widths.
const WIDTH_SAMPLE: u64 = 1_000;
/// Longest line read for a cell, in bytes.
const MAX_LINE: usize = 64 * 1024;

/// One file shown as a table.
pub struct CsvTable {
    pub dialect: Dialect,
    notifier: Notifier,
    snapshot: Option<Arc<Snapshot>>,
    records: Option<Arc<Records>>,
    scan: Option<(Job<Records>, (u64, u64))>,
    /// The snapshot generation and length the records are for.
    scanned: Option<(u64, u64)>,
    pub names: Vec<String>,
    pub view: TableView,
    pub detail: bool,
    pub error: Option<String>,
    /// The text view's cursor line when the table last followed it.
    pub synced_line: Option<u64>,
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
}

/// Work on another thread, with progress and a way to stop it.
struct Job<T> {
    progress: Arc<ScanProgress>,
    cancel: Arc<AtomicBool>,
    result: Arc<Mutex<Option<io::Result<T>>>>,
    started: Instant,
}

impl<T: Send + 'static> Job<T> {
    fn start(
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
    fn take(&self) -> Option<io::Result<T>> {
        self.result.lock().unwrap().take()
    }

    fn fraction(&self) -> f32 {
        let total = self.progress.total.load(Ordering::Relaxed).max(1);
        self.progress.bytes.load(Ordering::Relaxed) as f32 / total as f32
    }
}

impl<T> Drop for Job<T> {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// What the toolbar asks for.
pub enum ToolbarAction {
    ShowText,
}

impl CsvTable {
    pub fn new(dialect: Dialect, notifier: Notifier) -> CsvTable {
        CsvTable {
            dialect,
            notifier,
            snapshot: None,
            records: None,
            scan: None,
            scanned: None,
            names: Vec::new(),
            view: TableView::focused(),
            detail: false,
            error: None,
            synced_line: None,
            filter_text: String::new(),
            filter: None,
            filter_job: None,
            filter_error: None,
            sort: None,
            sort_job: None,
            sort_error: None,
            order: RowOrder::default(),
            last_took: None,
        }
    }

    /// Uses another dialect: the records are found again, and the filter and order are
    /// applied again to them.
    pub fn set_dialect(&mut self, dialect: Dialect) {
        if dialect != self.dialect {
            let keep_columns =
                dialect.delimiter == self.dialect.delimiter && dialect.quote == self.dialect.quote;
            self.dialect = dialect;
            self.records = None;
            self.scan = None;
            self.scanned = None;
            self.names.clear();
            if !keep_columns {
                self.view.columns.clear();
                self.sort = None;
            }
            self.order = RowOrder::default();
            self.filter_job = None;
            self.sort_job = None;
            self.view.cursor = None;
            self.synced_line = None;
        }
    }

    /// Takes finished work, and starts finding records when the file has changed and is
    /// indexed.
    pub fn update(&mut self, snapshot: &Arc<Snapshot>, indexing: bool) {
        self.snapshot = Some(snapshot.clone());
        let finished = self
            .scan
            .as_ref()
            .and_then(|(job, key)| job.take().map(|r| (*key, r)));
        if let Some((key, result)) = finished {
            self.scan = None;
            match result {
                Ok(records) => {
                    let same_file = self.scanned.is_some_and(|(g, _)| g == key.0);
                    self.records = Some(Arc::new(records));
                    self.scanned = Some(key);
                    self.error = None;
                    self.read_names(snapshot);
                    self.records_changed(same_file);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => self.error = Some(format!("Can't read the records: {e}")),
            }
        }
        let filtered = self
            .filter_job
            .as_ref()
            .and_then(|j| j.take().map(|r| (r, j.started)));
        if let Some((result, started)) = filtered {
            self.filter_job = None;
            match result {
                Ok(set) => {
                    self.last_took = Some(started.elapsed());
                    self.set_order(RowOrder::new(Rows::Matching(Arc::new(set))));
                    self.start_sort();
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
                    self.set_order(next);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => {
                    self.sort_error = Some(e.to_string());
                    self.sort = None;
                }
            }
        }
        self.view.sort = self.sort;
        if indexing || self.scan.is_some() {
            return;
        }
        let len = snapshot.index.read().unwrap().scanned_to();
        let key = (snapshot.generation, len);
        if self.scanned == Some(key) || self.error.is_some() {
            return;
        }
        let (source, dialect) = (snapshot.clone(), self.dialect);
        let job = Job::start(&self.notifier, move |progress, cancel| {
            table::scan(&source.source, len, &dialect, progress, cancel)
        });
        self.scan = Some((job, key));
    }

    /// New records: every row, filtered and sorted again. When the file only grew, the rows
    /// shown stay until the new ones are ready.
    fn records_changed(&mut self, same_file: bool) {
        let all = self.all_rows();
        if !same_file || self.filter.is_none() {
            self.set_order(RowOrder::new(all));
        }
        if !same_file {
            self.sort_job = None;
        }
        if let Some(text) = self.filter.as_ref().map(|f| f.text().to_string()) {
            match Filter::parse(&text, &self.names) {
                Ok(f) => self.start_filter(f),
                Err(e) => {
                    self.filter = None;
                    self.filter_error = Some(e);
                    self.start_sort();
                }
            }
        } else {
            self.start_sort();
        }
    }

    fn all_rows(&self) -> Rows {
        let len = self.records.as_ref().map_or(0, |r| r.len());
        Rows::All {
            first: u64::from(self.dialect.header).min(len),
            end: len,
        }
    }

    /// Shows `order`, keeping the cursor on its record when it's still shown.
    fn set_order(&mut self, order: RowOrder) {
        let record = self.view.cursor.and_then(|c| self.order.record(c));
        self.order = order;
        self.view.cursor = record.and_then(|r| self.order.row_of(r));
        if let Some(row) = self.view.cursor {
            self.view.viewport.center_on(row);
        } else {
            self.view.viewport.top = 0.0;
        }
        // The text view's cursor stays where it was; follow it again if the row moved.
        if record.is_none() {
            self.synced_line = None;
        }
    }

    /// Filters by the filter box, or shows every row when it's empty.
    pub fn apply_filter(&mut self) {
        self.filter_error = None;
        let text = self.filter_text.trim().to_string();
        if text.is_empty() {
            self.clear_filter();
            return;
        }
        match Filter::parse(&text, &self.names) {
            Ok(f) => self.start_filter(f),
            Err(e) => self.filter_error = Some(e),
        }
    }

    pub fn clear_filter(&mut self) {
        self.filter_text.clear();
        self.filter_error = None;
        let had = self.filter.take().is_some() || self.filter_job.take().is_some();
        if had {
            self.set_order(RowOrder::new(self.all_rows()));
            self.start_sort();
        }
    }

    fn start_filter(&mut self, filter: Filter) {
        self.sort_job = None;
        self.filter = Some(filter.clone());
        let (Some(snapshot), Some(records)) = (self.snapshot.clone(), self.records.clone()) else {
            return;
        };
        let dialect = self.dialect;
        self.filter_job = Some(Job::start(&self.notifier, move |progress, cancel| {
            table_query::filter(&snapshot, &records, &dialect, &filter, progress, cancel)
        }));
    }

    /// Keeps (or drops) the rows with this value, on top of the filter in force.
    pub fn filter_to(&mut self, f: FilterValue) {
        let Some(name) = self.names.get(f.column) else {
            return;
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
        self.apply_filter();
    }

    /// Sorts by `key`, or shows rows in file order for `None`.
    pub fn set_sort(&mut self, key: Option<SortKey>) {
        self.sort = key;
        self.sort_error = None;
        self.view.sort = key;
        if key.is_none() {
            self.sort_job = None;
            if self.order.sorted.is_some() {
                let mut next = self.order.clone();
                next.sorted = None;
                self.set_order(next);
            }
            return;
        }
        if self.filter_job.is_none() {
            self.start_sort();
        }
    }

    fn start_sort(&mut self) {
        let Some(key) = self.sort else {
            if self.order.sorted.is_some() {
                self.order.sorted = None;
            }
            return;
        };
        if self.order.len() > MAX_SORT_ROWS {
            self.sort_error = Some(format!(
                "Sorting is limited to {} rows. Filter the table first.",
                format::count(MAX_SORT_ROWS)
            ));
            self.sort = None;
            self.view.sort = None;
            return;
        }
        let (Some(snapshot), Some(records)) = (self.snapshot.clone(), self.records.clone()) else {
            return;
        };
        let (dialect, rows) = (self.dialect, self.order.rows.clone());
        let job = Job::start(&self.notifier, move |progress, cancel| {
            table_query::sort(&snapshot, &records, &dialect, &rows, key, progress, cancel)
        });
        self.sort_job = Some((job, key));
    }

    /// Column names from the header row (or numbers), and widths from the first rows.
    fn read_names(&mut self, snapshot: &Snapshot) {
        let Some(records) = &self.records else { return };
        let skip = u64::from(self.dialect.header);
        let sample = table::read_rows(
            snapshot,
            records,
            &self.dialect,
            skip,
            WIDTH_SAMPLE,
            MAX_LINE,
        )
        .unwrap_or_default();
        let mut fields: Vec<Vec<String>> = sample.into_iter().map(|r| r.fields).collect();
        // The last rows too: ids and counters grow down the file.
        let total = records.len();
        if total > skip + WIDTH_SAMPLE {
            let tail = 200.min(total - skip - WIDTH_SAMPLE);
            if let Ok(rows) = table::read_rows(
                snapshot,
                records,
                &self.dialect,
                total - tail,
                tail,
                MAX_LINE,
            ) {
                fields.extend(rows.into_iter().map(|r| r.fields));
            }
        }
        let columns = fields.iter().map(Vec::len).max().unwrap_or(0);
        let mut names = if self.dialect.header {
            table::read_rows(snapshot, records, &self.dialect, 0, 1, MAX_LINE)
                .ok()
                .and_then(|mut r| r.pop())
                .map(|r| r.fields)
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        for i in names.len()..columns {
            names.push(format!("{}", i + 1));
        }
        if self.view.columns.len() != names.len() {
            let widths = table::column_widths(&names, &fields, crate::table_view::MIN_COLUMN, 40);
            self.view.set_columns(&widths);
        }
        self.names = names;
    }

    /// What runs in the background, and how far it has got.
    pub fn busy(&self) -> Option<(&'static str, f32)> {
        if let Some((job, _)) = &self.scan {
            return Some(("Finding records", job.fraction()));
        }
        if let Some(job) = &self.filter_job {
            return Some(("Filtering", job.fraction()));
        }
        if let Some((job, _)) = &self.sort_job {
            return Some(("Sorting", job.fraction()));
        }
        None
    }

    pub fn records(&self) -> Option<&Arc<Records>> {
        self.records.as_ref()
    }

    /// Rows shown.
    pub fn row_count(&self) -> u64 {
        self.order.len()
    }

    /// Data rows in the file (not counting the header).
    pub fn total_rows(&self) -> u64 {
        self.records.as_ref().map_or(0, |r| {
            r.len().saturating_sub(u64::from(self.dialect.header))
        })
    }

    pub fn filtered(&self) -> bool {
        self.filter.is_some()
    }

    /// The order the rows are in.
    #[cfg(test)]
    pub fn sort_key(&self) -> Option<SortKey> {
        self.order.sort_key()
    }

    /// The row that holds `line`, or the nearest one shown.
    pub fn row_of_line(&self, line: u64) -> Option<u64> {
        let r = self.records.as_ref()?;
        let line = line.min(r.lines().saturating_sub(1));
        self.order.row_of(r.record_of_line(line))
    }

    /// The first line of `row`.
    pub fn line_of_row(&self, row: u64) -> Option<u64> {
        let r = self.records.as_ref()?;
        Some(r.first_line(self.order.record(row)?))
    }

    /// The rows to show and the view to show them in.
    pub fn parts<'a>(
        &'a mut self,
        snapshot: &'a Snapshot,
    ) -> (Option<CsvSource<'a>>, &'a mut TableView) {
        let source = self.records.as_ref().map(|records| CsvSource {
            snapshot,
            records,
            dialect: &self.dialect,
            names: &self.names,
            order: &self.order,
        });
        (source, &mut self.view)
    }

    pub fn source<'a>(&'a self, snapshot: &'a Snapshot) -> Option<CsvSource<'a>> {
        Some(CsvSource {
            snapshot,
            records: self.records.as_ref()?,
            dialect: &self.dialect,
            names: &self.names,
            order: &self.order,
        })
    }
}

/// A table's rows, read from the file as they are shown.
pub struct CsvSource<'a> {
    snapshot: &'a Snapshot,
    records: &'a Records,
    dialect: &'a Dialect,
    names: &'a [String],
    order: &'a RowOrder,
}

impl TableSource for CsvSource<'_> {
    fn row_count(&self) -> u64 {
        self.order.len()
    }

    fn total_rows(&self) -> u64 {
        self.records
            .len()
            .saturating_sub(u64::from(self.dialect.header))
    }

    fn column_names(&self) -> &[String] {
        self.names
    }

    fn rows(&self, first: u64, count: u64) -> Vec<TableRow> {
        let skip = u64::from(self.dialect.header);
        let end = (first + count).min(self.order.len());
        let mut out = Vec::with_capacity(end.saturating_sub(first) as usize);
        let mut row = first;
        // Read runs of consecutive records at once.
        while row < end {
            let Some(start) = self.order.record(row) else {
                break;
            };
            let mut n = 1;
            while row + n < end && self.order.record(row + n) == Some(start + n) {
                n += 1;
            }
            let read = table::read_rows(
                self.snapshot,
                self.records,
                self.dialect,
                start,
                n,
                MAX_LINE,
            )
            .unwrap_or_default();
            for (i, r) in read.into_iter().enumerate() {
                out.push(TableRow {
                    number: row + i as u64,
                    original: r.record - skip,
                    line: r.line,
                    cells: r.fields,
                });
            }
            row += n;
        }
        out
    }
}

/// The filter bar: the filter box, and what the filter and sort found.
pub fn filter_bar(ui: &mut Ui, table: &mut CsvTable) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        ui.label("Filter");
        let width = (ui.available_width() * 0.5).clamp(200.0, 640.0);
        let edit = ui.add(
            egui::TextEdit::singleline(&mut table.filter_text)
                .id_salt("csv-filter")
                .desired_width(width)
                .hint_text("status = DOWN and value > 500, or text to find in the row"),
        );
        let entered = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        if edit.changed() {
            table.filter_error = None;
        }
        // An error stays under the box until the filter is changed.
        if let Some(e) = &table.filter_error {
            let width = edit.rect.width();
            egui::Area::new(egui::Id::unique("csv-filter-error"))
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
        let applied = table.filter.as_ref().map(Filter::text);
        let changed = applied != Some(table.filter_text.trim());
        if entered
            || ui
                .add_enabled(
                    changed && !table.filter_text.trim().is_empty(),
                    egui::Button::new("Apply"),
                )
                .clicked()
        {
            table.apply_filter();
        }
        if ui
            .add_enabled(
                table.filter.is_some() || !table.filter_text.is_empty(),
                egui::Button::new("Clear"),
            )
            .clicked()
        {
            table.clear_filter();
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if let Some(key) = table.sort {
                if ui
                    .small_button("×")
                    .on_hover_text("Back to file order")
                    .clicked()
                {
                    table.set_sort(None);
                } else {
                    let name = table.names.get(key.column).cloned().unwrap_or_default();
                    ui.label(
                        RichText::new(format!(
                            "sorted by {name}{}",
                            if key.descending { ", descending" } else { "" }
                        ))
                        .small(),
                    );
                }
            }
            if let Some((what, fraction)) = table.busy() {
                ui.add(
                    egui::ProgressBar::new(fraction)
                        .desired_width(120.0)
                        .text(what),
                );
            } else if table.filter.is_some() {
                let mut text = format!(
                    "{} of {} rows",
                    format::count(table.row_count()),
                    format::count(table.total_rows())
                );
                if let Some(t) = table.last_took {
                    text.push_str(&format!(" · {:.2} s", t.as_secs_f64()));
                }
                ui.label(RichText::new(text).small());
            }
            if let Some(e) = &table.sort_error {
                ui.add(
                    egui::Label::new(RichText::new(e).color(ui.visuals().error_fg_color).small())
                        .truncate(),
                )
                .on_hover_text(e);
            }
        });
    });
}

/// The bar above the table: how the file is read, its size, and the columns.
pub fn toolbar(ui: &mut Ui, table: &mut CsvTable) -> Option<ToolbarAction> {
    let mut action = None;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let mut dialect = table.dialect;
        egui::ComboBox::from_id_salt("csv-delimiter")
            .selected_text(dialect.delimiter_name())
            .width(96.0)
            .show_ui(ui, |ui| {
                for d in *b",\t;| " {
                    ui.selectable_value(&mut dialect.delimiter, d, table::delimiter_name(d));
                }
            })
            .response
            .on_hover_text("The character between fields");
        ui.checkbox(&mut dialect.header, "Header row")
            .on_hover_text("The first record names the columns");
        let mut quoted = dialect.quote.is_some();
        if ui
            .checkbox(&mut quoted, "Quotes")
            .on_hover_text("Fields in double quotes may hold delimiters and newlines")
            .changed()
        {
            dialect.quote = quoted.then_some(b'"');
        }
        table.set_dialect(dialect);
        ui.separator();
        let hidden = table.view.hidden_columns();
        let label = if hidden > 0 {
            format!("Columns ({hidden} hidden)")
        } else {
            "Columns".to_string()
        };
        ui.menu_button(label, |ui| {
            if ui.button("Show All").clicked() {
                table.view.show_all_columns();
            }
            ui.separator();
            egui::ScrollArea::vertical()
                .max_height(360.0)
                .show(ui, |ui| {
                    for c in &mut table.view.columns {
                        let name = table
                            .names
                            .get(c.index)
                            .cloned()
                            .unwrap_or_else(|| (c.index + 1).to_string());
                        ui.checkbox(&mut c.visible, name);
                    }
                });
        });
        ui.toggle_value(&mut table.detail, "Row Details")
            .on_hover_text("Every field of the current row (Enter or double-click)");
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui
                .small_button("Text View")
                .on_hover_text("Show the file as lines of text")
                .clicked()
            {
                action = Some(ToolbarAction::ShowText);
            }
            if let Some(r) = table.records() {
                let mut text = format!("{} rows", format::count(table.total_rows()));
                if r.multiline() {
                    text.push_str(", some with fields over several lines");
                }
                let label = ui.label(RichText::new(text).weak().small());
                if r.stray_quotes > 0 {
                    label.on_hover_text(format!(
                        "{} quotes didn't close a field within {} lines, so they were taken \
                         as text",
                        r.stray_quotes,
                        format::count(table::MAX_RECORD_LINES)
                    ));
                }
            }
            if let Some(e) = &table.error {
                ui.colored_label(ui.visuals().error_fg_color, e);
            }
        });
    });
    action
}

/// The detail pane: every field of the current row.
pub fn detail(ui: &mut Ui, table: &CsvTable, snapshot: &Snapshot) {
    let Some(row) = table.view.cursor else {
        ui.label(RichText::new("Pick a row to see its fields.").weak());
        return;
    };
    let Some(source) = table.source(snapshot) else {
        return;
    };
    let Some(r) = source.rows(row, 1).pop() else {
        return;
    };
    ui.horizontal(|ui| {
        ui.strong(format!("Row {}", format::count(r.original + 1)));
        ui.label(
            RichText::new(format!("line {}", format::count(r.line + 1)))
                .weak()
                .small(),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui
                .small_button("Copy")
                .on_hover_text("Copy the fields, tab-separated")
                .clicked()
            {
                ui.ctx().copy_text(r.cells.join("\t"));
            }
        });
    });
    ui.separator();
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            egui::Grid::new("csv-detail")
                .num_columns(2)
                .striped(true)
                .spacing([10.0, 4.0])
                .show(ui, |ui| {
                    let count = r.cells.len().max(table.names.len());
                    for i in 0..count {
                        let name = table
                            .names
                            .get(i)
                            .cloned()
                            .unwrap_or_else(|| (i + 1).to_string());
                        ui.label(RichText::new(name).weak());
                        let value = r.cells.get(i).map_or("", String::as_str);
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
