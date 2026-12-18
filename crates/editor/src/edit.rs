//! Multi-cursor editing as a single transaction.
//!
//! Every operation in this module applies one logical edit (typing, a
//! deletion, a paste, a newline) at every selection, as one atomic unit:
//!
//! 1. Selections are normalised and validated against the pre-edit buffer.
//!    If any selection is out of bounds the operation fails and the buffer
//!    is left untouched.
//! 2. One planned replacement per selection is computed from the pre-edit
//!    buffer, so per-cursor text (paste lines, newline indent) never depends
//!    on earlier cursors' edits.
//! 3. The planned replacements are applied to the buffer from the last
//!    selection to the first, so applying one never invalidates the offsets
//!    of the ones still pending.
//! 4. A [`Transaction`] is returned holding the forward edits, their
//!    inverses, and the selections before and after — everything the undo
//!    system needs to undo and redo this operation as a unit.
//!
//! All offsets are char offsets, matching [`Selection`] and
//! [`Buffer::len_chars`].

use std::fmt;
use std::ops::Range;

use imara_diff::{Algorithm, Diff, InternedInput};

use crate::fold::FoldState;
use crate::movement::{next_grapheme, prev_grapheme};
use crate::{Buffer, Selection, SelectionSet};

/// One primitive replacement: substitute `text` for the chars in `range`.
///
/// Coordinates are relative to the buffer state the edit is applied to:
/// forward edits use pre-edit coordinates, inverse edits use post-edit
/// coordinates (see [`Transaction`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edit {
    /// Char range being replaced, relative to the pre-edit buffer.
    pub range: Range<usize>,
    /// Text the range is replaced with (possibly empty, for a deletion).
    pub text: String,
}

impl Edit {
    /// Creates an edit replacing `range` with `text`.
    pub fn new(range: Range<usize>, text: impl Into<String>) -> Self {
        Self {
            range,
            text: text.into(),
        }
    }

    /// Number of chars inserted by this edit.
    pub fn inserted_chars(&self) -> usize {
        self.text.chars().count()
    }

    /// Number of chars removed by this edit. Saturates at 0 for a
    /// reversed range instead of underflowing: `Edit` is a plain data
    /// holder, and a malformed hand-built edit must not panic here.
    pub fn removed_chars(&self) -> usize {
        self.range.end.saturating_sub(self.range.start)
    }
}

/// The result of one multi-cursor operation: a single undoable unit.
///
/// `edits` are in ascending pre-edit coordinates and never overlap;
/// `inverse_edits` are in ascending post-edit coordinates and restore the
/// original text when applied (in any order, last-first internally).
/// [`Transaction::inverse`] swaps the two directions for undo/redo stacks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transaction {
    edits: Vec<Edit>,
    inverse_edits: Vec<Edit>,
    before: SelectionSet,
    after: SelectionSet,
}

impl Transaction {
    /// Forward edits, in ascending pre-edit coordinates.
    pub fn edits(&self) -> &[Edit] {
        &self.edits
    }

    /// Inverse edits, in ascending post-edit coordinates.
    pub fn inverse_edits(&self) -> &[Edit] {
        &self.inverse_edits
    }

    /// Normalised selections before the operation.
    pub fn selections_before(&self) -> &SelectionSet {
        &self.before
    }

    /// Selections after the operation (collapsed cursors, merged).
    pub fn selections_after(&self) -> &SelectionSet {
        &self.after
    }

    /// Whether the operation changed no text (e.g. backspace at offset 0,
    /// or no selections).
    pub fn is_empty(&self) -> bool {
        self.edits.is_empty()
    }

    /// The transaction that undoes this one. Applying it to the post-edit
    /// buffer restores the pre-edit text; its own inverse redoes the edit.
    pub fn inverse(self) -> Self {
        Self {
            edits: self.inverse_edits,
            inverse_edits: self.edits,
            before: self.after,
            after: self.before,
        }
    }

    /// Applies the forward edits to `buffer`.
    ///
    /// The buffer must hold the pre-edit text (e.g. the state restored by
    /// [`Transaction::apply_inverse`]); this is the redo path. Operations
    /// in this module have already applied their transaction to the buffer
    /// they were given, so callers should not apply it again to that buffer.
    pub fn apply(&self, buffer: &mut Buffer) {
        apply_edits(buffer, &self.edits);
    }

    /// Applies the inverse edits, restoring the pre-edit text into `buffer`.
    ///
    /// The buffer must hold the post-edit text; this is the undo path.
    pub fn apply_inverse(&self, buffer: &mut Buffer) {
        apply_edits(buffer, &self.inverse_edits);
    }
}

/// The multi-cursor [`Transaction`] is the undoable unit of
/// [`crate::undo::UndoTree`]: one recorded transaction is exactly one
/// undo step, no matter how many cursors it touched.
///
/// A lone [`Edit`] cannot implement [`crate::undo::Edit`] — its inverse
/// needs the deleted text, which only the transaction captured — so the
/// tree is instantiated as `UndoTree<Transaction, SelectionSet>` (the
/// editor view's `EditorUndoTree`). Inverting swaps forward and inverse
/// edits via [`Transaction::inverse`]; applying an inverted transaction
/// with [`Transaction::apply`] performs the undo, and applying the
/// original performs the redo. Consecutive typing transactions may
/// still group into one tree node under the tree's grouping rules, but
/// each transaction always applies and reverts atomically.
impl crate::undo::Edit for Transaction {
    fn invert(&self) -> Self {
        self.clone().inverse()
    }
}

fn apply_edits(buffer: &mut Buffer, edits: &[Edit]) {
    // Last-to-first keeps every not-yet-applied edit's offsets valid.
    for edit in edits.iter().rev() {
        buffer.replace(edit.range.clone(), &edit.text);
    }
}

/// Outcome of a multi-cursor operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditOutcome {
    /// Selections to display after the operation.
    pub selections: SelectionSet,
    /// The single transaction describing the whole operation, for undo.
    pub transaction: Transaction,
}

/// Why a multi-cursor operation was rejected. On error the buffer and its
/// version are guaranteed untouched: validation happens before any edit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditError {
    /// A selection extends past the end of the buffer.
    SelectionOutOfBounds {
        /// The first offending offset.
        offset: usize,
        /// Buffer length in chars when the operation was attempted.
        len_chars: usize,
    },
}

impl fmt::Display for EditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EditError::SelectionOutOfBounds { offset, len_chars } => write!(
                f,
                "selection offset {offset} is past the end of the buffer ({len_chars} chars)"
            ),
        }
    }
}

impl std::error::Error for EditError {}

/// Context handed to a newline indent hook, computed from the pre-edit
/// buffer for one selection.
#[derive(Debug, Clone, Copy)]
pub struct NewlineContext<'a> {
    /// The buffer as it was before the newline operation.
    pub buffer: &'a Buffer,
    /// Char offset at which the newline will be inserted (selection start).
    pub offset: usize,
    /// Full text of the line containing `offset`, without its line break.
    pub line: &'a str,
    /// Leading spaces/tabs of that line (a prefix of `line`).
    pub line_indent: &'a str,
    /// Char column of `offset` within `line` (chars since the line start).
    pub column: usize,
}

/// One selection's planned replacement, in pre-edit coordinates.
#[derive(Debug)]
struct Planned {
    range: Range<usize>,
    replacement: String,
    /// Chars from `range.start` to the resulting cursor, within the
    /// replacement text.
    cursor_after: usize,
}

