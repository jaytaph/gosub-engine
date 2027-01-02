//! Memory use of the HTML5 tokenizer alone, without a tree builder.
//!
//! Run all:             cargo bench -p gosub_html5 --bench tokenizer_memory
//! Run peak only:       cargo bench -p gosub_html5 --bench tokenizer_memory -- peak
//!
//! - `peak-bytes`: the most memory in use at once
//! - `alloc-bytes`: everything allocated, freed or not
//! - `alloc-ops`: the number of allocations
//!
//! The decoded input stream is included. Tokens are dropped as they are read, so what a caller
//! keeps of them is not.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, unsafe_code)]
use std::hint::black_box;
use std::time::Duration;

use criterion::measurement::Measurement;
use criterion::{criterion_group, criterion_main, BatchSize, Criterion};
use gosub_shared::byte_stream::{ByteStream, Encoding};

#[path = "common/alloc.rs"]
mod alloc;
// The documents, shared with the tokenizer benchmark.
#[path = "common/documents.rs"]
mod documents;
#[path = "common/whatwg.rs"]
mod whatwg;

use alloc::{AllocBytes, AllocOps, AllocPeak};
use documents::{documents, tokenize};

fn bench_memory<M: Measurement>(c: &mut Criterion<M>, name: &str) {
    let mut group = c.benchmark_group(format!("Tokenizer/{name}"));
    // The counts are the same every time, so a few samples are enough.
    group
        .sample_size(10)
        .warm_up_time(Duration::from_millis(100))
        .measurement_time(Duration::from_millis(500));
    for (name, html) in &documents() {
        group.bench_function(*name, |b| {
            b.iter_batched(
                || (),
                |()| {
                    let mut stream = ByteStream::from_str(html, Encoding::UTF8);
                    black_box(tokenize(&mut stream))
                },
                BatchSize::PerIteration,
            );
        });
    }
    group.finish();
}

fn bench_peak(c: &mut Criterion<AllocPeak>) {
    bench_memory(c, "peak-bytes");
}

fn bench_bytes(c: &mut Criterion<AllocBytes>) {
    bench_memory(c, "alloc-bytes");
}

fn bench_ops(c: &mut Criterion<AllocOps>) {
    bench_memory(c, "alloc-ops");
}

// `without_plots`: criterion's plotting panics on a sample without variance.
criterion_group! {
    name = peak_benches;
    config = Criterion::default().with_measurement(AllocPeak).without_plots();
    targets = bench_peak
}

criterion_group! {
    name = bytes_benches;
    config = Criterion::default().with_measurement(AllocBytes).without_plots();
    targets = bench_bytes
}

criterion_group! {
    name = ops_benches;
    config = Criterion::default().with_measurement(AllocOps).without_plots();
    targets = bench_ops
}

criterion_main!(peak_benches, bytes_benches, ops_benches);
