//! XML object tables: one class's objects as rows, their path and attributes as columns
//! (`mlog_core::object_table`), with a class picker, filters and sorting.

use std::cell::RefCell;
use std::collections::HashMap;
use std::io;
use std::sync::Arc;

use eframe::egui::{self, RichText, Ui};
use mlog_core::document::{Notifier, Snapshot};
use mlog_core::object_table::{self, ObjectRow, ObjectTable};
use mlog_core::objects::ObjectIndex;
use mlog_core::query::AttributeNames;
use mlog_core::table_query::{RowOrder, SortKey};

use crate::format;
use crate::table_ui::{Job, TableQuery};
use crate::table_view::{FilterValue, TableRow, TableSource, TableView};

/// Objects read for column names.
const COLUMN_SAMPLE: usize = 400;
/// Objects read for column widths.
const WIDTH_SAMPLE: u64 = 200;
/// Rows kept after reading them.
const CACHE_ROWS: usize = 4096;

/// One class's objects shown as a table.
pub struct ObjectTableView {
    notifier: Notifier,
    index: Arc<ObjectIndex>,
    names: AttributeNames,
    /// Objects of each class, by class number.
    counts: Option<Vec<u64>>,
    counts_job: Option<Job<Vec<u64>>>,
    pub class: Option<u16>,
    /// Listing the class's objects, naming the columns, and reading the first rows for
    /// their widths.
    open_job: Option<Job<Opened>>,
    table: Option<Arc<ObjectTable>>,
    pub columns: Vec<String>,
    pub view: TableView,
    pub query: TableQuery,
    pub detail: bool,
    pub error: Option<String>,
    /// The text view's cursor line when the table last followed it.
    pub synced_line: Option<u64>,
    /// Rows read lately, by position.
    cache: RefCell<HashMap<u64, ObjectRow>>,
    /// Attributes seen in rows that aren't columns yet.
    extra: RefCell<Vec<String>>,
    /// The class picker's search text.
    class_search: String,
}

/// A class's objects, its columns, and its first rows' cells.
type Opened = (Vec<u32>, Vec<String>, Vec<Vec<String>>);

/// What the toolbar asks for.
pub enum ToolbarAction {
    ShowText,
}

impl ObjectTableView {
    pub fn new(
        index: Arc<ObjectIndex>,
        names: AttributeNames,
        notifier: Notifier,
        class: Option<u16>,
        snapshot: &Arc<Snapshot>,
    ) -> ObjectTableView {
        let counts_index = index.clone();
        let counts_job = Job::start(&notifier, move |_, cancel| {
            counts_index.class_counts(cancel)
        });
        let mut view = ObjectTableView {
            query: TableQuery::new(notifier.clone()),
            notifier,
            index,
            names,
            counts: None,
            counts_job: Some(counts_job),
            class: None,
            open_job: None,
            table: None,
            columns: Vec::new(),
            view: TableView::focused(),
            detail: false,
            error: None,
            synced_line: None,
            cache: RefCell::default(),
            extra: RefCell::default(),
            class_search: String::new(),
        };
        if let Some(class) = class {
            view.open_class(class, snapshot);
        }
        view
    }

    /// Shows the objects of `class`: they are listed and the columns named in the background.
    pub fn open_class(&mut self, class: u16, snapshot: &Arc<Snapshot>) {
        if self.class == Some(class) && (self.table.is_some() || self.open_job.is_some()) {
            return;
        }
        self.class = Some(class);
        self.table = None;
        self.columns.clear();
        self.cache.borrow_mut().clear();
        self.extra.borrow_mut().clear();
        self.query.reset(false);
        self.query.filter_text.clear();
        self.query.clear_filter(&mut self.view);
        self.view = TableView::focused();
        self.error = None;
        self.synced_line = None;
        let (index, snapshot, names) = (self.index.clone(), snapshot.clone(), self.names.clone());
        self.open_job = Some(Job::start(&self.notifier, move |progress, cancel| {
            let objects = object_table::class_objects(&index, class, progress, cancel)?;
            let columns =
                object_table::sample_columns(&index, &snapshot, &names, &objects, COLUMN_SAMPLE)?;
            let first: Vec<u64> = (0..WIDTH_SAMPLE.min(objects.len() as u64)).collect();
            let table = ObjectTable {
                index,
                snapshot,
                names,
                class,
                objects: Arc::new(objects),
                columns,
            };
            let (sample, _) = table.read(&first)?;
            let cells = sample.into_iter().map(|r| r.cells).collect();
            let objects = Arc::try_unwrap(table.objects).unwrap_or_else(|a| (*a).clone());
            Ok((objects, table.columns, cells))
        }));
    }