/// Sorts by start and merges overlapping/touching selections — the same
/// normalisation [`SelectionSet::add`] applies, in one O(n log n) pass.
fn normalize(selections: &SelectionSet) -> Vec<Selection> {
    let mut sorted: Vec<Selection> = selections.as_slice().to_vec();
    sorted.sort_by_key(|s| (s.start(), s.end()));
    let mut merged: Vec<Selection> = Vec::with_capacity(sorted.len());
    for sel in sorted {
        match merged.last_mut() {
            Some(last) if sel.start() <= last.end() => {
                let end = last.end().max(sel.end());
                *last = Selection {
                    anchor: last.start(),
                    head: end,
                };
            }
            _ => merged.push(sel),
        }
    }
    merged
}

fn validate(buffer: &Buffer, selections: &[Selection]) -> Result<(), EditError> {
    let len_chars = buffer.len_chars();
    for sel in selections {
        if sel.end() > len_chars {
            return Err(EditError::SelectionOutOfBounds {
                offset: sel.end(),
                len_chars,
            });
        }
    }
    Ok(())
}

/// Executes planned edits (one per normalised selection, ascending and
/// non-overlapping in pre-edit coordinates) and builds the transaction.
fn execute(buffer: &mut Buffer, before: Vec<Selection>, planned: Vec<Planned>) -> EditOutcome {
    debug_assert_eq!(before.len(), planned.len());
    debug_assert!(
        planned
            .windows(2)
            .all(|w| w[0].range.end <= w[1].range.start),
        "planned ranges must be ascending and non-overlapping"
    );

    let mut edits = Vec::with_capacity(planned.len());
    let mut inverse_edits = Vec::with_capacity(planned.len());
    let mut cursors: Vec<Selection> = Vec::with_capacity(planned.len());
    // Net char delta from all edits before the current one.
    let mut shift: i64 = 0;

    // Capture every deleted string and cursor position from the pre-edit
    // buffer first; nothing is mutated until all edits are known.
    for plan in planned {
        let deleted_len = plan.range.end - plan.range.start;
        let inserted_len = plan.replacement.chars().count();
        if deleted_len > 0 || inserted_len > 0 {
            let deleted = if deleted_len > 0 {
                buffer.slice(plan.range.clone())
            } else {
                String::new()
            };
            inverse_edits.push(Edit {
                range: ((plan.range.start as i64 + shift) as usize)
                    ..((plan.range.start as i64 + shift) as usize + inserted_len),
                text: deleted,
            });
            edits.push(Edit {
                range: plan.range.clone(),
                text: plan.replacement,
            });
        }
        let at = plan.range.start as i64 + shift + plan.cursor_after as i64;
        cursors.push(Selection::cursor(at as usize));
        shift += inserted_len as i64 - deleted_len as i64;
    }

    apply_edits(buffer, &edits);

    // Cursors are ascending; collapse duplicates produced when adjacent
    // deletions land two cursors on the same offset.
    let mut after_selections: Vec<Selection> = Vec::with_capacity(cursors.len());
    for cursor in cursors {
        match after_selections.last() {
            Some(last) if cursor.start() <= last.end() => {}
            _ => after_selections.push(cursor),
        }
    }

    let before_set = SelectionSet { selections: before };
    let after_set = SelectionSet {
        selections: after_selections,
    };
    EditOutcome {
        selections: after_set.clone(),
        transaction: Transaction {
            edits,
            inverse_edits,
            before: before_set,
            after: after_set,
        },
    }
}

/// Applies one replacement text per range as a single transaction
/// (crate-internal; the find/replace engine in [`crate::find`] builds on
/// this so replace-one/replace-all undo as one multi-cursor step).
///
/// Preconditions (guaranteed by callers in this crate): `texts` is parallel
/// to `ranges`, ranges are ascending and non-overlapping in pre-edit
/// coordinates, and `before` is the normalised selection set those ranges
/// came from. Out-of-bounds ranges are rejected without touching the
/// buffer, matching [`prepare`]'s contract.
pub(crate) fn replace_ranges(
    buffer: &mut Buffer,
    ranges: &[Range<usize>],
    texts: &[String],
    before: Vec<Selection>,
) -> Result<EditOutcome, EditError> {
    debug_assert_eq!(ranges.len(), texts.len(), "one replacement text per range");
    debug_assert!(
        ranges.windows(2).all(|w| w[0].end <= w[1].start),
        "ranges must be ascending and non-overlapping"
    );
    let len_chars = buffer.len_chars();
    for range in ranges {
        if range.end > len_chars {
            return Err(EditError::SelectionOutOfBounds {
                offset: range.end,
                len_chars,
            });
        }
    }
    if ranges.len() != texts.len() {
        return Err(EditError::SelectionOutOfBounds {
            offset: ranges.last().map_or(0, |range| range.end),
            len_chars,
        });
    }
    let planned = ranges
        .iter()
        .zip(texts)
        .map(|(range, text)| Planned {
            range: range.clone(),
            replacement: text.clone(),
            cursor_after: text.chars().count(),
        })
        .collect();
    Ok(execute(buffer, before, planned))
}

/// One contiguous changed byte span between two texts.
///
/// `old` is the byte range replaced in the old text; `new` is the byte
/// range from the new text that replaces it. Offsets are always on
/// UTF-8 char boundaries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffHunk {
    /// Byte range replaced in the old text.
    pub old: Range<usize>,
    /// Byte range from the new text replacing `old`.
    pub new: Range<usize>,
}

/// Minimal hunk-level byte diff transforming `old` into `new` (issue
/// #741, slice 7): separated edits become separate hunks rather than
/// one coarse changed middle, so folds between them keep their identity.
///
/// The common byte prefix/suffix is trimmed first (at char boundaries)
/// and the middle is diffed by char tokens with `imara-diff`'s Myers
/// algorithm. A single changed span therefore returns one hunk; two
/// changes with untouched text between return two hunks. Ranges are
/// ascending, non-overlapping and char-aligned.
pub fn diff_hunks(old: &str, new: &str) -> Vec<DiffHunk> {
    if old == new {
        return Vec::new();
    }
    let old_bytes = old.as_bytes();
    let new_bytes = new.as_bytes();
    let limit = old_bytes.len().min(new_bytes.len());
    let mut prefix = 0usize;
    while prefix < limit && old_bytes[prefix] == new_bytes[prefix] {
        prefix += 1;
    }
    while prefix > 0 && !(old.is_char_boundary(prefix) && new.is_char_boundary(prefix)) {
        prefix -= 1;
    }
    let max_suffix = (old_bytes.len() - prefix).min(new_bytes.len() - prefix);
    let mut suffix = 0usize;
    while suffix < max_suffix
        && old_bytes[old_bytes.len() - 1 - suffix] == new_bytes[new_bytes.len() - 1 - suffix]
    {
        suffix += 1;
    }
    while suffix > 0
        && !(old.is_char_boundary(old_bytes.len() - suffix)
            && new.is_char_boundary(new_bytes.len() - suffix))
    {
        suffix -= 1;
    }
    let old_end = old_bytes.len() - suffix;
    let new_end = new_bytes.len() - suffix;
    if prefix == old_end || prefix == new_end {
        return vec![DiffHunk {
            old: prefix..old_end,
            new: prefix..new_end,
        }];
    }
    let old_mid = &old[prefix..old_end];
    let new_mid = &new[prefix..new_end];
    let mut input: InternedInput<char> = InternedInput::default();
    input.reserve(old_mid.len() as u32, new_mid.len() as u32);
    input.update_before(old_mid.chars());
    input.update_after(new_mid.chars());
    let diff = Diff::compute(Algorithm::Myers, &input);
    let old_offsets: Vec<usize> = old_mid
        .char_indices()
        .map(|(offset, _)| offset)
        .chain(std::iter::once(old_mid.len()))
        .collect();
    let new_offsets: Vec<usize> = new_mid
        .char_indices()
        .map(|(offset, _)| offset)
        .chain(std::iter::once(new_mid.len()))
        .collect();
    let mut hunks: Vec<DiffHunk> = Vec::new();
    for hunk in diff.hunks() {
        let old = prefix + old_offsets[hunk.before.start as usize]
            ..prefix + old_offsets[hunk.before.end as usize];
        let new = prefix + new_offsets[hunk.after.start as usize]
            ..prefix + new_offsets[hunk.after.end as usize];
        if let Some(last) = hunks.last_mut() {
            if last.old.end == old.start && last.new.end == new.start {
                last.old.end = old.end;
                last.new.end = new.end;
                continue;
            }
        }
        hunks.push(DiffHunk { old, new });
    }
    hunks
}

