use criterion::{black_box, criterion_group, criterion_main, Criterion};
use kestrel_bench::sample_text;
use kestrel_buffer::Buffer;
use kestrel_render::encode::{
    decode, encode, DamageRect, EncodedFrame, EncodedGlyph, EncodedPrimitive,
};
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

/// A 60-line viewport frame: one background rect and one 48-glyph run per
/// line, plus a caret — the frame the issue budgets at < 0.5 ms to encode.
fn viewport_frame() -> EncodedFrame {
    let mut frame = EncodedFrame {
        damage: vec![DamageRect {
            x: 0.0,
            y: 320.0,
            w: 834.0,
            h: 18.0,
        }],
        primitives: Vec::with_capacity(121),
    };
    for line in 0..60 {
        let y = line as f32 * 18.0;
        frame.primitives.push(EncodedPrimitive::Rect {
            x: 0.0,
            y,
            w: 834.0,
            h: 18.0,
            rgba: if line % 2 == 0 {
                0x282a36ff
            } else {
                0x2d2f3fff
            },
        });
        let text = format!("    let value_{line} = compute(input, 42);");
        let glyphs: Vec<EncodedGlyph> = text
            .chars()
            .take(48)
            .enumerate()
            .map(|(i, ch)| EncodedGlyph {
                // Synthetic ids: the bench measures encoding, not shaping.
                glyph_id: ch as u32,
                dx: i as f32 * 7.5,
                dy: 0.0,
            })
            .collect();
        frame.primitives.push(EncodedPrimitive::GlyphRun {
            x: 8.0,
            y: y + 14.0,
            rgba: 0xf8f8f2ff,
            glyphs,
        });
    }
    frame.primitives.push(EncodedPrimitive::Caret {
        x: 120.0,
        y: 0.0,
        h: 15.0,
        rgba: 0xf8f8f2ff,
    });
    frame
}

fn render_benches(c: &mut Criterion) {
    let frame = viewport_frame();
    let blob = encode(&frame).expect("viewport frame encodes");
    c.bench_function("render/encode_60_line_viewport", |b| {
        b.iter(|| encode(black_box(&frame)))
    });
    c.bench_function("render/decode_60_line_viewport", |b| {
        b.iter(|| decode(black_box(&blob)))
    });
}

criterion_group!(benches, buffer_benches, search_benches, render_benches);
criterion_main!(benches);
