//! Frame-pipeline benches (issue #54): keystroke → encoded frame for a
//! 60-row viewport in a 100k-line file. The acceptance bar is < 2 ms on
//! CI for the unwrapped keystroke path, leaving the rest of the 8 ms
//! keystroke-to-pixel budget (ARCHITECTURE.md) for Metal compositing.
//!
//! Budgets for these benches live in `crates/bench/budgets.toml`.

use criterion::{black_box, criterion_group, criterion_main, BatchSize, Criterion};
use kestrel_bench::sample_text;
use kestrel_buffer::Buffer;
use kestrel_editor::{
    Editor, EditorCommand, EditorConfig, FoldAction, Selection, SelectionSet, Viewport,
};
use kestrel_render::encode::EncodedPrimitive;
use kestrel_syntax::FoldRange;

const LINES: usize = 100_000;
const MID_LINE: usize = 50_000;
const VIEWPORT_ROWS: usize = 60;
const VIEWPORT_WIDTH: f32 = 900.0;

/// Char offset of column 4 ('l' of `let` is at 4 after the indent...
/// actually offset just after the 4-space indent) on `line` of `text`.
fn offset_of_line_col(text: &str, line: usize, col: usize) -> usize {
    let mut offset = 0usize;
    for (idx, piece) in text.split_inclusive('\n').enumerate() {
        if idx == line {
            return offset + col;
        }
        offset += piece.chars().count();
    }
    offset
}

fn editor_with_cursor(text: &str, config: EditorConfig, cursor_line: usize) -> Editor {
    let mut editor = Editor::with_config(Buffer::from_text(text), config);
    let mut set = SelectionSet::default();
    set.add(Selection::cursor(offset_of_line_col(text, cursor_line, 4)));
    editor
        .handle(EditorCommand::SetSelections(set))
        .expect("cursor in bounds");
    editor
}

/// Byte anchors for `LINES`-style ASCII sample text: one closed fold
/// every `block` lines spanning `span` lines (header visible; the `span`
/// lines after it hidden).
fn sample_fold_ranges(text: &str, block: usize, span: usize) -> Vec<FoldRange> {
    let mut line_starts = Vec::new();
    let mut offset = 0usize;
    for piece in text.split_inclusive('\n') {
        line_starts.push(offset);
        offset += piece.len();
    }
    let mut ranges = Vec::new();
    let mut start = 0usize;
    while start + span < line_starts.len() {
        ranges.push(FoldRange {
            start_byte: line_starts[start],
            end_byte: line_starts[start + span],
            start_row: start,
            end_row: start + span,
        });
        start += block;
    }
    ranges
}

/// Editor on `text` with many folds installed and closed (`foldlevel=0`),
/// cursor on `cursor_line` (a fold header, visible).
fn folded_editor_with_cursor(
    text: &str,
    config: EditorConfig,
    cursor_line: usize,
    block: usize,
    span: usize,
) -> Editor {
    let mut editor = editor_with_cursor(text, config, cursor_line);
    let ranges = sample_fold_ranges(text, block, span);
    editor.set_fold_ranges(&ranges);
    editor.set_foldlevel(0);
    editor
}

/// First logical line number shown at or after display row
/// `first_row`, read back from the gutter glyphs MonospaceShaper emits
/// (glyph id = the digit scalar), or `usize::MAX` past the end.
/// Continuation rows carry no number, so the probe window spans 8 rows
/// (sample lines wrap to at most 3); the result is monotonic in
/// `first_row`, which is what makes the search below a real binary
/// search ("contains the caret" is not monotonic and cannot be
/// searched).
fn line_at_row(editor: &mut Editor, first_row: usize, width: f32) -> usize {
    let frame = editor.frame(&Viewport::new(first_row, 8, width));
    let gutter = kestrel_editor::FrameTheme::default().gutter_foreground;
    for p in &frame.primitives {
        if let EncodedPrimitive::GlyphRun { glyphs, rgba, .. } = p {
            if *rgba == gutter && !glyphs.is_empty() {
                let digits: String = glyphs
                    .iter()
                    .filter_map(|g| char::from_u32(g.glyph_id))
                    .collect();
                if let Ok(n) = digits.parse::<usize>() {
                    return n.saturating_sub(1);
                }
            }
        }
    }
    usize::MAX
}

