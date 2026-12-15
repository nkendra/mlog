//! Pack plugins in the app (`mlog_core::plugin`): the View menu's Analyzers and Tools, the
//! question asked before a plugin or tool first runs, a window showing a run, and a tool's
//! output.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use eframe::egui::{self, Id, RichText, Ui};
use mlog_core::document::{Notifier, Snapshot};
use mlog_core::pack::{Pack, ToolDecl};
use mlog_core::plugin::{self, Analyzer, Event, Outcome, Runnable, Trust};
use mlog_core::query::Workspace;

use crate::format;

/// Something the user asked to run.
#[derive(Clone)]
pub enum Request {
    Analyzer(Box<Analyzer>),
    Tool {
        pack: Arc<Pack>,
        tool: ToolDecl,
        /// The line at the cursor, from 0.
        line: Option<u64>,
        object: Option<String>,
    },
}

impl Request {
    fn title(&self) -> &str {
        match self {
            Request::Analyzer(a) => &a.analyzer.title,
            Request::Tool { tool, .. } => &tool.title,
        }
    }

    fn runnable(&self) -> Runnable<'_> {
        match self {
            Request::Analyzer(a) => Runnable::plugin(&a.pack, &a.plugin),
            Request::Tool { pack, tool, .. } => Runnable::tool(pack, tool),
        }
    }
}

/// Plugins running, asking, or showing output.
#[derive(Default)]
pub struct PluginsView {
    /// Waiting for the user to trust what it runs.
    confirm: Option<(Request, PathBuf, Arc<Snapshot>)>,
    run: Option<Run>,
}

/// An analyzer or tool running, or finished.
struct Run {
    title: String,
    file: PathBuf,
    kind: RunKind,
    status: Arc<Mutex<Status>>,
    cancel: Arc<AtomicBool>,
    started: Instant,
    seconds: Option<f64>,
}

#[derive(PartialEq)]
enum RunKind {
    Analyzer,
    Tool,
}

#[derive(Default)]
struct Status {
    message: String,
    fraction: Option<f64>,
    log: Vec<String>,
    done: Option<Result<Done, String>>,
}

enum Done {
    Analyzer(Outcome),
    Tool(String),
}

impl Drop for Run {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// What the window asks the app to do.
pub enum PluginsAction {
    /// Findings were added to this file: show them.
    Findings(PathBuf),
}

impl PluginsView {
    /// Runs `request` on `file`, or first asks to trust it.
    pub fn request(
        &mut self,
        request: Request,
        file: PathBuf,
        snapshot: Arc<Snapshot>,
        trust: &Trust,
        workspace: &Arc<Workspace>,
        notifier: &Notifier,
    ) {
        if trust.is_trusted(&request.runnable()) {
            self.start(request, file, snapshot, workspace, notifier);
        } else {
            self.confirm = Some((request, file, snapshot));
        }
    }

    /// What the last run ended with: its summary or output, or the error.
    #[cfg(test)]
    pub fn result(&self) -> Option<Result<String, String>> {
        let run = self.run.as_ref()?;
        let s = run.status.lock().unwrap();
        Some(match s.done.as_ref()? {
            Ok(Done::Analyzer(o)) => Ok(o.summary.clone()),
            Ok(Done::Tool(out)) => Ok(out.clone()),
            Err(e) => Err(e.clone()),
        })
    }

    pub fn running(&self) -> bool {
        self.run
            .as_ref()
            .is_some_and(|r| r.status.lock().unwrap().done.is_none())
    }

