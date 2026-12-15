use criterion::{black_box, criterion_group, criterion_main, Criterion};
use kestrel_bench::sample_text;
use kestrel_buffer::{Anchor, Bias, Buffer};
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

fn anchor_benches(c: &mut Criterion) {
    let text = sample_text(100_000);

    // 10k anchors at version 0, spread evenly through the buffer,
    // alternating bias so both transform paths are exercised.
    let mut edited = Buffer::from_text(&text);
    let len = edited.len_chars();
    let anchors: Vec<Anchor> = (0..10_000)
        .map(|i| {
            let offset = i * len / 10_000;
            let bias = if i % 2 == 0 { Bias::Left } else { Bias::Right };
            edited.anchor_at(offset, bias)
        })
        .collect();

    // 1k deterministic pseudo-random edits (insert/delete mix) applied
    // after the anchors were taken. Setup runs once, outside the timed
    // region: the bench measures pure resolution cost.
    let mut state: u64 = 0x853c_49e6_748f_ea9b;
    let mut next = move || {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (state >> 33) as usize
    };
    for i in 0..1_000 {
        let pos = next() % edited.len_chars().max(1);
        if i % 3 == 2 {
            edited.delete(pos..pos + 1);
        } else {
            edited.insert(pos, "x");
        }
    }
    assert_eq!(edited.version(), 1_000);

    c.bench_function("buffer/anchor_resolve_10k_after_1k_edits", |b| {
        b.iter(|| {
            black_box(
                anchors
                    .iter()
                    .map(|anchor| anchor.resolve(&edited))
                    .sum::<usize>(),
            )
        })
    });

    // Baseline: same anchors, no intervening edits (empty replay).
    let pristine = Buffer::from_text(&text);
    let pristine_anchors: Vec<Anchor> = (0..10_000)
        .map(|i| {
            let offset = i * len / 10_000;
            let bias = if i % 2 == 0 { Bias::Left } else { Bias::Right };
            pristine.anchor_at(offset, bias)
        })
        .collect();
    c.bench_function("buffer/anchor_resolve_10k_no_edits", |b| {
        b.iter(|| {
            black_box(
                pristine_anchors
                    .iter()
                    .map(|anchor| anchor.resolve(&pristine))
                    .sum::<usize>(),
            )
        })
    });
}

criterion_group!(benches, buffer_benches, search_benches, anchor_benches);
criterion_main!(benches);
