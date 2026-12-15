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
use crate::config::Store;
use crate::format;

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
    harness_with(files, Store::default())
}

/// A harness whose settings and state are kept in `store`.
pub fn harness_with(files: Vec<PathBuf>, store: Store) -> Harness<'static, MlogApp> {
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
    builder.build_eframe(move |cc| MlogApp::new(&cc.egui_ctx, files, store))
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
        if Instant::now() >= deadline {
            let tabs: Vec<String> = harness
                .state()
                .tabs()
                .iter()
                .map(|t| {
                    format!(
                        "{}: doc {:?}, gunzip {:?} ({:?} of {:?})",
                        t.path.display(),
                        t.doc.as_ref().map(|d| d.status().indexing),
                        t.gunzip.as_ref().map(|g| g.state.clone()),
                        t.gunzip.as_ref().map(|g| g.job.written()),
                        t.gunzip.as_ref().map(|g| g.estimated_len),
                    )
                })
                .collect();
            panic!("indexing never finished: {tabs:?}");
        }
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

    // A search keeps up with growth without being run again.
    harness.state_mut().tabs_mut()[0].search.text = "line 9".into();
    harness.state_mut().tabs_mut()[0].search.focus = true;
    harness.run_steps(2);
    press(&mut harness, Key::Enter);
    settle_search(&mut harness);
    // "line 9", "line 9x" and "line 9xx": 1 + 10 + 100.
    assert_eq!(
        harness.state().tabs()[0].search.results().unwrap().len(),
        111
    );
    for i in 5000..10_000 {
        writeln!(file, "line {i}").unwrap();
    }
    file.flush().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        harness.step();
        let found = harness.state().tabs()[0].search.results().unwrap().len();
        // Plus "line 9xxx".
        if found == 111 + 1000 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "search didn't follow growth: {found}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    harness.run_steps(2);
    let main = &harness.state().tabs()[0].main;
    assert!(main.viewport.at_end());
    assert_eq!(main.viewport.rows, 10_000);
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
    // With `MLOG_BIG_HIGHLIGHT`, colour lines too (two highlighters and a mark), to time
    // frames with decorations.
    if let Some(pattern) = std::env::var_os("MLOG_BIG_HIGHLIGHT") {
        use mlog_core::highlight::{Rgb, Rule};
        harness.state_mut().settings_mut().highlighters = vec![
            Rule {
                pattern: pattern.to_string_lossy().into_owned(),
                background: Some(Rgb(0x1f, 0x3a, 0x5a)),
                ..Rule::default()
            },
            Rule {
                pattern: "[0-9]{6,}".into(),
                foreground: Some(Rgb(0xf0, 0xc0, 0x40)),
                ..Rule::default()
            },
        ];
        harness.state_mut().tabs_mut()[0].toggle_mark(3);
        harness.run_steps(2);
    }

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

/// Steps until the active search finishes.
fn settle_search(harness: &mut Harness<'_, MlogApp>) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        harness.step();
        // A new session starts its job on a later frame, so wait until it has searched the
        // whole file, not just until no job is running.
        let tab = &harness.state().tabs()[0];
        let file_len = tab.doc.as_ref().map_or(0, |d| d.status().file_len);
        let running = tab.search.session.as_ref().is_some_and(|s| {
            s.is_running() || (s.error().is_none() && s.searched_bytes() < file_len)
        });
        if !running {
            break;
        }
        assert!(Instant::now() < deadline, "search never finished");
        std::thread::sleep(Duration::from_millis(5));
    }
    harness.run_steps(3);
}

#[test]
fn search_fills_the_filtered_view() {
    let dir = tempfile::tempdir().unwrap();
    let path = sample_log(dir.path(), "app.log", 3_000_000);
    let text = std::fs::read_to_string(&path).unwrap();
    let expected: Vec<u64> = text
        .lines()
        .enumerate()
        .filter(|(_, l)| l.contains("ERROR"))
        .map(|(i, _)| i as u64)
        .collect();
    let mut harness = harness(vec![path]);
    settle(&mut harness);

    // Cmd+F, type, Enter.
    harness.key_press_modifiers(Modifiers::COMMAND, Key::F);
    harness.run_steps(2);
    type_text(&mut harness, "ERROR");
    press(&mut harness, Key::Enter);
    settle_search(&mut harness);
    let results = harness.state().tabs()[0].search.results().unwrap();
    assert_eq!(results.len(), expected.len() as u64);
    assert_eq!(results.nth(0), Some(expected[0]));
    screenshot(&mut harness, "search-results");

    // Moving in the filtered view shows the line in the main view.
    harness.state_mut().tabs_mut()[0].filtered.want_focus = true;
    harness.run_steps(2);
    type_text(&mut harness, "3j");
    let tab = &harness.state().tabs()[0];
    assert_eq!(tab.filtered.cursor, Some(2));
    assert_eq!(tab.main.cursor, Some(expected[2]));
    screenshot(&mut harness, "search-jump");

    // An invalid pattern explains itself and keeps the old results.
    harness.key_press_modifiers(Modifiers::COMMAND, Key::F);
    harness.run_steps(2);
    type_text(&mut harness, "(");
    harness.run_steps(2);
    assert!(harness.state().tabs()[0].search.error.is_some());
    screenshot(&mut harness, "search-error");
}

#[test]
fn quick_find_and_repeat() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("q.log");
    let mut text = String::new();
    for i in 0..5000 {
        text.push_str(&format!(
            "line {i} {}\n",
            if i % 700 == 3 { "needle" } else { "hay" }
        ));
    }
    std::fs::write(&path, &text).unwrap();
    let mut harness = harness(vec![path]);
    settle(&mut harness);
    type_text(&mut harness, "/");
    assert!(harness.state().tabs()[0].quick.open);
    type_text(&mut harness, "needle");
    press(&mut harness, Key::Enter);
    let wait_for = |harness: &mut Harness<'_, MlogApp>, line: u64| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while harness.state().tabs()[0].main.cursor != Some(line) {
            assert!(Instant::now() < deadline, "never reached line {line}");
            harness.step();
            std::thread::sleep(Duration::from_millis(2));
        }
    };
    wait_for(&mut harness, 3);
    screenshot(&mut harness, "quick-find");
    // Escape closes the bar; n and N repeat from the main view.
    press(&mut harness, Key::Escape);
    harness.run_steps(2);
    assert!(!harness.state().tabs()[0].quick.open);
    type_text(&mut harness, "n");
    wait_for(&mut harness, 703);
    type_text(&mut harness, "n");
    wait_for(&mut harness, 1403);
    type_text(&mut harness, "N");
    wait_for(&mut harness, 703);
}

/// Frame times while a search runs over a big file: `MLOG_BIG_FILE=<path> MLOG_BIG_PATTERN=<p>
/// cargo test --release -p mlog search_frame_times -- --ignored --nocapture`.
#[test]
#[ignore]
fn search_frame_times() {
    let Some(path) = std::env::var_os("MLOG_BIG_FILE") else {
        return;
    };
    let pattern = std::env::var("MLOG_BIG_PATTERN").unwrap_or_else(|_| "ERROR".into());
    let mut harness = harness(vec![PathBuf::from(path)]);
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
    harness.state_mut().tabs_mut()[0].search.text = pattern;
    harness.key_press_modifiers(Modifiers::COMMAND, Key::F);
    harness.run_steps(2);
    press(&mut harness, Key::Enter);
    harness.state_mut().tabs_mut()[0].filtered.want_focus = true;
    let started = Instant::now();
    let (mut frames, mut worst, mut total) = (0u32, Duration::ZERO, Duration::ZERO);
    loop {
        // Scroll the filtered view as results arrive, as a user would.
        if frames % 10 == 0 {
            type_text(&mut harness, "20j");
        }
        let t = Instant::now();
        harness.step();
        let frame = t.elapsed();
        worst = worst.max(frame);
        total += frame;
        frames += 1;
        let running = harness.state().tabs()[0]
            .search
            .session
            .as_ref()
            .unwrap()
            .is_running();
        if !running {
            break;
        }
        std::thread::sleep(Duration::from_millis(16));
    }
    let results = harness.state().tabs()[0].search.results().unwrap();
    screenshot(&mut harness, "big-search");
    eprintln!(
        "{} matches in {:.1} s; {frames} frames, mean {:.2} ms, worst {:.2} ms",
        results.len(),
        started.elapsed().as_secs_f64(),
        total.as_secs_f64() * 1000.0 / f64::from(frames),
        worst.as_secs_f64() * 1000.0
    );
}

fn click_at(harness: &mut Harness<'_, MlogApp>, pos: egui::Pos2) {
    harness.event(egui::Event::PointerMoved(pos));
    harness.step();
    for pressed in [true, false] {
        harness.event(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        });
        harness.step();
    }
    harness.run_steps(2);
}

