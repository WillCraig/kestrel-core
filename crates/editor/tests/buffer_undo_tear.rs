//! tear pilot, property 1: buffer edits + undo/redo vs a String oracle.
//!
//! Manual/nightly only — NOT a merge gate. Every test here is `#[ignore]`d,
//! so the normal workspace gate compiles but never runs them.
//!
//! Run:
//!   cargo test -p kestrel-editor --test buffer_undo_tear -- --ignored
//!
//! What is modelled (read from `crates/editor/src/undo.rs` and
//! `crates/editor/src/view.rs`, not assumed):
//!
//! - `apply_replace_range(..., groupable_typing = false)` records one
//!   standalone undo transaction per effective edit (`RecordOptions::
//!   standalone`). A no-op edit (empty range + empty text) is not recorded
//!   and leaves the redo branch intact. A new effective edit after undo
//!   commits a child of the current node and makes it the preferred redo
//!   child, which is exactly a linear undo/redo stack for text.
//! - `groupable_typing = true` records typing edits that coalesce while each
//!   arrives inside `UndoConfig::group_window_ms` with no cursor jump. With
//!   a window larger than any test run and no `Move`/`SetSelections`
//!   commands, every effective edit in the script deterministically merges
//!   into one transaction. We assert that exact grouping plus the
//!   endpoint invariants (undo-all returns the initial text, redo-all
//!   returns the final text).
//!
//! Generators only pick char offsets and texts; the oracle clamps every
//! offset to the current char length and edits the `String` at char
//! boundaries, so unicode (including 4-byte scalars) and newlines are valid
//! input by construction.

use kestrel_editor::undo::UndoConfig;
use kestrel_editor::{Buffer, Editor, EditorCommand, EditorConfig, Selection, SelectionSet};
use tear_pbt::prelude::*;

/// Small alphabet with ASCII, 2/3/4-byte UTF-8 and line/whitespace controls.
const ALPHABET: &[char] = &['a', 'b', ' ', 'x', 'é', '€', '😀', '\n', '\t'];

fn text_gen(max_chars: usize) -> Gen<String> {
    let chars = gens::constant_from(ALPHABET.iter().copied());
    gens::string_of(chars, 0..=max_chars)
}

#[derive(Clone, Debug, tear_pbt::Arbitrary)]
enum EditOp {
    Insert {
        #[arbitrary(with = gens::usize_range(0..=64))]
        at: usize,
        #[arbitrary(with = text_gen(8))]
        text: String,
    },
    Delete {
        #[arbitrary(with = gens::usize_range(0..=64))]
        at: usize,
        #[arbitrary(with = gens::usize_range(0..=16))]
        len: usize,
    },
    Replace {
        #[arbitrary(with = gens::usize_range(0..=64))]
        at: usize,
        #[arbitrary(with = gens::usize_range(0..=16))]
        len: usize,
        #[arbitrary(with = text_gen(8))]
        text: String,
    },
}

#[derive(Clone, Debug, tear_pbt::Arbitrary)]
enum ScriptOp {
    Edit(EditOp),
    Undo,
    Redo,
}

#[derive(Clone, Debug, tear_pbt::Arbitrary)]
struct EditScript {
    #[arbitrary(with = text_gen(24))]
    initial: String,
    #[arbitrary(with = gens::vec(EditOp::arbitrary(), 0..=20))]
    ops: Vec<EditOp>,
}

#[derive(Clone, Debug, tear_pbt::Arbitrary)]
struct MixedScript {
    #[arbitrary(with = text_gen(24))]
    initial: String,
    #[arbitrary(with = gens::vec(ScriptOp::arbitrary(), 0..=24))]
    ops: Vec<ScriptOp>,
}

fn char_count(s: &str) -> usize {
    s.chars().count()
}

/// Byte offset of a char index, clamped to the end (always a char boundary).
fn char_byte(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map(|(byte, _)| byte)
        .unwrap_or(s.len())
}

fn oracle_replace(s: &mut String, start: usize, end: usize, text: &str) {
    let byte_start = char_byte(s, start);
    let byte_end = char_byte(s, end);
    s.replace_range(byte_start..byte_end, text);
}

fn cursor_set(at: usize) -> SelectionSet {
    let mut set = SelectionSet::default();
    set.add(Selection::cursor(at));
    set
}

fn editor_with_initial(initial: &str, group_window_ms: u64) -> Editor {
    // Caps are far above the bounded scripts so pruning never intervenes.
    let config = EditorConfig {
        undo: UndoConfig::new(1_000_000, 1_000_000, group_window_ms),
        ..EditorConfig::default()
    };
    Editor::with_config(Buffer::from_text(initial), config)
}

