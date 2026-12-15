//! GUI tests: drive the real app off-screen with `egui_kittest`.
//!
//! Set `MLOG_SCREENSHOTS=<dir>` to also save a PNG of each checked state, for looking at the UI
//! without a display.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use eframe::egui::{self, Key, Modifiers};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;

use crate::app::MlogApp;

/// A fictional log of about `bytes` bytes.
pub fn sample_log(dir: &Path, name: &str, bytes: u64) -> PathBuf {
    let path = dir.join(name);
    let mut out = std::fs::File::create(&path).unwrap();
    let mut rng = mlog_gen::rng::Rng::new(7);
    mlog_gen::log::generate(
        &mut out,
        &mlog_gen::log::LogOptions::default(),
        bytes,
        &mut rng,
    )
    .unwrap();
    path
}

pub fn harness(files: Vec<PathBuf>) -> Harness<'static, MlogApp> {
    let builder = Harness::builder()
        .with_size(egui::Vec2::new(1000.0, 640.0))
        .with_pixels_per_point(1.0)
        .with_os(egui::os::OperatingSystem::Mac);
    // Render only when screenshots are wanted, so the tests also run on machines without a
    // usable GPU (such as CI runners).
    let builder = if std::env::var_os("MLOG_SCREENSHOTS").is_some() {
        builder.wgpu()
    } else {
        builder
    };
    builder.build_eframe(move |cc| MlogApp::new(&cc.egui_ctx, files))
}

/// Steps until every tab has finished indexing.
pub fn settle(harness: &mut Harness<'_, MlogApp>) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        harness.step();
        let busy = harness.state().tabs().iter().any(|t| {
            t.doc.as_ref().is_none_or(|d| d.status().indexing)
                || t.gunzip
                    .as_ref()
                    .is_some_and(|g| g.state == crate::tab::GunzipState::Running)
        });
        if !busy {
            break;
        }
        assert!(Instant::now() < deadline, "indexing never finished");
        std::thread::sleep(Duration::from_millis(5));
    }
    harness.run_steps(3);
}

/// Saves a screenshot if `MLOG_SCREENSHOTS` names a folder.
pub fn screenshot(harness: &mut Harness<'_, MlogApp>, name: &str) {
    let Some(dir) = std::env::var_os("MLOG_SCREENSHOTS") else {
        return;
    };
    let image = harness.render().expect("render");
    let path = Path::new(&dir).join(format!("{name}.png"));
    image.save(&path).expect("save screenshot");
}

fn type_text(harness: &mut Harness<'_, MlogApp>, text: &str) {
    harness.event(egui::Event::Text(text.into()));
    harness.run_steps(2);
}

fn press(harness: &mut Harness<'_, MlogApp>, key: Key) {
    harness.key_press(key);
    harness.run_steps(2);
}

#[test]
fn welcome_screen() {
    let mut harness = harness(Vec::new());
    harness.run_steps(3);
    screenshot(&mut harness, "welcome");
    assert!(harness.state().tabs().is_empty());
}

#[test]
fn opens_a_file_and_navigates() {
    let dir = tempfile::tempdir().unwrap();
    let path = sample_log(dir.path(), "app.log", 2_000_000);
    let mut harness = harness(vec![path]);
    settle(&mut harness);
    screenshot(&mut harness, "main-view");
    let lines = harness.state().tabs()[0]
        .file_rows()
        .map(|r| crate::log_view::RowSource::row_count(&r))
        .unwrap();
    assert!(lines > 10_000, "{lines}");

    // vi keys with counts.
    type_text(&mut harness, "j");
    assert_eq!(harness.state().tabs()[0].main.cursor, Some(0));
    type_text(&mut harness, "25j");
    assert_eq!(harness.state().tabs()[0].main.cursor, Some(25));
    type_text(&mut harness, "5000g");
    assert_eq!(harness.state().tabs()[0].main.cursor, Some(4999));
    screenshot(&mut harness, "goto-5000");
    type_text(&mut harness, "G");
    assert_eq!(harness.state().tabs()[0].main.cursor, Some(lines - 1));
    press(&mut harness, Key::Home);
    assert_eq!(harness.state().tabs()[0].main.cursor, Some(0));
    press(&mut harness, Key::PageDown);
    assert!(harness.state().tabs()[0].main.viewport.top > 10.0);

    // Follow mode sticks to the end.
    type_text(&mut harness, "f");
    assert!(harness.state().tabs()[0].main.follow);
    assert!(harness.state().tabs()[0].main.viewport.at_end());
    screenshot(&mut harness, "follow");
}