fn marks(harness: &Harness<'_, MlogApp>) -> Vec<u64> {
    harness.state().tabs()[0].marks.iter().collect()
}

#[test]
fn marks_from_keys_and_the_gutter() {
    let dir = tempfile::tempdir().unwrap();
    let path = sample_log(dir.path(), "app.log", 1_000_000);
    let mut harness = harness(vec![path]);
    settle(&mut harness);

    // `m` marks the current line; the filtered view then shows it, with no search.
    type_text(&mut harness, "5j");
    type_text(&mut harness, "m");
    assert_eq!(marks(&harness), [4]);
    type_text(&mut harness, "40j");
    type_text(&mut harness, "m");
    assert_eq!(marks(&harness), [4, 44]);
    assert_eq!(
        harness.state().tabs()[0]
            .filtered_rows()
            .unwrap()
            .results
            .len(),
        2
    );

    // `[` and `]` step between marks.
    type_text(&mut harness, "[");
    assert_eq!(harness.state().tabs()[0].main.cursor, Some(4));
    type_text(&mut harness, "]");
    assert_eq!(harness.state().tabs()[0].main.cursor, Some(44));

    // A click on the gutter's left edge marks that row; another click unmarks it.
    let before = marks(&harness);
    let row_y = 50.0 + 18.0 * 2.5; // about the third row
    click_at(&mut harness, egui::pos2(5.0, row_y));
    let after = marks(&harness);
    assert_eq!(after.len(), before.len() + 1, "{after:?}");
    screenshot(&mut harness, "marks");
    click_at(&mut harness, egui::pos2(5.0, row_y));
    assert_eq!(marks(&harness), before);

    // A search merges its matches with the marks.
    let tab = &mut harness.state_mut().tabs_mut()[0];
    tab.search.text = "ERROR".into();
    let notifier = std::sync::Arc::new(|| {});
    assert!(tab.search.run(notifier));
    settle_search(&mut harness);
    let tab = &harness.state().tabs()[0];
    let matches = tab.search.results().unwrap().len();
    let shown = tab.filtered_rows().unwrap().results.len();
    let extra = marks(&harness)
        .iter()
        .filter(|&&m| !tab.search.results().unwrap().contains(m))
        .count() as u64;
    assert_eq!(shown, matches + extra);
    screenshot(&mut harness, "marks-and-search");
}

#[test]
fn highlighters_settings_and_themes() {
    use mlog_core::highlight::{Rgb, Rule};
    use mlog_core::settings::{Density, Theme};
    let dir = tempfile::tempdir().unwrap();
    let path = sample_log(dir.path(), "app.log", 500_000);
    let mut harness = harness(vec![path]);
    settle(&mut harness);
    {
        let settings = harness.state_mut().settings_mut();
        settings.highlighters = vec![
            Rule {
                pattern: "ERROR".into(),
                foreground: Some(Rgb(0xff, 0xff, 0xff)),
                background: Some(Rgb(0x8a, 0x22, 0x22)),
                ..Rule::default()
            },
            Rule {
                pattern: "WARN".into(),
                foreground: Some(Rgb(0xf0, 0xc0, 0x40)),
                ..Rule::default()
            },
            Rule {
                pattern: "[db]".into(),
                mode: mlog_core::search::Mode::Fixed,
                background: Some(Rgb(0x1f, 0x3a, 0x5a)),
                ..Rule::default()
            },
        ];
    }
    harness.run_steps(3);
    screenshot(&mut harness, "highlighters");

    harness.state_mut().open_windows(false, true);
    harness.run_steps(3);
    screenshot(&mut harness, "highlighters-window");
    harness.get_by_label("Add highlighter").click();
    harness.run_steps(2);
    assert_eq!(harness.state_mut().settings_mut().highlighters.len(), 4);

    harness.state_mut().open_windows(true, false);
    harness.run_steps(3);
    screenshot(&mut harness, "settings-window");
    harness.get_by_label("Larger").click();
    harness.run_steps(2);
    assert_eq!(harness.state_mut().settings_mut().font_size, 14.0);

    harness.state_mut().open_windows(false, false);
    {
        let settings = harness.state_mut().settings_mut();
        settings.theme = Theme::Light;
        settings.density = Density::Compact;
    }
    harness.run_steps(4);
    screenshot(&mut harness, "light-compact");

    // A system font, if this machine has one.
    if let Some((_, font)) = crate::config::system_monospace_fonts().into_iter().next() {
        harness.state_mut().settings_mut().font_file = Some(font);
        harness.run_steps(4);
        screenshot(&mut harness, "system-font");
        assert!(!harness.state().has_dialog(), "the font should load");
    }
    // A file that isn't a font is refused, not a crash.
    let not_font = dir.path().join("not-a-font.ttf");
    std::fs::write(&not_font, b"hello").unwrap();
    harness.state_mut().settings_mut().font_file = Some(not_font);
    harness.run_steps(3);
    assert!(harness.state().has_dialog());
    assert_eq!(harness.state_mut().settings_mut().font_file, None);
}

#[test]
fn files_come_back_where_they_were_left() {
    let dir = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let a = sample_log(dir.path(), "a.log", 1_000_000);
    let b = sample_log(dir.path(), "b.log", 300_000);
    {
        let mut harness = harness_with(vec![a.clone(), b.clone()], Store::in_dir(config.path()));
        settle(&mut harness);
        // In a.log: go to line 2,000, mark two lines, search.
        harness.state_mut().tabs_mut()[0].main.want_focus = true;
        harness.key_press_modifiers(Modifiers::COMMAND.plus(Modifiers::SHIFT), Key::OpenBracket);
        harness.run_steps(2);
        assert_eq!(harness.state().tabs()[0].path, a);
        type_text(&mut harness, "2000G");
        type_text(&mut harness, "m");
        type_text(&mut harness, "3j");
        type_text(&mut harness, "m");
        let tab = &mut harness.state_mut().tabs_mut()[0];
        tab.search.text = "WARN".into();
        tab.search.focus = true;
        harness.run_steps(2);
        press(&mut harness, Key::Enter);
        settle_search(&mut harness);
        assert_eq!(harness.state().state().history, ["WARN"]);
        // Close b.log: it goes to the recent list.
        harness.state_mut().tabs_mut()[0].main.want_focus = true;
        harness.run_steps(1);
        harness.key_press_modifiers(Modifiers::COMMAND.plus(Modifiers::SHIFT), Key::CloseBracket);
        harness.run_steps(1);
        harness.key_press_modifiers(Modifiers::COMMAND, Key::W);
        harness.run_steps(2);
        assert_eq!(harness.state().tabs().len(), 1);
    } // Dropping the app saves its state.
    assert!(config.path().join("state.toml").is_file());

    // Started with no files: a.log reopens where it was.
    let mut harness = harness_with(Vec::new(), Store::in_dir(config.path()));
    settle(&mut harness);
    settle_search(&mut harness);
    let tab = &harness.state().tabs()[0];
    assert_eq!(harness.state().tabs().len(), 1);
    assert_eq!(tab.path, a);
    assert_eq!(tab.main.cursor, Some(2002));
    assert_eq!(marks(&harness), [1999, 2002]);
    assert_eq!(tab.search.text, "WARN");
    assert!(!tab.search.results().unwrap().is_empty());
    let first = tab.main.viewport.first_row();
    assert!((1900..=2002).contains(&first), "top {first}");
    // b.log is in the recent list with its position.
    let recent: Vec<_> = harness
        .state()
        .state()
        .recent
        .iter()
        .map(|f| f.path.clone())
        .collect();
    assert!(recent.contains(&b), "{recent:?}");
    screenshot(&mut harness, "restored");
}

/// A fictional inventory XML of about `bytes` bytes, with some broken references.
fn sample_xml(dir: &Path, name: &str, bytes: u64) -> PathBuf {
    let path = dir.join(name);
    let mut out = std::fs::File::create(&path).unwrap();
    let mut rng = mlog_gen::rng::Rng::new(11);
    let opts = mlog_gen::xml::XmlOptions { anomaly_rate: 0.05 };
    mlog_gen::xml::generate(&mut out, &opts, bytes, &mut rng).unwrap();
    path
}

/// A store whose settings point at the repo's example packs.
fn store_with_packs(config: &Path) -> Store {
    let packs = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata/packs");
    let mut settings = mlog_core::settings::Settings::default();
    settings.packs.paths = vec![packs];
    mlog_core::settings::save(&config.join("settings.toml"), &settings).unwrap();
    Store::in_dir(config)
}

/// Steps until every tab's objects are indexed.
fn settle_objects(harness: &mut Harness<'_, MlogApp>) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        harness.step();
        let busy = harness.state().tabs().iter().any(|t| {
            t.objects
                .as_ref()
                .is_none_or(|o| o.index.is_none() && o.error.is_none())
        });
        if !busy {
            break;
        }
        assert!(Instant::now() < deadline, "object indexing never finished");
        std::thread::sleep(Duration::from_millis(5));
    }
    harness.run_steps(3);
}