    /// Takes finished work, and adds columns for attributes the rows on screen turned up.
    pub fn update(&mut self, snapshot: &Arc<Snapshot>) {
        if let Some(r) = self.counts_job.as_ref().and_then(Job::take) {
            self.counts_job = None;
            match r {
                Ok(counts) => self.counts = Some(counts),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => self.error = Some(format!("Can't count the objects: {e}")),
            }
        }
        if let Some(r) = self.open_job.as_ref().and_then(Job::take) {
            self.open_job = None;
            match r {
                Ok((objects, columns, cells)) => self.opened(objects, columns, &cells, snapshot),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => self.error = Some(format!("Can't list the objects: {e}")),
            }
        }
        let extra = std::mem::take(&mut *self.extra.borrow_mut());
        if !extra.is_empty()
            && let Some(table) = &self.table
        {
            for name in extra {
                if !self.columns.contains(&name) {
                    self.columns.push(name);
                }
            }
            let table = Arc::new(ObjectTable {
                columns: self.columns.clone(),
                index: table.index.clone(),
                snapshot: table.snapshot.clone(),
                names: table.names.clone(),
                class: table.class,
                objects: table.objects.clone(),
            });
            self.query.replace_engine(table.clone());
            self.table = Some(table);
            self.cache.borrow_mut().clear();
        }
        if self.query.update(&mut self.view) {
            self.synced_line = None;
        }
    }

    fn opened(
        &mut self,
        objects: Vec<u32>,
        columns: Vec<String>,
        cells: &[Vec<String>],
        snapshot: &Arc<Snapshot>,
    ) {
        let table = Arc::new(ObjectTable {
            index: self.index.clone(),
            snapshot: snapshot.clone(),
            names: self.names.clone(),
            class: self.class.unwrap_or_default(),
            objects: Arc::new(objects),
            columns,
        });
        let widths = mlog_core::table::column_widths(
            &table.columns,
            cells,
            crate::table_view::MIN_COLUMN,
            40,
        );
        self.view.set_columns(&widths);
        self.columns = table.columns.clone();
        let all = table.rows();
        self.query
            .set_engine(table.clone(), all, false, &self.columns, &mut self.view);
        self.table = Some(table);
        self.synced_line = None;
    }

    /// A class's number, by name.
    #[cfg(test)]
    pub fn index_class(&self, name: &str) -> Option<u16> {
        self.index.class_number(name)
    }

    /// What runs in the background, and how far it has got.
    pub fn busy(&self) -> Option<(&'static str, f32)> {
        if let Some(job) = &self.open_job {
            return Some(("Listing objects", job.fraction()));
        }
        self.query.busy()
    }

    pub fn ready(&self) -> bool {
        self.table.is_some()
    }

    /// Rows shown.
    pub fn row_count(&self) -> u64 {
        self.query.row_count()
    }

    /// Objects of the class.
    pub fn total_rows(&self) -> u64 {
        self.table.as_ref().map_or(0, |t| t.objects.len() as u64)
    }

    pub fn class_name(&self) -> Option<&str> {
        self.class
            .and_then(|c| self.index.meta.classes.get(c as usize))
            .map(String::as_str)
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
        if self.query.filter_to(&self.columns, f, &mut self.view) {
            self.synced_line = None;
        }
    }

    /// Opens the statistics window on `column`.
    pub fn show_stats(&mut self, column: usize) {
        self.query.show_stats(column);
    }

    /// The statistics window, when open.
    pub fn stats_window(&mut self, ctx: &egui::Context) {
        if crate::table_ui::stats_window(ctx, &mut self.query, &mut self.view, &self.columns) {
            self.synced_line = None;
        }
    }

    /// The row of the object of this class that holds `line` (or the nearest one after it,
    /// when no object of the class holds it and rows are in file order).
    pub fn row_of_line(&self, snapshot: &Snapshot, line: u64) -> Option<u64> {
        let table = self.table.as_ref()?;
        let offset = snapshot.line_start(line).ok()??;
        let mut at = self.index.at_offset(offset).ok()?;
        while let Some(o) = at {
            if o.class == table.class {
                return self.query.order().row_of(table.position_of(o.index));
            }
            at = o.parent.and_then(|p| self.index.get(p).ok());
        }
        let next = self.index.first_at_or_after(offset).ok()?;
        let order = self.query.order();
        if order.sorted.is_some() {
            return None;
        }
        order.row_of(table.position_of(next))
    }

    /// The line where `row`'s object starts.
    pub fn line_of_row(&self, snapshot: &Snapshot, row: u64) -> Option<u64> {
        let table = self.table.as_ref()?;
        let position = self.query.order().record(row)?;
        let number = *table.objects.get(position as usize)?;
        let o = self.index.get(number).ok()?;
        snapshot.line_at_offset(o.start).ok()?
    }

    /// The rows to show and the view to show them in.
    pub fn parts(&mut self) -> (Option<ObjectSource<'_>>, &mut TableView) {
        let source = self.table.as_deref().map(|table| ObjectSource {
            table,
            order: self.query.order(),
            cache: &self.cache,
            extra: &self.extra,
        });
        (source, &mut self.view)
    }

    pub fn source(&self) -> Option<ObjectSource<'_>> {
        Some(ObjectSource {
            table: self.table.as_deref()?,
            order: self.query.order(),
            cache: &self.cache,
            extra: &self.extra,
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
            &self.columns,
            total,
            busy,
        ) {
            self.synced_line = None;
        }
    }
}

