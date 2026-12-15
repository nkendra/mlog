//! The application: tabs, menus, the status bar, dialogs, and opening files.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, Align2, Color32, FontId, Id, Key, KeyboardShortcut, Layout, Modifiers, RichText,
    Ui, Vec2,
};
use mlog_core::decode::Encoding;
use mlog_core::document::Notifier;
use mlog_core::gzip;
use mlog_core::highlight::{Highlighters, Rule};
use mlog_core::pack::Packs;
use mlog_core::settings::{AppState, Settings};

use crate::checks_ui::{self, ChecksAction};
use crate::config::Store;
use crate::csv_ui;
use crate::findings_ui::{self, FindingsAction};
use crate::format;
use crate::log_view::{self, Decor, Highlight, RowSource, ViewStyle};
use crate::object_table_ui;
use crate::objects_ui::{self, BarAction};
use crate::plugins_ui::{self, PluginsAction, PluginsView, Request};
use crate::replace_ui::{self, ReplaceAction};
use crate::search_ui;
use crate::settings_ui::{self, Applied};
use crate::tab::Tab;
use crate::table_view;

const OPEN: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::O);
const CLOSE: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::W);
const RELOAD: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::R);
const GOTO: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::L);
const SEARCH: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::F);
const SETTINGS: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::Comma);
const REPLACE: KeyboardShortcut =
    KeyboardShortcut::new(Modifiers::COMMAND.plus(Modifiers::ALT), Key::F);
const FIND_OBJECTS: KeyboardShortcut =
    KeyboardShortcut::new(Modifiers::COMMAND.plus(Modifiers::SHIFT), Key::F);
/// How often remembered state is saved while running (it is also saved on exit).
const STATE_SAVE_EVERY: Duration = Duration::from_secs(5);
/// Recent files shown in the menu.
const RECENT_IN_MENU: usize = 15;
const NEXT_TAB: KeyboardShortcut =
    KeyboardShortcut::new(Modifiers::COMMAND.plus(Modifiers::SHIFT), Key::CloseBracket);
const PREV_TAB: KeyboardShortcut =
    KeyboardShortcut::new(Modifiers::COMMAND.plus(Modifiers::SHIFT), Key::OpenBracket);

pub struct MlogApp {
    tabs: Vec<Tab>,
    active: usize,
    style: ViewStyle,
    notifier: Notifier,
    dialog: Option<Dialog>,
    store: Store,
    settings: Settings,
    /// The settings as last saved, to save only changes.
    saved_settings: Settings,
    settings_changed: Option<Instant>,
    applied: Option<Applied>,
    /// Recent files and search history, plus the open tabs once saved.
    state: AppState,
    saved_state: AppState,
    state_saved: Instant,
    highlighters: Arc<Highlighters>,
    /// The rules `highlighters` was compiled from.
    compiled_rules: Vec<Rule>,
    settings_open: bool,
    highlighters_open: bool,
    /// Packs found on the pack paths.
    packs: Packs,
    objects_cache: PathBuf,
    findings: mlog_core::findings::Store,
    findings_open: bool,
    plugins: PluginsView,
    /// Answers plugins' calls; made when one first runs.
    plugin_workspace: Option<Arc<mlog_core::query::Workspace>>,
}

/// At most one dialog is open at a time.
enum Dialog {
    Error(String),
    GotoLine { text: String, focus: bool },
    Gzip(GzipPrompt),
    Decode(DecodePrompt),
}

/// The question asked before running a pack decoder on a file.
struct DecodePrompt {
    input: PathBuf,
    output: PathBuf,
    pack: String,
    decoder: String,
    title: String,
    /// The command, as trust shows it.
    command: String,
    trusted: bool,
    /// An earlier result, or a leftover partial file.
    existing: bool,
}

/// The question asked before decompressing a `.gz`.
struct GzipPrompt {
    gz: PathBuf,
    output: PathBuf,
    inspection: gzip::Inspection,
}

impl MlogApp {
    /// Starts the app. With no files, reopens the ones open last time if the settings say so.
    pub fn new(ctx: &egui::Context, files: Vec<PathBuf>, store: Store) -> Self {
        let repaint = ctx.clone();
        let (settings, problem) = store.load_settings();
        let state = store.load_state();
        let packs = store.discover_packs(&settings);
        let objects_cache = store.objects_cache();
        let findings = store.findings();
        let mut app = MlogApp {
            tabs: Vec::new(),
            active: 0,
            style: settings_ui::view_style(&settings),
            notifier: Arc::new(move || repaint.request_repaint()),
            dialog: None,
            store,
            saved_settings: settings.clone(),
            highlighters: Arc::new(Highlighters::new(&settings.highlighters)),
            compiled_rules: settings.highlighters.clone(),
            settings,
            settings_changed: None,
            applied: None,
            saved_state: state.clone(),
            state,
            state_saved: Instant::now(),
            settings_open: false,
            highlighters_open: false,
            packs,
            objects_cache,
            findings,
            findings_open: false,
            plugins: PluginsView::default(),
            plugin_workspace: None,
        };
        if let Some(problem) = settings_ui::apply(ctx, &app.settings, &mut app.applied) {
            app.error(problem);
        }
        if files.is_empty() && app.settings.reopen_files {
            let open: Vec<PathBuf> = app.state.open.clone();
            let active = app.state.active;
            for path in open.iter().filter(|p| p.is_file()) {
                app.open(path);
            }
            if let Some(i) = open
                .get(active)
                .and_then(|p| app.tabs.iter().position(|t| &t.path == p))
            {
                app.active = i;
            }
        } else {
            for file in files {
                app.open(&file);
            }
        }
        if let Some(problem) = problem {
            app.error(problem);
        }
        app
    }

    /// Opens a file in a new tab, or asks first if it is gzip-compressed. A file opened before
    /// comes back where it was left.
    pub fn open(&mut self, path: &Path) {
        if let Some(i) = self.tabs.iter().position(|t| t.path == path) {
            self.active = i;
            return;
        }
        match gzip::is_gzip(path) {
            Ok(true) => self.ask_gzip(path, &gzip::default_output(path)),
            Ok(false) => match mlog_core::decoder::find(&self.packs, path) {
                Ok(Some((pack, decoder))) => {
                    let runnable = mlog_core::plugin::Runnable::decoder(pack, decoder);
                    let output = mlog_core::decoder::default_output(path);
                    let existing = output.exists() || gzip::partial_path(&output).exists();
                    self.dialog = Some(Dialog::Decode(DecodePrompt {
                        input: path.to_path_buf(),
                        output,
                        pack: pack.id.clone(),
                        decoder: decoder.id.clone(),
                        title: decoder.title.clone(),
                        command: runnable.describe(),
                        trusted: self.store.trust().is_trusted(&runnable),
                        existing,
                    }));
                }
                _ => self.open_as_is(path),
            },
            Err(err) => self.error(format!("Can't open {}: {}", path.display(), err)),
        }
    }

    /// Opens `path` as text, whatever it is.
    fn open_as_is(&mut self, path: &Path) {
        if let Some(i) = self.tabs.iter().position(|t| t.path == path) {
            self.active = i;
            return;
        }
        let remembered = self.state.recall(path).cloned();
        let encoding = remembered.as_ref().and_then(|r| r.encoding);
        match Tab::open(path, self.notifier.clone(), encoding) {
            Ok(mut tab) => {
                if let Some(state) = &remembered {
                    tab.restore(state);
                }
                self.add_tab(tab);
            }
            Err(err) => self.error(format!("Can't open {}: {}", path.display(), err)),
        }
    }

    #[cfg(test)]
    pub fn tabs(&self) -> &[Tab] {
        &self.tabs
    }

    #[cfg(test)]
    pub fn tabs_mut(&mut self) -> &mut [Tab] {
        &mut self.tabs
    }

    #[cfg(test)]
    pub fn has_dialog(&self) -> bool {
        self.dialog.is_some()
    }

    #[cfg(test)]
    pub fn settings_mut(&mut self) -> &mut Settings {
        &mut self.settings
    }

