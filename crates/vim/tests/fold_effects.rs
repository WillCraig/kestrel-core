//! Issue #741 (core slice): `z…` fold commands emit a real
//! [`VimEffect::Fold`] for the shell at the cursor line, instead of
//! being consumed no-ops. Editor fold-state rendering/motion
//! folding is the follow-up half and deliberately not exercised
//! here; `zt`/`zz`/`zb` scroll behaviour is unchanged.

use kestrel_editor::FoldKey;
use kestrel_syntax::FoldRange;
use kestrel_vim::state::{FoldAction, FoldState, VimEffect, VimState};
use kestrel_vim::Mode;
use std::num::NonZeroUsize;

fn nz(n: usize) -> Option<NonZeroUsize> {
    NonZeroUsize::new(n)
}

/// Fold range covering `start_row..=end_row` (byte anchors before the
/// newline of the last row, exclusive end), matching `FoldRange`'s
/// documented shape.
fn row_range(text: &str, start_row: usize, end_row: usize) -> FoldRange {
    let mut starts = vec![0usize];
    for (i, byte) in text.bytes().enumerate() {
        if byte == b'\n' {
            starts.push(i + 1);
        }
    }
    let start_byte = starts[start_row];
    let next_start = starts.get(end_row + 1).copied().unwrap_or(text.len());
    let end_byte = if next_start > start_byte && text.as_bytes().get(next_start - 1) == Some(&b'\n')
    {
        next_start - 1
    } else {
        next_start
    };
    FoldRange {
        start_byte,
        end_byte,
        start_row,
        end_row,
    }
}

const NESTED: &str = "fn a() {\n    one();\n    two();\n}\nfn b() {\n    three();\n}";

fn nested_ranges() -> [FoldRange; 2] {
    [row_range(NESTED, 0, 3), row_range(NESTED, 1, 2)]
}

/// State with an outer fold (rows 0..=3) and an inner fold (rows
/// 1..=2), cursor on line 1 inside both.
fn nested_state(prepare: impl FnOnce(&mut FoldState)) -> VimState {
    let mut fs = FoldState::new();
    fs.install(&nested_ranges());
    prepare(&mut fs);
    let mut s = VimState::new(NESTED);
    s.set_fold_state(fs);
    s.set_cursor(13); // line 1, inside both folds
    s
}

fn close_both(fs: &mut FoldState) {
    fs.apply_action(FoldAction::Close, 1, nz(2));
}

/// Hidden line ranges as `(start, end)` pairs (keeps clippy's
/// single-range-array lint quiet and reads compactly).
fn hidden(s: &VimState) -> Vec<(usize, usize)> {
    s.fold_state()
        .hidden_lines()
        .iter()
        .map(|r| (r.start, r.end))
        .collect()
}

fn shipped(text: &str) -> VimState {
    let mut state = VimState::new(text);
    let diagnostics = state.load_shipped_ideavimrc();
    assert!(
        diagnostics.is_empty(),
        "shipped ideavimrc must load clean: {diagnostics:?}"
    );
    state
}

/// Every `z…` fold command, with the action it must emit.
const FOLD_COMMANDS: &[(&str, FoldAction)] = &[
    ("zc", FoldAction::Close),
    ("zo", FoldAction::Open),
    ("za", FoldAction::Toggle),
    ("zC", FoldAction::CloseRecursive),
    ("zO", FoldAction::OpenRecursive),
    ("zA", FoldAction::ToggleRecursive),
    ("zx", FoldAction::Update),
    ("zX", FoldAction::Reset),
    ("zm", FoldAction::FoldMore),
    ("zr", FoldAction::FoldLess),
    ("zM", FoldAction::CloseAll),
    ("zR", FoldAction::OpenAll),
    ("zv", FoldAction::OpenAtCursor),
];

#[test]
fn each_z_fold_command_emits_fold_effect_at_cursor_line() {
    let text = "fn a() {\n    x();\n}\nfn b() {\n    y();\n}";
    for &(keys, action) in FOLD_COMMANDS {
        for (line, cursor) in [(0usize, 0usize), (1, 10), (4, 30)] {
            let mut s = VimState::new(text);
            s.set_cursor(cursor);
            let fx = s.feed(keys);
            assert_eq!(
                fx,
                vec![VimEffect::Fold {
                    action,
                    line,
                    count: None,
                }],
                "{keys} on line {line} must emit its fold effect at the cursor line"
            );
            assert_eq!(s.text(), text, "{keys} must not change text");
            assert_eq!(s.cursor(), cursor, "{keys} must not move the cursor");
            assert_eq!(s.mode(), Mode::Normal, "{keys} must stay in Normal");
        }
    }
}