/// Remaps a fold snapshot through a whole-buffer text replacement
/// `old_text` -> `new_text` using [`diff_hunks`], applying the hunks
/// last-to-first with the same per-hunk coordinates and line closure as
/// `Editor::after_transaction` (issue #741, slice 7). This keeps the Vim
/// snapshot's fold keys in lockstep with the editor's installed ranges
/// even when one feed makes several separated changes.
pub fn remap_fold_text_change(state: &mut FoldState, old_text: &str, new_text: &str) {
    if state.ranges().is_empty() || old_text == new_text {
        return;
    }
    let hunks = diff_hunks(old_text, new_text);
    let mut work = old_text.to_owned();
    for hunk in hunks.iter().rev() {
        let old_newlines = old_text.as_bytes()[hunk.old.clone()]
            .iter()
            .filter(|&&byte| byte == b'\n')
            .count();
        let replacement = &new_text[hunk.new.clone()];
        let new_newlines = replacement
            .as_bytes()
            .iter()
            .filter(|&&byte| byte == b'\n')
            .count();
        let line_delta = new_newlines as isize - old_newlines as isize;
        work.replace_range(hunk.old.clone(), replacement);
        state.remap_edit(hunk.old.clone(), replacement.len(), line_delta, &|byte| {
            let end = byte.min(work.len());
            work.as_bytes()[..end]
                .iter()
                .filter(|&&b| b == b'\n')
                .count()
        });
    }
}

/// Replaces one char `range` with `text` as a single-edit transaction
/// carrying explicit before/after selection sets (issue #205).
///
/// This is the bridge primitive for engines that own their own text
/// model (the Vim replay engine): the caller computes the minimal
/// diff against the buffer and the selections the new state needs,
/// and undoing the edit restores both the old text and `before` —
/// unlike staging the range as a selection and typing over it, which
/// would record the staged selection as the undo restore point.
///
/// Reversed or out-of-bounds ranges are rejected without touching
/// the buffer. An empty range with empty text is a no-op transaction.
pub fn replace_range(
    buffer: &mut Buffer,
    range: Range<usize>,
    text: &str,
    before: &SelectionSet,
    after: SelectionSet,
) -> Result<EditOutcome, EditError> {
    if range.start > range.end {
        return Err(EditError::SelectionOutOfBounds {
            offset: range.start,
            len_chars: buffer.len_chars(),
        });
    }
    // execute pairs each planned edit with one before-selection, so
    // hand it a synthetic selection for this single range (the find
    // replace_next pattern), then restore the caller's full before
    // set on the transaction: undo must bring back every pre-edit
    // selection (e.g. a block-visual multi-cursor), not one cursor.
    let mut outcome = replace_ranges(
        buffer,
        std::slice::from_ref(&range),
        &[text.to_owned()],
        vec![Selection {
            anchor: range.start,
            head: range.end,
        }],
    )?;
    outcome.transaction.before = before.clone();
    outcome.transaction.after = after.clone();
    outcome.selections = after;
    Ok(outcome)
}

/// Replaces multiple disjoint hunks in ascending pre-edit coordinates as
/// one transaction carrying explicit before/after selection sets (the
/// multi-hunk counterpart of [`replace_range`] used by the Vim bridge and
/// fold remapping).
///
/// Each hunk range is validated (ordered, non-overlapping, in bounds)
/// before any mutation; on error the buffer is left untouched. Empty
/// no-op hunks (empty range with empty text) are ignored like in
/// [`execute`].
pub(crate) fn replace_hunks(
    buffer: &mut Buffer,
    hunks: &[Edit],
    before: SelectionSet,
    after: SelectionSet,
) -> Result<EditOutcome, EditError> {
    let len_chars = buffer.len_chars();
    let mut prev_end = 0usize;
    for hunk in hunks {
        if hunk.range.start > hunk.range.end {
            return Err(EditError::SelectionOutOfBounds {
                offset: hunk.range.start,
                len_chars,
            });
        }
        if hunk.range.end > len_chars {
            return Err(EditError::SelectionOutOfBounds {
                offset: hunk.range.end,
                len_chars,
            });
        }
        if hunk.range.start < prev_end {
            return Err(EditError::SelectionOutOfBounds {
                offset: hunk.range.start,
                len_chars,
            });
        }
        prev_end = hunk.range.end;
    }
    let mut edits = Vec::with_capacity(hunks.len());
    let mut inverse_edits = Vec::with_capacity(hunks.len());
    let mut shift: i64 = 0;
    for hunk in hunks {
        let deleted_len = hunk.removed_chars();
        let inserted_len = hunk.inserted_chars();
        if deleted_len == 0 && inserted_len == 0 {
            continue;
        }
        let deleted = if deleted_len > 0 {
            buffer.slice(hunk.range.clone())
        } else {
            String::new()
        };
        let start = (hunk.range.start as i64 + shift) as usize;
        inverse_edits.push(Edit {
            range: start..start + inserted_len,
            text: deleted,
        });
        edits.push(Edit {
            range: hunk.range.clone(),
            text: hunk.text.clone(),
        });
        shift += inserted_len as i64 - deleted_len as i64;
    }
    apply_edits(buffer, &edits);
    Ok(EditOutcome {
        selections: after.clone(),
        transaction: Transaction {
            edits,
            inverse_edits,
            before,
            after,
        },
    })
}

/// Replaces the transaction's after-selections (and the outcome's
/// display selections) after the caller has snapped them to the
/// editor's visibility invariant.
pub(crate) fn set_selections_after(outcome: &mut EditOutcome, after: SelectionSet) {
    outcome.transaction.after = after.clone();
    outcome.selections = after;
}

/// Replaces the transaction's before-selections, leaving its
/// after-selections (and the outcome's display selections) as built.
///
/// The find/replace engine builds its transaction with one
/// before-selection per match (undo on a bare buffer restores the
/// matched ranges); the editor view retargets it to the selections
/// in effect before the replace, so undoing a replace restores the
/// user's cursor instead of selecting every replaced match.
pub(crate) fn set_before_selections(outcome: &mut EditOutcome, before: SelectionSet) {
    outcome.transaction.before = before;
}

fn prepare(buffer: &Buffer, selections: &SelectionSet) -> Result<Vec<Selection>, EditError> {
    let normalized = normalize(selections);
    validate(buffer, &normalized)?;
    Ok(normalized)
}

