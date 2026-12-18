//! Char, byte, UTF-16 and line/column offset indexing for [`Buffer`].
//!
//! The buffer's internal offset unit is the **char offset**: a count of
//! Unicode scalar values (this is what the rope indexes natively). Three
//! other units cross the buffer's boundary:
//!
//! - **byte offsets**, for tooling that speaks UTF-8;
//! - **UTF-16 code-unit offsets**, for UIKit text input and for LSP, whose
//!   `Position.character` is counted in UTF-16 code units;
//! - [`Point`]s, `(line, col)` pairs with `col` counted in UTF-16 code
//!   units from the start of the line — exactly an LSP position.
//!
//! Every conversion here is total: out-of-range input is clamped to the
//! nearest valid offset instead of panicking (offsets arrive from UIKit and
//! from remote language servers, both of which are untrusted), and an
//! offset that lands in the middle of a char — inside a multi-byte UTF-8
//! sequence or between the halves of a UTF-16 surrogate pair — snaps down
//! to the start of the char that contains it. For every *valid* offset
//! (one that starts a char, or a [`Point`] produced by
//! [`Buffer::char_to_point`]) round-trips through any sequence of
//! conversions are the identity.
//!
//! Line breaks are exactly LF (`\n`), CRLF (`\r\n`) and CR (`\r`), matching
//! LSP document semantics; no other Unicode "line break" characters
//! (U+2028, U+000B, …) split lines, so positions stay aligned with a
//! language server's. A CRLF pair is one break, but both of its chars are
//! individually addressable: the char offset between `\r` and `\n` maps to
//! a point whose `col` reaches into the terminator, and back, losslessly.
//!
//! All conversions are a constant number of rope seeks (the rope's own
//! char/byte/line/UTF-16 indexes) — O(log n) in the size of the buffer.
//! The Point conversions additionally scan within the single target
//! line (bounded by its length, not the buffer's), which is far
//! cheaper than the extra whole-rope seeks a global-offset round trip
//! would need; positions that scan cannot decide locally (a line or
//! break split across rope chunks) fall back to the seek-only path.
//!
//! # Example
//!
//! ```
//! use kestrel_buffer::{Buffer, Point};
//!
//! // chars: a(0) 😀(1) b(2) \r(3) \n(4) c(5)
//! let buf = Buffer::from_text("a😀b\r\nc");
//! assert_eq!(buf.char_to_point(2), Point { line: 0, col: 3 });
//! assert_eq!(buf.point_to_char(Point { line: 1, col: 0 }), 5);
//! assert_eq!(buf.char_to_byte(2), 5); // 1 byte for 'a' + 4 for '😀'
//! assert_eq!(buf.char_to_utf16(2), 3); // 1 unit for 'a' + 2 for '😀'
//! assert_eq!(buf.utf16_to_char(2), 1); // mid-surrogate snaps down to '😀'
//! ```

use std::ops::Range;

use crate::Buffer;

/// A position in the buffer as a `(line, col)` pair.
///
/// `line` is zero-based. `col` is zero-based and counted in **UTF-16 code
/// units** from the first char of the line — not bytes, not chars and not
/// display columns — matching LSP `Position.character` and UIKit's UTF-16
/// text positions. A `col` may address chars inside the line's terminator
/// (for a CRLF line, `col` values reaching one and two units past the last
/// content char address the `\r` and the `\n` respectively); such points
/// round-trip losslessly through char offsets even though a caret would
/// normally be placed on a content boundary.
///
/// The derived ordering is document order for normalised points (those
/// produced by [`Buffer::char_to_point`]): compare by `line`, then `col`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Point {
    /// Zero-based line index.
    pub line: usize,
    /// Zero-based column, in UTF-16 code units from the start of the line.
    pub col: usize,
}

impl Point {
    /// Creates a point at (`line`, `col`); `col` is in UTF-16 code units.
    pub const fn new(line: usize, col: usize) -> Self {
        Self { line, col }
    }
}

/// Returns the byte index (== char index, ASCII) of the start of the
/// line containing position `rel` in an ASCII chunk, found by scanning
/// backward to the previous line break. A CR immediately before `rel`
/// whose following byte is LF is an incomplete CRLF break (the target
/// position is the LF char, still on the previous line), so the search
/// continues before it. `None` when no completed break exists in the
/// prefix (the line started before this chunk) or a trailing CR at the
/// chunk end cannot be decided locally.
fn ascii_line_start_rel(bytes: &[u8], rel: usize, at_eof: bool) -> Option<usize> {
    let mut end = rel;
    loop {
        let i = bytes[..end]
            .iter()
            .rposition(|&b| b == b'\n' || b == b'\r')?;
        match bytes[i] {
            b'\n' => return Some(i + 1),
            b'\r' if i + 1 < rel => return Some(i + 1),
            _ => match bytes.get(rel) {
                Some(b'\n') => {
                    end = i;
                    continue;
                }
                Some(_) => return Some(rel),
                None if at_eof => return Some(rel),
                None => return None,
            },
        }
    }
}