    #[cfg(test)]
    pub fn state(&self) -> &AppState {
        &self.state
    }

    #[cfg(test)]
    pub fn open_windows(&mut self, settings: bool, highlighters: bool) {
        self.settings_open = settings;
        self.highlighters_open = highlighters;
    }

    /// The state to remember now: recent files (open ones first, the active one most
    /// recent), open tabs and search history.
    fn current_state(&self) -> AppState {
        let mut state = self.state.clone();
        for (i, tab) in self.tabs.iter().enumerate().rev() {
            if i != self.active {
                state.remember(tab.file_state());
            }
        }
        if let Some(tab) = self.tabs.get(self.active) {
            state.remember(tab.file_state());
        }
        state.open = self.tabs.iter().map(|t| t.path.clone()).collect();
        state.active = self.active;
        state
    }

    /// Saves remembered state if it changed.
    pub fn save_state(&mut self) {
        let state = self.current_state();
        self.state_saved = Instant::now();
        if state != self.saved_state {
            if let Err(err) = self.store.save_state(&state)
                && let Some(tab) = self.tabs.get_mut(self.active)
            {
                tab.set_message(err);
            }
            self.saved_state = state.clone();
        }
        self.state = state;
    }

    /// Saves the settings if they changed, at most once a second while they keep changing
    /// (as while dragging a colour), or at once with `now`.
    fn save_settings(&mut self, now: bool) {
        if self.settings == self.saved_settings {
            self.settings_changed = None;
            return;
        }
        let since = *self.settings_changed.get_or_insert_with(Instant::now);
        if now || since.elapsed() >= Duration::from_secs(1) {
            if let Err(err) = self.store.save_settings(&self.settings) {
                self.error(err);
            }
            self.saved_settings = self.settings.clone();
            self.settings_changed = None;
        }
    }

    fn add_tab(&mut self, tab: Tab) {
        self.tabs.push(tab);
        self.active = self.tabs.len() - 1;
    }

    fn ask_gzip(&mut self, gz: &Path, output: &Path) {
        match gzip::inspect(gz, output) {
            Ok(inspection) => {
                self.dialog = Some(Dialog::Gzip(GzipPrompt {
                    gz: gz.to_path_buf(),
                    output: output.to_path_buf(),
                    inspection,
                }))
            }
            Err(err) => self.error(format!("Can't read {}: {}", gz.display(), err)),
        }
    }

    fn error(&mut self, message: String) {
        self.dialog = Some(Dialog::Error(message));
    }

    fn open_dialog(&mut self) {
        if let Some(paths) = rfd::FileDialog::new().set_title("Open").pick_files() {
            for path in paths {
                self.open(&path);
            }
        }
    }

    fn close_tab(&mut self, i: usize) {
        if i < self.tabs.len() {
            self.state.remember(self.tabs[i].file_state());
            self.tabs.remove(i);
            if self.active >= self.tabs.len() {
                self.active = self.tabs.len().saturating_sub(1);
            }
        }
    }

    fn active_tab(&mut self) -> Option<&mut Tab> {
        self.tabs.get_mut(self.active)
    }

    /// Shortcuts that work anywhere in the window.
    fn shortcuts(&mut self, ui: &mut Ui) {
        if ui.input_mut(|i| i.consume_shortcut(&OPEN)) {
            self.open_dialog();
        }
        if ui.input_mut(|i| i.consume_shortcut(&CLOSE)) {
            self.close_tab(self.active);
        }
        if ui.input_mut(|i| i.consume_shortcut(&RELOAD)) {
            self.reload();
        }
        // Before Cmd+F, which would otherwise take Cmd+Shift+F and Cmd+Option+F too.
        if ui.input_mut(|i| i.consume_shortcut(&FIND_OBJECTS)) {
            self.open_find_objects();
        }
        if ui.input_mut(|i| i.consume_shortcut(&REPLACE)) {
            self.open_replace();
        }
        if ui.input_mut(|i| i.consume_shortcut(&SEARCH))
            && let Some(tab) = self.active_tab()
        {
            tab.search.focus = true;
        }
        if ui.input_mut(|i| i.consume_shortcut(&SETTINGS)) {
            self.settings_open = !self.settings_open;
        }
        if ui.input_mut(|i| i.consume_shortcut(&GOTO)) && !self.tabs.is_empty() {
            self.dialog = Some(Dialog::GotoLine {
                text: String::new(),
                focus: true,
            });
        }
        if !self.tabs.is_empty() {
            if ui.input_mut(|i| i.consume_shortcut(&NEXT_TAB)) {
                self.active = (self.active + 1) % self.tabs.len();
            }
            if ui.input_mut(|i| i.consume_shortcut(&PREV_TAB)) {
                self.active = (self.active + self.tabs.len() - 1) % self.tabs.len();
            }
        }
    }

    /// Runs the checks on the active tab's objects and opens the Checks window.
    fn run_checks(&mut self) {
        let notifier = self.notifier.clone();
        let Some(tab) = self.tabs.get_mut(self.active) else {
            return;
        };
        let path = tab.path.clone();
        let Some(objects) = tab.objects.as_mut() else {
            return;
        };
        let Some(index) = objects.index.clone() else {
            tab.set_message("Index the objects first");
            return;
        };
        let rules = objects
            .pack
            .as_ref()
            .map(|p| p.checks.clone())
            .unwrap_or_default();
        let names = mlog_core::query::AttributeNames::for_pack(objects.pack.as_deref());
        objects.checks.start(index, path, rules, names, notifier);
        objects.checks.open = true;
    }

    /// Runs a pack's analyzer or tool on the active tab, asking first if it isn't trusted.
    fn run_plugin(&mut self, mut request: Request) {
        if self.plugin_workspace.is_none() {
            match self.store.plugin_workspace(self.packs.clone()) {
                Ok(ws) => self.plugin_workspace = Some(Arc::new(ws)),
                Err(e) => return self.error(e),
            }
        }
        let workspace = self.plugin_workspace.clone().unwrap();
        let Some(tab) = self.tabs.get(self.active) else {
            return;
        };
        let Some(doc) = &tab.doc else { return };
        let snapshot = doc.snapshot();
        if let Request::Tool { line, object, .. } = &mut request {
            let at = tab
                .main
                .cursor
                .unwrap_or_else(|| tab.main.viewport.first_row());
            *line = Some(at);
            *object = object_at(tab, &snapshot, at);
        }
        let trust = self.store.trust();
        self.plugins.request(
            request,
            tab.path.clone(),
            snapshot,
            &trust,
            &workspace,
            &self.notifier,
        );
    }

    /// Opens Find Objects for the active tab, or says why it can't.
    fn open_find_objects(&mut self) {
        let Some(tab) = self.active_tab() else { return };
        let message = match &mut tab.objects {
            Some(objects) if objects.index.is_some() => {
                objects.find.open = true;
                objects.find.focus = true;
                return;
            }
            Some(objects) if objects.progress().is_some() => "The objects are still being indexed",
            Some(objects) if objects.xml_like => {
                "Index the objects first: click Index objects above the view"
            }
            _ => "Find Objects works on XML files",
        };
        tab.set_message(message);
    }

    fn reload(&mut self) {
        if let Some(tab) = self.active_tab()
            && let Err(err) = tab.reload()
        {
            let message = format!("Can't reload {}: {}", tab.path.display(), err);
            self.error(message);
        }
    }

    fn toggle_follow(&mut self) {
        if let Some(tab) = self.active_tab() {
            tab.main.follow = !tab.main.follow;
            let message = if tab.main.follow {
                "Follow on: the view stays at the end as the file grows"
            } else {
                "Follow off"
            };
            tab.set_message(message);
        }
    }

    fn menu_bar(&mut self, ui: &mut Ui) {
        egui::MenuBar::new().ui(ui, |ui| {
            ui.menu_button("File", |ui| self.file_menu(ui));
            ui.menu_button("View", |ui| self.view_menu(ui));
            ui.menu_button("Marks", |ui| self.marks_menu(ui));
        });
    }

