use criterion::{black_box, criterion_group, criterion_main, BatchSize, Criterion};
use kestrel_bench::sample_text;
use kestrel_buffer::Buffer;
use kestrel_editor::{insert_text, Selection, SelectionSet};
use kestrel_search::fuzzy_score;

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

fn editor_benches(c: &mut Criterion) {
    let text = sample_text(100_000);
    // One cursor every 100 lines (1,000 cursors), just after the indent.
    let mut selections = SelectionSet::default();
    let mut line_start = 0usize;
    for (line, piece) in text.split_inclusive('\n').enumerate() {
        if line % 100 == 0 {
            selections.add(Selection::cursor(line_start + 4));
        }
        line_start += piece.chars().count();
    }
    assert_eq!(selections.len(), 1_000);

    c.bench_function("editor/type_char_1000_cursors_100k_lines", |b| {
        b.iter_batched(
            || Buffer::from_text(&text),
            |mut buffer| {
                black_box(insert_text(&mut buffer, &selections, black_box("x")).unwrap());
            },
            BatchSize::SmallInput,
        );
    });
}

criterion_group!(benches, buffer_benches, search_benches, editor_benches);
criterion_main!(benches);
