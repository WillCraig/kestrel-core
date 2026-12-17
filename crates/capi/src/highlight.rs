//! Direct highlight-span C ABI (issue #834).
//!
//! A highlighter handle holds one document's text plus its incremental
//! tree-sitter session. The shell seeds the text (or applies incremental
//! edits in UTF-16 or byte offsets), and asks for the highlight spans
//! overlapping a visible range. Every edit reparses synchronously on
//! the calling thread and commits before returning, so the next spans
//! call always reflects the latest text: there is no background job and
//! no settle window. Spans from incremental edits are identical to a
//! fresh full parse of the same final text.
//!
//! Offset units:
//!
//! - Byte offsets are UTF-8 byte offsets into the current text and
//!   must fall on UTF-8 character boundaries.
//! - UTF-16 offsets are UTF-16 code-unit offsets into the same text
//!   (what NSString and Swift String utf16 indices use) and must not
//!   split a surrogate pair.
//! - Swift Character indices (grapheme clusters) are not returned;
//!   callers that want them convert from these offsets themselves.
//!
//! Spans are half-open, sorted by start, non-overlapping, non-empty,
//! and clipped to the requested range. Plain text is never emitted.
//! A handle is not thread-safe: use one highlighter per thread, like
//! the editor handle. All exports follow the crate contract in
//! [`crate`].

use crate::editor::supported_highlight_language;
use crate::{guard, guard_status, required_string, utf8_str, KestrelStatus};
use kestrel_syntax::{
    ByteEdit, CancellationToken, IncrementalSession, LanguageRegistry, Parser, Scope,
};
use std::ffi::c_char;
use std::ops::Range;
use std::sync::Arc;

/// Opaque highlighter handle. Created by [`kestrel_highlighter_new`],
/// released by [`kestrel_highlighter_free`]; never construct or inspect
/// one directly.
pub struct KestrelHighlighter {
    parser: Parser,
    session: IncrementalSession,
    text: String,
    version: u64,
}

/// One highlight span. All offsets are into the highlighter's current
/// text. Byte offsets are UTF-8 byte offsets; UTF-16 offsets are
/// UTF-16 code-unit offsets into the same text. Both ranges are
/// half-open, so the span covers bytes start_byte up to but not
/// including end_byte, and likewise for UTF-16. `kind` is the
/// kestrel_syntax Scope discriminant (0 is None and is never emitted;
/// see [`kestrel_syntax_kind_name`]).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KestrelSyntaxSpan {
    /// Inclusive UTF-8 byte offset.
    pub start_byte: usize,
    /// Exclusive UTF-8 byte offset.
    pub end_byte: usize,
    /// Inclusive UTF-16 code-unit offset.
    pub start_utf16: usize,
    /// Exclusive UTF-16 code-unit offset.
    pub end_utf16: usize,
    /// Token kind: the Scope discriminant for this span.
    pub kind: u32,
}

/// Core-owned span array. Release exactly once with
/// [`kestrel_syntax_spans_free`]. The pointer may be non-null even when
/// len is 0; treat len == 0 as empty either way.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct KestrelSyntaxSpanList {
    /// Pointer to the first span (dangling but aligned when len is 0
    /// and the list came from a spans export; null only in
    /// [`KestrelSyntaxSpanList::EMPTY`] or a zeroed out-parameter).
    pub ptr: *mut KestrelSyntaxSpan,
    /// Number of spans at `ptr`.
    pub len: usize,
}

impl KestrelSyntaxSpanList {
    /// The zeroed, empty list: null pointer, zero length. Safe to pass
    /// to [`kestrel_syntax_spans_free`].
    pub const EMPTY: Self = Self {
        ptr: std::ptr::null_mut(),
        len: 0,
    };
}

// ---------------------------------------------------------------------------
// Offset conversion and validation helpers.
// ---------------------------------------------------------------------------

/// Reads `len` bytes at `ptr` (null is only valid with len 0).
///
/// # Safety
/// `ptr` must point at `len` readable bytes, or be null with len 0.
unsafe fn bytes_arg<'a>(ptr: *const u8, len: usize) -> Result<&'a [u8], KestrelStatus> {
    if ptr.is_null() {
        return if len == 0 {
            Ok(&[])
        } else {
            Err(KestrelStatus::InvalidArgument)
        };
    }
    // SAFETY: caller guarantees `len` readable bytes at `ptr`.
    Ok(unsafe { std::slice::from_raw_parts(ptr, len) })
}

/// Converts a UTF-16 code-unit offset into a byte offset by scanning.
///
/// An offset splitting a surrogate pair (landing inside a character
/// wider than one UTF-16 unit) is InvalidArgument; an offset past the
/// end is OutOfRange.
fn utf16_to_byte(text: &str, offset: usize) -> Result<usize, KestrelStatus> {
    let mut pos_utf16 = 0usize;
    for (byte_idx, ch) in text.char_indices() {
        let width = ch.len_utf16();
        if offset < pos_utf16 + width {
            return if offset == pos_utf16 {
                Ok(byte_idx)
            } else {
                Err(KestrelStatus::InvalidArgument)
            };
        }
        pos_utf16 += width;
    }
    if offset == pos_utf16 {
        Ok(text.len())
    } else {
        Err(KestrelStatus::OutOfRange)
    }
}

/// Validates a byte range against `text`: reversed is InvalidArgument,
/// past the end is OutOfRange, and a non-character-boundary offset is
/// InvalidArgument.
fn checked_byte_range(
    text: &str,
    start_byte: usize,
    end_byte: usize,
) -> Result<Range<usize>, KestrelStatus> {
    if start_byte > end_byte {
        return Err(KestrelStatus::InvalidArgument);
    }
    if end_byte > text.len() {
        return Err(KestrelStatus::OutOfRange);
    }
    if !text.is_char_boundary(start_byte) || !text.is_char_boundary(end_byte) {
        return Err(KestrelStatus::InvalidArgument);
    }
    Ok(start_byte..end_byte)
}

