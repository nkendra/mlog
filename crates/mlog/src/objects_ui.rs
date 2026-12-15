//! XML objects in the GUI: building the index, the breadcrumb bar (the path of the object at
//! the cursor, and a reference on the current line), and the Find Objects window.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use eframe::egui::{self, Id, Key, RichText, Ui};
use mlog_core::document::{Notifier, Snapshot};
use mlog_core::highlight::{Highlighters, Rule};
use mlog_core::objects::{IndexJob, ObjectIndex, PathQuery, Rules};
use mlog_core::pack::Pack;

use crate::format;

/// Most search results kept (the count goes on).
const MAX_HITS: usize = 1_000_000;

/// A tab's objects: the pack's rules, the index, and what the bars show.
#[derive(Default)]
pub struct ObjectsState {
    pub pack: Option<Arc<Pack>>,
    cache_dir: PathBuf,
    /// The app's highlighters followed by the pack's, and the app rules they were built from.
    highlighters: Option<(Vec<Rule>, Arc<Highlighters>)>,
    /// The file starts like XML.
    pub xml_like: bool,
    /// The rules to index with, once indexing is wanted.
    rules: Option<Rules>,
    /// Indexing with generic rules was asked for; they're chosen from the file's start.
    generic: bool,
    job: Option<IndexJob>,
    pub index: Option<Arc<ObjectIndex>>,
    pub error: Option<String>,
    crumbs: Option<Crumbs>,
    reference: Option<RefCheck>,
    pub find: FindObjects,
    pub checks: crate::checks_ui::ChecksView,
}

/// The breadcrumb for one line.
struct Crumbs {
    line: u64,
    /// The innermost object at the line.
    object: Option<u32>,
    parts: Vec<(String, u64)>,
    /// A path on the line, in an element the pack says holds references.
    reference: Option<String>,
}

/// Looking up the target of the reference on the cursor line, in the background.
struct RefCheck {
    path: String,
    search: ObjectSearch,
    /// Tried as an exact path; next, as the end of a path.
    exact: bool,
}

/// What became of a reference check.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RefStatus {
    Checking,
    /// The target starts at this offset.
    Found(u64),
    Missing,
}

impl ObjectsState {
    /// Sets up objects for a file whose first bytes are `sample`. A pack with XML rules
    /// means the index is built as soon as the lines are indexed.
    pub fn new(pack: Option<Arc<Pack>>, sample: &[u8], cache_dir: PathBuf) -> ObjectsState {
        let xml_like = looks_like_xml(sample);
        let rules = pack.as_ref().and_then(|p| p.xml.as_ref()).map(Rules::new);
        ObjectsState {
            pack,
            cache_dir,
            xml_like,
            rules,
            ..ObjectsState::default()
        }
    }

    /// The pack's highlighters after the app's (so the user's own rules win), if the pack
    /// has any.
    pub fn highlighters(&mut self, app_rules: &[Rule]) -> Option<Arc<Highlighters>> {
        let pack = self.pack.as_ref().filter(|p| !p.highlighters.is_empty())?;
        if self
            .highlighters
            .as_ref()
            .is_none_or(|(r, _)| r != app_rules)
        {
            let mut rules = app_rules.to_vec();
            rules.extend(pack.highlighters.iter().cloned());
            let compiled = Arc::new(Highlighters::new(&rules));
            self.highlighters = Some((app_rules.to_vec(), compiled));
        }
        self.highlighters.as_ref().map(|(_, h)| h.clone())
    }

    /// The pack's name, for the bar.
    pub fn pack_title(&self) -> Option<String> {
        self.pack.as_ref().map(|p| p.title().to_string())
    }

    /// True if the bar is worth showing: there are or can be objects.
    pub fn relevant(&self) -> bool {
        self.rules.is_some() || self.xml_like
    }

    /// True if the file looks like XML and has no rules yet.
    pub fn can_index(&self) -> bool {
        self.xml_like && self.rules.is_none() && !self.generic
    }

    /// Index with generic rules (no pack).
    pub fn index_generic(&mut self) {
        self.generic = true;
        self.error = None;
    }

