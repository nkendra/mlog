//! Checks that every format is well-formed, deterministic, and contains the features later
//! milestones rely on (stack traces, quoted newlines, unusual records, nested references).

use std::collections::HashSet;
use std::io::Read;

use mlog_gen::csv as gen_csv;
use mlog_gen::output::Output;
use mlog_gen::rng::Rng;
use mlog_gen::{jsonl, log, xml};

fn generate_log(opts: &log::LogOptions, size: u64, seed: u64) -> Vec<u8> {
    let mut buf = Vec::new();
    let written = log::generate(&mut buf, opts, size, &mut Rng::new(seed)).unwrap();
    assert_eq!(written as usize, buf.len());
    buf
}

#[test]
fn log_is_deterministic_and_reaches_the_target_size() {
    let opts = log::LogOptions::default();
    let a = generate_log(&opts, 256 * 1024, 1);
    let b = generate_log(&opts, 256 * 1024, 1);
    let c = generate_log(&opts, 256 * 1024, 2);
    assert_eq!(a, b);
    assert_ne!(a, c);
    assert!(a.len() >= 256 * 1024);
    assert!(a.ends_with(b"\n"));
}

#[test]
fn log_has_traces_payloads_and_long_lines() {
    let opts = log::LogOptions {
        long_line_rate: 0.01,
        long_line_bytes: 10_000,
        ..Default::default()
    };
    let text = String::from_utf8(generate_log(&opts, 2 * 1024 * 1024, 3)).unwrap();
    assert!(text.contains(" ERROR ["));
    assert!(text.contains("\tat com.example."));
    assert!(text.lines().any(|line| line.len() >= 10_000));

    let mut payloads = 0;
    for line in text.lines() {
        if line.starts_with('\t') || line.starts_with("Caused by") {
            continue;
        }
        assert!(
            line.as_bytes()[..4].iter().all(u8::is_ascii_digit),
            "{line}"
        );
        if let Some((_, json)) = line.split_once("Request payload: ") {
            serde_json::from_str::<serde_json::Value>(json).unwrap();
            payloads += 1;
        }
    }
    assert!(payloads > 0);
}

#[test]
fn csv_parses_with_a_fixed_column_count_and_quoted_newlines() {
    for delimiter in *b",\t" {
        let opts = gen_csv::CsvOptions {
            columns: 15,
            delimiter,
            quote_rate: 0.2,
        };
        let mut buf = Vec::new();
        gen_csv::generate(&mut buf, &opts, 512 * 1024, &mut Rng::new(5)).unwrap();

        let mut reader = csv::ReaderBuilder::new()
            .delimiter(delimiter)
            .from_reader(buf.as_slice());
        assert_eq!(reader.headers().unwrap().len(), 15);
        let mut rows = 0;
        let mut multiline = 0;
        for record in reader.records() {
            let record = record.unwrap();
            assert_eq!(record.len(), 15);
            if record.iter().any(|field| field.contains('\n')) {
                multiline += 1;
            }
            rows += 1;
        }
        assert!(rows > 1000);
        assert!(multiline > 0, "some quoted fields should contain newlines");
    }
}

#[test]
fn jsonl_lines_parse_and_include_unusual_shapes() {
    let opts = jsonl::JsonlOptions { rare_rate: 0.2 };
    let mut buf = Vec::new();
    jsonl::generate(&mut buf, &opts, 512 * 1024, &mut Rng::new(9)).unwrap();
    let text = String::from_utf8(buf).unwrap();

    let (mut string_status, mut no_user, mut extra_key, mut deep) = (0, 0, 0, 0);
    for line in text.lines() {
        let value: serde_json::Value = serde_json::from_str(line).unwrap();
        string_status += usize::from(value["request"]["status"].is_string());
        no_user += usize::from(value.get("user").is_none());
        extra_key += usize::from(value.get("debug_dump").is_some());
        deep += usize::from(value.get("context").is_some());
    }
    assert!(string_status > 0 && no_user > 0 && extra_key > 0 && deep > 0);
}

#[test]
fn xml_is_well_formed_and_references_resolve() {
    let opts = xml::XmlOptions { anomaly_rate: 0.0 };
    let mut buf = Vec::new();
    xml::generate(&mut buf, &opts, 1024 * 1024, &mut Rng::new(11)).unwrap();

    // Walk the document, building each object's path (`Class=id`, where a Container's class is
    // its <type> text) and collecting reference values.
    let mut reader = quick_xml::Reader::from_reader(buf.as_slice());
    let mut event_buf = Vec::new();
    let mut stack: Vec<String> = Vec::new();
    let mut path: Vec<(usize, String)> = Vec::new(); // (stack depth, "Class=id")
    let mut pending_container: Option<(usize, String)> = None; // Container awaiting its <type>
    let mut objects = HashSet::new();
    let mut references = Vec::new();
    let mut text = String::new();
    loop {
        match reader.read_event_into(&mut event_buf).unwrap() {
            quick_xml::events::Event::Start(element) => {
                let name = element.name().as_ref().to_string();
                let id = element
                    .try_get_attribute("id")
                    .unwrap()
                    .map(|attr| attr.value.to_string());
                stack.push(name.clone());
                if let Some(id) = id {
                    if name == "Container" {
                        pending_container = Some((stack.len(), id));
                    } else {
                        path.push((stack.len(), format!("{name}={id}")));
                        objects.insert(join(&path));
                    }
                }
                text.clear();
            }
            quick_xml::events::Event::Text(t) => {
                text.push_str(t.as_ref());
            }
            quick_xml::events::Event::End(element) => {
                let name = element.name().as_ref().to_string();
                assert_eq!(stack.last(), Some(&name), "mismatched end tag");
                if name == "type" {
                    let (depth, id) = pending_container
                        .take()
                        .expect("<type> outside a Container");
                    path.push((depth, format!("{}={id}", text.trim())));
                    objects.insert(join(&path));
                }
                if name.ends_with("Ref") || name == "reservedBy" {
                    references.push(text.trim().to_string());
                }
                if path.last().is_some_and(|(depth, _)| *depth == stack.len()) {
                    path.pop();
                }
                stack.pop();
            }
            quick_xml::events::Event::Eof => break,
            _ => {}
        }
        event_buf.clear();
    }
    assert!(stack.is_empty(), "unclosed elements: {stack:?}");
    assert!(objects.len() > 100);
    assert!(!references.is_empty());
    for reference in &references {
        assert!(
            objects.contains(reference),
            "dangling reference {reference}"
        );
    }
}

fn join(path: &[(usize, String)]) -> String {
    path.iter()
        .map(|(_, part)| part.as_str())
        .collect::<Vec<_>>()
        .join(",")
}

#[test]
fn gzip_output_decompresses_to_the_plain_output() {
    let opts = log::LogOptions::default();
    let plain = generate_log(&opts, 128 * 1024, 4);

    let path = std::env::temp_dir().join(format!("mlog-gen-test-{}.log.gz", std::process::id()));
    let mut output = Output::open(Some(&path), true).unwrap();
    log::generate(output.writer(), &opts, 128 * 1024, &mut Rng::new(4)).unwrap();
    output.finish().unwrap();

    let mut decompressed = Vec::new();
    flate2::read::GzDecoder::new(std::fs::File::open(&path).unwrap())
        .read_to_end(&mut decompressed)
        .unwrap();
    std::fs::remove_file(&path).unwrap();
    assert_eq!(decompressed, plain);
}