/// Steps until `done` holds.
fn step_until(harness: &mut Harness<'_, MlogApp>, what: &str, done: impl Fn(&MlogApp) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done(harness.state()) {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        harness.step();
        std::thread::sleep(Duration::from_millis(5));
    }
    harness.run_steps(2);
}

fn cursor(harness: &Harness<'_, MlogApp>) -> Option<u64> {
    harness.state().tabs()[0].main.cursor
}

#[test]
fn objects_breadcrumb_find_and_references() {
    let dir = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let xml = sample_xml(dir.path(), "inventory.xml", 400_000);
    let text = std::fs::read_to_string(&xml).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    let line_of = |needle: &str| lines.iter().position(|l| l.contains(needle)).unwrap() as u64;

    let mut harness = harness_with(vec![xml.clone()], store_with_packs(config.path()));
    assert!(harness.state().packs().problems.is_empty());
    settle(&mut harness);
    settle_objects(&mut harness);
    let objects = harness.state().tabs()[0].objects.as_ref().unwrap();
    assert_eq!(objects.pack.as_ref().unwrap().id, "example-inventory");
    let index = objects.index.clone().unwrap();
    assert_eq!(
        u64::from(index.len()),
        text.matches(" id=\"").count() as u64
    );

    // The bar shows the path of the object at the cursor; each part goes to its object.
    let reference = line_of("<carrierRef>");
    type_text(&mut harness, &format!("{}G", reference + 1));
    assert_eq!(cursor(&harness), Some(reference));
    harness.run_steps(2);
    for part in ["Region=R1", "Site=SITE0001", "Controller=1", "Cell=CELL01"] {
        harness.get_by_label(part);
    }
    screenshot(&mut harness, "objects-breadcrumb");
    harness.get_by_label("Site=SITE0001").click();
    harness.run_steps(2);
    assert_eq!(cursor(&harness), Some(line_of("<Site id=\"SITE0001\">")));

    // A reference on the cursor line is looked up at once, and can be followed.
    use crate::objects_ui::RefStatus;
    let status = |app: &MlogApp| app.tabs()[0].objects.as_ref().unwrap().reference_status();
    type_text(&mut harness, &format!("{}G", reference + 1));
    step_until(&mut harness, "the reference check", |app| {
        matches!(status(app), Some(RefStatus::Found(_)))
    });
    harness.get_by_label("Go to reference").click();
    harness.run_steps(2);
    let carrier = line_of("<Carrier id=\"1\">");
    assert_eq!(cursor(&harness), Some(carrier));

    // Find References searches for the object's path: the cell that uses this carrier.
    harness.get_by_label("Find References").click();
    settle_search(&mut harness);
    let results = harness.state().tabs()[0].search.results().unwrap();
    let found: Vec<u64> = (0..results.len()).filter_map(|i| results.nth(i)).collect();
    assert!(found.contains(&reference), "{found:?}");
    let expected = lines
        .iter()
        .filter(|l| l.contains(">Region=R1,Site=SITE0001,Equipment=EQ1,Carrier=1<"))
        .count();
    assert_eq!(found.len(), expected);
    screenshot(&mut harness, "objects-references");

    // A reference whose target doesn't exist is flagged.
    let broken = lines
        .iter()
        .enumerate()
        .find(|(_, l)| {
            l.contains("<carrierRef>") && {
                let path = l.trim().trim_start_matches("<carrierRef>");
                let path = path.trim_end_matches("</carrierRef>");
                index.find_path(path).unwrap().is_none()
            }
        })
        .map(|(i, _)| i as u64)
        .expect("the sample has a broken reference");
    harness.state_mut().tabs_mut()[0].main.want_focus = true;
    harness.run_steps(1);
    type_text(&mut harness, &format!("{}G", broken + 1));
    step_until(&mut harness, "the broken reference check", |app| {
        status(app) == Some(RefStatus::Missing)
    });
    harness.get_by_label("Reference target missing");
    screenshot(&mut harness, "objects-missing-reference");

    // Find Objects lists matches; picking one goes to it.
    harness.key_press_modifiers(Modifiers::COMMAND.plus(Modifiers::SHIFT), Key::F);
    harness.run_steps(2);
    type_text(&mut harness, "Cell=CELL02");
    press(&mut harness, Key::Enter);
    step_until(&mut harness, "Find Objects", |app| {
        app.tabs()[0]
            .objects
            .as_ref()
            .unwrap()
            .find
            .results()
            .is_some_and(|(_, done)| done)
    });
    let (hits, _) = harness.state().tabs()[0]
        .objects
        .as_ref()
        .unwrap()
        .find
        .results()
        .unwrap();
    assert_eq!(
        hits.len(),
        text.matches("<Container id=\"CELL02\">").count()
    );
    screenshot(&mut harness, "objects-find");
    let first = index.path(hits[0]).unwrap();
    harness.get_by_label(first.as_str()).click();
    harness.run_steps(2);
    assert_eq!(cursor(&harness), Some(line_of("<Container id=\"CELL02\">")));
}

#[test]
fn plain_xml_can_be_indexed_with_generic_rules() {
    let dir = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let xml = sample_xml(dir.path(), "inventory.xml", 100_000);
    let mut harness = harness_with(vec![xml.clone()], Store::in_dir(config.path()));
    settle(&mut harness);
    let objects = harness.state().tabs()[0].objects.as_ref().unwrap();
    assert!(objects.pack.is_none() && objects.can_index());
    harness.get_by_label("Index objects").click();
    settle_objects(&mut harness);
    let index = harness.state().tabs()[0]
        .objects
        .as_ref()
        .unwrap()
        .index
        .clone()
        .unwrap();
    // Generic rules: every element with an id is an object, classed by its element name.
    let text = std::fs::read_to_string(&xml).unwrap();
    assert_eq!(
        u64::from(index.len()),
        text.matches(" id=\"").count() as u64
    );
    assert_eq!(
        index.path(3).unwrap(),
        "Region=R1,Site=SITE0001,Equipment=EQ1,Container=1"
    );
    screenshot(&mut harness, "objects-generic");

    // A log file has no object bar.
    let log = sample_log(dir.path(), "app.log", 50_000);
    harness.state_mut().open(&log);
    settle(&mut harness);
    assert!(
        !harness.state().tabs()[1]
            .objects
            .as_ref()
            .unwrap()
            .relevant()
    );
}

