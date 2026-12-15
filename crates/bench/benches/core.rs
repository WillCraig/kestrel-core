use criterion::{
    black_box, criterion_group, criterion_main, BatchSize, BenchmarkId, Criterion, Throughput,
};
use kestrel_bench::{
    generate_file_tree, generated_tree_root, mixed_width_lines, remove_generated_tree, sample_rust,
    sample_text,
};
use kestrel_buffer::{Anchor, Bias, Buffer, Point};
use kestrel_capi::{
    kestrel_buffer_free, kestrel_buffer_insert, kestrel_buffer_len_chars, kestrel_buffer_new,
    kestrel_buffer_text, kestrel_string_free, KestrelStatus, KestrelString,
};
use kestrel_editor::undo::{Edit, RecordOptions, UndoConfig, UndoTree};
use kestrel_editor::{insert_text, Selection, SelectionSet};
use kestrel_git::Repository;
use kestrel_lsp::completion::{expand_snippet, CompletionSession, TriggerPolicy};
use kestrel_lsp::{encode_message, FrameDecoder};
use kestrel_project::{FileTree, ScanOptions};
use kestrel_render::encode::{
    decode, encode, DamageRect, EncodedFrame, EncodedGlyph, EncodedPrimitive,
};
use kestrel_search::finder::{FinderConfig, FinderIndex};
use kestrel_search::project::{
    collect_matches, search_streaming, CancellationToken, CaseSensitivity, SearchOptions,
};
use kestrel_search::{fuzzy_match, fuzzy_score, fuzzy_top_k};
use kestrel_settings::{jsonc, Settings, SettingsStack};
use kestrel_syntax::{ByteEdit, IncrementalSession, Language, LanguageRegistry, Parser};
use kestrel_tasks::defaults::detect_kinds;
use kestrel_tasks::spec::{parse_tasks_file, TaskContext, TaskGroup, TaskSpec, TasksFile};
use kestrel_terminal::Terminal;
use kestrel_text::layout::{FontKey, LayoutCache, MonospaceShaper, Shaper};
use kestrel_text::{char_offset_to_column, column_to_char_offset, display_columns};
use kestrel_theme::{Theme, MIN_CONTRAST_AA};
use kestrel_vim::motion::{apply_motion, GoalColumn, Motion, MotionContext, MotionSpec};
use kestrel_vim::operator::{apply_operator_motion, Operator};
use kestrel_vim::search::{
    word_at, SearchDirection, SearchOptions as VimSearchOptions, SearchState,
};
use kestrel_vim::state::VimState;
use kestrel_vim::visual::{apply_visual_operator, VisualKind, VisualState};
use lsp_types::CompletionItem;
use std::ffi::CString;
use std::io::Cursor;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

