//! JSON Lines: one JSON object per line. A small fraction of records deviate from the common
//! shape (a missing key, an unexpected key, a type change, unusually deep nesting), which is what
//! a structure profile should flag.

use std::fmt::Write as _;
use std::io::{self, Write};

use crate::common::{Clock, write_ip, write_uuid};
use crate::rng::Rng;

pub struct JsonlOptions {
    /// Fraction of records with an unusual shape.
    pub rare_rate: f64,
}

impl Default for JsonlOptions {
    fn default() -> Self {
        JsonlOptions { rare_rate: 0.001 }
    }
}

/// Writes records until at least `target` bytes are written. Returns the bytes written.
pub fn generate(
    out: &mut dyn Write,
    opts: &JsonlOptions,
    target: u64,
    rng: &mut Rng,
) -> io::Result<u64> {
    let mut clock = Clock::starting(2026, 1, 15);
    let mut written = 0u64;
    let mut line = String::with_capacity(512);
    while written < target {
        line.clear();
        clock.advance(rng.below(50));
        let rare = if rng.chance(opts.rare_rate) {
            rng.range(1, 4)
        } else {
            0
        };

        line.push_str("{\"ts\":\"");
        clock.write(&mut line, true);
        let level = rng.pick(&["INFO", "INFO", "INFO", "DEBUG", "WARN", "ERROR"]);
        let service = rng.pick(&["api", "billing", "search", "auth"]);
        let _ = write!(
            line,
            "\",\"level\":\"{level}\",\"service\":\"{service}\",\"request\":{{\"id\":\""
        );
        write_uuid(&mut line, rng);
        let method = rng.pick(&["GET", "GET", "POST", "PUT", "DELETE"]);
        let status = *rng.pick(&[200, 200, 200, 201, 400, 404, 500]);
        let _ = write!(
            line,
            "\",\"method\":\"{method}\",\"path\":\"/v1/items/{}\",",
            rng.below(100_000)
        );
        if rare == 1 {
            // Type inconsistency: status as a string.
            let _ = write!(line, "\"status\":\"{status}\",");
        } else {
            let _ = write!(line, "\"status\":{status},");
        }
        let _ = write!(line, "\"duration_ms\":{}}}", rng.range(1, 3000));

        if rare != 2 {
            // rare == 2: the usual "user" object is missing.
            let _ = write!(
                line,
                ",\"user\":{{\"id\":{},\"ip\":\"",
                rng.below(1_000_000)
            );
            write_ip(&mut line, rng);
            line.push_str("\",\"roles\":[\"reader\"");
            if rng.chance(0.2) {
                line.push_str(",\"writer\"");
            }
            line.push_str("]}");
        }
        if rare == 3 {
            // An unexpected key.
            let _ = write!(
                line,
                ",\"debug_dump\":{{\"heap_mb\":{},\"threads\":{}}}",
                rng.range(100, 9000),
                rng.range(4, 512)
            );
        }
        if rare == 4 {
            // Unusually deep nesting.
            let depth = 12;
            line.push_str(",\"context\":");
            for _ in 0..depth {
                line.push_str("{\"next\":");
            }
            line.push_str("null");
            for _ in 0..depth {
                line.push('}');
            }
        }
        line.push_str("}\n");
        out.write_all(line.as_bytes())?;
        written += line.len() as u64;
    }
    Ok(written)
}