/// Char analogue of [`scan_ascii_prefix`] for a non-ASCII chunk:
/// returns `(breaks, line_start_byte, target_byte)` for the first
/// `rel` chars of `chunk`.
fn scan_char_prefix(chunk: &str, rel: usize, at_eof: bool) -> Option<(usize, usize, usize)> {
    let mut breaks = 0usize;
    let mut line_start_byte = 0usize;
    let mut pending_cr: Option<(usize, usize)> = None; // (byte end, char end)
    let mut target_byte = 0usize;
    let mut seen = 0usize;
    let mut iter = chunk.char_indices();
    while seen < rel {
        let (bidx, ch) = iter.next()?;
        seen += 1;
        target_byte = bidx + ch.len_utf8();
        if let Some((cr_byte_end, _)) = pending_cr.take() {
            if ch == '\n' {
                breaks += 1;
                line_start_byte = target_byte;
                continue;
            }
            breaks += 1;
            line_start_byte = cr_byte_end;
        }
        match ch {
            '\r' => pending_cr = Some((target_byte, seen)),
            '\n' => {
                breaks += 1;
                line_start_byte = target_byte;
            }
            _ => {}
        }
    }
    if let Some((cr_byte_end, _)) = pending_cr {
        match iter.next() {
            Some((_, '\n')) => {}
            Some(_) => {
                breaks += 1;
                line_start_byte = cr_byte_end;
            }
            None if at_eof => {
                breaks += 1;
                line_start_byte = cr_byte_end;
            }
            None => return None,
        }
    }
    Some((breaks, line_start_byte, target_byte))
}

/// Finds the byte index just after the `skip`-th completed line break
/// in an ASCII chunk (the start of the line `skip` breaks in). `None`
/// when the chunk holds fewer completed breaks (the line starts in a
/// later chunk, or exactly at this chunk's end with a split CRLF).
fn find_ascii_line_start(bytes: &[u8], skip: usize) -> Option<usize> {
    if skip == 0 {
        return Some(0);
    }
    let mut breaks = 0usize;
    let mut pending_cr_end: Option<usize> = None;
    for (i, &b) in bytes.iter().enumerate() {
        if let Some(cr_end) = pending_cr_end.take() {
            if b == b'\n' {
                breaks += 1;
                if breaks == skip {
                    return Some(i + 1);
                }
                continue;
            }
            breaks += 1;
            if breaks == skip {
                return Some(cr_end);
            }
        }
        match b {
            b'\r' => pending_cr_end = Some(i + 1),
            b'\n' => {
                breaks += 1;
                if breaks == skip {
                    return Some(i + 1);
                }
            }
            _ => {}
        }
    }
    None
}

/// Char analogue of [`find_ascii_line_start`]: returns
/// `(char_rel, byte_rel)` just after the `skip`-th completed break.
fn find_char_line_start(chunk: &str, skip: usize) -> Option<(usize, usize)> {
    if skip == 0 {
        return Some((0, 0));
    }
    let mut breaks = 0usize;
    let mut seen = 0usize;
    let mut pending_cr: Option<(usize, usize)> = None; // (byte end, char end)
    for (bidx, ch) in chunk.char_indices() {
        seen += 1;
        let end_byte = bidx + ch.len_utf8();
        if let Some((cr_byte_end, cr_char_end)) = pending_cr.take() {
            if ch == '\n' {
                breaks += 1;
                if breaks == skip {
                    return Some((seen, end_byte));
                }
                continue;
            }
            breaks += 1;
            if breaks == skip {
                return Some((cr_char_end, cr_byte_end));
            }
        }
        match ch {
            '\r' => pending_cr = Some((end_byte, seen)),
            '\n' => {
                breaks += 1;
                if breaks == skip {
                    return Some((seen, end_byte));
                }
            }
            _ => {}
        }
    }
    None
}

/// Scans one ASCII line starting at `start` for the char at UTF-16
/// column `col` (== byte column), clamped to just past the line's
/// terminator. Returns the char index relative to the chunk, or
/// `None` when the line continues past the chunk end (the caller then
/// falls back to whole-rope seeks).
fn scan_ascii_line(bytes: &[u8], start: usize, col: usize) -> Option<usize> {
    let mut units = 0usize;
    let mut prev_cr = false;
    let mut i = start;
    while i < bytes.len() {
        if units >= col {
            return Some(i);
        }
        let b = bytes[i];
        if prev_cr {
            return Some(if b == b'\n' { i + 1 } else { i });
        }
        match b {
            b'\r' => {
                units += 1;
                prev_cr = true;
                i += 1;
            }
            b'\n' => return Some(i + 1),
            _ => {
                units += 1;
                i += 1;
            }
        }
    }
    if units >= col {
        Some(i)
    } else {
        None
    }
}

/// Char analogue of [`scan_ascii_line`] for a non-ASCII chunk slice
/// starting at `(start_char, start_byte)` within `chunk`.
fn scan_char_line(chunk: &str, start_char: usize, start_byte: usize, col: usize) -> Option<usize> {
    let mut units = 0usize;
    let mut rel_char = start_char;
    let mut prev_cr = false;
    for (_, ch) in chunk[start_byte..].char_indices() {
        if units >= col {
            return Some(rel_char);
        }
        if prev_cr {
            return Some(if ch == '\n' { rel_char + 1 } else { rel_char });
        }
        match ch {
            '\r' => {
                units += 1;
                prev_cr = true;
                rel_char += 1;
            }
            '\n' => return Some(rel_char + 1),
            _ => {
                let u = ch.len_utf16();
                if units + u > col {
                    return Some(rel_char);
                }
                units += u;
                rel_char += 1;
            }
        }
    }
    if units >= col {
        Some(rel_char)
    } else {
        None
    }
}