/// Clamp one op to `len` chars; returns `(start, end, text)` in char indices.
fn resolve_op(op: &EditOp, len: usize) -> (usize, usize, &str) {
    match op {
        EditOp::Insert { at, text } => {
            let at = (*at).min(len);
            (at, at, text.as_str())
        }
        EditOp::Delete { at, len: del } => {
            let start = (*at).min(len);
            let end = start.saturating_add(*del).min(len);
            (start, end, "")
        }
        EditOp::Replace { at, len: del, text } => {
            let start = (*at).min(len);
            let end = start.saturating_add(*del).min(len);
            (start, end, text.as_str())
        }
    }
}

/// Standalone transactions: exact linear undo/redo oracle, including
/// mid-sequence undo/redo and branching (a new edit after undo discards
/// the redo branch as the preferred child moves to the new edit).
fn run_standalone(cx: &mut PropCx, script: MixedScript) {
    let initial = script.initial.clone();
    let mut editor = editor_with_initial(&initial, 1_000_000);
    let mut oracle = initial.clone();
    let mut undo_stack: Vec<String> = Vec::new();
    let mut redo_stack: Vec<String> = Vec::new();

    cx.collect(format!("ops:{}", script.ops.len() / 8));

    for (i, op) in script.ops.iter().enumerate() {
        match op {
            ScriptOp::Edit(edit) => {
                let len = char_count(&oracle);
                let (start, end, text) = resolve_op(edit, len);
                let noop = start == end && text.is_empty();
                let new_len = len - (end - start) + char_count(text);
                let cursor = (start + char_count(text)).min(new_len);
                let before = oracle.clone();
                let outcome = editor
                    .apply_replace_range(start..end, text, cursor_set(cursor), false)
                    .expect("resolved range is in bounds");
                prop_assert_eq!(
                    outcome.buffer_changed,
                    !noop,
                    "op {i} {edit:?}: buffer_changed must be !noop (noop={noop})"
                );
                if noop {
                    prop_assert_eq!(oracle, before, "noop must not change the oracle");
                    prop_assert_eq!(
                        editor.buffer().text(),
                        oracle.clone(),
                        "op {i} {edit:?}: noop changed the buffer"
                    );
                } else {
                    undo_stack.push(oracle.clone());
                    redo_stack.clear();
                    oracle_replace(&mut oracle, start, end, text);
                    prop_assert_eq!(
                        editor.buffer().text(),
                        oracle.clone(),
                        "op {i} {edit:?}: buffer diverged from oracle"
                    );
                    prop_assert_eq!(
                        editor.buffer().len_chars(),
                        char_count(&oracle),
                        "op {i} {edit:?}: char length diverged from oracle"
                    );
                }
            }
            ScriptOp::Undo => {
                prop_assert_eq!(
                    editor.can_undo(),
                    !undo_stack.is_empty(),
                    "op {i} Undo: can_undo disagreees with oracle history"
                );
                editor
                    .handle(EditorCommand::Undo)
                    .expect("undo never errors on a consistent editor");
                if let Some(prev) = undo_stack.pop() {
                    let cur = std::mem::replace(&mut oracle, prev);
                    redo_stack.push(cur);
                }
                prop_assert_eq!(
                    editor.buffer().text(),
                    oracle.clone(),
                    "op {i} Undo: buffer diverged from oracle"
                );
            }
            ScriptOp::Redo => {
                prop_assert_eq!(
                    editor.can_redo(),
                    !redo_stack.is_empty(),
                    "op {i} Redo: can_redo disagrees with oracle history"
                );
                editor
                    .handle(EditorCommand::Redo)
                    .expect("redo never errors on a consistent editor");
                if let Some(next) = redo_stack.pop() {
                    let cur = std::mem::replace(&mut oracle, next);
                    undo_stack.push(cur);
                }
                prop_assert_eq!(
                    editor.buffer().text(),
                    oracle.clone(),
                    "op {i} Redo: buffer diverged from oracle"
                );
            }
        }
    }

    editor.flush_undo_group();
    // A script may end mid-undo; bring the preferred redo chain to its tip
    // first so "final" is the tip text, then assert undo-all / redo-all.
    while editor.can_redo() {
        editor
            .handle(EditorCommand::Redo)
            .expect("redo to tip never errors");
        if let Some(next) = redo_stack.pop() {
            let cur = std::mem::replace(&mut oracle, next);
            undo_stack.push(cur);
        }
    }
    let final_text = oracle.clone();
    prop_assert_eq!(
        editor.buffer().text(),
        final_text.clone(),
        "redo-to-tip diverged from oracle"
    );

    let mut undo_steps = 0usize;
    while editor.can_undo() {
        editor
            .handle(EditorCommand::Undo)
            .expect("undo-all never errors");
        undo_steps += 1;
        prop_assert!(undo_steps <= 10_000, "undo-all did not terminate");
        if let Some(prev) = undo_stack.pop() {
            let cur = std::mem::replace(&mut oracle, prev);
            redo_stack.push(cur);
        }
    }
    prop_assert_eq!(undo_stack.len(), 0, "undo-all left oracle history behind");
    prop_assert_eq!(
        editor.buffer().text(),
        initial.clone(),
        "undo-all must restore the initial text"
    );
    prop_assert_eq!(editor.buffer().text(), oracle.clone());

    let mut redo_steps = 0usize;
    while editor.can_redo() {
        editor
            .handle(EditorCommand::Redo)
            .expect("redo-all never errors");
        redo_steps += 1;
        prop_assert!(redo_steps <= 10_000, "redo-all did not terminate");
        if let Some(next) = redo_stack.pop() {
            let cur = std::mem::replace(&mut oracle, next);
            undo_stack.push(cur);
        }
    }
    prop_assert_eq!(
        redo_steps,
        undo_steps,
        "redo-all step count must match undo-all"
    );
    prop_assert_eq!(
        editor.buffer().text(),
        final_text,
        "redo-all must reproduce the final text"
    );
    prop_assert_eq!(editor.buffer().text(), oracle.clone());
}

