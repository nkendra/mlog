//! Delimited tables (CSV, TSV, ...). Some fields are quoted and contain the delimiter, quotes or
//! newlines, so a reader that splits on newlines alone gets the record boundaries wrong.

use std::fmt::Write as _;
use std::io::{self, Write};

use crate::common::Clock;
use crate::rng::Rng;

pub struct CsvOptions {
    /// Number of columns (at least 1).
    pub columns: usize,
    pub delimiter: u8,
    /// Fraction of rows whose `comment` field needs quoting.
    pub quote_rate: f64,
}

impl Default for CsvOptions {
    fn default() -> Self {
        CsvOptions {
            columns: 12,
            delimiter: b',',
            quote_rate: 0.01,
        }
    }
}

const BASE_COLUMNS: &[&str] = &[
    "id",
    "timestamp",
    "region",
    "site",
    "status",
    "value_a",
    "value_b",
    "comment",
];

/// Column names for `columns` columns: the base set, then `metric_1`, `metric_2`, ...
pub fn header(columns: usize) -> Vec<String> {
    (0..columns)
        .map(|i| match BASE_COLUMNS.get(i) {
            Some(name) => (*name).to_string(),
            None => format!("metric_{}", i + 1 - BASE_COLUMNS.len()),
        })
        .collect()
}

/// Writes a header and rows until at least `target` bytes are written. Returns the bytes written.
pub fn generate(
    out: &mut dyn Write,
    opts: &CsvOptions,
    target: u64,
    rng: &mut Rng,
) -> io::Result<u64> {
    let columns = opts.columns.max(1);
    let delimiter = char::from(opts.delimiter);
    let mut row = header(columns).join(&delimiter.to_string());
    row.push('\n');
    out.write_all(row.as_bytes())?;
    let mut written = row.len() as u64;

    let mut clock = Clock::starting(2026, 1, 15);
    let mut id = 0u64;
    while written < target {
        row.clear();
        id += 1;
        clock.advance(rng.below(1000));
        for column in 0..columns {
            if column > 0 {
                row.push(delimiter);
            }
            match column {
                0 => {
                    let _ = write!(row, "{id}");
                }
                1 => clock.write(&mut row, true),
                2 => row.push_str(rng.pick(&["north", "south", "east", "west", "central"])),
                3 => {
                    let _ = write!(row, "SITE{:04}", rng.below(5000));
                }
                4 => row.push_str(rng.pick(&["OK", "OK", "OK", "DEGRADED", "DOWN"])),
                5 => {
                    let _ = write!(row, "{:.3}", rng.unit() * 1000.0);
                }
                6 => {
                    let _ = write!(row, "{}", rng.below(100_000) as i64 - 50_000);
                }
                7 => write_comment(&mut row, opts, rng),
                _ => {
                    let _ = write!(row, "{:.2}", rng.unit() * 100.0);
                }
            }
        }
        row.push('\n');
        out.write_all(row.as_bytes())?;
        written += row.len() as u64;
    }
    Ok(written)
}

fn write_comment(row: &mut String, opts: &CsvOptions, rng: &mut Rng) {
    if !rng.chance(opts.quote_rate) {
        row.push_str(rng.pick(&["", "checked", "auto", "manual override", "pending review"]));
        return;
    }
    let delimiter = char::from(opts.delimiter);
    let text = match rng.below(3) {
        0 => format!("contains{delimiter} the delimiter"),
        1 => "line one\nline two".to_string(),
        _ => "operator said \"restart it\"".to_string(),
    };
    row.push('"');
    row.push_str(&text.replace('"', "\"\""));
    row.push('"');
}
