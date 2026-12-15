//! Fuzz target for the branching undo tree (`kestrel-editor::undo`).
//!
//! Drives a generic [`UndoTree`] with tiny retention caps (so the prune
//! paths run constantly) and derived record / undo / redo / jump /
//! explicit-transaction operations against a `Vec<char>` document model.
//! Step edits returned by the tree are applied to the model in order;
//! the headline invariant is that an undo step followed by redo (and a
//! full undo-drain followed by a full redo-drain) restores the exact
//! document. Garbage node ids are fed to every query and jump entry
//! point. Timestamps are deliberately sometimes non-monotonic.
//!
//! Run: `cargo fuzz run undo_tree` (requires nightly + cargo-fuzz).

#![no_main]

use kestrel_editor::undo::{Edit, NodeId, RecordOptions, Step, UndoConfig, UndoTree};
use libfuzzer_sys::fuzz_target;
use std::ops::Range;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Replace {
    range: Range<usize>,
    text: Vec<char>,
    replaced: Vec<char>,
}

impl Edit for Replace {
    fn invert(&self) -> Self {
        Self {
            range: self.range.start..self.range.start + self.text.len(),
            text: self.replaced.clone(),
            replaced: self.text.clone(),
        }
    }
}

fn apply(doc: &mut Vec<char>, edit: &Replace) {
    assert!(edit.range.end <= doc.len(), "step edit in bounds: {edit:?} doc {doc:?}");
    let removed: Vec<char> = doc.splice(edit.range.clone(), edit.text.iter().copied()).collect();
    assert_eq!(removed, edit.replaced, "edit replaced-text bookkeeping");
}

fn apply_step(doc: &mut Vec<char>, step: &Step<Replace, usize>) {
    for edit in &step.edits {
        apply(doc, edit);
    }
}

fn byte_at(data: &[u8], i: usize) -> usize {
    usize::from(data[i % data.len()])
}

/// Applies one derived edit to the model and records it in the tree
/// (already-applied, per the tree's contract).
fn record_one(
    tree: &mut UndoTree<Replace, usize>,
    doc: &mut Vec<char>,
    data: &[u8],
    alphabet: &[char],
    step: usize,
    tx_open: bool,
) {
    let start = if doc.is_empty() {
        0
    } else {
        byte_at(data, step * 19 + 5) % (doc.len() + 1)
    };
    let count = byte_at(data, step * 23 + 7) % 4;
    let end = (start + count).min(doc.len());
    let take = byte_at(data, step * 29 + 11) % 4;
    let text: Vec<char> = (0..take)
        .map(|i| alphabet[(step + i) % alphabet.len()])
        .collect();
    let edit = Replace {
        range: start..end,
        text,
        replaced: doc[start..end].to_vec(),
    };
    let selection_after = edit.range.start + edit.text.len();
    apply(doc, &edit);
    if tx_open {
        assert!(
            tree.record_in_transaction(edit, selection_after, step as u64 * 7).is_ok(),
            "record into open transaction"
        );
    } else {
        let options = match step % 3 {
            0 => RecordOptions::typing(),
            1 => RecordOptions::standalone(),
            _ => RecordOptions::typing_after_jump(),
        };
        // Timestamps sometimes go backwards on purpose.
        let at_ms = byte_at(data, step * 41 + 17) as u64 * 13;
        assert!(
            tree.record(edit, 0, selection_after, at_ms, options).is_ok(),
            "record"
        );
    }
}

