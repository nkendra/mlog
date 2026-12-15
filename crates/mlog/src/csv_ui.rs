//! CSV and TSV files as tables: finding the records in the background (`mlog_core::table`),
//! the toolbar above the table, and the rows it shows. Filters and sorting are in `table_ui`.

use std::io;
use std::sync::Arc;

use eframe::egui::{self, RichText, Ui};
use mlog_core::document::{Notifier, Snapshot};
use mlog_core::table::{self, Dialect, Records};
use mlog_core::table_query::{CsvEngine, RowOrder, Rows, SortKey};

use crate::format;
use crate::table_ui::{Job, TableQuery};
use crate::table_view::{FilterValue, TableRow, TableSource, TableView};

/// Rows sampled for column widths.
const WIDTH_SAMPLE: u64 = 1_000;
/// Longest line read for a cell, in bytes.
const MAX_LINE: usize = 64 * 1024;

/// One file shown as a table.
pub struct CsvTable {
    pub dialect: Dialect,
    notifier: Notifier,
    records: Option<Arc<Records>>,
    scan: Option<(Job<Records>, (u64, u64))>,
    /// The snapshot generation and length the records are for.
    scanned: Option<(u64, u64)>,
    pub names: Vec<String>,
    pub view: TableView,
    pub query: TableQuery,
    pub detail: bool,
    pub error: Option<String>,
    /// The text view's cursor line when the table last followed it.
    pub synced_line: Option<u64>,
}

/// What the toolbar asks for.
pub enum ToolbarAction {
    ShowText,
}

impl CsvTable {
    pub fn new(dialect: Dialect, notifier: Notifier) -> CsvTable {
        CsvTable {
            dialect,
            query: TableQuery::new(notifier.clone()),
            notifier,
            records: None,
            scan: None,
            scanned: None,
            names: Vec::new(),
            view: TableView::focused(),
            detail: false,
            error: None,
            synced_line: None,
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
            }
            self.query.reset(keep_columns);
            self.view.cursor = None;
            self.synced_line = None;
        }
    }

    /// Takes finished work, and starts finding records when the file has changed and is
    /// indexed.
    pub fn update(&mut self, snapshot: &Arc<Snapshot>, indexing: bool) {
        let finished = self
            .scan
            .as_ref()
            .and_then(|(job, key)| job.take().map(|r| (*key, r)));
        if let Some((key, result)) = finished {
            self.scan = None;
            match result {
                Ok(records) => {
                    let same_file = self.scanned.is_some_and(|(g, _)| g == key.0);
                    let records = Arc::new(records);
                    self.records = Some(records.clone());
                    self.scanned = Some(key);
                    self.error = None;
                    self.read_names(snapshot);
                    let engine = CsvEngine {
                        snapshot: snapshot.clone(),
                        records,
                        dialect: self.dialect,
                    };
                    let all = self.all_rows();
                    if self.query.set_engine(
                        Arc::new(engine),
                        all,
                        same_file,
                        &self.names,
                        &mut self.view,
                    ) {
                        self.synced_line = None;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => self.error = Some(format!("Can't read the records: {e}")),
            }
        }
        if self.query.update(&mut self.view) {
            self.synced_line = None;
        }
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

    fn all_rows(&self) -> Rows {
        let len = self.records.as_ref().map_or(0, |r| r.len());
        Rows::All {
            first: u64::from(self.dialect.header).min(len),
            end: len,
        }
    }

    /// Column names from the header row (or numbers), and widths from the first and last
    /// rows.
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
        self.query.busy()
    }

    pub fn records(&self) -> Option<&Arc<Records>> {
        self.records.as_ref()
    }

    /// Rows shown.
    pub fn row_count(&self) -> u64 {
        self.query.row_count()
    }

    /// Data rows in the file (not counting the header).
    pub fn total_rows(&self) -> u64 {
        self.records.as_ref().map_or(0, |r| {
            r.len().saturating_sub(u64::from(self.dialect.header))
        })
    }

    pub fn filtered(&self) -> bool {
        self.query.filtered()
    }

    /// The order the rows are in.
    #[cfg(test)]
    pub fn sort_key(&self) -> Option<SortKey> {
        self.query.sort_key()
    }

    pub fn set_sort(&mut self, key: Option<SortKey>) {
        if self.query.set_sort(key, &mut self.view) {
            self.synced_line = None;
        }
    }

    pub fn filter_to(&mut self, f: FilterValue) {
        if self.query.filter_to(&self.names, f, &mut self.view) {
            self.synced_line = None;
        }
    }

    /// Opens the statistics window on `column`.
    pub fn show_stats(&mut self, column: usize) {
        self.query.show_stats(column);
    }

    /// The statistics window, when open.
    pub fn stats_window(&mut self, ctx: &egui::Context) {
        if crate::table_ui::stats_window(ctx, &mut self.query, &mut self.view, &self.names) {
            self.synced_line = None;
        }
    }

    /// The row that holds `line`, or the nearest one shown.
    pub fn row_of_line(&self, line: u64) -> Option<u64> {
        let r = self.records.as_ref()?;
        let line = line.min(r.lines().saturating_sub(1));
        self.query.order().row_of(r.record_of_line(line))
    }

    /// The first line of `row`.
    pub fn line_of_row(&self, row: u64) -> Option<u64> {
        let r = self.records.as_ref()?;
        Some(r.first_line(self.query.order().record(row)?))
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
            order: self.query.order(),
        });
        (source, &mut self.view)
    }

    pub fn source<'a>(&'a self, snapshot: &'a Snapshot) -> Option<CsvSource<'a>> {
        Some(CsvSource {
            snapshot,
            records: self.records.as_ref()?,
            dialect: &self.dialect,
            names: &self.names,
            order: self.query.order(),
        })
    }

    /// The filter bar.
    pub fn filter_bar(&mut self, ui: &mut Ui) {
        let total = self.total_rows();
        let busy = self.busy();
        if crate::table_ui::filter_bar(
            ui,
            &mut self.query,
            &mut self.view,
            &self.names,
            total,
            busy,
        ) {
            self.synced_line = None;
        }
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
        crate::table_ui::columns_menu(ui, &mut table.view, &table.names);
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
    let Some(r) = table.source(snapshot).and_then(|s| s.rows(row, 1).pop()) else {
        return;
    };
    crate::table_ui::detail(
        ui,
        &format!("Row {}", format::count(r.original + 1)),
        &format!("line {}", format::count(r.line + 1)),
        &table.names,
        &r.cells,
    );
}
