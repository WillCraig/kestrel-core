use criterion::{black_box, criterion_group, criterion_main, Criterion};
use kestrel_bench::sample_text;
use kestrel_buffer::Buffer;
use kestrel_search::fuzzy_score;
use kestrel_theme::{Theme, MIN_CONTRAST_AA};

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

fn theme_benches(c: &mut Criterion) {
    let night = Theme::kestrel_night();
    let scopes = [
        "keyword.control",
        "entity.name.type",
        "entity.name.function",
        "string.quoted.double",
        "constant.numeric.decimal",
        "constant.language",
        "entity.name.constant.macro",
        "variable.parameter",
        "property.access",
        "comment.line.double-slash",
        "storage.type.rust",
        "markup.heading.markdown",
    ];
    // Highlight path: resolve a screenful of representative scopes.
    c.bench_function("theme/style_for_1k_scopes", |b| {
        b.iter(|| {
            let mut bold = 0;
            for scope in scopes.iter().cycle().take(1_000) {
                let style = night.style_for(black_box(scope));
                bold += u32::from(style.bold);
            }
            black_box(bold)
        })
    });
    c.bench_function("theme/load_kestrel_night_json", |b| {
        b.iter(|| Theme::from_json_str(black_box(kestrel_theme::KESTREL_NIGHT_JSON)).unwrap())
    });
    c.bench_function("theme/contrast_audit_high_contrast", |b| {
        let hc = Theme::kestrel_night_high_contrast();
        b.iter(|| black_box(hc.contrast_violations(MIN_CONTRAST_AA).len()))
    });
}

criterion_group!(benches, buffer_benches, search_benches, theme_benches);
criterion_main!(benches);
