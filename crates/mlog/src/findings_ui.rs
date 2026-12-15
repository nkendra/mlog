//! The findings panel: what Claude (through `mlog mcp`) and pack plugins recorded about the file
//! in the active tab, read from the findings store, which another process may be writing.

use std::collections::HashSet;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

use eframe::egui::{self, Color32, RichText, Ui};
use mlog_core::findings::{Finding, Kind, Severity, Store};

use crate::format;

/// How often the store is checked for changes.
const POLL: Duration = Duration::from_secs(1);

/// One tab's findings.
#[derive(Default)]
pub struct FindingsView {
    /// Findings (not marks), oldest first.
    pub list: Vec<Finding>,
    modified: Option<SystemTime>,
    checked: Option<Instant>,
    /// Marks already added to the tab, by finding id.
    marks_seen: HashSet<u64>,
    /// Findings that arrived since the panel was last looked at.
    pub unseen: usize,
}

/// What the panel asks for.
pub enum FindingsAction {
    GotoLine(u64),
    GotoObject(String),
    Clear,
}

impl FindingsView {
    /// Reads the file's findings again if they changed, at most once a second. Returns the
    /// lines of new marks.
    pub fn poll(&mut self, store: &Store, file: &Path) -> Vec<u64> {
        if self.checked.is_some_and(|t| t.elapsed() < POLL) {
            return Vec::new();
        }
        self.checked = Some(Instant::now());
        // The store is keyed by the real path, as `mlog mcp` sees it.
        let file = std::fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
        let file = file.as_path();
        let modified = store.modified(file);
        if modified == self.modified {
            return Vec::new();
        }
        self.modified = modified;
        let all = store.list(file).unwrap_or_default();
        let mut marks = Vec::new();
        let mut findings = Vec::new();
        for f in all {
            match f.kind {
                Kind::Mark => {
                    if self.marks_seen.insert(f.id)
                        && let Some(line) = f.line
                    {
                        marks.push(line);
                    }
                }
                Kind::Finding => findings.push(f),
            }
        }
        self.unseen += findings.len().saturating_sub(self.list.len());
        self.list = findings;
        marks
    }

    /// Reads the store at the next poll, rather than up to a second later.
    pub fn refresh(&mut self) {
        self.checked = None;
    }

    /// Forgets what was read, after the findings were cleared.
    pub fn reset(&mut self) {
        self.list.clear();
        self.modified = None;
        self.checked = None;
        self.unseen = 0;
    }
}

pub fn severity_color(ui: &Ui, severity: Severity) -> Color32 {
    match severity {
        Severity::Error => ui.visuals().error_fg_color,
        Severity::Warning => ui.visuals().warn_fg_color,
        Severity::Info => ui.visuals().hyperlink_color,
    }
}

/// A dot in the severity's colour (green for `None`: passed). Painted, because the built-in
/// fonts have no bullet glyph.
pub fn severity_dot(ui: &mut Ui, severity: Option<Severity>) {
    let size = ui.text_style_height(&egui::TextStyle::Body);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(size * 0.8, size), egui::Sense::hover());
    let color = match severity {
        Some(s) => severity_color(ui, s),
        None => Color32::from_rgb(80, 170, 100),
    };
    ui.painter()
        .circle_filled(rect.center(), size * 0.25, color);
}

/// The panel's contents.
pub fn panel(ui: &mut Ui, view: &mut FindingsView) -> Option<FindingsAction> {
    view.unseen = 0;
    let mut action = None;
    ui.horizontal(|ui| {
        ui.strong(format!("Findings ({})", view.list.len()));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if !view.list.is_empty()
                && ui
                    .small_button("Clear")
                    .on_hover_text("Remove all findings for this file")
                    .clicked()
            {
                action = Some(FindingsAction::Clear);
            }
        });
    });
    ui.separator();
    if view.list.is_empty() {
        ui.label(
            RichText::new(
                "Nothing yet. Ask Claude Code about this file (after `mlog setup claude`), or \
                 run one of the pack's analyzers (View > Analyzers); what they find appears here.",
            )
            .weak(),
        );
        return action;
    }
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            // Newest first.
            for f in view.list.iter().rev() {
                ui.horizontal_wrapped(|ui| {
                    severity_dot(ui, Some(f.severity));
                    ui.label(RichText::new(&f.title).strong());
                });
                ui.horizontal_wrapped(|ui| {
                    if let Some(line) = f.line
                        && ui
                            .link(format!("line {}", format::count(line + 1)))
                            .clicked()
                    {
                        action = Some(FindingsAction::GotoLine(line));
                    }
                    if let Some(object) = &f.object {
                        let link = ui
                            .link(RichText::new(object).monospace().small())
                            .on_hover_text("Go to this object");
                        if link.clicked() {
                            action = Some(FindingsAction::GotoObject(object.clone()));
                        }
                    }
                    if f.source != "claude" && !f.source.is_empty() {
                        ui.label(RichText::new(format!("from {}", f.source)).weak().small());
                    }
                });
                if !f.detail.is_empty() {
                    ui.label(RichText::new(&f.detail).weak());
                }
                ui.add_space(4.0);
                ui.separator();
            }
        });
    action
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlog_core::findings::Finding;

    fn finding(file: &Path, kind: Kind, line: u64, title: &str) -> Finding {
        Finding {
            id: 0,
            file: file.to_path_buf(),
            kind,
            severity: Severity::Warning,
            line: Some(line),
            object: None,
            title: title.into(),
            detail: String::new(),
            source: "claude".into(),
        }
    }

    #[test]
    fn polling_picks_up_new_findings_and_marks_once() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        let file = Path::new("/logs/app.log");
        let mut view = FindingsView::default();
        assert!(view.poll(&store, file).is_empty());
        store.add(finding(file, Kind::Finding, 4, "One")).unwrap();
        store.add(finding(file, Kind::Mark, 9, "")).unwrap();
        // Checked less than a second ago: nothing new yet.
        assert!(view.poll(&store, file).is_empty());
        view.checked = None;
        assert_eq!(view.poll(&store, file), [9]);
        assert_eq!((view.list.len(), view.unseen), (1, 1));
        // The same mark isn't added twice.
        store.add(finding(file, Kind::Finding, 5, "Two")).unwrap();
        view.checked = None;
        assert!(view.poll(&store, file).is_empty());
        assert_eq!((view.list.len(), view.unseen), (2, 2));
    }
}
