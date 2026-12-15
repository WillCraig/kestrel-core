use criterion::{black_box, criterion_group, criterion_main, Criterion};
use kestrel_bench::{mixed_width_lines, sample_text};
use kestrel_buffer::Buffer;
use kestrel_search::fuzzy_score;
use kestrel_text::{char_offset_to_column, column_to_char_offset, display_columns};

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

fn text_benches(c: &mut Criterion) {
    let lines = mixed_width_lines(100_000);
    c.bench_function("text/display_columns_100k_mixed_lines", |b| {
        b.iter(|| {
            lines
                .iter()
                .map(|line| display_columns(black_box(line), 4))
                .sum::<usize>()
        })
    });

    // One long mixed line (~2k chars); caret mapping scans from line start,
    // so probe near the end of the line.
    let long_line = mixed_width_lines(40).join("");
    let probe_char = long_line.chars().count() * 9 / 10;
    c.bench_function("text/column_mapping_mixed_line", |b| {
        b.iter(|| {
            let col = char_offset_to_column(black_box(&long_line), probe_char, 4);
            column_to_char_offset(black_box(&long_line), col, 4)
        })
    });
}

criterion_group!(benches, buffer_benches, search_benches, text_benches);
criterion_main!(benches);
