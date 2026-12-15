//! One open file: its document, its views, and a decompression job if it came from a `.gz`.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use mlog_core::decode::Encoding;
use mlog_core::document::{Document, DocumentOptions, FileEvent, Notifier, Snapshot};
use mlog_core::gzip::{self, JobEvent, Outcome};
use mlog_core::marks::{Filtered, Marks};
use mlog_core::pack::{self, Packs};
use mlog_core::settings::FileState;

use crate::csv_ui::CsvTable;
use crate::findings_ui::FindingsView;
use crate::format;
use crate::log_view::{LogViewState, MAX_LAYOUT_BYTES, Row, RowSource};
use crate::object_table_ui::ObjectTableView;
use crate::objects_ui::ObjectsState;
use crate::replace_ui::ReplaceWindow;
use crate::search_ui::{FilteredRows, QuickFind, SearchState};

/// How long a status message stays up.
const MESSAGE_TIME: Duration = Duration::from_secs(4);

pub struct Tab {
    /// The file shown. For a `.gz`, the decompressed output (its final name).
    pub path: PathBuf,
    pub doc: Option<Document>,
    pub main: LogViewState,
    pub filtered: LogViewState,
    pub search: SearchState,
    pub quick: QuickFind,
    pub marks: Arc<Marks>,
    /// The encoding the user chose, if any.
    pub encoding: Option<Encoding>,
    /// XML objects: set up once the file is open (see `setup_objects`).
    pub objects: Option<ObjectsState>,
    /// Findings from Claude about this file.
    pub findings: FindingsView,
    /// The file shown as a table (CSV, TSV), in place of the text view.
    pub table: Option<CsvTable>,
    /// One class of the file's objects shown as a table, in place of the text view.
    pub object_table: Option<ObjectTableView>,
    /// The Find and Replace window for this file.
    pub replace: ReplaceWindow,
    /// Whether the file's name and start were looked at for a table.
    table_checked: bool,
    /// The snapshot generation the views were set up for. A reload starts a new one.
    generation: u64,
    pub gunzip: Option<Gunzip>,
    message: Option<(String, Instant)>,
    notifier: Notifier,
}

/// A `.gz` being decompressed for this tab, or a file being decoded by a pack decoder.
pub struct Gunzip {
    pub job: gzip::Job,
    pub compressed_len: u64,
    pub estimated_len: u64,
    /// The decoder's title, when decoding.
    pub decoder: Option<String>,
    pub state: GunzipState,
    started: Instant,
}

#[derive(Clone, Debug, PartialEq)]
pub enum GunzipState {
    Running,
    Done { seconds: f64 },
    Failed(String),
}

impl Tab {
    pub fn open(path: &Path, notifier: Notifier, encoding: Option<Encoding>) -> io::Result<Tab> {
        let options = DocumentOptions {
            encoding,
            ..DocumentOptions::default()
        };
        let doc = Document::open(path, options, notifier.clone())?;
        let mut tab = Tab::new(path.to_path_buf(), Some(doc), None, notifier);
        tab.encoding = encoding;
        Ok(tab)
    }

    /// A tab for a file being decompressed. The document opens when the partial file exists.
    pub fn decompressing(
        gz: &Path,
        output: &Path,
        inspection: &gzip::Inspection,
        notifier: Notifier,
    ) -> io::Result<Tab> {
        let job = gzip::Job::start(gz, output, notifier.clone())?;
        let gunzip = Gunzip {
            job,
            compressed_len: inspection.compressed_len,
            estimated_len: inspection.estimated_len,
            decoder: None,
            state: GunzipState::Running,
            started: Instant::now(),
        };
        Ok(Tab::new(output.to_path_buf(), None, Some(gunzip), notifier))
    }