    /// Starts the build once the lines are indexed (both read the whole file; one at a time
    /// is faster on a disk), and collects the result.
    pub fn update(&mut self, path: &Path, lines_done: bool, notifier: &Notifier) {
        self.checks.update();
        if self.generic && self.rules.is_none() {
            // A small read of the file's start, once.
            let xml = mlog_core::objects::generic_rules_for(path).unwrap_or_default();
            self.rules = Some(Rules::new(&xml));
        }
        if let Some(job) = &self.job
            && let Some(result) = job.take()
        {
            self.job = None;
            match result {
                Ok(index) => self.index = Some(index),
                Err(err) => self.error = Some(format!("Objects not indexed: {err}")),
            }
        }
        if lines_done
            && self.job.is_none()
            && self.index.is_none()
            && self.error.is_none()
            && let Some(rules) = &self.rules
        {
            self.job = Some(IndexJob::start(
                self.cache_dir.clone(),
                path.to_path_buf(),
                rules.clone(),
                notifier.clone(),
            ));
        }
        if let Some(check) = &mut self.reference
            && check.search.done()
            && check.search.hit_count() == 0
            && check.exact
            && let Some(index) = &self.index
        {
            // Not an exact path: maybe it leaves out the top (such as a DN prefix the file
            // states once). Try it as the end of a path.
            let query = PathQuery::new(&check.path, index.rules.separator(), false, false);
            check.search = ObjectSearch::start(index.clone(), query, 1, true, notifier.clone());
            check.exact = false;
        }
    }

    /// The check of the reference on the cursor line, if there is one.
    pub fn reference_status(&self) -> Option<RefStatus> {
        let check = self.reference.as_ref()?;
        if !check.search.done() || (check.exact && check.search.hit_count() == 0) {
            return Some(RefStatus::Checking);
        }
        let found = check
            .search
            .hit(0)
            .and_then(|i| self.index.as_ref()?.get(i).ok());
        Some(found.map_or(RefStatus::Missing, |o| RefStatus::Found(o.start)))
    }

    /// The build's progress, 0 to 1, while building.
    pub fn progress(&self) -> Option<f64> {
        let job = self.job.as_ref()?;
        Some(job.bytes_done() as f64 / job.source_len.max(1) as f64)
    }

    /// The breadcrumb for a line, worked out when the line changes. A reference on the line
    /// is looked up at once, so the bar can say whether its target exists.
    fn crumbs_for(
        &mut self,
        snapshot: &Snapshot,
        line: u64,
        text: &str,
        notifier: &Notifier,
    ) -> Option<&Crumbs> {
        let index = self.index.clone()?;
        if self.crumbs.as_ref().is_none_or(|c| c.line != line) {
            let start = snapshot.line_start(line).ok().flatten()?;
            let indent = text.len() - text.trim_start().len();
            let offset = start + indent as u64;
            let mut parts = Vec::new();
            let object = index.at_offset(offset).ok().flatten();
            if let Some(object) = &object
                && let Ok(chain) = index.ancestry(object.index)
            {
                for o in chain {
                    parts.push((index.component(&o).unwrap_or_default(), o.start));
                }
            }
            let reference = reference_on(text, &index.rules);
            if self.reference.as_ref().map(|c| &c.path) != reference.as_ref() {
                self.reference = reference.clone().map(|path| RefCheck {
                    search: ObjectSearch::start(
                        index.clone(),
                        PathQuery::exact(&path, index.rules.separator()),
                        1,
                        true,
                        notifier.clone(),
                    ),
                    path,
                    exact: true,
                });
            }
            self.crumbs = Some(Crumbs {
                line,
                object: object.map(|o| o.index),
                parts,
                reference,
            });
        }
        self.crumbs.as_ref()
    }
}

/// If `line` is `<name>text</name>` and the rules say `name` holds references, the text.
fn reference_on(line: &str, rules: &Rules) -> Option<String> {
    let t = line.trim();
    let rest = t.strip_prefix('<')?;
    let name_end = rest.find(['>', ' ', '/'])?;
    let name = &rest[..name_end];
    let local = name.rsplit(':').next().unwrap_or(name);
    if !rules.is_reference(local) {
        return None;
    }
    let body = &rest[rest.find('>')? + 1..];
    let value = body[..body.find("</")?].trim();
    (!value.is_empty()).then(|| {
        String::from_utf8_lossy(&mlog_core::objects::unescape(value.as_bytes())).into_owned()
    })
}

