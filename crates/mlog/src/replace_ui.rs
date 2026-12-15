//! Find and Replace: a window per tab that previews a replacement or redaction over the whole
//! file, then writes a new file (or, after confirming, the file itself), with
//! `mlog_core::transform`.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use eframe::egui::{self, RichText, Ui};
use mlog_core::document::{Notifier, Snapshot};
use mlog_core::redact::RedactSettings;
use mlog_core::search::{Mode, Query};
use mlog_core::table::{Dialect, Records};
use mlog_core::transform::{self, Change, Column, Rule, Spec, Summary, Transform};

use crate::format;
use crate::table_ui::Job;

/// Changes listed in the preview.
const PREVIEW: usize = 200;

/// Rules a window can hold.
const MAX_RULES: usize = 20;

/// The window's state, kept per tab.
pub struct ReplaceWindow {
    pub open: bool,
    /// Applied to each line in turn, like `sed -e … -e …`; rows with nothing to find are
    /// skipped. Never empty.
    pub rules: Vec<RuleRow>,
    pub redact: RedactSettings,
    /// In a table, the one column to change.
    pub column: Option<usize>,
    pub output: String,
    pub in_place: bool,
    confirming: bool,
    error: Option<String>,
    running: Option<Running>,
    /// The last run's result: what it found, where it wrote, how long it took.
    done: Option<Done>,
    /// Changes of the last run, first ones first.
    preview: Arc<Mutex<Vec<Change>>>,
}

struct Running {
    job: Job<Summary>,
    output: Option<PathBuf>,
}

struct Done {
    summary: Summary,
    output: Option<PathBuf>,
    took: Duration,
}

/// One find-and-replace rule, as typed.
#[derive(Clone)]
pub struct RuleRow {
    pub find: String,
    pub replacement: String,
    pub mode: Mode,
    pub ignore_case: bool,
}

impl Default for RuleRow {
    fn default() -> Self {
        RuleRow {
            find: String::new(),
            replacement: String::new(),
            mode: Mode::Regex,
            ignore_case: false,
        }
    }
}

/// What the window asks the app to do.
pub enum ReplaceAction {
    /// Open the file written.
    Open(PathBuf),
}

/// What the window needs from its tab.
pub struct Target<'a> {
    pub path: &'a Path,
    pub snapshot: Arc<Snapshot>,
    pub indexing: bool,
    pub following: bool,
    /// The file's table, when it is shown as one: dialect, records, column names.
    pub table: Option<(Dialect, Arc<Records>, &'a [String])>,
}

impl Default for ReplaceWindow {
    fn default() -> Self {
        ReplaceWindow {
            open: false,
            rules: vec![RuleRow::default()],
            redact: RedactSettings::none(),
            column: None,
            output: String::new(),
            in_place: false,
            confirming: false,
            error: None,
            running: None,
            done: None,
            preview: Arc::default(),
        }
    }
}

impl ReplaceWindow {
    /// Opens the window, starting from the search bar's pattern when nothing is typed yet.
    pub fn show_for(&mut self, path: &Path, search: &Query) {
        self.open = true;
        let only = self.rules.len() == 1;
        let first = &mut self.rules[0];
        if only && first.find.is_empty() && !search.pattern.is_empty() {
            first.find = search.pattern.clone();
            first.mode = search.mode;
            first.ignore_case = search.ignore_case;
        }
        if self.output.is_empty() {
            self.output = transform::default_output(path).display().to_string();
        }
    }

    #[cfg(test)]
    pub fn busy(&self) -> bool {
        self.running.is_some()
    }