/// Binary-searches the first wrapped display row belonging to the
/// cursor's logical line (used to place the wrapped viewport
/// mid-file). Asserts the resulting window really contains the caret.
fn wrapped_row_of_cursor(editor: &mut Editor, width: f32) -> usize {
    // Upper bound: every line wraps to at most a handful of rows;
    // 4x the line count is generous for the ~38-column sample lines.
    let (mut lo, mut hi) = (0usize, LINES * 4);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if line_at_row(editor, mid, width) >= MID_LINE {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    let frame = editor.frame(&Viewport::new(lo, VIEWPORT_ROWS, width));
    assert!(
        frame
            .primitives
            .iter()
            .any(|p| matches!(p, EncodedPrimitive::Caret { .. })),
        "wrapped viewport at row {lo} must contain the cursor"
    );
    lo
}

fn frame_benches(c: &mut Criterion) {
    let text = sample_text(LINES);
    let viewport = Viewport::new(MID_LINE, VIEWPORT_ROWS, VIEWPORT_WIDTH);

    // Keystroke → encoded frame, warm cache, cursor mid-document.
    // Each iteration types one char at the cursor, frames the 60-line
    // viewport and encodes into a reused buffer; setup undoes the
    // previous iteration's keystroke so the line never grows.
    c.bench_function("editor/frame_keystroke_60line_100k", |b| {
        // RefCell lets the setup and routine closures share the one
        // editor (setup undo must not be timed; routine must not see
        // a growing line).
        let editor =
            std::cell::RefCell::new(editor_with_cursor(&text, EditorConfig::default(), MID_LINE));
        let mut blob: Vec<u8> = Vec::new();
        let _ = editor.borrow_mut().encode_frame(&viewport, &mut blob); // warm
        b.iter_batched(
            || {
                let _ = editor.borrow_mut().handle(EditorCommand::Undo);
            },
            |_| {
                let mut editor = editor.borrow_mut();
                editor
                    .handle(EditorCommand::InsertText("x".to_owned()))
                    .expect("insert");
                editor
                    .encode_frame(black_box(&viewport), &mut blob)
                    .expect("frame encodes");
                black_box(blob.len())
            },
            BatchSize::SmallInput,
        );
    });

    // Same keystroke path with soft wrap on (incremental wrap splice +
    // visible-segment emission only).
    c.bench_function("editor/frame_keystroke_wrapped_60line_100k", |b| {
        let width = 300.0;
        let config = EditorConfig {
            wrap_enabled: true,
            ..Default::default()
        };
        let mut editor = editor_with_cursor(&text, config, MID_LINE);
        // Build the wrap map and find the cursor's display row.
        let _ = editor.frame(&Viewport::new(0, 1, width));
        let first_row = wrapped_row_of_cursor(&mut editor, width);
        let viewport = Viewport::new(first_row, VIEWPORT_ROWS, width);
        let editor = std::cell::RefCell::new(editor);
        let mut blob: Vec<u8> = Vec::new();
        let _ = editor.borrow_mut().encode_frame(&viewport, &mut blob); // warm
        b.iter_batched(
            || {
                let _ = editor.borrow_mut().handle(EditorCommand::Undo);
            },
            |_| {
                let mut editor = editor.borrow_mut();
                editor
                    .handle(EditorCommand::InsertText("x".to_owned()))
                    .expect("insert");
                editor
                    .encode_frame(black_box(&viewport), &mut blob)
                    .expect("frame encodes");
                black_box(blob.len())
            },
            BatchSize::SmallInput,
        );
    });

    // Cold frame: fresh editor (empty layout cache) frames the
    // mid-document viewport. Setup builds the buffer + editor; only
    // the frame + encode is timed.
    c.bench_function("editor/frame_cold_60line_100k", |b| {
        b.iter_batched(
            || editor_with_cursor(&text, EditorConfig::default(), MID_LINE),
            |mut editor| {
                let frame = editor.frame(black_box(&viewport));
                black_box(
                    kestrel_render::encode::encode(&frame)
                        .expect("frame encodes")
                        .len(),
                )
            },
            BatchSize::SmallInput,
        );
    });

    // Very long lines (#409): 60 visible rows of ~38 KiB lines at a
    // 900pt viewport. Encoding must be O(viewport), not O(line
    // length): before the clip this produced a ~27 MB blob and took
    // tens of ms per frame. Warm layout cache (one untimed frame
    // first); the output buffer is reused across iterations.
    c.bench_function("editor/frame_long_lines_60row_38kib", |b| {
        let line = "x".repeat(38 * 1024);
        let text = format!("{line}\n").repeat(100);
        let mut editor = Editor::from_text(&text);
        let viewport = Viewport::new(0, VIEWPORT_ROWS, VIEWPORT_WIDTH);
        let mut blob: Vec<u8> = Vec::new();
        let _ = editor.encode_frame(&viewport, &mut blob); // warm
        b.iter(|| {
            editor
                .encode_frame(black_box(&viewport), &mut blob)
                .expect("frame encodes");
            black_box(blob.len())
        });
    });

    // Fold-closed frame benches (issue #741, slice 3): 100k lines with
    // many closed folds (one fold per 20 lines, 9 hidden lines each =
    // 45k hidden lines / 5k folds), viewport mid-file on a fold header.
    // Unwrapped warm frame + encode.
    c.bench_function("editor/frame_fold_closed_60line_100k", |b| {
        let mut editor = folded_editor_with_cursor(&text, EditorConfig::default(), MID_LINE, 20, 9);
        let first_row = editor
            .display_row_for_logical_line(MID_LINE, VIEWPORT_WIDTH)
            .expect("cursor line visible");
        let viewport = Viewport::new(first_row, VIEWPORT_ROWS, VIEWPORT_WIDTH);
        let mut blob: Vec<u8> = Vec::new();
        let _ = editor.encode_frame(&viewport, &mut blob); // warm
        b.iter(|| {
            editor
                .encode_frame(black_box(&viewport), &mut blob)
                .expect("frame encodes");
            black_box(blob.len())
        });
    });

    // Wrapped closed-fold frame + encode (wrap map over the whole
    // document, display map over visible lines only).
    c.bench_function("editor/frame_fold_closed_wrapped_60line_100k", |b| {
        let width = 300.0;
        let config = EditorConfig {
            wrap_enabled: true,
            ..Default::default()
        };
        let mut editor = folded_editor_with_cursor(&text, config, MID_LINE, 20, 9);
        let first_row = editor
            .display_row_for_logical_line(MID_LINE, width)
            .expect("cursor line visible");
        let viewport = Viewport::new(first_row, VIEWPORT_ROWS, width);
        let mut blob: Vec<u8> = Vec::new();
        let _ = editor.encode_frame(&viewport, &mut blob); // warm (builds wrap map)
        b.iter(|| {
            editor
                .encode_frame(black_box(&viewport), &mut blob)
                .expect("frame encodes");
            black_box(blob.len())
        });
    });

    // Wrapped + folded keystroke: the §6 cache-key regression guard.
    // Each iteration types one char on the header line of a visible fold,
    // frames and encodes; setup undoes it. Display-cache rebuilding is
    // O(#hidden ranges), never an O(visible-lines) wrap-prefix scan.
    c.bench_function("editor/frame_fold_keystroke_wrapped_60line_100k", |b| {
        let width = 300.0;
        let config = EditorConfig {
            wrap_enabled: true,
            ..Default::default()
        };
        let mut editor = folded_editor_with_cursor(&text, config, MID_LINE, 20, 9);
        let first_row = editor
            .display_row_for_logical_line(MID_LINE, width)
            .expect("cursor line visible");
        let viewport = Viewport::new(first_row, VIEWPORT_ROWS, width);
        let editor = std::cell::RefCell::new(editor);
        let mut blob: Vec<u8> = Vec::new();
        let _ = editor.borrow_mut().encode_frame(&viewport, &mut blob); // warm
        b.iter_batched(
            || {
                let _ = editor.borrow_mut().handle(EditorCommand::Undo);
            },
            |_| {
                let mut editor = editor.borrow_mut();
                editor
                    .handle(EditorCommand::InsertText("x".to_owned()))
                    .expect("insert");
                editor
                    .encode_frame(black_box(&viewport), &mut blob)
                    .expect("frame encodes");
                black_box(blob.len())
            },
            BatchSize::SmallInput,
        );
    });

    // Fold-closed scroll sweep: 20 consecutive unwrapped frames stepping
    // across folded headers/bodies on the 100k-line fixture.
    c.bench_function("editor/frame_fold_scroll_60line_100k", |b| {
        let mut editor = folded_editor_with_cursor(&text, EditorConfig::default(), MID_LINE, 20, 9);
        let first_row = editor
            .display_row_for_logical_line(MID_LINE, VIEWPORT_WIDTH)
            .expect("cursor line visible");
        let base = first_row.saturating_sub(10);
        let mut blob: Vec<u8> = Vec::new();
        for step in 0..20 {
            let vp = Viewport::new(base + step, VIEWPORT_ROWS, VIEWPORT_WIDTH);
            let _ = editor.encode_frame(&vp, &mut blob);
        }
        b.iter(|| {
            let mut total = 0usize;
            for step in 0..20 {
                let vp = Viewport::new(base + step, VIEWPORT_ROWS, VIEWPORT_WIDTH);
                editor
                    .encode_frame(black_box(&vp), &mut blob)
                    .expect("frame encodes");
                total += blob.len();
            }
            black_box(total)
        });
    });

    // Fold toggle state change on the 100k-line many-folds fixture
    // (applies the shared pure transition + hidden-line cache rebuild).
    c.bench_function("editor/fold_toggle_100k", |b| {
        let mut editor = folded_editor_with_cursor(&text, EditorConfig::default(), MID_LINE, 20, 9);
        b.iter(|| {
            editor.apply_fold_action(FoldAction::Toggle, MID_LINE, None);
            black_box(editor.fold_state().hidden_lines().len())
        });
    });

    // Edit remap across the many-folds fixture: insert + undo, each
    // transaction remapping fold anchors per hunk.
    c.bench_function("editor/fold_edit_remap_100k", |b| {
        let mut editor = folded_editor_with_cursor(&text, EditorConfig::default(), MID_LINE, 20, 9);
        b.iter(|| {
            editor
                .handle(EditorCommand::InsertText("x".to_owned()))
                .expect("insert");
            editor.handle(EditorCommand::Undo).expect("undo");
            black_box(editor.fold_ranges().len())
        });
    });

    // Multi-cursor edit + undo through Editor::handle: inserting at 100
    // cursors and reverting is two transaction applications total.
    c.bench_function("editor/undo_multi_cursor_100", |b| {
        let mut editor = editor_with_cursor(&text, EditorConfig::default(), MID_LINE);
        let mut set = SelectionSet::default();
        for line in (MID_LINE - 50)..(MID_LINE + 50) {
            set.add(Selection::cursor(offset_of_line_col(&text, line, 4)));
        }
        assert_eq!(set.len(), 100);
        editor
            .handle(EditorCommand::SetSelections(set))
            .expect("cursors in bounds");
        b.iter(|| {
            editor
                .handle(EditorCommand::InsertText("x".to_owned()))
                .expect("insert");
            editor.handle(EditorCommand::Undo).expect("undo");
            black_box(editor.buffer().len_chars())
        });
    });
}

criterion_group!(benches, frame_benches);
criterion_main!(benches);
