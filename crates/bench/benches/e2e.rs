//! End-to-end keystroke-to-frame benches through the C API the iPad
//! app uses (issue #317): key feed → (Vim bridge) → buffer edit →
//! layout → KDL1 display list, on a 10k-line Java file with the
//! cursor mid-document and a 60-row viewport.
//!
//! Each iteration performs exactly what the shell does per keystroke:
//! feed one key, call `kestrel_frame`, release the blob with
//! `kestrel_string_free`, and drain the event queue until `NoEvent`.
//! The thread bar is keystroke-to-frame < 4 ms; budgets live in
//! `crates/bench/budgets.toml` (`frame_path = true`).
//!
//! The `editor_highlight_frame` leg goes through the `Editor` API
//! directly, measuring the foreground install + paint cost with
//! precomputed viewport spans reinstalled per iteration. The
//! `capi_highlight_*_5mb` legs (issues #407/#411) measure the real
//! C-API path at AoC scale: install + first frame pays the one
//! full parse; a highlighted keystroke pays only frame-path work
//! (its incremental reparse runs on a background job).

use criterion::{black_box, criterion_group, criterion_main, BatchSize, Criterion};
use kestrel_bench::sample_java;
use kestrel_capi::editor::{
    kestrel_editor_close, kestrel_editor_handle_command, kestrel_editor_insert_text,
    kestrel_editor_next_event, kestrel_editor_open, kestrel_editor_set_language,
    kestrel_editor_set_selection_utf16, kestrel_editor_set_vim_enabled, kestrel_editor_vim_feed,
    kestrel_editor_vim_feed_at, kestrel_frame, KestrelCommand, KestrelEvent,
};
use kestrel_capi::{kestrel_string_free, KestrelStatus, KestrelString};
use kestrel_editor::{Editor, EditorCommand, Selection, SelectionSet, Viewport};
use std::cell::Cell;
use std::ffi::CString;

const LINES: usize = 10_000;
const MID_LINE: usize = 5_000;
const VIEWPORT_ROWS: usize = 60;
const VIEWPORT_WIDTH: f32 = 900.0;

/// Char offset of `col` on `line` in `text` (the Java fixture is pure
/// ASCII, so char offset == UTF-16 offset == byte offset).
fn offset_of_line_col(text: &str, line: usize, col: usize) -> usize {
    let mut offset = 0usize;
    for (idx, piece) in text.split_inclusive('\n').enumerate() {
        if idx == line {
            return offset + col;
        }
        offset += piece.len();
    }
    offset
}

fn first_row() -> usize {
    MID_LINE.saturating_sub(VIEWPORT_ROWS / 2)
}

/// Drains the editor event queue the way the shell does once per
/// frame: pop until `NoEvent`, releasing each event's strings.
/// Returns the number of events drained.
unsafe fn drain_events(ed: *mut kestrel_capi::editor::KestrelEditor) -> usize {
    let mut count = 0usize;
    loop {
        let mut ev: KestrelEvent = unsafe { std::mem::zeroed() };
        match unsafe { kestrel_editor_next_event(ed, &mut ev) } {
            KestrelStatus::Ok => {
                assert_eq!(
                    unsafe { kestrel_string_free(&ev.message) },
                    KestrelStatus::Ok
                );
                assert_eq!(unsafe { kestrel_string_free(&ev.path) }, KestrelStatus::Ok);
                count += 1;
            }
            KestrelStatus::NoEvent => break,
            other => panic!("unexpected event status {other:?}"),
        }
    }
    count
}

/// One shell display pass: encode the mid-document viewport, count
/// the bytes, release the blob, drain events.
unsafe fn frame_and_drain(ed: *mut kestrel_capi::editor::KestrelEditor) -> usize {
    let mut blob = KestrelString::EMPTY;
    assert_eq!(
        unsafe { kestrel_frame(ed, first_row(), VIEWPORT_ROWS, VIEWPORT_WIDTH, &mut blob) },
        KestrelStatus::Ok
    );
    let len = blob.len;
    assert_eq!(unsafe { kestrel_string_free(&blob) }, KestrelStatus::Ok);
    len + unsafe { drain_events(ed) }
}

