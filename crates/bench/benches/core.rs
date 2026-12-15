use criterion::{black_box, criterion_group, criterion_main, BatchSize, Criterion};
use kestrel_bench::{sample_rust, sample_text};
use kestrel_buffer::Buffer;
use kestrel_search::fuzzy_score;
use kestrel_syntax::{Language, LanguageRegistry, Parser};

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

fn syntax_benches(c: &mut Criterion) {
    let source = sample_rust(10_000);
    let registry = LanguageRegistry::builtin();
    let definition = registry.get(Language::Rust).unwrap();
    let highlighter = definition.highlighter().unwrap();

    c.bench_function("syntax/parse_10k_lines", |b| {
        b.iter_batched(
            || Parser::new(*definition).unwrap(),
            |mut parser| parser.parse(black_box(source.as_bytes()), None).unwrap(),
            BatchSize::SmallInput,
        )
    });

    c.bench_function("syntax/parse_highlight_10k_lines", |b| {
        b.iter_batched(
            || Parser::new(*definition).unwrap(),
            |mut parser| {
                let tree = parser.parse(black_box(source.as_bytes()), None).unwrap();
                highlighter.highlight_all(&tree, source.as_bytes())
            },
            BatchSize::SmallInput,
        )
    });

    // Viewport-limited highlighting: parse once, highlight ~50 lines.
    let mut parser = Parser::new(*definition).unwrap();
    let tree = parser.parse(source.as_bytes(), None).unwrap();
    let viewport_end = source
        .match_indices('\n')
        .nth(49)
        .map(|(index, _)| index + 1)
        .unwrap_or(source.len());
    c.bench_function("syntax/highlight_viewport_50_lines", |b| {
        b.iter(|| {
            highlighter.highlight(
                &tree,
                black_box(source.as_bytes()),
                black_box(0..viewport_end),
            )
        })
    });
}

criterion_group!(benches, buffer_benches, search_benches, syntax_benches);
criterion_main!(benches);
