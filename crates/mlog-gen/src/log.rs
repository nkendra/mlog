//! Application-style log lines: `2026-01-15 08:00:01.103 INFO  [api] message`.
//!
//! Includes the things a log viewer must cope with: a realistic level mix, variable values that
//! error-template mining should group (IPs, ids, durations), multi-line stack traces, embedded
//! JSON payloads, and occasional very long lines.

use std::fmt::Write as _;
use std::io::{self, Write};

use crate::common::{Clock, write_host, write_ip, write_uuid};
use crate::rng::Rng;

pub struct LogOptions {
    /// Fraction of lines at ERROR (about 1% of those are FATAL).
    pub error_rate: f64,
    /// Fraction of lines at WARN.
    pub warn_rate: f64,
    /// Fraction of lines at DEBUG.
    pub debug_rate: f64,
    /// Probability that an ERROR line is followed by a stack trace.
    pub trace_rate: f64,
    /// Fraction of lines carrying an embedded JSON payload.
    pub json_rate: f64,
    /// Fraction of lines that are very long.
    pub long_line_rate: f64,
    /// Approximate length of a very long line, in bytes.
    pub long_line_bytes: usize,
}

impl Default for LogOptions {
    fn default() -> Self {
        LogOptions {
            error_rate: 0.01,
            warn_rate: 0.05,
            debug_rate: 0.30,
            trace_rate: 0.3,
            json_rate: 0.02,
            long_line_rate: 0.0001,
            long_line_bytes: 256 * 1024,
        }
    }
}

const COMPONENTS: &[&str] = &[
    "api",
    "db",
    "cache",
    "auth",
    "scheduler",
    "worker",
    "storage",
    "net",
];

/// Writes log lines until at least `target` bytes are written. Returns the bytes written.
pub fn generate(
    out: &mut dyn Write,
    opts: &LogOptions,
    target: u64,
    rng: &mut Rng,
) -> io::Result<u64> {
    let mut clock = Clock::starting(2026, 1, 15);
    let mut written = 0u64;
    let mut line = String::with_capacity(512);
    while written < target {
        line.clear();
        clock.advance(rng.below(40));
        clock.write(&mut line, false);
        let component = *rng.pick(COMPONENTS);

        if rng.chance(opts.long_line_rate) {
            let _ = write!(line, " INFO  [{component}] Snapshot: [");
            let mut id = 0u64;
            while line.len() < opts.long_line_bytes {
                id += 1;
                let _ = write!(line, "{{\"id\":{id},\"value\":{}}},", rng.below(100_000));
            }
            line.pop();
            line.push_str("]\n");
        } else if rng.chance(opts.json_rate) {
            let _ = write!(line, " INFO  [{component}] Request payload: ");
            write_json_payload(&mut line, rng);
            line.push('\n');
        } else {
            let r = rng.unit();
            let level = if r < opts.error_rate {
                if rng.chance(0.01) { "FATAL" } else { "ERROR" }
            } else if r < opts.error_rate + opts.warn_rate {
                "WARN "
            } else if r < opts.error_rate + opts.warn_rate + opts.debug_rate {
                "DEBUG"
            } else {
                "INFO "
            };
            let _ = write!(line, " {level} [{component}] ");
            match level {
                "FATAL" => {
                    let _ = write!(
                        line,
                        "Out of memory: requested {} bytes",
                        rng.range(1 << 20, 1 << 32)
                    );
                }
                "ERROR" => write_error(&mut line, rng),
                "WARN " => write_warn(&mut line, rng),
                "DEBUG" => write_debug(&mut line, rng),
                _ => write_info(&mut line, rng),
            }
            line.push('\n');
            if level == "ERROR" && rng.chance(opts.trace_rate) {
                write_stack_trace(&mut line, rng);
            }
        }
        out.write_all(line.as_bytes())?;
        written += line.len() as u64;
    }
    Ok(written)
}

fn write_info(s: &mut String, rng: &mut Rng) {
    match rng.below(5) {
        0 => {
            let resource = rng.pick(&["users", "orders", "items", "sessions", "reports"]);
            let status = *rng.pick(&[200, 200, 200, 201, 204, 304]);
            let _ = write!(
                s,
                "GET /api/{resource}/{} {status} {}ms",
                rng.below(1_000_000),
                rng.range(1, 250)
            );
        }
        1 => {
            let _ = write!(s, "User user{} logged in from ", rng.below(50_000));
            write_ip(s, rng);
        }
        2 => {
            s.push_str("Processed batch ");
            write_uuid(s, rng);
            let _ = write!(
                s,
                " with {} records in {}ms",
                rng.range(1, 5000),
                rng.range(5, 2000)
            );
        }
        3 => {
            let _ = write!(s, "Cache hit ratio 0.{:02}", rng.below(100));
        }
        _ => {
            let _ = write!(s, "Connection {} opened to ", rng.below(100_000));
            write_host(s, rng);
            let _ = write!(s, ":{}", rng.pick(&[5432, 6379, 8080, 9092, 443]));
        }
    }
}

