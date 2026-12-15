use criterion::{black_box, criterion_group, criterion_main, Criterion};
use kestrel_bench::sample_text;
use kestrel_buffer::Buffer;
use kestrel_search::{fuzzy_match, fuzzy_score, fuzzy_top_k};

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
    // 100k candidates for the file-finder budget (16 ms per keystroke):
    // a deterministic spread of directory depths and filenames, with a
    // few strong matches for the benchmark queries mixed in.
    let mut paths_100k: Vec<String> = (0..100_000)
        .map(|i| match i % 97 {
            0 => format!("src/module_{}/deep/nested/file_{}.rs", i % 1000, i),
            1 => format!("crates/crate_{}/src/lib_{}.rs", i % 100, i),
            _ => format!("src/module_{}/file_{}.rs", i % 1000, i),
        })
        .collect();
    paths_100k[500] = "src/main.rs".to_string();
    paths_100k[50_000] = "src/models.rs".to_string();
    paths_100k[99_000] = "tests/main.rs".to_string();
    let paths_100k_refs: Vec<&str> = paths_100k.iter().map(String::as_str).collect();

    c.bench_function("search/fuzzy_10k_paths", |b| {
        b.iter(|| {
            paths
                .iter()
                .filter_map(|p| fuzzy_score(black_box("modfile9"), p))
                .count()
        })
    });
    c.bench_function("search/fuzzy_match_src/main.rs", |b| {
        b.iter(|| fuzzy_match(black_box("mrs"), black_box("src/main.rs")))
    });
    c.bench_function("search/fuzzy_top_k_100k_k10", |b| {
        b.iter(|| fuzzy_top_k(black_box("mrs"), &paths_100k_refs, black_box(10)))
    });
    c.bench_function("search/fuzzy_top_k_100k_k100", |b| {
        b.iter(|| fuzzy_top_k(black_box("modfile"), &paths_100k, black_box(100)))
    });
}

criterion_group!(benches, buffer_benches, search_benches);
criterion_main!(benches);