    fn file_menu(&mut self, ui: &mut Ui) {
        if ui
            .add(egui::Button::new("Open…").shortcut_text(ui.ctx().format_shortcut(&OPEN)))
            .clicked()
        {
            self.open_dialog();
        }
        let mut open = None;
        let mut clear = false;
        ui.add_enabled_ui(!self.state.recent.is_empty(), |ui| {
            ui.menu_button("Open Recent", |ui| {
                for file in self.state.recent.iter().take(RECENT_IN_MENU) {
                    let name = file
                        .path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| file.path.display().to_string());
                    let folder = file
                        .path
                        .parent()
                        .map(|p| p.display().to_string())
                        .unwrap_or_default();
                    if ui
                        .add(egui::Button::new(name).shortcut_text(folder))
                        .on_hover_text(file.path.display().to_string())
                        .clicked()
                    {
                        open = Some(file.path.clone());
                    }
                }
                ui.separator();
                if ui.button("Clear Menu").clicked() {
                    clear = true;
                }
            });
        });
        if let Some(path) = open {
            self.open(&path);
        }
        if clear {
            let open: Vec<PathBuf> = self.tabs.iter().map(|t| t.path.clone()).collect();
            self.state.recent.retain(|f| open.contains(&f.path));
        }
        let has_tab = !self.tabs.is_empty();
        if ui
            .add_enabled(
                has_tab,
                egui::Button::new("Reload").shortcut_text(ui.ctx().format_shortcut(&RELOAD)),
            )
            .clicked()
        {
            self.reload();
        }
        if ui
            .add_enabled(
                has_tab,
                egui::Button::new("Close").shortcut_text(ui.ctx().format_shortcut(&CLOSE)),
            )
            .clicked()
        {
            self.close_tab(self.active);
        }
        ui.separator();
        if ui
            .add_enabled(
                has_tab,
                egui::Button::new("Find and Replace…")
                    .shortcut_text(ui.ctx().format_shortcut(&REPLACE)),
            )
            .on_hover_text("Replace text or redact values, into a new file")
            .clicked()
        {
            self.open_replace();
        }
        ui.separator();
        if ui
            .add(egui::Button::new("Settings…").shortcut_text(ui.ctx().format_shortcut(&SETTINGS)))
            .clicked()
        {
            self.settings_open = true;
        }
        ui.separator();
        if ui.button("Quit").clicked() {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn view_menu(&mut self, ui: &mut Ui) {
        let has_tab = !self.tabs.is_empty();
        let following = self.tabs.get(self.active).is_some_and(|t| t.main.follow);
        if ui
            .add_enabled(
                has_tab,
                egui::Button::selectable(following, "Follow").shortcut_text("F"),
            )
            .clicked()
        {
            self.toggle_follow();
        }
        if ui
            .add_enabled(
                has_tab,
                egui::Button::new("Go to Line…").shortcut_text(ui.ctx().format_shortcut(&GOTO)),
            )
            .clicked()
        {
            self.dialog = Some(Dialog::GotoLine {
                text: String::new(),
                focus: true,
            });
        }
        let objects = self.tabs.get(self.active).and_then(|t| t.objects.as_ref());
        let indexed = objects.is_some_and(|o| o.index.is_some());
        let can_index = objects.is_some_and(|o| o.can_index());
        if ui
            .add_enabled(
                indexed,
                egui::Button::new("Find Objects…")
                    .shortcut_text(ui.ctx().format_shortcut(&FIND_OBJECTS)),
            )
            .clicked()
        {
            self.open_find_objects();
        }
        if ui
            .add_enabled(indexed, egui::Button::new("Run Checks"))
            .on_hover_text(
                "Look for XML errors, duplicate paths, broken references and the pack's rules",
            )
            .clicked()
        {
            self.run_checks();
        }
        let pack = self
            .tabs
            .get(self.active)
            .and_then(|t| t.objects.as_ref())
            .and_then(|o| o.pack.clone());
        if let Some(request) = plugins_ui::menus(ui, pack.as_ref(), self.plugins.running()) {
            self.run_plugin(request);
        }
        if ui
            .add_enabled(can_index, egui::Button::new("Index Objects"))
            .on_hover_text("Find the objects in this XML file with generic rules")
            .clicked()
            && let Some(o) = self
                .tabs
                .get_mut(self.active)
                .and_then(|t| t.objects.as_mut())
        {
            o.index_generic();
        }
        let is_table = self
            .tabs
            .get(self.active)
            .is_some_and(|t| t.table.is_some());
        if ui
            .add_enabled(has_tab, egui::Button::selectable(is_table, "Table View"))
            .on_hover_text("Show a delimited file (CSV, TSV) as a table")
            .clicked()
            && let Some(tab) = self.tabs.get_mut(self.active)
        {
            if is_table {
                tab.show_as_text();
            } else {
                tab.show_as_table();
            }
        }
        let (is_object_table, has_objects) =
            self.tabs.get(self.active).map_or((false, false), |t| {
                (
                    t.object_table.is_some(),
                    t.objects.as_ref().is_some_and(|o| o.index.is_some()),
                )
            });
        if ui
            .add_enabled(
                is_object_table || has_objects,
                egui::Button::selectable(is_object_table, "Object Table"),
            )
            .on_hover_text("Show one class of the file's objects as a table (XML, once indexed)")
            .clicked()
            && let Some(tab) = self.tabs.get_mut(self.active)
        {
            if is_object_table {
                tab.show_as_text();
            } else {
                tab.show_object_table();
            }
        }
        ui.separator();
        let findings = self
            .tabs
            .get(self.active)
            .map_or(0, |t| t.findings.list.len());
        if ui
            .add_enabled(
                has_tab,
                egui::Button::selectable(self.findings_open, format!("Findings ({findings})")),
            )
            .on_hover_text("What Claude and the pack's analyzers found in this file")
            .clicked()
        {
            self.findings_open = !self.findings_open;
        }
        if ui.button("Highlighters…").clicked() {
            self.highlighters_open = true;
        }
        ui.add_enabled_ui(has_tab, |ui| {
            ui.menu_button("Encoding", |ui| {
                let Some(tab) = self.tabs.get_mut(self.active) else {
                    return;
                };
                let detected = tab
                    .doc
                    .as_ref()
                    .map(|d| d.snapshot().detected.encoding.name())
                    .unwrap_or("UTF-8");
                let mut choice = None;
                if ui
                    .add(egui::Button::selectable(
                        tab.encoding.is_none(),
                        format!("Automatic ({detected})"),
                    ))
                    .clicked()
                {
                    choice = Some(None);
                }
                for encoding in Encoding::CHOICES {
                    if ui
                        .add(egui::Button::selectable(
                            tab.encoding == Some(encoding),
                            encoding.name(),
                        ))
                        .clicked()
                    {
                        choice = Some(Some(encoding));
                    }
                }
                if let Some(choice) = choice {
                    tab.set_encoding(choice);
                    ui.close();
                }
            });
        });
    }

    fn marks_menu(&mut self, ui: &mut Ui) {
        let Some(tab) = self.tabs.get_mut(self.active) else {
            ui.label(RichText::new("Open a file first").weak());
            return;
        };
        let cursor_line = tab.main.cursor;
        if ui
            .add_enabled(
                cursor_line.is_some(),
                egui::Button::new("Mark or Unmark Line").shortcut_text("M"),
            )
            .clicked()
            && let Some(line) = cursor_line
        {
            tab.toggle_mark(line);
        }
        let has_marks = !tab.marks.is_empty();
        if ui
            .add_enabled(has_marks, egui::Button::new("Next Mark").shortcut_text("]"))
            .clicked()
        {
            tab.goto_mark(true);
            tab.main.want_focus = true;
        }
        if ui
            .add_enabled(
                has_marks,
                egui::Button::new("Previous Mark").shortcut_text("["),
            )
            .clicked()
        {
            tab.goto_mark(false);
            tab.main.want_focus = true;
        }
        ui.separator();
        if ui
            .add_enabled(has_marks, egui::Button::new("Clear Marks"))
            .clicked()
        {
            tab.clear_marks();
        }
    }

    fn tab_bar(&mut self, ui: &mut Ui) {
        let mut close = None;
        ui.horizontal(|ui| {
            for (i, tab) in self.tabs.iter().enumerate() {
                let selected = i == self.active;
                let label = ui
                    .selectable_label(selected, tab.title())
                    .on_hover_text(tab.path.display().to_string());
                if label.clicked() {
                    self.active = i;
                }
                if label.middle_clicked() {
                    close = Some(i);
                }
                if ui.small_button("×").on_hover_text("Close").clicked() {
                    close = Some(i);
                }
                ui.add_space(6.0);
            }
        });
        if let Some(i) = close {
            self.close_tab(i);
        }
    }

    fn status_bar(&mut self, ui: &mut Ui) {
        let Some(tab) = self.tabs.get(self.active) else {
            ui.label("No file open");
            return;
        };
        // Fixed-height single line; long text is cut, never wrapped (glogg TODO).
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if tab.main.follow {
                ui.label(
                    RichText::new("FOLLOW")
                        .strong()
                        .color(ui.visuals().warn_fg_color),
                );
            }
            if let Some(cursor) = tab.main.cursor {
                ui.label(format!("Line {}", format::count(cursor + 1)));
            }
            if let Some(count) = tab.main.typed_count() {
                ui.label(RichText::new(count.to_string()).monospace());
            }
            if let Some(line) = tab.main.pending_goto {
                ui.label(format!(
                    "Waiting for line {} to be indexed",
                    format::count(line + 1)
                ));
            }
            if let Some(message) = tab.message() {
                ui.label(RichText::new(message).color(ui.visuals().strong_text_color()));
            }
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                ui.add(egui::Label::new(tab.status_text()).truncate());
            });
        });
    }

    fn welcome(&mut self, ui: &mut Ui) {
        ui.vertical_centered(|ui| {
            ui.add_space(ui.available_height() / 3.0);
            ui.heading("mlog");
            ui.add_space(8.0);
            ui.label("Open a file to start: any size, plain or gzip-compressed.");
            ui.add_space(8.0);
            if ui.button("Open…").clicked() {
                self.open_dialog();
            }
            ui.add_space(4.0);
            ui.label(
                RichText::new(format!(
                    "or drop a file here, or run mlog FILE   ·   {}",
                    ui.ctx().format_shortcut(&OPEN)
                ))
                .weak(),
            );
        });
    }

    fn dialogs(&mut self, ctx: &egui::Context) {
        let Some(dialog) = &mut self.dialog else {
            return;
        };
        let mut close = false;
        let mut action = None;
        match dialog {
            Dialog::Error(message) => {
                egui::Modal::new(Id::unique("error")).show(ctx, |ui| {
                    ui.set_max_width(460.0);
                    ui.heading("Something went wrong");
                    ui.add_space(6.0);
                    ui.label(message.as_str());
                    ui.add_space(10.0);
                    if ui.button("OK").clicked()
                        || ui.input(|i| i.key_pressed(Key::Enter) || i.key_pressed(Key::Escape))
                    {
                        close = true;
                    }
                });
            }
            Dialog::GotoLine { text, focus } => {
                let max = self
                    .tabs
                    .get(self.active)
                    .and_then(|t| t.file_rows())
                    .map(|r| r.row_count())
                    .unwrap_or(0);
                egui::Window::new("Go to line")
                    .collapsible(false)
                    .resizable(false)
                    .anchor(Align2::CENTER_TOP, Vec2::new(0.0, 60.0))
                    .show(ctx, |ui| {
                        ui.horizontal(|ui| {
                            ui.label("Line:");
                            let edit = ui.add(
                                egui::TextEdit::singleline(text)
                                    .desired_width(160.0)
                                    .hint_text(format!("1 to {}", format::count(max))),
                            );
                            if *focus {
                                edit.request_focus();
                                *focus = false;
                            }
                            if edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                                let digits: String =
                                    text.chars().filter(|c| c.is_ascii_digit()).collect();
                                if let Ok(line) = digits.parse::<u64>() {
                                    action = Some(DialogAction::Goto(line.max(1) - 1));
                                }
                                close = true;
                            }
                        });
                        if ui.input(|i| i.key_pressed(Key::Escape)) {
                            close = true;
                        }
                    });
            }
            Dialog::Gzip(prompt) => {
                egui::Modal::new(Id::unique("gzip")).show(ctx, |ui| {
                    ui.set_max_width(520.0);
                    action = gzip_prompt(ui, prompt);
                    if action.is_some() {
                        close = true;
                    }
                });
            }
            Dialog::Decode(prompt) => {
                egui::Modal::new(Id::unique("decode")).show(ctx, |ui| {
                    ui.set_max_width(560.0);
                    action = decode_prompt(ui, prompt);
                    if action.is_some() {
                        close = true;
                    }
                });
            }
        }
        if close {
            self.dialog = None;
        }
        match action {
            Some(DialogAction::Goto(line)) => {
                if let Some(tab) = self.tabs.get_mut(self.active)
                    && let Some(rows) = tab.file_rows()
                {
                    tab.main.goto_line(line, &rows);
                    tab.main.want_focus = true;
                }
            }
            Some(DialogAction::Decompress { gz, output }) => self.start_gunzip(&gz, &output),
            Some(DialogAction::OpenExisting(path)) => self.open_as_is(&path),
            Some(DialogAction::Replace { gz, output, remove }) => {
                for path in &remove {
                    if let Err(err) = std::fs::remove_file(path)
                        && err.kind() != std::io::ErrorKind::NotFound
                    {
                        self.error(format!("Can't delete {}: {}", path.display(), err));
                        return;
                    }
                }
                self.start_gunzip(&gz, &output);
            }
            Some(DialogAction::Decode {
                input,
                output,
                pack,
                decoder,
                trust,
                replace,
            }) => self.start_decode(&input, &output, &pack, &decoder, trust, replace),
            Some(DialogAction::OpenAsIs(path)) => self.open_as_is(&path),
            Some(DialogAction::ChooseFolder(gz)) => {
                if let Some(folder) = rfd::FileDialog::new()
                    .set_title("Decompress into")
                    .pick_folder()
                {
                    let name = gzip::default_output(&gz);
                    let output = folder.join(name.file_name().unwrap_or_default());
                    self.ask_gzip(&gz, &output);
                }
            }
            Some(DialogAction::Cancel) | None => {}
        }
    }

    fn start_decode(
        &mut self,
        input: &Path,
        output: &Path,
        pack_id: &str,
        decoder_id: &str,
        trust: bool,
        replace: bool,
    ) {
        let Some((pack, decoder)) =
            self.packs
                .packs
                .iter()
                .find(|p| p.id == pack_id)
                .and_then(|p| {
                    p.decoders
                        .iter()
                        .find(|d| d.id == decoder_id)
                        .map(|d| (p, d))
                })
        else {
            self.error(format!("The decoder {pack_id}/{decoder_id} is gone"));
            return;
        };
        let runnable = mlog_core::plugin::Runnable::decoder(pack, decoder);
        let trusted = self.store.trust();
        if trust && let Err(e) = trusted.trust(&runnable) {
            self.error(format!("Can't save the trust: {e}"));
            return;
        }
        // Checked again: the command or its files may have changed since the question.
        if !trusted.is_trusted(&runnable) {
            self.error(format!(
                "{pack_id}/{decoder_id} changed since it was trusted; open the file again"
            ));
            return;
        }
        if replace {
            for path in [output.to_path_buf(), gzip::partial_path(output)] {
                if let Err(err) = std::fs::remove_file(&path)
                    && err.kind() != std::io::ErrorKind::NotFound
                {
                    self.error(format!("Can't delete {}: {}", path.display(), err));
                    return;
                }
            }
        }
        match Tab::decoding(input, output, decoder.clone(), self.notifier.clone()) {
            Ok(tab) => self.add_tab(tab),
            Err(err) => self.error(format!("Can't decode {}: {}", input.display(), err)),
        }
    }

    fn start_gunzip(&mut self, gz: &Path, output: &Path) {
        // Inspect again: things may have changed while the prompt was open.
        let result = gzip::inspect(gz, output).and_then(|inspection| {
            Tab::decompressing(gz, output, &inspection, self.notifier.clone())
        });
        match result {
            Ok(tab) => self.add_tab(tab),
            Err(err) => self.error(format!("Can't decompress {}: {}", gz.display(), err)),
        }
    }

    fn drag_and_drop(&mut self, ui: &mut Ui) {
        let (hovering, dropped) = ui.input(|i| {
            (
                !i.raw.hovered_files.is_empty(),
                i.raw
                    .dropped_files
                    .iter()
                    .map(|f| f.path().to_path_buf())
                    .filter(|p| !p.as_os_str().is_empty())
                    .collect::<Vec<_>>(),
            )
        });
        for path in dropped {
            self.open(&path);
        }
        if hovering {
            let rect = ui.max_rect();
            let painter = ui.ctx().layer_painter(egui::LayerId::new(
                egui::Order::Foreground,
                Id::unique("drop"),
            ));
            painter.rect_filled(rect, 0.0, Color32::from_black_alpha(160));
            painter.text(
                rect.center(),
                Align2::CENTER_CENTER,
                "Drop to open",
                FontId::proportional(24.0),
                Color32::WHITE,
            );
        }
    }
}

