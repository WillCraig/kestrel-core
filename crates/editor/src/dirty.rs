//! Dirty tracking and external-change classification (issue #450).
//!
//! An [`Editor`] remembers a *saved fingerprint*: the identity of the
//! buffer content at the last save (or at construction, for a freshly
//! opened file). [`Editor::is_dirty`] reports whether the live buffer
//! still has that content, using two tiers:
//!
//! - **Fast path (O(1)).** [`Buffer::version`] bumps on every mutation
//!   (typing, undo/redo, Vim-bridge replacements — every path that
//!   changes text), so an unchanged version proves unchanged content.
//! - **Hash fallback (O(n), cached per version).** Undoing back to the
//!   exact saved content advances the version again, so version alone
//!   would read dirty forever. When the version differs, the current
//!   content is fingerprinted — a streaming FNV-1a hash over the
//!   buffer's decoded text encoded as UTF-8 — and compared against
//!   the saved fingerprint. The result is cached keyed by buffer
//!   version, so repeated polls without edits stay O(1). **Large files skip this
//!   fallback in `is_dirty`** (issue #570): one edit would otherwise
//!   re-hash the whole serialized buffer (measured ~42 ms debug for
//!   10 MB) on the per-keystroke dirty poll. They read dirty by
//!   version alone — false-dirty until the next save when edits land
//!   back on the exact saved bytes — while explicit classification
//!   ([`Editor::check_external_change`](crate::Editor::check_external_change))
//!   still hashes in full, off the frame path.
//!
//! The hash is a change detector, not a security primitive: it exists
//! to answer "same bytes as at save time?" for tab dirty dots, close
//! prompts and external-change classification.
//!
//! # External changes
//!
//! [`Editor::check_external_change`] classifies the file on disk
//! against both the saved fingerprint and the live buffer, so the
//! shell can prompt (reload / keep mine / merge) without guessing:
//! `Unchanged` (disk and buffer agree with the saved state, or both
//! sides independently reached the same content), `ExternalOnly`
//! (only the disk moved — safe to reload), `LocalOnly` (only the
//! buffer moved — a plain save is enough), `Conflict` (both moved to
//! different contents), and `Deleted` (the file is gone). Comparison
//! is over decoded text (hashed as UTF-8), so it is encoding- and
//! BOM-agnostic: a UTF-16LE file saved by another tool classifies
//! exactly like UTF-8, and a lossy load fingerprints the replacement
//! text it actually holds — the untouched original bytes on disk
//! classify `Unchanged`, not `ExternalOnly` (issue #601).

use std::io::{self, Cursor, Write};

use crate::Buffer;

/// How the file on disk relates to the saved state and the live
/// buffer, as computed by [`Editor::check_external_change`](crate::Editor::check_external_change).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExternalChange {
    /// Disk bytes and buffer agree with the saved state (or both
    /// changed independently to identical content): nothing to do.
    Unchanged,
    /// Only the disk changed since the save: reloading the disk
    /// content loses no local work.
    ExternalOnly,
    /// Only the buffer changed since the save: saving overwrites the
    /// untouched disk file.
    LocalOnly,
    /// Both disk and buffer changed, to different contents: the shell
    /// must ask (reload / keep / merge) before either side wins.
    Conflict,
    /// The file no longer exists on disk.
    Deleted,
}

/// The identity of a buffer's decoded content at capture time:
/// an FNV-1a hash over the text encoded as UTF-8 plus that byte
/// length, and the buffer version it was captured at. Identity is
/// the text, not the serialized bytes (issue #601): encoding, BOM
/// and lossy-load artefacts are not part of it, so the same text
/// fingerprints identically however it was stored on disk.
///
/// `buffer_version` is only meaningful for fingerprints captured from
/// an editor buffer (the O(1) dirty fast path); content equality is
/// decided by [`Self::matches_content`], which ignores it, so a
/// fingerprint taken from raw disk bytes compares correctly against
/// one taken from a buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SavedFingerprint {
    /// FNV-1a hash of the decoded text encoded as UTF-8.
    pub hash: u64,
    /// UTF-8 byte length of the decoded text.
    pub byte_len: usize,
    /// [`Buffer::version`] at capture, or 0 for disk-byte fingerprints
    /// (see [`Self::from_disk_bytes`]).
    pub buffer_version: u64,
}

impl SavedFingerprint {
    /// Fingerprints raw disk bytes (e.g. the current disk file) by
    /// decoding them exactly as an open would ([`Buffer::load`]:
    /// BOM/encoding detection, lossy replacement) and hashing the
    /// resulting text — so bytes that decode to the buffer's text
    /// fingerprint identically to the buffer (issue #601).
    pub fn from_disk_bytes(bytes: &[u8]) -> Self {
        let buffer = Buffer::load(Cursor::new(bytes)).expect("reading from a Cursor cannot fail");
        let (hash, byte_len) = fingerprint_buffer(&buffer);
        Self {
            hash,
            byte_len,
            buffer_version: 0,
        }
    }

