//! Editor core: selections, multi-cursor editing, movement and the undo tree.
//!
//! The frame pipeline (issue #54) lives in [`view`] (the [`Editor`]
//! handle/command surface) and [`frame`] (viewport → encoded display
//! list): one `handle` edit is one undo-tree transaction, and one
//! `frame` call lays out only the visible rows.

/// Dirty tracking + external-change classification (issue #450).
pub mod dirty;

/// Pure editor-owned fold model (issue #741).
pub mod fold;

/// Composed display-row map and additive frame metadata (issue #741,
/// slice 3).
pub mod display;

pub mod movement;

pub use fold::{FoldAction, FoldKey, FoldState, InstalledFold, FOLD_LEVEL_ALL_OPEN};

/// Branching undo tree with transaction grouping and selection restore.
pub mod undo;

pub mod edit;

/// Frame production: visible-rows-only layout bridged to the encoded
/// display list, with gutter, selections, carets and highlights.
pub mod frame;

/// The editor view: `Editor::handle(command)` and `Editor::frame(viewport)`.
pub mod view;

pub use dirty::{ExternalChange, SavedFingerprint};
pub use display::{FrameFoldInfo, FrameInfo, FrameRowInfo};
pub use edit::{
    backspace, delete_forward, insert_newline, insert_newline_with_hook, insert_text, paste,
    replace_range, Edit, EditError, EditOutcome, NewlineContext, Transaction,
};
pub use frame::{FrameTheme, HighlightSpan, Viewport};

/// In-buffer find/replace over the rope (issue #55).
pub mod find;

pub use find::{
    add_next_occurrence, add_previous_occurrence, find_all, find_iter, find_next, find_prev,
    replace_all, replace_next, select_all_occurrences, FindError, FindIterator, FindMatch,
    FindOptions, ReplaceOutcome,
};
pub use kestrel_buffer::Buffer;
pub use view::{Editor, EditorCommand, EditorConfig, EditorUndoTree, HandleOutcome};

/// A selection in char offsets. "head" is where the cursor is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    pub anchor: usize,
    pub head: usize,
}

impl Selection {
    pub fn cursor(at: usize) -> Self {
        Self {
            anchor: at,
            head: at,
        }
    }
    pub fn start(&self) -> usize {
        self.anchor.min(self.head)
    }
    pub fn end(&self) -> usize {
        self.anchor.max(self.head)
    }
}

/// A sorted, non-overlapping set of selections (multi-cursor).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SelectionSet {
    selections: Vec<Selection>,
}

impl SelectionSet {
    /// Adds a selection, merging any it overlaps or touches.
    pub fn add(&mut self, sel: Selection) {
        self.selections.push(sel);
        self.selections.sort_by_key(|s| s.start());
        let mut merged: Vec<Selection> = Vec::with_capacity(self.selections.len());
        for s in self.selections.drain(..) {
            match merged.last_mut() {
                Some(last) if s.start() <= last.end() => {
                    let end = last.end().max(s.end());
                    *last = Selection {
                        anchor: last.start(),
                        head: end,
                    };
                }
                _ => merged.push(s),
            }
        }
        self.selections = merged;
    }

    pub fn as_slice(&self) -> &[Selection] {
        &self.selections
    }

    pub fn len(&self) -> usize {
        self.selections.len()
    }

    pub fn is_empty(&self) -> bool {
        self.selections.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlapping_selections_merge() {
        let mut set = SelectionSet::default();
        set.add(Selection {
            anchor: 10,
            head: 4,
        });
        set.add(Selection::cursor(20));
        set.add(Selection {
            anchor: 8,
            head: 12,
        });
        assert_eq!(set.len(), 2);
        assert_eq!(
            set.as_slice()[0],
            Selection {
                anchor: 4,
                head: 12
            }
        );
        assert_eq!(set.as_slice()[1], Selection::cursor(20));
    }
}