enum DialogAction {
    Goto(u64),
    Decompress {
        gz: PathBuf,
        output: PathBuf,
    },
    Replace {
        gz: PathBuf,
        output: PathBuf,
        remove: Vec<PathBuf>,
    },
    OpenExisting(PathBuf),
    ChooseFolder(PathBuf),
    Decode {
        input: PathBuf,
        output: PathBuf,
        pack: String,
        decoder: String,
        /// Trust the decoder first.
        trust: bool,
        /// Delete an earlier result first.
        replace: bool,
    },
    OpenAsIs(PathBuf),
    Cancel,
}

/// The "open a file a pack decoder handles" question: decode it to text (trusting the
/// decoder first if need be), open an earlier result, or open the file as it is.
fn decode_prompt(ui: &mut Ui, p: &DecodePrompt) -> Option<DialogAction> {
    let name = |path: &Path| {
        path.file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    };
    let mut action = None;
    ui.heading(format!("Open {}", name(&p.input)));
    ui.add_space(6.0);
    ui.label(format!(
        "This looks like {} (pack {}). Its decoder can turn it into text in {}, next to it, \
         and mlog shows the text as it comes.",
        p.title,
        p.pack,
        name(&p.output)
    ));
    if !p.trusted {
        ui.add_space(6.0);
        ui.label("The decoder is a command from the pack. Run it only if you trust the pack:");
        ui.add(egui::Label::new(egui::RichText::new(&p.command).monospace()).wrap());
        ui.label(
            egui::RichText::new(
                "mlog asks again if the command or a file of the pack it names changes.",
            )
            .weak(),
        );
    }
    if p.existing {
        ui.add_space(6.0);
        ui.label(format!(
            "{} (or a .partial file) is already there, from an earlier decode.",
            name(&p.output)
        ));
    }
    ui.add_space(10.0);
    let decode = |replace: bool| DialogAction::Decode {
        input: p.input.clone(),
        output: p.output.clone(),
        pack: p.pack.clone(),
        decoder: p.decoder.clone(),
        trust: !p.trusted,
        replace,
    };
    ui.horizontal(|ui| {
        let verb = if p.trusted {
            "Decode"
        } else {
            "Trust and Decode"
        };
        if p.existing {
            if p.output.exists() && ui.button("Open the Earlier Text").clicked() {
                action = Some(DialogAction::OpenExisting(p.output.clone()));
            }
            if ui.button(format!("{verb} Again")).clicked() {
                action = Some(decode(true));
            }
        } else if ui.button(verb).clicked() {
            action = Some(decode(false));
        }
        if ui.button("Open as It Is").clicked() {
            action = Some(DialogAction::OpenAsIs(p.input.clone()));
        }
        if ui.button("Cancel").clicked() {
            action = Some(DialogAction::Cancel);
        }
    });
    action
}