impl Buffer {
    // -----------------------------------------------------------------
    // Lengths, in each offset unit
    // -----------------------------------------------------------------

    /// Total number of UTF-8 bytes in the buffer. O(1).
    pub fn len_bytes(&self) -> usize {
        self.rope.len_bytes()
    }

    /// Total number of UTF-16 code units needed to encode the buffer
    /// (astral-plane chars count twice). O(1).
    pub fn len_utf16(&self) -> usize {
        self.rope.len_utf16_cu()
    }

    // -----------------------------------------------------------------
    // Clamping helpers
    //
    // Every conversion in this module clamps its input through one of
    // these first, so no conversion can panic on out-of-range input.
    // -----------------------------------------------------------------

    /// Clamps a char offset to `0..=len_chars()`.
    pub fn clamp_char_offset(&self, offset: usize) -> usize {
        offset.min(self.len_chars())
    }

    /// Clamps a byte offset to `0..=len_bytes()`.
    pub fn clamp_byte_offset(&self, offset: usize) -> usize {
        offset.min(self.len_bytes())
    }

    /// Clamps a UTF-16 offset to `0..=len_utf16()`.
    pub fn clamp_utf16_offset(&self, offset: usize) -> usize {
        offset.min(self.len_utf16())
    }

    /// Clamps a point to the buffer: `line` to the last line, then `col`
    /// to the UTF-16 length of that line including its terminator.
    /// Runs in O(log n).
    pub fn clamp_point(&self, point: Point) -> Point {
        let line = point.line.min(self.line_count() - 1);
        let range = self.line_range_char(line);
        let max_col = self.char_to_utf16(range.end) - self.char_to_utf16(range.start);
        Point {
            line,
            col: point.col.min(max_col),
        }
    }

    // -----------------------------------------------------------------
    // Line starts
    // -----------------------------------------------------------------

    /// Char offset of the first char of `line`, clamped to the last line.
    /// Runs in O(log n).
    pub fn line_start_char(&self, line: usize) -> usize {
        let line = line.min(self.line_count() - 1);
        self.rope
            .try_line_to_char(line)
            .unwrap_or_else(|_| self.len_chars())
    }

    /// Byte offset of the first char of `line`, clamped to the last line.
    /// Runs in O(log n).
    pub fn line_start_byte(&self, line: usize) -> usize {
        let line = line.min(self.line_count() - 1);
        self.rope
            .try_line_to_byte(line)
            .unwrap_or_else(|_| self.len_bytes())
    }

    /// UTF-16 offset of the first char of `line`, clamped to the last
    /// line. Runs in O(log n).
    pub fn line_start_utf16(&self, line: usize) -> usize {
        self.char_to_utf16(self.line_start_char(line))
    }

    /// Char range of `line`, clamped to the last line, including its
    /// terminator: `line_range_char(l).end` is the start of line `l + 1`,
    /// or `len_chars()` for the last line. Runs in O(log n).
    pub fn line_range_char(&self, line: usize) -> Range<usize> {
        let line = line.min(self.line_count() - 1);
        let start = self.line_start_char(line);
        let end = if line + 1 < self.line_count() {
            self.line_start_char(line + 1)
        } else {
            self.len_chars()
        };
        start..end
    }

    // -----------------------------------------------------------------
    // Char <-> byte and char <-> UTF-16
    // -----------------------------------------------------------------

    /// Byte offset of the char at `char_offset` (clamped). A byte offset
    /// that lands inside a multi-byte char maps back to that char, so
    /// `byte_to_char` of a non-boundary byte snaps down. Runs in O(log n).
    pub fn char_to_byte(&self, char_offset: usize) -> usize {
        let c = self.clamp_char_offset(char_offset);
        self.rope
            .try_char_to_byte(c)
            .unwrap_or_else(|_| self.len_bytes())
    }

    /// Char index owning `byte_offset` (clamped): the char that starts at
    /// or contains the byte. Runs in O(log n).
    pub fn byte_to_char(&self, byte_offset: usize) -> usize {
        let b = self.clamp_byte_offset(byte_offset);
        self.rope
            .try_byte_to_char(b)
            .unwrap_or_else(|_| self.len_chars())
    }

    /// UTF-16 offset of the char at `char_offset` (clamped). Runs in
    /// O(log n).
    pub fn char_to_utf16(&self, char_offset: usize) -> usize {
        let c = self.clamp_char_offset(char_offset);
        self.rope
            .try_char_to_utf16_cu(c)
            .unwrap_or_else(|_| self.len_utf16())
    }

    /// Char index owning `utf16_offset` (clamped): the char that starts
    /// at or contains the code unit. An offset between the two halves of
    /// a surrogate pair (e.g. the second unit of an emoji) snaps down to
    /// that char. Runs in O(log n).
    pub fn utf16_to_char(&self, utf16_offset: usize) -> usize {
        let u = self.clamp_utf16_offset(utf16_offset);
        self.rope
            .try_utf16_cu_to_char(u)
            .unwrap_or_else(|_| self.len_chars())
    }

    // -----------------------------------------------------------------
    // Char <-> Point
    // -----------------------------------------------------------------

