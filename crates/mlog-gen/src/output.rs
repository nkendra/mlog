//! Where generated data goes: a file or standard output, optionally gzip-compressed.

use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::Path;

use flate2::Compression;
use flate2::write::GzEncoder;

type Sink = BufWriter<Box<dyn Write>>;

pub enum Output {
    Plain(Sink),
    Gzip(Box<GzEncoder<Sink>>),
}

impl Output {
    /// Opens `path`, or standard output when `path` is `None`.
    pub fn open(path: Option<&Path>, gzip: bool) -> io::Result<Self> {
        let inner: Box<dyn Write> = match path {
            Some(path) => Box::new(File::create(path)?),
            None => Box::new(io::stdout().lock()),
        };
        let sink = BufWriter::with_capacity(1 << 20, inner);
        Ok(if gzip {
            Output::Gzip(Box::new(GzEncoder::new(sink, Compression::default())))
        } else {
            Output::Plain(sink)
        })
    }

    pub fn writer(&mut self) -> &mut dyn Write {
        match self {
            Output::Plain(sink) => sink,
            Output::Gzip(encoder) => encoder.as_mut(),
        }
    }

    /// Flushes everything and, for gzip, writes the trailer. Errors are reported rather than
    /// lost on drop.
    pub fn finish(self) -> io::Result<()> {
        match self {
            Output::Plain(mut sink) => sink.flush(),
            Output::Gzip(encoder) => (*encoder).finish()?.flush(),
        }
    }
}