/// The "open a .gz" question: decompress next to it, elsewhere, or not at all
/// (`docs/architecture.md`, section 5.1).
fn gzip_prompt(ui: &mut Ui, prompt: &GzipPrompt) -> Option<DialogAction> {
    let GzipPrompt {
        gz,
        output,
        inspection,
    } = prompt;
    let name = |p: &Path| {
        p.file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    };
    let mut action = None;
    ui.heading(format!("Open {}", name(gz)));
    ui.add_space(6.0);
    ui.label(format!(
        "This file is gzip-compressed. mlog can decompress it to {} in {}, and show the top \
         while the rest decompresses.",
        name(output),
        output
            .parent()
            .map(|p| p.display().to_string())
            .unwrap_or_default(),
    ));
    ui.add_space(4.0);
    let size = format!(
        "{}{}",
        if inspection.estimate_is_exact {
            ""
        } else {
            "about "
        },
        format::bytes(inspection.estimated_len)
    );
    let space = inspection.available_space;
    match space {
        Some(free) => ui.label(format!(
            "Size: {size}. Free space: {}.",
            format::bytes(free)
        )),
        None => ui.label(format!("Size: {size}.")),
    };
    let short_of_space =
        space.is_some_and(|free| inspection.estimated_len + inspection.estimated_len / 10 > free);
    if short_of_space {
        ui.colored_label(
            ui.visuals().warn_fg_color,
            "There may not be enough free space here.",
        );
    }
    let partial = gzip::partial_path(output);
    if let Some(existing) = &inspection.existing_output {
        ui.add_space(6.0);
        let verdict = if inspection.existing_output_matches_trailer {
            "Its size matches the compressed file, so it is very likely a complete copy."
        } else {
            "Its size doesn't match the compressed file's record, so it may be incomplete or a \
             different file (files over 4 GiB or made of several parts can disagree even when \
             complete)."
        };
        ui.label(format!(
            "{} already exists ({}). {}",
            name(output),
            format::bytes(existing.len),
            verdict
        ));
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            if ui.button("Open the existing file").clicked() {
                action = Some(DialogAction::OpenExisting(output.clone()));
            }
            if ui.button("Replace it").clicked() {
                action = Some(DialogAction::Replace {
                    gz: gz.clone(),
                    output: output.clone(),
                    remove: vec![output.clone(), partial.clone()],
                });
            }
            if ui.button("Choose another folder…").clicked() {
                action = Some(DialogAction::ChooseFolder(gz.clone()));
            }
            if ui.button("Cancel").clicked() {
                action = Some(DialogAction::Cancel);
            }
        });
    } else if let Some(leftover) = &inspection.leftover_partial {
        ui.add_space(6.0);
        ui.label(format!(
            "{} ({}) was left by an earlier decompression that didn't finish.",
            name(&partial),
            format::bytes(leftover.len)
        ));
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            if ui.button("Delete it and decompress").clicked() {
                action = Some(DialogAction::Replace {
                    gz: gz.clone(),
                    output: output.clone(),
                    remove: vec![partial.clone()],
                });
            }
            if ui.button("Choose another folder…").clicked() {
                action = Some(DialogAction::ChooseFolder(gz.clone()));
            }
            if ui.button("Cancel").clicked() {
                action = Some(DialogAction::Cancel);
            }
        });
    } else {
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            if ui.button("Decompress here").clicked() {
                action = Some(DialogAction::Decompress {
                    gz: gz.clone(),
                    output: output.clone(),
                });
            }
            if ui.button("Choose another folder…").clicked() {
                action = Some(DialogAction::ChooseFolder(gz.clone()));
            }
            if ui.button("Cancel").clicked() {
                action = Some(DialogAction::Cancel);
            }
        });
    }
    if ui.input(|i| i.key_pressed(Key::Escape)) {
        action = Some(DialogAction::Cancel);
    }
    action
}

