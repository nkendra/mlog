//! Command-line front end: `mlog-gen <FORMAT> --size 5G --out FILE [--gzip] [--seed N]`.

use std::io;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use clap::{Args, Parser, Subcommand};

use mlog_gen::common::parse_size;
use mlog_gen::output::Output;
use mlog_gen::rng::Rng;
use mlog_gen::{csv, jsonl, log, xml};

#[derive(Parser)]
#[command(
    name = "mlog-gen",
    version,
    about = "Generates fictional test data for mlog"
)]
struct Cli {
    #[command(subcommand)]
    format: Format,
}

#[derive(Args)]
struct Common {
    /// Target size before compression, such as 64K, 100M or 5G. Output stops at the first
    /// record boundary at or past this size.
    #[arg(long, value_parser = parse_size, default_value = "10M")]
    size: u64,

    /// Output file. Writes to standard output when omitted.
    #[arg(short, long)]
    out: Option<PathBuf>,

    /// Random seed. The same seed and options always produce the same output.
    #[arg(long, default_value_t = 1)]
    seed: u64,

    /// Compress the output with gzip.
    #[arg(long)]
    gzip: bool,
}

#[derive(Subcommand)]
enum Format {
    /// Application log lines: levels, stack traces, JSON payloads, some very long lines.
    Log {
        #[command(flatten)]
        common: Common,

        /// Fraction of lines at ERROR.
        #[arg(long, default_value_t = 0.01)]
        error_rate: f64,

        /// Fraction of lines that are very long.
        #[arg(long, default_value_t = 0.0001)]
        long_line_rate: f64,

        /// Approximate length of a very long line, such as 256K.
        #[arg(long, value_parser = parse_size, default_value = "256K")]
        long_line_bytes: u64,
    },

    /// A delimited table with a header row. Some fields are quoted and contain newlines.
    Csv {
        #[command(flatten)]
        common: Common,

        /// Number of columns.
        #[arg(long, default_value_t = 12)]
        columns: usize,

        /// Field delimiter: comma, tab, semicolon, pipe, or a single ASCII character.
        #[arg(long, value_parser = parse_delimiter, default_value = "comma")]
        delimiter: u8,

        /// Fraction of rows with a quoted field.
        #[arg(long, default_value_t = 0.01)]
        quote_rate: f64,
    },

    /// JSON Lines. A few records have an unusual shape.
    Jsonl {
        #[command(flatten)]
        common: Common,

        /// Fraction of records with an unusual shape.
        #[arg(long, default_value_t = 0.001)]
        rare_rate: f64,
    },

    /// Nested object XML: a fictional inventory with paths, references and a few anomalies.
    Xml {
        #[command(flatten)]
        common: Common,

        /// Fraction of objects with a deliberate problem.
        #[arg(long, default_value_t = 0.001)]
        anomaly_rate: f64,
    },
}

impl Format {
    fn common(&self) -> &Common {
        match self {
            Format::Log { common, .. }
            | Format::Csv { common, .. }
            | Format::Jsonl { common, .. }
            | Format::Xml { common, .. } => common,
        }
    }
}

fn parse_delimiter(text: &str) -> Result<u8, String> {
    match text {
        "comma" => Ok(b','),
        "tab" => Ok(b'\t'),
        "semicolon" => Ok(b';'),
        "pipe" => Ok(b'|'),
        _ if text.len() == 1 && text.is_ascii() && !matches!(text, "\"" | "\n" | "\r") => {
            Ok(text.as_bytes()[0])
        }
        _ => Err(format!(
            "'{text}' is not a delimiter (use comma, tab, semicolon, pipe or one ASCII character)"
        )),
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(&cli) {
        Ok(()) => ExitCode::SUCCESS,
        // Piping into `head` closes the pipe early; that isn't an error.
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("mlog-gen: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: &Cli) -> io::Result<()> {
    let common = cli.format.common();
    let mut output = Output::open(common.out.as_deref(), common.gzip)?;
    let mut rng = Rng::new(common.seed);
    let started = Instant::now();

    let written = match &cli.format {
        Format::Log {
            error_rate,
            long_line_rate,
            long_line_bytes,
            ..
        } => {
            let opts = log::LogOptions {
                error_rate: *error_rate,
                long_line_rate: *long_line_rate,
                long_line_bytes: usize::try_from(*long_line_bytes).unwrap_or(usize::MAX),
                ..Default::default()
            };
            log::generate(output.writer(), &opts, common.size, &mut rng)?
        }
        Format::Csv {
            columns,
            delimiter,
            quote_rate,
            ..
        } => {
            let opts = csv::CsvOptions {
                columns: *columns,
                delimiter: *delimiter,
                quote_rate: *quote_rate,
            };
            csv::generate(output.writer(), &opts, common.size, &mut rng)?
        }
        Format::Jsonl { rare_rate, .. } => {
            let opts = jsonl::JsonlOptions {
                rare_rate: *rare_rate,
            };
            jsonl::generate(output.writer(), &opts, common.size, &mut rng)?
        }
        Format::Xml { anomaly_rate, .. } => {
            let opts = xml::XmlOptions {
                anomaly_rate: *anomaly_rate,
            };
            xml::generate(output.writer(), &opts, common.size, &mut rng)?
        }
    };
    output.finish()?;

    if let Some(path) = &common.out {
        let seconds = started.elapsed().as_secs_f64();
        let mib = written as f64 / (1024.0 * 1024.0);
        eprintln!(
            "mlog-gen: wrote {mib:.1} MiB{} to {} in {seconds:.1}s ({:.0} MiB/s)",
            if common.gzip {
                " before compression"
            } else {
                ""
            },
            path.display(),
            mib / seconds.max(f64::EPSILON)
        );
    }
    Ok(())
}