/// With `MLOG_BIG_XML` (and packs on `MLOG_PACK_PATH`, and `MLOG_BIG_FIND` a pattern): opens
/// the file, waits for both indexes (reused from the cache in `MLOG_CONFIG_DIR` if there),
/// then times the object bar while jumping around, and Find Objects.
#[test]
#[ignore]
fn big_objects_timing() {
    let Some(path) = std::env::var_os("MLOG_BIG_XML") else {
        return;
    };
    let store = Store::default_location();
    let started = Instant::now();
    let mut harness = harness_with(vec![PathBuf::from(path)], store);
    let deadline = Instant::now() + Duration::from_secs(600);
    loop {
        harness.step();
        let tab = &harness.state().tabs()[0];
        if tab
            .objects
            .as_ref()
            .is_some_and(|o| o.index.is_some() || o.error.is_some())
        {
            break;
        }
        assert!(Instant::now() < deadline, "indexes never finished");
        std::thread::sleep(Duration::from_millis(20));
    }
    let objects = harness.state().tabs()[0].objects.as_ref().unwrap();
    assert!(objects.error.is_none(), "{:?}", objects.error);
    let index = objects.index.clone().unwrap();
    eprintln!(
        "lines and {} objects ready after {:.1} s",
        index.len(),
        started.elapsed().as_secs_f64()
    );
    let mut worst = Duration::ZERO;
    let mut total = Duration::ZERO;
    for i in 0..50u64 {
        let rows = harness.state().tabs()[0].file_rows().unwrap();
        let count = crate::log_view::RowSource::row_count(&rows);
        let line = count / 50 * i + 7;
        harness.state_mut().tabs_mut()[0]
            .main
            .goto_line(line, &rows);
        let t = Instant::now();
        harness.step();
        worst = worst.max(t.elapsed());
        total += t.elapsed();
    }
    screenshot(&mut harness, "big-objects");
    eprintln!(
        "frame after a jump, with the object bar: worst {:.1} ms, mean {:.1} ms",
        worst.as_secs_f64() * 1000.0,
        total.as_secs_f64() * 1000.0 / 50.0
    );
    if let Some(pattern) = std::env::var_os("MLOG_BIG_FIND") {
        let tab = &mut harness.state_mut().tabs_mut()[0];
        let objects = tab.objects.as_mut().unwrap();
        objects.find.open = true;
        objects.find.text = pattern.to_string_lossy().into_owned();
        let notifier: mlog_core::document::Notifier = std::sync::Arc::new(|| {});
        let t = Instant::now();
        objects.find.run(&index, &notifier);
        let mut frames = 0;
        let mut worst = Duration::ZERO;
        loop {
            let f = Instant::now();
            harness.step();
            worst = worst.max(f.elapsed());
            frames += 1;
            let find = &harness.state().tabs()[0].objects.as_ref().unwrap().find;
            if find.results().is_some_and(|(_, done)| done) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let (hits, _) = harness.state().tabs()[0]
            .objects
            .as_ref()
            .unwrap()
            .find
            .results()
            .unwrap();
        screenshot(&mut harness, "big-find-objects");
        eprintln!(
            "Find Objects: {} listed in {:.2} s over {frames} frames, worst frame {:.1} ms",
            hits.len(),
            t.elapsed().as_secs_f64(),
            worst.as_secs_f64() * 1000.0
        );
    }
}

#[test]
fn findings_from_claude_appear() {
    use mlog_core::findings::{Finding, Kind, Severity};
    let dir = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let log = sample_log(dir.path(), "app.log", 300_000);
    let store = Store::in_dir(config.path());
    let findings = store.findings();
    let mut harness = harness_with(vec![log.clone()], store);
    settle(&mut harness);
    assert!(!harness.state().findings_open());

    // What `mlog mcp` writes, from another process.
    let file = std::fs::canonicalize(&log).unwrap();
    let finding = |kind, line, title: &str| Finding {
        id: 0,
        file: file.clone(),
        kind,
        severity: Severity::Error,
        line: Some(line),
        object: None,
        title: title.into(),
        detail: "Every write fails from here on.".into(),
        source: "claude".into(),
    };
    findings
        .add(finding(Kind::Finding, 120, "Disk full"))
        .unwrap();
    findings.add(finding(Kind::Mark, 200, "")).unwrap();
    step_until(&mut harness, "the findings", |app| {
        app.tabs()[0].findings.list.len() == 1
    });
    // The panel opens by itself, and the mark joins the file's marks.
    assert!(harness.state().findings_open());
    assert!(marks(&harness).contains(&200));
    harness.get_by_label("Disk full");
    screenshot(&mut harness, "findings");

    harness.get_by_label("line 121").click();
    harness.run_steps(2);
    assert_eq!(cursor(&harness), Some(120));

    harness.get_by_label("Clear").click();
    harness.run_steps(2);
    assert!(harness.state().tabs()[0].findings.list.is_empty());
    assert!(findings.list(&file).unwrap().is_empty());
}

#[test]
fn checks_find_planted_problems() {
    let dir = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let xml = sample_xml(dir.path(), "inventory.xml", 400_000);
    let text = std::fs::read_to_string(&xml).unwrap();
    let mut harness = harness_with(vec![xml.clone()], store_with_packs(config.path()));
    settle(&mut harness);
    settle_objects(&mut harness);

    harness.get_by_label("View").click();
    harness.run_steps(2);
    harness.get_by_label("Run Checks").click();
    step_until(&mut harness, "the checks", |app| {
        app.tabs()[0]
            .objects
            .as_ref()
            .is_some_and(|o| o.checks.report.is_some())
    });
    let report = harness.state().tabs()[0]
        .objects
        .as_ref()
        .unwrap()
        .checks
        .report
        .clone()
        .unwrap();
    let count = |id: &str| report.results.iter().find(|r| r.id == id).unwrap().count;
    // mlog-gen plants powers of 99999 and references to carrier 99.
    assert_eq!(
        count("cell-max-power"),
        text.matches("<maxPower>99999</maxPower>").count() as u64
    );
    assert!(count("missing-references") >= text.matches("Carrier=99<").count() as u64);
    assert!(count("missing-references") > 0 && count("cell-max-power") > 0);
    assert_eq!(count("xml-errors"), 0);
    screenshot(&mut harness, "checks");

    // An example goes to its line.
    let first = &report
        .results
        .iter()
        .find(|r| r.count > 0)
        .unwrap()
        .examples[0];
    let line = text[..first.offset as usize].matches('\n').count() as u64;
    harness
        .get_all_by_label(&format!("line {}", line + 1))
        .next()
        .unwrap()
        .click();
    harness.run_steps(3);
    assert_eq!(cursor(&harness), Some(line));
}

/// Opening a file a pack decoder handles asks first, shows the command until it's trusted,
/// and decodes into FILE.txt in a new tab; opening it again offers the earlier text, and the
/// file can always be opened as it is.
#[test]
fn pack_decoder_opens_a_binary_file_as_text() {
    let python = std::process::Command::new("python3")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !python {
        eprintln!("python3 not found; skipped");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let frm = dir.path().join("capture.frm");
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../testdata/packs/example-frames/samples/capture.frm"),
        &frm,
    )
    .unwrap();
    let mut harness = harness_with(vec![frm.clone()], store_with_packs(config.path()));
    harness.run_steps(3);
    assert!(harness.state().has_dialog());
    assert!(harness.state().tabs().is_empty());
    harness.get_by_label_contains("This looks like frame records (pack example-frames)");
    harness.get_by_label_contains("python3 tools/decode_frames.py {file}");
    screenshot(&mut harness, "decode-prompt");
    harness.get_by_label("Trust and Decode").click();
    step_until(&mut harness, "the decoder", |app| {
        app.tabs().first().is_some_and(|t| {
            t.gunzip
                .as_ref()
                .is_some_and(|g| matches!(g.state, crate::tab::GunzipState::Done { .. }))
        })
    });
    settle(&mut harness);
    let output = dir.path().join("capture.frm.txt");
    let tab = &harness.state().tabs()[0];
    assert_eq!(tab.path, output);
    let text = std::fs::read_to_string(&output).unwrap();
    assert_eq!(text.lines().count(), 200);
    assert!(
        text.starts_with("2026-01-15T00:00:00.244Z INFO  #0 "),
        "{}",
        &text[..60]
    );
    assert_eq!(
        crate::log_view::RowSource::row_count(&tab.file_rows().unwrap()),
        200
    );
    harness.run_steps(2);
    screenshot(&mut harness, "decoded");

    // Again: trusted now, and the earlier text is there.
    harness.state_mut().open(&frm);
    harness.run_steps(2);
    harness.get_by_label("Decode Again");
    harness.get_by_label("Open the Earlier Text").click();
    harness.run_steps(2);
    assert_eq!(harness.state().tabs().len(), 1, "the open tab is reused");

    // As it is: the bytes themselves, which the font draws as boxes, as the app does.
    harness
        .ctx
        .set_missing_glyph_policy(egui::MissingGlyphPolicy::Tofu);
    harness.state_mut().open(&frm);
    harness.run_steps(2);
    harness.get_by_label("Open as It Is").click();
    harness.run_steps(2);
    let tabs = harness.state().tabs();
    assert_eq!(tabs.len(), 2);
    assert_eq!(tabs[1].path, frm);
}

/// A pack plugin runs from the View menu once trusted, its findings appear, and a tool shows its
/// output for the object at the cursor.
#[test]
fn plugins_run_from_the_menu() {
    let python = std::process::Command::new("python3")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !python {
        eprintln!("python3 not found; skipped");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let xml = sample_xml(dir.path(), "inventory.xml", 400_000);
    let text = std::fs::read_to_string(&xml).unwrap();
    let mut harness = harness_with(vec![xml.clone()], store_with_packs(config.path()));
    settle(&mut harness);
    settle_objects(&mut harness);

    harness.get_by_label("View").click();
    harness.run_steps(2);
    harness.get_by_label("Analyzers").click();
    harness.run_steps(2);
    harness
        .get_by_label("Cells with unusual maximum power")
        .click();
    harness.run_steps(3);
    // Not trusted yet: mlog asks, showing the command.
    harness.get_by_label("Run plugin inventory-analyzers?");
    harness.get_by_label("python3 tools/inventory_plugin.py");
    screenshot(&mut harness, "plugin-trust");
    harness.get_by_label("Trust and Run").click();
    step_until(&mut harness, "the analyzer", |app| {
        app.plugins().result().is_some()
    });
    let summary = harness.state().plugins().result().unwrap().unwrap();
    let planted = text.matches("<maxPower>99999</maxPower>").count();
    assert!(planted > 0);
    assert!(summary.starts_with(&format!("{planted} of ")), "{summary}");
    step_until(&mut harness, "the findings", |app| {
        app.findings_open() && app.tabs()[0].findings.list.len() == planted.min(20)
    });
    let finding = harness.state().tabs()[0].findings.list[0].clone();
    assert_eq!(finding.source, "inventory-analyzers");
    harness.run_steps(2);
    screenshot(&mut harness, "plugin-run");

    // The finding's link goes to the cell; the tool explains the path of the object there.
    let line = finding.line.unwrap();
    harness
        .get_all_by_label(&format!("line {}", format::count(line + 1)))
        .next()
        .unwrap()
        .click();
    harness.run_steps(3);
    assert_eq!(cursor(&harness), Some(line));
    harness.get_by_label("View").click();
    harness.run_steps(2);
    harness.get_by_label("Tools").click();
    harness.run_steps(2);
    harness.get_by_label("Explain the object's path").click();
    harness.run_steps(3);
    harness.get_by_label("Trust and Run").click();
    step_until(&mut harness, "the tool", |app| {
        app.plugins()
            .result()
            .is_some_and(|r| r.is_ok_and(|out| out.contains("Cell: ")))
    });
    let out = harness.state().plugins().result().unwrap().unwrap();
    let object = finding.object.unwrap();
    let last = object.rsplit(',').next().unwrap().replace('=', ": ");
    assert!(out.contains(&last), "{out}");
    harness.run_steps(2);
    screenshot(&mut harness, "plugin-tool");
}

fn sample_csv(dir: &Path, name: &str, bytes: u64) -> PathBuf {
    let path = dir.join(name);
    let mut out = std::fs::File::create(&path).unwrap();
    let mut rng = mlog_gen::rng::Rng::new(5);
    let opts = mlog_gen::csv::CsvOptions {
        quote_rate: 0.1,
        ..Default::default()
    };
    mlog_gen::csv::generate(&mut out, &opts, bytes, &mut rng).unwrap();
    path
}

/// A CSV opens as a table: rows span quoted newlines, the cursor follows searches and moves
/// the text view's cursor, columns hide, and the detail pane shows a row's fields.
#[test]
fn csv_files_open_as_tables() {
    let dir = tempfile::tempdir().unwrap();
    let csv = sample_csv(dir.path(), "readings.csv", 300_000);
    let text = std::fs::read_to_string(&csv).unwrap();
    let mut harness = harness(vec![csv.clone()]);
    settle(&mut harness);
    step_until(&mut harness, "the records", |app| {
        app.tabs()[0]
            .table
            .as_ref()
            .is_some_and(|t| t.records().is_some() && !t.names.is_empty())
    });
    let table = harness.state().tabs()[0].table.as_ref().unwrap();
    assert!(table.dialect.header);
    assert_eq!(table.names[0], "id");
    let records = table.records().unwrap().clone();
    assert!(records.multiline(), "the sample has quoted newlines");
    // mlog-gen numbers rows from 1, so the last id is the row count.
    let rows = table.row_count();
    let last_line = table.line_of_row(rows - 1).unwrap();
    let last_id: u64 = text
        .lines()
        .nth(last_line as usize)
        .unwrap()
        .split(',')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(last_id, rows);
    harness.run_steps(2);
    screenshot(&mut harness, "table");

    // End goes to the last row, and the text view's cursor follows.
    press(&mut harness, Key::End);
    harness.run_steps(2);
    let tab = &harness.state().tabs()[0];
    assert_eq!(tab.table.as_ref().unwrap().view.cursor, Some(rows - 1));
    assert_eq!(tab.main.cursor, Some(last_line));

    // A search result moves the table.
    harness.key_press_modifiers(Modifiers::COMMAND, Key::F);
    harness.run_steps(2);
    type_text(&mut harness, "DOWN");
    press(&mut harness, Key::Enter);
    settle_search(&mut harness);
    harness.state_mut().tabs_mut()[0].filtered.want_focus = true;
    harness.run_steps(2);
    type_text(&mut harness, "5j");
    harness.run_steps(3);
    let tab = &harness.state().tabs()[0];
    let line = tab.main.cursor.unwrap();
    let table = tab.table.as_ref().unwrap();
    assert_eq!(table.view.cursor, table.row_of_line(line));
    assert!(text.lines().nth(line as usize).unwrap().contains("DOWN"));

    // Hide a column from the Columns menu.
    harness.get_by_label("Columns").click();
    harness.run_steps(2);
    harness
        .get_by_role_and_label(egui::accesskit::Role::CheckBox, "region")
        .click();
    harness.run_steps(2);
    let table = harness.state().tabs()[0].table.as_ref().unwrap();
    assert_eq!(table.view.hidden_columns(), 1);
    press(&mut harness, Key::Escape);
    harness.run_steps(2);

    // Row details.
    harness.get_by_label("Row Details").click();
    harness.run_steps(3);
    let cursor_row = harness.state().tabs()[0]
        .table
        .as_ref()
        .unwrap()
        .view
        .cursor
        .unwrap();
    harness.get_by_label(&format!("Row {}", format::count(cursor_row + 1)));
    screenshot(&mut harness, "table-detail");

    // Back to text, at the same line.
    harness.get_by_label("Text View").click();
    harness.run_steps(3);
    let tab = &harness.state().tabs()[0];
    assert!(tab.table.is_none());
    assert_eq!(tab.main.cursor, Some(line));
}

/// Filters and sorting: the filter box keeps matching rows, a header click sorts them, the
/// cursor still moves the text view, and "Filter to" adds to the filter.
#[test]
fn csv_tables_filter_and_sort() {
    use mlog_core::table_query::SortKey;
    let dir = tempfile::tempdir().unwrap();
    let csv = sample_csv(dir.path(), "readings.csv", 300_000);
    let mut harness = harness(vec![csv.clone()]);
    settle(&mut harness);
    let ready = |app: &MlogApp| {
        app.tabs()[0]
            .table
            .as_ref()
            .is_some_and(|t| t.records().is_some() && !t.names.is_empty() && t.busy().is_none())
    };
    step_until(&mut harness, "the records", ready);
    // Every row's fields, to check against.
    let rows: Vec<mlog_core::table::Row> = {
        let tab = &harness.state().tabs()[0];
        let table = tab.table.as_ref().unwrap();
        let snapshot = tab.doc.as_ref().unwrap().snapshot();
        let records = table.records().unwrap();
        mlog_core::table::read_rows(
            &snapshot,
            records,
            &table.dialect,
            1,
            records.len(),
            1 << 20,
        )
        .unwrap()
    };
    let down: Vec<&mlog_core::table::Row> = rows.iter().filter(|r| r.fields[4] == "DOWN").collect();
    assert!(down.len() > 10);

    // Type a filter and apply it.
    harness.state_mut().tabs_mut()[0]
        .table
        .as_mut()
        .unwrap()
        .query
        .filter_text = "status = DOWN".into();
    harness.run_steps(2);
    harness.get_by_label("Apply").click();
    harness.run_steps(2);
    step_until(&mut harness, "the filter", ready);
    let table = harness.state().tabs()[0].table.as_ref().unwrap();
    assert!(table.filtered());
    assert_eq!(table.row_count(), down.len() as u64);
    assert_eq!(table.line_of_row(0), Some(down[0].line));

    // Click a header: ascending; again: descending.
    harness.get_by_label("value_a").click();
    harness.run_steps(2);
    step_until(&mut harness, "the sort", ready);
    let value_a = harness.state().tabs()[0]
        .table
        .as_ref()
        .unwrap()
        .names
        .iter()
        .position(|n| n == "value_a")
        .unwrap();
    assert_eq!(
        harness.state().tabs()[0].table.as_ref().unwrap().sort_key(),
        Some(SortKey {
            column: value_a,
            descending: false
        })
    );
    harness.get_by_label("value_a").click();
    harness.run_steps(2);
    step_until(&mut harness, "the sort", ready);
    let table = harness.state().tabs()[0].table.as_ref().unwrap();
    assert_eq!(
        table.sort_key(),
        Some(SortKey {
            column: value_a,
            descending: true
        })
    );
    let mut want: Vec<(f64, u64)> = down
        .iter()
        .map(|r| (r.fields[value_a].parse::<f64>().unwrap(), r.line))
        .collect();
    want.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
    for row in [0u64, 1, 2, down.len() as u64 - 1] {
        assert_eq!(
            table.line_of_row(row),
            Some(want[row as usize].1),
            "row {row}"
        );
    }

    // Moving in the sorted table moves the text view's cursor.
    harness.state_mut().tabs_mut()[0]
        .table
        .as_mut()
        .unwrap()
        .view
        .want_focus = true;
    harness.run_steps(2);
    press(&mut harness, Key::Home);
    press(&mut harness, Key::ArrowDown);
    harness.run_steps(2);
    assert_eq!(cursor(&harness), Some(want[1].1));
    screenshot(&mut harness, "table-filter-sort");

    // "Filter to" a value adds to the filter.
    let region = rows.iter().find(|r| r.line == want[1].1).unwrap().fields[2].clone();
    let tab = &mut harness.state_mut().tabs_mut()[0];
    tab.table
        .as_mut()
        .unwrap()
        .filter_to(crate::table_view::FilterValue {
            column: 2,
            value: region.clone(),
            exclude: false,
        });
    step_until(&mut harness, "the second filter", ready);
    let table = harness.state().tabs()[0].table.as_ref().unwrap();
    assert_eq!(
        table.query.filter_text,
        format!("status = DOWN and region = {region}")
    );
    let both = down.iter().filter(|r| r.fields[2] == region).count() as u64;
    assert_eq!(table.row_count(), both);
    // Still sorted, and the cursor is still on its row.
    assert!(table.sort_key().is_some());
    assert_eq!(
        table.line_of_row(table.view.cursor.unwrap()),
        Some(want[1].1)
    );

    // A bad filter explains itself and keeps the rows.
    harness.state_mut().tabs_mut()[0]
        .table
        .as_mut()
        .unwrap()
        .query
        .filter_text = "state = UP".into();
    harness.run_steps(2);
    harness.get_by_label("Apply").click();
    harness.run_steps(2);
    let table = harness.state().tabs()[0].table.as_ref().unwrap();
    assert!(
        table
            .query
            .filter_error
            .as_deref()
            .unwrap()
            .contains("no column \"state\"")
    );
    assert_eq!(table.row_count(), both);
    harness.run_steps(2);
    screenshot(&mut harness, "table-filter-error");

    // Clear: every row again, still sorted.
    harness.get_by_label("Clear").click();
    harness.run_steps(2);
    step_until(&mut harness, "every row", ready);
    let table = harness.state().tabs()[0].table.as_ref().unwrap();
    assert!(!table.filtered());
    assert_eq!(table.row_count(), rows.len() as u64);
    assert!(table.sort_key().is_some());
}

/// Column statistics: from a header's menu, over the rows shown; clicking a common value
/// filters to it, and the statistics follow the filter.
#[test]
fn table_column_statistics() {
    let dir = tempfile::tempdir().unwrap();
    let csv = sample_csv(dir.path(), "readings.csv", 300_000);
    let mut harness = harness(vec![csv.clone()]);
    settle(&mut harness);
    let ready = |app: &MlogApp| {
        app.tabs()[0].table.as_ref().is_some_and(|t| {
            t.records().is_some()
                && !t.names.is_empty()
                && t.busy().is_none()
                && t.query.stats.as_ref().is_none_or(|s| !s.busy())
        })
    };
    step_until(&mut harness, "the records", ready);
    let rows: Vec<mlog_core::table::Row> = {
        let tab = &harness.state().tabs()[0];
        let table = tab.table.as_ref().unwrap();
        let snapshot = tab.doc.as_ref().unwrap().snapshot();
        let records = table.records().unwrap();
        mlog_core::table::read_rows(
            &snapshot,
            records,
            &table.dialect,
            1,
            records.len(),
            1 << 20,
        )
        .unwrap()
    };
    let status = 4;
    let mut counts: std::collections::HashMap<&str, u64> = Default::default();
    for r in &rows {
        *counts.entry(r.fields[status].as_str()).or_default() += 1;
    }
    let mut want: Vec<(String, u64)> = counts.iter().map(|(v, n)| (v.to_string(), *n)).collect();
    want.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));

    // The header's menu opens the window.
    harness.get_by_label("status").click_secondary();
    harness.run_steps(2);
    harness.get_by_label("Column Statistics…").click();
    harness.run_steps(2);
    step_until(&mut harness, "the statistics", ready);
    let stats = harness.state().tabs()[0]
        .table
        .as_ref()
        .unwrap()
        .query
        .stats
        .as_ref()
        .unwrap();
    assert_eq!(stats.column, status);
    let result = stats.result.as_ref().unwrap();
    assert_eq!(result.rows, rows.len() as u64);
    assert_eq!(result.distinct, want.len() as u64);
    assert_eq!(result.top, want);
    harness.get_by_label("Different values");
    screenshot(&mut harness, "table-stats");

    // Clicking a value filters to it; the statistics are counted again over those rows.
    let (value, n) = want[1].clone();
    harness.get_by_label(&value).click();
    harness.run_steps(2);
    step_until(&mut harness, "the filter and statistics", ready);
    let table = harness.state().tabs()[0].table.as_ref().unwrap();
    assert_eq!(table.query.filter_text, format!("status = {value}"));
    assert_eq!(table.row_count(), n);
    let result = table.query.stats.as_ref().unwrap().result.as_ref().unwrap();
    assert_eq!(result.rows, n);
    assert_eq!(result.top, vec![(value.clone(), n)]);
    harness.get_by_label_contains("rows that pass the filter");
}