/// Things a view asked for that need the whole app.
#[derive(Default)]
struct Requests {
    toggle_follow: bool,
    open_goto: bool,
    find_objects: bool,
}

/// Height of the bar above the main view that shows the object at the cursor.
const OBJECT_BAR: f32 = 24.0;

impl MlogApp {
    /// The active tab's views: main view with its overview bar and Quick Find bar, and below
    /// them the search bar and the filtered view.
    fn tab_views(&mut self, ui: &mut Ui) -> Requests {
        let MlogApp {
            tabs,
            active,
            style,
            notifier,
            state,
            highlighters,
            settings,
            findings,
            findings_open,
            ..
        } = self;
        let active = *active;
        let mut requests = Requests::default();
        let Some(tab) = tabs.get_mut(active) else {
            return requests;
        };
        let pack_highlighters = tab
            .objects
            .as_mut()
            .and_then(|o| o.highlighters(&settings.highlighters));
        let decor = decor_for(tab, pack_highlighters.as_ref().unwrap_or(highlighters));

        if *findings_open {
            egui::Panel::right("findings")
                .resizable(true)
                .default_size(320.0)
                .min_size(200.0)
                .show(ui, |ui| {
                    ui.add_space(4.0);
                    match findings_ui::panel(ui, &mut tab.findings) {
                        Some(FindingsAction::GotoLine(line)) => {
                            tab.main.jump_to_row(line);
                            tab.main.want_focus = true;
                        }
                        Some(FindingsAction::GotoObject(path)) => tab.goto_object(&path),
                        Some(FindingsAction::Clear) => {
                            let file = std::fs::canonicalize(&tab.path)
                                .unwrap_or_else(|_| tab.path.clone());
                            match findings.clear(&file) {
                                Ok(()) => tab.findings.reset(),
                                Err(err) => {
                                    tab.set_message(format!("Can't clear the findings: {err}"))
                                }
                            }
                        }
                        None => {}
                    }
                });
        }

        egui::Panel::bottom("filtered")
            .resizable(true)
            .default_size(260.0)
            .min_size(80.0)
            .show(ui, |ui| {
                ui.add_space(4.0);
                let file_len = tab.file_len();
                let bar = search_ui::search_bar(ui, &mut tab.search, &state.history, file_len);
                if bar.run {
                    if tab.search.text.is_empty() {
                        tab.search.clear();
                    } else if tab.search.run(notifier.clone()) {
                        state.add_search(&tab.search.text);
                        tab.filtered.reset();
                    }
                }
                if bar.clear {
                    tab.search.clear();
                    tab.filtered.reset();
                }
                if bar.leave {
                    tab.main.want_focus = true;
                }
                ui.add_space(2.0);
                match tab.filtered_rows() {
                    Some(rows) => {
                        let response = log_view::show(
                            ui,
                            Id::unique(("filtered", active)),
                            &mut tab.filtered,
                            &rows,
                            style,
                            &decor,
                        );
                        if response.cursor_moved
                            && let Some(line) =
                                tab.filtered.cursor.and_then(|r| rows.results.nth(r))
                        {
                            // Clicking or moving in the filtered view shows the line in the
                            // main view.
                            tab.main.jump_to_row(line);
                        }
                        if let Some(message) = response.message {
                            tab.set_message(message);
                        }
                        if let Some(line) = response.toggle_mark {
                            tab.toggle_mark(line);
                        }
                        if let Some(forward) = response.goto_mark {
                            tab.goto_mark(forward);
                        }
                        requests.open_goto |= response.open_goto;
                    }
                    None => {
                        ui.add_space(8.0);
                        ui.label(
                            RichText::new(
                                "Matching and marked lines appear here. Type a pattern above and \
                                 press Enter. Press / in the main view to find text without \
                                 filtering, and m to mark the current line.",
                            )
                            .weak(),
                        );
                        // Keep the panel's size: a resizable panel otherwise shrinks to fit.
                        ui.take_available_space();
                    }
                }
            });

        if let Some(table) = tab.object_table.as_ref().filter(|t| t.detail) {
            egui::Panel::right("object-detail")
                .resizable(true)
                .default_size(380.0)
                .min_size(220.0)
                .show(ui, |ui| {
                    ui.add_space(4.0);
                    object_table_ui::detail(ui, table);
                });
        }
        if let Some(table) = tab.table.as_ref().filter(|t| t.detail)
            && let Some(doc) = &tab.doc
        {
            let snapshot = doc.snapshot();
            egui::Panel::right("csv-detail")
                .resizable(true)
                .default_size(360.0)
                .min_size(220.0)
                .show(ui, |ui| {
                    ui.add_space(4.0);
                    csv_ui::detail(ui, table, &snapshot);
                });
        }

        egui::CentralPanel::default()
            .frame(egui::Frame::NONE)
            .show(ui, |ui| {
                let Some(rows) = tab.file_rows() else {
                    ui.centered_and_justified(|ui| ui.label("Starting…"));
                    return;
                };
                let mut full = ui.available_rect_before_wrap();
                if let Some(objects) = tab.objects.as_mut().filter(|o| o.relevant())
                    && let Some(doc) = &tab.doc
                {
                    let (bar_rect, rest) = full.split_top_bottom_at_y(full.top() + OBJECT_BAR);
                    full = rest;
                    let snapshot = doc.snapshot();
                    let line = tab
                        .main
                        .cursor
                        .unwrap_or_else(|| tab.main.viewport.first_row());
                    let text = snapshot
                        .lines(line, 1, 64 * 1024)
                        .ok()
                        .and_then(|mut l| l.pop())
                        .map(|l| (line, l.text));
                    ui.painter()
                        .rect_filled(bar_rect, 0.0, ui.visuals().panel_fill);
                    let action = ui
                        .scope_builder(
                            egui::UiBuilder::new().max_rect(bar_rect.shrink2(Vec2::new(6.0, 1.0))),
                            |ui| objects_ui::breadcrumb_bar(ui, objects, &snapshot, text, notifier),
                        )
                        .inner;
                    match action {
                        Some(BarAction::Jump(offset)) => tab.jump_to_offset(offset),
                        Some(BarAction::FindReferences { regex, path }) => {
                            tab.search.set_query(&mlog_core::search::Query {
                                pattern: regex,
                                mode: mlog_core::search::Mode::Regex,
                                ignore_case: false,
                                invert: false,
                            });
                            if tab.search.run(notifier.clone()) {
                                tab.filtered.reset();
                                tab.set_message(format!("Finding references to {path}"));
                            }
                        }
                        Some(BarAction::Message(message)) => tab.set_message(message),
                        Some(BarAction::OpenFind) => requests.find_objects = true,
                        None => {}
                    }
                }
                if tab.table.is_some() {
                    table_area(ui, tab, full, active, style);
                    return;
                }
                if tab.object_table.is_some() {
                    object_table_area(ui, tab, full, active, style);
                    return;
                }
                let quick_height = if tab.quick.open { 30.0 } else { 0.0 };
                let (top, quick_rect) = full.split_top_bottom_at_y(full.bottom() - quick_height);
                let (view_rect, overview_rect) =
                    top.split_left_right_at_x(top.right() - search_ui::OVERVIEW_WIDTH);
                let response = ui
                    .scope_builder(egui::UiBuilder::new().max_rect(view_rect), |ui| {
                        log_view::show(
                            ui,
                            Id::unique(("main", active)),
                            &mut tab.main,
                            &rows,
                            style,
                            &decor,
                        )
                    })
                    .inner;
                let results = tab.search.results();
                if let Some(line) = search_ui::overview(
                    ui,
                    overview_rect,
                    rows.row_count(),
                    results.as_ref(),
                    &tab.marks,
                    &tab.main.viewport,
                ) {
                    tab.main.viewport.center_on(line);
                    tab.main.follow = false;
                }
                if tab.quick.open {
                    ui.painter()
                        .rect_filled(quick_rect, 0.0, ui.visuals().panel_fill);
                    let quick = ui
                        .scope_builder(
                            egui::UiBuilder::new()
                                .max_rect(quick_rect.shrink2(Vec2::new(6.0, 2.0))),
                            |ui| search_ui::quick_find_bar(ui, &mut tab.quick),
                        )
                        .inner;
                    if let Some(forward) = quick.find {
                        tab.find_again(forward);
                    }
                    if quick.close {
                        tab.quick.open = false;
                        tab.main.want_focus = true;
                    }
                }
                if let Some(message) = response.message {
                    tab.set_message(message);
                }
                requests.toggle_follow |= response.toggle_follow;
                requests.open_goto |= response.open_goto;
                if response.open_quick_find {
                    tab.quick.open = true;
                    tab.quick.focus = true;
                }
                if let Some(forward) = response.find_again {
                    tab.find_again(forward);
                }
                if let Some((text, forward)) = response.find_selection {
                    tab.find_text(text, forward);
                }
                if let Some(line) = response.toggle_mark {
                    tab.toggle_mark(line);
                }
                if let Some(forward) = response.goto_mark {
                    tab.goto_mark(forward);
                }
            });
        requests
    }
}