    fn start(
        &mut self,
        request: Request,
        file: PathBuf,
        snapshot: Arc<Snapshot>,
        workspace: &Arc<Workspace>,
        notifier: &Notifier,
    ) {
        let status: Arc<Mutex<Status>> = Arc::default();
        let cancel: Arc<AtomicBool> = Arc::default();
        let run = Run {
            title: request.title().to_string(),
            file: file.clone(),
            kind: match request {
                Request::Analyzer(_) => RunKind::Analyzer,
                Request::Tool { .. } => RunKind::Tool,
            },
            status: status.clone(),
            cancel: cancel.clone(),
            started: Instant::now(),
            seconds: None,
        };
        let (workspace, notifier) = (workspace.clone(), notifier.clone());
        std::thread::spawn(move || {
            let done = match request {
                Request::Analyzer(analyzer) => {
                    // The plugin asks about the lines the tab already has indexed.
                    let events = |e: Event| {
                        let mut s = status.lock().unwrap();
                        match e {
                            Event::Progress { message, fraction } => {
                                s.message = message;
                                s.fraction = fraction;
                            }
                            Event::Log(line) => {
                                s.log.push(line);
                                let n = s.log.len();
                                if n > 200 {
                                    s.log.drain(..n - 200);
                                }
                            }
                        }
                        drop(s);
                        notifier();
                    };
                    workspace
                        .adopt(&file, snapshot)
                        .and_then(|()| {
                            plugin::analyze(&workspace, &analyzer, &file, &events, &cancel)
                        })
                        .map(Done::Analyzer)
                }
                Request::Tool {
                    tool, line, object, ..
                } => plugin::run_tool(
                    &tool,
                    &file,
                    line.map(|l| l + 1),
                    object.as_deref(),
                    &cancel,
                )
                .map(Done::Tool),
            };
            status.lock().unwrap().done = Some(done);
            notifier();
        });
        self.run = Some(run);
    }

    /// The trust question and the run window.
    pub fn show(
        &mut self,
        ctx: &egui::Context,
        trust: &Trust,
        workspace: &Arc<Workspace>,
        notifier: &Notifier,
    ) -> Option<PluginsAction> {
        if let Some((request, _, _)) = &self.confirm {
            let mut answer = None;
            let runnable = request.runnable();
            let what = match request {
                Request::Analyzer(_) => "plugin",
                Request::Tool { .. } => "tool",
            };
            egui::Modal::new(Id::unique("plugin-trust")).show(ctx, |ui| {
                ui.set_max_width(520.0);
                ui.heading(format!("Run {what} {}?", runnable.id));
                ui.add_space(4.0);
                ui.label(format!(
                    "The {} pack wants to run this program on your computer, with your \
                     permissions:",
                    runnable.pack
                ));
                ui.add_space(4.0);
                ui.label(RichText::new(runnable.command.join(" ")).monospace());
                ui.label(
                    RichText::new(format!("in {}", runnable.dir.display()))
                        .weak()
                        .small(),
                );
                ui.add_space(4.0);
                ui.label(
                    "Run it only if you trust the pack. mlog asks again if the command or its \
                     script changes.",
                );
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("Trust and Run").clicked() {
                        answer = Some(true);
                    }
                    if ui.button("Cancel").clicked()
                        || ui.input(|i| i.key_pressed(egui::Key::Escape))
                    {
                        answer = Some(false);
                    }
                });
            });
            match answer {
                Some(true) => {
                    let (request, file, snapshot) = self.confirm.take().unwrap();
                    match trust.trust(&request.runnable()) {
                        Ok(()) => self.start(request, file, snapshot, workspace, notifier),
                        Err(e) => {
                            self.run = Some(failed(
                                request.title(),
                                file,
                                format!("Can't save the trust: {e}"),
                            ))
                        }
                    }
                }
                Some(false) => self.confirm = None,
                None => {}
            }
        }
        self.window(ctx)
    }

    fn window(&mut self, ctx: &egui::Context) -> Option<PluginsAction> {
        let run = self.run.as_mut()?;
        let mut action = None;
        let mut open = true;
        let mut stop = false;
        let finished = {
            let s = run.status.lock().unwrap();
            s.done.is_some()
        };
        if finished && run.seconds.is_none() {
            run.seconds = Some(run.started.elapsed().as_secs_f64());
            if run.kind == RunKind::Analyzer {
                action = Some(PluginsAction::Findings(run.file.clone()));
            }
        }
        let title = match run.kind {
            RunKind::Analyzer => format!("Analyzer: {}", run.title),
            RunKind::Tool => format!("Tool: {}", run.title),
        };
        egui::Window::new(title)
            .id(Id::unique("plugin-run"))
            .open(&mut open)
            .default_size([620.0, 320.0])
            .resizable(true)
            .show(ctx, |ui| {
                let s = run.status.lock().unwrap();
                ui.label(
                    RichText::new(
                        run.file
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default(),
                    )
                    .weak(),
                );
                match &s.done {
                    None => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            let message = if s.message.is_empty() {
                                "Running…".to_string()
                            } else {
                                s.message.clone()
                            };
                            ui.label(message);
                            if ui.button("Stop").clicked() {
                                stop = true;
                            }
                        });
                        if let Some(f) = s.fraction {
                            ui.add(egui::ProgressBar::new(f as f32).show_percentage());
                        }
                        ui.label(
                            RichText::new(format!("{:.0} s", run.started.elapsed().as_secs_f64()))
                                .weak()
                                .small(),
                        );
                        ctx.request_repaint_after(std::time::Duration::from_millis(500));
                    }
                    Some(Ok(Done::Analyzer(o))) => {
                        ui.label(RichText::new(&o.summary).strong());
                        ui.label(format!(
                            "{} findings, in the findings panel. {:.1} s.",
                            format::count(o.findings),
                            run.seconds.unwrap_or(o.seconds)
                        ));
                    }
                    Some(Ok(Done::Tool(output))) => {
                        output_view(ui, output);
                    }
                    Some(Err(e)) => {
                        ui.colored_label(ui.visuals().error_fg_color, e.as_str());
                    }
                }
                if !s.log.is_empty() {
                    ui.collapsing(format!("Log ({})", s.log.len()), |ui| {
                        output_view(ui, &s.log.join("\n"));
                    });
                }
            });
        if stop {
            run.cancel.store(true, Ordering::Relaxed);
        }
        if !open {
            self.run = None;
        }
        action
    }
}