/// Groupable typing edits: all effective edits deterministically coalesce
/// into one undo transaction under a huge group window, and the endpoint
/// invariants still hold.
fn run_grouped(cx: &mut PropCx, script: EditScript) {
    let initial = script.initial.clone();
    let mut editor = editor_with_initial(&initial, 1_000_000);
    let mut oracle = initial.clone();
    let mut effective = 0usize;
    cx.collect(format!("ops:{}", script.ops.len() / 8));

    for (i, edit) in script.ops.iter().enumerate() {
        let len = char_count(&oracle);
        let (start, end, text) = resolve_op(edit, len);
        let noop = start == end && text.is_empty();
        let new_len = len - (end - start) + char_count(text);
        let cursor = (start + char_count(text)).min(new_len);
        let outcome = editor
            .apply_replace_range(start..end, text, cursor_set(cursor), true)
            .expect("resolved range is in bounds");
        prop_assert_eq!(
            outcome.buffer_changed,
            !noop,
            "op {i} {edit:?}: buffer_changed must be !noop (noop={noop})"
        );
        if !noop {
            oracle_replace(&mut oracle, start, end, text);
            effective += 1;
        }
        prop_assert_eq!(
            editor.buffer().text(),
            oracle.clone(),
            "op {i} {edit:?}: buffer diverged from oracle"
        );
        prop_assert_eq!(
            editor.buffer().len_chars(),
            char_count(&oracle),
            "op {i} {edit:?}: char length diverged from oracle"
        );
    }

    editor.flush_undo_group();
    let final_text = oracle.clone();

    let mut undo_steps = 0usize;
    while editor.can_undo() {
        editor
            .handle(EditorCommand::Undo)
            .expect("undo-all never errors");
        undo_steps += 1;
        prop_assert!(undo_steps <= 10_000, "undo-all did not terminate");
    }
    prop_assert_eq!(
        editor.buffer().text(),
        initial.clone(),
        "undo-all must restore the initial text"
    );
    prop_assert_eq!(
        undo_steps,
        usize::from(effective > 0),
        "all {effective} effective groupable edits must coalesce into one transaction"
    );

    let mut redo_steps = 0usize;
    while editor.can_redo() {
        editor
            .handle(EditorCommand::Redo)
            .expect("redo-all never errors");
        redo_steps += 1;
        prop_assert!(redo_steps <= 10_000, "redo-all did not terminate");
    }
    prop_assert_eq!(
        editor.buffer().text(),
        final_text,
        "redo-all must reproduce the final text"
    );
    prop_assert_eq!(
        redo_steps,
        undo_steps,
        "redo-all step count must match undo-all"
    );
}

#[tear_pbt::test(
    profile = "pr",
    seed = 20261217,
    failure_dir = "none",
    id = "kestrel-editor/tear/buffer_undo_standalone"
)]
#[ignore = "manual/nightly tear pilot (not a merge gate); run with -- --ignored"]
fn buffer_edits_and_undo_redo_match_string_oracle(cx: &mut PropCx, script: MixedScript) {
    run_standalone(cx, script);
}

#[tear_pbt::test(
    profile = "pr",
    seed = 20261218,
    failure_dir = "none",
    id = "kestrel-editor/tear/buffer_undo_grouped"
)]
#[ignore = "manual/nightly tear pilot (not a merge gate); run with -- --ignored"]
fn grouped_typing_edits_match_oracle_and_undo_redo_endpoints(cx: &mut PropCx, script: EditScript) {
    run_grouped(cx, script);
}