    /// Point of the char at `char_offset` (clamped): its line, and its
    /// UTF-16 column from the start of that line. Runs in O(log n).
    pub fn char_to_point(&self, char_offset: usize) -> Point {
        let c = self.clamp_char_offset(char_offset);
        if c == 0 {
            return Point { line: 0, col: 0 };
        }
        // Chunk-local conversion: one seek to the chunk holding `c`,
        // plus a scan bounded by the target line, instead of the
        // three further whole-rope seeks the global-offset round trip
        // needs. The seek-based path below remains as the fallback for
        // positions a chunk-local scan cannot decide (the line started
        // in an earlier chunk, or a CR exactly at a chunk boundary).
        let Some((chunk, _chunk_byte, chunk_char_start, chunk_line_start)) =
            self.rope.get_chunk_at_char(c)
        else {
            return self.char_to_point_via_seeks(c);
        };
        let rel = c - chunk_char_start;
        let at_eof = c == self.len_chars();
        if chunk.is_ascii() {
            // ASCII: char, byte and UTF-16 offsets all coincide. The
            // line index comes from ropey's own break counting (one
            // seek); the column needs only a backward scan to the
            // previous break, which is line-length bounded rather
            // than chunk-length bounded.
            let line = self
                .rope
                .try_char_to_line(c)
                .unwrap_or_else(|_| self.line_count() - 1);
            match ascii_line_start_rel(chunk.as_bytes(), rel, at_eof) {
                Some(line_start_rel) => Point {
                    line,
                    col: rel - line_start_rel,
                },
                None => self.char_to_point_via_seeks(c),
            }
        } else {
            match scan_char_prefix(chunk, rel, at_eof) {
                Some((breaks, line_start_byte, target_byte)) if breaks > 0 => Point {
                    line: chunk_line_start + breaks,
                    col: chunk[line_start_byte..target_byte]
                        .chars()
                        .map(|ch| ch.len_utf16())
                        .sum(),
                },
                _ => self.char_to_point_via_seeks(c),
            }
        }
    }

    /// The original multi-seek `char_to_point`, kept for positions the
    /// chunk-local scan cannot decide.
    fn char_to_point_via_seeks(&self, c: usize) -> Point {
        let line = self
            .rope
            .try_char_to_line(c)
            .unwrap_or_else(|_| self.line_count() - 1);
        let col = self.char_to_utf16(c) - self.char_to_utf16(self.line_start_char(line));
        Point { line, col }
    }

    /// Char offset of `point`, clamped as in [`Buffer::clamp_point`].
    /// A `col` landing between the halves of a surrogate pair snaps down
    /// to the char containing it. Runs in O(log n).
    pub fn point_to_char(&self, point: Point) -> usize {
        let line = point.line.min(self.line_count() - 1);
        // ASCII fast path: seek to the line start (ropey's line index
        // walk), seek to its chunk, then scan at most one line forward
        // counting bytes (= UTF-16 units). This replaces the global
        // UTF-16 conversion seeks of the fallback path.
        let start_char = self.line_start_char(line);
        if let Some((chunk, _cb, chunk_char_start, _cl)) = self.rope.get_chunk_at_char(start_char) {
            if chunk.is_ascii() {
                let rel = start_char - chunk_char_start;
                return match scan_ascii_line(chunk.as_bytes(), rel, point.col) {
                    Some(found_rel) => chunk_char_start + found_rel,
                    None => self.point_to_char_via_seeks(point),
                };
            }
        }
        // Non-ASCII: one chunk seek to the chunk holding the line's start, then a
        // scan bounded by that line — instead of converting the column
        // through global UTF-16 offsets with several whole-rope seeks.
        // Positions the scan cannot decide locally (a line spilling
        // past the chunk) fall back to the seek-based path.
        let Some((chunk, _chunk_byte, chunk_char_start, chunk_line_start)) =
            self.rope.get_chunk_at_line_break(line)
        else {
            return self.point_to_char_via_seeks(point);
        };
        if chunk_line_start > line {
            return self.point_to_char_via_seeks(point);
        }
        let skip = line - chunk_line_start;
        if skip == 0 && line > 0 && self.line_start_char(line) != chunk_char_start {
            // The chunk starts mid-line (the line began in an earlier
            // chunk), so scanning from the chunk start would count the
            // column from the wrong origin.
            return self.point_to_char_via_seeks(point);
        }
        let found = if chunk.is_ascii() {
            find_ascii_line_start(chunk.as_bytes(), skip)
                .and_then(|start| scan_ascii_line(chunk.as_bytes(), start, point.col))
                .map(|rel| chunk_char_start + rel)
        } else {
            find_char_line_start(chunk, skip)
                .and_then(|(start_char, start_byte)| {
                    scan_char_line(chunk, start_char, start_byte, point.col)
                })
                .map(|rel| chunk_char_start + rel)
        };
        found.unwrap_or_else(|| self.point_to_char_via_seeks(point))
    }