    /// Takes a finished run's result.
    pub fn update(&mut self) {
        let Some(r) = self.running.as_ref().and_then(|r| r.job.take()) else {
            return;
        };
        let running = self.running.take().unwrap();
        match r {
            Ok(summary) => {
                self.done = Some(Done {
                    summary,
                    output: running.output,
                    took: running.job.started.elapsed(),
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => self.error = Some(format!("Can't finish: {e}")),
        }
    }

    fn spec(&self, target: &Target) -> Result<Spec, String> {
        let several = self.rules.iter().filter(|r| !r.find.is_empty()).count() > 1;
        let mut rules = Vec::new();
        for (i, r) in self.rules.iter().enumerate() {
            if r.find.is_empty() {
                continue;
            }
            let rule = Rule {
                query: Query {
                    pattern: r.find.clone(),
                    mode: r.mode,
                    ignore_case: r.ignore_case,
                    invert: false,
                },
                replacement: r.replacement.clone(),
            };
            // Each rule on its own first, so an error names its rule.
            if several {
                Transform::new(Spec {
                    rules: vec![rule.clone()],
                    ..Spec::default()
                })
                .map_err(|e| format!("Rule {}: {e}", i + 1))?;
            }
            rules.push(rule);
        }
        let r = &self.redact;
        let redact = (r.ip || r.email || r.mac || r.tokens).then(|| r.clone());
        let column = match (self.column, &target.table) {
            (Some(index), Some((dialect, records, _))) => Some(Column {
                dialect: *dialect,
                records: records.clone(),
                index,
            }),
            _ => None,
        };
        Ok(Spec {
            rules,
            redact,
            column,
        })
    }

    /// Starts a run: a preview that only counts (`output` None), or the real thing.
    fn start(&mut self, target: &Target, output: Option<PathBuf>, notifier: &Notifier) {
        self.error = None;
        self.done = None;
        self.confirming = false;
        let t = match self.spec(target).and_then(Transform::new) {
            Ok(t) => t,
            Err(e) => {
                self.error = Some(e);
                return;
            }
        };
        let preview = Arc::new(Mutex::new(Vec::new()));
        self.preview = preview.clone();
        let snapshot = target.snapshot.clone();
        let out = output.clone();
        let job = Job::start(notifier, move |progress, cancel| {
            t.run(
                &snapshot,
                out.as_deref(),
                PREVIEW,
                progress,
                &preview,
                cancel,
            )
        });
        self.running = Some(Running { job, output });
    }
}

/// Draws the window for the active tab.
pub fn window(
    ctx: &egui::Context,
    title: &str,
    w: &mut ReplaceWindow,
    target: &Target,
    notifier: &Notifier,
) -> Option<ReplaceAction> {
    if !w.open {
        return None;
    }
    let mut open = w.open;
    let mut action = None;
    egui::Window::new(format!("Find and Replace — {title}"))
        .id(egui::Id::unique("replace-window"))
        .open(&mut open)
        .default_width(760.0)
        .default_height(520.0)
        .resizable(true)
        .show(ctx, |ui| action = contents(ui, w, target, notifier));
    w.open = open;
    if !open {
        // Closing the window stops a run.
        w.running = None;
    }
    action
}

fn contents(
    ui: &mut Ui,
    w: &mut ReplaceWindow,
    target: &Target,
    notifier: &Notifier,
) -> Option<ReplaceAction> {
    let mut action = None;
    let busy = w.running.is_some();
    rule_rows(ui, w);
    egui::Grid::new("replace-form")
        .num_columns(2)
        .spacing([8.0, 6.0])
        .show(ui, |ui| {
            ui.label("Redact");
            ui.horizontal(|ui| {
                ui.checkbox(&mut w.redact.ip, "IP addresses");
                ui.checkbox(&mut w.redact.email, "Emails");
                ui.checkbox(&mut w.redact.mac, "MAC addresses");
                ui.checkbox(&mut w.redact.tokens, "Tokens")
                    .on_hover_text("32 or more hex or base64 characters, with letters and digits");
            })
            .response
            .on_hover_text(
                "Each value becomes a pseudonym such as <ip-1>, numbered in file order: the \
                 same value gets the same pseudonym everywhere",
            );
            ui.end_row();
            if let Some((_, _, names)) = &target.table {
                ui.label("Column");
                let current = w
                    .column
                    .and_then(|c| names.get(c))
                    .map_or("Every column", String::as_str);
                egui::ComboBox::from_id_salt("replace-column")
                    .selected_text(current)
                    .width(220.0)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut w.column, None, "Every column");
                        for (i, name) in names.iter().enumerate() {
                            ui.selectable_value(&mut w.column, Some(i), name);
                        }
                    })
                    .response
                    .on_hover_text("Change only this column's fields; quotes are added if needed");
                ui.end_row();
            }
        });
    if target.table.is_none() {
        w.column = None;
    }
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        let ready = !target.indexing && !busy;
        if ui
            .add_enabled(ready, egui::Button::new("Preview"))
            .on_hover_text("Find every change without writing anything")
            .clicked()
        {
            w.start(target, None, notifier);
        }
        if let Some(r) = &w.running {
            ui.add(
                egui::ProgressBar::new(r.job.fraction())
                    .desired_width(200.0)
                    .show_percentage(),
            );
            if ui.button("Cancel").clicked() {
                w.running = None;
            }
        } else if target.indexing {
            ui.label(RichText::new("Waiting for the file to be indexed…").weak());
        }
    });
    if let Some(e) = &w.error {
        ui.colored_label(ui.visuals().error_fg_color, e);
    }
    summary_line(ui, w);
    preview_list(ui, w);
    ui.separator();
    output_row(ui, w, target, notifier, &mut action);
    action
}