    /// A tab for a file being decoded by a pack decoder (already trusted). The document opens
    /// when the partial file exists.
    pub fn decoding(
        input: &Path,
        output: &Path,
        decoder: mlog_core::pack::DecoderDecl,
        notifier: Notifier,
    ) -> io::Result<Tab> {
        let title = decoder.title.clone();
        let (from, to) = (input.to_path_buf(), output.to_path_buf());
        let job = gzip::Job::spawn(
            input,
            output,
            notifier.clone(),
            "mlog-decode",
            move |cancel, progress, started| {
                mlog_core::decoder::run(&decoder, &from, &to, cancel, progress, started)
            },
        )?;
        let gunzip = Gunzip {
            job,
            compressed_len: 0,
            estimated_len: 0,
            decoder: Some(title),
            state: GunzipState::Running,
            started: Instant::now(),
        };
        Ok(Tab::new(output.to_path_buf(), None, Some(gunzip), notifier))
    }

    fn new(
        path: PathBuf,
        doc: Option<Document>,
        gunzip: Option<Gunzip>,
        notifier: Notifier,
    ) -> Tab {
        Tab {
            path,
            doc,
            main: LogViewState::focused(),
            filtered: LogViewState::default(),
            search: SearchState::default(),
            quick: QuickFind::default(),
            marks: Arc::default(),
            encoding: None,
            objects: None,
            findings: FindingsView::default(),
            table: None,
            object_table: None,
            replace: ReplaceWindow::default(),
            table_checked: false,
            generation: 0,
            gunzip,
            message: None,
            notifier,
        }
    }