#[test]
fn goto_dialog_jumps() {
    let dir = tempfile::tempdir().unwrap();
    let path = sample_log(dir.path(), "app.log", 500_000);
    let mut harness = harness(vec![path]);
    settle(&mut harness);
    harness.key_press_modifiers(Modifiers::COMMAND, Key::L);
    harness.run_steps(3);
    assert!(harness.state().has_dialog());
    type_text(&mut harness, "1,234");
    screenshot(&mut harness, "goto-dialog");
    press(&mut harness, Key::Enter);
    harness.run_steps(2);
    assert!(!harness.state().has_dialog());
    assert_eq!(harness.state().tabs()[0].main.cursor, Some(1233));
}

#[test]
fn gzip_prompt_then_decompress_here() {
    let dir = tempfile::tempdir().unwrap();
    let plain = sample_log(dir.path(), "app.log", 3_000_000);
    let data = std::fs::read(&plain).unwrap();
    std::fs::remove_file(&plain).unwrap();
    let gz = dir.path().join("app.log.gz");
    let mut encoder = flate2::write::GzEncoder::new(
        std::fs::File::create(&gz).unwrap(),
        flate2::Compression::fast(),
    );
    std::io::Write::write_all(&mut encoder, &data).unwrap();
    encoder.finish().unwrap();

    let mut harness = harness(vec![gz.clone()]);
    harness.run_steps(3);
    assert!(harness.state().has_dialog());
    screenshot(&mut harness, "gzip-prompt");
    harness.get_by_label("Decompress here").click();
    harness.run_steps(2);
    assert!(!harness.state().has_dialog());
    settle(&mut harness);
    // Done: renamed to the final name and fully indexed.
    assert!(plain.exists());
    assert!(!mlog_core::gzip::partial_path(&plain).exists());
    let tab = &harness.state().tabs()[0];
    assert!(matches!(
        tab.gunzip.as_ref().unwrap().state,
        crate::tab::GunzipState::Done { .. }
    ));
    let lines = tab
        .file_rows()
        .map(|r| crate::log_view::RowSource::row_count(&r))
        .unwrap();
    assert_eq!(lines, data.iter().filter(|&&b| b == b'\n').count() as u64);
    screenshot(&mut harness, "gzip-done");

    // Opening the .gz again finds the complete copy.
    let mut again = self::harness(vec![gz]);
    again.run_steps(3);
    screenshot(&mut again, "gzip-existing");
    again.get_by_label("Open the existing file").click();
    again.run_steps(2);
    assert_eq!(again.state().tabs().len(), 1);
}

#[test]
fn dropped_files_open() {
    let dir = tempfile::tempdir().unwrap();
    let path = sample_log(dir.path(), "dropped.log", 100_000);
    let mut harness = harness(Vec::new());
    harness.run_steps(2);
    harness
        .input_mut()
        .dropped_files
        .push(std::sync::Arc::new(TestDrop(path.clone())));
    harness.run_steps(2);
    assert_eq!(harness.state().tabs().len(), 1);
    assert_eq!(harness.state().tabs()[0].path, path);
}

#[derive(Debug)]
struct TestDrop(PathBuf);

impl egui::DroppedFile for TestDrop {
    fn path(&self) -> &Path {
        &self.0
    }

    fn bytes(&self) -> Result<Vec<u8>, String> {
        std::fs::read(&self.0).map_err(|e| e.to_string())
    }
}

#[test]
fn follow_keeps_up_with_a_writer() {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("live.log");
    let mut file = std::fs::File::create(&path).unwrap();
    for i in 0..100 {
        writeln!(file, "line {i}").unwrap();
    }
    file.flush().unwrap();
    let mut harness = harness(vec![path]);
    settle(&mut harness);
    type_text(&mut harness, "f");
    for i in 100..5000 {
        writeln!(file, "line {i}").unwrap();
    }
    file.flush().unwrap();
    // The document polls every 250 ms.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        harness.step();
        let rows = harness.state().tabs()[0].file_rows().unwrap();
        if crate::log_view::RowSource::row_count(&rows) == 5000 {
            break;
        }
        assert!(Instant::now() < deadline, "growth not seen");
        std::thread::sleep(Duration::from_millis(20));
    }
    harness.run_steps(2);
    let main = &harness.state().tabs()[0].main;
    assert!(main.follow);
    assert!(main.viewport.at_end());
    assert_eq!(main.viewport.rows, 5000);
    screenshot(&mut harness, "follow-live");
}