/// The rules, one row each: find, mode, case, replacement; with buttons to add, move and
/// remove rows.
fn rule_rows(ui: &mut Ui, w: &mut ReplaceWindow) {
    let several = w.rules.len() > 1;
    // The two text fields share what the labels, mode, case and buttons leave.
    let field =
        ((ui.available_width() - if several { 330.0 } else { 260.0 }) / 2.0).clamp(140.0, 420.0);
    let mut remove = None;
    let mut raise = None;
    egui::Grid::new("replace-rules")
        .num_columns(if several { 4 } else { 3 })
        .spacing([6.0, 6.0])
        .show(ui, |ui| {
            for (i, r) in w.rules.iter_mut().enumerate() {
                let n = i + 1;
                ui.label(if several {
                    format!("Find {n}")
                } else {
                    "Find".to_string()
                });
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut r.find)
                            .id_salt(("replace-find", i))
                            .hint_text(if i == 0 {
                                "A pattern; leave empty to only redact"
                            } else {
                                "A pattern"
                            })
                            .desired_width(field)
                            .font(egui::TextStyle::Monospace),
                    );
                    egui::ComboBox::from_id_salt(("replace-mode", i))
                        .selected_text(r.mode.name())
                        .width(80.0)
                        .show_ui(ui, |ui| {
                            for mode in [Mode::Regex, Mode::Fixed, Mode::Wildcard] {
                                ui.selectable_value(&mut r.mode, mode, mode.name());
                            }
                        });
                    ui.toggle_value(&mut r.ignore_case, "Aa")
                        .on_hover_text("Ignore case");
                });
                ui.add(
                    egui::TextEdit::singleline(&mut r.replacement)
                        .id_salt(("replace-with", i))
                        .hint_text(if r.mode == Mode::Regex {
                            "Replace with; $1 or ${name} for a group"
                        } else {
                            "Replace with, as it is"
                        })
                        .desired_width(field)
                        .font(egui::TextStyle::Monospace),
                )
                .on_hover_text(if r.mode == Mode::Regex {
                    "$1 or ${name} for a group, $$ for a dollar sign"
                } else {
                    "Put in as it is"
                });
                if several {
                    ui.horizontal(|ui| {
                        // Labelled for screen readers (and tests) by what they do.
                        let up = ui
                            .add_enabled(i > 0, egui::Button::new("Up").small())
                            .on_hover_text("Apply this rule before the one above");
                        up.widget_info(|| {
                            egui::WidgetInfo::labeled(
                                egui::Role::Button,
                                i > 0,
                                format!("Move rule {n} up"),
                            )
                        });
                        if up.clicked() {
                            raise = Some(i);
                        }
                        let x = ui
                            .small_button("×")
                            .on_hover_text(format!("Remove rule {n}"));
                        x.widget_info(|| {
                            egui::WidgetInfo::labeled(
                                egui::Role::Button,
                                true,
                                format!("Remove rule {n}"),
                            )
                        });
                        if x.clicked() {
                            remove = Some(i);
                        }
                    });
                }
                ui.end_row();
            }
        });
    if let Some(i) = raise {
        w.rules.swap(i - 1, i);
    }
    if let Some(i) = remove {
        w.rules.remove(i);
    }
    ui.horizontal(|ui| {
        if ui
            .add_enabled(w.rules.len() < MAX_RULES, egui::Button::new("Add Rule"))
            .on_hover_text("Another find and replace, applied after the ones above")
            .clicked()
        {
            w.rules.push(RuleRow::default());
        }
        if several {
            ui.label(
                RichText::new("Each line goes through the rules in order: a rule sees the text the ones above made.")
                    .weak()
                    .small(),
            );
        }
    });
    ui.add_space(2.0);
}