/// Validates a UTF-16 range against `text` and converts it to bytes.
/// Reversed is InvalidArgument; surrogate-splitting offsets are
/// InvalidArgument; offsets past the end are OutOfRange.
fn checked_utf16_range(
    text: &str,
    start_utf16: usize,
    end_utf16: usize,
) -> Result<Range<usize>, KestrelStatus> {
    if start_utf16 > end_utf16 {
        return Err(KestrelStatus::InvalidArgument);
    }
    Ok(utf16_to_byte(text, start_utf16)?..utf16_to_byte(text, end_utf16)?)
}

/// Advances a char scan to `target` byte offset, tracking the UTF-16
/// offset at the same time. Boundaries are visited in non-decreasing
/// order, so spans cost one pass over the text per call.
fn advance_to(
    chars: &mut std::iter::Peekable<std::str::CharIndices>,
    cur_byte: &mut usize,
    cur_utf16: &mut usize,
    target: usize,
) {
    while *cur_byte < target {
        match chars.next() {
            Some((byte_idx, ch)) => {
                *cur_utf16 += ch.len_utf16();
                *cur_byte = byte_idx + ch.len_utf8();
            }
            None => break,
        }
    }
}

/// Converts syntax spans (sorted, disjoint byte ranges) into C spans
/// with matching UTF-16 ranges, in one running scan over the text.
fn convert_spans(text: &str, spans: &[kestrel_syntax::HighlightSpan]) -> Vec<KestrelSyntaxSpan> {
    let mut out = Vec::with_capacity(spans.len());
    let mut chars = text.char_indices().peekable();
    let (mut cur_byte, mut cur_utf16) = (0usize, 0usize);
    for span in spans {
        advance_to(&mut chars, &mut cur_byte, &mut cur_utf16, span.start_byte);
        let start_utf16 = cur_utf16;
        advance_to(&mut chars, &mut cur_byte, &mut cur_utf16, span.end_byte);
        out.push(KestrelSyntaxSpan {
            start_byte: span.start_byte,
            end_byte: span.end_byte,
            start_utf16,
            end_utf16: cur_utf16,
            kind: span.scope as u32,
        });
    }
    out
}

/// The byte range of logical lines first_line up to (but excluding)
/// first_line + line_count, where lines split after each newline.
/// Returns None when the range covers no lines (zero count, or
/// first_line past the last line).
fn line_byte_range(text: &str, first_line: usize, line_count: usize) -> Option<Range<usize>> {
    if line_count == 0 {
        return None;
    }
    let mut starts = vec![0usize];
    for (idx, byte) in text.bytes().enumerate() {
        if byte == b'\n' {
            starts.push(idx + 1);
        }
    }
    if first_line >= starts.len() {
        return None;
    }
    let end_line = first_line.saturating_add(line_count).min(starts.len());
    let start = starts[first_line];
    let end = if end_line < starts.len() {
        starts[end_line]
    } else {
        text.len()
    };
    Some(start..end)
}

// ---------------------------------------------------------------------------
// Inner implementations. Exports below are thin catch_unwind wrappers.
// ---------------------------------------------------------------------------

/// Handle accessors mirroring the crate contract.
///
/// # Safety
/// `hl` must come from [`kestrel_highlighter_new`] (or be null).
unsafe fn state_mut<'a>(
    hl: *mut KestrelHighlighter,
) -> Result<&'a mut KestrelHighlighter, KestrelStatus> {
    if hl.is_null() {
        return Err(KestrelStatus::NullHandle);
    }
    // SAFETY: caller guarantees a live handle.
    Ok(unsafe { &mut *hl })
}

/// # Safety
/// `hl` must come from [`kestrel_highlighter_new`] (or be null).
unsafe fn state_ref<'a>(
    hl: *const KestrelHighlighter,
) -> Result<&'a KestrelHighlighter, KestrelStatus> {
    if hl.is_null() {
        return Err(KestrelStatus::NullHandle);
    }
    // SAFETY: caller guarantees a live handle.
    Ok(unsafe { &*hl })
}

/// Replaces the whole text and fully reparses it. `bytes` must be
/// valid UTF-8 (checked by the caller).
fn set_text_inner(state: &mut KestrelHighlighter, bytes: &[u8]) -> KestrelStatus {
    let Ok(text) = utf8_str(bytes) else {
        return KestrelStatus::InvalidUtf8;
    };
    let version = state.version.wrapping_add(1);
    let source: Arc<[u8]> = Arc::from(text.as_bytes());
    if state
        .session
        .parse_initial(&mut state.parser, source, version)
        .is_err()
    {
        return KestrelStatus::Panic;
    }
    state.text = text.to_owned();
    state.version = version;
    KestrelStatus::Ok
}

/// Applies one already-validated byte-range edit and reparses
/// synchronously. On success the session is committed, so the next
/// spans call sees the new text. Any failure before the commit leaves
/// the handle's text unchanged.
fn edit_inner(
    state: &mut KestrelHighlighter,
    range: Range<usize>,
    inserted: &[u8],
) -> KestrelStatus {
    let Ok(inserted_text) = utf8_str(inserted) else {
        return KestrelStatus::InvalidUtf8;
    };
    let mut new_text = state.text.clone();
    new_text.replace_range(range.clone(), inserted_text);
    let version = state.version.wrapping_add(1);
    let edit = ByteEdit::new(range, inserted.to_vec());
    let source: Arc<[u8]> = Arc::from(new_text.as_bytes());
    let job = state
        .session
        .apply_edit(edit, Arc::clone(&source), version, None);
    let token = CancellationToken::new();
    match job.run(&mut state.parser, state.session.highlighter(), &token) {
        Some(result) => {
            state.session.commit(result);
        }
        None => {
            // The incremental run was cancelled or failed (not expected
            // on this synchronous path); fall back to a full parse so
            // the committed tree always matches the stored text.
            if state
                .session
                .parse_initial(&mut state.parser, source, version)
                .is_err()
            {
                return KestrelStatus::Panic;
            }
        }
    }
    state.text = new_text;
    state.version = version;
    KestrelStatus::Ok
}

