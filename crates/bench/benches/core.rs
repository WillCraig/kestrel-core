use std::path::PathBuf;
use std::sync::OnceLock;

use criterion::{black_box, criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};
use kestrel_bench::sample_text;
use kestrel_buffer::{Anchor, Bias, Buffer, Point};
use kestrel_search::fuzzy_score;
use kestrel_search::project::{
    collect_matches, search_streaming, CancellationToken, CaseSensitivity, SearchOptions,
};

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

/// Deterministic xorshift64* PRNG so bench offsets are stable run to run
/// (no extra dependency for a fixed pattern).
struct XorShift64(u64);

impl XorShift64 {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n as u64) as usize
    }
}

const INDEX_CONVERSIONS: usize = 1_000_000;

/// 1M random conversions against a 100k-line buffer, per bench. Each
/// bench does exactly INDEX_CONVERSIONS conversions per iteration (see
/// Throughput), exercising uniformly random seeks across the whole rope.
fn index_benches(c: &mut Criterion) {
    let text = sample_text(100_000);
    let buf = Buffer::from_text(&text);
    let mut rng = XorShift64(0x9E37_79B9_7F4A_7C15);

    let char_offsets: Vec<usize> = (0..INDEX_CONVERSIONS)
        .map(|_| rng.below(buf.len_chars() + 1))
        .collect();
    let byte_offsets: Vec<usize> = (0..INDEX_CONVERSIONS)
        .map(|_| rng.below(buf.len_bytes() + 1))
        .collect();
    let utf16_offsets: Vec<usize> = (0..INDEX_CONVERSIONS)
        .map(|_| rng.below(buf.len_utf16() + 1))
        .collect();
    // Points spread over all lines; col ranges past the end of the
    // ~38-char sample lines so clamping is exercised too.
    let points: Vec<Point> = (0..INDEX_CONVERSIONS)
        .map(|_| Point::new(rng.below(buf.line_count()), rng.below(64)))
        .collect();

    let mut group = c.benchmark_group("index");
    group.throughput(Throughput::Elements(INDEX_CONVERSIONS as u64));

    group.bench_function("char_to_point_1m", |b| {
        b.iter(|| {
            let mut acc = 0usize;
            for &off in &char_offsets {
                let p = buf.char_to_point(black_box(off));
                acc += p.line + p.col;
            }
            black_box(acc)
        })
    });
    group.bench_function("point_to_char_1m", |b| {
        b.iter(|| {
            let mut acc = 0usize;
            for &p in &points {
                acc += buf.point_to_char(black_box(p));
            }
            black_box(acc)
        })
    });
    group.bench_function("byte_to_char_1m", |b| {
        b.iter(|| {
            let mut acc = 0usize;
            for &off in &byte_offsets {
                acc += buf.byte_to_char(black_box(off));
            }
            black_box(acc)
        })
    });
    group.bench_function("utf16_to_char_1m", |b| {
        b.iter(|| {
            let mut acc = 0usize;
            for &off in &utf16_offsets {
                acc += buf.utf16_to_char(black_box(off));
            }
            black_box(acc)
        })
    });
    group.bench_function("char_to_byte_1m", |b| {
        b.iter(|| {
            let mut acc = 0usize;
            for &off in &char_offsets {
                acc += buf.char_to_byte(black_box(off));
            }
            black_box(acc)
        })
    });
    group.finish();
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

/// Generates (once per machine, cached in the temp dir) a 50,000-file tree
/// for the project-search benches: 250 directories × 200 small Rust files,
/// ~10 lines each, every file containing `needle_value` twice.
fn project_search_tree_50k() -> &'static PathBuf {
    static TREE: OnceLock<PathBuf> = OnceLock::new();
    TREE.get_or_init(|| {
        let root = std::env::temp_dir().join("kestrel-project-search-50k");
        let marker = root.join(".kestrel-bench-complete");
        if marker.exists() {
            return root;
        }
        let _ = std::fs::remove_dir_all(&root);
        let mut dirs = Vec::new();
        for group in 0..250 {
            let dir = root.join(format!("src/group_{group}"));
            std::fs::create_dir_all(&dir).unwrap();
            dirs.push(dir);
        }
        for i in 0..50_000usize {
            let contents = format!(
                "fn function_{i}() {{}}\n\
                 let needle_value = {i};\n\
                 let other = compute_{i}(needle_value);\n\
                 let filler_one = alpha_{i};\n\
                 let filler_two = beta_{i};\n\
                 let filler_three = gamma_{i};\n\
                 let filler_four = delta_{i};\n\
                 // end of file {i}\n",
            );
            std::fs::write(dirs[i % 250].join(format!("file_{i}.rs")), contents).unwrap();
        }
        std::fs::write(&marker, "50000").unwrap();
        root
    })
}

fn project_search_benches(c: &mut Criterion) {
    let root = project_search_tree_50k();
    let mut group = c.benchmark_group("search/project_50k_files");
    // Each sample is a full 50k-file scan; 10 samples keep a measurement run
    // bounded while still averaging out noise.
    group.sample_size(10);

    let literal = SearchOptions::literal("needle_value").with_case(CaseSensitivity::Sensitive);
    group.bench_with_input(BenchmarkId::new("literal", 50_000), root, |b, root| {
        b.iter(|| {
            let (matches, stats) =
                collect_matches(root, &literal, &CancellationToken::new()).unwrap();
            black_box((matches.len(), stats.total_matches))
        })
    });

    let regex = SearchOptions::regex(r"needle_value = \d+").with_case(CaseSensitivity::Sensitive);
    group.bench_with_input(BenchmarkId::new("regex", 50_000), root, |b, root| {
        b.iter(|| {
            let (matches, stats) =
                collect_matches(root, &regex, &CancellationToken::new()).unwrap();
            black_box((matches.len(), stats.total_matches))
        })
    });

    group.bench_with_input(
        BenchmarkId::new("streaming_parallel", 50_000),
        root,
        |b, root| {
            b.iter(|| {
                let stream = search_streaming(root, &literal, &CancellationToken::new()).unwrap();
                let lines: usize = stream.receiver.iter().count();
                let stats = stream.join().unwrap();
                black_box((lines, stats.total_matches))
            })
        },
    );
    group.finish();
}

criterion_group!(
    benches,
    buffer_benches,
    index_benches,
    search_benches,
    anchor_benches,
    project_search_benches
);
criterion_main!(benches);