fn summary_line(ui: &mut Ui, w: &ReplaceWindow) {
    let Some(done) = &w.done else {
        if w.running.is_some() {
            let n = w.preview.lock().unwrap().len();
            ui.label(format!("{} changes found so far…", format::count(n as u64)));
        }
        return;
    };
    let s = &done.summary;
    let mut text = format!(
        "{} of {} lines change: {} replacements",
        format::count(s.changed),
        format::count(s.lines + 1),
        format::count(s.replacements)
    );
    if s.redacted > 0 {
        text.push_str(&format!(
            ", {} values redacted ({} different)",
            format::count(s.redacted),
            format::count(s.distinct)
        ));
    }
    text.push_str(&format!(". {:.1} s", done.took.as_secs_f64()));
    ui.label(RichText::new(text).strong());
    if let Some(output) = &done.output {
        ui.label(format!(
            "Wrote {} ({}).",
            output.display(),
            format::bytes(s.bytes_out)
        ));
    }
}

fn preview_list(ui: &mut Ui, w: &ReplaceWindow) {
    let changes = w.preview.lock().unwrap();
    if changes.is_empty() {
        if w.done.as_ref().is_some_and(|d| d.summary.changed == 0) {
            ui.label(RichText::new("Nothing to change.").weak());
        }
        return;
    }
    let removed = ui.visuals().error_fg_color;
    let added = egui::Color32::from_rgb(110, 190, 120);
    let font = egui::TextStyle::Monospace.resolve(ui.style());
    let plain = ui.visuals().text_color();
    let weak = ui.visuals().weak_text_color();
    egui::ScrollArea::both()
        .max_height(ui.available_height() - 70.0)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            egui::Grid::new("replace-preview")
                .num_columns(2)
                .spacing([10.0, 1.0])
                .show(ui, |ui| {
                    for c in changes.iter() {
                        let (before, after) = differing(&c.before, &c.after);
                        ui.label(
                            RichText::new(format::count(c.line + 1))
                                .font(font.clone())
                                .color(weak),
                        );
                        ui.label(marked(&c.before, before, "- ", removed, plain, &font));
                        ui.end_row();
                        ui.label("");
                        ui.label(marked(&c.after, after, "+ ", added, plain, &font));
                        ui.end_row();
                    }
                });
        });
    if changes.len() >= PREVIEW {
        ui.label(
            RichText::new(format!("The first {PREVIEW} changes."))
                .weak()
                .small(),
        );
    }
}

