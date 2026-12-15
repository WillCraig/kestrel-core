use criterion::{black_box, criterion_group, criterion_main, BatchSize, Criterion};
use kestrel_bench::sample_text;
use kestrel_text::wrap::{ColumnWidth, WrapConfig, WrapMap};

fn wrap_config() -> WrapConfig<ColumnWidth> {
    // 40 columns wraps each ~38-char sample line into two rows.
    WrapConfig::new(40.0, ColumnWidth::new(4))
}

fn rewrap_benches(c: &mut Criterion) {
    let text = sample_text(100_000);
    let lines: Vec<&str> = text.lines().collect();
    c.bench_function("text/rewrap_100k_lines", |b| {
        b.iter(|| WrapMap::new(black_box(wrap_config()), black_box(lines.iter().copied())));
    });
}

fn incremental_benches(c: &mut Criterion) {
    let text = sample_text(100_000);
    let lines: Vec<&str> = text.lines().collect();
    let base = WrapMap::new(wrap_config(), lines.iter().copied());
    let edited = "    let value_edited = compute(input, 42); // comment";
    c.bench_function("text/incremental_edit_100k_lines", |b| {
        b.iter_batched(
            || base.clone(),
            |mut map| {
                map.apply_edit(black_box(50_000), 1, [black_box(edited)]);
                map.row_count()
            },
            BatchSize::SmallInput,
        );
    });
}

criterion_group!(benches, rewrap_benches, incremental_benches);
criterion_main!(benches);
