//! mlog: a log file explorer. `mlog [FILE]` opens the GUI (an empty window until M2). The
//! subcommands (`mlog index`, `mlog lines`, `mlog gunzip`) run in the terminal.

// Hide the console window on Windows release builds. Harmless elsewhere. When Windows becomes a
// target, the CLI subcommands will need `AttachConsole` to print (docs/architecture.md, 11).
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod cli;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use eframe::egui;

#[derive(Parser)]
#[command(
    name = "mlog",
    version,
    about = "A log file explorer for very large files"
)]
#[command(args_conflicts_with_subcommands = true)]
struct Args {
    #[command(subcommand)]
    command: Option<cli::Command>,

    /// File to open in the GUI.
    file: Option<PathBuf>,
}

fn main() -> ExitCode {
    let args = Args::parse();
    match args.command {
        Some(command) => cli::run(command),
        None => match run_gui(args.file) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("mlog: {err}");
                ExitCode::FAILURE
            }
        },
    }
}

fn run_gui(file: Option<PathBuf>) -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("mlog")
            .with_inner_size([1000.0, 700.0])
            .with_min_inner_size([400.0, 300.0]),
        ..Default::default()
    };
    eframe::run_native(
        "mlog",
        options,
        Box::new(|_creation_context| Ok(Box::new(MlogApp { file }))),
    )
}

/// The application state. Empty until the views land (M2).
struct MlogApp {
    file: Option<PathBuf>,
}

impl eframe::App for MlogApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        egui::CentralPanel::default().show(ui, |ui| {
            ui.heading(format!("mlog {}", mlog_core::VERSION));
            ui.label("Nothing to show yet: file viewing arrives in milestone M2.");
            if let Some(file) = &self.file {
                ui.label(format!("Asked to open: {}", file.display()));
            }
        });
    }
}