/// True if `sample` starts (after a byte order mark and white space) with an XML declaration,
/// comment or element. Not `<34>`, as in a raw syslog line: XML names don't start with digits.
fn looks_like_xml(sample: &[u8]) -> bool {
    let sample = sample.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(sample);
    let Some(start) = sample.iter().position(|b| !b.is_ascii_whitespace()) else {
        return false;
    };
    match &sample[start..] {
        [b'<', next, ..] => {
            next.is_ascii_alphabetic() || matches!(next, b'_' | b':' | b'?' | b'!') || *next >= 0x80
        }
        _ => false,
    }
}

/// How many parts to leave out at the left so the rest fit in `room` characters, with "…"
/// and a separator in front when any are left out. Returns (left out, characters used).
fn fit_from_right(parts: &[(String, u64)], separator: usize, room: f32) -> (usize, usize) {
    let width = |p: &(String, u64)| p.0.chars().count();
    let total: usize =
        parts.iter().map(width).sum::<usize>() + separator * parts.len().saturating_sub(1);
    if total as f32 <= room || parts.len() <= 1 {
        return (0, total);
    }
    // Keep parts from the right while they fit after "…" and a separator; keep at least one.
    let mut used = 1 + separator;
    let mut kept = 0;
    for (k, part) in parts.iter().rev().enumerate() {
        let need = width(part) + if k > 0 { separator } else { 0 };
        if kept > 0 && (used + need) as f32 > room {
            break;
        }
        used += need;
        kept += 1;
    }
    (parts.len() - kept, used)
}

/// `text` if it has at most `room` characters, else "…" and its last `room - 1`.
fn keep_end(text: &str, room: usize) -> std::borrow::Cow<'_, str> {
    let n = text.chars().count();
    if n <= room {
        return text.into();
    }
    let skip = n - room.saturating_sub(1);
    let start = text.char_indices().nth(skip).map_or(text.len(), |(i, _)| i);
    format!("…{}", &text[start..]).into()
}

/// What the breadcrumb bar asks for.
pub enum BarAction {
    /// Go to the object starting at this offset.
    Jump(u64),
    /// Search the file for references to an object: a regex, and the object's path.
    FindReferences {
        regex: String,
        path: String,
    },
    Message(String),
    OpenFind,
}

