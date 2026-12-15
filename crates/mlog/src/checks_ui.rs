//! The Checks window: runs the checks (`mlog_core::checks`) on the active tab's XML objects in
//! the background, and lists what fails, with examples that go to their line.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use eframe::egui::{self, Id, RichText};
use mlog_core::checks::{self, Progress, Report};
use mlog_core::document::{Notifier, Snapshot};
use mlog_core::objects::ObjectIndex;
use mlog_core::pack::CheckRule;
use mlog_core::query::AttributeNames;

use crate::findings_ui::severity_dot;
use crate::format;

/// Examples listed per check.
const SHOWN: usize = 100;

/// One file's checks.
#[derive(Default)]
pub struct ChecksView {
    pub open: bool,
    job: Option<CheckJob>,
    pub report: Option<Arc<Report>>,
    pub error: Option<String>,
}

/// Checks running on a thread.
struct CheckJob {
    progress: Arc<Progress>,
    cancel: Arc<AtomicBool>,
    result: Arc<Mutex<Option<std::io::Result<Report>>>>,
}

impl Drop for CheckJob {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// What the window asks for.
pub enum ChecksAction {
    /// Go to this byte offset.
    Jump(u64),
    Run,
}

impl ChecksView {
    /// Starts the checks; results replace the current ones when done.
    pub fn start(
        &mut self,
        index: Arc<ObjectIndex>,
        path: PathBuf,
        rules: Vec<CheckRule>,
        names: AttributeNames,
        notifier: Notifier,
    ) {
        let job = CheckJob {
            progress: Arc::default(),
            cancel: Arc::default(),
            result: Arc::default(),
        };
        let (progress, cancel, result) =
            (job.progress.clone(), job.cancel.clone(), job.result.clone());
        std::thread::spawn(move || {
            let report = checks::run(
                &index,
                &path,
                &rules,
                &checks::Options {
                    names,
                    ..Default::default()
                },
                &progress,
                &cancel,
            );
            *result.lock().unwrap() = Some(report);
            notifier();
        });
        self.error = None;
        self.job = Some(job);
    }

    /// Takes the results of a finished run.
    pub fn update(&mut self) {
        let Some(job) = &self.job else { return };
        let Some(result) = job.result.lock().unwrap().take() else {
            return;
        };
        self.job = None;
        match result {
            Ok(report) => self.report = Some(Arc::new(report)),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => self.error = Some(format!("The checks stopped: {e}")),
        }
    }

    /// What a run in progress is doing.
    pub fn running(&self) -> Option<String> {
        self.job.as_ref().map(|j| j.progress.describe())
    }

    pub fn cancel(&mut self) {
        self.job = None;
    }
}

/// Shows the Checks window for the file `title`, if open.
pub fn window(
    ctx: &egui::Context,
    title: &str,
    view: &mut ChecksView,
    snapshot: Option<&Snapshot>,
) -> Option<ChecksAction> {
    if !view.open {
        return None;
    }
    let mut action = None;
    let mut open = view.open;
    egui::Window::new(format!("Checks: {title}"))
        .id(Id::unique("checks"))
        .open(&mut open)
        .default_size([760.0, 460.0])
        .show(ctx, |ui| {
            ui.horizontal(|ui| {
                if let Some(progress) = view.running() {
                    ui.spinner();
                    ui.label(progress);
                    if ui.button("Stop").clicked() {
                        view.cancel();
                    }
                } else {
                    if ui
                        .button(if view.report.is_some() {
                            "Run Again"
                        } else {
                            "Run Checks"
                        })
                        .clicked()
                    {
                        action = Some(ChecksAction::Run);
                    }
                    if let Some(r) = &view.report {
                        ui.label(format!(
                            "{} objects and {} references checked in {:.1} s",
                            format::count(r.objects),
                            format::count(r.references),
                            r.seconds
                        ));
                    }
                }
            });
            if let Some(error) = &view.error {
                ui.colored_label(ui.visuals().error_fg_color, error);
            }
            let Some(report) = view.report.clone() else {
                ui.label(
                    RichText::new(
                        "Checks look for XML errors, objects that share a path, references to \
                         objects that aren't in the file, and the rules in the file's pack.",
                    )
                    .weak(),
                );
                return;
            };
            for note in &report.notes {
                ui.label(RichText::new(note).weak().small());
            }
            ui.separator();
            let passed: Vec<&str> = report
                .results
                .iter()
                .filter(|r| r.count == 0)
                .map(|r| r.id.as_str())
                .collect();
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for (n, r) in report.results.iter().filter(|r| r.count > 0).enumerate() {
                        let severity = r.severity;
                        let header = egui::CollapsingHeader::new(
                            RichText::new(format!(
                                "{}  {}: {}",
                                format::count(r.count),
                                r.id,
                                r.title
                            ))
                            .strong(),
                        )
                        .id_salt(("check", &r.id))
                        .default_open(n < 3)
                        .icon(move |ui, _openness, response| {
                            let size = response.rect.height().min(ui.spacing().icon_width);
                            let rect = egui::Rect::from_center_size(
                                response.rect.center(),
                                egui::vec2(size, size),
                            );
                            ui.painter().circle_filled(
                                rect.center(),
                                size * 0.3,
                                crate::findings_ui::severity_color(ui, severity),
                            );
                        });
                        header.show(ui, |ui| {
                            for v in r.examples.iter().take(SHOWN) {
                                ui.horizontal_wrapped(|ui| {
                                    let line = snapshot
                                        .and_then(|s| s.line_at_offset(v.offset).ok().flatten());
                                    let label = match line {
                                        Some(l) => format!("line {}", format::count(l + 1)),
                                        None => format!("byte {}", format::count(v.offset)),
                                    };
                                    if ui.link(label).clicked() {
                                        action = Some(ChecksAction::Jump(v.offset));
                                    }
                                    if let Some(path) = &v.path {
                                        ui.label(RichText::new(path).monospace());
                                    }
                                });
                                ui.label(RichText::new(&v.message).weak());
                                ui.add_space(2.0);
                            }
                            let listed = r.examples.len().min(SHOWN) as u64;
                            if r.count > listed {
                                ui.label(
                                    RichText::new(format!(
                                        "and {} more",
                                        format::count(r.count - listed)
                                    ))
                                    .weak()
                                    .italics(),
                                );
                            }
                        });
                    }
                    if !passed.is_empty() {
                        ui.add_space(6.0);
                        ui.horizontal_wrapped(|ui| {
                            severity_dot(ui, None);
                            ui.label(
                                RichText::new(format!("Passed: {}", passed.join(", "))).weak(),
                            );
                        });
                    }
                });
        });
    view.open = open;
    action
}
