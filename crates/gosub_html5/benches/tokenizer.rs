#![allow(clippy::unwrap_used)]
use std::hint::black_box;

use criterion::{criterion_group, criterion_main, BatchSize, Criterion};
use gosub_html5::testing::tokenizer::{self, FixtureFile, TokenizerBuilder};
use gosub_html5::tokenizer::ParserData;

fn criterion_benchmark(c: &mut Criterion) {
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

criterion_group!(benches, criterion_benchmark);
criterion_main!(benches);