/// A class's objects, read as they are shown.
pub struct ObjectSource<'a> {
    table: &'a ObjectTable,
    order: &'a RowOrder,
    cache: &'a RefCell<HashMap<u64, ObjectRow>>,
    extra: &'a RefCell<Vec<String>>,
}

impl TableSource for ObjectSource<'_> {
    fn row_count(&self) -> u64 {
        self.order.len()
    }

    fn total_rows(&self) -> u64 {
        self.table.objects.len() as u64
    }

    fn column_names(&self) -> &[String] {
        &self.table.columns
    }

    fn rows(&self, first: u64, count: u64) -> Vec<TableRow> {
        let end = (first + count).min(self.order.len());
        let positions: Vec<(u64, u64)> = (first..end)
            .filter_map(|row| self.order.record(row).map(|p| (row, p)))
            .collect();
        let mut cache = self.cache.borrow_mut();
        let missing: Vec<u64> = positions
            .iter()
            .map(|&(_, p)| p)
            .filter(|p| !cache.contains_key(p))
            .collect();
        if !missing.is_empty() {
            if cache.len() + missing.len() > CACHE_ROWS {
                cache.clear();
            }
            if let Ok((rows, extra)) = self.table.read(&missing) {
                for r in rows {
                    cache.insert(r.position, r);
                }
                let mut seen = self.extra.borrow_mut();
                for name in extra {
                    if !seen.contains(&name) {
                        seen.push(name);
                    }
                }
            }
        }
        positions
            .iter()
            .filter_map(|&(row, p)| {
                cache.get(&p).map(|r| TableRow {
                    number: row,
                    original: p,
                    line: r.line,
                    cells: r.cells.clone(),
                })
            })
            .collect()
    }
}

/// The bar above the table: the class, the row count, and the columns.
pub fn toolbar(
    ui: &mut Ui,
    t: &mut ObjectTableView,
    snapshot: &Arc<Snapshot>,
) -> Option<ToolbarAction> {
    let mut action = None;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        ui.label("Class");
        let current = t.class_name().unwrap_or("Pick a class").to_string();
        let mut picked = None;
        egui::ComboBox::from_id_salt("object-class")
            .selected_text(current)
            .width(220.0)
            .height(420.0)
            .show_ui(ui, |ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut t.class_search)
                        .hint_text("Find a class")
                        .desired_width(200.0),
                );
                let search = t.class_search.to_lowercase();
                let mut classes: Vec<(usize, &String)> = t
                    .index
                    .meta
                    .classes
                    .iter()
                    .enumerate()
                    .filter(|(i, name)| {
                        t.counts
                            .as_ref()
                            .is_none_or(|c| c.get(*i).is_some_and(|&n| n > 0))
                            && (search.is_empty() || name.to_lowercase().contains(&search))
                    })
                    .collect();
                classes.sort_by_cached_key(|(_, name)| name.to_lowercase());
                for (i, name) in classes {
                    let label = match t.counts.as_ref().and_then(|c| c.get(i)) {
                        Some(n) => format!("{name}  ({})", format::count(*n)),
                        None => name.clone(),
                    };
                    if ui
                        .selectable_label(t.class == Some(i as u16), label)
                        .clicked()
                    {
                        picked = Some(i as u16);
                    }
                }
            })
            .response
            .on_hover_text("The class whose objects are the rows");
        if let Some(class) = picked {
            t.open_class(class, snapshot);
        }
        ui.separator();
        crate::table_ui::columns_menu(ui, &mut t.view, &t.columns);
        ui.toggle_value(&mut t.detail, "Row Details")
            .on_hover_text("Every attribute of the current object (Enter or double-click)");
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui
                .small_button("Text View")
                .on_hover_text("Show the file as lines of text")
                .clicked()
            {
                action = Some(ToolbarAction::ShowText);
            }
            if t.ready() {
                ui.label(
                    RichText::new(format!("{} objects", format::count(t.total_rows())))
                        .weak()
                        .small(),
                );
            }
            if let Some(e) = &t.error {
                ui.colored_label(ui.visuals().error_fg_color, e);
            }
        });
    });
    action
}

/// The detail pane: every attribute of the current object.
pub fn detail(ui: &mut Ui, t: &ObjectTableView) {
    let Some(row) = t.view.cursor else {
        ui.label(RichText::new("Pick a row to see its attributes.").weak());
        return;
    };
    let Some(r) = t.source().and_then(|s| s.rows(row, 1).pop()) else {
        return;
    };
    crate::table_ui::detail(
        ui,
        &format!(
            "{} {}",
            t.class_name().unwrap_or("Object"),
            format::count(r.original + 1)
        ),
        &format!("line {}", format::count(r.line + 1)),
        &t.columns,
        &r.cells,
    );
}

/// The class of the innermost object at `offset`, or of the next object: the one to start with.
pub fn class_at(index: &ObjectIndex, offset: u64) -> Option<u16> {
    if let Some(o) = index.at_offset(offset).ok().flatten() {
        return Some(o.class);
    }
    // Outside every object (such as the file's first lines): the next object's class.
    let next = index.first_at_or_after(offset).ok()?;
    index.get(next).ok().map(|o| o.class)
}