/// Replaces every selection with `text`, leaving a cursor right after the
/// inserted text at each site.
///
/// # Example
///
/// ```
/// use kestrel_editor::{insert_text, Buffer, Selection, SelectionSet};
///
/// let mut buffer = Buffer::from_text("a b");
/// let mut selections = SelectionSet::default();
/// selections.add(Selection::cursor(0));
/// selections.add(Selection::cursor(2));
/// let outcome = insert_text(&mut buffer, &selections, "x").unwrap();
/// assert_eq!(buffer.text(), "xa xb");
/// assert_eq!(outcome.selections.len(), 2);
/// ```
pub fn insert_text(
    buffer: &mut Buffer,
    selections: &SelectionSet,
    text: &str,
) -> Result<EditOutcome, EditError> {
    let normalized = prepare(buffer, selections)?;
    let inserted = text.chars().count();
    let planned = normalized
        .iter()
        .map(|sel| Planned {
            range: sel.start()..sel.end(),
            replacement: text.to_owned(),
            cursor_after: inserted,
        })
        .collect();
    Ok(execute(buffer, normalized, planned))
}

/// Splits clipboard text into lines on CRLF, LF or CR breaks, matching
/// [`str::lines`] semantics (a trailing break is a terminator, not an
/// extra empty line) plus the lone-CR breaks `str::lines` misses.
fn paste_lines(clipboard: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut rest = clipboard;
    while !rest.is_empty() {
        match rest.find(['\r', '\n']) {
            Some(i) => {
                lines.push(&rest[..i]);
                let after = &rest[i..];
                rest = after.strip_prefix("\r\n").unwrap_or_else(|| &after[1..]);
            }
            None => {
                lines.push(rest);
                break;
            }
        }
    }
    lines
}

/// Pastes `clipboard` at every selection.
///
/// When there is more than one selection and the clipboard holds exactly
/// one line per selection, each selection receives its own line (a trailing
/// newline on the clipboard is a terminator, not an extra empty line;
/// CRLF, LF and CR line endings are accepted). Otherwise the whole
/// clipboard is pasted verbatim at every selection — including a single
/// selection, where a trailing newline is preserved.
pub fn paste(
    buffer: &mut Buffer,
    selections: &SelectionSet,
    clipboard: &str,
) -> Result<EditOutcome, EditError> {
    let normalized = prepare(buffer, selections)?;
    let lines = paste_lines(clipboard);
    let distribute = normalized.len() > 1 && lines.len() == normalized.len();
    let planned = normalized
        .iter()
        .enumerate()
        .map(|(i, sel)| {
            let text = if distribute { lines[i] } else { clipboard };
            Planned {
                range: sel.start()..sel.end(),
                replacement: text.to_owned(),
                cursor_after: text.chars().count(),
            }
        })
        .collect();
    Ok(execute(buffer, normalized, planned))
}

/// Text window around `pos` for grapheme-boundary lookups: the previous
/// line plus the line containing `pos`, returned with its char start.
///
/// The previous line is included so backspace at a line start can delete
/// the preceding line break. Grapheme clusters never span a line break
/// (breaks are controls; the CRLF pair lies inside one line's range), so
/// boundaries computed inside this window match document boundaries.
fn grapheme_window(buffer: &Buffer, pos: usize) -> (usize, String) {
    let line_idx = buffer.line_of_char(pos);
    let window_start = buffer.line_start_char(line_idx.saturating_sub(1));
    let window_end = buffer.line_range_char(line_idx).end;
    (window_start, buffer.slice(window_start..window_end))
}

/// Collapsed-cursor deletion ranges may overlap when two cursors sit
/// inside the same grapheme cluster (both reach back to the cluster
/// start). Clamp each range start to the previous range's end so the
/// ascending, non-overlapping invariant `execute` requires always
/// holds; ranges from non-empty selections are already disjoint after
/// normalisation and pass through unchanged.
fn clamp_overlapping_starts(planned: &mut [Planned]) {
    let mut prev_end = 0usize;
    for plan in planned.iter_mut() {
        if plan.range.start < prev_end {
            plan.range.start = prev_end;
        }
        prev_end = plan.range.end;
    }
}

/// Deletes each non-empty selection, or the grapheme cluster before each
/// cursor. A cursor at offset 0 deletes nothing. Cursors land where the
/// deleted text started; cursors that deletions bring together merge
/// into one.
pub fn backspace(buffer: &mut Buffer, selections: &SelectionSet) -> Result<EditOutcome, EditError> {
    let normalized = prepare(buffer, selections)?;
    let mut planned: Vec<Planned> = normalized
        .iter()
        .map(|sel| {
            let range = if sel.start() < sel.end() {
                sel.start()..sel.end()
            } else if sel.start() > 0 {
                let (window_start, window) = grapheme_window(buffer, sel.start());
                let boundary = prev_grapheme(&window, sel.start() - window_start);
                window_start + boundary..sel.start()
            } else {
                sel.start()..sel.start()
            };
            Planned {
                range,
                replacement: String::new(),
                cursor_after: 0,
            }
        })
        .collect();
    clamp_overlapping_starts(&mut planned);
    Ok(execute(buffer, normalized, planned))
}

/// Deletes each non-empty selection, or the grapheme cluster after each
/// cursor. A cursor at the end of the buffer deletes nothing. Cursors
/// land where the deleted text started; cursors that deletions bring
/// together merge.
pub fn delete_forward(
    buffer: &mut Buffer,
    selections: &SelectionSet,
) -> Result<EditOutcome, EditError> {
    let len_chars = buffer.len_chars();
    let normalized = prepare(buffer, selections)?;
    let mut planned: Vec<Planned> = normalized
        .iter()
        .map(|sel| {
            let range = if sel.start() < sel.end() {
                sel.start()..sel.end()
            } else if sel.start() < len_chars {
                let (window_start, window) = grapheme_window(buffer, sel.start());
                let boundary = next_grapheme(&window, sel.start() - window_start);
                sel.start()..window_start + boundary
            } else {
                sel.start()..sel.start()
            };
            Planned {
                range,
                replacement: String::new(),
                cursor_after: 0,
            }
        })
        .collect();
    clamp_overlapping_starts(&mut planned);
    Ok(execute(buffer, normalized, planned))
}

/// Inserts a newline at every selection, followed by the indentation of the
/// line the selection starts on. The cursor lands after that indentation.
pub fn insert_newline(
    buffer: &mut Buffer,
    selections: &SelectionSet,
) -> Result<EditOutcome, EditError> {
    insert_newline_with_hook(buffer, selections, |ctx: &NewlineContext<'_>| {
        ctx.line_indent.to_owned()
    })
}