    /// The original multi-seek `point_to_char`, kept for positions the
    /// chunk-local scan cannot decide.
    fn point_to_char_via_seeks(&self, point: Point) -> usize {
        let line = point.line.min(self.line_count() - 1);
        let range = self.line_range_char(line);
        // Convert the unclamped column, then clamp the resulting char
        // to the line's end in one step: an overshooting column lands
        // at or past `range.end` (UTF-16 conversion is monotonic), and
        // an in-range column converts exactly. This is the same result
        // as clamping `col` to the line's UTF-16 length first, with one
        // fewer rope seek.
        let start_utf16 = self.char_to_utf16(range.start);
        let target = self.utf16_to_char(start_utf16.saturating_add(point.col));
        target.min(range.end)
    }

    // -----------------------------------------------------------------
    // Byte <-> UTF-16 and byte/UTF-16 <-> Point, via char offsets
    //
    // Each is a constant number of O(log n) seeks, so still O(log n);
    // the snap-down/clamp behaviour is inherited from the char steps.
    // -----------------------------------------------------------------

    /// UTF-16 offset of the char owning `byte_offset` (clamped).
    /// Runs in O(log n).
    pub fn byte_to_utf16(&self, byte_offset: usize) -> usize {
        self.char_to_utf16(self.byte_to_char(byte_offset))
    }

    /// Byte offset of the char owning `utf16_offset` (clamped).
    /// Runs in O(log n).
    pub fn utf16_to_byte(&self, utf16_offset: usize) -> usize {
        self.char_to_byte(self.utf16_to_char(utf16_offset))
    }

    /// Point of the char owning `byte_offset` (clamped). Runs in O(log n).
    pub fn byte_to_point(&self, byte_offset: usize) -> Point {
        self.char_to_point(self.byte_to_char(byte_offset))
    }

    /// Point of the char owning `utf16_offset` (clamped). Runs in O(log n).
    pub fn utf16_to_point(&self, utf16_offset: usize) -> Point {
        self.char_to_point(self.utf16_to_char(utf16_offset))
    }

    /// Byte offset of the char at `point` (clamped). Runs in O(log n).
    pub fn point_to_byte(&self, point: Point) -> usize {
        self.char_to_byte(self.point_to_char(point))
    }

    /// UTF-16 offset of the char at `point` (clamped). Runs in O(log n).
    pub fn point_to_utf16(&self, point: Point) -> usize {
        self.char_to_utf16(self.point_to_char(point))
    }
}

#[cfg(test)]
mod tests {
    use tear_pbt::prelude::*;

    use super::*;

    #[test]
    fn ascii_conversions() {
        let b = Buffer::from_text("abc\ndef");
        assert_eq!(b.len_chars(), 7);
        assert_eq!(b.len_bytes(), 7);
        assert_eq!(b.len_utf16(), 7);
        assert_eq!(b.char_to_byte(4), 4);
        assert_eq!(b.byte_to_char(6), 6);
        assert_eq!(b.char_to_utf16(4), 4);
        assert_eq!(b.utf16_to_char(6), 6);
        assert_eq!(b.char_to_point(0), Point::new(0, 0));
        assert_eq!(b.char_to_point(3), Point::new(0, 3)); // the '\n' itself
        assert_eq!(b.char_to_point(4), Point::new(1, 0));
        assert_eq!(b.char_to_point(7), Point::new(1, 3));
        assert_eq!(b.point_to_char(Point::new(1, 2)), 6);
        assert_eq!(b.point_to_byte(Point::new(1, 2)), 6);
        assert_eq!(b.point_to_utf16(Point::new(1, 2)), 6);
        assert_eq!(b.byte_to_point(5), Point::new(1, 1));
        assert_eq!(b.utf16_to_point(5), Point::new(1, 1));
        assert_eq!(b.line_start_char(1), 4);
        assert_eq!(b.line_start_byte(1), 4);
        assert_eq!(b.line_start_utf16(1), 4);
        assert_eq!(b.line_range_char(0), 0..4);
        assert_eq!(b.line_range_char(1), 4..7);
    }

    #[test]
    fn astral_plane_and_combining_marks() {
        // 'a' 😀 'e' U+0301 'ß': 5 chars, 1+4+1+2+2 = 10 bytes,
        // 1+2+1+1+1 = 6 UTF-16 units. Counting is per scalar value, so
        // the combining mark is its own char/column even though it
        // renders as part of the 'é' grapheme.
        let b = Buffer::from_text("a😀e\u{301}ß");
        assert_eq!(b.len_chars(), 5);
        assert_eq!(b.len_bytes(), 10);
        assert_eq!(b.len_utf16(), 6);
        assert_eq!(b.char_to_byte(2), 5);
        assert_eq!(b.char_to_byte(3), 6);
        assert_eq!(b.char_to_byte(5), 10);
        assert_eq!(b.char_to_utf16(1), 1);
        assert_eq!(b.char_to_utf16(2), 3);
        assert_eq!(b.char_to_utf16(5), 6);
        // Mid-char offsets snap down to the owning char.
        assert_eq!(b.byte_to_char(2), 1); // inside 😀 (bytes 1..5)
        assert_eq!(b.byte_to_char(4), 1);
        assert_eq!(b.byte_to_char(5), 2);
        assert_eq!(b.byte_to_char(7), 3); // inside U+0301 (bytes 6..8)
        assert_eq!(b.utf16_to_char(2), 1); // second half of 😀's surrogate pair
        assert_eq!(b.utf16_to_char(3), 2);
        // Points count UTF-16 units: past the emoji the column is 3.
        assert_eq!(b.char_to_point(2), Point::new(0, 3));
        assert_eq!(b.point_to_char(Point::new(0, 2)), 1); // mid-surrogate
        assert_eq!(b.point_to_char(Point::new(0, 4)), 3); // the combining mark
        assert_eq!(b.byte_to_utf16(2), 1); // snaps via char 1 first
        assert_eq!(b.utf16_to_byte(2), 1);
        assert_eq!(b.point_to_byte(Point::new(0, 6)), 10);
    }