/// The bar above the main view.
pub fn breadcrumb_bar(
    ui: &mut Ui,
    state: &mut ObjectsState,
    snapshot: &Snapshot,
    line: Option<(u64, String)>,
    notifier: &Notifier,
) -> Option<BarAction> {
    let mut action = None;
    // The breadcrumb for the line, before laying out, so the right side knows the object.
    let object = match &line {
        Some((line, text)) => state
            .crumbs_for(snapshot, *line, text, notifier)
            .and_then(|c| c.object),
        None => None,
    };
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 2.0;
        // Right: what the index is doing, and Find.
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if let Some(index) = &state.index {
                if ui
                    .small_button("Find Objects…")
                    .on_hover_text("Find objects by path (Cmd+Shift+F)")
                    .clicked()
                {
                    action = Some(BarAction::OpenFind);
                }
                if let Some(i) = object
                    && ui
                        .small_button("Find References")
                        .on_hover_text("Search the file for this object's path")
                        .clicked()
                {
                    action = Some(match (index.reference_regex(i), index.path(i)) {
                        (Ok(regex), Ok(path)) => BarAction::FindReferences { regex, path },
                        (Err(e), _) | (_, Err(e)) => {
                            BarAction::Message(format!("Can't read the object index: {e}"))
                        }
                    });
                }
                let rules = state
                    .pack_title()
                    .map(|t| format!("Objects found with the rules of the {t} pack"))
                    .unwrap_or_else(|| "Objects found with generic rules".into());
                ui.label(
                    RichText::new(format!("{} objects", format::count(u64::from(index.len()))))
                        .weak()
                        .small(),
                )
                .on_hover_text(rules);
            } else if let Some(p) = state.progress() {
                ui.add(
                    egui::ProgressBar::new(p as f32)
                        .desired_width(90.0)
                        .show_percentage(),
                );
                ui.label(RichText::new("Indexing objects").weak().small());
            } else if let Some(err) = &state.error {
                ui.label(
                    RichText::new(err)
                        .color(ui.visuals().error_fg_color)
                        .small(),
                );
            } else if state.rules.is_some() {
                ui.label(
                    RichText::new("Objects: waiting for the lines")
                        .weak()
                        .small(),
                );
            } else if state.xml_like
                && ui
                    .small_button("Index objects")
                    .on_hover_text("Find the objects in this XML file, to show their paths")
                    .clicked()
            {
                state.index_generic();
            }
            // Left: the path at the cursor, each part a link to its object.
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                if line.is_none() {
                    return;
                }
                let separator = state
                    .index
                    .as_ref()
                    .map(|i| i.rules.separator().to_string())
                    .unwrap_or_default();
                let status = state.reference_status();
                let Some(crumbs) = &state.crumbs else {
                    return;
                };
                let reference = crumbs.reference.clone();
                let parts = crumbs.parts.clone();
                let font = egui::TextStyle::Monospace.resolve(ui.style());
                let char_width = ui.fonts_mut(|f| f.glyph_width(&font, '0'));
                // Room for the path: leave space for the reference button.
                let room = ui.available_width() - if reference.is_some() { 200.0 } else { 0.0 };
                let (skip, _) =
                    fit_from_right(&parts, separator.chars().count(), room / char_width);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    if parts.is_empty() {
                        ui.label(RichText::new("(not in an object)").weak().small());
                    }
                    if skip > 0 {
                        let full: Vec<&str> = parts.iter().map(|(t, _)| t.as_str()).collect();
                        let more = ui
                            .link(RichText::new("…").monospace())
                            .on_hover_text(full.join(&separator));
                        if more.clicked() {
                            // Go to the innermost hidden part.
                            action = Some(BarAction::Jump(parts[skip - 1].1));
                        }
                        ui.label(RichText::new(&separator).weak().monospace());
                    }
                    for (i, (text, start)) in parts.iter().enumerate().skip(skip) {
                        if i > skip {
                            ui.label(RichText::new(&separator).weak().monospace());
                        }
                        let link = ui
                            .link(RichText::new(text).monospace())
                            .on_hover_text("Go to this object");
                        if link.clicked() {
                            action = Some(BarAction::Jump(*start));
                        }
                    }
                    if let Some(path) = reference {
                        ui.add_space(16.0);
                        match status {
                            Some(RefStatus::Found(offset)) => {
                                if ui
                                    .add(egui::Button::new("Go to reference").small())
                                    .on_hover_text(&path)
                                    .clicked()
                                {
                                    action = Some(BarAction::Jump(offset));
                                }
                            }
                            Some(RefStatus::Missing) => {
                                ui.label(
                                    RichText::new("Reference target missing")
                                        .color(ui.visuals().error_fg_color)
                                        .small(),
                                )
                                .on_hover_text(format!("No object has the path {path}"));
                            }
                            _ => {
                                ui.label(RichText::new("Checking reference…").weak().small());
                            }
                        }
                    }
                });
            });
        });
    });
    action
}

/// A path search running in the background.
pub struct ObjectSearch {
    hits: Arc<Mutex<Vec<u32>>>,
    total: Arc<AtomicU64>,
    looked: Arc<AtomicU64>,
    done: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
    of: u32,
}

