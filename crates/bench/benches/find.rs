use criterion::{black_box, criterion_group, criterion_main, BatchSize, Criterion, Throughput};
use kestrel_bench::sample_text;
use kestrel_buffer::Buffer;
use kestrel_editor::{find_all, replace_all, FindOptions};

/// ~10 MB of code-like text with one "compute" per line.
fn text_10mb() -> String {
    sample_text(300_000)
}

/// ~100 MB of code-like text with one "compute" per line (the issue #55
/// acceptance size: find-all in a 100 MB file).
fn text_100mb() -> String {
    sample_text(2_800_000)
}

fn find_benches(c: &mut Criterion) {
    let literal = FindOptions::default();
    let insensitive = FindOptions::default().with_case_sensitive(false);
    let regex = FindOptions::default().with_regex(true);

    let text = text_10mb();
    let buffer_10mb = Buffer::from_text(&text);

    let mut group = c.benchmark_group("find");
    group.throughput(Throughput::Bytes(text.len() as u64));

    group.bench_function("find_all_literal_compute_10mb", |b| {
        b.iter(|| {
            black_box(
                find_all(&buffer_10mb, black_box("compute"), &literal)
                    .unwrap()
                    .len(),
            )
        })
    });
    group.bench_function("find_all_case_insensitive_10mb", |b| {
        b.iter(|| {
            black_box(
                find_all(&buffer_10mb, black_box("COMPUTE"), &insensitive)
                    .unwrap()
                    .len(),
            )
        })
    });
    group.bench_function("find_all_regex_10mb", |b| {
        b.iter(|| {
            black_box(
                find_all(&buffer_10mb, black_box(r"compute\(input, [0-9]+\)"), &regex)
                    .unwrap()
                    .len(),
            )
        })
    });
    group.finish();

    let text_100 = text_100mb();
    let buffer_100mb = Buffer::from_text(&text_100);
    let mut group = c.benchmark_group("find");
    group.throughput(Throughput::Bytes(text_100.len() as u64));
    group.bench_function("find_all_literal_compute_100mb", |b| {
        b.iter(|| {
            black_box(
                find_all(&buffer_100mb, black_box("compute"), &literal)
                    .unwrap()
                    .len(),
            )
        })
    });
    group.finish();

    // Replace-all: fresh buffer per iteration (setup untimed), one
    // multi-cursor transaction over every occurrence.
    let text = text_10mb();
    c.bench_function("find/replace_all_literal_compute_10mb", |b| {
        b.iter_batched(
            || Buffer::from_text(&text),
            |mut buffer| {
                black_box(
                    replace_all(&mut buffer, "compute", &literal, black_box("calculate"))
                        .unwrap()
                        .replacements,
                )
            },
            BatchSize::SmallInput,
        )
    });
}

criterion_group!(benches, find_benches);
criterion_main!(benches);