#[test]
fn copy_the_current_line_and_a_selection() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("small.log");
    std::fs::write(&path, "alpha one\nbravo two\ncharlie three\n").unwrap();
    let mut harness = harness(vec![path]);
    settle(&mut harness);
    type_text(&mut harness, "2g");
    harness.event(egui::Event::Copy);
    harness.step();
    let copied = |h: &Harness<'_, MlogApp>| {
        h.output()
            .platform_output
            .commands
            .iter()
            .find_map(|c| match c {
                egui::OutputCommand::CopyText(text) => Some(text.clone()),
                _ => None,
            })
    };
    assert_eq!(copied(&harness).as_deref(), Some("bravo two"));

    harness.state_mut().tabs_mut()[0].main.selection = Some(mlog_core::view::Selection {
        anchor: mlog_core::view::TextPos::new(0, 6),
        head: mlog_core::view::TextPos::new(2, 7),
    });
    harness.step();
    screenshot(&mut harness, "selection");
    harness.event(egui::Event::Copy);
    harness.step();
    assert_eq!(copied(&harness).as_deref(), Some("one\nbravo two\ncharlie"));
}

#[test]
fn long_lines_are_windowed_and_cut() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("long.log");
    let mut text = String::from("short line\n");
    // 30,000 characters: laid out in a window around the visible columns.
    text.extend((0..3000).map(|i| format!("{:<9}|", i)));
    text.push('\n');
    // 300 KB: cut at 64 KiB for display.
    text.push_str(&"x".repeat(300_000));
    text.push_str("\nlast\n");
    std::fs::write(&path, &text).unwrap();
    let mut harness = harness(vec![path]);
    settle(&mut harness);
    type_text(&mut harness, "2g");
    screenshot(&mut harness, "long-start");
    // Scroll right by 1000 columns worth (h moves 4 columns per count).
    type_text(&mut harness, "250l");
    harness.run_steps(2);
    screenshot(&mut harness, "long-middle");
    let main = &harness.state().tabs()[0].main;
    assert!(main.h_offset > 0.0);
    type_text(&mut harness, "$");
    type_text(&mut harness, "3g");
    screenshot(&mut harness, "long-end");

    // Copying a cut line explains instead of copying part of it.
    harness.event(egui::Event::Copy);
    harness.step();
    let message = harness.state().tabs()[0]
        .message()
        .unwrap_or_default()
        .to_string();
    assert!(message.contains("too long"), "{message}");
}

#[test]
fn missing_file_shows_an_error() {
    let mut harness = harness(vec![PathBuf::from("/nonexistent/mlog-test.log")]);
    harness.run_steps(3);
    assert!(harness.state().has_dialog());
    screenshot(&mut harness, "error");
}

/// First-screen latency on a big file: `MLOG_BIG_FILE=<path> cargo test --release -p mlog
/// first_screen -- --ignored --nocapture`.
#[test]
#[ignore]
fn first_screen_latency() {
    let Some(path) = std::env::var_os("MLOG_BIG_FILE") else {
        return;
    };
    let started = Instant::now();
    let mut harness = harness(vec![PathBuf::from(path)]);
    let mut frames = 0;
    loop {
        harness.step();
        frames += 1;
        let shown = harness.state().tabs()[0]
            .file_rows()
            .map(|r| crate::log_view::RowSource::row_count(&r))
            .unwrap_or(0);
        if shown >= 100 {
            break;
        }
        assert!(started.elapsed() < Duration::from_secs(10));
    }
    let first = started.elapsed();
    screenshot(&mut harness, "big-first-screen");

    // Optionally wait for the whole file, then jump anywhere in it (cold reads).
    if std::env::var_os("MLOG_BIG_WAIT").is_some() {
        let t = Instant::now();
        while harness.state().tabs()[0]
            .doc
            .as_ref()
            .unwrap()
            .status()
            .indexing
        {
            std::thread::sleep(Duration::from_millis(50));
        }
        eprintln!("indexed in {:.1} s", t.elapsed().as_secs_f64());
        harness.step();
    }
    // Jump around: each frame fetches and lays out a screenful.
    let mut worst = Duration::ZERO;
    let mut total = Duration::ZERO;
    for i in 0..50u64 {
        let rows = harness.state().tabs()[0].file_rows().unwrap();
        let count = crate::log_view::RowSource::row_count(&rows);
        let line = count / 50 * i;
        harness.state_mut().tabs_mut()[0]
            .main
            .goto_line(line, &rows);
        let t = Instant::now();
        harness.step();
        worst = worst.max(t.elapsed());
        total += t.elapsed();
    }
    screenshot(&mut harness, "big-after-jumps");
    eprintln!(
        "first screen after {:.1} ms ({frames} frames); frame after a jump: worst {:.1} ms, mean {:.1} ms",
        first.as_secs_f64() * 1000.0,
        worst.as_secs_f64() * 1000.0,
        total.as_secs_f64() * 1000.0 / 50.0
    );
}