fuzz_target!(|data: &[u8]| {
    if data.len() < 16 {
        return;
    }
    let initial: Vec<char> = String::from_utf8_lossy(&data[8..]).chars().take(128).collect();
    let mut alphabet: Vec<char> = String::from_utf8_lossy(&data[8..]).chars().take(16).collect();
    if alphabet.is_empty() {
        alphabet.push('x');
    }
    let mut doc = initial.clone();
    let config = UndoConfig::new(
        1 + byte_at(data, 1) % 8,
        1 + byte_at(data, 2) % 24,
        u64::from(data[3]).min(1000),
    );
    let mut tree = UndoTree::<Replace, usize>::with_config(0, config);
    let mut tx_open = false;

    for step in 0..96 {
        if doc.len() > 4096 {
            break;
        }
        match byte_at(data, step * 37 + 13) % 10 {
            0..=4 => record_one(&mut tree, &mut doc, data, &alphabet, step, tx_open),
            5 => {
                if tx_open {
                    assert!(tree.end_transaction(step as u64).is_ok());
                    tx_open = false;
                }
                let snapshot = doc.clone();
                if let Some(done) = tree.undo() {
                    apply_step(&mut doc, &done);
                    if let Some(redo) = tree.redo() {
                        apply_step(&mut doc, &redo);
                        assert_eq!(doc, snapshot, "undo+redo restores");
                    }
                }
            }
            6 => {
                if tx_open {
                    assert!(tree.end_transaction(step as u64).is_ok());
                    tx_open = false;
                }
                if let Some(done) = tree.redo() {
                    apply_step(&mut doc, &done);
                }
            }
            7 => {
                if !tx_open {
                    assert!(tree.begin_transaction(0, step as u64).is_ok());
                    tx_open = true;
                    record_one(&mut tree, &mut doc, data, &alphabet, step, true);
                } else if byte_at(data, step) % 2 == 0 {
                    assert!(tree.end_transaction(step as u64).is_ok());
                    tx_open = false;
                } else {
                    let edits = tree.abort_transaction().expect("transaction open");
                    for edit in edits.iter().rev() {
                        apply(&mut doc, &edit.invert());
                    }
                    tx_open = false;
                }
            }
            8 => {
                if tx_open {
                    assert!(tree.end_transaction(step as u64).is_ok());
                    tx_open = false;
                }
                // jump_to commits any pending typing group first, which
                // moves `current`; flush so `home` below is the true
                // current node and jump_to(home) is a genuine no-op.
                tree.flush_pending();
                let ids: [NodeId; 5] = [
                    0,
                    tree.current_node(),
                    tree.root_node(),
                    u64::MAX,
                    byte_at(data, step * 43 + 19) as u64,
                ];
                for id in ids {
                    let _ = tree.parent_of(id);
                    let _ = tree.contains(id);
                    let _ = tree.node_info(id);
                    let _ = tree.transaction(id);
                    let _ = tree.children_of(id);
                    let _ = tree.selection_at(id);
                    let _ = tree.path_from_root(id);
                    if tree.contains(id) {
                        let home = tree.current_node();
                        let snapshot = doc.clone();
                        if let Ok(done) = tree.jump_to(id) {
                            apply_step(&mut doc, &done);
                            if let Ok(back) = tree.jump_to(home) {
                                apply_step(&mut doc, &back);
                            }
                            assert_eq!(doc, snapshot, "jump away and back restores");
                            assert_eq!(tree.current_node(), home);
                        }
                    }
                }
            }
            _ => {
                if tx_open {
                    assert!(tree.end_transaction(step as u64).is_ok());
                    tx_open = false;
                }
                let _ = tree.history();
                let _ = tree.node_at_or_before_time(byte_at(data, step * 47) as u64);
                let _ = tree.flush_pending();
                if let Some(done) = tree.jump_earlier() {
                    apply_step(&mut doc, &done);
                }
                if let Some(done) = tree.jump_later() {
                    apply_step(&mut doc, &done);
                }
                if let Some(done) = tree.jump_to_time(byte_at(data, step * 53) as u64) {
                    apply_step(&mut doc, &done);
                }
            }
        }
    }

    if tx_open {
        let _ = tree.end_transaction(9999);
    }
    tree.flush_pending();

    // Drain to the floor (which may be short of the initial text when
    // pruning converted the oldest transactions into an un-undoable
    // root), then jump back to the snapshot node: that must restore the
    // exact document. (A redo-drain alone is not the inverse when the
    // snapshot node is the floor itself: redo follows the preferred
    // branch downwards, away from it.)
    let snapshot = doc.clone();
    let snapshot_node = tree.current_node();
    let mut guard = 0;
    while let Some(done) = tree.undo() {
        apply_step(&mut doc, &done);
        guard += 1;
        assert!(guard <= 4096, "undo drain terminates");
    }
    let mut guard = 0;
    while let Some(done) = tree.redo() {
        apply_step(&mut doc, &done);
        guard += 1;
        assert!(guard <= 4096, "redo drain terminates");
    }
    if tree.contains(snapshot_node) {
        if let Ok(done) = tree.jump_to(snapshot_node) {
            apply_step(&mut doc, &done);
            assert_eq!(doc, snapshot, "jump back to snapshot node restores");
        }
    }
});