    pub fn title(&self) -> String {
        self.path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.path.display().to_string())
    }

    pub fn set_message(&mut self, message: impl Into<String>) {
        self.message = Some((message.into(), Instant::now()));
    }

    /// The current status message, if it is still fresh.
    pub fn message(&self) -> Option<&str> {
        self.message
            .as_ref()
            .filter(|(_, at)| at.elapsed() < MESSAGE_TIME)
            .map(|(m, _)| m.as_str())
    }

    /// Per-frame housekeeping: decompression events, reloads, search progress and Quick Find
    /// results.
    pub fn update(&mut self) {
        self.poll_gunzip();
        let Some(doc) = &self.doc else {
            return;
        };
        let snapshot = doc.snapshot();
        let indexing = doc.status().indexing;
        if snapshot.generation != self.generation {
            // The file was truncated or replaced: positions and marks were about the old
            // content.
            self.generation = snapshot.generation;
            self.main.reset();
            self.filtered.reset();
            if !self.marks.is_empty() {
                self.marks = Arc::default();
                self.set_message("Marks cleared: the file was rewritten");
            }
            // The object index was for the old content; detect and index again.
            self.objects = None;
            if let Some(t) = &mut self.table {
                t.view.cursor = None;
                t.synced_line = None;
            }
            self.object_table = None;
        }
        if let Some(t) = &mut self.table {
            t.update(&snapshot, indexing);
        }
        if let Some(t) = &mut self.object_table {
            t.update(&snapshot);
        }
        self.replace.update();
        if let Some(objects) = &mut self.objects
            && let Some(doc) = &self.doc
        {
            let lines_done = !doc.status().indexing;
            objects.update(&self.path, lines_done, &self.notifier);
        }
        if let Some(session) = &mut self.search.session {
            session.update(&snapshot);
        }
        if let Some(found) = self.quick.poll() {
            match found {
                Some(line) => {
                    self.main.jump_to_row(line);
                    self.main.want_focus = !self.quick.open;
                }
                None => {
                    if let Some(status) = self.quick.status.clone() {
                        self.set_message(status);
                    }
                }
            }
        }
    }

    /// Finds the file's pack and sets up its objects, once the file is complete (not while
    /// it is being decompressed).
    pub fn setup_objects(&mut self, packs: &Packs, cache_dir: &Path) {
        if self.objects.is_some()
            || self.doc.is_none()
            || self
                .gunzip
                .as_ref()
                .is_some_and(|g| g.state == GunzipState::Running)
        {
            return;
        }
        let mut sample = vec![0u8; pack::DETECT_SAMPLE];
        let n = std::fs::File::open(&self.path)
            .and_then(|mut f| {
                use std::io::Read;
                f.read(&mut sample)
            })
            .unwrap_or(0);
        sample.truncate(n);
        if !self.table_checked {
            self.table_checked = true;
            if let Some(dialect) = mlog_core::table::opens_as_table(&self.path, &sample) {
                self.table = Some(CsvTable::new(dialect, self.notifier.clone()));
            }
        }
        let pack = packs.for_file(&self.path, &sample).cloned().map(Arc::new);
        self.objects = Some(ObjectsState::new(pack, &sample, cache_dir.to_path_buf()));
    }

    /// Shows the file as a table, guessing how it is delimited, at the current line.
    pub fn show_as_table(&mut self) {
        if self.table.is_some() {
            return;
        }
        let Some(doc) = &self.doc else { return };
        let mut sample = vec![0u8; 64 * 1024];
        let n = doc
            .snapshot()
            .source
            .read_uncached(0, &mut sample)
            .unwrap_or(0);
        sample.truncate(n);
        let hint = mlog_core::table::delimiter_for_name(&self.path);
        let mut table = CsvTable::new(
            mlog_core::table::sniff(&sample, hint),
            self.notifier.clone(),
        );
        // Follow the text view's cursor, or its first line on screen.
        if self.main.cursor.is_none() {
            self.main.cursor = Some(self.main.viewport.first_row());
        }
        table.synced_line = None;
        self.table = Some(table);
        self.table_checked = true;
    }

    /// Shows one class of the file's objects as a table: the class of the object at the
    /// cursor. Needs the object index.
    pub fn show_object_table(&mut self) {
        if self.object_table.is_some() {
            return;
        }
        let (Some(doc), Some(objects)) = (&self.doc, &self.objects) else {
            return;
        };
        let Some(index) = objects.index.clone() else {
            return;
        };
        let snapshot = doc.snapshot();
        let line = self
            .main
            .cursor
            .unwrap_or_else(|| self.main.viewport.first_row());
        self.main.cursor = Some(line);
        let class = snapshot
            .line_start(line)
            .ok()
            .flatten()
            .and_then(|offset| crate::object_table_ui::class_at(&index, offset));
        let names = mlog_core::query::AttributeNames::for_pack(objects.pack.as_deref());
        self.table = None;
        self.object_table = Some(ObjectTableView::new(
            index,
            names,
            self.notifier.clone(),
            class,
            &snapshot,
        ));
    }

    /// Back to lines of text, at the table's current row.
    pub fn show_as_text(&mut self) {
        if (self.table.take().is_some() | self.object_table.take().is_some())
            && let Some(line) = self.main.cursor
        {
            self.main.jump_to_row(line);
            self.main.want_focus = true;
        }
    }

    /// Marks lines Claude asked to mark.
    pub fn add_marks(&mut self, lines: &[u64]) {
        let marks = Arc::make_mut(&mut self.marks);
        let added = lines.iter().filter(|&&l| marks.insert(l)).count();
        match added {
            0 => {}
            1 => self.set_message(format!(
                "Claude marked line {}",
                format::count(lines[0] + 1)
            )),
            n => self.set_message(format!("Claude marked {n} lines")),
        }
    }

    /// Goes to the object with path `path`, if the objects are indexed.
    pub fn goto_object(&mut self, path: &str) {
        let index = self.objects.as_ref().and_then(|o| o.index.clone());
        let Some(index) = index else {
            self.set_message("The objects aren't indexed");
            return;
        };
        match index.find_path(path).and_then(|i| match i {
            Some(i) => index.get(i).map(Some),
            None => Ok(None),
        }) {
            Ok(Some(o)) => self.jump_to_offset(o.start),
            Ok(None) => self.set_message(format!("No object has the path {path}")),
            Err(err) => self.set_message(format!("Can't read the object index: {err}")),
        }
    }

    /// Shows the line holding byte `offset` in the main view.
    pub fn jump_to_offset(&mut self, offset: u64) {
        let Some(doc) = &self.doc else { return };
        match doc.snapshot().line_at_offset(offset) {
            Ok(Some(line)) => {
                self.main.jump_to_row(line);
                self.main.want_focus = true;
            }
            Ok(None) => self.set_message("That part of the file isn't indexed yet"),
            Err(err) => self.set_message(format!("Can't read the file: {err}")),
        }
    }

    /// The rows of the filtered view, when there is a search or a mark.
    pub fn filtered_rows(&self) -> Option<FilteredRows> {
        let matches = self.search.results();
        if matches.is_none() && self.marks.is_empty() {
            return None;
        }
        let results = Filtered::new(matches, &self.marks);
        let snapshot = self.doc.as_ref()?.snapshot();
        let (line_count, longest) = {
            let index = snapshot.index.read().unwrap();
            (index.len(), index.longest())
        };
        Some(FilteredRows {
            snapshot,
            results,
            line_count,
            longest,
        })
    }

    /// File length, for progress.
    pub fn file_len(&self) -> u64 {
        self.doc.as_ref().map_or(0, |d| d.status().file_len)
    }

    /// Repeats Quick Find from the current line (`n`, `N`), or moves to the next search match
    /// if there is no Quick Find text.
    pub fn find_again(&mut self, forward: bool) {
        let Some(doc) = &self.doc else { return };
        let from = self.main.cursor.unwrap_or_else(|| {
            if forward {
                self.main.viewport.first_row().saturating_sub(1)
            } else {
                self.main.viewport.first_row()
            }
        });
        if self.quick.matcher.is_some() || !self.quick.text.is_empty() {
            self.quick
                .start(doc.snapshot(), from, forward, self.notifier.clone());
            return;
        }
        if let Some(results) = self.search.results() {
            let found = if forward {
                results.next_after(from)
            } else {
                results.prev_before(from)
            };
            match found {
                Some(line) => self.main.jump_to_row(line),
                None => self.set_message(if forward {
                    "No more matches below"
                } else {
                    "No more matches above"
                }),
            }
            return;
        }
        self.set_message("Nothing to find: press / to type text");
    }

    /// Marks or unmarks a line.
    pub fn toggle_mark(&mut self, line: u64) {
        let marked = Arc::make_mut(&mut self.marks).toggle(line);
        self.set_message(format!(
            "{} line {}",
            if marked { "Marked" } else { "Unmarked" },
            format::count(line + 1)
        ));
    }

    /// Goes to the next or previous mark from the current line.
    pub fn goto_mark(&mut self, forward: bool) {
        if self.marks.is_empty() {
            self.set_message("No marks: click the gutter left of a line number, or press m");
            return;
        }
        let from = self
            .main
            .cursor
            .unwrap_or_else(|| self.main.viewport.first_row());
        let found = if forward {
            self.marks.next_after(from)
        } else {
            self.marks.prev_before(from)
        };
        match found {
            Some(line) => self.main.jump_to_row(line),
            None => self.set_message(if forward {
                "No more marks below"
            } else {
                "No more marks above"
            }),
        }
    }

    pub fn clear_marks(&mut self) {
        self.marks = Arc::default();
    }

    /// Decodes the file as `encoding`, or as detected for `None`.
    pub fn set_encoding(&mut self, encoding: Option<Encoding>) {
        self.encoding = encoding;
        if let Some(doc) = &self.doc {
            doc.set_encoding(encoding);
        }
    }

    /// What to remember about this file.
    pub fn file_state(&self) -> FileState {
        FileState {
            path: self.path.clone(),
            top: self.main.viewport.first_row(),
            cursor: self.main.cursor,
            follow: self.main.follow,
            search: self.search.active_query(),
            marks: self.marks.iter().collect(),
            encoding: self.encoding,
            len: self.file_len(),
        }
    }

    /// Puts back a file's remembered position, marks and search. If the file is shorter than
    /// it was, it probably holds other content now, so only the search comes back.
    pub fn restore(&mut self, state: &FileState) {
        if self.file_len() >= state.len {
            self.main.pending_top = Some(state.top);
            self.main.cursor = state.cursor;
            self.main.follow = state.follow;
            self.marks = Arc::new(Marks::from_lines(state.marks.iter().copied()));
        }
        if let Some(query) = &state.search {
            self.search.set_query(query);
            self.search.run(self.notifier.clone());
        }
    }

    /// Finds `text` from the current line (`*`, `#`).
    pub fn find_text(&mut self, text: String, forward: bool) {
        self.quick.text = text;
        self.quick.regex = false;
        self.find_again(forward);
    }

    fn poll_gunzip(&mut self) {
        let Some(gunzip) = &mut self.gunzip else {
            return;
        };
        let mut finished = None;
        for event in gunzip.job.events() {
            match event {
                JobEvent::Started { partial } => {
                    match Document::open(
                        &partial,
                        DocumentOptions::default(),
                        self.notifier.clone(),
                    ) {
                        Ok(doc) => self.doc = Some(doc),
                        // A quick job can finish, and rename the partial file, before this
                        // frame sees it start: Finished opens the output then.
                        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                        Err(err) => gunzip.state = GunzipState::Failed(err.to_string()),
                    }
                }
                JobEvent::Finished(Ok(Outcome::Complete { .. })) => {
                    match &self.doc {
                        Some(doc) => {
                            doc.set_path(&gunzip.job.output);
                            doc.poll_now();
                        }
                        None => match Document::open(
                            &gunzip.job.output,
                            DocumentOptions::default(),
                            self.notifier.clone(),
                        ) {
                            Ok(doc) => self.doc = Some(doc),
                            Err(err) => {
                                gunzip.state = GunzipState::Failed(err.to_string());
                                continue;
                            }
                        },
                    }
                    let seconds = gunzip.started.elapsed().as_secs_f64();
                    gunzip.state = GunzipState::Done { seconds };
                    finished = Some(format!(
                        "{} {} in {seconds:.1} s",
                        if gunzip.decoder.is_some() {
                            "Decoded"
                        } else {
                            "Decompressed"
                        },
                        format::bytes(gunzip.job.written())
                    ));
                }
                JobEvent::Finished(Ok(Outcome::Cancelled)) => {
                    gunzip.state = GunzipState::Failed("cancelled".into());
                }
                JobEvent::Finished(Err(err)) => {
                    gunzip.state = GunzipState::Failed(err.to_string());
                }
            }
        }
        if let Some(message) = finished {
            self.set_message(message);
        }
    }

    /// Re-reads the file from scratch, keeping the current line.
    pub fn reload(&mut self) -> io::Result<()> {
        if self
            .gunzip
            .as_ref()
            .is_some_and(|g| g.state == GunzipState::Running)
        {
            return Ok(()); // the file is still being written; it updates by itself
        }
        let options = DocumentOptions {
            encoding: self.encoding,
            ..DocumentOptions::default()
        };
        let doc = Document::open(&self.path, options, self.notifier.clone())?;
        let line = self.main.cursor;
        self.doc = Some(doc);
        // Detect the pack again (packs may have changed) and check the index is current.
        self.objects = None;
        self.generation = 0;
        self.main.reset();
        self.filtered.reset();
        if let Some(line) = line {
            self.main.pending_goto = Some(line);
        }
        // A new document starts at generation 0 too, so the search wouldn't notice: start it
        // again.
        if let Some(query) = self.search.active_query() {
            self.search.set_query(&query);
            self.search.run(self.notifier.clone());
        }
        self.set_message("Reloaded");
        Ok(())
    }

    /// One-line summary for the status bar: lines, size, encoding, progress.
    pub fn status_text(&self) -> String {
        let mut parts = Vec::new();
        if let Some(doc) = &self.doc {
            let snapshot = doc.snapshot();
            let status = doc.status();
            let (lines, scanned) = {
                let index = snapshot.index.read().unwrap();
                (index.len(), index.scanned_to())
            };
            if let Some(t) = self.object_table.as_ref().filter(|t| t.ready()) {
                parts.push(format!(
                    "{} of {} {} objects",
                    format::count(t.row_count()),
                    format::count(t.total_rows()),
                    t.class_name().unwrap_or("")
                ));
            }
            match self.table.as_ref().filter(|t| t.records().is_some()) {
                Some(t) if t.filtered() => parts.push(format!(
                    "{} of {} rows, {} lines",
                    format::count(t.row_count()),
                    format::count(t.total_rows()),
                    format::count(lines)
                )),
                Some(t) => parts.push(format!(
                    "{} rows, {} lines",
                    format::count(t.total_rows()),
                    format::count(lines)
                )),
                None => parts.push(format!("{} lines", format::count(lines))),
            }
            parts.push(format::bytes(status.file_len));
            parts.push(snapshot.encoding().name().to_string());
            if !snapshot.encoding().is_supported() {
                parts.push("not supported yet: shown as UTF-8".into());
            }
            if status.indexing && scanned < status.file_len {
                parts.push(format!(
                    "indexing {}",
                    format::percent(scanned, status.file_len)
                ));
            }
            match &status.event {
                Some(FileEvent::Truncated) => parts.push("file was truncated: reloaded".into()),
                Some(FileEvent::Replaced) => parts.push("file was replaced: reloaded".into()),
                Some(FileEvent::Missing) => {
                    parts.push("file was deleted or moved: showing its last contents".into())
                }
                Some(FileEvent::Error(err)) => parts.push(format!("read error: {err}")),
                None => {}
            }
        }
        if let Some(gunzip) = &self.gunzip
            && let Some(title) = &gunzip.decoder
        {
            match &gunzip.state {
                GunzipState::Running => parts.push(format!(
                    "decoding {title}: {} so far",
                    format::bytes(gunzip.job.written())
                )),
                GunzipState::Done { .. } => {}
                GunzipState::Failed(err) => parts.push(format!("decoding stopped: {err}")),
            }
        } else if let Some(gunzip) = &self.gunzip {
            match &gunzip.state {
                GunzipState::Running => parts.push(format!(
                    "decompressing {} ({} of about {})",
                    format::percent(
                        (gunzip.job.fraction(gunzip.compressed_len) * 1000.0) as u64,
                        1000
                    ),
                    format::bytes(gunzip.job.written()),
                    format::bytes(gunzip.estimated_len)
                )),
                GunzipState::Done { .. } => {}
                GunzipState::Failed(err) => parts.push(format!("decompression stopped: {err}")),
            }
        }
        parts.join("  ·  ")
    }

    /// The rows of the main view: every line of the file.
    pub fn file_rows(&self) -> Option<FileRows> {
        let snapshot = self.doc.as_ref()?.snapshot();
        let (count, longest) = {
            let index = snapshot.index.read().unwrap();
            (index.len(), index.longest())
        };
        Some(FileRows {
            snapshot,
            count,
            longest,
        })
    }
}

