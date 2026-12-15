use criterion::{black_box, criterion_group, criterion_main, BatchSize, Criterion};
use kestrel_bench::sample_text;
use kestrel_git::diff::{diff_lines, diff_texts, split_lines, EditWindow, LineDiffer};
use std::fmt::Write as _;

/// Builds the bench pair used by the issue budget: a 100k-line file with
/// 100 single-line edits scattered roughly every 1000 lines.
fn scattered_edit_text(old: &str) -> String {
    let mut lines: Vec<&str> = split_lines(old);
    for k in 0..100 {
        let idx = (k * 997 + 13) % lines.len();
        lines[idx] = "    let edited_value = compute(input, 43);\n";
    }
    lines.concat()
}

fn git_diff_benches(c: &mut Criterion) {
    let old = sample_text(100_000);
    let new = scattered_edit_text(&old);
    let old_lines = split_lines(&old);
    let new_lines = split_lines(&new);

    c.bench_function("git/diff_texts_100k_lines_100_edits", |b| {
        b.iter(|| diff_texts(black_box(&old), black_box(&new)))
    });

    c.bench_function("git/diff_lines_100k_lines_100_edits", |b| {
        b.iter(|| diff_lines(black_box(&old_lines), black_box(&new_lines)))
    });

    // One-line edit in the middle: rediff with a 1-line window must not
    // touch the other ~100k lines. `one_edit_lines` differs from `old`
    // only inside the window, so the window contract holds on every
    // iteration.
    let mut one_edit_lines = old_lines.clone();
    one_edit_lines[50_000] = "    let edited_value = compute(input, 43);\n";
    let window = EditWindow::new(50_000..50_001, 50_000..50_001);
    c.bench_function("git/rediff_window_100k_lines_1_edit", |b| {
        // Fresh differ per iteration (setup is untimed): with a reused
        // differ the compiler can hoist the invariant computation out
        // of criterion's loop and report a meaningless ~0 ns.
        b.iter_batched(
            || {
                let mut differ = LineDiffer::new(&old);
                differ.diff(&old);
                differ
            },
            |mut differ| {
                let total: usize = differ
                    .rediff_lines(black_box(&one_edit_lines), black_box(&window))
                    .iter()
                    .map(|h| h.old_len() + h.new_len())
                    .sum();
                // Return the differ so its (multi-MB) drop cost is
                // outside the timed region, not attributed to rediff.
                (total, differ)
            },
            BatchSize::SmallInput,
        )
    });

    // Full diff of a completely rewritten file: exercises the Histogram
    // fallback end to end (no correctness budget, regression signal).
    let mut rewritten = String::with_capacity(100_000 * 40);
    for i in 0..100_000 {
        let _ = writeln!(rewritten, "    let other_{i} = compute(input, 7);");
    }
    c.bench_function("git/diff_texts_100k_lines_rewritten", |b| {
        b.iter(|| diff_texts(black_box(&old), black_box(&rewritten)))
    });
}

criterion_group!(benches, git_diff_benches);
criterion_main!(benches);