impl ObjectSearch {
    /// Searches in the background, keeping the first `keep` hits. With `stop_when_full` it
    /// stops there; otherwise it goes on counting.
    pub fn start(
        index: Arc<ObjectIndex>,
        query: PathQuery,
        keep: usize,
        stop_when_full: bool,
        notifier: Notifier,
    ) -> Self {
        let search = ObjectSearch {
            hits: Arc::default(),
            total: Arc::default(),
            looked: Arc::default(),
            done: Arc::default(),
            cancel: Arc::default(),
            of: index.len(),
        };
        let (hits, total, looked, done, cancel) = (
            search.hits.clone(),
            search.total.clone(),
            search.looked.clone(),
            search.done.clone(),
            search.cancel.clone(),
        );
        std::thread::spawn(move || {
            let mut batch = Vec::new();
            let mut last_flush = std::time::Instant::now();
            let _ = index.search(&query, &cancel, &looked, |i| {
                let n = total.fetch_add(1, Ordering::Relaxed) as usize + 1;
                if n <= keep {
                    batch.push(i);
                }
                if last_flush.elapsed().as_millis() > 100 {
                    hits.lock().unwrap().append(&mut batch);
                    last_flush = std::time::Instant::now();
                    notifier();
                }
                !(stop_when_full && n >= keep)
            });
            hits.lock().unwrap().append(&mut batch);
            done.store(true, Ordering::Relaxed);
            notifier();
        });
        search
    }

    #[cfg(test)]
    pub fn hits(&self) -> Vec<u32> {
        self.hits.lock().unwrap().clone()
    }

    pub fn hit_count(&self) -> usize {
        self.hits.lock().unwrap().len()
    }

    pub fn hit(&self, i: usize) -> Option<u32> {
        self.hits.lock().unwrap().get(i).copied()
    }

    pub fn done(&self) -> bool {
        self.done.load(Ordering::Relaxed)
    }

    pub fn total(&self) -> u64 {
        self.total.load(Ordering::Relaxed)
    }

    pub fn fraction(&self) -> f64 {
        self.looked.load(Ordering::Relaxed) as f64 / f64::from(self.of.max(1))
    }
}

impl Drop for ObjectSearch {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// The Find Objects window.
#[derive(Default)]
pub struct FindObjects {
    pub open: bool,
    pub text: String,
    pub anchored: bool,
    pub ignore_case: bool,
    pub focus: bool,
    search: Option<ObjectSearch>,
    /// Paths of listed objects, worked out as they are shown.
    paths: HashMap<u32, String>,
}

impl FindObjects {
    pub fn run(&mut self, index: &Arc<ObjectIndex>, notifier: &Notifier) {
        let query = PathQuery::new(
            &self.text,
            index.rules.separator(),
            self.anchored,
            self.ignore_case,
        );
        self.paths.clear();
        self.search = (!query.is_empty())
            .then(|| ObjectSearch::start(index.clone(), query, MAX_HITS, false, notifier.clone()));
    }