#[test]
fn counted_z_fold_consumes_its_count() {
    // A count before a fold command belongs to that command: it must
    // not leak into the next motion (`2zc` then `j` moves one line).
    let text = "a\nb\nc\nd";
    let mut s = VimState::new(text);
    s.set_cursor(2); // line 1
    assert_eq!(
        s.feed("2zc"),
        vec![VimEffect::Fold {
            action: FoldAction::Close,
            line: 1,
            count: nz(2),
        }]
    );
    s.feed("j");
    assert_eq!(s.cursor(), 4, "j after 2zc moves exactly one line");
}

#[test]
fn unknown_z_command_stays_a_consumed_no_op() {
    // Non-fold, non-scroll `z…` keys keep the pre-#741 behaviour:
    // consumed, no effect, no movement.
    let text = "a\nb\nc";
    let mut s = VimState::new(text);
    s.set_cursor(2);
    assert_eq!(s.feed("zq"), Vec::<VimEffect>::new());
    assert_eq!(s.text(), text);
    assert_eq!(s.cursor(), 2);
}

#[test]
fn shipped_n_and_n_mappings_emit_open_at_cursor() {
    // The shipped ideavimrc maps `n`/`N` to the search repeat ending
    // in `zv`, which must now surface as OpenAtCursor at the match
    // line (previously a silent no-op; see `lazyvim_n_and_n_…` in
    // ideavimrc.rs for the cursor motions themselves).
    let text = "one two\nthree two\nfive two";
    let mut s = shipped(text);
    s.feed("/two<CR>"); // lands on line 0 (`one two`)
    let fx = s.feed("n");
    assert_eq!(
        fx,
        vec![VimEffect::Fold {
            action: FoldAction::OpenAtCursor,
            line: 1,
            count: None,
        }],
        "n (…zv) after a forward search opens folds at the match"
    );
    let fx = s.feed("n");
    assert_eq!(
        fx,
        vec![VimEffect::Fold {
            action: FoldAction::OpenAtCursor,
            line: 2,
            count: None,
        }]
    );
    // `N` after the forward search goes backward, still ending in zv.
    let fx = s.feed("N");
    assert_eq!(
        fx,
        vec![VimEffect::Fold {
            action: FoldAction::OpenAtCursor,
            line: 1,
            count: None,
        }],
        "N (…zv) opens folds at its backward match"
    );

    // After a reverse search the shipped expr mappings swap n/N,
    // but both still end in zv.
    let mut s = shipped(text);
    s.feed("?two<CR>"); // lands on line 2
    let fx = s.feed("n"); // forward (wraps) per the shipped mapping
    assert_eq!(
        fx,
        vec![VimEffect::Fold {
            action: FoldAction::OpenAtCursor,
            line: 0,
            count: None,
        }],
        "n after ? still ends in zv at the wrapped match"
    );
}

#[test]
fn zt_zz_zb_scroll_unchanged_and_emit_no_fold() {
    // #528 scroll behaviour is untouched by #741: same viewport
    // math, and no fold effect rides along.
    let text = vec!["xx"; 30].join("\n");
    let mut s = VimState::new(&text);
    s.set_page_lines(10);
    s.set_viewport_top(10);
    s.set_cursor(45); // line 15

    assert_eq!(s.feed("zz"), Vec::<VimEffect>::new());
    assert_eq!(s.viewport_top(), 10, "zz centres the cursor line");
    assert_eq!(s.feed("zt"), Vec::<VimEffect>::new());
    assert_eq!(s.viewport_top(), 15, "zt puts the cursor line on top");
    assert_eq!(s.feed("zb"), Vec::<VimEffect>::new());
    assert_eq!(s.viewport_top(), 6, "zb puts the cursor line at the bottom");

    // Counts still offset the scroll commands.
    assert_eq!(s.feed("2zt"), Vec::<VimEffect>::new());
    assert_eq!(s.viewport_top(), 14);
}

// ---- Slice 5: snapshot state, actions, counts, options, remap ----