/// Opens a C-API editor over the Java fixture with the cursor after
/// the indent on the mid-document line; optionally enables Vim
/// (bridge seeds from the placed cursor).
fn open_editor(text: &str, vim: bool) -> *mut kestrel_capi::editor::KestrelEditor {
    let c_text = CString::new(text).expect("fixture has no NUL");
    let ed = unsafe { kestrel_editor_open(c_text.as_ptr()) };
    assert!(!ed.is_null(), "editor opens");
    let at = offset_of_line_col(text, MID_LINE, 4);
    assert_eq!(
        unsafe { kestrel_editor_set_selection_utf16(ed, at, at) },
        KestrelStatus::Ok
    );
    if vim {
        assert_eq!(
            unsafe { kestrel_editor_set_vim_enabled(ed, 1) },
            KestrelStatus::Ok
        );
    }
    // Warm the layout cache and drain the setup events.
    let warmed = unsafe { frame_and_drain(ed) };
    assert!(warmed > 24, "warm frame blob is non-trivial: {warmed}");
    ed
}

fn e2e_benches(c: &mut Criterion) {
    let text = sample_java(LINES);

    // Plain typing path: one typed char through the C API, then frame.
    // Setup undoes the previous iteration's keystroke (untimed) so the
    // document is byte-identical every iteration.
    let ed = open_editor(&text, false);
    let one = CString::new("x").unwrap();
    c.bench_function("e2e/capi_type_to_frame_java10k", |b| {
        b.iter_batched(
            || {
                assert_eq!(
                    unsafe {
                        kestrel_editor_handle_command(
                            ed,
                            KestrelCommand::Undo.as_i32(),
                            std::ptr::null(),
                        )
                    },
                    KestrelStatus::Ok
                );
                unsafe { drain_events(ed) };
            },
            |_| {
                assert_eq!(
                    unsafe { kestrel_editor_insert_text(ed, one.as_ptr()) },
                    KestrelStatus::Ok
                );
                black_box(unsafe { frame_and_drain(ed) })
            },
            BatchSize::SmallInput,
        )
    });
    assert_eq!(unsafe { kestrel_editor_close(ed) }, KestrelStatus::Ok);

    // Vim insert-mode typing, fed key by key through the bridge:
    // alternate an inserted 'x' with an insert-mode <BS> so the
    // document is stable across iterations with no external undo
    // (which would force a bridge reseed between feeds).
    let ed = open_editor(&text, true);
    let enter_insert = CString::new("i").unwrap();
    assert_eq!(
        unsafe { kestrel_editor_vim_feed(ed, enter_insert.as_ptr()) },
        KestrelStatus::Ok
    );
    let x_key = CString::new("x").unwrap();
    let bs_key = CString::new("<BS>").unwrap();
    // Sanity: <BS> in insert mode really deletes the typed char.
    assert_eq!(
        unsafe { kestrel_editor_vim_feed(ed, x_key.as_ptr()) },
        KestrelStatus::Ok
    );
    assert_eq!(
        unsafe { kestrel_editor_vim_feed(ed, bs_key.as_ptr()) },
        KestrelStatus::Ok
    );
    unsafe { drain_events(ed) };
    let insert_next = Cell::new(true);
    c.bench_function("e2e/capi_vim_insert_to_frame_java10k", |b| {
        b.iter(|| {
            let key = if insert_next.get() { &x_key } else { &bs_key };
            insert_next.set(!insert_next.get());
            assert_eq!(
                unsafe { kestrel_editor_vim_feed(ed, key.as_ptr()) },
                KestrelStatus::Ok
            );
            black_box(unsafe { frame_and_drain(ed) })
        })
    });
    assert_eq!(unsafe { kestrel_editor_close(ed) }, KestrelStatus::Ok);

    // Vim normal-mode edit: alternate `dw` with `u` (Vim undo), so
    // each iteration is one real bridge feed plus a frame.
    let ed = open_editor(&text, true);
    let dw_key = CString::new("dw").unwrap();
    let undo_key = CString::new("u").unwrap();
    let do_dw = Cell::new(true);
    c.bench_function("e2e/capi_vim_dw_to_frame_java10k", |b| {
        b.iter(|| {
            let key = if do_dw.get() { &dw_key } else { &undo_key };
            do_dw.set(!do_dw.get());
            assert_eq!(
                unsafe { kestrel_editor_vim_feed(ed, key.as_ptr()) },
                KestrelStatus::Ok
            );
            black_box(unsafe { frame_and_drain(ed) })
        })
    });
    assert_eq!(unsafe { kestrel_editor_close(ed) }, KestrelStatus::Ok);

    // Vim search on a ~5 MB file (issue #408): alternate `gg` with
    // `/compute_<last><CR>` (the needle sits on the last line), so
    // each iteration is one real search feed (incl. incsearch while
    // the pattern is typed) plus a frame. Before #408 the search
    // feed cost ~150 ms at 3.3 MB on a cloud VM (whole-text char
    // index rebuilt per incsearch keystroke and per search).
    {
        let text5 = sample_java(160_000);
        assert!(text5.contains("compute_31999"), "fixture has last needle");
        let ed = open_editor(&text5, true);
        let home_key = CString::new("gg").unwrap();
        let search_key = CString::new("/compute_31999<CR>").unwrap();
        let do_home = Cell::new(true);
        c.bench_function("e2e/capi_vim_search_5mb", |b| {
            b.iter(|| {
                let key = if do_home.get() {
                    &home_key
                } else {
                    &search_key
                };
                do_home.set(!do_home.get());
                assert_eq!(
                    unsafe { kestrel_editor_vim_feed(ed, key.as_ptr()) },
                    KestrelStatus::Ok
                );
                black_box(unsafe { frame_and_drain(ed) })
            })
        });
        assert_eq!(unsafe { kestrel_editor_close(ed) }, KestrelStatus::Ok);
    }

    // Vim motion-only feeds on a ~5 MB file (issue #410): alternate
    // `G`/`gg` so every feed is a pure motion that cannot change
    // text. Before the fix each feed copied the whole document in
    // the bridge (`editor.buffer().text()`), and the `_at` variant
    // copied it twice more in the C API — ~1–2 ms per motion feed
    // at 3.3 MB, scaling linearly with file size.
    {
        let text5 = sample_java(160_000);
        let ed = open_editor(&text5, true);
        let g_key = CString::new("G").unwrap();
        let gg_key = CString::new("gg").unwrap();
        let do_g = Cell::new(true);
        c.bench_function("e2e/capi_vim_motion_5mb", |b| {
            b.iter(|| {
                let key = if do_g.get() { &g_key } else { &gg_key };
                do_g.set(!do_g.get());
                assert_eq!(
                    unsafe { kestrel_editor_vim_feed(ed, key.as_ptr()) },
                    KestrelStatus::Ok
                );
                black_box(unsafe { frame_and_drain(ed) })
            })
        });
        assert_eq!(unsafe { kestrel_editor_close(ed) }, KestrelStatus::Ok);

        // Same motions through `kestrel_editor_vim_feed_at` (the
        // timeoutlen-aware entry point the shell uses for mapped
        // keys): must be at parity with `feed`, not ~2x it.
        let ed = open_editor(&text5, true);
        let do_g = Cell::new(true);
        let now_ms = Cell::new(0u64);
        c.bench_function("e2e/capi_vim_motion_at_5mb", |b| {
            b.iter(|| {
                let key = if do_g.get() { &g_key } else { &gg_key };
                do_g.set(!do_g.get());
                now_ms.set(now_ms.get() + 50);
                assert_eq!(
                    unsafe { kestrel_editor_vim_feed_at(ed, key.as_ptr(), now_ms.get()) },
                    KestrelStatus::Ok
                );
                black_box(unsafe { frame_and_drain(ed) })
            })
        });
        assert_eq!(unsafe { kestrel_editor_close(ed) }, KestrelStatus::Ok);
    }

    // Plain movement keystroke (arrow keys with Vim off): alternate
    // MoveLeft/MoveRight through the C API, then frame. No edits
    // between moves — the held-arrow-key pattern.
    let ed = open_editor(&text, false);
    let do_left = Cell::new(true);
    c.bench_function("e2e/capi_move_to_frame_java10k", |b| {
        b.iter(|| {
            let code = if do_left.get() {
                KestrelCommand::MoveLeft.as_i32()
            } else {
                KestrelCommand::MoveRight.as_i32()
            };
            do_left.set(!do_left.get());
            assert_eq!(
                unsafe { kestrel_editor_handle_command(ed, code, std::ptr::null()) },
                KestrelStatus::Ok
            );
            black_box(unsafe { frame_and_drain(ed) })
        })
    });
    assert_eq!(unsafe { kestrel_editor_close(ed) }, KestrelStatus::Ok);

    // Auto-indented newline (Editor API; indent language has no C-API
    // setter yet): cursor at the end of the mid-document method
    // signature line (`... {`), InsertNewline asks the Java indent
    // hook for the new line's indentation, then frame. Fresh editor
    // per iteration (setup untimed): cycling undo on one editor
    // grows the undo tree per iteration and swamps the measurement.
    {
        let line_end = offset_of_line_col(&text, MID_LINE, 0)
            + text[offset_of_line_col(&text, MID_LINE, 0)..]
                .find('\n')
                .unwrap();
        let viewport = Viewport::new(first_row(), VIEWPORT_ROWS, VIEWPORT_WIDTH);
        let mut blob: Vec<u8> = Vec::new();
        {
            // Warm the layout-cache code path once (the per-iteration
            // editors are fresh, so this only warms allocator state).
            let mut warm = Editor::from_text(&text);
            let _ = warm.encode_frame(&viewport, &mut blob);
            blob.clear();
        }
        c.bench_function("e2e/editor_newline_indent_java10k", |b| {
            b.iter_batched(
                || {
                    let mut editor = Editor::from_text(&text);
                    editor.set_indent_language(Some(kestrel_syntax::Language::Java));
                    let mut set = SelectionSet::default();
                    set.add(Selection::cursor(line_end));
                    editor
                        .handle(EditorCommand::SetSelections(set))
                        .expect("cursor in bounds");
                    editor
                },
                |mut editor| {
                    editor
                        .handle(EditorCommand::InsertNewline)
                        .expect("insert newline");
                    editor
                        .encode_frame(black_box(&viewport), &mut blob)
                        .expect("frame encodes");
                    black_box(blob.len())
                },
                BatchSize::SmallInput,
            )
        });
    }

    // Highlight leg (Editor API; no C-API install export yet): one
    // typed char, reinstall the viewport's Java syntax spans, encode
    // the frame. Spans are computed once, untimed, from a full
    // tree-sitter parse; per iteration they are stale by at most the
    // one inserted char, as after any real keystroke.
    let registry = kestrel_syntax::LanguageRegistry::builtin();
    let definition = registry.get(kestrel_syntax::Language::Java).unwrap();
    let highlighter = definition.highlighter().unwrap();
    let mut parser = kestrel_syntax::Parser::new(*definition).unwrap();
    let tree = parser.parse(text.as_bytes(), None).unwrap();
    let all_spans = highlighter.highlight_all(&tree, text.as_bytes());
    let vp_start_byte = offset_of_line_col(&text, first_row(), 0);
    let vp_end_byte = offset_of_line_col(&text, (first_row() + VIEWPORT_ROWS).min(LINES - 1), 0);
    let viewport_spans: Vec<_> = all_spans
        .iter()
        .filter(|s| s.end_byte > vp_start_byte && s.start_byte < vp_end_byte)
        .cloned()
        .collect();
    assert!(!viewport_spans.is_empty(), "viewport has syntax spans");

    let theme = kestrel_theme::Theme::kestrel_night();
    let mut editor = Editor::from_text(&text);
    let mut set = SelectionSet::default();
    set.add(Selection::cursor(offset_of_line_col(&text, MID_LINE, 4)));
    editor
        .handle(EditorCommand::SetSelections(set))
        .expect("cursor in bounds");
    let viewport = Viewport::new(first_row(), VIEWPORT_ROWS, VIEWPORT_WIDTH);
    let mut blob: Vec<u8> = Vec::new();
    editor.set_syntax_highlights(&viewport_spans, &theme);
    editor
        .encode_frame(&viewport, &mut blob)
        .expect("warm frame");
    let editor = std::cell::RefCell::new(editor);
    c.bench_function("e2e/editor_highlight_frame_java10k", |b| {
        b.iter_batched(
            || {
                let _ = editor.borrow_mut().handle(EditorCommand::Undo);
            },
            |_| {
                let mut editor = editor.borrow_mut();
                editor
                    .handle(EditorCommand::InsertText("x".to_owned()))
                    .expect("insert");
                editor.set_syntax_highlights(black_box(&viewport_spans), &theme);
                editor
                    .encode_frame(black_box(&viewport), &mut blob)
                    .expect("frame encodes");
                black_box(blob.len())
            },
            BatchSize::SmallInput,
        )
    });

    // Issue #407 legs at AoC scale: 160k Java lines ≈ 5.03 MB on a
    // file the editor opens with the cursor mid-document. Before
    // #407 the install parsed + highlighted the whole document
    // synchronously and every keystroke re-did both (measured
    // ~820 ms/keystroke at 3.3 MB on a cloud VM).
    let text5 = sample_java(160_000);
    let java = CString::new("java").unwrap();

    // Install + first highlighted frame. The timed work is the one
    // full-document parse plus a viewport-only highlight (~0.5 s on
    // a cloud VM), so sample sparingly.
    let ed = open_editor(&text5, false);
    let mut first = c.benchmark_group("e2e/capi_highlight_first_frame_5mb");
    first.sample_size(10);
    first.bench_function("install_and_frame", |b| {
        b.iter(|| {
            assert_eq!(
                unsafe { kestrel_editor_set_language(ed, java.as_ptr()) },
                KestrelStatus::Ok
            );
            black_box(unsafe { frame_and_drain(ed) })
        })
    });
    first.finish();
    assert_eq!(unsafe { kestrel_editor_close(ed) }, KestrelStatus::Ok);

    // Highlighted keystroke at steady state: one-char insert + frame
    // mid-document. Setup (untimed) undoes the previous char and
    // re-places the cursor. Since #411 the timed insert pays only
    // frame-path work (issue the incremental edit, serve the
    // invalidated cache spans) — the reparse itself runs on a
    // background job and commits on a later frame's poll. Before
    // #411 this leg measured the synchronous incremental reparse
    // (~144 ms at this fixture).
    let ed = open_editor(&text5, false);
    assert_eq!(
        unsafe { kestrel_editor_set_language(ed, java.as_ptr()) },
        KestrelStatus::Ok
    );
    let x_char = CString::new("x").unwrap();
    c.bench_function("e2e/capi_highlighted_insert_frame_5mb", |b| {
        b.iter_batched(
            || {
                assert_eq!(
                    unsafe {
                        kestrel_editor_handle_command(
                            ed,
                            KestrelCommand::Undo.as_i32(),
                            std::ptr::null(),
                        )
                    },
                    KestrelStatus::Ok
                );
                let at = offset_of_line_col(&text5, MID_LINE, 4);
                assert_eq!(
                    unsafe { kestrel_editor_set_selection_utf16(ed, at, at) },
                    KestrelStatus::Ok
                );
                unsafe { frame_and_drain(ed) };
            },
            |_| {
                assert_eq!(
                    unsafe { kestrel_editor_insert_text(ed, x_char.as_ptr()) },
                    KestrelStatus::Ok
                );
                black_box(unsafe { frame_and_drain(ed) })
            },
            BatchSize::SmallInput,
        )
    });
    assert_eq!(unsafe { kestrel_editor_close(ed) }, KestrelStatus::Ok);
}

criterion_group!(benches, e2e_benches);
criterion_main!(benches);