    #[cfg(test)]
    pub fn results(&self) -> Option<(Vec<u32>, bool)> {
        self.search.as_ref().map(|s| (s.hits(), s.done()))
    }
}

/// Shows the Find Objects window. Returns the start offset of an object the user picked.
pub fn find_window(
    ctx: &egui::Context,
    title: &str,
    state: &mut ObjectsState,
    notifier: &Notifier,
) -> Option<u64> {
    let index = state.index.clone()?;
    let find = &mut state.find;
    if !find.open {
        return None;
    }
    let mut picked = None;
    let mut open = find.open;
    egui::Window::new(format!("Find Objects: {title}"))
        .id(Id::unique("find-objects"))
        .open(&mut open)
        .default_size([720.0, 420.0])
        .show(ctx, |ui| {
            ui.horizontal(|ui| {
                let field = ui.add(
                    egui::TextEdit::singleline(&mut find.text)
                        .id(Id::unique("find-objects-field"))
                        .desired_width((ui.available_width() - 260.0).max(160.0))
                        .font(egui::TextStyle::Monospace)
                        .hint_text("path pattern, such as Cell=*  or  Site=S1,**,Carrier=?"),
                );
                if find.focus {
                    field.request_focus();
                    find.focus = false;
                }
                let enter = field.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                ui.toggle_value(&mut find.anchored, "From top")
                    .on_hover_text("Match from the top of the path, not just its end");
                ui.toggle_value(&mut find.ignore_case, "Aa")
                    .on_hover_text("Ignore case");
                if ui.button("Find").clicked() || enter {
                    find.run(&index, notifier);
                    find.focus = enter;
                }
            });
            ui.label(
                RichText::new(
                    "* and ? match within a part; a part that is just ** matches any number of \
                     parts. Without From top, the pattern matches the end of a path.",
                )
                .weak()
                .small(),
            );
            ui.separator();
            let Some(search) = &find.search else {
                ui.label(RichText::new("Type a pattern and press Enter.").weak());
                return;
            };
            let total = search.total();
            let shown = search.hit_count();
            let mut status = if total == 1 {
                "1 object".to_string()
            } else {
                format!("{} objects", format::count(total))
            };
            if !search.done() {
                status.push_str(&format!(", searching {:.0}%", search.fraction() * 100.0));
            } else if (shown as u64) < total {
                status.push_str(&format!(" (first {} listed)", format::count(shown as u64)));
            }
            ui.label(status);
            let row_height = ui.text_style_height(&egui::TextStyle::Monospace) + 4.0;
            let font = egui::TextStyle::Monospace.resolve(ui.style());
            let room = ((ui.available_width() - 24.0) / ui.fonts_mut(|f| f.glyph_width(&font, '0')))
                .max(10.0) as usize;
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show_rows(ui, row_height, shown, |ui, rows| {
                    for row in rows {
                        let Some(i) = search.hit(row) else { break };
                        let path = find
                            .paths
                            .entry(i)
                            .or_insert_with(|| index.path(i).unwrap_or_else(|e| e.to_string()));
                        // Long paths lose their start, not the end that matched.
                        let shown = keep_end(path, room);
                        let button = ui.add(egui::Button::selectable(
                            false,
                            RichText::new(shown.as_ref()).monospace(),
                        ));
                        let button = if shown.len() < path.len() {
                            button.on_hover_text(path.as_str())
                        } else {
                            button
                        };
                        if button.clicked()
                            && let Ok(o) = index.get(i)
                        {
                            picked = Some(o.start);
                        }
                    }
                });
        });
    find.open = open;
    picked
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlog_core::pack::{ReferenceRule, XmlRules};

    #[test]
    fn long_paths_lose_parts_on_the_left() {
        let parts: Vec<(String, u64)> = ["A=1", "Bb=2", "Ccc=3", "Dddd=4"]
            .iter()
            .map(|p| (p.to_string(), 0))
            .collect();
        // All of it: 3 + 4 + 5 + 6 + 3 separators.
        assert_eq!(fit_from_right(&parts, 1, 21.0), (0, 21));
        // "…,Ccc=3,Dddd=4" is 14.
        assert_eq!(fit_from_right(&parts, 1, 15.0), (2, 14));
        // The last part always shows.
        assert_eq!(fit_from_right(&parts, 1, 3.0), (3, 8));
        assert_eq!(fit_from_right(&[], 1, 3.0), (0, 0));
    }

    #[test]
    fn xml_is_recognised() {
        assert!(looks_like_xml(b"<?xml version=\"1.0\"?>\n<a/>"));
        assert!(looks_like_xml(b"\xEF\xBB\xBF\n  <inventory>"));
        assert!(looks_like_xml(b"<!-- note -->"));
        assert!(!looks_like_xml(b"<34>Oct 11 22:14:15 host app: started"));
        assert!(!looks_like_xml(b"2026-01-01 INFO <tag>"));
        assert!(!looks_like_xml(b"   "));
    }

    #[test]
    fn long_results_keep_their_end() {
        assert_eq!(keep_end("A=1,B=2", 7), "A=1,B=2");
        assert_eq!(keep_end("A=1,B=2", 4), "…B=2");
        assert_eq!(keep_end("Å=1,B=2", 6), "…1,B=2");
    }

    #[test]
    fn references_on_a_line() {
        let xml = XmlRules {
            references: vec![ReferenceRule {
                elements: vec!["*Ref".into()],
            }],
            ..XmlRules::default()
        };
        let rules = Rules::new(&xml);
        assert_eq!(
            reference_on("   <nr:carrierRef>A=1,B=2</nr:carrierRef>", &rules).as_deref(),
            Some("A=1,B=2")
        );
        assert_eq!(
            reference_on("<carrierRef>A=1&amp;x</carrierRef>", &rules).as_deref(),
            Some("A=1&x")
        );
        assert_eq!(reference_on("<other>A=1</other>", &rules), None);
        assert_eq!(reference_on("<carrierRef></carrierRef>", &rules), None);
        assert_eq!(reference_on("<carrierRef>", &rules), None);
    }
}
