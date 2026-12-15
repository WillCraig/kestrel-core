use criterion::{black_box, criterion_group, criterion_main, Criterion, Throughput};
use kestrel_bench::sample_text;
use kestrel_buffer::Buffer;
use kestrel_search::fuzzy_score;
use kestrel_terminal::Terminal;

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

criterion_group!(benches, buffer_benches, search_benches, terminal_benches);
criterion_main!(benches);
