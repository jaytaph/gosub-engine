//! Speed of the HTML5 tokenizer alone, without a tree builder. Its memory use is in
//! `tokenizer_memory`, apart because counting allocations slows them down.
//!
//! Run all:          cargo bench -p gosub_html5 --bench tokenizer
//! Run fixtures:     cargo bench -p gosub_html5 --bench tokenizer -- fixtures
//! Run documents:    cargo bench -p gosub_html5 --bench tokenizer -- documents
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use std::hint::black_box;

use criterion::{criterion_group, criterion_main, BatchSize, Criterion, Throughput};
use gosub_html5::testing::tokenizer::{self, FixtureFile, TokenizerBuilder};
use gosub_html5::tokenizer::ParserData;
use gosub_shared::byte_stream::{ByteStream, Encoding};

// The documents, shared with the tokenizer_memory benchmark.
#[path = "common/documents.rs"]
mod documents;
#[path = "common/whatwg.rs"]
mod whatwg;

use documents::{documents, tokenize};

/// The html5lib fixtures: thousands of inputs of a few characters, so mostly set-up and the
/// rare states.
fn bench_fixtures(c: &mut Criterion) {
    // Criterion can report inconsistent results from run to run in some cases.  We attempt to
    // minimize that in this setup.
    // https://stackoverflow.com/a/74136347/61048
    let mut group = c.benchmark_group("Tokenizer");
    group.significance_level(0.1).sample_size(500);

    // Fetch the files outside of the closure to avoid issues with file io
    let fixtures = tokenizer::fixtures().collect::<Vec<_>>();

    // One input stream per test and initial state, with the number of tokens to read from it.
    // Building the streams decodes the inputs, so that is kept out of the timed part.
    let setup = || {
        let mut inputs: Vec<(TokenizerBuilder, usize)> = Vec::new();
        for root in &fixtures {
            let tests = match root {
                FixtureFile::Tests { tests } => tests,
                FixtureFile::XmlTests { tests } => tests,
            };

            for test in tests {
                for builder in test.builders() {
                    inputs.push((builder, test.output.len()));
                }
            }
        }
        inputs
    };

    group.bench_function("fixtures", |b| {
        b.iter_batched(
            setup,
            |mut inputs| {
                for (builder, tokens) in &mut inputs {
                    let mut tokenizer = builder.build();
                    for _ in 0..*tokens {
                        black_box(tokenizer.next_token(ParserData::default()).unwrap());
                    }
                }
                // Returned so the streams are dropped outside the timed part.
                inputs
            },
            BatchSize::LargeInput,
        );
    });

    group.finish();
}

/// Whole documents, as tokens (`elem/s`) and bytes per second.
fn bench_documents(c: &mut Criterion) {
    let mut group = c.benchmark_group("Tokenizer/documents");
    group.sample_size(50);
    for (name, html) in &documents() {
        let tokens = tokenize(&mut ByteStream::from_str(html, Encoding::UTF8));
        group.throughput(Throughput::ElementsAndBytes {
            elements: tokens as u64,
            bytes: html.len() as u64,
        });
        group.bench_function(*name, |b| {
            b.iter_batched(
                || ByteStream::from_str(html, Encoding::UTF8),
                |mut stream| {
                    black_box(tokenize(&mut stream));
                    // Returned so the stream is dropped outside the timed part.
                    stream
                },
                BatchSize::LargeInput,
            );
        });
    }
    group.finish();
}

criterion_group!(benches, bench_fixtures, bench_documents);
criterion_main!(benches);