    #[test]
    fn crlf_and_lone_cr() {
        // "ab\r\ncd\re\nf": chars a0 b1 \r2 \n3 c4 d5 \r6 e7 \n8 f9
        let b = Buffer::from_text("ab\r\ncd\re\nf");
        assert_eq!(b.line_count(), 4);
        assert_eq!(b.line_start_char(1), 4);
        assert_eq!(b.line_start_char(2), 7);
        assert_eq!(b.line_start_char(3), 9);
        assert_eq!(b.line_range_char(0), 0..4); // incl. both CRLF chars
        assert_eq!(b.line_range_char(1), 4..7); // "cd\r" (lone CR terminator)
        assert_eq!(b.line_range_char(2), 7..9); // "e\n"
                                                // Every char offset round-trips through Point, even the ones
                                                // between '\r' and '\n' and at the terminators themselves.
        for c in 0..=b.len_chars() {
            assert_eq!(b.point_to_char(b.char_to_point(c)), c, "char {c}");
        }
        assert_eq!(b.char_to_point(2), Point::new(0, 2)); // '\r'
        assert_eq!(b.char_to_point(3), Point::new(0, 3)); // '\n' of the CRLF
        assert_eq!(b.char_to_point(4), Point::new(1, 0));
        assert_eq!(b.char_to_point(6), Point::new(1, 2)); // lone '\r'
        assert_eq!(b.char_to_point(7), Point::new(2, 0));
        // A col past the CRLF content but inside the terminator is valid;
        // past the whole line it clamps to the next line's start.
        assert_eq!(b.point_to_char(Point::new(0, 3)), 3);
        assert_eq!(b.point_to_char(Point::new(0, 4)), 4);
        assert_eq!(b.point_to_char(Point::new(0, 99)), 4);
    }

    #[test]
    fn only_lf_crlf_cr_break_lines() {
        // LSP semantics: U+2028/U+2029/U+000B/U+000C/U+0085 are ordinary
        // content chars, not line breaks (ropey `cr_lines`, deliberately
        // not its default `unicode_lines`).
        let b = Buffer::from_text("a\u{2028}b\u{b}c\u{85}d\u{c}e\nf");
        assert_eq!(b.line_count(), 2);
        assert_eq!(b.char_to_point(2), Point::new(0, 2));
        assert_eq!(b.char_to_point(9), Point::new(0, 9));
        assert_eq!(b.char_to_point(10), Point::new(1, 0));
    }

    #[test]
    fn clamping_never_panics() {
        let b = Buffer::from_text("ab\ncd");
        let infinite = usize::MAX;
        assert_eq!(b.clamp_char_offset(infinite), 5);
        assert_eq!(b.clamp_byte_offset(infinite), 5);
        assert_eq!(b.clamp_utf16_offset(infinite), 5);
        assert_eq!(b.char_to_byte(infinite), 5);
        assert_eq!(b.byte_to_char(infinite), 5);
        assert_eq!(b.char_to_utf16(infinite), 5);
        assert_eq!(b.utf16_to_char(infinite), 5);
        assert_eq!(b.char_to_point(infinite), Point::new(1, 2));
        assert_eq!(b.point_to_char(Point::new(infinite, infinite)), 5);
        assert_eq!(
            b.clamp_point(Point::new(infinite, infinite)),
            Point::new(1, 2)
        );
        assert_eq!(b.clamp_point(Point::new(0, infinite)), Point::new(0, 3));
        assert_eq!(b.line_start_char(infinite), 3);
        assert_eq!(b.byte_to_point(infinite), Point::new(1, 2));
        assert_eq!(b.point_to_byte(Point::new(infinite, infinite)), 5);
        assert_eq!(b.point_to_utf16(Point::new(0, infinite)), 3);
    }

    #[test]
    fn empty_and_trailing_newline() {
        let empty = Buffer::from_text("");
        assert_eq!(empty.line_count(), 1);
        assert_eq!(empty.char_to_point(0), Point::new(0, 0));
        assert_eq!(empty.point_to_char(Point::new(9, 9)), 0);
        assert_eq!(empty.char_to_byte(9), 0);

        let trailing = Buffer::from_text("a\n");
        assert_eq!(trailing.line_count(), 2);
        assert_eq!(trailing.char_to_point(2), Point::new(1, 0));
        assert_eq!(trailing.line_range_char(0), 0..2);
        assert_eq!(trailing.line_range_char(1), 2..2);
        assert_eq!(trailing.point_to_char(Point::new(1, 0)), 2);
        // Line 0 col 1 is the '\n'; col 2 clamps to the same char (the
        // end of line 0 including its terminator is line 1's start, and
        // there is no char at line 0 col 2 to address).
        assert_eq!(trailing.point_to_char(Point::new(0, 1)), 1);
        assert_eq!(trailing.point_to_char(Point::new(0, 2)), 2);
    }