/// Collects the C spans overlapping a byte range of the current text.
/// The range is clamped to the text; an empty range yields no spans.
fn spans_inner(state: &mut KestrelHighlighter, range: Range<usize>) -> Vec<KestrelSyntaxSpan> {
    let start = range.start.min(state.text.len());
    let end = range.end.min(state.text.len());
    if start >= end {
        return Vec::new();
    }
    let raw = state.session.highlight_viewport(start..end);
    let raw: Vec<kestrel_syntax::HighlightSpan> = raw
        .into_iter()
        .filter(|span| span.scope != Scope::None)
        .collect();
    convert_spans(&state.text, &raw)
}

/// Writes `spans` as a core-owned list to `out` (zeroed first by the
/// caller, so errors leave it empty).
///
/// # Safety
/// `out` must be writable for one KestrelSyntaxSpanList.
unsafe fn list_out(out: *mut KestrelSyntaxSpanList, spans: Vec<KestrelSyntaxSpan>) {
    let mut spans = spans;
    let len = spans.len();
    let ptr = spans.as_mut_ptr();
    // Intentionally leak: ownership passes to the caller, who releases
    // the list exactly once with kestrel_syntax_spans_free.
    std::mem::forget(spans);
    // SAFETY: caller guarantees `out` is writable.
    unsafe {
        *out = KestrelSyntaxSpanList { ptr, len };
    }
}

// ---------------------------------------------------------------------------
// Exports.
// ---------------------------------------------------------------------------

/// Creates a highlighter for `language`: a path (such as a Java source
/// path), a bare or dotted extension, or a display name in any case,
/// resolved exactly like kestrel_editor_set_language. Returns null if
/// `language` is null, not UTF-8, unknown, or names a language with
/// no grammar (such as Blood). The new highlighter holds empty text.
/// Free it with [`kestrel_highlighter_free`].
///
/// # Safety
/// `language` must be a valid NUL-terminated string, or null.
#[no_mangle]
pub unsafe extern "C" fn kestrel_highlighter_new(
    language: *const c_char,
) -> *mut KestrelHighlighter {
    guard(|| {
        if language.is_null() {
            return std::ptr::null_mut();
        }
        // SAFETY: caller guarantees a NUL-terminated string.
        let Ok(name) = (unsafe { required_string(language) }) else {
            return std::ptr::null_mut();
        };
        let Some(lang) = supported_highlight_language(&name) else {
            return std::ptr::null_mut();
        };
        let Some(definition) = LanguageRegistry::builtin().get(lang).copied() else {
            return std::ptr::null_mut();
        };
        let Ok(mut parser) = definition.parser() else {
            return std::ptr::null_mut();
        };
        let Ok(mut session) = IncrementalSession::new(definition) else {
            return std::ptr::null_mut();
        };
        if session
            .parse_initial(&mut parser, Arc::from(&[][..]), 0)
            .is_err()
        {
            return std::ptr::null_mut();
        }
        Box::into_raw(Box::new(KestrelHighlighter {
            parser,
            session,
            text: String::new(),
            version: 0,
        }))
    })
    .unwrap_or(std::ptr::null_mut())
}

/// Frees a highlighter. Null is a no-op returning Ok.
///
/// # Safety
/// `hl` must come from [`kestrel_highlighter_new`] and must not be
/// used afterwards.
#[no_mangle]
pub unsafe extern "C" fn kestrel_highlighter_free(hl: *mut KestrelHighlighter) -> KestrelStatus {
    guard_status(|| {
        if hl.is_null() {
            return KestrelStatus::Ok;
        }
        // SAFETY: caller guarantees a live handle, unused afterwards.
        drop(unsafe { Box::from_raw(hl) });
        KestrelStatus::Ok
    })
}

/// Replaces the highlighter's whole text with `len` UTF-8 bytes at
/// `text` (not NUL-terminated; `text` may be null only when `len` is
/// 0) and does a full parse with a highlight-cache reset. Use on open,
/// document switch, or whenever an incremental edit cannot be
/// described. Returns NullHandle for a null handle, InvalidArgument
/// for a null `text` with non-zero `len`, and InvalidUtf8 for non-UTF-8
/// bytes. On any error the text is unchanged.
///
/// # Safety
/// `hl` must be a live handle (or null, reported), and `text` must
/// point at `len` readable bytes (or be null with `len` 0).
#[no_mangle]
pub unsafe extern "C" fn kestrel_highlighter_set_text(
    hl: *mut KestrelHighlighter,
    text: *const u8,
    len: usize,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(hl) }) else {
            return KestrelStatus::NullHandle;
        };
        // SAFETY: caller guarantees `len` readable bytes at `text`.
        let Ok(bytes) = (unsafe { bytes_arg(text, len) }) else {
            return KestrelStatus::InvalidArgument;
        };
        set_text_inner(state, bytes)
    })
}

/// Applies one incremental edit to the current text: replaces the
/// UTF-16 range [start_utf16, end_utf16) with `inserted_len` UTF-8
/// bytes at `inserted` (`inserted` may be null only when
/// `inserted_len` is 0), then reparses incrementally. Equal start and
/// end is an insertion; zero inserted length is a deletion. A reversed
/// range or an offset splitting a surrogate pair is InvalidArgument;
/// an offset past the end is OutOfRange; invalid UTF-8 in `inserted`
/// is InvalidUtf8. Every error leaves the text unchanged.
///
/// # Safety
/// `hl` must be a live handle (or null, reported), and `inserted`
/// must point at `inserted_len` readable bytes (or be null with
/// `inserted_len` 0).
#[no_mangle]
pub unsafe extern "C" fn kestrel_highlighter_edit_utf16(
    hl: *mut KestrelHighlighter,
    start_utf16: usize,
    end_utf16: usize,
    inserted: *const u8,
    inserted_len: usize,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(hl) }) else {
            return KestrelStatus::NullHandle;
        };
        // SAFETY: caller guarantees `inserted_len` readable bytes.
        let Ok(bytes) = (unsafe { bytes_arg(inserted, inserted_len) }) else {
            return KestrelStatus::InvalidArgument;
        };
        if start_utf16 > end_utf16 {
            return KestrelStatus::InvalidArgument;
        }
        if utf8_str(bytes).is_err() {
            return KestrelStatus::InvalidUtf8;
        }
        let range = match checked_utf16_range(&state.text, start_utf16, end_utf16) {
            Ok(range) => range,
            Err(status) => return status,
        };
        edit_inner(state, range, bytes)
    })
}