/// An XML log with no ids: generic indexing takes its repeated element as records, which the
/// object table shows with their attributes and child text as columns.
#[test]
fn flat_xml_records_in_the_object_table() {
    let dir = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let path = dir.path().join("events.xml");
    let mut text = String::from("<?xml version=\"1.0\"?>\n<events>\n");
    for i in 0..500 {
        let level = ["INFO", "INFO", "WARN", "ERROR"][i % 4];
        text.push_str(&format!(
            "  <event time=\"2026-01-01T00:{:02}:{:02}Z\" level=\"{level}\">\n    \
             <source>worker-{}</source>\n    <message>job {i} done</message>\n  </event>\n",
            i / 60,
            i % 60,
            i % 7
        ));
    }
    text.push_str("</events>\n");
    std::fs::write(&path, &text).unwrap();
    let mut harness = harness_with(vec![path.clone()], Store::in_dir(config.path()));
    settle(&mut harness);
    harness.get_by_label("Index objects").click();
    settle_objects(&mut harness);
    let index = harness.state().tabs()[0]
        .objects
        .as_ref()
        .unwrap()
        .index
        .clone()
        .unwrap();
    assert_eq!(index.len(), 500);
    assert_eq!(index.path(499).unwrap(), "event=500");

    // From the first line, which no record holds, the table shows the next one's class.
    harness.get_by_label("View").click();
    harness.run_steps(2);
    harness.get_by_label("Object Table").click();
    let ready = |app: &MlogApp| {
        app.tabs()[0]
            .object_table
            .as_ref()
            .is_some_and(|t| t.ready() && t.busy().is_none())
    };
    step_until(&mut harness, "the object table", ready);
    harness.run_steps(3);
    let t = harness.state().tabs()[0].object_table.as_ref().unwrap();
    assert_eq!(t.class_name(), Some("event"));
    assert_eq!(t.total_rows(), 500);
    assert_eq!(t.view.cursor, Some(0));
    assert_eq!(t.columns, ["path", "time", "level", "source", "message"]);
    let row = crate::table_view::TableSource::rows(&t.source().unwrap(), 2, 1);
    assert_eq!(
        row[0].cells,
        [
            "event=3",
            "2026-01-01T00:00:02Z",
            "WARN",
            "worker-2",
            "job 2 done"
        ]
    );
    screenshot(&mut harness, "flat-xml-table");

    // Filters work as on any table.
    harness.state_mut().tabs_mut()[0]
        .object_table
        .as_mut()
        .unwrap()
        .query
        .filter_text = "level = ERROR and source = worker-3".into();
    harness.run_steps(2);
    harness.get_by_label("Apply").click();
    harness.run_steps(2);
    step_until(&mut harness, "the filter", ready);
    let want = (0..500).filter(|i| i % 4 == 3 && i % 7 == 3).count() as u64;
    let t = harness.state().tabs()[0].object_table.as_ref().unwrap();
    assert_eq!(t.row_count(), want);
}