fn write_debug(s: &mut String, rng: &mut Rng) {
    match rng.below(3) {
        0 => {
            let table = rng.pick(&["users", "orders", "items", "events"]);
            let _ = write!(
                s,
                "Query took {}ms: SELECT * FROM {table} WHERE id = {}",
                rng.range(1, 80),
                rng.below(10_000_000)
            );
        }
        1 => {
            let _ = write!(s, "Heartbeat from node-{}", rng.range(1, 64));
        }
        _ => {
            let _ = write!(
                s,
                "Queue depth {} (consumer lag {}ms)",
                rng.below(500),
                rng.below(3000)
            );
        }
    }
}

fn write_warn(s: &mut String, rng: &mut Rng) {
    match rng.below(3) {
        0 => {
            s.push_str("Slow response from ");
            write_host(s, rng);
            let _ = write!(s, ": {}ms", rng.range(1000, 9000));
        }
        1 => {
            s.push_str("Retrying request ");
            write_uuid(s, rng);
            let _ = write!(s, " (attempt {})", rng.range(2, 5));
        }
        _ => {
            let path = rng.pick(&["/var/data", "/var/log", "/srv/cache"]);
            let _ = write!(s, "Disk usage at {}% on {path}", rng.range(80, 99));
        }
    }
}

fn write_error(s: &mut String, rng: &mut Rng) {
    match rng.below(4) {
        0 => {
            s.push_str("Failed to connect to ");
            write_host(s, rng);
            let _ = write!(s, ":{}: connection refused", rng.pick(&[5432, 6379, 9092]));
        }
        1 => {
            let resource = rng.pick(&["lock", "lease", "reply", "slot"]);
            let _ = write!(
                s,
                "Timeout after {}ms waiting for {resource} {}",
                rng.range(1000, 30_000),
                rng.below(100_000)
            );
        }
        2 => {
            let class = rng.pick(&["OrderService", "SessionStore", "ReportBuilder"]);
            let _ = write!(
                s,
                "Unhandled exception in {class}: invalid state at line {}",
                rng.range(10, 900)
            );
        }
        _ => {
            let _ = write!(
                s,
                "Checksum mismatch for /srv/data/blob-{}.bin: expected {:08x}, got {:08x}",
                rng.below(100_000),
                rng.next_u64() as u32,
                rng.next_u64() as u32
            );
        }
    }
}

fn write_stack_trace(s: &mut String, rng: &mut Rng) {
    let frames = rng.range(4, 12);
    for _ in 0..frames {
        let package = rng.pick(&["service", "storage", "net", "core"]);
        let class = rng.pick(&["Handler", "Client", "Pool", "Executor", "Codec"]);
        let method = rng.pick(&["run", "call", "read", "dispatch", "decode"]);
        let _ = writeln!(
            s,
            "\tat com.example.{package}.{class}.{method}({class}.java:{})",
            rng.range(10, 999)
        );
    }
    if rng.chance(0.5) {
        s.push_str("Caused by: java.io.IOException: Connection reset by peer\n");
        let _ = writeln!(s, "\t... {} more", rng.range(3, 30));
    }
}

fn write_json_payload(s: &mut String, rng: &mut Rng) {
    s.push_str("{\"requestId\":\"");
    write_uuid(s, rng);
    let _ = write!(s, "\",\"user\":\"user{}\",\"items\":[", rng.below(50_000));
    let items = rng.range(1, 5);
    for i in 0..items {
        if i > 0 {
            s.push(',');
        }
        let _ = write!(
            s,
            "{{\"sku\":\"SKU-{}\",\"qty\":{}}}",
            rng.below(10_000),
            rng.range(1, 9)
        );
    }
    let client = rng.pick(&["web", "ios", "android", "cli"]);
    let _ = write!(
        s,
        "],\"meta\":{{\"client\":\"{client}\",\"version\":\"3.{}.{}\"}}}}",
        rng.below(10),
        rng.below(20)
    );
}