/// Byte-offset twin of [`kestrel_highlighter_edit_utf16`], for callers
/// that already track UTF-8 offsets. Same validation rules, in byte
/// units: a non-character-boundary offset is InvalidArgument.
///
/// # Safety
/// `hl` must be a live handle (or null, reported), and `inserted`
/// must point at `inserted_len` readable bytes (or be null with
/// `inserted_len` 0).
#[no_mangle]
pub unsafe extern "C" fn kestrel_highlighter_edit_bytes(
    hl: *mut KestrelHighlighter,
    start_byte: usize,
    end_byte: usize,
    inserted: *const u8,
    inserted_len: usize,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(hl) }) else {
            return KestrelStatus::NullHandle;
        };
        // SAFETY: caller guarantees `inserted_len` readable bytes.
        let Ok(bytes) = (unsafe { bytes_arg(inserted, inserted_len) }) else {
            return KestrelStatus::InvalidArgument;
        };
        if start_byte > end_byte {
            return KestrelStatus::InvalidArgument;
        }
        if utf8_str(bytes).is_err() {
            return KestrelStatus::InvalidUtf8;
        }
        let range = match checked_byte_range(&state.text, start_byte, end_byte) {
            Ok(range) => range,
            Err(status) => return status,
        };
        edit_inner(state, range, bytes)
    })
}

/// Writes the highlight spans overlapping the UTF-8 byte range
/// [start_byte, end_byte) (the visible range) to `out`. The range is
/// clamped to the text; start at or past end yields an empty list
/// with Ok. `out` is zeroed first, so every error leaves it empty.
/// The caller must free `out` with [`kestrel_syntax_spans_free`].
/// Returns InvalidArgument for a null `out` and NullHandle for a null
/// handle.
///
/// # Safety
/// `hl` must be a live handle (or null, reported), and `out` must be
/// writable for one KestrelSyntaxSpanList (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_highlighter_spans(
    hl: *mut KestrelHighlighter,
    start_byte: usize,
    end_byte: usize,
    out: *mut KestrelSyntaxSpanList,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` is writable.
        unsafe { *out = KestrelSyntaxSpanList::EMPTY };
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(hl) }) else {
            return KestrelStatus::NullHandle;
        };
        let spans = spans_inner(state, start_byte..end_byte);
        // SAFETY: `out` checked non-null and writable per contract.
        unsafe { list_out(out, spans) };
        KestrelStatus::Ok
    })
}

/// Line-based twin of [`kestrel_highlighter_spans`]: spans for logical
/// lines [first_line, first_line + line_count) (0-based), which
/// matches how the app asks today (firstLine, rowCount). Lines split
/// after each newline character. A first_line past the last line, or
/// a zero line_count, yields an empty list with Ok. `out` is zeroed
/// first, so every error leaves it empty.
///
/// # Safety
/// `hl` must be a live handle (or null, reported), and `out` must be
/// writable for one KestrelSyntaxSpanList (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_highlighter_spans_lines(
    hl: *mut KestrelHighlighter,
    first_line: usize,
    line_count: usize,
    out: *mut KestrelSyntaxSpanList,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` is writable.
        unsafe { *out = KestrelSyntaxSpanList::EMPTY };
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(hl) }) else {
            return KestrelStatus::NullHandle;
        };
        let spans = match line_byte_range(&state.text, first_line, line_count) {
            Some(range) => spans_inner(state, range),
            None => Vec::new(),
        };
        // SAFETY: `out` checked non-null and writable per contract.
        unsafe { list_out(out, spans) };
        KestrelStatus::Ok
    })
}

/// Current text length in UTF-8 bytes, or 0 for a null handle or on
/// panic.
///
/// # Safety
/// `hl` must be a live handle from [`kestrel_highlighter_new`], or null.
#[no_mangle]
pub unsafe extern "C" fn kestrel_highlighter_len_bytes(hl: *const KestrelHighlighter) -> usize {
    guard(|| {
        // SAFETY: null handle reported by state_ref.
        match unsafe { state_ref(hl) } {
            Ok(state) => state.text.len(),
            Err(_) => 0,
        }
    })
    .unwrap_or(0)
}

/// Current text length in UTF-16 code units, or 0 for a null handle
/// or on panic.
///
/// # Safety
/// `hl` must be a live handle from [`kestrel_highlighter_new`], or null.
#[no_mangle]
pub unsafe extern "C" fn kestrel_highlighter_len_utf16(hl: *const KestrelHighlighter) -> usize {
    guard(|| {
        // SAFETY: null handle reported by state_ref.
        match unsafe { state_ref(hl) } {
            Ok(state) => state.text.encode_utf16().count(),
            Err(_) => 0,
        }
    })
    .unwrap_or(0)
}