#[test]
fn close_and_open_apply_to_snapshot_and_emit_count() {
    // Default open, `2zc` closes inner then outer; outer hides lines 1..=3.
    let mut s = nested_state(|_| {});
    assert_eq!(
        s.feed("2zc"),
        vec![VimEffect::Fold {
            action: FoldAction::Close,
            line: 1,
            count: nz(2),
        }]
    );
    let fs = s.fold_state();
    assert_eq!(
        fs.hidden_lines()
            .iter()
            .map(|r| (r.start, r.end))
            .collect::<Vec<_>>(),
        vec![(1, 4)]
    );
    assert_eq!(fs.manual().len(), 2);
    assert!(fs.manual().values().all(|&closed| closed));
    assert_eq!(fs.foldlevel(), 99);
    assert_eq!(s.options().foldlevel, 99);
    assert_eq!(s.fold_hidden_lines(), fs.hidden_lines());

    // Uncounted `zc` closes only the innermost open fold (inner hides line 2).
    let mut s = nested_state(|_| {});
    assert_eq!(
        s.feed("zc"),
        vec![VimEffect::Fold {
            action: FoldAction::Close,
            line: 1,
            count: None,
        }]
    );
    assert_eq!(hidden(&s), vec![(2, 3)]);
    assert_eq!(s.fold_state().manual().len(), 1);
    assert!(s.fold_state().manual().values().all(|&closed| closed));

    // `zo` from both-closed opens the outermost closed fold first.
    let mut s = nested_state(close_both);
    assert_eq!(hidden(&s), vec![(1, 4)]);
    assert_eq!(
        s.feed("zo"),
        vec![VimEffect::Fold {
            action: FoldAction::Open,
            line: 0,
            count: None,
        }]
    );
    assert_eq!(hidden(&s), vec![(2, 3)]);
    let outer_key = FoldKey {
        start_byte: 0,
        end_byte: row_range(NESTED, 0, 3).end_byte,
    };
    assert_eq!(s.fold_state().manual().get(&outer_key), Some(&false));

    // Slice 6 cursor invariant: a closed outer fold snaps the cursor to
    // its header (line 0), so `2zo` opens the outermost closed fold
    // first; moving onto the now-visible inner header opens the inner.
    let mut s = nested_state(close_both);
    assert_eq!(s.cursor(), 0);
    assert_eq!(
        s.feed("2zo"),
        vec![VimEffect::Fold {
            action: FoldAction::Open,
            line: 0,
            count: nz(2),
        }]
    );
    assert_eq!(hidden(&s), vec![(2, 3)]);
    s.set_cursor(13); // line 1: inner fold header, now visible
    assert_eq!(
        s.feed("zo"),
        vec![VimEffect::Fold {
            action: FoldAction::Open,
            line: 1,
            count: None,
        }]
    );
    assert!(s.fold_state().hidden_lines().is_empty());
    assert_eq!(s.fold_state().manual().len(), 2);
    assert!(s.fold_state().manual().values().all(|&closed| !closed));
}