/// Synthetic file contents of at least `target` bytes (repeated code lines).
fn synthetic_file_bytes(target: usize) -> Vec<u8> {
    let line = b"    let value = compute(input, 42); // kestrel bench fixture\n";
    let mut data = Vec::with_capacity(target + line.len());
    while data.len() < target {
        data.extend_from_slice(line);
    }
    data
}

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
    // Issue #454: UTF-16 save path. ~1 MiB of UTF-16LE text (mixed
    // ASCII / BMP / astral), loaded once and re-encoded per iteration.
    // The old path issued one `write_all` per char into the Vec.
    let utf16_line = "fn add(a: i32, b: i32) -> i32 { a + b } // héllo 中文 😀\n";
    let mut utf16_text = String::new();
    while utf16_text.encode_utf16().count() < 512 * 1024 {
        utf16_text.push_str(utf16_line);
    }
    let mut utf16_bytes = vec![0xFF, 0xFE];
    for unit in utf16_text.encode_utf16() {
        utf16_bytes.extend_from_slice(&unit.to_le_bytes());
    }
    let utf16_buf = Buffer::load(Cursor::new(utf16_bytes)).unwrap();
    debug_assert_eq!(utf16_buf.encoding(), kestrel_buffer::Encoding::Utf16Le);
    c.bench_function("buffer/to_bytes_utf16_1mb", |b| {
        b.iter(|| black_box(utf16_buf.to_bytes()))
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
    // 100k candidates for the file-finder budget (16 ms per keystroke):
    // a deterministic spread of directory depths and filenames, with a
    // few strong matches for the benchmark queries mixed in.
    let mut paths_100k: Vec<String> = (0..100_000)
        .map(|i| match i % 97 {
            0 => format!("src/module_{}/deep/nested/file_{}.rs", i % 1000, i),
            1 => format!("crates/crate_{}/src/lib_{}.rs", i % 100, i),
            _ => format!("src/module_{}/file_{}.rs", i % 1000, i),
        })
        .collect();
    paths_100k[500] = "src/main.rs".to_string();
    paths_100k[50_000] = "src/models.rs".to_string();
    paths_100k[99_000] = "tests/main.rs".to_string();
    let paths_100k_refs: Vec<&str> = paths_100k.iter().map(String::as_str).collect();

    c.bench_function("search/fuzzy_10k_paths", |b| {
        b.iter(|| {
            paths
                .iter()
                .filter_map(|p| fuzzy_score(black_box("modfile9"), p))
                .count()
        })
    });
    c.bench_function("search/fuzzy_match_src/main.rs", |b| {
        b.iter(|| fuzzy_match(black_box("mrs"), black_box("src/main.rs")))
    });
    c.bench_function("search/fuzzy_top_k_100k_k10", |b| {
        b.iter(|| fuzzy_top_k(black_box("mrs"), &paths_100k_refs, black_box(10)))
    });
    c.bench_function("search/fuzzy_top_k_100k_k100", |b| {
        b.iter(|| fuzzy_top_k(black_box("modfile"), &paths_100k, black_box(100)))
    });

    // Incremental file finder (issue #56) over the same 100k paths: a
    // few paths carry recency/open state, as in a live session. The
    // per-keystroke query budget is 16 ms (ARCHITECTURE.md).
    let mut finder = FinderIndex::from_paths(&paths_100k_refs, FinderConfig::default());
    finder.record_access_at(Path::new("src/main.rs"), 1_000_000);
    finder.set_open_at(Path::new("src/models.rs"), true, 1_000_500);
    c.bench_function("search/finder_query_100k", |b| {
        b.iter(|| finder.query_at(black_box("mrs"), black_box(10), black_box(1_000_000)))
    });
    c.bench_function("search/finder_query_empty_100k", |b| {
        b.iter(|| finder.query_at(black_box(""), black_box(10), black_box(1_000_000)))
    });
    // One add + rename + remove cycle (net-zero, so the index is back
    // to its initial state for the next iteration): the fs-event cost
    // the index must absorb off the keystroke path.
    c.bench_function("search/finder_update_100k", |b| {
        let scratch = Path::new("src/__bench_scratch__.rs");
        let renamed = Path::new("src/__bench_scratch_renamed__.rs");
        b.iter(|| {
            black_box(finder.add(black_box(scratch)));
            black_box(finder.rename(black_box(scratch), black_box(renamed)));
            black_box(finder.remove(black_box(renamed)));
        })
    });
}

fn load_benches(c: &mut Criterion) {
    // Streaming load (Buffer::load) of large synthetic files. Budgets for
    // these names live in crates/bench/budgets.toml.
    for (name, target) in [
        ("buffer/load_streaming_10mb", 10 * 1024 * 1024),
        ("buffer/load_streaming_100mb", 100 * 1024 * 1024),
    ] {
        let data = synthetic_file_bytes(target);
        c.bench_function(name, |b| {
            b.iter(|| {
                Buffer::load(Cursor::new(black_box(&data))).expect("in-memory load cannot fail")
            });
        });
    }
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

    // Batch counterpart (issue #126): one sweep of the edit log for
    // all 10k anchors instead of a replay per anchor.
    c.bench_function("buffer/anchor_resolve_batch_10k_after_1k_edits", |b| {
        b.iter(|| {
            black_box(
                edited
                    .resolve_anchors(black_box(&anchors))
                    .iter()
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

    // Same probe on a long ASCII line (~2k chars of code-like text):
    // the overwhelmingly common caret-mapping case.
    let ascii_line = sample_text(40).replace('\n', " ");
    let ascii_probe = ascii_line.chars().count() * 9 / 10;
    c.bench_function("text/column_mapping_ascii_line", |b| {
        b.iter(|| {
            let col = char_offset_to_column(black_box(&ascii_line), ascii_probe, 4);
            column_to_char_offset(black_box(&ascii_line), col, 4)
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

#[derive(Clone, Debug)]
enum BenchEdit {
    Insert { pos: usize },
    Delete { pos: usize },
}

impl Edit for BenchEdit {
    fn invert(&self) -> Self {
        match *self {
            BenchEdit::Insert { pos } => BenchEdit::Delete { pos },
            BenchEdit::Delete { pos } => BenchEdit::Insert { pos },
        }
    }
}

fn undo_tree_with_typing_burst(edits: usize) -> UndoTree<BenchEdit, usize> {
    let mut tree = UndoTree::new(0usize);
    for i in 0..edits {
        tree.record(
            BenchEdit::Insert { pos: i },
            i,
            i + 1,
            (i as u64) * 10,
            RecordOptions::typing(),
        )
        .unwrap();
    }
    tree.flush_pending();
    tree
}

fn undo_tree_chain(nodes: usize, config: UndoConfig) -> UndoTree<BenchEdit, usize> {
    let mut tree = UndoTree::with_config(0usize, config);
    for i in 0..nodes {
        tree.record(
            BenchEdit::Insert { pos: i },
            i,
            i + 1,
            (i as u64) * 1000,
            RecordOptions::standalone(),
        )
        .unwrap();
    }
    tree
}

fn undo_benches(c: &mut Criterion) {
    c.bench_function("editor/undo_record_typing_100", |b| {
        b.iter_batched(
            || UndoTree::<BenchEdit, usize>::new(0),
            |mut tree| {
                for i in 0..100usize {
                    tree.record(
                        BenchEdit::Insert { pos: i },
                        i,
                        i + 1,
                        (i as u64) * 10,
                        RecordOptions::typing(),
                    )
                    .unwrap();
                }
                tree.flush_pending();
                black_box(tree.current_node())
            },
            BatchSize::SmallInput,
        )
    });
    c.bench_function("editor/undo_record_standalone_100", |b| {
        b.iter_batched(
            || UndoTree::<BenchEdit, usize>::new(0),
            |mut tree| {
                for i in 0..100usize {
                    tree.record(
                        BenchEdit::Insert { pos: i },
                        i,
                        i + 1,
                        (i as u64) * 1000,
                        RecordOptions::standalone(),
                    )
                    .unwrap();
                }
                black_box(tree.current_node())
            },
            BatchSize::SmallInput,
        )
    });
    c.bench_function("editor/undo_undo_redo_burst_100", |b| {
        b.iter_batched(
            || undo_tree_with_typing_burst(100),
            |mut tree| {
                let undo = tree.undo().unwrap();
                black_box(undo.edits.len());
                let redo = tree.redo().unwrap();
                black_box(redo.edits.len())
            },
            BatchSize::SmallInput,
        )
    });
    c.bench_function("editor/undo_jump_to_root_100_nodes", |b| {
        b.iter_batched(
            || undo_tree_chain(100, UndoConfig::default()),
            |mut tree| {
                let step = tree.jump_to(0).unwrap();
                black_box(step.edits.len())
            },
            BatchSize::SmallInput,
        )
    });
    c.bench_function("editor/undo_record_with_pruning_200", |b| {
        b.iter_batched(
            || UndoTree::<BenchEdit, usize>::with_config(0, UndoConfig::new(64, 1024, 300)),
            |mut tree| {
                for i in 0..200usize {
                    tree.record(
                        BenchEdit::Insert { pos: i },
                        i,
                        i + 1,
                        (i as u64) * 1000,
                        RecordOptions::standalone(),
                    )
                    .unwrap();
                }
                black_box(tree.transaction_count())
            },
            BatchSize::SmallInput,
        )
    });
}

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

fn project_benches(c: &mut Criterion) {
    // Generated once, outside the timed loops: 100 top-level dirs x
    // 10 subdirs x 100 files = 100_000 files (101_100 entries with
    // directories and the root).
    let root = generated_tree_root("scan-100k");
    let total = generate_file_tree(&root, 100, 10, 100);
    assert_eq!(total, 100_000);
    let options = ScanOptions {
        respect_global_gitignore: false,
        respect_parent_ignores: false,
        ..ScanOptions::default()
    };

    let mut group = c.benchmark_group("project");
    group.bench_function("scan_100k_files", |b| {
        b.iter(|| FileTree::scan(black_box(&root), &options).unwrap())
    });

    let mut tree = FileTree::scan(&root, &options).unwrap();
    group.bench_function("rescan_one_dir_100_files", |b| {
        b.iter(|| {
            tree.rescan_dir(black_box(Path::new("dir_000/sub_000")), &options)
                .unwrap()
        })
    });
    group.finish();

    remove_generated_tree(&root);
}

fn theme_benches(c: &mut Criterion) {
    let night = Theme::kestrel_night();
    let scopes = [
        "keyword.control",
        "entity.name.type",
        "entity.name.function",
        "string.quoted.double",
        "constant.numeric.decimal",
        "constant.language",
        "entity.name.constant.macro",
        "variable.parameter",
        "property.access",
        "comment.line.double-slash",
        "storage.type.rust",
        "markup.heading.markdown",
    ];
    // Highlight path: resolve a screenful of representative scopes.
    c.bench_function("theme/style_for_1k_scopes", |b| {
        b.iter(|| {
            let mut bold = 0;
            for scope in scopes.iter().cycle().take(1_000) {
                let style = night.style_for(black_box(scope));
                bold += u32::from(style.bold);
            }
            black_box(bold)
        })
    });
    c.bench_function("theme/load_kestrel_night_json", |b| {
        b.iter(|| Theme::from_json_str(black_box(kestrel_theme::KESTREL_NIGHT_JSON)).unwrap())
    });
    c.bench_function("theme/contrast_audit_high_contrast", |b| {
        let hc = Theme::kestrel_night_high_contrast();
        b.iter(|| black_box(hc.contrast_violations(MIN_CONTRAST_AA).len()))
    });
}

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

fn syntax_benches(c: &mut Criterion) {
    let source = sample_rust(10_000);
    let registry = LanguageRegistry::builtin();
    let definition = registry.get(Language::Rust).unwrap();
    let highlighter = definition.highlighter().unwrap();

    c.bench_function("syntax/parse_10k_lines", |b| {
        b.iter_batched(
            || Parser::new(*definition).unwrap(),
            |mut parser| parser.parse(black_box(source.as_bytes()), None).unwrap(),
            BatchSize::SmallInput,
        )
    });

    c.bench_function("syntax/parse_highlight_10k_lines", |b| {
        b.iter_batched(
            || Parser::new(*definition).unwrap(),
            |mut parser| {
                let tree = parser.parse(black_box(source.as_bytes()), None).unwrap();
                highlighter.highlight_all(&tree, source.as_bytes())
            },
            BatchSize::SmallInput,
        )
    });

    // Viewport-limited highlighting: parse once, highlight ~50 lines.
    let mut parser = Parser::new(*definition).unwrap();
    let tree = parser.parse(source.as_bytes(), None).unwrap();
    let viewport_end = source
        .match_indices('\n')
        .nth(49)
        .map(|(index, _)| index + 1)
        .unwrap_or(source.len());
    c.bench_function("syntax/highlight_viewport_50_lines", |b| {
        b.iter(|| {
            highlighter.highlight(
                &tree,
                black_box(source.as_bytes()),
                black_box(0..viewport_end),
            )
        })
    });

    // Incremental reparse + viewport rehighlight after a one-char edit
    // in a 10k-line file (issue #35 budget: < 1 ms). Setup parses the
    // file once, prepares the edited source snapshot, and per iteration
    // clones the session (refcount-cheap: tree and source are shared,
    // only the small highlight cache copies), applies the edit, runs
    // the background-shaped job, and commits. The timed section is
    // apply_edit + run (incremental reparse + ~800-byte viewport
    // highlight) + commit.
    {
        let mut session = IncrementalSession::new(*definition).unwrap();
        let mut setup_parser = Parser::new(*definition).unwrap();
        let source_arc: std::sync::Arc<[u8]> = std::sync::Arc::from(source.as_bytes());
        session
            .parse_initial(&mut setup_parser, std::sync::Arc::clone(&source_arc), 0)
            .unwrap();
        // Replace the 'C' of a mid-file type name with 'x': syntax stays
        // valid, so the old tree is error-free and the incremental path
        // (not the #128 full-parse fallback) is measured.
        let edit_at = source.find("Counter1000").unwrap();
        let edit = ByteEdit::new(edit_at..edit_at + 1, b"x".to_vec());
        let new_source: std::sync::Arc<[u8]> =
            std::sync::Arc::from(edit.apply_to(source.as_bytes()).as_slice());
        let viewport = edit_at.saturating_sub(400)..(edit_at + 400).min(source.len());
        let token = kestrel_syntax::CancellationToken::new();
        c.bench_function("syntax/incremental_edit_10k_lines", |b| {
            b.iter_batched(
                || {
                    let parser = Parser::new(*definition).unwrap();
                    let mut session = session.clone();
                    let job = session.apply_edit(
                        edit.clone(),
                        std::sync::Arc::clone(&new_source),
                        1,
                        Some(viewport.clone()),
                    );
                    (session, parser, job)
                },
                |(mut session, mut parser, job)| {
                    let result = job.run(&mut parser, &highlighter, &token).unwrap();
                    session.commit(result);
                    black_box(session.committed_version())
                },
                BatchSize::SmallInput,
            )
        });
    }
}

fn lsp_benches(c: &mut Criterion) {
    // ~1 KiB completion-shaped payload, the common hot frame size.
    let body = format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":42,\"result\":{{\"items\":[{}]}}}}",
        (0..40)
            .map(|i| format!("{{\"label\":\"symbol_{i}\",\"kind\":6}}"))
            .collect::<Vec<_>>()
            .join(",")
    );
    let framed = encode_message(&body);
    let framed8: Vec<u8> = framed
        .iter()
        .copied()
        .cycle()
        .take(framed.len() * 8)
        .collect();

    c.bench_function("lsp/encode_1kb", |b| {
        b.iter(|| encode_message(black_box(&body)))
    });
    c.bench_function("lsp/decode_1kb", |b| {
        b.iter(|| kestrel_lsp::decode_message(black_box(&framed)))
    });
    c.bench_function("lsp/decode_stream_8_frames", |b| {
        b.iter(|| {
            let mut dec = FrameDecoder::new();
            dec.feed(black_box(&framed8)).unwrap_or_default().len()
        })
    });

    // Completion local re-filter (issue #38): 5,000 server items, query
    // matches every one (worst case for scoring + sorting), top 100
    // kept. The acceptance budget is < 2 ms per keystroke.
    let items: Vec<CompletionItem> = (0..5_000)
        .map(|i| CompletionItem {
            label: format!("symbol_{i}"),
            ..Default::default()
        })
        .collect();
    let session = CompletionSession::from_items(TriggerPolicy::default(), items, false);
    c.bench_function("lsp/completion_refilter_5k", |b| {
        b.iter(|| session.refilter(black_box("symb"), black_box(100)).len())
    });

    // Snippet expansion on a realistic function-signature snippet.
    let snippet = "fn ${1:name}(${2:args: ${3:&self}}) -> ${4:void} { $0 }";
    c.bench_function("lsp/snippet_expand", |b| {
        b.iter(|| expand_snippet(black_box(snippet)).text.len())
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
    // Search on the 100k-line text (~3.8 MB, issue #408): the needle
    // `value_99999` occurs once, on the last line, so forward and
    // incsearch scans traverse the whole document; backward search
    // from the end must also scan every match. Before #408 each call
    // rebuilt a Vec<char> + byte-offset index over the whole text
    // (~9-15 ms on this VM at 3.3 MB).
    let text_chars = text.chars().count();
    {
        let mut fwd = SearchState::new(VimSearchOptions::default());
        fwd.set_pattern("value_99999", SearchDirection::Forward)
            .unwrap();
        c.bench_function("vim/search_next_near_end_100k_lines", |b| {
            b.iter(|| black_box(fwd.next(black_box(&text), 0, 1)))
        });
        let mut back = SearchState::new(VimSearchOptions::default());
        back.set_pattern("value_99999", SearchDirection::Backward)
            .unwrap();
        c.bench_function("vim/search_prev_near_end_100k_lines", |b| {
            b.iter(|| black_box(back.next(black_box(&text), text_chars, 1)))
        });
        let inc = SearchState::new(VimSearchOptions::default());
        c.bench_function("vim/incsearch_near_end_100k_lines", |b| {
            b.iter(|| {
                black_box(inc.incsearch_match(
                    black_box(&text),
                    0,
                    "value_99999",
                    SearchDirection::Forward,
                ))
            })
        });
    }
    c.bench_function("vim/word_at_100k_lines", |b| {
        b.iter(|| black_box(word_at(black_box(&text), text_chars / 2)))
    });
    // Operator/visual layers (issue #52) on short, realistic lines.
    let small = "hello world\nfoo bar baz\nthe quick brown fox\njumps over\n".repeat(4);
    c.bench_function("vim/operator_delete_word", |b| {
        b.iter(|| {
            let mut op_ctx = MotionContext::default();
            apply_operator_motion(
                black_box(&small),
                0,
                Operator::Delete,
                spec(Motion::WordForward, 0),
                &mut op_ctx,
                4,
            )
        })
    });
    c.bench_function("vim/keystroke_to_edit", |b| {
        // One Normal-mode keystroke-to-edit through the full replay
        // engine (issue #52/#96 hot path): fresh state, feed "dw".
        b.iter(|| {
            let mut s = VimState::new(black_box(&small));
            s.feed("dw").len()
        })
    });
    c.bench_function("vim/visual_block_delete", |b| {
        b.iter(|| {
            let state = VisualState::new(VisualKind::Block, 0);
            let sel = state.selection(black_box(&small), 30);
            apply_visual_operator(&small, &sel, Operator::Delete, 4)
        })
    });
}

fn commands_benches(c: &mut Criterion) {
    use kestrel_commands::{Binding, Context, Dispatcher, KeySequence, Keymap, Keystroke};
    // A realistic keymap: 256 single-stroke bindings plus a chord.
    let mut keymap = Keymap::new();
    for i in 0..256 {
        keymap.bind(Binding::new(
            KeySequence::parse(&format!("cmd-f{i}")).unwrap(),
            format!("bench.cmd{i}"),
        ));
    }
    keymap.bind(Binding::new(
        KeySequence::parse("cmd-k cmd-s").unwrap(),
        "bench.chord",
    ));
    let ctx = Context::with("editor");
    let bound = Keystroke::parse("cmd-f42").unwrap();
    let first = Keystroke::parse("cmd-k").unwrap();
    let second = Keystroke::parse("cmd-s").unwrap();

    let mut dispatcher = Dispatcher::new(&keymap);
    c.bench_function("commands/dispatch_bound", |b| {
        b.iter(|| {
            let out = dispatcher.dispatch(black_box(&bound), black_box(&ctx));
            black_box(out);
        })
    });

    let mut second_turn = false;
    c.bench_function("commands/dispatch_chord", |b| {
        b.iter(|| {
            let stroke = if second_turn {
                black_box(&second)
            } else {
                black_box(&first)
            };
            second_turn = !second_turn;
            let out = dispatcher.dispatch(stroke, black_box(&ctx));
            black_box(out);
        })
    });

    c.bench_function("commands/parse_sequence", |b| {
        b.iter(|| black_box(KeySequence::parse(black_box("cmd-k cmd-s"))))
    });

    // Palette query over the shipped registry (issue #53): one
    // keystroke of palette typing re-ranks ~28 commands × 4 fields.
    use kestrel_commands::{CommandId, CommandPalette, CommandRegistry, PaletteConfig};
    let registry = CommandRegistry::with_defaults();
    let mut palette = CommandPalette::from_registry(&registry, PaletteConfig::default());
    palette.record_use_at(&CommandId::new("tasks.run"), 1_000_000);
    palette.record_use_at(&CommandId::new("workbench.toggleTerminal"), 1_000_500);
    c.bench_function("commands/palette_query", |b| {
        b.iter(|| {
            black_box(palette.query_at(black_box("toggle"), black_box(10), black_box(1_000_000)))
        })
    });
}

fn capi_benches(c: &mut Criterion) {
    let text = sample_text(100_000);
    let whole = CString::new(text.clone()).unwrap();
    let one = CString::new("x").unwrap();

    // One handle per bench closure; the setup insert is outside the timing.
    let buf = kestrel_buffer_new();
    assert!(!buf.is_null());
    assert_eq!(
        unsafe { kestrel_buffer_insert(buf, 0, whole.as_ptr()) },
        KestrelStatus::Ok
    );
    let mid = unsafe { kestrel_buffer_len_chars(buf) } / 2;

    c.bench_function("capi/insert_1char_100k_lines", |b| {
        b.iter(|| {
            assert_eq!(
                unsafe { kestrel_buffer_insert(black_box(buf), black_box(mid), one.as_ptr()) },
                KestrelStatus::Ok
            )
        });
    });
    c.bench_function("capi/len_chars_100k_lines", |b| {
        b.iter(|| black_box(unsafe { kestrel_buffer_len_chars(black_box(buf)) }));
    });
    c.bench_function("capi/text_out_100k_lines", |b| {
        b.iter(|| {
            let mut out = KestrelString::EMPTY;
            assert_eq!(
                unsafe { kestrel_buffer_text(black_box(buf), &mut out) },
                KestrelStatus::Ok
            );
            let len = black_box(out.len);
            assert_eq!(unsafe { kestrel_string_free(&out) }, KestrelStatus::Ok);
            len
        });
    });

    assert_eq!(unsafe { kestrel_buffer_free(buf) }, KestrelStatus::Ok);
}

fn tasks_benches(c: &mut Criterion) {
    // A hand-grown project tasks file: 50 tasks carrying $FILE/$ROOT/$LINE
    // variables, like a real .kestrel/tasks.json.
    let groups = [TaskGroup::Build, TaskGroup::Run, TaskGroup::Test];
    let tasks: Vec<TaskSpec> = (0..50)
        .map(|i| {
            let mut t = TaskSpec::new(format!("Task {i}"), "cargo");
            t.args = vec![
                "build".to_string(),
                "--file=$FILE".to_string(),
                "${ROOT}/out:$LINE".to_string(),
            ];
            t.cwd = Some("$ROOT".to_string());
            t.env.insert("TARGET".to_string(), "$FILE".to_string());
            t.group = Some(groups[i % groups.len()]);
            t
        })
        .collect();
    let file = TasksFile::new(tasks);
    let json = file.to_json();
    let ctx = TaskContext::new("/workspaces/demo")
        .with_file("src/main.rs")
        .with_line(128);

    c.bench_function("tasks/parse_50_tasks", |b| {
        b.iter(|| parse_tasks_file(black_box(&json)))
    });
    c.bench_function("tasks/expand_50_tasks", |b| {
        b.iter(|| {
            file.tasks.iter().for_each(|t| {
                black_box(t.expand(&ctx));
            });
        })
    });

    // Detection over a large directory listing, markers buried at the end.
    let mut paths: Vec<PathBuf> = (0..10_000)
        .map(|i| PathBuf::from(format!("src/module_{i}/file_{i}.rs")))
        .collect();
    paths.push(PathBuf::from("Cargo.toml"));
    paths.push(PathBuf::from("package.json"));
    c.bench_function("tasks/detect_10k_paths", |b| {
        b.iter(|| black_box(detect_kinds(paths.iter().map(PathBuf::as_path))))
    });
}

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

fn build_10k_repo() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("kestrel-bench-status-10k-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let git = |args: &[&str]| {
        let status = Command::new("git")
            .args(args)
            .current_dir(&dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .expect("bench fixture requires the git CLI");
        assert!(status.success(), "git {args:?} failed in bench setup");
    };

    git(&["init", "-q", "-b", "main"]);
    git(&["config", "user.email", "kestrel-bench@example.com"]);
    git(&["config", "user.name", "Kestrel Bench"]);
    git(&["config", "commit.gpgsign", "false"]);
    for i in 0..10_000 {
        let sub = dir.join(format!("dir_{}", i / 100));
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join(format!("file_{i}.txt")), format!("content {i}\n")).unwrap();
    }
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", "bench seed"]);
    dir
}

fn git_benches(c: &mut Criterion) {
    let dir = build_10k_repo();
    let repo = Repository::open(&dir).expect("open 10k-file bench repo");
    c.bench_function("git/status_10k_files", |b| {
        b.iter(|| black_box(repo.status().unwrap().len()));
    });

    // Live gutter after one edit in a 50k-line buffer (issue #47):
    // base loaded once, each iteration applies a single-line edit
    // (alternating) through the incremental rediff path.
    let mut base = String::with_capacity(50_000 * 12);
    for i in 0..50_000 {
        base.push_str(&format!("line {i}\n"));
    }
    let edited = base.replacen("line 25000\n", "line 25000 EDITED\n", 1);
    let mut edited_version = 1u64;
    let mut gutter =
        kestrel_git::BufferGutter::new("big.txt", kestrel_git::BaseSource::Index, &base)
            .with_debounce(std::time::Duration::ZERO);
    gutter.update_immediate(&edited, edited_version);
    c.bench_function("git/gutter_rediff_50k_lines_1_edit", |b| {
        b.iter(|| {
            edited_version += 1;
            let text = if edited_version & 1 == 0 {
                &base
            } else {
                &edited
            };
            gutter.update_immediate(black_box(text), edited_version);
            black_box(gutter.hunks().len())
        });
    });
}

criterion_group!(
    benches,
    buffer_benches,
    load_benches,
    index_benches,
    search_benches,
    anchor_benches,
    text_benches,
    layout_benches,
    editor_benches,
    undo_benches,
    render_benches,
    project_benches,
    theme_benches,
    settings_benches,
    project_search_benches,
    syntax_benches,
    lsp_benches,
    vim_benches,
    commands_benches,
    capi_benches,
    tasks_benches,
    terminal_benches,
    git_benches
);
criterion_main!(benches);
