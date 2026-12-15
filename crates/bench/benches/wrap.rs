use criterion::{black_box, criterion_group, criterion_main, Criterion};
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
    let original_line = lines[50_000];
    // These benches time apply+revert on a single map (two edits per
    // iteration) rather than cloning a fresh 100k-line map per sample:
    // cloning/dropping ~9MB of Vecs per iteration costs ~300µs and
    // would swamp the edit being measured.
    let edited = "    let value_edited = compute(input, 42); // comment";
    c.bench_function("text/incremental_edit_100k_lines", |b| {
        let mut map = WrapMap::new(wrap_config(), lines.iter().copied());
        b.iter(|| {
            map.apply_edit(black_box(50_000), 1, [black_box(edited)]);
            map.apply_edit(black_box(50_000), 1, [black_box(original_line)]);
            black_box(map.row_count())
        });
    });

    // The common typing case: the edited line wraps to the same
    // number of rows as before, so no suffix offsets change.
    let edited_same_rows = "    let value_99999 = compute(input, 42);";
    debug_assert_eq!(
        kestrel_text::wrap::wrap_line(edited_same_rows, &wrap_config()).len(),
        kestrel_text::wrap::wrap_line(original_line, &wrap_config()).len(),
        "bench fixture must keep the row count stable"
    );
    c.bench_function("text/incremental_edit_same_rows_100k_lines", |b| {
        let mut map = WrapMap::new(wrap_config(), lines.iter().copied());
        b.iter(|| {
            map.apply_edit(black_box(50_000), 1, [black_box(edited_same_rows)]);
            map.apply_edit(black_box(50_000), 1, [black_box(original_line)]);
            black_box(map.row_count())
        });
    });

    // Row-count-changing edit: splicing shifts the segment suffix and
    // every following line's first_row is adjusted. This is the
    // known remaining cost of the flat-Vec representation (see the
    // perf umbrella issue); the bench keeps it visible and budgeted.
    let edited_more_rows =
        "    let value_edited = compute(input, 42); // a considerably longer comment here";
    debug_assert!(
        kestrel_text::wrap::wrap_line(edited_more_rows, &wrap_config()).len()
            > kestrel_text::wrap::wrap_line(original_line, &wrap_config()).len(),
        "bench fixture must change the row count"
    );
    c.bench_function("text/incremental_edit_row_delta_100k_lines", |b| {
        let mut map = WrapMap::new(wrap_config(), lines.iter().copied());
        b.iter(|| {
            map.apply_edit(black_box(50_000), 1, [black_box(edited_more_rows)]);
            map.apply_edit(black_box(50_000), 1, [black_box(original_line)]);
            black_box(map.row_count())
        });
    });
}

criterion_group!(benches, rewrap_benches, incremental_benches);
criterion_main!(benches);