impl Drop for Tab {
    fn drop(&mut self) {
        // Close the file before the job deletes it.
        self.doc = None;
        if let Some(gunzip) = self.gunzip.take() {
            let failed = matches!(gunzip.state, GunzipState::Failed(_));
            let partial = gzip::partial_path(&gunzip.job.output);
            drop(gunzip); // cancels a running job, which deletes its partial file
            if failed {
                // What was decompressed before the failure was kept for viewing. Closing the
                // view deletes it (docs/architecture.md, section 5.1).
                let _ = std::fs::remove_file(partial);
            }
        }
    }
}

/// Every line of a file, as of one snapshot.
pub struct FileRows {
    snapshot: Arc<Snapshot>,
    count: u64,
    longest: u64,
}

impl RowSource for FileRows {
    fn row_count(&self) -> u64 {
        self.count
    }

    fn rows(&self, first: u64, count: u64) -> Vec<Row> {
        let count = count.min(self.count.saturating_sub(first));
        match self.snapshot.lines(first, count, MAX_LAYOUT_BYTES) {
            Ok(lines) => lines
                .into_iter()
                .map(|line| Row {
                    line: line.number,
                    text: line.text,
                    truncated_from: line.truncated.then_some(line.len),
                })
                .collect(),
            Err(_) => Vec::new(),
        }
    }

    fn longest_line(&self) -> u64 {
        self.longest
    }

    fn row_for_line(&self, line: u64) -> u64 {
        line.min(self.count.saturating_sub(1))
    }

    fn line_count(&self) -> u64 {
        self.count
    }

    fn last_line(&self) -> u64 {
        self.count
    }
}