/// An XML file's objects as a table: the class at the cursor, filters and sorting over its
/// objects, the cursor kept in step with the text view, and another class picked.
#[test]
fn object_tables() {
    use mlog_core::table_query::SortKey;
    let dir = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let xml = sample_xml(dir.path(), "inventory.xml", 400_000);
    let text = std::fs::read_to_string(&xml).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    let mut harness = harness_with(vec![xml.clone()], store_with_packs(config.path()));
    settle(&mut harness);
    settle_objects(&mut harness);

    // Put the cursor in the fourth cell, and show the cells as a table.
    let cells: Vec<u64> = lines
        .iter()
        .enumerate()
        .filter(|(_, l)| l.contains("<type>Cell</type>"))
        .map(|(i, _)| i as u64 - 1)
        .collect();
    type_text(&mut harness, &format!("{}G", cells[3] + 3));
    harness.get_by_label("View").click();
    harness.run_steps(2);
    harness.get_by_label("Object Table").click();
    let ready = |app: &MlogApp| {
        app.tabs()[0]
            .object_table
            .as_ref()
            .is_some_and(|t| t.ready() && t.busy().is_none())
    };
    step_until(&mut harness, "the object table", ready);
    harness.run_steps(3);
    let t = harness.state().tabs()[0].object_table.as_ref().unwrap();
    assert_eq!(t.class_name(), Some("Cell"));
    assert_eq!(t.total_rows(), cells.len() as u64);
    assert_eq!(t.view.cursor, Some(3), "the table follows the text cursor");
    let col = |t: &crate::object_table_ui::ObjectTableView, name: &str| {
        t.columns
            .iter()
            .position(|c| c == name)
            .unwrap_or_else(|| panic!("no column {name} in {:?}", t.columns))
    };
    let (power, oper) = (col(t, "maxPower"), col(t, "operState"));
    assert_eq!(t.columns[0], "path");

    // Every object's cells, to check against.
    let rows: Vec<Vec<String>> = {
        let source = t.source().unwrap();
        crate::table_view::TableSource::rows(&source, 0, cells.len() as u64)
            .into_iter()
            .map(|r| r.cells)
            .collect()
    };
    assert_eq!(rows.len(), cells.len());
    assert!(rows[0][0].ends_with("Cell=CELL01"), "{}", rows[0][0]);

    // Filter.
    harness.state_mut().tabs_mut()[0]
        .object_table
        .as_mut()
        .unwrap()
        .query
        .filter_text = "maxPower > 30 and operState = ENABLED".into();
    harness.run_steps(2);
    harness.get_by_label("Apply").click();
    harness.run_steps(2);
    step_until(&mut harness, "the filter", ready);
    let want: Vec<usize> = (0..rows.len())
        .filter(|&i| rows[i][oper] == "ENABLED" && rows[i][power].parse::<u32>().unwrap() > 30)
        .collect();
    let t = harness.state().tabs()[0].object_table.as_ref().unwrap();
    assert_eq!(t.row_count(), want.len() as u64);

    // Sort by clicking the header: ascending, then descending.
    harness.get_by_label("maxPower").click();
    harness.run_steps(2);
    step_until(&mut harness, "the sort", ready);
    harness.get_by_label("maxPower").click();
    harness.run_steps(2);
    step_until(&mut harness, "the sort", ready);
    let t = harness.state().tabs()[0].object_table.as_ref().unwrap();
    assert_eq!(
        t.sort_key(),
        Some(SortKey {
            column: power,
            descending: true
        })
    );
    let mut sorted: Vec<(u32, usize)> = want
        .iter()
        .map(|&i| (rows[i][power].parse().unwrap(), i))
        .collect();
    sorted.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    let source = t.source().unwrap();
    let shown: Vec<u64> = crate::table_view::TableSource::rows(&source, 0, 5)
        .iter()
        .map(|r| r.original)
        .collect();
    let expected: Vec<u64> = sorted.iter().take(5).map(|&(_, i)| i as u64).collect();
    assert_eq!(shown, expected);

    // Moving in the table moves the text view to the object's line.
    harness.state_mut().tabs_mut()[0]
        .object_table
        .as_mut()
        .unwrap()
        .view
        .want_focus = true;
    harness.run_steps(2);
    press(&mut harness, Key::Home);
    harness.run_steps(2);
    assert_eq!(cursor(&harness), Some(cells[sorted[0].1]));
    harness.get_by_label("Row Details").click();
    harness.run_steps(3);
    screenshot(&mut harness, "object-table");

    // Another class: the sites.
    {
        let tab = &mut harness.state_mut().tabs_mut()[0];
        let snapshot = tab.doc.as_ref().unwrap().snapshot();
        let t = tab.object_table.as_mut().unwrap();
        let site = t.index_class("Site").unwrap();
        t.open_class(site, &snapshot);
    }
    step_until(&mut harness, "the sites", ready);
    let t = harness.state().tabs()[0].object_table.as_ref().unwrap();
    assert_eq!(t.class_name(), Some("Site"));
    assert_eq!(
        t.total_rows(),
        lines.iter().filter(|l| l.contains("<Site id=")).count() as u64
    );
    assert!(!t.query.filtered(), "a new class starts unfiltered");

    // Back to text, at the object's line.
    harness.get_by_label("Text View").click();
    harness.run_steps(2);
    let tab = &harness.state().tabs()[0];
    assert!(tab.object_table.is_none());
    assert_eq!(tab.main.cursor, Some(cells[sorted[0].1]));
}

