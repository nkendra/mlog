//! Indexing throughput and random line access on a warm 256 MiB file.
//! Run with `cargo bench -p mlog-core --bench index`.
//!
//! For whole-file numbers on big files, use `mlog index FILE` (see `docs/benchmarks.md`).

use std::hint::black_box;
use std::io::Write;
use std::sync::RwLock;
use std::sync::atomic::AtomicBool;

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use mlog_core::index::{self, RecordIndex};
use mlog_core::source::Source;

const SIZE: usize = 256 * 1024 * 1024;

fn write_sample(file: &mut impl Write) {
    let mut written = 0;
    let mut n: u64 = 0;
    let mut line = Vec::with_capacity(512);
    while written < SIZE {
        n += 1;
        line.clear();
        line.extend_from_slice(b"2026-01-15 08:00:01.103 INFO  [api] GET /api/items 200 12ms ");
        let extra = (n.wrapping_mul(2_654_435_761) % 100) as usize;
        line.extend(std::iter::repeat_n(b'x', extra));
        line.push(b'\n');
        file.write_all(&line).unwrap();
        written += line.len();
    }
}

fn bench(c: &mut Criterion) {
    let mut file = tempfile::NamedTempFile::new().unwrap();
    write_sample(&mut std::io::BufWriter::new(file.as_file_mut()));
    file.flush().unwrap();
    let source = Source::open(file.path()).unwrap();
    let len = source.len().unwrap();
    let never = AtomicBool::new(false);

    let mut group = c.benchmark_group("index");
    group.throughput(Throughput::Bytes(len));
    group.sample_size(20);
    group.bench_function("extend_256MiB", |b| {
        b.iter(|| {
            let index = RwLock::new(RecordIndex::new());
            index::extend(&index, &source, len, &never, |_| {}).unwrap();
            black_box(index.into_inner().unwrap().len())
        })
    });
    group.finish();

    let index = RwLock::new(RecordIndex::new());
    index::extend(&index, &source, len, &never, |_| {}).unwrap();
    let index = index.into_inner().unwrap();
    let lines = index.len();
    let mut rng: u64 = 0x1234_5678;
    let mut buf = vec![0u8; 4096];
    c.bench_function("random_line_fetch", |b| {
        b.iter(|| {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            let range = index.range(rng % lines, &source).unwrap().unwrap();
            let n = (range.end - range.start).min(buf.len() as u64) as usize;
            black_box(source.read_at(range.start, &mut buf[..n]).unwrap())
        })
    });
    c.bench_function("screenful_60_lines", |b| {
        b.iter(|| {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            black_box(index.ranges(rng % lines, 60, &source).unwrap().len())
        })
    });
}

criterion_group!(benches, bench);
criterion_main!(benches);