/// Decorations for a tab's views: line colours, marks, then search matches, then Quick Find
/// matches on top.
fn decor_for(tab: &Tab, highlighters: &Arc<Highlighters>) -> Decor {
    let mut decor = Decor {
        lines: (!highlighters.is_empty()).then(|| highlighters.clone()),
        marks: Some(tab.marks.clone()),
        ..Decor::default()
    };
    if let Some(matcher) = tab.search.matcher() {
        decor.highlights.push(Highlight {
            matcher,
            foreground: search_ui::MATCH_FG,
            background: search_ui::MATCH_BG,
        });
    }
    if let Some(matcher) = &tab.quick.matcher {
        decor.highlights.push(Highlight {
            matcher: matcher.clone(),
            foreground: search_ui::MATCH_FG,
            background: search_ui::QUICK_BG,
        });
    }
    decor
}

impl eframe::App for MlogApp {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        if self.dialog.is_none() {
            self.shortcuts(ui);
        }
        for tab in &mut self.tabs {
            tab.setup_objects(&self.packs, &self.objects_cache);
            tab.update();
            let marks = tab.findings.poll(&self.findings, &tab.path);
            tab.add_marks(&marks);
        }
        // New findings for the file in view: show them.
        if self
            .tabs
            .get(self.active)
            .is_some_and(|t| t.findings.unseen > 0)
        {
            self.findings_open = true;
        }
        // With Claude on, findings can arrive from `mlog mcp` at any time.
        if self.settings.claude.enabled && !self.tabs.is_empty() {
            ui.ctx().request_repaint_after(Duration::from_secs(1));
        }
        // While decompressing, refresh the progress a few times a second.
        if self.tabs.iter().any(|t| {
            t.gunzip
                .as_ref()
                .is_some_and(|g| g.state == crate::tab::GunzipState::Running)
        }) {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(250));
        }

        // Settings: apply what changed, recompile highlighters, save.
        if let Some(problem) = settings_ui::apply(ui.ctx(), &self.settings, &mut self.applied) {
            self.settings.font_file = None;
            self.error(problem);
        }
        self.style = settings_ui::view_style(&self.settings);
        if self.settings.highlighters != self.compiled_rules {
            self.compiled_rules = self.settings.highlighters.clone();
            self.highlighters = Arc::new(Highlighters::new(&self.compiled_rules));
        }
        self.save_settings(false);
        if self.settings_changed.is_some() {
            ui.ctx().request_repaint_after(Duration::from_millis(1100));
        }
        let closing = ui.input(|i| i.viewport().close_requested());
        if closing || self.state_saved.elapsed() >= STATE_SAVE_EVERY {
            self.save_state();
            if closing {
                self.save_settings(true);
            }
        }

        egui::Panel::top("menu").show(ui, |ui| self.menu_bar(ui));
        if !self.tabs.is_empty() {
            egui::Panel::top("tabs").show(ui, |ui| self.tab_bar(ui));
        }
        egui::Panel::bottom("status")
            .exact_size(24.0)
            .show(ui, |ui| self.status_bar(ui));
        if self.tabs.is_empty() {
            egui::CentralPanel::default().show(ui, |ui| self.welcome(ui));
        } else {
            let requests = self.tab_views(ui);
            if requests.toggle_follow {
                self.toggle_follow();
            }
            if requests.find_objects {
                self.open_find_objects();
            }
            if requests.open_goto {
                self.dialog = Some(Dialog::GotoLine {
                    text: String::new(),
                    focus: true,
                });
            }
        }
        self.drag_and_drop(ui);
        let ctx = ui.ctx().clone();
        self.windows(&ctx);
        self.dialogs(&ctx);
    }
}

impl MlogApp {
    /// The non-modal windows: Settings and Highlighters.
    fn windows(&mut self, ctx: &egui::Context) {
        if self.settings_open {
            let saved_in = self.store.settings.clone();
            let response = settings_ui::settings_window(
                ctx,
                &mut self.settings_open,
                &mut self.settings,
                saved_in.as_deref(),
                &self.packs,
                self.store.audit_log().as_deref(),
            );
            if response.add_pack_folder
                && let Some(dir) = rfd::FileDialog::new()
                    .set_title("Choose a folder with packs")
                    .pick_folder()
                && !self.settings.packs.paths.contains(&dir)
            {
                self.settings.packs.paths.push(dir);
                self.rescan_packs();
            }
            if response.rescan_packs {
                self.rescan_packs();
            }
            if response.pick_font_file
                && let Some(path) = rfd::FileDialog::new()
                    .set_title("Choose a monospace font")
                    .add_filter("Fonts", &["ttf", "otf", "ttc"])
                    .pick_file()
            {
                match settings_ui::read_font(&path) {
                    Ok(_) => self.settings.font_file = Some(path),
                    Err(err) => self.error(err),
                }
            }
        }
        if self.highlighters_open {
            settings_ui::highlighters_window(
                ctx,
                &mut self.highlighters_open,
                &mut self.settings.highlighters,
            );
        }
        if let Some(tab) = self.tabs.get_mut(self.active)
            && let Some(objects) = &mut tab.objects
        {
            let title = tab
                .path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if let Some(offset) = objects_ui::find_window(ctx, &title, objects, &self.notifier) {
                tab.jump_to_offset(offset);
            }
            let snapshot = tab.doc.as_ref().map(|d| d.snapshot());
            let action = tab.objects.as_mut().and_then(|objects| {
                checks_ui::window(ctx, &title, &mut objects.checks, snapshot.as_deref())
            });
            match action {
                Some(ChecksAction::Jump(offset)) => tab.jump_to_offset(offset),
                Some(ChecksAction::Run) => self.run_checks(),
                None => {}
            }
        }
        let mut open_written = None;
        if let Some(tab) = self.tabs.get_mut(self.active)
            && tab.replace.open
            && let Some(doc) = &tab.doc
        {
            let title = tab
                .path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let table = tab.table.as_ref().and_then(|t| {
                t.records()
                    .map(|r| (t.dialect, r.clone(), t.names.as_slice()))
            });
            let target = replace_ui::Target {
                path: &tab.path,
                snapshot: doc.snapshot(),
                indexing: doc.status().indexing,
                following: tab.main.follow,
                table,
            };
            if let Some(ReplaceAction::Open(path)) =
                replace_ui::window(ctx, &title, &mut tab.replace, &target, &self.notifier)
            {
                open_written = Some(path);
            }
        }
        if let Some(path) = open_written {
            self.open(&path);
        }
        if let Some(workspace) = self.plugin_workspace.clone() {
            let trust = self.store.trust();
            match self.plugins.show(ctx, &trust, &workspace, &self.notifier) {
                Some(PluginsAction::Findings(path)) => {
                    for (i, tab) in self.tabs.iter_mut().enumerate() {
                        if tab.path == path {
                            tab.findings.refresh();
                            if i == self.active {
                                self.findings_open = true;
                            }
                        }
                    }
                }
                None => {}
            }
        }
    }