/// With `MLOG_BIG_XML` and `MLOG_BIG_CLASS` (and packs on `MLOG_PACK_PATH`; optionally
/// `MLOG_BIG_WHERE` a filter and `MLOG_BIG_SORT` a column): opens the class as an object table
/// and times listing it, frames while scrolling and jumping, a filter and a sort.
#[test]
#[ignore]
fn big_object_table_timing() {
    let (Some(path), Some(class)) = (
        std::env::var_os("MLOG_BIG_XML"),
        std::env::var("MLOG_BIG_CLASS").ok(),
    ) else {
        return;
    };
    let mut harness = harness_with(vec![PathBuf::from(path)], Store::default_location());
    let deadline = Instant::now() + Duration::from_secs(600);
    let ready = |app: &MlogApp| {
        app.tabs()[0]
            .object_table
            .as_ref()
            .is_some_and(|t| t.ready() && t.busy().is_none())
    };
    let wait = |harness: &mut Harness<'_, MlogApp>, what: &str| {
        let t = Instant::now();
        let mut worst = Duration::ZERO;
        while !ready(harness.state()) {
            let f = Instant::now();
            harness.step();
            worst = worst.max(f.elapsed());
            assert!(Instant::now() < deadline, "{what} never finished");
            std::thread::sleep(Duration::from_millis(5));
        }
        eprintln!(
            "{what}: {:.2} s, worst frame meanwhile {:.1} ms",
            t.elapsed().as_secs_f64(),
            worst.as_secs_f64() * 1000.0
        );
    };
    loop {
        harness.step();
        if harness.state().tabs()[0]
            .objects
            .as_ref()
            .is_some_and(|o| o.index.is_some() || o.error.is_some())
        {
            break;
        }
        assert!(Instant::now() < deadline, "indexes never finished");
        std::thread::sleep(Duration::from_millis(20));
    }
    harness.state_mut().tabs_mut()[0].show_object_table();
    {
        let tab = &mut harness.state_mut().tabs_mut()[0];
        let snapshot = tab.doc.as_ref().unwrap().snapshot();
        let t = tab.object_table.as_mut().unwrap();
        let number = t.index_class(&class).expect("no such class");
        t.open_class(number, &snapshot);
    }
    wait(&mut harness, "listing the class");
    let rows = harness.state().tabs()[0]
        .object_table
        .as_ref()
        .unwrap()
        .total_rows();
    eprintln!("{} rows", format::count(rows));
    let mut worst = Duration::ZERO;
    let mut total = Duration::ZERO;
    for i in 0..60u64 {
        let t = harness.state_mut().tabs_mut()[0]
            .object_table
            .as_mut()
            .unwrap();
        if i % 2 == 0 {
            t.view.jump_to_row(rows / 60 * i + 11);
        } else {
            t.view.viewport.scroll_by(30.0);
        }
        let f = Instant::now();
        harness.step();
        worst = worst.max(f.elapsed());
        total += f.elapsed();
    }
    eprintln!(
        "frames while jumping and scrolling: worst {:.1} ms, mean {:.1} ms",
        worst.as_secs_f64() * 1000.0,
        total.as_secs_f64() * 1000.0 / 60.0
    );
    if let Ok(filter) = std::env::var("MLOG_BIG_WHERE") {
        let t = harness.state_mut().tabs_mut()[0]
            .object_table
            .as_mut()
            .unwrap();
        t.query.filter_text = filter;
        let columns = t.columns.clone();
        t.query.apply_filter(&columns, &mut t.view);
        wait(&mut harness, "the filter");
        let t = harness.state().tabs()[0].object_table.as_ref().unwrap();
        eprintln!("{} rows match", format::count(t.row_count()));
    }
    if let Ok(name) = std::env::var("MLOG_BIG_SORT") {
        let t = harness.state_mut().tabs_mut()[0]
            .object_table
            .as_mut()
            .unwrap();
        let column = t
            .columns
            .iter()
            .position(|c| *c == name)
            .expect("no such column");
        t.set_sort(Some(mlog_core::table_query::SortKey {
            column,
            descending: true,
        }));
        wait(&mut harness, "the sort");
    }
    harness.run_steps(2);
    screenshot(&mut harness, "big-object-table");
}

