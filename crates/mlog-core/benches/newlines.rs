//! Baseline: how fast can we count newlines in memory?
//!
//! This bounds the line indexer (milestone M1): indexing can't beat a newline scan, so the
//! numbers here set expectations before the real engine exists. Run with
//! `cargo bench -p mlog-core --bench newlines`.

use std::hint::black_box;

use criterion::{Criterion, Throughput, criterion_group, criterion_main};

/// Builds `size` bytes of log-like lines with varied lengths (deterministic).
fn sample_buffer(size: usize) -> Vec<u8> {
    let mut buf = Vec::with_capacity(size + 256);
    let mut n: u64 = 0;
    while buf.len() < size {
        n += 1;
        // Line lengths vary between ~60 and ~250 bytes, like typical application logs.
        let extra = (n.wrapping_mul(2_654_435_761) % 190) as usize;
        buf.extend_from_slice(b"2026-01-15 08:00:01.103 INFO  [api] GET /api/items 200 12ms ");
        buf.extend(std::iter::repeat_n(b'x', extra));
        buf.push(b'\n');
    }
    buf.truncate(size);
    buf
}

fn count_naive(data: &[u8]) -> usize {
    data.iter().filter(|&&b| b == b'\n').count()
}

fn count_memchr(data: &[u8]) -> usize {
    memchr::memchr_iter(b'\n', data).count()
}

fn newlines(c: &mut Criterion) {
    let data = sample_buffer(64 * 1024 * 1024);
    assert_eq!(count_naive(&data), count_memchr(&data));

    let mut group = c.benchmark_group("count_newlines_64MiB");
    group.throughput(Throughput::Bytes(data.len() as u64));
    group.bench_function("naive", |b| b.iter(|| count_naive(black_box(&data))));
    group.bench_function("memchr", |b| b.iter(|| count_memchr(black_box(&data))));
    group.finish();
}

criterion_group!(benches, newlines);
criterion_main!(benches);
