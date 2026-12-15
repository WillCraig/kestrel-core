use criterion::{black_box, criterion_group, criterion_main, Criterion};
use kestrel_bench::sample_text;
use kestrel_buffer::Buffer;
use kestrel_search::fuzzy_score;
use std::io::Cursor;

/// Synthetic file contents of at least `target` bytes (repeated code lines).
fn synthetic_file_bytes(target: usize) -> Vec<u8> {
    let line = b"    let value = compute(input, 42); // kestrel bench fixture\n";
    let mut data = Vec::with_capacity(target + line.len());
    while data.len() < target {
        data.extend_from_slice(line);
    }
    data
}

fn buffer_benches(c: &mut Criterion) {
    let text = sample_text(100_000);
    c.bench_function("buffer/insert_middle_100k_lines", |b| {
        let mut buf = Buffer::from_text(&text);
        let mid = buf.len_chars() / 2;
        b.iter(|| buf.insert(black_box(mid), "x"));
    });
    c.bench_function("buffer/load_100k_lines", |b| {
        b.iter(|| Buffer::from_text(black_box(&text)))
    });
}

fn search_benches(c: &mut Criterion) {
    let paths: Vec<String> = (0..10_000)
        .map(|i| format!("src/module_{i}/file_{i}.rs"))
        .collect();
    c.bench_function("search/fuzzy_10k_paths", |b| {
        b.iter(|| {
            paths
                .iter()
                .filter_map(|p| fuzzy_score(black_box("modfile9"), p))
                .count()
        })
    });
}

fn load_benches(c: &mut Criterion) {
    // Streaming load (Buffer::load) of large synthetic files. Budgets for
    // these names live in crates/bench/budgets.toml.
    for (name, target) in [
        ("buffer/load_streaming_10mb", 10 * 1024 * 1024),
        ("buffer/load_streaming_100mb", 100 * 1024 * 1024),
    ] {
        let data = synthetic_file_bytes(target);
        c.bench_function(name, |b| {
            b.iter(|| {
                Buffer::load(Cursor::new(black_box(&data))).expect("in-memory load cannot fail")
            });
        });
    }
}

criterion_group!(benches, buffer_benches, load_benches, search_benches);
criterion_main!(benches);
