//! Sequence-level robustness property tests for [`Editor`] (issue #388).
//!
//! Drives random sequences of edits, movements, multi-cursor
//! selection sets and undo/redo through `Editor::handle` and asserts
//! the invariants the iPad shell depends on after *every* op:
//!
//! - every selection offset stays inside the buffer, selections stay
//!   sorted and non-overlapping;
//! - producing a frame (with and without soft wrap) never panics;
//! - undoing everything returns the buffer to the exact original
//!   text, and redoing everything reproduces the final text.
//!
//! Caps are sized so undo-tree pruning can never intervene (the
//! default caps would make "undo-all" stop at the retained floor,
//! which is correct behaviour but not what is being pinned here).

use kestrel_editor::movement::{Motion, WordKind};
use kestrel_editor::undo::UndoConfig;
use kestrel_editor::{
    Buffer, Editor, EditorCommand, EditorConfig, HighlightSpan, Selection, SelectionSet, Viewport,
};
use kestrel_syntax::Language;
use tear_pbt::prelude::*;

const ALPHABET: &[char] = &['a', 'b', ' ', 'x', 'é', '\n', '\t', 'e', '€'];

fn small_text_strategy() -> Gen<String> {
    gens::vec(gens::constant_from(ALPHABET.iter().copied()), 0..24)
        .map(|cs| cs.into_iter().collect())
}

fn insert_strategy() -> Gen<String> {
    gens::vec(gens::constant_from(ALPHABET.iter().copied()), 0..5)
        .map(|cs| cs.into_iter().collect())
}

#[derive(Debug, Clone)]
enum Op {
    Insert(String),
    Paste(String),
    Backspace,
    DeleteForward,
    InsertNewline,
    Move(Motion),
    SetSelections(Vec<(u16, u16)>, bool),
    Undo,
    Redo,
    Flush,
    /// External-edit reseed: replaces the buffer wholesale and resets
    /// undo history (the new text becomes the undo-all baseline).
    Reseed(String),
    /// Install raw highlight spans (possibly reversed / past-end /
    /// stale): later edits make them stale, frames must clamp.
    Highlights(Vec<(u16, u16)>),
}

fn motion_strategy() -> Gen<Motion> {
    gens::constant_from(vec![
        Motion::GraphemeLeft,
        Motion::GraphemeRight,
        Motion::WordForward(WordKind::Word),
        Motion::WordBackward(WordKind::Word),
        Motion::WordEnd(WordKind::Word),
        Motion::WordForward(WordKind::Subword),
        Motion::WordBackward(WordKind::Subword),
        Motion::WordEnd(WordKind::Subword),
        Motion::LineStart,
        Motion::SmartLineStart,
        Motion::LineEnd,
        Motion::ParagraphForward,
        Motion::ParagraphBackward,
        Motion::DocumentStart,
        Motion::DocumentEnd,
        Motion::Up,
        Motion::Down,
    ])
}

fn raw_selection_pairs() -> Gen<Vec<(u16, u16)>> {
    gens::vec(
        gens::tuple((
            gens::u16_range(u16::MIN..=u16::MAX),
            gens::u16_range(u16::MIN..=u16::MAX),
        )),
        0..4,
    )
}

fn op_strategy() -> Gen<Op> {
    gens::one_of(vec![
        insert_strategy().map(Op::Insert),
        insert_strategy().map(Op::Paste),
        gens::constant(Op::Backspace),
        gens::constant(Op::DeleteForward),
        gens::constant(Op::InsertNewline),
        motion_strategy().map(Op::Move),
        gens::tuple((raw_selection_pairs(), gens::bool()))
            .map(|(raw, allow_empty)| Op::SetSelections(raw, allow_empty)),
        gens::constant(Op::Undo),
        gens::constant(Op::Redo),
        gens::constant(Op::Flush),
        small_text_strategy().map(Op::Reseed),
        raw_selection_pairs().map(Op::Highlights),
    ])
}