/// Frees a span list obtained from a spans export and zeroes it. A
/// null list pointer, or a list with a null pointer and zero length,
/// is a no-op returning Ok. A forged list (null pointer, non-zero
/// length) returns InvalidArgument and frees nothing.
///
/// # Safety
/// `list` must point at a KestrelSyntaxSpanList from a spans export
/// that has not been freed or mutated since; freeing twice, or
/// freeing a forged pointer, is undefined behaviour.
#[no_mangle]
pub unsafe extern "C" fn kestrel_syntax_spans_free(
    list: *mut KestrelSyntaxSpanList,
) -> KestrelStatus {
    guard_status(|| {
        if list.is_null() {
            return KestrelStatus::Ok;
        }
        // SAFETY: caller guarantees a valid, unmutated list pointer.
        let list_ref = unsafe { &mut *list };
        if list_ref.ptr.is_null() {
            return if list_ref.len == 0 {
                KestrelStatus::Ok
            } else {
                KestrelStatus::InvalidArgument
            };
        }
        // SAFETY: caller guarantees the spans came from a core export,
        // are exclusively owned by the caller, and are freed exactly
        // once. Length 0 with a dangling aligned pointer is fine: the
        // reconstructed empty box drops nothing.
        let boxed = unsafe {
            Box::from_raw(std::ptr::slice_from_raw_parts_mut(
                list_ref.ptr,
                list_ref.len,
            ))
        };
        drop(boxed);
        list_ref.ptr = std::ptr::null_mut();
        list_ref.len = 0;
        KestrelStatus::Ok
    })
}