#[test]
fn toggle_recursive_reveal_and_reset_actions_apply_counts() {
    // `za` toggles the innermost fold once; `2za` closes two enclosing opens.
    let mut s = nested_state(|_| {});
    assert_eq!(
        s.feed("za"),
        vec![VimEffect::Fold {
            action: FoldAction::Toggle,
            line: 1,
            count: None,
        }]
    );
    assert_eq!(hidden(&s), vec![(2, 3)]);

    let mut s = nested_state(|_| {});
    assert_eq!(
        s.feed("2za"),
        vec![VimEffect::Fold {
            action: FoldAction::Toggle,
            line: 1,
            count: nz(2),
        }]
    );
    assert_eq!(hidden(&s), vec![(1, 4)]);
    assert_eq!(s.fold_state().manual().len(), 2);

    // `zC` closes the outermost subtree; count is carried, not multiplied.
    let mut s = nested_state(|_| {});
    assert_eq!(
        s.feed("3zC"),
        vec![VimEffect::Fold {
            action: FoldAction::CloseRecursive,
            line: 1,
            count: nz(3),
        }]
    );
    assert_eq!(hidden(&s), vec![(1, 4)]);
    assert_eq!(s.fold_state().manual().len(), 2);
    assert!(s.fold_state().manual().values().all(|&closed| closed));

    // `zO` opens the outermost subtree from both-closed.
    let mut s = nested_state(close_both);
    assert_eq!(
        s.feed("2zO"),
        vec![VimEffect::Fold {
            action: FoldAction::OpenRecursive,
            line: 0,
            count: nz(2),
        }]
    );
    assert!(s.fold_state().hidden_lines().is_empty());
    assert!(s.fold_state().manual().values().all(|&closed| !closed));

    // `zA` toggles the outermost fold and applies the state recursively.
    let mut s = nested_state(|_| {});
    assert_eq!(
        s.feed("2zA"),
        vec![VimEffect::Fold {
            action: FoldAction::ToggleRecursive,
            line: 1,
            count: nz(2),
        }]
    );
    assert_eq!(hidden(&s), vec![(1, 4)]);
    assert_eq!(s.fold_state().manual().len(), 2);
    assert!(s.fold_state().manual().values().all(|&closed| closed));

    // `zv` manual-opens every closed fold enclosing the cursor line:
    // the snapped outer header opens the outer fold; moving onto the
    // now-visible inner header opens the inner fold.
    let mut s = nested_state(close_both);
    assert_eq!(
        s.feed("2zv"),
        vec![VimEffect::Fold {
            action: FoldAction::OpenAtCursor,
            line: 0,
            count: nz(2),
        }]
    );
    assert_eq!(hidden(&s), vec![(2, 3)]);
    s.set_cursor(13); // line 1: inner fold header, now visible
    assert_eq!(
        s.feed("zv"),
        vec![VimEffect::Fold {
            action: FoldAction::OpenAtCursor,
            line: 1,
            count: None,
        }]
    );
    assert!(s.fold_state().hidden_lines().is_empty());
    assert!(s.fold_state().manual().values().all(|&closed| !closed));

    // `zx` clears manual overrides and reveals; `zX` clears without a reveal.
    let mut s = nested_state(close_both);
    assert_eq!(
        s.feed("2zx"),
        vec![VimEffect::Fold {
            action: FoldAction::Update,
            line: 0,
            count: nz(2),
        }]
    );
    assert!(s.fold_state().manual().is_empty());
    assert!(s.fold_state().hidden_lines().is_empty());

    let mut s = nested_state(close_both);
    assert_eq!(
        s.feed("2zX"),
        vec![VimEffect::Fold {
            action: FoldAction::Reset,
            line: 0,
            count: nz(2),
        }]
    );
    assert!(s.fold_state().manual().is_empty());
    assert!(s.fold_state().hidden_lines().is_empty());
}

#[test]
fn foldlevel_actions_apply_counts_and_mirror_into_options() {
    // `zm`/`zr` adjust foldlevel by the count and clear manual overrides.
    let mut s = nested_state(|_| {});
    assert_eq!(
        s.feed("3zm"),
        vec![VimEffect::Fold {
            action: FoldAction::FoldMore,
            line: 1,
            count: nz(3),
        }]
    );
    assert_eq!(s.fold_state().foldlevel(), 96);
    assert_eq!(s.options().foldlevel, 96);
    assert_eq!(
        s.feed(":set foldlevel?<CR>"),
        vec![VimEffect::Message("foldlevel=96".into())]
    );

    let mut s = nested_state(|_| {});
    assert_eq!(
        s.feed("98zm"),
        vec![VimEffect::Fold {
            action: FoldAction::FoldMore,
            line: 1,
            count: nz(98),
        }]
    );
    assert_eq!(s.fold_state().foldlevel(), 1);
    // Outer level 1 stays open; inner level 2 closes.
    assert_eq!(hidden(&s), vec![(2, 3)]);

    // `zr` adds to foldlevel and clears manual state.
    let mut s = nested_state(|fs| {
        fs.set_foldlevel(10);
        fs.apply_action(FoldAction::Close, 1, None);
    });
    assert_eq!(s.fold_state().manual().len(), 1);
    assert_eq!(
        s.feed("2zr"),
        vec![VimEffect::Fold {
            action: FoldAction::FoldLess,
            line: 1,
            count: nz(2),
        }]
    );
    assert_eq!(s.fold_state().foldlevel(), 12);
    assert_eq!(s.options().foldlevel, 12);
    assert!(s.fold_state().manual().is_empty());
    assert!(s.fold_state().hidden_lines().is_empty());

    // `zr` at the ceiling clamps to 99 without wrapping.
    let mut s = nested_state(|_| {});
    assert_eq!(
        s.feed("zr"),
        vec![VimEffect::Fold {
            action: FoldAction::FoldLess,
            line: 1,
            count: None,
        }]
    );
    assert_eq!(s.fold_state().foldlevel(), 99);

    // `zM` closes everything (`foldlevel = 0`) and clears manual state.
    let mut s = nested_state(|fs| {
        fs.set_enabled(false);
    });
    assert_eq!(
        s.feed("2zM"),
        vec![VimEffect::Fold {
            action: FoldAction::CloseAll,
            line: 1,
            count: nz(2),
        }]
    );
    assert_eq!(s.fold_state().foldlevel(), 0);
    assert_eq!(s.options().foldlevel, 0);
    assert!(s.fold_state().enabled());
    assert!(s.options().foldenable);
    assert!(s.fold_state().manual().is_empty());
    assert_eq!(hidden(&s), vec![(1, 4)]);

    // `zR` opens everything (`foldlevel = 99`) and clears manual state.
    let mut s = nested_state(|fs| {
        close_both(fs);
        fs.set_foldlevel(0);
    });
    assert_eq!(
        s.feed("2zR"),
        vec![VimEffect::Fold {
            action: FoldAction::OpenAll,
            line: 0,
            count: nz(2),
        }]
    );
    assert_eq!(s.fold_state().foldlevel(), 99);
    assert_eq!(s.options().foldlevel, 99);
    assert!(s.fold_state().manual().is_empty());
    assert!(s.fold_state().hidden_lines().is_empty());
}

