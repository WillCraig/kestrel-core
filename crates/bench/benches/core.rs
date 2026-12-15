use criterion::{black_box, criterion_group, criterion_main, Criterion};
use kestrel_bench::sample_text;
use kestrel_buffer::Buffer;
use kestrel_search::fuzzy_score;
use kestrel_vim::motion::{apply_motion, GoalColumn, Motion, MotionContext, MotionSpec};
use std::num::NonZeroUsize;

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

fn vim_benches(c: &mut Criterion) {
    let text = sample_text(100_000);
    let spec = |motion: Motion, count: usize| MotionSpec::new(motion, NonZeroUsize::new(count));
    let mut ctx = MotionContext::new(GoalColumn::Column(20));
    c.bench_function("vim/word_forward_100k_lines", |b| {
        b.iter(|| apply_motion(black_box(&text), 0, spec(Motion::WordForward, 0), &mut ctx))
    });
    c.bench_function("vim/word_forward_count10_100k_lines", |b| {
        b.iter(|| apply_motion(black_box(&text), 0, spec(Motion::WordForward, 10), &mut ctx))
    });
    c.bench_function("vim/down_100k_lines", |b| {
        b.iter(|| apply_motion(black_box(&text), 0, spec(Motion::Down, 0), &mut ctx))
    });
    c.bench_function("vim/find_char_100k_lines", |b| {
        b.iter(|| {
            apply_motion(
                black_box(&text),
                0,
                spec(Motion::FindChar('('), 0),
                &mut ctx,
            )
        })
    });
    c.bench_function("vim/goto_last_line_100k_lines", |b| {
        b.iter(|| apply_motion(black_box(&text), 0, spec(Motion::LastLine, 0), &mut ctx))
    });
    c.bench_function("vim/percent_count_100k_lines", |b| {
        b.iter(|| apply_motion(black_box(&text), 0, spec(Motion::Percent, 50), &mut ctx))
    });
}

criterion_group!(benches, buffer_benches, search_benches, vim_benches);
criterion_main!(benches);
