//! mlog: a log file explorer. For now an empty window; file viewing arrives in milestone M2.

// Hide the console window on Windows release builds. Harmless elsewhere; keeps a future
// Windows build working (docs/architecture.md, section 11).
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use eframe::egui;

fn main() -> eframe::Result {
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
        Box::new(|_creation_context| Ok(Box::new(MlogApp))),
    )
}

/// The application state. Empty until the file engine and views land (M1, M2).
struct MlogApp;

impl eframe::App for MlogApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        egui::CentralPanel::default().show(ui, |ui| {
            ui.heading(format!("mlog {}", mlog_core::VERSION));
            ui.label("Nothing to show yet: file viewing arrives in milestone M2.");
        });
    }
}
