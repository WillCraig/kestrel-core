//! Sequence-level robustness proptests for [`Editor`] (issue #388).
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
use proptest::prelude::*;

const ALPHABET: &[char] = &['a', 'b', ' ', 'x', 'é', '\n', '\t', 'e', '€'];

fn small_text_strategy() -> impl Strategy<Value = String> {
    prop::collection::vec(
        prop::sample::select(ALPHABET.iter().copied().collect::<Vec<_>>()),
        0..24,
    )
    .prop_map(|cs| cs.into_iter().collect())
}

fn insert_strategy() -> impl Strategy<Value = String> {
    prop::collection::vec(
        prop::sample::select(ALPHABET.iter().copied().collect::<Vec<_>>()),
        0..5,
    )
    .prop_map(|cs| cs.into_iter().collect())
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

fn motion_strategy() -> impl Strategy<Value = Motion> {
    prop_oneof![
        Just(Motion::GraphemeLeft),
        Just(Motion::GraphemeRight),
        Just(Motion::WordForward(WordKind::Word)),
        Just(Motion::WordBackward(WordKind::Word)),
        Just(Motion::WordEnd(WordKind::Word)),
        Just(Motion::WordForward(WordKind::Subword)),
        Just(Motion::WordBackward(WordKind::Subword)),
        Just(Motion::WordEnd(WordKind::Subword)),
        Just(Motion::LineStart),
        Just(Motion::SmartLineStart),
        Just(Motion::LineEnd),
        Just(Motion::ParagraphForward),
        Just(Motion::ParagraphBackward),
        Just(Motion::DocumentStart),
        Just(Motion::DocumentEnd),
        Just(Motion::Up),
        Just(Motion::Down),
    ]
}

fn op_strategy() -> impl Strategy<Value = Op> {
    prop_oneof![
        insert_strategy().prop_map(Op::Insert),
        insert_strategy().prop_map(Op::Paste),
        Just(Op::Backspace),
        Just(Op::DeleteForward),
        Just(Op::InsertNewline),
        motion_strategy().prop_map(Op::Move),
        (
            prop::collection::vec((any::<u16>(), any::<u16>()), 0..4),
            any::<bool>()
        )
            .prop_map(|(raw, allow_empty)| Op::SetSelections(raw, allow_empty)),
        Just(Op::Undo),
        Just(Op::Redo),
        Just(Op::Flush),
        small_text_strategy().prop_map(Op::Reseed),
        prop::collection::vec((any::<u16>(), any::<u16>()), 0..4).prop_map(Op::Highlights),
    ]
}

fn language_strategy() -> impl Strategy<Value = Language> {
    prop::sample::select(vec![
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

fn assert_invariants(editor: &Editor, ctx: &str) -> Result<(), TestCaseError> {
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
) -> Result<(), TestCaseError> {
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
        .map_err(|e| TestCaseError::fail(format!("{ctx}: handle errored: {e:?}")))?;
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

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// Random edit/move/undo/multi-cursor sequences keep every
    /// selection in bounds, and undo-all/redo-all round-trip.
    #[test]
    fn random_sequences_keep_invariants(
        initial in small_text_strategy(),
        ops in prop::collection::vec(op_strategy(), 0..40),
    ) {
        run_sequence(&initial, &ops, false, None)?;
    }

    /// Same sweep with soft wrap enabled, so every edit also splices
    /// the wrap map and frames lay out wrapped rows.
    #[test]
    fn random_sequences_with_wrap_keep_invariants(
        initial in small_text_strategy(),
        ops in prop::collection::vec(op_strategy(), 0..40),
    ) {
        run_sequence(&initial, &ops, true, None)?;
    }

    /// Same sweep with a language-aware newline indent hook (the
    /// per-selection window path, plus Python's whole-document
    /// path), so `InsertNewline` indent suggestions run mid-sequence.
    #[test]
    fn random_sequences_with_indent_language_keep_invariants(
        initial in small_text_strategy(),
        ops in prop::collection::vec(op_strategy(), 0..40),
        language in language_strategy(),
        wrap in any::<bool>(),
    ) {
        run_sequence(&initial, &ops, wrap, Some(language))?;
    }
}