/// Stable capture name of a token kind (such as the keyword or
/// function-call names), as a static NUL-terminated string owned by
/// core (do not free). Unknown kinds return the plain-text name. Lets
/// the app map kinds to its theme without hard-coding numbers.
#[no_mangle]
pub extern "C" fn kestrel_syntax_kind_name(kind: u32) -> *const c_char {
    guard(|| match Scope::ALL.get(kind as usize).copied() {
        Some(Scope::Comment) => c"comment".as_ptr(),
        Some(Scope::String) => c"string".as_ptr(),
        Some(Scope::StringEscape) => c"string.escape".as_ptr(),
        Some(Scope::Number) => c"number".as_ptr(),
        Some(Scope::Character) => c"character".as_ptr(),
        Some(Scope::Bool) => c"constant.builtin".as_ptr(),
        Some(Scope::Keyword) => c"keyword".as_ptr(),
        Some(Scope::KeywordControl) => c"keyword.control".as_ptr(),
        Some(Scope::Type) => c"type".as_ptr(),
        Some(Scope::TypeBuiltin) => c"type.builtin".as_ptr(),
        Some(Scope::Function) => c"function".as_ptr(),
        Some(Scope::FunctionCall) => c"function.call".as_ptr(),
        Some(Scope::Variable) => c"variable".as_ptr(),
        Some(Scope::VariableParameter) => c"variable.parameter".as_ptr(),
        Some(Scope::Property) => c"property".as_ptr(),
        Some(Scope::Constant) => c"constant".as_ptr(),
        Some(Scope::Macro) => c"macro".as_ptr(),
        Some(Scope::Attribute) => c"attribute".as_ptr(),
        Some(Scope::Lifetime) => c"lifetime".as_ptr(),
        Some(Scope::Module) => c"module".as_ptr(),
        Some(Scope::Operator) => c"operator".as_ptr(),
        Some(Scope::Punctuation) => c"punctuation".as_ptr(),
        // Scope::None and every unknown kind.
        _ => c"none".as_ptr(),
    })
    .unwrap_or_else(|_| c"none".as_ptr())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::{CStr, CString};

    fn new_hl(language: &str) -> *mut KestrelHighlighter {
        let lang = CString::new(language).unwrap();
        let hl = unsafe { kestrel_highlighter_new(lang.as_ptr()) };
        assert!(!hl.is_null(), "language {language:?} should resolve");
        hl
    }

    fn set_text(hl: *mut KestrelHighlighter, text: &str) -> KestrelStatus {
        unsafe { kestrel_highlighter_set_text(hl, text.as_ptr(), text.len()) }
    }

    fn spans_slice(list: &KestrelSyntaxSpanList) -> &[KestrelSyntaxSpan] {
        if list.len == 0 {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(list.ptr, list.len) }
        }
    }

    /// Fetches, copies out, and frees the spans for a byte range.
    fn fetch_spans(
        hl: *mut KestrelHighlighter,
        start_byte: usize,
        end_byte: usize,
    ) -> Vec<KestrelSyntaxSpan> {
        let mut list = KestrelSyntaxSpanList::EMPTY;
        assert_eq!(
            unsafe { kestrel_highlighter_spans(hl, start_byte, end_byte, &mut list) },
            KestrelStatus::Ok
        );
        let spans = spans_slice(&list).to_vec();
        assert_eq!(
            unsafe { kestrel_syntax_spans_free(&mut list) },
            KestrelStatus::Ok
        );
        spans
    }

    fn fetch_spans_lines(
        hl: *mut KestrelHighlighter,
        first_line: usize,
        line_count: usize,
    ) -> Vec<KestrelSyntaxSpan> {
        let mut list = KestrelSyntaxSpanList::EMPTY;
        assert_eq!(
            unsafe { kestrel_highlighter_spans_lines(hl, first_line, line_count, &mut list) },
            KestrelStatus::Ok
        );
        let spans = spans_slice(&list).to_vec();
        assert_eq!(
            unsafe { kestrel_syntax_spans_free(&mut list) },
            KestrelStatus::Ok
        );
        spans
    }

    fn all_spans(hl: *mut KestrelHighlighter) -> Vec<KestrelSyntaxSpan> {
        let len = unsafe { kestrel_highlighter_len_bytes(hl) };
        fetch_spans(hl, 0, len)
    }

    fn free_hl(hl: *mut KestrelHighlighter) {
        assert_eq!(unsafe { kestrel_highlighter_free(hl) }, KestrelStatus::Ok);
    }

    fn kind_of(_text: &str, span: &KestrelSyntaxSpan) -> Scope {
        Scope::ALL
            .iter()
            .copied()
            .find(|scope| *scope as u32 == span.kind)
            .unwrap_or(Scope::None)
    }

    fn assert_well_formed(text: &str, spans: &[KestrelSyntaxSpan]) {
        let mut prev_end = 0usize;
        for span in spans {
            assert!(span.start_byte >= prev_end, "overlap/unsorted: {span:?}");
            assert!(span.start_byte < span.end_byte, "empty span: {span:?}");
            assert_ne!(span.kind, Scope::None as u32, "plain span: {span:?}");
            assert_eq!(
                span.start_utf16,
                text[..span.start_byte].encode_utf16().count(),
                "start_utf16 mismatch: {span:?}"
            );
            assert_eq!(
                span.end_utf16,
                text[..span.end_byte].encode_utf16().count(),
                "end_utf16 mismatch: {span:?}"
            );
            prev_end = span.end_byte;
        }
    }

    #[test]
    fn set_text_then_spans_kinds_sorted_and_clipped() {
        let hl = new_hl("rs");
        let text = "fn main() { let s = \"hi\"; } // note\n";
        assert_eq!(set_text(hl, text), KestrelStatus::Ok);
        assert_eq!(unsafe { kestrel_highlighter_len_bytes(hl) }, text.len());
        assert_eq!(
            unsafe { kestrel_highlighter_len_utf16(hl) },
            text.encode_utf16().count()
        );
        let spans = all_spans(hl);
        assert_well_formed(text, &spans);
        let at = |needle: &str| {
            let start = text.find(needle).unwrap();
            spans
                .iter()
                .find(|span| span.start_byte == start)
                .unwrap_or_else(|| panic!("no span starting at {needle:?}"))
        };
        assert_eq!(kind_of(text, at("fn")), Scope::Keyword);
        assert_eq!(kind_of(text, at("\"hi\"")), Scope::String);
        assert_eq!(kind_of(text, at("//")), Scope::Comment);

        // Clipping: a range inside the string literal clips the span.
        let inner = text.find("hi").unwrap();
        let clipped = fetch_spans(hl, inner, inner + 1);
        assert_eq!(clipped.len(), 1);
        assert_eq!(clipped[0].start_byte, inner);
        assert_eq!(clipped[0].end_byte, inner + 1);
        assert_eq!(kind_of(text, &clipped[0]), Scope::String);

        // Empty and inverted ranges are empty with Ok; a range past
        // the end clamps to the text.
        assert!(fetch_spans(hl, 5, 5).is_empty());
        assert!(fetch_spans(hl, 9, 3).is_empty());
        assert_eq!(fetch_spans(hl, 0, usize::MAX), spans);
        free_hl(hl);
    }

    fn utf16_offset(text: &str, byte_offset: usize) -> usize {
        text[..byte_offset].encode_utf16().count()
    }

    fn byte_offset_of_utf16(text: &str, utf16_offset: usize) -> usize {
        let mut pos = 0usize;
        for (byte_idx, ch) in text.char_indices() {
            if pos == utf16_offset {
                return byte_idx;
            }
            pos += ch.len_utf16();
        }
        assert_eq!(pos, utf16_offset, "utf16 offset past end in test helper");
        text.len()
    }

    /// Applies one UTF-16 edit through the ABI and mirrors it into
    /// `mirror`, asserting incremental spans equal a fresh full parse
    /// of the mirrored text after the edit.
    fn edit_utf16_and_compare(
        hl: *mut KestrelHighlighter,
        mirror: &mut String,
        start_utf16: usize,
        end_utf16: usize,
        inserted: &str,
    ) {
        assert_eq!(
            unsafe {
                kestrel_highlighter_edit_utf16(
                    hl,
                    start_utf16,
                    end_utf16,
                    inserted.as_ptr(),
                    inserted.len(),
                )
            },
            KestrelStatus::Ok
        );
        let start_byte = byte_offset_of_utf16(mirror, start_utf16);
        let end_byte = byte_offset_of_utf16(mirror, end_utf16);
        mirror.replace_range(start_byte..end_byte, inserted);
        assert_eq!(unsafe { kestrel_highlighter_len_bytes(hl) }, mirror.len());
        assert_eq!(
            unsafe { kestrel_highlighter_len_utf16(hl) },
            mirror.encode_utf16().count()
        );
        let incremental = all_spans(hl);
        assert_well_formed(mirror, &incremental);
        let fresh = new_hl("rs");
        assert_eq!(set_text(fresh, mirror), KestrelStatus::Ok);
        assert_eq!(
            incremental,
            all_spans(fresh),
            "incremental spans diverged from a fresh parse of {mirror:?}"
        );
        free_hl(fresh);
    }

    #[test]
    fn incremental_edits_match_fresh_parse_including_multibyte() {
        let hl = new_hl("rs");
        let mut mirror = String::from("fn a() { let x = 1; }\n");
        assert_eq!(set_text(hl, &mirror), KestrelStatus::Ok);

        // Replace "1" with multi-byte text (emoji + accented char).
        let one = mirror.find('1').unwrap();
        let at_one = utf16_offset(&mirror, one);
        edit_utf16_and_compare(hl, &mut mirror, at_one, at_one + 1, "\u{1F600}\u{e9}");

        // Insert a comment line with CJK text at the very start.
        edit_utf16_and_compare(hl, &mut mirror, 0, 0, "// \u{65E5}\u{672C}\n");

        // Insert accented text in the middle of the line.
        let semi = mirror.find(';').unwrap();
        let at_semi = utf16_offset(&mirror, semi);
        edit_utf16_and_compare(hl, &mut mirror, at_semi, at_semi, " \u{e9}\u{e9}");

        // Delete the emoji again (2 UTF-16 units, 4 bytes).
        let emoji_byte = mirror.find('\u{1F600}').unwrap();
        let emoji16 = utf16_offset(&mirror, emoji_byte);
        edit_utf16_and_compare(hl, &mut mirror, emoji16, emoji16 + 2, "42");

        // Byte-offset twin: append a new line.
        let end = mirror.len();
        assert_eq!(
            unsafe {
                kestrel_highlighter_edit_bytes(
                    hl,
                    end,
                    end,
                    b"fn b() {}\n".as_ptr(),
                    b"fn b() {}\n".len(),
                )
            },
            KestrelStatus::Ok
        );
        mirror.push_str("fn b() {}\n");
        let fresh = new_hl("rs");
        assert_eq!(set_text(fresh, &mirror), KestrelStatus::Ok);
        assert_eq!(all_spans(hl), all_spans(fresh));
        free_hl(fresh);
        free_hl(hl);
    }

    #[test]
    fn utf16_offsets_are_right_around_multibyte_text() {
        let hl = new_hl("rs");
        // "// " (3 bytes, 3 units) + é (2 bytes, 1 unit) + emoji
        // (4 bytes, 2 units) + newline (1 byte, 1 unit): "fn" starts
        // at byte 10 but UTF-16 offset 7.
        let text = "// \u{e9}\u{1F600}\nfn f() {}\n";
        assert_eq!(set_text(hl, text), KestrelStatus::Ok);
        let spans = all_spans(hl);
        assert_well_formed(text, &spans);
        let fn_span = spans
            .iter()
            .find(|span| span.start_byte == 10)
            .expect("span for fn keyword");
        assert_eq!(fn_span.start_utf16, 7);
        assert_eq!(fn_span.end_byte, 12);
        assert_eq!(fn_span.end_utf16, 9);
        assert_eq!(kind_of(text, fn_span), Scope::Keyword);
        free_hl(hl);
    }

    #[test]
    fn spans_lines_matches_spans_over_equivalent_bytes() {
        let hl = new_hl("rs");
        let text = "fn a() { let x = \"one\"; }\nfn b() { let y = \"two\"; } // tail\nfn c() {}\n";
        assert_eq!(set_text(hl, text), KestrelStatus::Ok);
        let line1_start = text.find("fn b()").unwrap();
        let line2_start = text.find("fn c()").unwrap();
        assert_eq!(
            fetch_spans_lines(hl, 1, 1),
            fetch_spans(hl, line1_start, line2_start)
        );
        assert_eq!(
            fetch_spans_lines(hl, 1, 2),
            fetch_spans(hl, line1_start, text.len())
        );
        assert_eq!(fetch_spans_lines(hl, 0, 3), all_spans(hl));
        // Past the last line and zero count are empty with Ok.
        assert!(fetch_spans_lines(hl, 3, 1).is_empty());
        assert!(fetch_spans_lines(hl, 99, 5).is_empty());
        assert!(fetch_spans_lines(hl, 0, 0).is_empty());
        // Saturating count clamps to the end of the text.
        assert_eq!(
            fetch_spans_lines(hl, 2, usize::MAX),
            fetch_spans_lines(hl, 2, 1)
        );
        free_hl(hl);
    }

    #[test]
    fn languages_resolve_and_unknown_or_null_do_not() {
        for language in [
            "java",
            ".rs",
            "Main.swift",
            "C++",
            "TypeScript",
            "src/Day01.java",
        ] {
            let hl = new_hl(language);
            assert_eq!(
                unsafe { kestrel_highlighter_len_bytes(hl) },
                0,
                "fresh highlighter for {language:?} should hold empty text"
            );
            free_hl(hl);
        }
        for language in ["blood", "Blood", "boguslang", ""] {
            let lang = CString::new(language).unwrap();
            let hl = unsafe { kestrel_highlighter_new(lang.as_ptr()) };
            assert!(hl.is_null(), "language {language:?} should not resolve");
        }
        assert!(unsafe { kestrel_highlighter_new(std::ptr::null()) }.is_null());
        // Invalid UTF-8 designator.
        let bad = CString::new(vec![0xFFu8]).unwrap();
        assert!(unsafe { kestrel_highlighter_new(bad.as_ptr()) }.is_null());
    }

    #[test]
    fn errors_leave_text_unchanged_and_follow_the_contract() {
        let hl = new_hl("rs");
        let text = "fn a() { let x = \"\u{1F600}\u{e9}\"; }\n";
        assert_eq!(set_text(hl, text), KestrelStatus::Ok);
        let before = all_spans(hl);
        let before_len = unsafe { kestrel_highlighter_len_bytes(hl) };
        let unchanged = |hl: *mut KestrelHighlighter| {
            assert_eq!(unsafe { kestrel_highlighter_len_bytes(hl) }, before_len);
            assert_eq!(all_spans(hl), before);
        };

        // Null handle everywhere.
        assert_eq!(
            unsafe { kestrel_highlighter_set_text(std::ptr::null_mut(), text.as_ptr(), 1) },
            KestrelStatus::NullHandle
        );
        assert_eq!(
            unsafe { kestrel_highlighter_edit_utf16(std::ptr::null_mut(), 0, 0, text.as_ptr(), 0) },
            KestrelStatus::NullHandle
        );
        assert_eq!(
            unsafe { kestrel_highlighter_edit_bytes(std::ptr::null_mut(), 0, 0, text.as_ptr(), 0) },
            KestrelStatus::NullHandle
        );
        let mut list = KestrelSyntaxSpanList {
            ptr: std::ptr::null_mut(),
            len: 7,
        };
        assert_eq!(
            unsafe { kestrel_highlighter_spans(std::ptr::null_mut(), 0, 1, &mut list) },
            KestrelStatus::NullHandle
        );
        assert_eq!(list.len, 0, "out must be zeroed on error");
        assert!(list.ptr.is_null());
        assert_eq!(
            unsafe { kestrel_highlighter_spans_lines(std::ptr::null_mut(), 0, 1, &mut list) },
            KestrelStatus::NullHandle
        );
        assert_eq!(
            unsafe { kestrel_highlighter_len_bytes(std::ptr::null()) },
            0
        );
        assert_eq!(
            unsafe { kestrel_highlighter_len_utf16(std::ptr::null()) },
            0
        );
        assert_eq!(
            unsafe { kestrel_highlighter_free(std::ptr::null_mut()) },
            KestrelStatus::Ok
        );

        // Null out pointer.
        assert_eq!(
            unsafe { kestrel_highlighter_spans(hl, 0, 1, std::ptr::null_mut()) },
            KestrelStatus::InvalidArgument
        );
        assert_eq!(
            unsafe { kestrel_highlighter_spans_lines(hl, 0, 1, std::ptr::null_mut()) },
            KestrelStatus::InvalidArgument
        );
        unchanged(hl);

        // Null text with non-zero length (set_text and both edits).
        assert_eq!(
            unsafe { kestrel_highlighter_set_text(hl, std::ptr::null(), 3) },
            KestrelStatus::InvalidArgument
        );
        assert_eq!(
            unsafe { kestrel_highlighter_edit_utf16(hl, 0, 0, std::ptr::null(), 3) },
            KestrelStatus::InvalidArgument
        );
        assert_eq!(
            unsafe { kestrel_highlighter_edit_bytes(hl, 0, 0, std::ptr::null(), 3) },
            KestrelStatus::InvalidArgument
        );
        unchanged(hl);

        // Null text with zero length clears the text for set_text and
        // is a valid deletion-shaped edit; restore afterwards.
        assert_eq!(
            unsafe { kestrel_highlighter_set_text(hl, std::ptr::null(), 0) },
            KestrelStatus::Ok
        );
        assert_eq!(unsafe { kestrel_highlighter_len_bytes(hl) }, 0);
        assert_eq!(set_text(hl, text), KestrelStatus::Ok);
        unchanged(hl);

        // Invalid UTF-8 in set_text and in inserted bytes.
        let bad: [u8; 2] = [0xFF, 0xFE];
        assert_eq!(
            unsafe { kestrel_highlighter_set_text(hl, bad.as_ptr(), bad.len()) },
            KestrelStatus::InvalidUtf8
        );
        assert_eq!(
            unsafe { kestrel_highlighter_edit_utf16(hl, 0, 0, bad.as_ptr(), bad.len()) },
            KestrelStatus::InvalidUtf8
        );
        assert_eq!(
            unsafe { kestrel_highlighter_edit_bytes(hl, 0, 0, bad.as_ptr(), bad.len()) },
            KestrelStatus::InvalidUtf8
        );
        unchanged(hl);

        // Reversed ranges.
        assert_eq!(
            unsafe { kestrel_highlighter_edit_utf16(hl, 3, 2, text.as_ptr(), 0) },
            KestrelStatus::InvalidArgument
        );
        assert_eq!(
            unsafe { kestrel_highlighter_edit_bytes(hl, 3, 2, text.as_ptr(), 0) },
            KestrelStatus::InvalidArgument
        );
        unchanged(hl);

        // Past-the-end offsets.
        let huge = before_len + 100;
        assert_eq!(
            unsafe { kestrel_highlighter_edit_utf16(hl, huge, huge, text.as_ptr(), 0) },
            KestrelStatus::OutOfRange
        );
        assert_eq!(
            unsafe { kestrel_highlighter_edit_bytes(hl, huge, huge, text.as_ptr(), 0) },
            KestrelStatus::OutOfRange
        );
        assert_eq!(
            unsafe { kestrel_highlighter_edit_bytes(hl, 0, huge, text.as_ptr(), 0) },
            KestrelStatus::OutOfRange
        );
        unchanged(hl);

        // Surrogate-splitting UTF-16 offset (inside the emoji) and
        // non-boundary byte offset (inside the emoji and inside é).
        let emoji_byte = text.find('\u{1F600}').unwrap();
        let emoji16 = utf16_offset(text, emoji_byte);
        assert_eq!(
            unsafe {
                kestrel_highlighter_edit_utf16(hl, emoji16 + 1, emoji16 + 1, text.as_ptr(), 0)
            },
            KestrelStatus::InvalidArgument
        );
        assert_eq!(
            unsafe {
                kestrel_highlighter_edit_bytes(hl, emoji_byte + 1, emoji_byte + 1, text.as_ptr(), 0)
            },
            KestrelStatus::InvalidArgument
        );
        let e_byte = text.find('\u{e9}').unwrap();
        assert_eq!(
            unsafe { kestrel_highlighter_edit_bytes(hl, e_byte + 1, e_byte + 1, text.as_ptr(), 0) },
            KestrelStatus::InvalidArgument
        );
        unchanged(hl);

        // Freeing: null list, empty list, and a real list (which is
        // zeroed by the free).
        assert_eq!(
            unsafe { kestrel_syntax_spans_free(std::ptr::null_mut()) },
            KestrelStatus::Ok
        );
        let mut empty = KestrelSyntaxSpanList::EMPTY;
        assert_eq!(
            unsafe { kestrel_syntax_spans_free(&mut empty) },
            KestrelStatus::Ok
        );
        let mut real = KestrelSyntaxSpanList::EMPTY;
        assert_eq!(
            unsafe { kestrel_highlighter_spans(hl, 0, before_len, &mut real) },
            KestrelStatus::Ok
        );
        assert_eq!(spans_slice(&real), before.as_slice());
        assert_eq!(
            unsafe { kestrel_syntax_spans_free(&mut real) },
            KestrelStatus::Ok
        );
        assert_eq!(real.len, 0);
        assert!(real.ptr.is_null());

        free_hl(hl);
    }

    #[test]
    fn kind_names_match_scope_capture_names() {
        let name = |kind: u32| -> String {
            let ptr = kestrel_syntax_kind_name(kind);
            assert!(!ptr.is_null());
            unsafe { CStr::from_ptr(ptr) }
                .to_string_lossy()
                .into_owned()
        };
        assert_eq!(name(Scope::None as u32), "none");
        assert_eq!(name(Scope::Keyword as u32), "keyword");
        assert_eq!(name(Scope::FunctionCall as u32), "function.call");
        assert_eq!(name(Scope::StringEscape as u32), "string.escape");
        assert_eq!(name(Scope::Punctuation as u32), "punctuation");
        assert_eq!(name(u32::MAX), "none");
        for scope in Scope::ALL {
            assert_eq!(name(*scope as u32), scope.capture_name());
        }
    }
}
