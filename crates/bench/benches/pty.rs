//! Criterion benches for the daemon PTY hot paths (issue #48): the
//! incremental UTF-8 decoder every PTY output byte crosses, and the
//! output batcher that coalesces reads into frames. Budgets live in
//! `crates/bench/budgets.toml`.

use criterion::{black_box, criterion_group, criterion_main, Criterion};
use kestrel_remote::pty::{LossyUtf8Decoder, OutputBatcher};

/// 1 MiB of realistic terminal output: ASCII lines, ANSI colour escapes
/// and multi-byte characters, so split-character handling is exercised at
/// every 8 KiB read boundary.
fn sample_output() -> Vec<u8> {
    let line = "kestrel pty: \u{1b}[36mcompiling\u{1b}[0m wörld ✓ done in 12ms\n";
    let mut data = Vec::with_capacity(1024 * 1024);
    while data.len() < 1024 * 1024 {
        data.extend_from_slice(line.as_bytes());
    }
    data.truncate(1024 * 1024);
    data
}

fn pty_benches(c: &mut Criterion) {
    let sample = sample_output();

    c.bench_function("remote/pty_utf8_decode_1mib", |b| {
        b.iter(|| {
            let mut decoder = LossyUtf8Decoder::new();
            let mut total = 0usize;
            for chunk in sample.chunks(8192) {
                total += decoder.push(black_box(chunk)).len();
            }
            total += decoder.finish().len();
            total
        })
    });

    c.bench_function("remote/pty_output_batch_1mib", |b| {
        b.iter(|| {
            let mut batcher = OutputBatcher::new(16 * 1024);
            let mut total = 0usize;
            for chunk in sample.chunks(8192) {
                if let Some(text) = batcher.push(black_box(chunk)) {
                    total += text.len();
                }
            }
            if let Some(text) = batcher.finish() {
                total += text.len();
            }
            total
        })
    });
}

criterion_group!(benches, pty_benches);
criterion_main!(benches);