    /// The chunk-local conversions must agree with the oracle across
    /// rope chunk boundaries (chunks are ~512 bytes), including breaks
    /// that land exactly on a boundary. The property oracle above only
    /// builds single-chunk texts, so exercise many pads here.
    #[test]
    fn conversions_match_oracle_across_chunks() {
        for pad in 0..560usize {
            let mut text = "a".repeat(pad);
            text.push_str("\r\ncd\re\n😀f\r");
            text.push_str(&"y".repeat(700));
            text.push_str("\nline\r\nend");
            let buf = Buffer::from_text(&text);
            let model = Model::new(&text);
            // Only the interesting offsets: around the break sequence
            // (whose position relative to a ~512-byte chunk boundary
            // varies with the pad) and around chunk boundaries inside
            // the long line. Checking every offset made this test take
            // tens of seconds in debug builds.
            let mut offsets: Vec<usize> = Vec::new();
            let window = |offsets: &mut Vec<usize>, centre: usize, model: &Model| {
                for c in centre.saturating_sub(3)..=(centre + 16).min(model.len_chars) {
                    offsets.push(c);
                }
            };
            window(&mut offsets, pad, &model);
            for boundary in [512usize, 1024] {
                window(&mut offsets, boundary, &model);
            }
            offsets.push(0);
            offsets.push(model.len_chars);
            offsets.sort_unstable();
            offsets.dedup();
            for c in offsets {
                assert_eq!(
                    buf.char_to_point(c),
                    model.char_to_point(c),
                    "pad {pad} char {c}"
                );
                assert_eq!(
                    buf.point_to_char(model.char_to_point(c)),
                    c,
                    "pad {pad} char {c}"
                );
            }
            for line in 0..model.line_count() {
                for col in 0..12usize {
                    let p = Point::new(line, col);
                    assert_eq!(
                        buf.point_to_char(p),
                        model.point_to_char(p),
                        "pad {pad} point {p:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn edits_are_reflected_in_index() {
        let mut b = Buffer::from_text("a😀b");
        assert_eq!(b.char_to_utf16(3), 4);
        b.insert(3, "\r\nc");
        assert_eq!(b.char_to_point(6), Point::new(1, 1));
        b.delete(1..2); // remove the emoji
        assert_eq!(b.len_utf16(), 5); // a b \r \n c
        assert_eq!(b.char_to_point(4), Point::new(1, 0));
    }

    // -----------------------------------------------------------------
    // Property tests against a naive oracle.
    //
    // The oracle recomputes every conversion by scanning a Vec<char>,
    // sharing no code with the rope paths under test, and uses LSP line
    // rules (LF / CRLF / CR breaks, counted by line-start positions).
    // -----------------------------------------------------------------

    struct Model {
        byte_starts: Vec<usize>,  // len_chars + 1 entries (sentinel = len)
        utf16_starts: Vec<usize>, // len_chars + 1 entries (sentinel = len)
        line_starts: Vec<usize>,  // char index of each line start
        len_chars: usize,
    }

    impl Model {
        fn new(text: &str) -> Self {
            let chars: Vec<char> = text.chars().collect();
            let mut byte_starts = vec![0usize];
            let mut utf16_starts = vec![0usize];
            for ch in &chars {
                byte_starts.push(byte_starts.last().unwrap() + ch.len_utf8());
                utf16_starts.push(utf16_starts.last().unwrap() + ch.len_utf16());
            }
            let mut line_starts = vec![0usize];
            let mut i = 0;
            while i < chars.len() {
                match chars[i] {
                    '\r' => {
                        i += if chars.get(i + 1) == Some(&'\n') {
                            2
                        } else {
                            1
                        };
                        line_starts.push(i);
                    }
                    '\n' => {
                        i += 1;
                        line_starts.push(i);
                    }
                    _ => i += 1,
                }
            }
            Self {
                byte_starts,
                utf16_starts,
                line_starts,
                len_chars: chars.len(),
            }
        }

        fn len_bytes(&self) -> usize {
            *self.byte_starts.last().unwrap()
        }
        fn len_utf16(&self) -> usize {
            *self.utf16_starts.last().unwrap()
        }
        fn line_count(&self) -> usize {
            self.line_starts.len()
        }
        fn byte_to_char(&self, b: usize) -> usize {
            // Owning char: greatest c whose byte start is <= b.
            self.byte_starts.partition_point(|&s| s <= b) - 1
        }
        fn utf16_to_char(&self, u: usize) -> usize {
            self.utf16_starts.partition_point(|&s| s <= u) - 1
        }
        fn char_to_line(&self, c: usize) -> usize {
            self.line_starts.partition_point(|&s| s <= c) - 1
        }
        fn char_to_point(&self, c: usize) -> Point {
            let line = self.char_to_line(c);
            Point {
                line,
                col: self.utf16_starts[c] - self.utf16_starts[self.line_starts[line]],
            }
        }
        fn clamp_point(&self, p: Point) -> Point {
            let line = p.line.min(self.line_count() - 1);
            let start = self.line_starts[line];
            let end = if line + 1 < self.line_count() {
                self.line_starts[line + 1]
            } else {
                self.len_chars
            };
            let max_col = self.utf16_starts[end] - self.utf16_starts[start];
            Point {
                line,
                col: p.col.min(max_col),
            }
        }
        fn point_to_char(&self, p: Point) -> usize {
            let p = self.clamp_point(p);
            self.utf16_to_char(self.utf16_starts[self.line_starts[p.line]] + p.col)
        }
    }

    fn interesting_text() -> Gen<String> {
        gens::vec(
            gens::constant_from(vec![
                'a', 'b', '\n', '\r', '\t', '😀', '𝄞',       // astral, 4 bytes / 2 UTF-16 units
                'é',       // precomposed, 2 bytes / 1 unit
                '\u{301}', // combining acute: own char / column
                'ß', '\u{2028}', // not a line break under LSP rules
                '\u{b}',
            ]),
            0..=48,
        )
        .map(|chars| chars.into_iter().collect())
    }

    /// Every conversion agrees with the scanning oracle for every
    /// char offset, and round-tripping any valid offset through any
    /// other unit is the identity.
    #[test]
    fn conversions_match_oracle_for_every_offset() {
        property(interesting_text(), |_cx, text: String| {
            let buf = Buffer::from_text(&text);
            let model = Model::new(&text);
            prop_assert_eq!(buf.len_chars(), model.len_chars);
            prop_assert_eq!(buf.len_bytes(), model.len_bytes());
            prop_assert_eq!(buf.len_utf16(), model.len_utf16());
            prop_assert_eq!(buf.line_count(), model.line_count());

            for c in 0..=model.len_chars {
                prop_assert_eq!(buf.char_to_byte(c), model.byte_starts[c]);
                prop_assert_eq!(buf.char_to_utf16(c), model.utf16_starts[c]);
                let point = buf.char_to_point(c);
                prop_assert_eq!(point, model.char_to_point(c));
                // Round-trips: identity for every valid char offset,
                // including offsets inside a CRLF terminator.
                prop_assert_eq!(buf.point_to_char(point), c);
                prop_assert_eq!(buf.byte_to_char(buf.char_to_byte(c)), c);
                prop_assert_eq!(buf.utf16_to_char(buf.char_to_utf16(c)), c);
                prop_assert_eq!(buf.byte_to_point(buf.char_to_byte(c)), point);
                prop_assert_eq!(buf.utf16_to_point(buf.char_to_utf16(c)), point);
                prop_assert_eq!(buf.point_to_byte(point), buf.char_to_byte(c));
                prop_assert_eq!(buf.point_to_utf16(point), buf.char_to_utf16(c));
                prop_assert_eq!(buf.byte_to_utf16(buf.char_to_byte(c)), buf.char_to_utf16(c));
                prop_assert_eq!(buf.utf16_to_byte(buf.char_to_utf16(c)), buf.char_to_byte(c));
            }

            // Line starts and ranges.
            for line in 0..model.line_count() {
                prop_assert_eq!(buf.line_start_char(line), model.line_starts[line]);
                let end = if line + 1 < model.line_count() {
                    model.line_starts[line + 1]
                } else {
                    model.len_chars
                };
                prop_assert_eq!(buf.line_range_char(line), model.line_starts[line]..end);
            }
        })
        .runs(256)
        .failure_dir("none")
        .check();
    }

    /// Arbitrary byte/UTF-16 offsets (including mid-char ones and
    /// values past the end) snap/clamp exactly as the oracle says,
    /// and arbitrary points clamp to the oracle's clamped point.
    #[test]
    fn arbitrary_offsets_snap_and_clamp_like_oracle() {
        let any_usize = || gens::usize_range(usize::MIN..=usize::MAX);
        property(
            gens::tuple((
                interesting_text(),
                any_usize(),
                any_usize(),
                any_usize(),
                any_usize(),
            )),
            |_cx, (text, byte, utf16, line, col): (String, usize, usize, usize, usize)| {
                let buf = Buffer::from_text(&text);
                let model = Model::new(&text);

                let b = byte.min(model.len_bytes());
                prop_assert_eq!(buf.byte_to_char(byte), model.byte_to_char(b));
                prop_assert_eq!(buf.clamp_byte_offset(byte), b);

                let u = utf16.min(model.len_utf16());
                prop_assert_eq!(buf.utf16_to_char(utf16), model.utf16_to_char(u));
                prop_assert_eq!(buf.clamp_utf16_offset(utf16), u);

                let point = Point::new(line, col);
                prop_assert_eq!(buf.clamp_point(point), model.clamp_point(point));
                prop_assert_eq!(buf.point_to_char(point), model.point_to_char(point));
                // Clamping after converting must agree: a normalised point
                // is a fixed point of clamp_point ∘ char_to_point.
                let normalised = buf.char_to_point(buf.point_to_char(point));
                prop_assert_eq!(buf.clamp_point(normalised), normalised);

                // No conversion on arbitrary input ever exceeds the buffer.
                prop_assert!(buf.point_to_char(point) <= model.len_chars);
                prop_assert!(buf.byte_to_char(byte) <= model.len_chars);
                prop_assert!(buf.utf16_to_char(utf16) <= model.len_chars);
                prop_assert!(buf.char_to_byte(byte) <= model.len_bytes());
                prop_assert!(buf.char_to_utf16(utf16) <= model.len_utf16());
            },
        )
        .runs(256)
        .failure_dir("none")
        .check();
    }
}
