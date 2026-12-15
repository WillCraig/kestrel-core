//! Criterion benches for the realistic editor workloads (#30).
//!
//! Benchmark names come from the `*_BUDGET` consts in
//! `kestrel_bench::workloads`, so a bench can never exist without a
//! matching entry in `budgets.toml` (enforced by a unit test there).
//! Fixtures are generated once, outside the timed regions; per-iteration
//! state is rebuilt with `iter_batched` where a bench mutates its buffer.

use criterion::{black_box, criterion_group, criterion_main, BatchSize, Criterion};
use kestrel_bench::workloads::{
    code_fixture, file_tree, insert_at_cursors, lines_containing, log_fixture, open_chunked,
    recorded_session, replay_typing, scroll_sweep, CodeFileKind, FUZZY_SEARCH_BUDGET,
    LARGE_CODE_LINES, LARGE_LOG_BYTES, LARGE_TREE_FILES, LOG_SEARCH_BUDGET, MULTI_CURSOR_BUDGET,
    OPEN_LOG_BUDGET, SCROLL_SWEEP_BUDGET, TYPING_REPLAY_BUDGET, UTF16_WRITE_BUDGET,
};
use kestrel_buffer::Buffer;
use kestrel_editor::{Selection, SelectionSet};
use kestrel_project::is_default_ignored;
use kestrel_search::fuzzy_score;
use std::path::Path;

/// Replays the recorded 1,000-keystroke session into a 1,000-line file,
/// starting mid-document (the realistic "user is editing" case).
fn typing_replay_bench(c: &mut Criterion) {
    let base = Buffer::from_text(&code_fixture(CodeFileKind::TypeScript, 1_000));
    let start_cursor = base.len_chars() / 2;
    let session = recorded_session();
    c.bench_function(TYPING_REPLAY_BUDGET.name, |b| {
        b.iter_batched(
            || base.clone(),
            |mut buffer| {
                black_box(replay_typing(
                    &mut buffer,
                    black_box(&session),
                    start_cursor,
                ))
            },
            BatchSize::SmallInput,
        )
    });
}

/// Sweeps a 48-line viewport down a 100k-line Rust file, 24 lines at a
/// time, reading every visible line through `Buffer::line` per frame.
fn scroll_sweep_bench(c: &mut Criterion) {
    let buffer = Buffer::from_text(&code_fixture(CodeFileKind::Rust, LARGE_CODE_LINES));
    c.bench_function(SCROLL_SWEEP_BUDGET.name, |b| {
        b.iter(|| black_box(scroll_sweep(black_box(&buffer), 48, 24)));
    });
}

/// Opens the full 100 MB log fixture through the chunked large-file path.
fn open_log_bench(c: &mut Criterion) {
    let text = log_fixture(LARGE_LOG_BYTES);
    c.bench_function(OPEN_LOG_BUDGET.name, |b| {
        b.iter(|| black_box(open_chunked(black_box(&text), 64 * 1024)));
    });
}

/// Inserts at 1,000 simultaneous cursors (one per 100 lines) in a
/// 100k-line Swift file. The `SelectionSet` is built and validated in
/// setup; the timed region is the multi-cursor edit itself.
fn multi_cursor_bench(c: &mut Criterion) {
    let text = code_fixture(CodeFileKind::Swift, LARGE_CODE_LINES);
    let base = Buffer::from_text(&text);
    let mut cursors = Vec::with_capacity(LARGE_CODE_LINES / 100);
    let mut offset = 0;
    for (idx, line) in text.lines().enumerate() {
        if idx.is_multiple_of(100) {
            cursors.push(offset);
        }
        offset += line.chars().count() + 1; // +1 for the terminating '\n'
    }
    let mut set = SelectionSet::default();
    for &pos in &cursors {
        set.add(Selection::cursor(pos));
    }
    assert_eq!(set.len(), cursors.len(), "cursors must not merge");
    let heads: Vec<usize> = set.as_slice().iter().map(|s| s.head).collect();

    c.bench_function(MULTI_CURSOR_BUDGET.name, |b| {
        b.iter_batched(
            || base.clone(),
            |mut buffer| black_box(insert_at_cursors(&mut buffer, black_box(&heads), ";")),
            BatchSize::SmallInput,
        );
    });
}

/// Fuzzy file-finder query over the 50k-file tree with build dirs
/// filtered out — the per-keystroke finder path.
fn fuzzy_search_bench(c: &mut Criterion) {
    let tree = file_tree(LARGE_TREE_FILES);
    c.bench_function(FUZZY_SEARCH_BUDGET.name, |b| {
        b.iter(|| {
            tree.iter()
                .filter(|path| !is_default_ignored(Path::new(path)))
                .filter_map(|path| fuzzy_score(black_box("modulefile"), path))
                .count()
        })
    });
}

/// Line-oriented text search ("find ERROR") over 10 MB of log fixture —
/// a reduced, CI-friendly slice of the 100 MB file.
fn log_search_bench(c: &mut Criterion) {
    let text = log_fixture(10 * 1024 * 1024);
    c.bench_function(LOG_SEARCH_BUDGET.name, |b| {
        b.iter(|| black_box(lines_containing(black_box(&text), "ERROR")));
    });
}

/// UTF-16LE fixture with a BOM: `chars` of repeated source lines so
/// `Buffer::load` detects Utf16Le encoding.
fn utf16le_fixture(chars: usize) -> Vec<u8> {
    const LINE: &str = "fn compute_value(input: i32) -> i32 { input * 2 + 1 }\n";
    let mut text = String::with_capacity(chars + LINE.len());
    while text.len() < chars {
        text.push_str(LINE);
    }
    let mut bytes = vec![0xFF, 0xFE];
    for unit in text.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

/// Encodes a 500k-char UTF-16LE buffer to a real file via
/// `Buffer::write_to` (issue #454: this used to be one `write_all`
/// per character — a write syscall each. A sink would let the
/// optimizer discard the bytes and hide that cost, so the bench
/// truncates and rewrites a temp file per iteration instead).
fn utf16le_write_bench(c: &mut Criterion) {
    let buffer = Buffer::load(std::io::Cursor::new(utf16le_fixture(500_000))).unwrap();
    let path = std::env::temp_dir().join("kestrel-utf16le-write-bench.tmp");
    c.bench_function(UTF16_WRITE_BUDGET.name, |b| {
        b.iter(|| {
            let mut file = std::fs::File::create(&path).unwrap();
            buffer.write_to(&mut file).unwrap();
        });
    });
    let _ = std::fs::remove_file(&path);
}

criterion_group!(
    benches,
    typing_replay_bench,
    scroll_sweep_bench,
    open_log_bench,
    multi_cursor_bench,
    fuzzy_search_bench,
    log_search_bench,
    utf16le_write_bench,
);
criterion_main!(benches);
