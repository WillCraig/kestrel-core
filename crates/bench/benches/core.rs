use criterion::{black_box, criterion_group, criterion_main, Criterion};
use kestrel_bench::sample_text;
use kestrel_buffer::Buffer;
use kestrel_lsp::{encode_message, FrameDecoder};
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

fn lsp_benches(c: &mut Criterion) {
    // ~1 KiB completion-shaped payload, the common hot frame size.
    let body = format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":42,\"result\":{{\"items\":[{}]}}}}",
        (0..40)
            .map(|i| format!("{{\"label\":\"symbol_{i}\",\"kind\":6}}"))
            .collect::<Vec<_>>()
            .join(",")
    );
    let framed = encode_message(&body);
    let framed8: Vec<u8> = framed
        .iter()
        .copied()
        .cycle()
        .take(framed.len() * 8)
        .collect();

    c.bench_function("lsp/encode_1kb", |b| {
        b.iter(|| encode_message(black_box(&body)))
    });
    c.bench_function("lsp/decode_1kb", |b| {
        b.iter(|| kestrel_lsp::decode_message(black_box(&framed)))
    });
    c.bench_function("lsp/decode_stream_8_frames", |b| {
        b.iter(|| {
            let mut dec = FrameDecoder::new();
            dec.feed(black_box(&framed8)).unwrap_or_default().len()
        })
    });
}

criterion_group!(benches, buffer_benches, search_benches, lsp_benches);
criterion_main!(benches);