    /// Opens Find and Replace for the current file, starting from its search.
    fn open_replace(&mut self) {
        if let Some(tab) = self.tabs.get_mut(self.active) {
            let query = mlog_core::search::Query {
                pattern: tab.search.text.clone(),
                mode: tab.search.mode,
                ignore_case: tab.search.ignore_case,
                invert: false,
            };
            tab.replace.show_for(&tab.path, &query);
        }
    }

    /// Finds packs again; open files pick theirs again (their indexes are reused if current).
    fn rescan_packs(&mut self) {
        self.packs = self.store.discover_packs(&self.settings);
        if !self.plugins.running() {
            self.plugin_workspace = None;
        }
        for tab in &mut self.tabs {
            tab.objects = None;
        }
    }

    #[cfg(test)]
    pub fn plugins(&self) -> &PluginsView {
        &self.plugins
    }

    #[cfg(test)]
    pub fn findings_open(&self) -> bool {
        self.findings_open
    }

    #[cfg(test)]
    pub fn packs(&self) -> &Packs {
        &self.packs
    }
}

impl Drop for MlogApp {
    fn drop(&mut self) {
        self.save_state();
        self.save_settings(true);
    }
}

/// The path of the object at `line` of the tab, if its objects are indexed.
fn object_at(tab: &Tab, snapshot: &mlog_core::document::Snapshot, line: u64) -> Option<String> {
    let index = tab.objects.as_ref()?.index.clone()?;
    let text = snapshot.lines(line, 1, 64 * 1024).ok()?.pop()?.text;
    let start = snapshot.line_start(line).ok().flatten()?;
    let offset = start + (text.len() - text.trim_start().len()) as u64;
    let object = index.at_offset(offset).ok().flatten()?;
    index.path(object.index).ok()
}

/// Height of the bar above a table.
const TABLE_BAR: f32 = 28.0;

/// The main area in table mode: the toolbar and the table, which follows the text view's
/// cursor (moved by searches, marks and findings) and moves it.
fn table_area(ui: &mut Ui, tab: &mut Tab, full: egui::Rect, active: usize, style: &ViewStyle) {
    let Some(doc) = &tab.doc else { return };
    let snapshot = doc.snapshot();
    let marks = tab.marks.clone();
    let Some(table) = tab.table.as_mut() else {
        return;
    };
    if tab.main.cursor != table.synced_line && table.records().is_some() {
        if let Some(line) = tab.main.cursor
            && let Some(row) = table.row_of_line(line)
        {
            table.view.jump_to_row(row);
        }
        table.synced_line = tab.main.cursor;
    }
    let (bars, rest) = full.split_top_bottom_at_y(full.top() + 2.0 * TABLE_BAR);
    let (bar, filter_bar) = bars.split_top_bottom_at_y(bars.top() + TABLE_BAR);
    ui.painter().rect_filled(bars, 0.0, ui.visuals().panel_fill);
    let action = ui
        .scope_builder(
            egui::UiBuilder::new().max_rect(bar.shrink2(Vec2::new(6.0, 2.0))),
            |ui| csv_ui::toolbar(ui, table),
        )
        .inner;
    ui.scope_builder(
        egui::UiBuilder::new().max_rect(filter_bar.shrink2(Vec2::new(6.0, 2.0))),
        |ui| table.filter_bar(ui),
    );
    let failed = table.error.is_some();
    let response = match table.parts(&snapshot) {
        (Some(source), view) => {
            ui.scope_builder(egui::UiBuilder::new().max_rect(rest), |ui| {
                table_view::show(
                    ui,
                    Id::unique(("table", active)),
                    view,
                    &source,
                    style,
                    &|line| marks.contains(line),
                )
            })
            .inner
        }
        (None, _) => {
            ui.scope_builder(egui::UiBuilder::new().max_rect(rest), |ui| {
                ui.centered_and_justified(|ui| {
                    ui.label(if failed {
                        "Can't show the table"
                    } else {
                        "Finding records…"
                    })
                });
            });
            table_view::TableResponse::default()
        }
    };
    if let Some(row) = response.cursor_moved
        && let Some(line) = table.line_of_row(row)
    {
        tab.main.cursor = Some(line);
        tab.main.viewport.center_on(line);
        table.synced_line = Some(line);
    }
    if response.activated {
        table.detail = !table.detail;
    }
    if let Some(key) = response.sort {
        table.set_sort(key);
    }
    if let Some(f) = response.filter_value {
        table.filter_to(f);
    }
    if let Some(column) = response.stats {
        table.show_stats(column);
    }
    table.stats_window(ui.ctx());
    if let Some(text) = response.copy {
        ui.ctx().copy_text(text);
    }
    if let Some(line) = response.toggle_mark {
        tab.toggle_mark(line);
    }
    if let Some(forward) = response.goto_mark {
        tab.goto_mark(forward);
    }
    if matches!(action, Some(csv_ui::ToolbarAction::ShowText)) {
        tab.show_as_text();
    }
}

/// The main area showing one class of objects: the toolbar, the filter bar and the table,
/// which follows the text view's cursor and moves it.
fn object_table_area(
    ui: &mut Ui,
    tab: &mut Tab,
    full: egui::Rect,
    active: usize,
    style: &ViewStyle,
) {
    let Some(doc) = &tab.doc else { return };
    let snapshot = doc.snapshot();
    let marks = tab.marks.clone();
    let Some(table) = tab.object_table.as_mut() else {
        return;
    };
    if tab.main.cursor != table.synced_line && table.ready() {
        if let Some(line) = tab.main.cursor
            && let Some(row) = table.row_of_line(&snapshot, line)
        {
            table.view.jump_to_row(row);
        }
        table.synced_line = tab.main.cursor;
    }
    let (bars, rest) = full.split_top_bottom_at_y(full.top() + 2.0 * TABLE_BAR);
    let (bar, filter_bar) = bars.split_top_bottom_at_y(bars.top() + TABLE_BAR);
    ui.painter().rect_filled(bars, 0.0, ui.visuals().panel_fill);
    let action = ui
        .scope_builder(
            egui::UiBuilder::new().max_rect(bar.shrink2(Vec2::new(6.0, 2.0))),
            |ui| object_table_ui::toolbar(ui, table, &snapshot),
        )
        .inner;
    ui.scope_builder(
        egui::UiBuilder::new().max_rect(filter_bar.shrink2(Vec2::new(6.0, 2.0))),
        |ui| table.filter_bar(ui),
    );
    let waiting = if table.error.is_some() {
        "Can't show the table"
    } else if table.class.is_none() {
        "Pick a class above: its objects become the rows."
    } else {
        "Listing objects…"
    };
    let response = match table.parts() {
        (Some(source), view) => {
            ui.scope_builder(egui::UiBuilder::new().max_rect(rest), |ui| {
                table_view::show(
                    ui,
                    Id::unique(("object-table", active)),
                    view,
                    &source,
                    style,
                    &|line| marks.contains(line),
                )
            })
            .inner
        }
        (None, _) => {
            ui.scope_builder(egui::UiBuilder::new().max_rect(rest), |ui| {
                ui.centered_and_justified(|ui| ui.label(waiting));
            });
            table_view::TableResponse::default()
        }
    };
    if let Some(row) = response.cursor_moved
        && let Some(line) = table.line_of_row(&snapshot, row)
    {
        tab.main.cursor = Some(line);
        tab.main.viewport.center_on(line);
        table.synced_line = Some(line);
    }
    if response.activated {
        table.detail = !table.detail;
    }
    if let Some(key) = response.sort {
        table.set_sort(key);
    }
    if let Some(f) = response.filter_value {
        table.filter_to(f);
    }
    if let Some(column) = response.stats {
        table.show_stats(column);
    }
    table.stats_window(ui.ctx());
    if let Some(text) = response.copy {
        ui.ctx().copy_text(text);
    }
    if let Some(line) = response.toggle_mark {
        tab.toggle_mark(line);
    }
    if let Some(forward) = response.goto_mark {
        tab.goto_mark(forward);
    }
    if matches!(action, Some(object_table_ui::ToolbarAction::ShowText)) {
        tab.show_as_text();
    }
}
