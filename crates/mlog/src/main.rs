//! mlog: a log file explorer. `mlog [FILE...]` opens the GUI. The subcommands (`mlog index`,
//! `mlog lines`, `mlog gunzip`) run in the terminal.

// Hide the console window on Windows release builds. Harmless elsewhere. When Windows becomes a
// target, the CLI subcommands will need `AttachConsole` to print (docs/architecture.md, 11).
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod checks_ui;
mod cli;
mod config;
mod csv_ui;
mod findings_ui;
mod format;
mod log_view;
mod object_table_ui;
mod objects_ui;
mod plugins_ui;
mod replace_ui;
mod search_ui;
mod settings_ui;
mod tab;
mod table_ui;
mod table_view;
#[cfg(test)]
mod ui_tests;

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

    /// Files to open in the GUI.
    files: Vec<PathBuf>,
}

fn main() -> ExitCode {
    let args = Args::parse();
    match args.command {
        Some(command) => cli::run(command),
        None => match run_gui(args.files) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("mlog: {err}");
                ExitCode::FAILURE
            }
        },
    }
}

fn run_gui(files: Vec<PathBuf>) -> eframe::Result {
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("mlog")
        .with_inner_size([1100.0, 750.0])
        .with_min_inner_size([400.0, 300.0])
        .with_drag_and_drop(true);
    // The window's icon (the dock's when run outside mlog.app, the taskbar's elsewhere);
    // drawn by scripts/make-icon.py.
    if let Ok(icon) =
        eframe::icon_data::from_png_bytes(include_bytes!("../../../assets/icon-256.png"))
    {
        viewport = viewport.with_icon(std::sync::Arc::new(icon));
    }
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    eframe::run_native(
        "mlog",
        options,
        Box::new(|cc| {
            Ok(Box::new(app::MlogApp::new(
                &cc.egui_ctx,
                files,
                config::Store::default_location(),
            )))
        }),
    )
}