fn language_strategy() -> Gen<Language> {
    gens::constant_from(vec![
        Language::Rust,
        Language::Python,
        Language::Swift,
        Language::Java,
        Language::C,
        Language::Cpp,
        Language::TypeScript,
        Language::Tsx,
        Language::Blood,
    ])
}

/// Viewport widths cycled through per op: degenerate widths must
/// never panic frame production.
const WIDTHS: &[f32] = &[90.0, 0.0, 1.0, f32::NAN, f32::INFINITY, 1e30, 12.5];

fn assert_invariants(editor: &Editor, ctx: &str) -> Result<(), String> {
    let len = editor.buffer().len_chars();
    let sels = editor.selections().as_slice();
    let mut prev_end: Option<usize> = None;
    for sel in sels {
        prop_assert!(
            sel.anchor <= len && sel.head <= len,
            "{}: selection {:?} out of bounds for len {}",
            ctx,
            sel,
            len
        );
        if let Some(pe) = prev_end {
            prop_assert!(
                sel.start() > pe,
                "{}: selections not strictly separated: {:?} after end {}",
                ctx,
                sel,
                pe
            );
        }
        prev_end = Some(sel.end());
    }
    Ok(())
}

fn run_sequence(
    initial: &str,
    ops: &[Op],
    wrap: bool,
    indent: Option<Language>,
) -> Result<(), String> {
    let config = EditorConfig {
        undo: UndoConfig::new(1_000_000, 1_000_000, 500),
        wrap_enabled: wrap,
        ..EditorConfig::default()
    };
    let mut editor = Editor::with_config(Buffer::from_text(initial), config);
    if let Some(language) = indent {
        editor.set_indent_language(Some(language));
    }
    // Undo-all baseline: the initial text, or the last reseed text
    // (a reseed resets undo history by design).
    let mut baseline = initial.to_owned();
    let viewport = Viewport::new(0, 8, 120.0);
    // Build the wrap map up front when wrapping, so edits splice it.
    let _ = editor.frame(&viewport);

    for (i, op) in ops.iter().enumerate() {
        let ctx = format!("op {i}: {op:?}");
        match op {
            Op::Insert(s) => editor.handle(EditorCommand::InsertText(s.clone())),
            Op::Paste(s) => editor.handle(EditorCommand::Paste(s.clone())),
            Op::Backspace => editor.handle(EditorCommand::Backspace),
            Op::DeleteForward => editor.handle(EditorCommand::DeleteForward),
            Op::InsertNewline => editor.handle(EditorCommand::InsertNewline),
            Op::Move(m) => editor.handle(EditorCommand::Move(*m)),
            Op::SetSelections(raw, allow_empty) => {
                let len = editor.buffer().len_chars();
                let mut set = SelectionSet::default();
                for &(a, h) in raw {
                    set.add(Selection {
                        anchor: usize::from(a) % (len + 1),
                        head: usize::from(h) % (len + 1),
                    });
                }
                if set.is_empty() && !allow_empty {
                    set.add(Selection::cursor(0));
                }
                editor.handle(EditorCommand::SetSelections(set))
            }
            Op::Undo => editor.handle(EditorCommand::Undo),
            Op::Redo => editor.handle(EditorCommand::Redo),
            Op::Flush => {
                editor.flush_undo_group();
                Ok(kestrel_editor::HandleOutcome {
                    selections: editor.selections().clone(),
                    transaction: None,
                    buffer_changed: false,
                })
            }
            Op::Highlights(raw) => {
                let len = editor.buffer().len_chars();
                let spans: Vec<HighlightSpan> = raw
                    .iter()
                    .map(|&(a, b)| HighlightSpan {
                        range: usize::from(a) % (len + 2)..usize::from(b) % (len + 2),
                        rgba: 0x1122_3344,
                    })
                    .collect();
                editor.set_highlights(spans);
                Ok(kestrel_editor::HandleOutcome {
                    selections: editor.selections().clone(),
                    transaction: None,
                    buffer_changed: false,
                })
            }
            Op::Reseed(s) => {
                baseline = s.clone();
                editor.reseed(Buffer::from_text(s));
                Ok(kestrel_editor::HandleOutcome {
                    selections: editor.selections().clone(),
                    transaction: None,
                    buffer_changed: false,
                })
            }
        }
        .map_err(|e| format!("{ctx}: handle errored: {e:?}"))?;
        assert_invariants(&editor, &ctx)?;
        // Frame production over a rotating viewport (including
        // degenerate widths) must never panic.
        let vp = Viewport::new(i % 3, 6, WIDTHS[i % WIDTHS.len()]);
        let _frame = editor.frame(&vp);
        assert_invariants(&editor, &ctx)?;
    }

    editor.flush_undo_group();
    // Bring the tree to the tip of the preferred redo chain first:
    // a sequence may legitimately end mid-undo, and redo-all from
    // the root retracing the preferred chain lands on that tip, not
    // on a mid-history state.
    while editor.can_redo() {
        editor.handle(EditorCommand::Redo).unwrap();
    }
    let final_text = editor.buffer().text();

    // Undo-all returns to the exact original text.
    let mut guard = 0usize;
    while editor.can_undo() {
        editor.handle(EditorCommand::Undo).unwrap();
        guard += 1;
        prop_assert!(guard <= 10_000, "undo-all did not terminate");
        assert_invariants(&editor, "undo-all")?;
    }
    prop_assert_eq!(
        editor.buffer().text(),
        baseline.clone(),
        "undo-all must restore the original text"
    );

    // Redo-all reproduces the final text.
    let mut guard = 0usize;
    while editor.can_redo() {
        editor.handle(EditorCommand::Redo).unwrap();
        guard += 1;
        prop_assert!(guard <= 10_000, "redo-all did not terminate");
        assert_invariants(&editor, "redo-all")?;
    }
    prop_assert_eq!(
        editor.buffer().text(),
        final_text,
        "redo-all must reproduce the final text"
    );
    Ok(())
}