/// Find and Replace: a preview, redaction, a new file that opens in a tab, and the file
/// itself after confirming.
#[test]
fn find_and_replace() {
    let dir = tempfile::tempdir().unwrap();
    let log = sample_log(dir.path(), "app.log", 200_000);
    let text = std::fs::read_to_string(&log).unwrap();
    let mut harness = harness(vec![log.clone()]);
    settle(&mut harness);
    let idle = |app: &MlogApp| !app.tabs()[0].replace.busy();

    // Cmd+Option+F opens the window, with the output next to the file.
    harness.key_press_modifiers(Modifiers::COMMAND | Modifiers::ALT, Key::F);
    harness.run_steps(3);
    let w = &harness.state().tabs()[0].replace;
    assert!(w.open);
    assert!(w.output.ends_with("app.replaced.log"), "{}", w.output);
    {
        let w = &mut harness.state_mut().tabs_mut()[0].replace;
        w.rules[0].find = r"Connection (\d+) opened".into();
        w.rules[0].replacement = "conn #$1 up".into();
    }
    harness.run_steps(2);
    harness.get_by_label("Preview").click();
    harness.run_steps(2);
    step_until(&mut harness, "the preview", idle);
    harness.run_steps(3);
    // `Connection (\d+) opened` -> `conn #$1 up`, by hand.
    let replace = |line: &str| -> String {
        let mut out = String::new();
        let mut rest = line;
        while let Some(i) = rest.find("Connection ") {
            let after = &rest[i + 11..];
            let digits = after.bytes().take_while(u8::is_ascii_digit).count();
            if digits > 0 && after[digits..].starts_with(" opened") {
                out.push_str(&rest[..i]);
                out.push_str(&format!("conn #{} up", &after[..digits]));
                rest = &after[digits + 7..];
            } else {
                out.push_str(&rest[..i + 11]);
                rest = after;
            }
        }
        out.push_str(rest);
        out
    };
    let want: Vec<String> = text.split('\n').map(replace).collect();
    let changed = text.split('\n').zip(&want).filter(|(a, b)| a != b).count();
    let want = want.join("\n");
    harness.get_by_label_contains(&format!("{} of ", format::count(changed as u64)));
    assert!(
        !dir.path().join("app.replaced.log").exists(),
        "a preview writes nothing"
    );

    // Redact IP addresses as well.
    harness.get_by_label("IP addresses").click();
    harness.get_by_label("Preview").click();
    harness.run_steps(2);
    step_until(&mut harness, "the preview", idle);
    harness.run_steps(3);
    screenshot(&mut harness, "replace-preview");

    // Write a new file, and open it.
    harness.get_by_label("Write").click();
    harness.run_steps(2);
    step_until(&mut harness, "the write", idle);
    harness.run_steps(2);
    let written = std::fs::read_to_string(dir.path().join("app.replaced.log")).unwrap();
    let redactor = mlog_core::redact::Redactor::new(&mlog_core::redact::RedactSettings {
        ip: true,
        ..mlog_core::redact::RedactSettings::none()
    })
    .unwrap();
    let want_redacted: Vec<String> = want.split('\n').map(|l| redactor.redact(l)).collect();
    assert!(
        written == want_redacted.join("\n"),
        "the written file differs"
    );
    assert_eq!(
        std::fs::read_to_string(&log).unwrap(),
        text,
        "the original stays"
    );
    harness.get_by_label("Open").click();
    harness.run_steps(3);
    assert_eq!(harness.state().tabs().len(), 2);
    assert!(harness.state().tabs()[1].path.ends_with("app.replaced.log"));

    // Back on the first tab: change the file itself, after confirming.
    harness.get_by_label("app.log").click();
    harness.run_steps(2);
    {
        let w = &mut harness.state_mut().tabs_mut()[0].replace;
        w.redact = mlog_core::redact::RedactSettings::none();
        w.rules[0].find = "INFO ".into();
        w.rules[0].mode = mlog_core::search::Mode::Fixed;
        w.rules[0].replacement = "info ".into();
    }
    harness.get_by_label("Change this file itself").click();
    harness.run_steps(2);
    harness.get_by_label("Replace…").click();
    harness.run_steps(2);
    harness.get_by_label_contains("This rewrites app.log");
    harness.get_by_label("Replace in This File").click();
    harness.run_steps(2);
    step_until(&mut harness, "the replace", idle);
    assert_eq!(
        std::fs::read_to_string(&log).unwrap(),
        text.replace("INFO ", "info ")
    );

    // Not while following.
    harness.state_mut().tabs_mut()[0].main.follow = true;
    harness.run_steps(2);
    assert!(!harness.state().tabs()[0].replace.in_place);
}

/// Several rules, applied in turn: the second sees the first's output, and moving a rule up
/// changes the result. An invalid rule is named.
#[test]
fn replace_with_several_rules() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("app.log");
    let mut text = String::new();
    for i in 0..5000 {
        text.push_str(&format!("{i} user=alice level=WARN took {}ms\n", i % 70));
    }
    std::fs::write(&log, &text).unwrap();
    let mut harness = harness(vec![log.clone()]);
    settle(&mut harness);
    let idle = |app: &MlogApp| !app.tabs()[0].replace.busy();
    harness.key_press_modifiers(Modifiers::COMMAND | Modifiers::ALT, Key::F);
    harness.run_steps(3);
    harness.get_by_label("Add Rule").click();
    harness.run_steps(2);
    harness.get_by_label("Add Rule").click();
    harness.run_steps(2);
    assert_eq!(harness.state().tabs()[0].replace.rules.len(), 3);
    {
        let w = &mut harness.state_mut().tabs_mut()[0].replace;
        w.rules[0].find = "WARN".into();
        w.rules[0].mode = mlog_core::search::Mode::Fixed;
        w.rules[0].replacement = "warn".into();
        // Matches only the first rule's output.
        w.rules[1].find = r"level=([a-z]+)".into();
        w.rules[1].replacement = "[$1]".into();
        w.rules[2].find = "alice".into();
        w.rules[2].replacement = "<user>".into();
    }
    harness.run_steps(2);
    harness.get_by_label("Find 3");
    screenshot(&mut harness, "replace-rules");
    harness.get_by_label("Write").click();
    harness.run_steps(2);
    step_until(&mut harness, "the write", idle);
    let out = dir.path().join("app.replaced.log");
    let want = |l: &str| l.replace("level=WARN", "[warn]").replace("alice", "<user>");
    let wanted: String = text.split_inclusive('\n').map(want).collect();
    assert!(std::fs::read_to_string(&out).unwrap() == wanted);

    // Rule 2 first: it sees WARN, which it doesn't match, before the other rule lowers it.
    harness.get_by_label("Move rule 2 up").click();
    harness.run_steps(2);
    let w = &harness.state().tabs()[0].replace;
    assert_eq!(w.rules[0].find, r"level=([a-z]+)");
    assert_eq!(w.rules[1].find, "WARN");
    harness.get_by_label("Write").click();
    harness.run_steps(2);
    step_until(&mut harness, "the write", idle);
    let want = |l: &str| l.replace("WARN", "warn").replace("alice", "<user>");
    let wanted: String = text.split_inclusive('\n').map(want).collect();
    assert!(std::fs::read_to_string(&out).unwrap() == wanted);

    // A bad pattern names its rule; removing it fixes the run.
    {
        let w = &mut harness.state_mut().tabs_mut()[0].replace;
        w.rules[1].find = "(unclosed".into();
        w.rules[1].mode = mlog_core::search::Mode::Regex;
    }
    harness.get_by_label("Preview").click();
    harness.run_steps(2);
    harness.get_by_label_contains("Rule 2: The pattern isn't valid");
    harness.get_by_label("Remove rule 2").click();
    harness.run_steps(2);
    assert_eq!(harness.state().tabs()[0].replace.rules.len(), 2);
    harness.get_by_label("Preview").click();
    harness.run_steps(2);
    step_until(&mut harness, "the preview", idle);
    harness.run_steps(2);
    harness.get_by_label_contains("5,000 of ");
}

/// In a table, one column's fields change, quoted when the new text needs it.
#[test]
fn replace_in_one_column() {
    let dir = tempfile::tempdir().unwrap();
    let csv = dir.path().join("hosts.csv");
    let mut text = String::from("host,note\n");
    for i in 0..300 {
        text.push_str(&format!("h{i}-east,\"east side {i}\"\n"));
    }
    std::fs::write(&csv, &text).unwrap();
    let mut harness = harness(vec![csv.clone()]);
    settle(&mut harness);
    step_until(&mut harness, "the records", |app| {
        app.tabs()[0]
            .table
            .as_ref()
            .is_some_and(|t| t.records().is_some() && !t.names.is_empty())
    });
    harness.key_press_modifiers(Modifiers::COMMAND | Modifiers::ALT, Key::F);
    harness.run_steps(3);
    assert!(
        harness.state().tabs()[0].replace.open,
        "the window opens over a table"
    );
    harness.get_by_label("Column");
    {
        let w = &mut harness.state_mut().tabs_mut()[0].replace;
        w.rules[0].find = "east".into();
        w.rules[0].replacement = "west, far".into();
        w.column = Some(0);
    }
    harness.run_steps(2);
    harness.get_by_label("Write").click();
    harness.run_steps(2);
    step_until(&mut harness, "the write", |app| {
        !app.tabs()[0].replace.busy()
    });
    let written = std::fs::read_to_string(dir.path().join("hosts.replaced.csv")).unwrap();
    let mut want = String::from("host,note\n");
    for i in 0..300 {
        want.push_str(&format!("\"h{i}-west, far\",\"east side {i}\"\n"));
    }
    assert_eq!(written, want);
}