fn failed(title: &str, file: PathBuf, error: String) -> Run {
    let status = Status {
        done: Some(Err(error)),
        ..Default::default()
    };
    Run {
        title: title.to_string(),
        file,
        kind: RunKind::Tool,
        status: Arc::new(Mutex::new(status)),
        cancel: Arc::default(),
        started: Instant::now(),
        seconds: Some(0.0),
    }
}

fn output_view(ui: &mut Ui, text: &str) {
    egui::ScrollArea::both()
        .auto_shrink([false, true])
        .max_height(400.0)
        .show(ui, |ui| {
            ui.add(
                egui::Label::new(
                    RichText::new(if text.is_empty() { "(no output)" } else { text }).monospace(),
                )
                .extend(),
            );
        });
}

/// The View menu's Analyzers and Tools submenus for the active file's pack. Returns what was
/// chosen.
pub fn menus(ui: &mut Ui, pack: Option<&Arc<Pack>>, busy: bool) -> Option<Request> {
    let mut chosen = None;
    let analyzers = pack.map(plugin::analyzers).unwrap_or_default();
    let tools: &[ToolDecl] = pack.map_or(&[], |p| &p.tools);
    ui.add_enabled_ui(!analyzers.is_empty() && !busy, |ui| {
        ui.menu_button("Analyzers", |ui| {
            for a in analyzers {
                let mut button = ui.button(&a.analyzer.title);
                if !a.analyzer.description.is_empty() {
                    button = button.on_hover_text(&a.analyzer.description);
                }
                if button.clicked() {
                    chosen = Some(Request::Analyzer(Box::new(a)));
                }
            }
        })
        .response
        .on_disabled_hover_text(if busy {
            "A plugin is running"
        } else {
            "The file's pack has no plugins"
        });
    });
    ui.add_enabled_ui(!tools.is_empty() && !busy, |ui| {
        ui.menu_button("Tools", |ui| {
            for t in tools {
                if ui.button(&t.title).clicked() {
                    chosen = Some(Request::Tool {
                        pack: pack.cloned().unwrap(),
                        tool: t.clone(),
                        line: None,
                        object: None,
                    });
                }
            }
        })
        .response
        .on_disabled_hover_text(if busy {
            "A plugin is running"
        } else {
            "The file's pack has no tools"
        });
    });
    chosen
}