fn output_row(
    ui: &mut Ui,
    w: &mut ReplaceWindow,
    target: &Target,
    notifier: &Notifier,
    action: &mut Option<ReplaceAction>,
) {
    let busy = w.running.is_some();
    ui.horizontal(|ui| {
        ui.label("Write to");
        ui.add_enabled(
            !w.in_place,
            egui::TextEdit::singleline(&mut w.output).desired_width(440.0),
        );
        if ui
            .add_enabled(!w.in_place, egui::Button::new("Choose…"))
            .clicked()
        {
            let current = PathBuf::from(&w.output);
            let mut dialog = rfd::FileDialog::new().set_title("Write the changed file to");
            if let Some(dir) = current.parent() {
                dialog = dialog.set_directory(dir);
            }
            if let Some(name) = current.file_name() {
                dialog = dialog.set_file_name(name.to_string_lossy());
            }
            if let Some(path) = dialog.save_file() {
                w.output = path.display().to_string();
            }
        }
    });
    ui.horizontal(|ui| {
        ui.add_enabled(
            !target.following,
            egui::Checkbox::new(&mut w.in_place, "Change this file itself"),
        )
        .on_hover_text("Writes a new copy, then puts it in the file's place")
        .on_disabled_hover_text("Not while following the file");
        if target.following {
            w.in_place = false;
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let ready = !busy && !target.indexing;
            if w.confirming {
                if ui.button("Cancel").clicked() {
                    w.confirming = false;
                }
                if ui
                    .button(RichText::new("Replace in This File").color(ui.visuals().warn_fg_color))
                    .clicked()
                {
                    w.start(target, Some(target.path.to_path_buf()), notifier);
                }
                ui.label(format!(
                    "This rewrites {}.",
                    target
                        .path
                        .file_name()
                        .map(|n| n.to_string_lossy())
                        .unwrap_or_default()
                ));
            } else if w.in_place {
                if ui
                    .add_enabled(ready, egui::Button::new("Replace…"))
                    .clicked()
                {
                    w.confirming = true;
                }
            } else {
                let output = PathBuf::from(w.output.trim());
                let same =
                    std::fs::canonicalize(&output).ok() == std::fs::canonicalize(target.path).ok();
                let valid = !w.output.trim().is_empty() && !same;
                if ui
                    .add_enabled(ready && valid, egui::Button::new("Write"))
                    .on_hover_text("Write the changed file; the original stays as it is")
                    .on_disabled_hover_text(if same {
                        "That's this file: tick \"Change this file itself\" instead"
                    } else {
                        "Choose where to write"
                    })
                    .clicked()
                {
                    w.start(target, Some(output), notifier);
                }
                if let Some(path) = w.done.as_ref().and_then(|d| d.output.clone())
                    && path != target.path
                    && ui.button("Open").clicked()
                {
                    *action = Some(ReplaceAction::Open(path));
                }
            }
        });
    });
}

/// The parts of `before` and `after` that differ: what lies between their common start and
/// common end.
fn differing(before: &str, after: &str) -> (Range<usize>, Range<usize>) {
    let start = before
        .char_indices()
        .zip(after.chars())
        .find(|((_, a), b)| a != b)
        .map_or(before.len().min(after.len()), |((i, _), _)| i);
    let start = (0..=start)
        .rev()
        .find(|&i| before.is_char_boundary(i) && after.is_char_boundary(i))
        .unwrap_or(0);
    let common_end = before[start..]
        .chars()
        .rev()
        .zip(after[start..].chars().rev())
        .take_while(|(a, b)| a == b)
        .map(|(a, _)| a.len_utf8())
        .sum::<usize>();
    (
        start..before.len() - common_end,
        start..after.len() - common_end,
    )
}

/// `text` after `sign`, with `changed` in `color` on a faint background of it.
fn marked(
    text: &str,
    changed: Range<usize>,
    sign: &str,
    color: egui::Color32,
    plain: egui::Color32,
    font: &egui::FontId,
) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    let format = |color, background| egui::TextFormat {
        font_id: font.clone(),
        color,
        background,
        ..Default::default()
    };
    let none = egui::Color32::TRANSPARENT;
    job.append(sign, 0.0, format(color, none));
    job.append(&text[..changed.start], 0.0, format(plain, none));
    job.append(
        &text[changed.clone()],
        0.0,
        format(color, color.gamma_multiply(0.18)),
    );
    job.append(&text[changed.end..], 0.0, format(plain, none));
    job
}