#[test]
fn foldenable_disable_enable_rules_and_set_option_mirrors() {
    // Disabled hides nothing but retains stored state.
    let mut s = nested_state(|fs| {
        close_both(fs);
        fs.set_enabled(false);
    });
    assert!(!s.fold_state().enabled());
    assert!(!s.options().foldenable);
    assert!(s.fold_state().hidden_lines().is_empty());
    assert_eq!(s.fold_state().manual().len(), 2);

    // Opening actions record state without re-enabling.
    assert_eq!(
        s.feed("zo"),
        vec![VimEffect::Fold {
            action: FoldAction::Open,
            line: 1,
            count: None,
        }]
    );
    assert!(!s.fold_state().enabled());
    assert!(!s.options().foldenable);
    assert!(s.fold_state().hidden_lines().is_empty());
    assert_eq!(s.fold_state().manual().len(), 2);

    // Closing actions re-enable foldenable.
    assert_eq!(
        s.feed("zc"),
        vec![VimEffect::Fold {
            action: FoldAction::Close,
            line: 1,
            count: None,
        }]
    );
    assert!(s.fold_state().enabled());
    assert!(s.options().foldenable);
    // `zo` had opened the outer fold; only the inner fold is still closed.
    assert_eq!(hidden(&s), vec![(2, 3)]);

    // `:set nofoldenable` / `:set foldenable` toggle visibility only.
    let mut s = nested_state(close_both);
    assert_eq!(s.feed(":set nofoldenable<CR>"), Vec::<VimEffect>::new());
    assert!(!s.fold_state().enabled());
    assert!(!s.options().foldenable);
    assert!(s.fold_state().hidden_lines().is_empty());
    assert_eq!(s.fold_state().manual().len(), 2);
    assert_eq!(s.feed(":set foldenable<CR>"), Vec::<VimEffect>::new());
    assert!(s.fold_state().enabled());
    assert!(s.options().foldenable);
    assert_eq!(hidden(&s), vec![(1, 4)]);

    // `:set foldlevel=` sets snapshot and option together and clears manual.
    let mut s = nested_state(|_| {});
    assert_eq!(s.feed(":set foldlevel=0<CR>"), Vec::<VimEffect>::new());
    assert_eq!(s.fold_state().foldlevel(), 0);
    assert_eq!(s.options().foldlevel, 0);
    assert_eq!(hidden(&s), vec![(1, 4)]);
    assert_eq!(
        s.feed(":set foldlevel?<CR>"),
        vec![VimEffect::Message("foldlevel=0".into())]
    );

    // Re-assigning the same level still re-applies it, dropping manual opens.
    assert_eq!(
        s.feed("2zo"),
        vec![VimEffect::Fold {
            action: FoldAction::Open,
            line: 1,
            count: nz(2),
        }]
    );
    assert!(s.fold_state().hidden_lines().is_empty());
    assert_eq!(s.feed(":set foldlevel=0<CR>"), Vec::<VimEffect>::new());
    assert!(s.fold_state().manual().is_empty());
    assert_eq!(hidden(&s), vec![(1, 4)]);

    // Out-of-range `:set foldlevel` clamps into 0..=99 on both mirrors.
    assert_eq!(s.feed(":set foldlevel=200<CR>"), Vec::<VimEffect>::new());
    assert_eq!(s.fold_state().foldlevel(), 99);
    assert_eq!(s.options().foldlevel, 99);
    assert!(s.fold_state().hidden_lines().is_empty());
    assert_eq!(s.feed(":set fdl=-1<CR>"), Vec::<VimEffect>::new());
    assert_eq!(s.fold_state().foldlevel(), 0);
    assert_eq!(s.options().foldlevel, 0);
    assert_eq!(hidden(&s), vec![(1, 4)]);

    // `zM` updates the option mirror for later `:set ...?` queries.
    let mut s = nested_state(|_| {});
    let _ = s.feed("zM");
    assert_eq!(
        s.feed(":set foldlevel?<CR>"),
        vec![VimEffect::Message("foldlevel=0".into())]
    );
}

