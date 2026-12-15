use criterion::{black_box, criterion_group, criterion_main, BatchSize, Criterion};
use kestrel_bench::sample_text;
use kestrel_buffer::Buffer;
use kestrel_search::fuzzy_score;
use kestrel_text::layout::{FontKey, LayoutCache, MonospaceShaper, Shaper};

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
    // A 60-line viewport of code-like text, the frame-path unit from
    // ARCHITECTURE.md (120 Hz scrolling, <8ms keystroke-to-pixel budget).
    let owned: Vec<String> = sample_text(60).lines().map(str::to_owned).collect();
    let lines: Vec<&str> = owned.iter().map(String::as_str).collect();
    let shaper = MonospaceShaper::new();
    let font = FontKey::monospace();

    c.bench_function("text/layout_viewport_60_cold", |b| {
        b.iter_batched(
            || LayoutCache::with_capacity(512),
            |mut cache| {
                black_box(cache.layout_lines(
                    black_box(&lines),
                    black_box(&font),
                    black_box(14.0),
                    &shaper,
                ))
            },
            BatchSize::SmallInput,
        )
    });

    c.bench_function("text/layout_viewport_60_warm", |b| {
        let mut cache = LayoutCache::with_capacity(512);
        cache.layout_lines(&lines, &font, 14.0, &shaper);
        b.iter(|| {
            black_box(cache.layout_lines(
                black_box(&lines),
                black_box(&font),
                black_box(14.0),
                &shaper,
            ))
        })
    });

    c.bench_function("text/layout_viewport_60_cold_no_cache", |b| {
        b.iter(|| {
            let laid: Vec<_> = lines
                .iter()
                .map(|line| shaper.shape(black_box(line), &font, 14.0))
                .collect();
            black_box(laid)
        })
    });

    c.bench_function("text/hit_test_column_for_x", |b| {
        let text = sample_text(1);
        let laid = shaper.shape(text.trim_end(), &font, 14.0);
        b.iter(|| {
            let mut col = 0usize;
            let mut x = 0.0f32;
            while x < laid.width() {
                col = black_box(laid.column_for_x(black_box(x)));
                x += 7.3;
            }
            black_box(col)
        })
    });
}

criterion_group!(benches, buffer_benches, search_benches, text_benches);
criterion_main!(benches);
