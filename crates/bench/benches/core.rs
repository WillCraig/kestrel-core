use criterion::{black_box, criterion_group, criterion_main, BatchSize, Criterion, Throughput};
use kestrel_bench::{mixed_width_lines, sample_text};
use kestrel_buffer::{Anchor, Bias, Buffer, Point};
use kestrel_editor::{insert_text, Selection, SelectionSet};
use kestrel_search::fuzzy_score;
use kestrel_settings::{jsonc, Settings, SettingsStack};
use kestrel_text::layout::{FontKey, LayoutCache, MonospaceShaper, Shaper};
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

/// A realistic hand-written settings file: comments, trailing commas,
/// every top-level key and several per-language sections.
const SETTINGS_TEXT: &str = r#"{
    // Kestrel user settings
    "tab_width": 2,
    "font_size": 15.5,
    "theme": "Kestrel Night",
    "vim_mode": false,
    "soft_wrap": true,
    "formatter": "prettier",
    "lsp": {
        "enabled": true,
        "command": "typescript-language-server",
        "args": ["--stdio", "--log-level", "off"],
    },
    "languages": {
        "rust": { "tab_width": 4, "formatter": "rustfmt", "lsp": { "command": "rust-analyzer" } },
        "swift": { "tab_width": 4, "formatter": "swift-format", "lsp": { "enabled": true } },
        "python": { "tab_width": 4, "formatter": "ruff format" },
        "c": { "tab_width": 4, "lsp": { "command": "clangd", "args": ["--background-index"] } },
        "cpp": { "tab_width": 4, "lsp": { "command": "clangd" } },
        "typescript": { "tab_width": 2, "formatter": "prettier --write" },
    },
}
"#;

const PROJECT_TEXT: &str = r#"{
    /* per-worktree overrides */
    "tab_width": 4,
    "languages": {
        "rust": { "formatter": "rustfmt --edition 2021" },
        "python": { "lsp": { "command": "pyright" } },
    },
}
"#;

fn settings_benches(c: &mut Criterion) {
    c.bench_function("settings/parse_jsonc", |b| {
        b.iter(|| jsonc::parse(black_box(SETTINGS_TEXT)).unwrap())
    });
    c.bench_function("settings/resolve_layers", |b| {
        let mut stack = SettingsStack::new();
        stack.set_user_text(SETTINGS_TEXT).unwrap();
        stack.set_project_text(PROJECT_TEXT).unwrap();
        b.iter(|| stack.resolve().unwrap())
    });
    c.bench_function("settings/json_schema", |b| b.iter(Settings::json_schema));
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

fn layout_benches(c: &mut Criterion) {
    // A 60-line viewport of code-like text, the frame-path unit from
    // ARCHITECTURE.md (120 Hz scrolling, <8ms keystroke-to-pixel budget).
    let owned: Vec<String> = sample_text(60).lines().map(str::to_owned).collect();
    let lines: Vec<&str> = owned.iter().map(String::as_str).collect();
    let shaper = MonospaceShaper::new();
    let font = FontKey::monospace();

    c.bench_function("text/layout_viewport_60_cold", |b| {
        b.iter_batched(
            || LayoutCache::with_capacity(512),
            |mut cache| {
                black_box(cache.layout_lines(
                    black_box(&lines),
                    black_box(&font),
                    black_box(14.0),
                    &shaper,
                ))
            },
            BatchSize::SmallInput,
        )
    });

    c.bench_function("text/layout_viewport_60_warm", |b| {
        let mut cache = LayoutCache::with_capacity(512);
        cache.layout_lines(&lines, &font, 14.0, &shaper);
        b.iter(|| {
            black_box(cache.layout_lines(
                black_box(&lines),
                black_box(&font),
                black_box(14.0),
                &shaper,
            ))
        })
    });

    c.bench_function("text/layout_viewport_60_cold_no_cache", |b| {
        b.iter(|| {
            let laid: Vec<_> = lines
                .iter()
                .map(|line| shaper.shape(black_box(line), &font, 14.0))
                .collect();
            black_box(laid)
        })
    });

    c.bench_function("text/hit_test_column_for_x", |b| {
        let text = sample_text(1);
        let laid = shaper.shape(text.trim_end(), &font, 14.0);
        b.iter(|| {
            let mut col = 0usize;
            let mut x = 0.0f32;
            while x < laid.width() {
                col = black_box(laid.column_for_x(black_box(x)));
                x += 7.3;
            }
            black_box(col)
        })
    });
}

fn editor_benches(c: &mut Criterion) {
    let text = sample_text(100_000);
    // One cursor every 100 lines (1,000 cursors), just after the indent.
    let mut selections = SelectionSet::default();
    let mut line_start = 0usize;
    for (line, piece) in text.split_inclusive('\n').enumerate() {
        if line % 100 == 0 {
            selections.add(Selection::cursor(line_start + 4));
        }
        line_start += piece.chars().count();
    }
    assert_eq!(selections.len(), 1_000);

    c.bench_function("editor/type_char_1000_cursors_100k_lines", |b| {
        b.iter_batched(
            || Buffer::from_text(&text),
            |mut buffer| {
                black_box(insert_text(&mut buffer, &selections, black_box("x")).unwrap());
            },
            BatchSize::SmallInput,
        );
    });
}

criterion_group!(
    benches,
    buffer_benches,
    index_benches,
    search_benches,
    settings_benches,
    anchor_benches,
    text_benches,
    layout_benches,
    editor_benches
);
criterion_main!(benches);
