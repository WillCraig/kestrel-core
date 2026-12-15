//! Criterion benches for cursor movement (`kestrel-editor::movement`).
//!
//! The line-based benches measure the intended hot-path usage: a keypress
//! moves within (or between) lines, so the caller passes a line slice.
//! The whole-document benches additionally include the char<->byte
//! conversion cost of the `&str` API, which is `O(position)`; they exist
//! to keep that cost visible (and budgeted) until the rope buffer exposes
//! line slices directly.

use criterion::{black_box, criterion_group, criterion_main, Criterion};
use kestrel_bench::sample_text;
use kestrel_editor::movement::{
    move_down, next_grapheme, next_word_start, prev_grapheme, smart_line_start, WordKind,
};

fn movement_benches(c: &mut Criterion) {
    // A typical code line, as produced by `sample_text`.
    let line = "    let value_42 = computeHTTPResponse(input, 42);\n";
    let line_len = line.trim_end().chars().count();

    c.bench_function("movement/next_grapheme_line_sweep", |b| {
        b.iter(|| {
            let mut pos = 0;
            while pos < line_len {
                pos = next_grapheme(black_box(line), pos);
            }
            black_box(pos)
        })
    });

    c.bench_function("movement/prev_grapheme_line_sweep", |b| {
        b.iter(|| {
            let mut pos = line_len;
            while pos > 0 {
                pos = prev_grapheme(black_box(line), pos);
            }
            black_box(pos)
        })
    });

    c.bench_function("movement/next_word_start_subword_line", |b| {
        b.iter(|| {
            let mut pos = 0;
            loop {
                pos = next_word_start(black_box(line), pos, WordKind::Subword);
                if pos >= line_len {
                    break;
                }
            }
            black_box(pos)
        })
    });

    c.bench_function("movement/smart_line_start_line", |b| {
        b.iter(|| black_box(smart_line_start(black_box(line), black_box(line_len))))
    });

    // Vertical move in the middle of a 10k-line document. Includes the
    // `&str` char<->byte conversion up to the cursor.
    let doc_10k = sample_text(10_000);
    let mid_10k = sample_text(5_000).chars().count();
    c.bench_function("movement/move_down_10k_lines_mid", |b| {
        b.iter(|| black_box(move_down(black_box(&doc_10k), black_box(mid_10k), None)))
    });

    // Grapheme step at the very end of a 100k-line document: conversion
    // bound on the `&str` API (see module docs in movement.rs).
    let doc_100k = sample_text(100_000);
    let end_100k = doc_100k.chars().count();
    c.bench_function("movement/prev_grapheme_100k_doc_end", |b| {
        b.iter(|| black_box(prev_grapheme(black_box(&doc_100k), black_box(end_100k))))
    });
}

criterion_group!(benches, movement_benches);
criterion_main!(benches);
