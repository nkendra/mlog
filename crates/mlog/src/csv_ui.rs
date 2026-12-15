//! CSV and TSV files as tables: finding the records in the background (`mlog_core::table`),
//! the toolbar above the table, and the row detail pane.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use eframe::egui::{self, RichText, Ui};
use mlog_core::document::{Notifier, Snapshot};
use mlog_core::table::{self, Dialect, Records, ScanProgress};

use crate::format;
use crate::table_view::{TableRow, TableSource, TableView};

/// Rows sampled for column widths.
const WIDTH_SAMPLE: u64 = 1_000;
/// Longest line read for a cell, in bytes.
const MAX_LINE: usize = 64 * 1024;

/// One file shown as a table.
pub struct CsvTable {
    pub dialect: Dialect,
    records: Option<Arc<Records>>,
    job: Option<ScanJob>,
    /// The snapshot generation and length the records are for.
    scanned: Option<(u64, u64)>,
    pub names: Vec<String>,
    pub view: TableView,
    pub detail: bool,
    pub error: Option<String>,
    /// The text view's cursor line when the table last followed it.
    pub synced_line: Option<u64>,
}

struct ScanJob {
    progress: Arc<ScanProgress>,
    cancel: Arc<AtomicBool>,
    result: Arc<Mutex<Option<std::io::Result<Records>>>>,
    key: (u64, u64),
}

impl Drop for ScanJob {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// What the toolbar asks for.
pub enum ToolbarAction {
    ShowText,
}

impl CsvTable {
    pub fn new(dialect: Dialect) -> CsvTable {
        CsvTable {
            dialect,
            records: None,
            job: None,
            scanned: None,
            names: Vec::new(),
            view: TableView::focused(),
            detail: false,
            error: None,
            synced_line: None,
        }
    }

    /// Uses another dialect: the records are found again.
    pub fn set_dialect(&mut self, dialect: Dialect) {
        if dialect != self.dialect {
            let keep_columns =
                dialect.delimiter == self.dialect.delimiter && dialect.quote == self.dialect.quote;
            self.dialect = dialect;
            self.records = None;
            self.job = None;
            self.scanned = None;
            self.names.clear();
            if !keep_columns {
                self.view.columns.clear();
            }
            self.view.cursor = None;
            self.synced_line = None;
        }
    }

    /// Takes a finished scan, and starts one when the file has changed and is indexed.
    pub fn update(&mut self, snapshot: &Arc<Snapshot>, indexing: bool, notifier: &Notifier) {
        let finished = self.job.as_ref().and_then(|job| {
            let result = job.result.lock().unwrap().take();
            result.map(|r| (job.key, r))
        });
        if let Some((key, result)) = finished {
            self.job = None;
            match result {
                Ok(records) => {
                    self.records = Some(Arc::new(records));
                    self.scanned = Some(key);
                    self.error = None;
                    self.read_names(snapshot);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => self.error = Some(format!("Can't read the records: {e}")),
            }
        }
        if indexing || self.job.is_some() {
            return;
        }
        let len = snapshot.index.read().unwrap().scanned_to();
        let key = (snapshot.generation, len);
        if self.scanned == Some(key) || self.error.is_some() {
            return;
        }
        let job = ScanJob {
            progress: Arc::default(),
            cancel: Arc::default(),
            result: Arc::default(),
            key,
        };
        let (progress, cancel, result) =
            (job.progress.clone(), job.cancel.clone(), job.result.clone());
        let (snapshot, dialect, notifier) = (snapshot.clone(), self.dialect, notifier.clone());
        std::thread::spawn(move || {
            let records = table::scan(&snapshot.source, len, &dialect, &progress, &cancel);
            *result.lock().unwrap() = Some(records);
            notifier();
        });
        self.job = Some(job);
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
        let fields: Vec<Vec<String>> = sample.into_iter().map(|r| r.fields).collect();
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

    /// Bytes scanned so far, as a fraction, while finding the records.
    pub fn progress(&self) -> Option<f32> {
        self.job.as_ref().map(|j| {
            let total = j.progress.total.load(Ordering::Relaxed).max(1);
            j.progress.bytes.load(Ordering::Relaxed) as f32 / total as f32
        })
    }

    pub fn records(&self) -> Option<&Arc<Records>> {
        self.records.as_ref()
    }

    /// Data rows (not counting the header).
    pub fn row_count(&self) -> u64 {
        self.records.as_ref().map_or(0, |r| {
            r.len().saturating_sub(u64::from(self.dialect.header))
        })
    }

    /// The row that holds `line`.
    pub fn row_of_line(&self, line: u64) -> Option<u64> {
        let r = self.records.as_ref()?;
        let line = line.min(r.lines().saturating_sub(1));
        Some(
            r.record_of_line(line)
                .saturating_sub(u64::from(self.dialect.header)),
        )
    }

    /// The first line of `row`.
    pub fn line_of_row(&self, row: u64) -> Option<u64> {
        let r = self.records.as_ref()?;
        Some(r.first_line(row + u64::from(self.dialect.header)))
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
        });
        (source, &mut self.view)
    }

    pub fn source<'a>(&'a self, snapshot: &'a Snapshot) -> Option<CsvSource<'a>> {
        Some(CsvSource {
            snapshot,
            records: self.records.as_ref()?,
            dialect: &self.dialect,
            names: &self.names,
        })
    }
}

/// A table's rows, read from the file as they are shown.
pub struct CsvSource<'a> {
    snapshot: &'a Snapshot,
    records: &'a Records,
    dialect: &'a Dialect,
    names: &'a [String],
}

impl TableSource for CsvSource<'_> {
    fn row_count(&self) -> u64 {
        self.records
            .len()
            .saturating_sub(u64::from(self.dialect.header))
    }

    fn column_names(&self) -> &[String] {
        self.names
    }

    fn rows(&self, first: u64, count: u64) -> Vec<TableRow> {
        let skip = u64::from(self.dialect.header);
        table::read_rows(
            self.snapshot,
            self.records,
            self.dialect,
            first + skip,
            count,
            MAX_LINE,
        )
        .unwrap_or_default()
        .into_iter()
        .map(|r| TableRow {
            number: r.record - skip,
            line: r.line,
            cells: r.fields,
        })
        .collect()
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
            if let Some(p) = table.progress() {
                ui.add(
                    egui::ProgressBar::new(p)
                        .desired_width(90.0)
                        .text("Finding records"),
                );
            } else if let Some(r) = table.records() {
                let mut text = format!("{} rows", format::count(table.row_count()));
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
        ui.strong(format!("Row {}", format::count(row + 1)));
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