fn simple_state(text: &str, close: bool) -> VimState {
    let mut fs = FoldState::new();
    fs.install(&[row_range(text, 1, 2)]);
    if close {
        fs.apply_action(FoldAction::Close, 1, None);
    }
    let mut s = VimState::new(text);
    s.set_fold_state(fs);
    s
}

#[test]
fn snapshot_remap_through_insert_edits() {
    let text = "aa\nbb\ncc\ndd";
    // Fold "bb\ncc": bytes 3..8, rows 1..=2.
    let mut s = simple_state(text, true);
    assert_eq!(
        s.fold_state().ranges()[0].key,
        FoldKey {
            start_byte: 3,
            end_byte: 8,
        }
    );
    assert_eq!(hidden(&s), vec![(2, 3)]);

    // Inserting at the fold start excludes the typed char from the fold.
    s.set_cursor(3);
    let _ = s.feed("iX<Esc>");
    assert_eq!(s.text(), "aa\nXbb\ncc\ndd");
    let fold = s.fold_state().ranges()[0];
    assert_eq!(
        fold.key,
        FoldKey {
            start_byte: 4,
            end_byte: 9,
        }
    );
    assert_eq!((fold.start_row, fold.end_row), (1, 2));
    assert_eq!(s.fold_state().manual().len(), 1);
    assert!(s.fold_state().manual().values().all(|&closed| closed));
    assert_eq!(hidden(&s), vec![(2, 3)]);

    // Inserting a newline at the end of the header line grows the fold row span.
    let mut s = simple_state(text, true);
    s.set_cursor(3);
    let _ = s.feed("A<CR><Esc>");
    assert_eq!(s.text(), "aa\nbb\n\ncc\ndd");
    let fold = s.fold_state().ranges()[0];
    assert_eq!(fold.key.start_byte, 3);
    assert_eq!(fold.key.end_byte, 9);
    assert_eq!((fold.start_row, fold.end_row), (1, 3));
    assert_eq!(hidden(&s), vec![(2, 4)]);

    // Multi-byte text: byte anchors are converted through the Vim text.
    let utf8 = "α\nββ\nγγ\ndd";
    let mut s = simple_state(utf8, true);
    assert_eq!(s.fold_state().ranges()[0].key.start_byte, 3);
    s.set_cursor(2); // line 1 start (char offset; byte offset 3)
    let _ = s.feed("iX<Esc>");
    assert_eq!(s.text(), "α\nXββ\nγγ\ndd");
    let fold = s.fold_state().ranges()[0];
    assert_eq!(fold.key.start_byte, 4);
    assert_eq!(fold.key.end_byte, 13);
    assert_eq!((fold.start_row, fold.end_row), (1, 2));
    assert_eq!(hidden(&s), vec![(2, 3)]);
}

