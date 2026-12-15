use criterion::{black_box, criterion_group, criterion_main, Criterion, Throughput};
use kestrel_bench::{mixed_width_lines, sample_text};
use kestrel_buffer::{Anchor, Bias, Buffer, Point};
use kestrel_search::fuzzy_score;
use kestrel_terminal::Terminal;
use kestrel_text::{char_offset_to_column, column_to_char_offset, display_columns};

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

fn text_benches(c: &mut Criterion) {
    let lines = mixed_width_lines(100_000);
    c.bench_function("text/display_columns_100k_mixed_lines", |b| {
        b.iter(|| {
            lines
                .iter()
                .map(|line| display_columns(black_box(line), 4))
                .sum::<usize>()
        })
    });

    // One long mixed line (~2k chars); caret mapping scans from line start,
    // so probe near the end of the line.
    let long_line = mixed_width_lines(40).join("");
    let probe_char = long_line.chars().count() * 9 / 10;
    c.bench_function("text/column_mapping_mixed_line", |b| {
        b.iter(|| {
            let col = char_offset_to_column(black_box(&long_line), probe_char, 4);
            column_to_char_offset(black_box(&long_line), col, 4)
        })
    });
}

/// Builds ~10 MB of realistic `cargo build` output: coloured compile
/// lines, warnings with `file:line:col` references, and CR-overwritten
/// progress lines. This is the terminal ingest hot path.
fn cargo_build_output_10mb() -> Vec<u8> {
    let mut out: Vec<u8> = Vec::with_capacity(10_500_000);
    let mut i = 0u32;
    while out.len() < 10_000_000 {
        out.extend_from_slice(
            format!(
                "\x1b[1m\x1b[36m   Compiling\x1b[0m demo_crate_{} v0.1.{}\r\n",
                i % 500,
                i % 97
            )
            .as_bytes(),
        );
        out.extend_from_slice(
            format!(
                "\x1b[1m\x1b[33mwarning\x1b[0m: unused variable `value_{i}`\r\n \
                 \x1b[1m\x1b[94m-->\x1b[0m src/module_{}/file_{}.rs:{}:{}\r\n",
                i % 500,
                i % 500,
                (i % 4000) + 1,
                (i % 120) + 1
            )
            .as_bytes(),
        );
        out.extend_from_slice(
            format!(
                "\x1b[38;5;196merror[E0308]\x1b[0m: mismatched types in \
                 src/lib.rs:{}:{} (expected u32, found String)\r\n",
                (i % 9000) + 1,
                (i % 80) + 1
            )
            .as_bytes(),
        );
        // Progress-bar style carriage-return overwrites.
        for pct in [3, 17, 42, 68, 100] {
            out.extend_from_slice(
                format!("\r  Building {i} [{pct:>3}%] ##########          ").as_bytes(),
            );
        }
        out.extend_from_slice(b"\r\n\x1b[38;2;20;200;120m    Finished\x1b[0m in 12.34s\r\n");
        i += 1;
    }
    out
}

fn terminal_benches(c: &mut Criterion) {
    let data = cargo_build_output_10mb();
    let mut group = c.benchmark_group("terminal");
    group.throughput(Throughput::Bytes(data.len() as u64));
    // 10 MB per sample is already expensive; 10 samples bound bench time.
    group.sample_size(10);
    group.bench_function("ingest_10mb_cargo_output", |b| {
        b.iter(|| {
            let mut t = Terminal::with_scrollback(120, 40, 10_000);
            t.feed(black_box(&data));
            black_box(t.grid().scrollback_len())
        })
    });
    group.finish();
}

criterion_group!(
    benches,
    buffer_benches,
    index_benches,
    search_benches,
    anchor_benches,
    text_benches,
    terminal_benches
);
criterion_main!(benches);