/// Random edit/move/undo/multi-cursor sequences keep every
/// selection in bounds, and undo-all/redo-all round-trip.
#[test]
fn random_sequences_keep_invariants() {
    property(
        gens::tuple((small_text_strategy(), gens::vec(op_strategy(), 0..40))),
        |_cx, (initial, ops): (String, Vec<Op>)| -> Result<(), String> {
            run_sequence(&initial, &ops, false, None)?;
            Ok(())
        },
    )
    .example(("".to_string(), vec![Op::Insert("a".to_string()), Op::Undo]))
    .example((
        "\n\na".to_string(),
        vec![
            Op::Insert("a".to_string()),
            Op::Move(Motion::WordEnd(WordKind::Word)),
            Op::Move(Motion::GraphemeRight),
            Op::Backspace,
            Op::Backspace,
            Op::Backspace,
            Op::Backspace,
            Op::Insert(String::new()),
        ],
    ))
    .runs(256)
    .failure_dir("none")
    .check();
}

/// Same sweep with soft wrap enabled, so every edit also splices
/// the wrap map and frames lay out wrapped rows.
#[test]
fn random_sequences_with_wrap_keep_invariants() {
    property(
        gens::tuple((small_text_strategy(), gens::vec(op_strategy(), 0..40))),
        |_cx, (initial, ops): (String, Vec<Op>)| -> Result<(), String> {
            run_sequence(&initial, &ops, true, None)?;
            Ok(())
        },
    )
    .runs(256)
    .failure_dir("none")
    .check();
}

/// Same sweep with a language-aware newline indent hook (the
/// per-selection window path, plus Python's whole-document
/// path), so `InsertNewline` indent suggestions run mid-sequence.
#[test]
fn random_sequences_with_indent_language_keep_invariants() {
    property(
        gens::tuple((
            small_text_strategy(),
            gens::vec(op_strategy(), 0..40),
            language_strategy(),
            gens::bool(),
        )),
        |_cx,
         (initial, ops, language, wrap): (String, Vec<Op>, Language, bool)|
         -> Result<(), String> {
            run_sequence(&initial, &ops, wrap, Some(language))?;
            Ok(())
        },
    )
    .runs(256)
    .failure_dir("none")
    .check();
}