#[test]
fn snapshot_remap_through_delete_operator_and_multi_edit_feed() {
    let text = "aa\nbb\ncc\ndd";

    // `dd` above the fold shifts keys and rows; manual closed state follows.
    let mut s = simple_state(text, true);
    s.set_cursor(0);
    let _ = s.feed("dd");
    assert_eq!(s.text(), "bb\ncc\ndd");
    let fold = s.fold_state().ranges()[0];
    assert_eq!(
        fold.key,
        FoldKey {
            start_byte: 0,
            end_byte: 5,
        }
    );
    assert_eq!((fold.start_row, fold.end_row), (0, 1));
    assert_eq!(s.fold_state().manual().len(), 1);
    assert!(s.fold_state().manual().values().all(|&closed| closed));
    assert_eq!(hidden(&s), vec![(1, 2)]);

    // Undo restores text through the whole-buffer assign path.
    let _ = s.feed("u");
    assert_eq!(s.text(), text);
    let fold = s.fold_state().ranges()[0];
    assert_eq!(
        fold.key,
        FoldKey {
            start_byte: 3,
            end_byte: 8,
        }
    );
    assert_eq!((fold.start_row, fold.end_row), (1, 2));
    assert_eq!(hidden(&s), vec![(2, 3)]);

    // Slice 6 §4.5: operator `x` on a closed fold header operates on the
    // whole fold linewise, collapsing its anchors to an empty span that
    // no longer hides lines.
    let mut s = simple_state(text, true);
    s.set_cursor(3);
    let _ = s.feed("x");
    assert_eq!(s.text(), "aa\ndd");
    let fold = s.fold_state().ranges()[0];
    assert_eq!(
        fold.key,
        FoldKey {
            start_byte: 3,
            end_byte: 3,
        }
    );
    assert_eq!((fold.start_row, fold.end_row), (1, 1));
    assert!(s.fold_state().hidden_lines().is_empty());

    // Multi-edit feed (`ddx`): each Vim mutation remaps in turn; after
    // `dd` the closed fold is the header line 0, so `x` takes the fold.
    let mut s = simple_state(text, true);
    s.set_cursor(0);
    let _ = s.feed("ddx");
    assert_eq!(s.text(), "dd");
    let fold = s.fold_state().ranges()[0];
    assert_eq!(
        fold.key,
        FoldKey {
            start_byte: 0,
            end_byte: 0,
        }
    );
    assert_eq!((fold.start_row, fold.end_row), (0, 0));
    assert!(s.fold_state().hidden_lines().is_empty());
    assert_eq!(s.fold_state().manual().len(), 1);
    assert!(s.fold_state().manual().values().all(|&closed| closed));

    // Direct in-place replace (`r`) keeps the fold anchored.
    let mut s = simple_state(text, true);
    s.set_cursor(3);
    let _ = s.feed("rZ");
    assert_eq!(s.text(), "aa\nZb\ncc\ndd");
    let fold = s.fold_state().ranges()[0];
    assert_eq!(
        fold.key,
        FoldKey {
            start_byte: 3,
            end_byte: 8,
        }
    );
    assert_eq!((fold.start_row, fold.end_row), (1, 2));
    assert_eq!(hidden(&s), vec![(2, 3)]);
}

#[test]
fn set_error_after_fold_options_keeps_mirrors_synced() {
    // A malformed later token still reports E518, but tokens already
    // applied in the same `:set` must reach the snapshot/mirrors too.
    let mut s = nested_state(close_both);
    let fx = s.feed(":set foldlevel=0 frobnicate<CR>");
    assert!(
        matches!(&fx[..], [VimEffect::Message(m)] if m.contains("E518")),
        "expected E518 message, got {fx:?}"
    );
    assert_eq!(s.options().foldlevel, 0);
    assert_eq!(s.fold_state().foldlevel(), 0);
    assert!(s.fold_state().manual().is_empty());
    assert_eq!(hidden(&s), vec![(1, 4)]);

    let mut s = nested_state(close_both);
    let fx = s.feed(":set nofoldenable frobnicate<CR>");
    assert!(
        matches!(&fx[..], [VimEffect::Message(m)] if m.contains("E518")),
        "expected E518 message, got {fx:?}"
    );
    assert!(!s.options().foldenable);
    assert!(!s.fold_state().enabled());
    assert!(s.fold_state().hidden_lines().is_empty());
    assert_eq!(s.fold_state().manual().len(), 2, "manual state is kept");
}