    /// Whether both fingerprints describe the same decoded text.
    /// Ignores `buffer_version` (see the struct docs).
    pub fn matches_content(&self, other: &Self) -> bool {
        self.hash == other.hash && self.byte_len == other.byte_len
    }
}

/// Streaming FNV-1a-hasher writer: folds every written byte into the
/// running hash without materializing the serialized buffer.
struct HashWriter {
    hash: u64,
    byte_len: usize,
}

impl HashWriter {
    fn new() -> Self {
        Self {
            hash: FNV_OFFSET_BASIS,
            byte_len: 0,
        }
    }

    fn finish(mut self) -> (u64, usize) {
        // Mix the length in last so trailing-zero extensions of a
        // payload cannot collide with the shorter original.
        let mut len = self.byte_len as u64;
        while len > 0 {
            self.hash ^= len & 0xff;
            self.hash = self.hash.wrapping_mul(FNV_PRIME);
            len >>= 8;
        }
        (self.hash, self.byte_len)
    }
}

impl Write for HashWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        for &byte in buf {
            self.hash ^= u64::from(byte);
            self.hash = self.hash.wrapping_mul(FNV_PRIME);
        }
        self.byte_len += buf.len();
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// FNV-1a 64-bit offset basis.
const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
/// FNV-1a 64-bit prime.
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// Fingerprints a buffer's decoded text by streaming bounded
/// `slice` windows through the hasher — O(text size) time, O(1)
/// extra memory beyond one window, no whole-buffer copy. The
/// encoding/BOM metadata is deliberately not hashed (issue #601):
/// identity is the text itself.
pub(crate) fn fingerprint_buffer(buffer: &Buffer) -> (u64, usize) {
    const WINDOW_CHARS: usize = 32_768;
    let mut writer = HashWriter::new();
    let len = buffer.len_chars();
    let mut start = 0;
    while start < len {
        let end = (start + WINDOW_CHARS).min(len);
        let chunk = buffer.slice(start..end);
        // Writing to HashWriter cannot fail.
        let _ = writer.write(chunk.as_bytes());
        start = end;
    }
    writer.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Editor, EditorCommand};
    use std::io::Cursor;

    fn paste(editor: &mut Editor, text: &str) {
        // Paste at the end of the buffer. Paste is always its own
        // undo step (typing groups would make undo-to-saved sequences
        // below overshoot the saved state).
        let mut set = crate::SelectionSet::default();
        set.add(crate::Selection::cursor(editor.buffer().len_chars()));
        editor.handle(EditorCommand::SetSelections(set)).unwrap();
        editor
            .handle(EditorCommand::Paste(text.to_owned()))
            .unwrap();
    }

    #[test]
    fn fresh_editor_is_clean_and_edits_make_it_dirty() {
        let mut editor = Editor::from_text("hello");
        assert!(!editor.is_dirty());
        paste(&mut editor, "!");
        assert!(editor.is_dirty());
    }

    #[test]
    fn mark_saved_cleans_and_later_edits_dirty_again() {
        let mut editor = Editor::from_text("hello");
        paste(&mut editor, "!");
        assert!(editor.is_dirty());
        editor.mark_saved();
        assert!(!editor.is_dirty());
        paste(&mut editor, "?");
        assert!(editor.is_dirty());
    }

    #[test]
    fn undo_back_to_saved_reads_clean_via_hash() {
        let mut editor = Editor::from_text("ab");
        paste(&mut editor, "c"); // "abc"
        editor.mark_saved();
        paste(&mut editor, "d"); // "abcd"
        assert!(editor.is_dirty());
        editor.handle(EditorCommand::Undo).unwrap(); // back to "abc"
        assert_eq!(editor.buffer().text(), "abc");
        assert!(
            !editor.is_dirty(),
            "undo-to-saved must read clean even though the buffer version advanced"
        );
        editor.handle(EditorCommand::Redo).unwrap(); // "abcd" again
        assert!(editor.is_dirty());
    }

    #[test]
    fn editing_away_and_back_by_content_reads_clean() {
        // Delete the saved char by hand (not undo): the hash fallback
        // must still recognize the saved content.
        let mut editor = Editor::from_text("ab");
        editor.mark_saved();
        editor.handle(EditorCommand::Backspace).unwrap(); // cursor at 0: no-op
        let mut set = crate::SelectionSet::default();
        set.add(crate::Selection::cursor(2));
        editor.handle(EditorCommand::SetSelections(set)).unwrap();
        editor.handle(EditorCommand::Backspace).unwrap(); // "a"
        assert!(editor.is_dirty());
        paste(&mut editor, "b"); // "ab" again, at the cursor
        assert_eq!(editor.buffer().text(), "ab");
        assert!(!editor.is_dirty());
    }

    #[test]
    fn reseed_marks_clean() {
        let mut editor = Editor::from_text("old");
        paste(&mut editor, "!");
        assert!(editor.is_dirty());
        assert!(editor.reseed(Buffer::from_text("new disk text")));
        assert!(!editor.is_dirty());
        // An encoding-only reseed (same text) is also clean.
        paste(&mut editor, "?");
        assert!(!editor.reseed(Buffer::from_text("new disk text?")));
        assert!(!editor.is_dirty());
    }

    #[test]
    fn bridge_edits_count_toward_dirty() {
        // apply_replace_range is the Vim-bridge entry point (issue
        // #205): its edits must dirty (and un-dirty) exactly like
        // handle() edits.
        let mut editor = Editor::from_text("abc");
        let after = {
            let mut set = crate::SelectionSet::default();
            set.add(crate::Selection::cursor(3));
            set
        };
        editor
            .apply_replace_range(3..3, "d", after.clone(), false)
            .unwrap();
        assert!(editor.is_dirty());
        editor.mark_saved();
        editor.apply_replace_range(3..4, "", after, false).unwrap();
        assert_eq!(editor.buffer().text(), "abc");
        assert!(editor.is_dirty(), "saved content was 'abcd'");
        editor
            .apply_replace_range(
                3..3,
                "d",
                {
                    let mut set = crate::SelectionSet::default();
                    set.add(crate::Selection::cursor(4));
                    set
                },
                false,
            )
            .unwrap();
        assert!(!editor.is_dirty(), "content is back to the saved 'abcd'");
    }

    #[test]
    fn external_change_classification_covers_all_five() {
        // Unchanged: disk still holds exactly the saved bytes.
        let editor = Editor::from_text("abc");
        assert_eq!(
            editor.check_external_change(Some(b"abc")),
            ExternalChange::Unchanged
        );
        // ExternalOnly: disk moved, buffer is at the saved state.
        assert_eq!(
            editor.check_external_change(Some(b"abc!")),
            ExternalChange::ExternalOnly
        );
        // Deleted.
        assert_eq!(editor.check_external_change(None), ExternalChange::Deleted);

        // LocalOnly: buffer moved, disk untouched.
        let mut editor = Editor::from_text("abc");
        paste(&mut editor, "x");
        assert_eq!(
            editor.check_external_change(Some(b"abc")),
            ExternalChange::LocalOnly
        );
        // Conflict: both moved, to different contents.
        assert_eq!(
            editor.check_external_change(Some(b"abc!")),
            ExternalChange::Conflict
        );
        // Converged: both moved to the *same* content — nothing to
        // reconcile, so this reports Unchanged rather than Conflict.
        let mut editor = Editor::from_text("abc");
        paste(&mut editor, "!");
        assert_eq!(
            editor.check_external_change(Some(b"abc!")),
            ExternalChange::Unchanged
        );
    }

    #[test]
    fn classification_uses_serialized_bytes_in_original_encoding() {
        // A UTF-16LE+BOM file: saved/disk/current comparisons run on
        // the encoded bytes, so an external UTF-16 edit classifies
        // the same way a UTF-8 one does.
        let mut disk = vec![0xFF, 0xFE];
        for unit in "abc".encode_utf16() {
            disk.extend_from_slice(&unit.to_le_bytes());
        }
        let buffer = Buffer::load(Cursor::new(&disk)).unwrap();
        let mut editor = Editor::new(buffer);
        assert_eq!(
            editor.check_external_change(Some(&disk)),
            ExternalChange::Unchanged
        );
        let mut moved = disk.clone();
        moved.extend_from_slice(&u16::to_le_bytes(0x21));
        assert_eq!(
            editor.check_external_change(Some(&moved)),
            ExternalChange::ExternalOnly
        );
        paste(&mut editor, "x");
        assert_eq!(
            editor.check_external_change(Some(&disk)),
            ExternalChange::LocalOnly
        );
        assert_eq!(
            editor.check_external_change(Some(&moved)),
            ExternalChange::Conflict
        );
        // And saving-then-checking the editor's own bytes is clean.
        editor.mark_saved();
        let saved = editor.buffer().to_bytes();
        assert_eq!(
            editor.check_external_change(Some(&saved)),
            ExternalChange::Unchanged
        );
    }

    #[test]
    fn fingerprint_matches_content_ignores_version() {
        let a = SavedFingerprint {
            hash: 7,
            byte_len: 3,
            buffer_version: 41,
        };
        let b = SavedFingerprint {
            hash: 7,
            byte_len: 3,
            buffer_version: 0,
        };
        assert!(a.matches_content(&b));
        assert_ne!(a, b, "version still distinguishes the captures");
        let longer = SavedFingerprint { byte_len: 4, ..b };
        assert!(!a.matches_content(&longer));
    }

    /// Regression (issue #570): a large file's `is_dirty` must not
    /// re-hash the whole serialized buffer after every edit (the
    /// per-keystroke poll). It reads dirty by version alone —
    /// including after undo back to the exact saved bytes — while
    /// `current_fingerprint` / `check_external_change` keep full
    /// hashing for explicit classification. Small-buffer semantics
    /// are unchanged (see `undo_back_to_saved_reads_clean_via_hash`).
    #[test]
    fn large_buffer_is_dirty_skips_hash_fallback() {
        // ~9.9 MB, over the 8 MiB large-file threshold.
        let text = "let x = 1;\n".repeat(900_000);
        let mut editor = Editor::from_text(&text);
        assert!(editor.buffer().is_large_file());
        assert!(!editor.is_dirty());
        let saved_bytes = editor.buffer().to_bytes();

        paste(&mut editor, "!");
        assert!(editor.is_dirty());

        editor.handle(EditorCommand::Undo).unwrap();
        assert_eq!(editor.buffer().to_bytes(), saved_bytes);
        assert!(
            editor.is_dirty(),
            "large files read dirty by version alone (no O(n) hash per poll)"
        );
        assert!(
            editor
                .current_fingerprint()
                .matches_content(&editor.saved_fingerprint()),
            "full hashing still agrees the content is back at the saved bytes"
        );
        assert_eq!(
            editor.check_external_change(Some(&saved_bytes)),
            ExternalChange::Unchanged
        );

        editor.mark_saved();
        assert!(!editor.is_dirty());
    }

    #[test]
    fn lossy_loaded_file_is_not_an_external_change() {
        // Regression (#601): the saved fingerprint describes the
        // decoded text the buffer actually holds, so the
        // untouched original disk bytes classify Unchanged (not
        // ExternalOnly) and a local edit classifies LocalOnly —
        // the guarded save is not deadlocked in a reload loop.
        let disk: &[u8] = b"a\xffb\n";
        let buffer = Buffer::load(Cursor::new(disk)).unwrap();
        assert_eq!(buffer.load_metadata().replacement_count, 1);
        let mut editor = Editor::new(buffer);
        assert_eq!(
            editor.check_external_change(Some(disk)),
            ExternalChange::Unchanged
        );
        paste(&mut editor, "!");
        assert_eq!(
            editor.check_external_change(Some(disk)),
            ExternalChange::LocalOnly
        );
        // UTF-16 with an orphan surrogate takes the same path.
        let disk16: &[u8] = &[0xFF, 0xFE, 0x00, 0xD8, 0x61, 0x00];
        let buffer = Buffer::load(Cursor::new(disk16)).unwrap();
        assert!(buffer.load_metadata().replacement_count > 0);
        let editor = Editor::new(buffer);
        assert_eq!(
            editor.check_external_change(Some(disk16)),
            ExternalChange::Unchanged
        );
    }

    #[test]
    fn reencoded_same_text_is_not_an_external_change() {
        // Regression (#601): identity is decoded text, so
        // rewriting the saved text in another encoding (or with
        // a BOM added) moves no content.
        let mut editor = Editor::from_text("abc");
        let mut disk16 = vec![0xFF, 0xFE];
        for unit in "abc".encode_utf16() {
            disk16.extend_from_slice(&unit.to_le_bytes());
        }
        assert_eq!(
            editor.check_external_change(Some(&disk16)),
            ExternalChange::Unchanged
        );
        paste(&mut editor, "!");
        assert_eq!(
            editor.check_external_change(Some(&disk16)),
            ExternalChange::LocalOnly
        );
        let mut bom = vec![0xEF, 0xBB, 0xBF];
        bom.extend_from_slice(b"abc");
        assert_eq!(
            editor.check_external_change(Some(&bom)),
            ExternalChange::LocalOnly
        );
    }

    #[test]
    fn disk_bytes_fingerprint_agrees_with_buffer_fingerprint() {
        let buffer = Buffer::from_text("héllo\nworld");
        let from_buffer = fingerprint_buffer(&buffer);
        let from_bytes = SavedFingerprint::from_disk_bytes(&buffer.to_bytes());
        assert_eq!(from_buffer, (from_bytes.hash, from_bytes.byte_len));
    }
}