/// Like [`insert_newline`], but the indentation after each newline is
/// decided by `indent_hook`.
///
/// The inserted break is the terminator of the line being split, so
/// Enter on a CRLF line of a mixed-ending file inserts CRLF (not the
/// LF mixed fallback). Only the last line, which may have no
/// terminator, falls back to the buffer's detected line ending
/// ([`Buffer::line_ending`](crate::Buffer::line_ending); LF for mixed
/// or break-less buffers).
/// The hook is called once per normalised selection, in ascending order,
/// entirely before any edit is applied, so it always sees the pre-edit
/// buffer and a `line` with no terminator (LF, CRLF and CR all stripped).
/// It returns the indentation text to insert after the break (possibly
/// empty); the cursor lands after it. A hook that needs the current
/// indent as a starting point can build on `ctx.line_indent`.
pub fn insert_newline_with_hook<F>(
    buffer: &mut Buffer,
    selections: &SelectionSet,
    indent_hook: F,
) -> Result<EditOutcome, EditError>
where
    F: Fn(&NewlineContext<'_>) -> String,
{
    let normalized = prepare(buffer, selections)?;
    let mut planned = Vec::with_capacity(normalized.len());
    for sel in &normalized {
        let offset = sel.start();
        let line_idx = buffer.line_of_char(offset);
        let line_start = buffer.line_start_char(line_idx);
        let raw_line = buffer.line(line_idx);
        // Strip any of LF / CRLF / CR terminators so the hook never sees
        // the break as part of the line text.
        let line = raw_line.strip_suffix('\n').unwrap_or(&raw_line);
        let line = line.strip_suffix('\r').unwrap_or(line);
        let indent_bytes: usize = line
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .map(|c| c.len_utf8())
            .sum();
        let ctx = NewlineContext {
            buffer,
            offset,
            line,
            line_indent: &line[..indent_bytes],
            column: offset - line_start,
        };
        let indent = indent_hook(&ctx);
        // Prefer the split line's own terminator (mixed-ending files
        // keep each line's style); the detected buffer ending is only
        // the fallback for a terminator-less last line.
        let newline = if raw_line.ends_with("\r\n") {
            "\r\n"
        } else if raw_line.ends_with('\n') {
            "\n"
        } else if raw_line.ends_with('\r') {
            "\r"
        } else {
            buffer.line_ending().newline_str()
        };
        let cursor_after = newline.chars().count() + indent.chars().count();
        planned.push(Planned {
            range: sel.start()..sel.end(),
            replacement: format!("{newline}{indent}"),
            cursor_after,
        });
    }
    Ok(execute(buffer, normalized, planned))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tear_pbt::prelude::*;

    #[test]
    #[allow(clippy::reversed_empty_ranges)] // the reversed range is the point
    fn removed_chars_saturates_on_reversed_range() {
        // A hand-built malformed edit must not panic (debug overflow)
        // or wrap to a huge count (release): it reports 0.
        let edit = Edit::new(9..4, "x");
        assert_eq!(edit.removed_chars(), 0);
        assert_eq!(Edit::new(0..usize::MAX, "").removed_chars(), usize::MAX);
    }

    fn apply_diff_hunks(old: &str, new: &str, hunks: &[DiffHunk]) -> String {
        let mut out = String::new();
        let mut cursor = 0usize;
        for hunk in hunks {
            assert!(hunk.old.start >= cursor, "hunks overlap: {hunks:?}");
            assert!(old.is_char_boundary(hunk.old.start));
            assert!(old.is_char_boundary(hunk.old.end));
            assert!(new.is_char_boundary(hunk.new.start));
            assert!(new.is_char_boundary(hunk.new.end));
            assert!(hunk.old.start <= hunk.old.end);
            assert!(hunk.new.start <= hunk.new.end);
            out.push_str(&old[cursor..hunk.old.start]);
            out.push_str(&new[hunk.new.clone()]);
            cursor = hunk.old.end;
        }
        out.push_str(&old[cursor..]);
        out
    }

    #[test]
    fn diff_hunks_produces_separate_spans_and_reconstructs_new_text() {
        let old = "foo one\nfn x() {\n  body\n}\nfoo two\n";
        let new = "longreplace one\nfn x() {\n  body\n}\nlongreplace two\n";
        let hunks = diff_hunks(old, new);
        assert!(
            hunks.len() >= 2,
            "separated edits must not merge: {hunks:?}"
        );
        let fold_start = old.find("fn x()").unwrap();
        let last_change = old.rfind("foo").unwrap();
        assert!(hunks
            .iter()
            .all(|hunk| { hunk.old.end <= fold_start || hunk.old.start >= last_change }));
        assert_eq!(hunks.first().unwrap().old.start, 0);
        assert_eq!(hunks.last().unwrap().old.end, last_change + 3);
        assert_eq!(apply_diff_hunks(old, new, &hunks), new);

        let disjoint = diff_hunks("aaa\nMIDDLE\nbbb", "xxx\nMIDDLE\nyyy");
        assert_eq!(
            disjoint,
            vec![
                DiffHunk {
                    old: 0..3,
                    new: 0..3
                },
                DiffHunk {
                    old: 11..14,
                    new: 11..14
                },
            ]
        );
        assert_eq!(
            apply_diff_hunks("aaa\nMIDDLE\nbbb", "xxx\nMIDDLE\nyyy", &disjoint),
            "xxx\nMIDDLE\nyyy"
        );

        assert!(diff_hunks(old, old).is_empty());
        let one = diff_hunks("café", "cafè");
        assert_eq!(one.len(), 1);
        assert_eq!(apply_diff_hunks("café", "cafè", &one), "cafè");
    }

    fn cursors_at(positions: &[usize]) -> SelectionSet {
        let mut set = SelectionSet::default();
        for &at in positions {
            set.add(Selection::cursor(at));
        }
        set
    }

    fn ranges(ranges: &[(usize, usize)]) -> SelectionSet {
        let mut set = SelectionSet::default();
        for &(start, end) in ranges {
            set.add(Selection {
                anchor: start,
                head: end,
            });
        }
        set
    }

    fn cursor_positions(set: &SelectionSet) -> Vec<usize> {
        set.as_slice()
            .iter()
            .map(|sel| {
                assert_eq!(sel.anchor, sel.head, "results are collapsed cursors");
                sel.head
            })
            .collect()
    }

    #[test]
    fn insert_types_at_every_cursor() {
        let mut buffer = Buffer::from_text("a b c");
        let outcome = insert_text(&mut buffer, &cursors_at(&[0, 2, 4]), "xx").unwrap();
        assert_eq!(buffer.text(), "xxa xxb xxc");
        assert_eq!(cursor_positions(&outcome.selections), vec![2, 6, 10]);
    }

    #[test]
    fn insert_replaces_forward_and_reversed_selections() {
        let mut buffer = Buffer::from_text("hello world");
        let mut selections = SelectionSet::default();
        selections.add(Selection { anchor: 4, head: 1 });
        let outcome = insert_text(&mut buffer, &selections, "i").unwrap();
        assert_eq!(buffer.text(), "hio world");
        assert_eq!(cursor_positions(&outcome.selections), vec![2]);
    }

    #[test]
    fn backspace_deletes_selection_or_char_before_cursor() {
        let mut buffer = Buffer::from_text("abc");
        // Cursor at 0 is a no-op; the other two deletions land cursors
        // together at 1, so they merge.
        let outcome = backspace(&mut buffer, &cursors_at(&[0, 2, 3])).unwrap();
        assert_eq!(buffer.text(), "a");
        assert_eq!(cursor_positions(&outcome.selections), vec![0, 1]);

        let mut buffer = Buffer::from_text("hello");
        let outcome = backspace(&mut buffer, &ranges(&[(1, 4)])).unwrap();
        assert_eq!(buffer.text(), "ho");
        assert_eq!(cursor_positions(&outcome.selections), vec![1]);
        assert_eq!(outcome.transaction.edits().len(), 1);
    }

    #[test]
    fn backspace_at_line_start_joins_lines() {
        let mut buffer = Buffer::from_text("ab\ncd");
        let outcome = backspace(&mut buffer, &cursors_at(&[3])).unwrap();
        assert_eq!(buffer.text(), "abcd");
        assert_eq!(cursor_positions(&outcome.selections), vec![2]);
    }

    #[test]
    fn backspace_deletes_whole_grapheme_clusters() {
        // Regression (#105): deletion used to remove one scalar, splitting
        // clusters. A collapsed cursor deletes to the previous grapheme
        // boundary instead.
        // e + combining acute: one cluster, two chars.
        let mut buffer = Buffer::from_text("e\u{301}");
        let outcome = backspace(&mut buffer, &cursors_at(&[2])).unwrap();
        assert_eq!(buffer.text(), "");
        assert_eq!(cursor_positions(&outcome.selections), vec![0]);

        // Family emoji: 7 scalars (ZWJ sequence), one grapheme. The old
        // behaviour left a dangling trailing ZWJ.
        let family = "👨\u{200d}👩\u{200d}👧\u{200d}👦";
        let mut buffer = Buffer::from_text(family);
        let outcome = backspace(&mut buffer, &cursors_at(&[7])).unwrap();
        assert_eq!(buffer.text(), "");
        assert_eq!(cursor_positions(&outcome.selections), vec![0]);
        // Undo restores the cluster intact.
        outcome.transaction.apply_inverse(&mut buffer);
        assert_eq!(buffer.text(), family);

        // Skin-tone emoji after text.
        let mut buffer = Buffer::from_text("x👍🏽");
        backspace(&mut buffer, &cursors_at(&[3])).unwrap();
        assert_eq!(buffer.text(), "x");
    }

    #[test]
    fn delete_forward_deletes_whole_grapheme_clusters() {
        // Flag: two regional indicators, one grapheme. The old behaviour
        // deleted the first indicator and left a lone 🇸.
        let mut buffer = Buffer::from_text("🇺🇸x");
        let outcome = delete_forward(&mut buffer, &cursors_at(&[0])).unwrap();
        assert_eq!(buffer.text(), "x");
        assert_eq!(cursor_positions(&outcome.selections), vec![0]);

        // Combining sequence at the cursor.
        let mut buffer = Buffer::from_text("e\u{301}x");
        delete_forward(&mut buffer, &cursors_at(&[0])).unwrap();
        assert_eq!(buffer.text(), "x");
    }

    #[test]
    fn grapheme_deletion_treats_crlf_as_one_break() {
        // Backspace just after a CRLF deletes the pair (old behaviour
        // deleted only \n and left a lone \r, corrupting the ending).
        let mut buffer = Buffer::from_text("ab\r\ncd");
        let outcome = backspace(&mut buffer, &cursors_at(&[4])).unwrap();
        assert_eq!(buffer.text(), "abcd");
        assert_eq!(cursor_positions(&outcome.selections), vec![2]);

        // Delete-forward just before a CRLF deletes the pair.
        let mut buffer = Buffer::from_text("ab\r\ncd");
        let outcome = delete_forward(&mut buffer, &cursors_at(&[2])).unwrap();
        assert_eq!(buffer.text(), "abcd");
        assert_eq!(cursor_positions(&outcome.selections), vec![2]);

        // Lone CR: backspace at the next line start joins the lines.
        let mut buffer = Buffer::from_text("ab\rcd");
        backspace(&mut buffer, &cursors_at(&[3])).unwrap();
        assert_eq!(buffer.text(), "abcd");

        // A caret mid-CRLF (between \r and \n) deletes only as far as the
        // next boundary in the deletion direction.
        let mut buffer = Buffer::from_text("ab\r\ncd");
        backspace(&mut buffer, &cursors_at(&[3])).unwrap();
        assert_eq!(buffer.text(), "ab\ncd");

        let mut buffer = Buffer::from_text("ab\r\ncd");
        delete_forward(&mut buffer, &cursors_at(&[3])).unwrap();
        assert_eq!(buffer.text(), "ab\rcd");
    }

    #[test]
    fn grapheme_deletion_with_cursors_inside_one_cluster_never_overlaps() {
        // Two carets inside the same cluster would naively plan
        // overlapping ranges (execute requires ascending,
        // non-overlapping ranges). The ranges are clamped sequential:
        // each char is deleted at most once and undo restores the text.
        let family = "👨\u{200d}👩\u{200d}👧\u{200d}👦";
        let mut buffer = Buffer::from_text(family);
        let outcome = backspace(&mut buffer, &cursors_at(&[2, 5])).unwrap();
        assert_eq!(buffer.len_chars(), 2);
        assert_eq!(cursor_positions(&outcome.selections), vec![0]);
        outcome.transaction.apply_inverse(&mut buffer);
        assert_eq!(buffer.text(), family);

        let mut buffer = Buffer::from_text(family);
        let outcome = delete_forward(&mut buffer, &cursors_at(&[1, 4])).unwrap();
        assert_eq!(buffer.len_chars(), 1);
        assert_eq!(cursor_positions(&outcome.selections), vec![1]);
        outcome.transaction.apply_inverse(&mut buffer);
        assert_eq!(buffer.text(), family);
    }

    #[test]
    fn delete_forward_merges_cursors_brought_together() {
        let mut buffer = Buffer::from_text("abcd");
        let outcome = delete_forward(&mut buffer, &cursors_at(&[1, 2])).unwrap();
        assert_eq!(buffer.text(), "ad");
        assert_eq!(cursor_positions(&outcome.selections), vec![1]);
    }

    #[test]
    fn delete_forward_at_end_of_buffer_is_noop() {
        let mut buffer = Buffer::from_text("ab");
        let outcome = delete_forward(&mut buffer, &cursors_at(&[1, 2])).unwrap();
        assert_eq!(buffer.text(), "a");
        assert_eq!(cursor_positions(&outcome.selections), vec![1]);
    }

    #[test]
    fn paste_distributes_lines_per_cursor() {
        let mut buffer = Buffer::from_text("x y");
        let outcome = paste(&mut buffer, &cursors_at(&[0, 2]), "aa\nbb\n").unwrap();
        assert_eq!(buffer.text(), "aax bby");
        assert_eq!(cursor_positions(&outcome.selections), vec![2, 6]);
    }

    #[test]
    fn paste_distributes_crlf_lines() {
        let mut buffer = Buffer::from_text("..");
        let outcome = paste(&mut buffer, &cursors_at(&[0, 1]), "a\r\nb\r\n").unwrap();
        assert_eq!(buffer.text(), "a.b.");
        assert_eq!(cursor_positions(&outcome.selections), vec![1, 3]);
    }

    #[test]
    fn paste_distributes_cr_and_mixed_lines() {
        // Regression (#106): str::lines() does not split on a lone \r, so a
        // CR clipboard was pasted whole at every cursor.
        let mut buffer = Buffer::from_text("..");
        let outcome = paste(&mut buffer, &cursors_at(&[0, 1]), "a\rb\r").unwrap();
        assert_eq!(buffer.text(), "a.b.");
        assert_eq!(cursor_positions(&outcome.selections), vec![1, 3]);

        // Mixed endings distribute line by line too.
        let mut buffer = Buffer::from_text("...");
        let outcome = paste(&mut buffer, &cursors_at(&[0, 1, 2]), "a\rb\nc\r\n").unwrap();
        assert_eq!(buffer.text(), "a.b.c.");
        assert_eq!(cursor_positions(&outcome.selections), vec![1, 3, 5]);

        // A single cursor still pastes CR text verbatim.
        let mut buffer = Buffer::from_text("-");
        let outcome = paste(&mut buffer, &cursors_at(&[0]), "aa\r").unwrap();
        assert_eq!(buffer.text(), "aa\r-");
        assert_eq!(cursor_positions(&outcome.selections), vec![3]);
    }

    #[test]
    fn paste_falls_back_to_whole_clipboard_when_line_count_differs() {
        let mut buffer = Buffer::from_text("xy");
        let outcome = paste(&mut buffer, &cursors_at(&[0, 1]), "aa\nbb\ncc").unwrap();
        assert_eq!(buffer.text(), "aa\nbb\nccxaa\nbb\nccy");
        assert_eq!(cursor_positions(&outcome.selections), vec![8, 17]);
    }

    #[test]
    fn paste_single_cursor_is_verbatim_and_empty_clipboard_deletes() {
        let mut buffer = Buffer::from_text("-");
        let outcome = paste(&mut buffer, &cursors_at(&[0]), "aa\n").unwrap();
        assert_eq!(buffer.text(), "aa\n-");
        assert_eq!(cursor_positions(&outcome.selections), vec![3]);

        let mut buffer = Buffer::from_text("abc");
        let outcome = paste(&mut buffer, &ranges(&[(0, 2)]), "").unwrap();
        assert_eq!(buffer.text(), "c");
        assert_eq!(cursor_positions(&outcome.selections), vec![0]);
    }

    #[test]
    fn newline_copies_each_lines_indent() {
        let mut buffer = Buffer::from_text("  a\n    b\nc");
        let outcome = insert_newline(&mut buffer, &cursors_at(&[3, 9, 11])).unwrap();
        assert_eq!(buffer.text(), "  a\n  \n    b\n    \nc\n");
        assert_eq!(cursor_positions(&outcome.selections), vec![6, 17, 20]);
    }

    #[test]
    fn newline_uses_the_buffers_line_ending() {
        // Regression (#106): insert_newline always inserted "\n", mixing
        // endings. It now uses the buffer's detected ending.
        let mut buffer = Buffer::from_text("ab\r\ncd");
        let outcome = insert_newline(&mut buffer, &cursors_at(&[1])).unwrap();
        assert_eq!(buffer.text(), "a\r\nb\r\ncd");
        assert_eq!(cursor_positions(&outcome.selections), vec![3]);

        let mut buffer = Buffer::from_text("ab\rcd");
        let outcome = insert_newline(&mut buffer, &cursors_at(&[1])).unwrap();
        assert_eq!(buffer.text(), "a\rb\rcd");
        assert_eq!(cursor_positions(&outcome.selections), vec![2]);

        // Indent still follows the inserted CRLF, cursor after it.
        let mut buffer = Buffer::from_text("  ab\r\ncd");
        let outcome = insert_newline(&mut buffer, &cursors_at(&[3])).unwrap();
        assert_eq!(buffer.text(), "  a\r\n  b\r\ncd");
        assert_eq!(cursor_positions(&outcome.selections), vec![7]);

        // LF buffers are unchanged.
        let mut buffer = Buffer::from_text("ab\ncd");
        let outcome = insert_newline(&mut buffer, &cursors_at(&[1])).unwrap();
        assert_eq!(buffer.text(), "a\nb\ncd");
        assert_eq!(cursor_positions(&outcome.selections), vec![2]);
    }

    #[test]
    fn newline_in_mixed_file_uses_each_lines_own_terminator() {
        // Regression (#345): the whole-buffer style is Mixed -> LF, so
        // Enter used to insert LF even on CRLF/CR lines. Each cursor
        // now inherits its own line's terminator.
        // chars: a0 \r1 \n2 b3 \n4 c5 \r6 d7
        let mut buffer = Buffer::from_text("a\r\nb\nc\rd");
        let outcome = insert_newline(&mut buffer, &cursors_at(&[1])).unwrap();
        assert_eq!(buffer.text(), "a\r\n\r\nb\nc\rd");
        assert_eq!(cursor_positions(&outcome.selections), vec![3]);

        let mut buffer = Buffer::from_text("a\r\nb\nc\rd");
        let outcome = insert_newline(&mut buffer, &cursors_at(&[4])).unwrap();
        assert_eq!(buffer.text(), "a\r\nb\n\nc\rd");
        assert_eq!(cursor_positions(&outcome.selections), vec![5]);

        let mut buffer = Buffer::from_text("a\r\nb\nc\rd");
        let outcome = insert_newline(&mut buffer, &cursors_at(&[6])).unwrap();
        assert_eq!(buffer.text(), "a\r\nb\nc\r\rd");
        assert_eq!(cursor_positions(&outcome.selections), vec![7]);

        // Multi-cursor: each site gets its own line's ending.
        let mut buffer = Buffer::from_text("a\r\nb\nc\rd");
        let outcome = insert_newline(&mut buffer, &cursors_at(&[1, 4, 6])).unwrap();
        assert_eq!(buffer.text(), "a\r\n\r\nb\n\nc\r\rd");
        assert_eq!(cursor_positions(&outcome.selections), vec![3, 7, 10]);

        // The terminator-less last line still falls back to the
        // buffer's detected ending (CRLF here).
        let mut buffer = Buffer::from_text("ab\r\ncd");
        let outcome = insert_newline(&mut buffer, &cursors_at(&[6])).unwrap();
        assert_eq!(buffer.text(), "ab\r\ncd\r\n");
        assert_eq!(cursor_positions(&outcome.selections), vec![8]);
    }

    #[test]
    fn newline_context_line_has_no_terminator_for_cr_either() {
        // Regression (#106): for a CR-terminated line the hook saw the
        // trailing \r as part of the line text.
        use std::cell::RefCell;
        for (text, expected) in [
            ("  ab\ncd", "  ab"),
            ("  ab\r\ncd", "  ab"),
            ("  ab\rcd", "  ab"),
            ("  ab", "  ab"),
        ] {
            let mut buffer = Buffer::from_text(text);
            let seen: RefCell<Vec<String>> = RefCell::new(Vec::new());
            insert_newline_with_hook(&mut buffer, &cursors_at(&[2]), |ctx| {
                seen.borrow_mut()
                    .push(format!("{}|{}", ctx.line, ctx.line_indent));
                String::new()
            })
            .unwrap();
            assert_eq!(
                &*seen.borrow(),
                &[format!("{expected}|  ")],
                "text {text:?}"
            );
        }
    }

    #[test]
    fn newline_hook_decides_indent_from_context() {
        let mut buffer = Buffer::from_text("fn a() {\n    x\n}");
        let outcome = insert_newline_with_hook(&mut buffer, &cursors_at(&[8, 14]), |ctx| {
            assert!(ctx.offset >= ctx.column);
            if ctx.line.trim_end().ends_with('{') {
                format!("{}    ", ctx.line_indent)
            } else {
                ctx.line_indent.to_owned()
            }
        })
        .unwrap();
        assert_eq!(buffer.text(), "fn a() {\n    \n    x\n    \n}");
        assert_eq!(cursor_positions(&outcome.selections), vec![13, 24]);
    }

    #[test]
    fn transaction_undoes_and_redoes_as_one_unit() {
        let mut buffer = Buffer::from_text("a b c");
        let outcome = insert_text(&mut buffer, &cursors_at(&[0, 2, 4]), "xx").unwrap();
        let transaction = outcome.transaction;
        assert_eq!(transaction.edits().len(), 3);
        assert_eq!(transaction.inverse_edits().len(), 3);
        assert_eq!(
            cursor_positions(transaction.selections_before()),
            vec![0, 2, 4]
        );
        assert_eq!(
            cursor_positions(transaction.selections_after()),
            cursor_positions(&outcome.selections)
        );

        let undo = transaction.clone().inverse();
        undo.apply(&mut buffer);
        assert_eq!(buffer.text(), "a b c");
        transaction.apply(&mut buffer);
        assert_eq!(buffer.text(), "xxa xxb xxc");
        transaction.apply_inverse(&mut buffer);
        assert_eq!(buffer.text(), "a b c");
    }

    #[test]
    fn out_of_bounds_selection_fails_without_touching_buffer() {
        let mut buffer = Buffer::from_text("abc");
        let version = buffer.version();
        let result = insert_text(&mut buffer, &cursors_at(&[1, 99]), "x");
        assert_eq!(
            result,
            Err(EditError::SelectionOutOfBounds {
                offset: 99,
                len_chars: 3
            })
        );
        assert_eq!(buffer.text(), "abc");
        assert_eq!(buffer.version(), version);
    }

    #[test]
    fn empty_selection_set_is_empty_transaction() {
        let mut buffer = Buffer::from_text("abc");
        let version = buffer.version();
        let outcome = backspace(&mut buffer, &SelectionSet::default()).unwrap();
        assert!(outcome.transaction.is_empty());
        assert!(outcome.selections.is_empty());
        assert_eq!(buffer.version(), version);
    }

    #[test]
    fn unicode_offsets_are_char_offsets() {
        let mut buffer = Buffer::from_text("héllo");
        let outcome = insert_text(&mut buffer, &cursors_at(&[2]), "—").unwrap();
        assert_eq!(buffer.text(), "hé—llo");
        assert_eq!(cursor_positions(&outcome.selections), vec![3]);
    }

    // --- Property tests: batch application == applying edits from the end ---

    #[derive(Debug, Clone)]
    enum Op {
        Insert(String),
        Backspace,
        DeleteForward,
        Paste(String),
        Newline,
    }

    fn arb_text() -> Gen<String> {
        gens::vec(
            gens::constant_from(vec!['a', 'b', 'c', ' ', '\n', 'é']),
            0..40,
        )
        .map(|chars| chars.into_iter().collect())
    }

    fn arb_short_text() -> Gen<String> {
        gens::vec(gens::constant_from(vec!['x', 'y', '\n', '\r']), 0..10)
            .map(|chars| chars.into_iter().collect())
    }

    fn arb_op() -> Gen<Op> {
        gens::one_of(vec![
            arb_short_text().map(Op::Insert),
            gens::constant(Op::Backspace),
            gens::constant(Op::DeleteForward),
            arb_short_text().map(Op::Paste),
            gens::constant(Op::Newline),
        ])
    }

    /// Oracle clipboard splitter: CRLF/LF/CR breaks, trailing break is a
    /// terminator. Written as a char scan independent of the production
    /// `paste_lines` byte scan so a shared misunderstanding is less likely.
    fn oracle_paste_lines(text: &str) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let mut cur = String::new();
        let mut chars = text.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    out.push(std::mem::take(&mut cur));
                }
                '\n' => out.push(std::mem::take(&mut cur)),
                _ => cur.push(c),
            }
        }
        if !cur.is_empty() {
            out.push(cur);
        }
        out
    }

    /// Reference model: planned replacements computed independently from the
    /// original chars, then spliced into a Vec<char> from the end.
    fn naive_applied_from_end(
        original: &str,
        normalized: &[Selection],
        op: &Op,
    ) -> (String, Vec<usize>) {
        let original_chars: Vec<char> = original.chars().collect();
        let paste_lines: Vec<String> = match op {
            Op::Paste(text) => oracle_paste_lines(text),
            _ => Vec::new(),
        };
        let mut planned: Vec<(Range<usize>, Vec<char>, usize)> = Vec::new();
        for (i, sel) in normalized.iter().enumerate() {
            let (range, replacement, cursor_after): (Range<usize>, Vec<char>, usize) = match op {
                Op::Insert(text) => (
                    sel.start()..sel.end(),
                    text.chars().collect(),
                    text.chars().count(),
                ),
                Op::Paste(text) => {
                    let piece: &str =
                        if normalized.len() > 1 && paste_lines.len() == normalized.len() {
                            &paste_lines[i]
                        } else {
                            text.as_str()
                        };
                    (
                        sel.start()..sel.end(),
                        piece.chars().collect(),
                        piece.chars().count(),
                    )
                }
                Op::Backspace => {
                    let range = if sel.start() < sel.end() {
                        sel.start()..sel.end()
                    } else if sel.start() > 0 {
                        sel.start() - 1..sel.start()
                    } else {
                        sel.start()..sel.start()
                    };
                    (range, Vec::new(), 0)
                }
                Op::DeleteForward => {
                    let range = if sel.start() < sel.end() {
                        sel.start()..sel.end()
                    } else if sel.start() < original_chars.len() {
                        sel.start()..sel.start() + 1
                    } else {
                        sel.start()..sel.start()
                    };
                    (range, Vec::new(), 0)
                }
                Op::Newline => {
                    let line_start = original_chars[..sel.start()]
                        .iter()
                        .rposition(|c| *c == '\n')
                        .map(|nl| nl + 1)
                        .unwrap_or(0);
                    let indent: Vec<char> = original_chars[line_start..]
                        .iter()
                        .take_while(|c| **c == ' ' || **c == '\t')
                        .copied()
                        .collect();
                    let mut replacement = vec!['\n'];
                    let cursor_after = 1 + indent.len();
                    replacement.extend(indent);
                    (sel.start()..sel.end(), replacement, cursor_after)
                }
            };
            planned.push((range, replacement, cursor_after));
        }

        let mut expected_cursors: Vec<usize> = Vec::new();
        let mut shift: i64 = 0;
        for (range, replacement, cursor_after) in &planned {
            expected_cursors.push((range.start as i64 + shift + *cursor_after as i64) as usize);
            shift += replacement.len() as i64 - (range.end - range.start) as i64;
        }
        expected_cursors.dedup();

        let mut chars = original_chars;
        for (range, replacement, _) in planned.iter().rev() {
            chars.splice(range.clone(), replacement.iter().copied());
        }
        (chars.into_iter().collect(), expected_cursors)
    }

    fn run_op(buffer: &mut Buffer, selections: &SelectionSet, op: &Op) -> EditOutcome {
        match op {
            Op::Insert(text) => insert_text(buffer, selections, text),
            Op::Backspace => backspace(buffer, selections),
            Op::DeleteForward => delete_forward(buffer, selections),
            Op::Paste(text) => paste(buffer, selections, text),
            Op::Newline => insert_newline(buffer, selections),
        }
        .unwrap()
    }

    #[test]
    fn batch_matches_applying_from_end_and_undo_roundtrips() {
        property(
            gens::tuple((
                arb_text(),
                arb_op(),
                gens::vec(
                    gens::tuple((gens::u16_range(0..=255), gens::u16_range(0..=255))),
                    0..5,
                ),
            )),
            |_cx, (text, op, raw_selections): (String, Op, Vec<(u16, u16)>)| {
                let len_chars = text.chars().count();
                let mut selections = SelectionSet::default();
                for (anchor, head) in raw_selections {
                    selections.add(Selection {
                        anchor: (anchor % (len_chars as u16 + 1)) as usize,
                        head: (head % (len_chars as u16 + 1)) as usize,
                    });
                }
                let normalized: Vec<Selection> = selections.as_slice().to_vec();
                let (expected_text, expected_cursors) =
                    naive_applied_from_end(&text, &normalized, &op);

                let mut buffer = Buffer::from_text(&text);
                let outcome = run_op(&mut buffer, &selections, &op);

                prop_assert_eq!(buffer.text(), expected_text);
                prop_assert_eq!(cursor_positions(&outcome.selections), expected_cursors);
                prop_assert_eq!(
                    outcome.transaction.selections_before().as_slice(),
                    normalized.as_slice()
                );
                prop_assert_eq!(
                    outcome.transaction.selections_after().as_slice(),
                    outcome.selections.as_slice()
                );

                // Undo restores the original text; redo reproduces the result.
                let mut undone = Buffer::from_text(&buffer.text());
                outcome.transaction.apply_inverse(&mut undone);
                prop_assert_eq!(undone.text(), text.clone());

                let mut redone = Buffer::from_text(&text);
                outcome.transaction.apply(&mut redone);
                prop_assert_eq!(redone.text(), buffer.text());
            },
        )
        .runs(256)
        .failure_dir("none")
        .check();
    }
}
