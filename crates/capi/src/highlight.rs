//! Direct highlight-span C ABI (issue #834): text and incremental edits
//! in, highlight spans for a visible range out, without routing through
//! a shadow editor and its frame blobs.
//!
//! A [`KestrelHighlighter`] holds one document's text plus the
//! [`IncrementalSession`] for its language. [`kestrel_highlighter_set_text`]
//! replaces the whole text with a full parse; the `edit_*` exports apply
//! one incremental edit and reparse on the calling thread, committing
//! before they return, so the next spans call always reflects the latest
//! text. There is no background job and no settle window on this path.
//!
//! # Offset units
//!
//! - **Byte offsets** are UTF-8 byte offsets into the text the
//!   highlighter currently holds. Edit offsets must fall on UTF-8
//!   character boundaries.
//! - **UTF-16 offsets** are offsets in UTF-16 code units into the same
//!   text, i.e. offsets into the UTF-16 view of the text. They must not
//!   split a surrogate pair.
//! - Swift `Character` indices (grapheme clusters) are a third unit;
//!   they are not the same as UTF-16 offsets and core does not return
//!   them. Callers that need them convert with their own offset map.
//!
//! Returned spans are half-open `[start, end)`, sorted by start,
//! non-overlapping, non-empty, and clipped to the requested range.
//! Plain text (token kind 0) is not emitted. Spans from incremental
//! edits are identical to spans from a fresh full parse of the same
//! final text.
//!
//! Not thread-safe: use one highlighter per thread, like the editor
//! handle.

use crate::editor::supported_highlight_language;
use crate::{guard, guard_status, KestrelStatus};
use kestrel_syntax::{
    ByteEdit, CancellationToken, CommitOutcome, IncrementalSession, LanguageDefinition,
    LanguageRegistry, Parser, Scope,
};
use std::ffi::{c_char, CStr};
use std::ops::Range;
use std::sync::Arc;

// ---------------------------------------------------------------------------
// ABI types.
// ---------------------------------------------------------------------------

/// One highlight span. All offsets are into the highlighter's current
/// text, in both units at once: the byte offsets index the UTF-8 bytes
/// and the UTF-16 offsets index the UTF-16 view of the same text, so a
/// caller speaking either unit can use a span without converting.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KestrelSyntaxSpan {
    /// Inclusive UTF-8 byte offset of the span start.
    pub start_byte: usize,
    /// Exclusive UTF-8 byte offset of the span end.
    pub end_byte: usize,
    /// Inclusive UTF-16 code-unit offset of the span start.
    pub start_utf16: usize,
    /// Exclusive UTF-16 code-unit offset of the span end.
    pub end_utf16: usize,
    /// Token kind: the `kestrel_syntax::Scope` discriminant (0 is plain
    /// text and is never emitted, ... 23 is Punctuation). Map kinds to
    /// names with `kestrel_syntax_kind_name` instead of hard-coding
    /// numbers.
    pub kind: u32,
}

/// Core-owned span array, filled by `kestrel_highlighter_spans` and
/// `kestrel_highlighter_spans_lines`. Release it exactly once with
/// `kestrel_syntax_spans_free`. When `len` is 0 the list is empty and
/// `ptr` may be null or dangling; treat `len == 0` as empty and never
/// read through `ptr` in that case.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct KestrelSyntaxSpanList {
    /// Pointer to the first span (core-owned until freed).
    pub ptr: *mut KestrelSyntaxSpan,
    /// Number of spans at `ptr`.
    pub len: usize,
}

impl KestrelSyntaxSpanList {
    /// The zeroed, empty list: null pointer, zero length. Safe to pass
    /// to `kestrel_syntax_spans_free`.
    pub const EMPTY: Self = Self {
        ptr: std::ptr::null_mut(),
        len: 0,
    };
}

/// Opaque highlighter handle. Created by `kestrel_highlighter_new`,
/// released by `kestrel_highlighter_free`; never construct or inspect
/// one directly. Not thread-safe: use one highlighter per thread.
pub struct KestrelHighlighter {
    definition: LanguageDefinition,
    session: IncrementalSession,
    parser: Parser,
    text: String,
    version: u64,
}

// ---------------------------------------------------------------------------
// Offset conversion. The held text is always valid UTF-8; conversions
// scan it linearly (documents on this path are capped by the caller).
// ---------------------------------------------------------------------------

/// The byte offset of UTF-16 offset `target` in `text`, rejecting an
/// offset past the end ([`KestrelStatus::OutOfRange`]) or one splitting
/// a surrogate pair ([`KestrelStatus::InvalidArgument`]).
fn byte_offset_for_utf16(text: &str, target: usize) -> Result<usize, KestrelStatus> {
    let mut utf16 = 0usize;
    for (byte, ch) in text.char_indices() {
        if utf16 == target {
            return Ok(byte);
        }
        let width = ch.len_utf16();
        if utf16 < target && target < utf16 + width {
            // Inside a two-unit character: the offset splits its
            // surrogate pair.
            return Err(KestrelStatus::InvalidArgument);
        }
        utf16 += width;
    }
    if utf16 == target {
        Ok(text.len())
    } else {
        Err(KestrelStatus::OutOfRange)
    }
}

/// Validates a UTF-16 range and converts it to the equivalent byte
/// range. A reversed range is [`KestrelStatus::InvalidArgument`]; an
/// offset past the end is [`KestrelStatus::OutOfRange`]; a
/// surrogate-splitting offset is [`KestrelStatus::InvalidArgument`].
fn byte_range_for_utf16(
    text: &str,
    start_utf16: usize,
    end_utf16: usize,
) -> Result<Range<usize>, KestrelStatus> {
    if start_utf16 > end_utf16 {
        return Err(KestrelStatus::InvalidArgument);
    }
    let start = byte_offset_for_utf16(text, start_utf16)?;
    let end = byte_offset_for_utf16(text, end_utf16)?;
    Ok(start..end)
}

/// Validates a byte range against `text`. A reversed range is
/// [`KestrelStatus::InvalidArgument`]; an offset past the end is
/// [`KestrelStatus::OutOfRange`]; an offset inside a multi-byte
/// character is [`KestrelStatus::InvalidArgument`].
fn byte_range_checked(text: &str, start: usize, end: usize) -> Result<Range<usize>, KestrelStatus> {
    if start > end {
        return Err(KestrelStatus::InvalidArgument);
    }
    if end > text.len() {
        return Err(KestrelStatus::OutOfRange);
    }
    if !text.is_char_boundary(start) || !text.is_char_boundary(end) {
        return Err(KestrelStatus::InvalidArgument);
    }
    Ok(start..end)
}

/// The largest char boundary at or before `byte` (clamped to the text).
fn floor_char_boundary(text: &str, byte: usize) -> usize {
    let mut boundary = byte.min(text.len());
    while boundary > 0 && !text.is_char_boundary(boundary) {
        boundary -= 1;
    }
    boundary
}

/// The smallest char boundary at or after `byte` (clamped to the text).
fn ceil_char_boundary(text: &str, byte: usize) -> usize {
    let mut boundary = byte.min(text.len());
    while boundary < text.len() && !text.is_char_boundary(boundary) {
        boundary += 1;
    }
    boundary
}

/// Running byte-to-UTF-16 converter for a sorted sequence of byte
/// offsets: each query continues the scan where the previous one
/// stopped, so converting every span boundary of a call costs one pass
/// over the spanned text rather than a rescan per span. An offset
/// inside a multi-byte character floors to that character's start.
struct Utf16Cursor {
    byte: usize,
    utf16: usize,
}

impl Utf16Cursor {
    fn new() -> Self {
        Self { byte: 0, utf16: 0 }
    }

    /// The UTF-16 offset of `target_byte`, advancing the scan.
    /// `target_byte` must be at or after every previous query and at
    /// or before `text.len()`.
    fn offset(&mut self, text: &str, target_byte: usize) -> usize {
        while self.byte < target_byte {
            let ch = text[self.byte..]
                .chars()
                .next()
                .expect("cursor byte is a char boundary inside the text");
            let next = self.byte + ch.len_utf8();
            if next > target_byte {
                break;
            }
            self.byte = next;
            self.utf16 += ch.len_utf16();
        }
        self.utf16
    }
}

/// The byte offset at which logical line `line` starts, or `None` when
/// `line` is past the last line. Lines split on newline bytes; like
/// the editor buffer, an empty text has one (empty) line and a
/// trailing newline starts a final empty line.
fn line_start_byte(text: &str, line: usize) -> Option<usize> {
    if line == 0 {
        return Some(0);
    }
    let mut current = 0usize;
    for (byte, ch) in text.char_indices() {
        if ch == '\n' {
            current += 1;
            if current == line {
                return Some(byte + 1);
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Inner implementations. Exports below are thin catch_unwind wrappers.
// ---------------------------------------------------------------------------

/// # Safety
/// `hl` must be a live handle or null (reported, not dereferenced).
unsafe fn highlighter_mut<'a>(
    hl: *mut KestrelHighlighter,
) -> Result<&'a mut KestrelHighlighter, KestrelStatus> {
    if hl.is_null() {
        return Err(KestrelStatus::NullHandle);
    }
    // SAFETY: caller guarantees `hl` is a live handle.
    Ok(unsafe { &mut *hl })
}

/// # Safety
/// `hl` must be a live handle or null (reported, not dereferenced).
unsafe fn highlighter_ref<'a>(
    hl: *const KestrelHighlighter,
) -> Result<&'a KestrelHighlighter, KestrelStatus> {
    if hl.is_null() {
        return Err(KestrelStatus::NullHandle);
    }
    // SAFETY: caller guarantees `hl` is a live handle.
    Ok(unsafe { &*hl })
}

/// Reads the `len` bytes at `ptr` (null is only allowed with `len` 0).
///
/// # Safety
/// `ptr` must point at `len` readable bytes, or be null with `len` 0.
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

/// Parses `text` into a fresh session and swaps it in, so a parse
/// failure leaves the previous text and session untouched. Each
/// success bumps the version so later incremental edits always commit
/// as newer than the committed tree.
fn reparse_full(hl: &mut KestrelHighlighter, text: &str) -> KestrelStatus {
    let Ok(mut session) = IncrementalSession::new(hl.definition) else {
        return KestrelStatus::Panic;
    };
    let version = hl.version.wrapping_add(1);
    if session
        .parse_initial(&mut hl.parser, Arc::from(text.as_bytes()), version)
        .is_err()
    {
        return KestrelStatus::Panic;
    }
    hl.session = session;
    hl.version = version;
    hl.text = text.to_owned();
    KestrelStatus::Ok
}

/// Applies a fully validated byte-range edit: builds the new text,
/// reparses incrementally on this thread and commits before returning.
/// If the incremental job cannot run or commit, falls back to a fresh
/// full parse of the new text, so the committed state always matches
/// the returned text. On error the held text is unchanged.
fn apply_edit_checked(
    hl: &mut KestrelHighlighter,
    range: Range<usize>,
    inserted: &str,
) -> KestrelStatus {
    let mut new_text = String::with_capacity(hl.text.len() + inserted.len());
    new_text.push_str(&hl.text[..range.start]);
    new_text.push_str(inserted);
    new_text.push_str(&hl.text[range.end..]);

    let version = hl.version.wrapping_add(1);
    let edit = ByteEdit::new(range, inserted.as_bytes().to_vec());
    let job = hl
        .session
        .apply_edit(edit, Arc::from(new_text.as_bytes()), version, None);
    let token = CancellationToken::new();
    let committed = job
        .run(&mut hl.parser, hl.session.highlighter(), &token)
        .is_some_and(|result| hl.session.commit(result) == CommitOutcome::Applied);
    if committed {
        hl.version = version;
        hl.text = new_text;
        return KestrelStatus::Ok;
    }
    // The incremental path failed (practically unreachable: the parser
    // and query were built when the highlighter was created). A fresh
    // full parse of the same text yields the same spans.
    reparse_full(hl, &new_text)
}

fn set_text_impl(hl: *mut KestrelHighlighter, text: *const u8, len: usize) -> KestrelStatus {
    // SAFETY: null handle is reported by highlighter_mut.
    let Ok(hl) = (unsafe { highlighter_mut(hl) }) else {
        return KestrelStatus::NullHandle;
    };
    // SAFETY: caller guarantees `len` readable bytes at `text` (or
    // null with `len` 0, reported by bytes_arg).
    let Ok(bytes) = (unsafe { bytes_arg(text, len) }) else {
        return KestrelStatus::InvalidArgument;
    };
    let Ok(valid) = std::str::from_utf8(bytes) else {
        return KestrelStatus::InvalidUtf8;
    };
    reparse_full(hl, valid)
}

/// The shared body of the two edit exports once the range is in byte
/// coordinates: inserted bytes are validated (UTF-8 first, like the
/// buffer insert export) before the range is checked by the caller.
fn edit_impl(
    hl: *mut KestrelHighlighter,
    range: Result<Range<usize>, KestrelStatus>,
    inserted: *const u8,
    inserted_len: usize,
) -> KestrelStatus {
    // SAFETY: null handle is reported by highlighter_mut.
    let Ok(hl) = (unsafe { highlighter_mut(hl) }) else {
        return KestrelStatus::NullHandle;
    };
    // SAFETY: caller guarantees `inserted_len` readable bytes at
    // `inserted` (or null with `inserted_len` 0, reported).
    let Ok(bytes) = (unsafe { bytes_arg(inserted, inserted_len) }) else {
        return KestrelStatus::InvalidArgument;
    };
    let Ok(valid) = std::str::from_utf8(bytes) else {
        return KestrelStatus::InvalidUtf8;
    };
    let range = match range {
        Ok(range) => range,
        Err(status) => return status,
    };
    apply_edit_checked(hl, range, valid)
}

/// Converts the session's spans for a byte range into ABI spans with
/// both offset units. The range clamps to the text and snaps inward
/// to char boundaries; an empty range yields no spans.
fn spans_for_range(hl: &mut KestrelHighlighter, start_byte: usize, end_byte: usize) -> Vec<KestrelSyntaxSpan> {
    if start_byte >= end_byte {
        return Vec::new();
    }
    let start = ceil_char_boundary(&hl.text, start_byte);
    let end = floor_char_boundary(&hl.text, end_byte);
    if start >= end {
        return Vec::new();
    }
    let raw = hl.session.highlight_viewport(start..end);
    let mut cursor = Utf16Cursor::new();
    let mut spans = Vec::with_capacity(raw.len());
    for span in raw {
        if span.scope.is_plain() || span.start_byte >= span.end_byte {
            continue;
        }
        let start_utf16 = cursor.offset(&hl.text, span.start_byte);
        let end_utf16 = cursor.offset(&hl.text, span.end_byte);
        spans.push(KestrelSyntaxSpan {
            start_byte: span.start_byte,
            end_byte: span.end_byte,
            start_utf16,
            end_utf16,
            kind: span.scope as u32,
        });
    }
    spans
}

/// Writes `spans` as a freshly allocated core-owned list to `out`.
/// The allocation is intentionally leaked: ownership passes to the
/// caller, who releases it with `kestrel_syntax_spans_free`.
///
/// # Safety
/// `out` must be writable for one `KestrelSyntaxSpanList`.
unsafe fn write_span_list(out: *mut KestrelSyntaxSpanList, spans: Vec<KestrelSyntaxSpan>) {
    let boxed: Box<[KestrelSyntaxSpan]> = spans.into_boxed_slice();
    let len = boxed.len();
    let ptr = boxed.as_mut_ptr();
    // Intentionally leak: ownership passes to the caller.
    let _ = Box::into_raw(boxed);
    // SAFETY: caller guarantees `out` writable.
    unsafe {
        *out = KestrelSyntaxSpanList { ptr, len };
    }
}

/// Zeroes `out` first (so every error leaves an empty list), then
/// fills it with the spans for the byte range.
///
/// # Safety
/// `out` must be writable for one `KestrelSyntaxSpanList` or null
/// (reported); `hl` must be a live handle or null (likewise reported).
unsafe fn spans_out_impl(
    hl: *mut KestrelHighlighter,
    start_byte: usize,
    end_byte: usize,
    out: *mut KestrelSyntaxSpanList,
) -> KestrelStatus {
    if out.is_null() {
        return KestrelStatus::InvalidArgument;
    }
    // SAFETY: caller guarantees `out` writable for one span list.
    unsafe { *out = KestrelSyntaxSpanList::EMPTY };
    // SAFETY: null handle is reported by highlighter_mut, not used.
    let Ok(hl) = (unsafe { highlighter_mut(hl) }) else {
        return KestrelStatus::NullHandle;
    };
    let spans = spans_for_range(hl, start_byte, end_byte);
    // SAFETY: `out` checked non-null and writable per the contract.
    unsafe { write_span_list(out, spans) };
    KestrelStatus::Ok
}

fn spans_free_impl(list: *mut KestrelSyntaxSpanList) -> KestrelStatus {
    if list.is_null() {
        return KestrelStatus::Ok;
    }
    // SAFETY: caller guarantees `list` points at a valid span list
    // that is not mutated during this call.
    let list_ref = unsafe { &*list };
    if list_ref.ptr.is_null() {
        // Empty list (including the zeroed out-parameter on error):
        // a no-op. Zeroing below keeps a repeated free a no-op too.
    } else {
        // SAFETY: caller guarantees the slice came from a spans
        // export, is exclusively owned by the caller, and is freed
        // exactly once. Length 0 with a non-null dangling pointer is
        // fine: the reconstructed empty box drops nothing.
        let boxed = unsafe {
            Box::from_raw(std::ptr::slice_from_raw_parts_mut(
                list_ref.ptr,
                list_ref.len,
            ))
        };
        drop(boxed);
    }
    // SAFETY: caller guarantees `list` writable (an out-parameter
    // shape, like every other list this module hands out).
    unsafe { *list = KestrelSyntaxSpanList::EMPTY };
    KestrelStatus::Ok
}

/// The stable capture name of a scope as a static C string.
fn scope_name_c(scope: Scope) -> *const c_char {
    let name: &CStr = match scope {
        Scope::None => c"none",
        Scope::Comment => c"comment",
        Scope::String => c"string",
        Scope::StringEscape => c"string.escape",
        Scope::Number => c"number",
        Scope::Character => c"character",
        Scope::Bool => c"constant.builtin",
        Scope::Keyword => c"keyword",
        Scope::KeywordControl => c"keyword.control",
        Scope::Type => c"type",
        Scope::TypeBuiltin => c"type.builtin",
        Scope::Function => c"function",
        Scope::FunctionCall => c"function.call",
        Scope::Variable => c"variable",
        Scope::VariableParameter => c"variable.parameter",
        Scope::Property => c"property",
        Scope::Constant => c"constant",
        Scope::Macro => c"macro",
        Scope::Attribute => c"attribute",
        Scope::Lifetime => c"lifetime",
        Scope::Module => c"module",
        Scope::Operator => c"operator",
        Scope::Punctuation => c"punctuation",
    };
    name.as_ptr()
}

// ---------------------------------------------------------------------------
// Exports.
// ---------------------------------------------------------------------------

/// Creates a highlighter for `language`: a path ("src/Day01.java"), a
/// bare or dotted extension ("java", ".java", "rs") or a display name
/// in any case ("Java", "C++", "TypeScript"), resolved exactly like
/// `kestrel_editor_set_language`. Returns null if `language` is null,
/// not UTF-8, unknown, or names a language with no grammar (e.g.
/// Blood). The new highlighter holds empty text.
///
/// # Safety
/// `language` must be a valid NUL-terminated string, or null.
#[no_mangle]
pub unsafe extern "C" fn kestrel_highlighter_new(language: *const c_char) -> *mut KestrelHighlighter {
    guard(|| {
        if language.is_null() {
            return std::ptr::null_mut();
        }
        // SAFETY: caller guarantees `language` is NUL-terminated.
        let Ok(name) = (unsafe { CStr::from_ptr(language) }.to_str()) else {
            return std::ptr::null_mut();
        };
        let Some(resolved) = supported_highlight_language(name) else {
            return std::ptr::null_mut();
        };
        let Some(definition) = LanguageRegistry::builtin().get(resolved).copied() else {
            return std::ptr::null_mut();
        };
        let Ok(session) = IncrementalSession::new(definition) else {
            return std::ptr::null_mut();
        };
        let Ok(parser) = Parser::new(definition) else {
            return std::ptr::null_mut();
        };
        Box::into_raw(Box::new(KestrelHighlighter {
            definition,
            session,
            parser,
            text: String::new(),
            version: 0,
        }))
    })
    .unwrap_or(std::ptr::null_mut())
}

/// Frees a highlighter. Null is a no-op returning
/// [`KestrelStatus::Ok`].
///
/// # Safety
/// `hl` must come from `kestrel_highlighter_new` and must not be used
/// (or freed again) afterwards.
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
/// described. The reparse runs on the calling thread and is committed
/// before this returns, so spans requested afterwards reflect the new
/// text. On any error the previous text is unchanged.
///
/// Returns [`KestrelStatus::NullHandle`] for a null `hl`,
/// [`KestrelStatus::InvalidArgument`] for a null `text` with non-zero
/// `len`, [`KestrelStatus::InvalidUtf8`] for non-UTF-8 bytes, and
/// [`KestrelStatus::Panic`] if core code panicked.
///
/// # Safety
/// `hl` must be a live handle from `kestrel_highlighter_new` (or null,
/// reported), and `text` must point at `len` readable bytes (or be
/// null with `len` 0).
#[no_mangle]
pub unsafe extern "C" fn kestrel_highlighter_set_text(
    hl: *mut KestrelHighlighter,
    text: *const u8,
    len: usize,
) -> KestrelStatus {
    guard_status(|| set_text_impl(hl, text, len))
}

/// Applies one incremental edit to the current text: replaces the
/// UTF-16 range [start_utf16, end_utf16) with `inserted_len` UTF-8
/// bytes at `inserted` (`inserted` may be null only when
/// `inserted_len` is 0), then reparses incrementally on the calling
/// thread and commits before returning, so the next spans call
/// reflects the new text. Equal offsets are an insertion; zero-length
/// inserted bytes are a deletion. Every error leaves the text
/// unchanged.
///
/// Returns [`KestrelStatus::NullHandle`] for a null `hl`,
/// [`KestrelStatus::InvalidArgument`] for a null `inserted` with
/// non-zero `inserted_len`, a reversed range, or an offset splitting
/// a surrogate pair, [`KestrelStatus::InvalidUtf8`] for non-UTF-8
/// inserted bytes, [`KestrelStatus::OutOfRange`] for an offset past
/// the end of the text, and [`KestrelStatus::Panic`] on panic.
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
        // The range is converted against the live text, but the
        // handle and inserted-byte checks in edit_impl run first when
        // the handle is null: guard the conversion behind the same
        // null check so a null handle reports NullHandle, not a
        // range error against empty text.
        if hl.is_null() {
            return KestrelStatus::NullHandle;
        }
        // SAFETY: `hl` checked non-null above; caller guarantees a
        // live handle.
        let text = unsafe { &(*hl).text };
        edit_impl(
            hl,
            byte_range_for_utf16(text, start_utf16, end_utf16),
            inserted,
            inserted_len,
        )
    })
}

/// Applies one incremental edit in UTF-8 byte coordinates: the twin
/// of `kestrel_highlighter_edit_utf16` for callers that already track
/// byte offsets. Replaces the byte range [start_byte, end_byte) with
/// `inserted_len` UTF-8 bytes at `inserted` (`inserted` may be null
/// only when `inserted_len` is 0), reparsing incrementally on the
/// calling thread. Equal offsets are an insertion; zero-length
/// inserted bytes are a deletion. Every error leaves the text
/// unchanged.
///
/// Returns [`KestrelStatus::NullHandle`] for a null `hl`,
/// [`KestrelStatus::InvalidArgument`] for a null `inserted` with
/// non-zero `inserted_len`, a reversed range, or an offset inside a
/// multi-byte character, [`KestrelStatus::InvalidUtf8`] for non-UTF-8
/// inserted bytes, [`KestrelStatus::OutOfRange`] for an offset past
/// the end of the text, and [`KestrelStatus::Panic`] on panic.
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
        if hl.is_null() {
            return KestrelStatus::NullHandle;
        }
        // SAFETY: `hl` checked non-null above; caller guarantees a
        // live handle.
        let text = unsafe { &(*hl).text };
        edit_impl(
            hl,
            byte_range_checked(text, start_byte, end_byte),
            inserted,
            inserted_len,
        )
    })
}

/// Writes the highlight spans overlapping the UTF-8 byte range
/// [start_byte, end_byte) (the visible range) to `out`. The range is
/// clamped to the text and snapped inward to char boundaries;
/// start at or past end yields an empty list with
/// [`KestrelStatus::Ok`]. `out` is zeroed first, so every error
/// leaves it empty. The caller must free `out` exactly once with
/// `kestrel_syntax_spans_free`.
///
/// Returns [`KestrelStatus::InvalidArgument`] for a null `out`,
/// [`KestrelStatus::NullHandle`] for a null `hl`, and
/// [`KestrelStatus::Panic`] on panic.
///
/// # Safety
/// `hl` must be a live handle (or null, reported), and `out` must be
/// writable for one `KestrelSyntaxSpanList` (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_highlighter_spans(
    hl: *mut KestrelHighlighter,
    start_byte: usize,
    end_byte: usize,
    out: *mut KestrelSyntaxSpanList,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: caller guarantees the pointer contracts; nulls are
        // reported by spans_out_impl.
        unsafe { spans_out_impl(hl, start_byte, end_byte, out) }
    })
}

/// Line-based twin of `kestrel_highlighter_spans`: writes the spans
/// for logical lines [first_line, first_line + line_count) (0-based),
/// which matches how the shell asks today (first line, row count).
/// Lines split on newline bytes; an empty text has one empty line and
/// a trailing newline starts a final empty line. `first_line` past
/// the last line (or a zero `line_count`) yields an empty list with
/// [`KestrelStatus::Ok`]. `out` is zeroed first, so every error
/// leaves it empty; free it with `kestrel_syntax_spans_free`.
///
/// Returns [`KestrelStatus::InvalidArgument`] for a null `out`,
/// [`KestrelStatus::NullHandle`] for a null `hl`, and
/// [`KestrelStatus::Panic`] on panic.
///
/// # Safety
/// `hl` must be a live handle (or null, reported), and `out` must be
/// writable for one `KestrelSyntaxSpanList` (or null, reported).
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
        // SAFETY: caller guarantees `out` writable.
        unsafe { *out = KestrelSyntaxSpanList::EMPTY };
        if hl.is_null() {
            return KestrelStatus::NullHandle;
        }
        // SAFETY: `hl` checked non-null above; caller guarantees a
        // live handle.
        let highlighter = unsafe { &mut *hl };
        let (start, end) = match line_start_byte(&highlighter.text, first_line) {
            None => (0, 0),
            Some(start) => {
                let end_line = first_line.saturating_add(line_count);
                let end = line_start_byte(&highlighter.text, end_line)
                    .unwrap_or(highlighter.text.len());
                (start, end)
            }
        };
        let spans = spans_for_range(highlighter, start, end);
        // SAFETY: `out` checked non-null and writable per contract.
        unsafe { write_span_list(out, spans) };
        KestrelStatus::Ok
    })
}

/// Current text length in UTF-8 bytes, or 0 for a null handle or on
/// panic. Lets callers validate their own byte offsets.
///
/// # Safety
/// `hl` must be a live handle from `kestrel_highlighter_new`, or null.
#[no_mangle]
pub unsafe extern "C" fn kestrel_highlighter_len_bytes(hl: *const KestrelHighlighter) -> usize {
    guard(|| {
        // SAFETY: null handle is reported by highlighter_ref.
        match unsafe { highlighter_ref(hl) } {
            Ok(hl) => hl.text.len(),
            Err(_) => 0,
        }
    })
    .unwrap_or(0)
}

/// Current text length in UTF-16 code units, or 0 for a null handle
/// or on panic. Lets callers validate their own UTF-16 offsets.
///
/// # Safety
/// `hl` must be a live handle from `kestrel_highlighter_new`, or null.
#[no_mangle]
pub unsafe extern "C" fn kestrel_highlighter_len_utf16(hl: *const KestrelHighlighter) -> usize {
    guard(|| {
        // SAFETY: null handle is reported by highlighter_ref.
        match unsafe { highlighter_ref(hl) } {
            Ok(hl) => hl.text.encode_utf16().count(),
            Err(_) => 0,
        }
    })
    .unwrap_or(0)
}

/// Frees a span list from `kestrel_highlighter_spans` or
/// `kestrel_highlighter_spans_lines`, and zeroes it so freeing the
/// same variable again is a harmless no-op. A null list pointer, or a
/// list with a null `ptr` (including a zeroed or already-freed list),
/// is a no-op returning [`KestrelStatus::Ok`].
///
/// # Safety
/// `list` must point at a span list from a spans export that has not
/// been freed or mutated since (letting the same bytes be freed via a
/// second copy still held by the caller remains the caller's bug), or
/// be null.
#[no_mangle]
pub unsafe extern "C" fn kestrel_syntax_spans_free(list: *mut KestrelSyntaxSpanList) -> KestrelStatus {
    guard_status(|| spans_free_impl(list))
}

/// Stable capture name of a token kind ("keyword", "function.call",
/// ...), as a static NUL-terminated string owned by core (do not
/// free). Unknown kinds return "none". Lets the shell map kinds to
/// its theme without hard-coding numbers. The pointer stays valid
/// for the life of the process and is null only if core code
/// panicked.
#[no_mangle]
pub extern "C" fn kestrel_syntax_kind_name(kind: u32) -> *const c_char {
    guard(|| match Scope::ALL.get(kind as usize) {
        Some(scope) => scope_name_c(*scope),
        None => c"none".as_ptr(),
    })
    .unwrap_or(std::ptr::null())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;

    /// Creates a highlighter for a language designator, expecting
    /// success.
    unsafe fn make(language: &str) -> *mut KestrelHighlighter {
        let name = CString::new(language).unwrap();
        let hl = unsafe { kestrel_highlighter_new(name.as_ptr()) };
        assert!(!hl.is_null(), "language {language:?} should resolve");
        hl
    }

    unsafe fn set_text(hl: *mut KestrelHighlighter, text: &str) {
        assert_eq!(
            unsafe { kestrel_highlighter_set_text(hl, text.as_ptr(), text.len()) },
            KestrelStatus::Ok
        );
    }

    unsafe fn spans(
        hl: *mut KestrelHighlighter,
        start_byte: usize,
        end_byte: usize,
    ) -> Vec<KestrelSyntaxSpan> {
        let mut out = KestrelSyntaxSpanList::EMPTY;
        assert_eq!(
            unsafe { kestrel_highlighter_spans(hl, start_byte, end_byte, &mut out) },
            KestrelStatus::Ok
        );
        let got = if out.len == 0 {
            Vec::new()
        } else {
            unsafe { std::slice::from_raw_parts(out.ptr, out.len) }.to_vec()
        };
        assert_eq!(
            unsafe { kestrel_syntax_spans_free(&mut out) },
            KestrelStatus::Ok
        );
        got
    }

    unsafe fn spans_lines(
        hl: *mut KestrelHighlighter,
        first_line: usize,
        line_count: usize,
    ) -> Vec<KestrelSyntaxSpan> {
        let mut out = KestrelSyntaxSpanList::EMPTY;
        assert_eq!(
            unsafe { kestrel_highlighter_spans_lines(hl, first_line, line_count, &mut out) },
            KestrelStatus::Ok
        );
        let got = if out.len == 0 {
            Vec::new()
        } else {
            unsafe { std::slice::from_raw_parts(out.ptr, out.len) }.to_vec()
        };
        assert_eq!(
            unsafe { kestrel_syntax_spans_free(&mut out) },
            KestrelStatus::Ok
        );
        got
    }

    unsafe fn free_hl(hl: *mut KestrelHighlighter) {
        assert_eq!(
            unsafe { kestrel_highlighter_free(hl) },
            KestrelStatus::Ok
        );
    }

    /// UTF-16 offset of a byte offset, computed the obvious way (the
    /// independent yardstick for the implementation's running scan).
    fn utf16_of(text: &str, byte: usize) -> usize {
        text[..byte].encode_utf16().count()
    }

    fn assert_span_invariants(text: &str, spans: &[KestrelSyntaxSpan]) {
        let mut previous_end = 0usize;
        for span in spans {
            assert!(
                span.start_byte >= previous_end,
                "spans unsorted or overlapping: {spans:?}"
            );
            assert!(
                span.start_byte < span.end_byte,
                "empty span: {span:?}"
            );
            assert!(text.is_char_boundary(span.start_byte));
            assert!(text.is_char_boundary(span.end_byte));
            assert_eq!(
                span.start_utf16,
                utf16_of(text, span.start_byte),
                "start_utf16 for {span:?}"
            );
            assert_eq!(
                span.end_utf16,
                utf16_of(text, span.end_byte),
                "end_utf16 for {span:?}"
            );
            assert_ne!(span.kind, 0, "plain-text scope must not be emitted");
            previous_end = span.end_byte;
        }
    }

    #[test]
    fn set_text_and_spans_rust_snippet() {
        let text = "// hello\nfn greet() -> &str {\n    let msg = \"hi\";\n    msg\n}\n";
        let hl = unsafe { make("rs") };
        unsafe {
            set_text(hl, text);
            assert_eq!(kestrel_highlighter_len_bytes(hl), text.len());
            let spans = spans(hl, 0, text.len());
            assert_span_invariants(text, &spans);

            let covered = |needle: &str| {
                let at = text.find(needle).expect("needle in snippet");
                spans.iter().find(|span| {
                    span.start_byte <= at && at + needle.len() <= span.end_byte
                })
            };
            let comment = covered("// hello").expect("comment span");
            assert_eq!(comment.kind, Scope::Comment as u32);
            assert_eq!(&text[comment.start_byte..comment.end_byte], "// hello");
            let keyword = covered("fn").expect("keyword span");
            assert_eq!(keyword.kind, Scope::Keyword as u32);
            let string = covered("\"hi\"").expect("string span");
            assert_eq!(string.kind, Scope::String as u32);

            // Clipping: a sub-range only yields spans inside it.
            let clipped = spans(hl, 20, 40);
            assert!(!clipped.is_empty());
            for span in &clipped {
                assert!(span.start_byte >= 20 && span.end_byte <= 40);
            }
            assert_span_invariants(text, &clipped);
            // Empty and reversed ranges are empty-success.
            assert!(spans(hl, 10, 10).is_empty());
            assert!(spans(hl, 30, 10).is_empty());
            free_hl(hl);
        }
    }

    #[test]
    fn utf16_offsets_with_multibyte_text() {
        let text = "// é😀\nfn café() {}\n";
        let hl = unsafe { make("rust") };
        unsafe {
            set_text(hl, text);
            let spans = spans(hl, 0, text.len());
            assert_span_invariants(text, &spans);
            let fn_at = text.find("fn").unwrap();
            let keyword = spans
                .iter()
                .find(|span| span.start_byte == fn_at)
                .expect("keyword span at fn");
            // "// é😀\n" is 3 + 1 + 2 + 1 = 7 UTF-16 units and
            // 3 + 2 + 4 + 1 = 10 UTF-8 bytes.
            assert_eq!(keyword.start_byte, 10);
            assert_eq!(keyword.start_utf16, 7);
            assert_eq!(keyword.end_utf16, utf16_of(text, keyword.end_byte));
            free_hl(hl);
        }
    }

    /// Applies a replacement of `old` (first occurrence) to `expected`
    /// through whichever edit export the closure uses; the offset
    /// conversion in the test is plain `encode_utf16` on the prefix.
    unsafe fn replace_first_utf16(
        hl: *mut KestrelHighlighter,
        expected: &mut String,
        old: &str,
        new: &str,
    ) {
        let byte = expected.find(old).expect("old substring present");
        let start16 = utf16_of(expected, byte);
        let end16 = utf16_of(expected, byte + old.len());
        assert_eq!(
            unsafe {
                kestrel_highlighter_edit_utf16(
                    hl,
                    start16,
                    end16,
                    new.as_ptr(),
                    new.len(),
                )
            },
            KestrelStatus::Ok
        );
        expected.replace_range(byte..byte + old.len(), new);
    }

    #[test]
    fn incremental_edits_equal_fresh_set_text() {
        let mut expected = String::from("fn a() {\n    let x = 1;\n}\n");
        let hl = unsafe { make("rs") };
        unsafe {
            set_text(hl, &expected.clone());
            // Insert a multibyte comment line at the very start.
            let insert = "// café 😀 日本\n";
            assert_eq!(
                kestrel_highlighter_edit_utf16(hl, 0, 0, insert.as_ptr(), insert.len()),
                KestrelStatus::Ok
            );
            expected.insert_str(0, insert);
            // Replace a literal, insert a string with multibyte text,
            // rename the function, then delete the comment again.
            replace_first_utf16(hl, &mut expected, "1", "42");
            replace_first_utf16(hl, &mut expected, "{", "{ let s = \"héllo 😀\"; ");
            replace_first_utf16(hl, &mut expected, "a()", "renamed()");
            // One replacement through the byte twin.
            let at = expected.find("42").unwrap();
            assert_eq!(
                kestrel_highlighter_edit_bytes(hl, at, at + 2, b"7".as_ptr(), 1),
                KestrelStatus::Ok
            );
            expected.replace_range(at..at + 2, "7");
            // Delete the first line (the inserted comment).
            let end16 = utf16_of(&expected, insert.len());
            assert_eq!(
                kestrel_highlighter_edit_utf16(hl, 0, end16, std::ptr::null(), 0),
                KestrelStatus::Ok
            );
            expected.replace_range(..insert.len(), "");

            assert_eq!(kestrel_highlighter_len_bytes(hl), expected.len());
            assert_eq!(
                kestrel_highlighter_len_utf16(hl),
                expected.encode_utf16().count()
            );
            let incremental = spans(hl, 0, expected.len());
            assert_span_invariants(&expected, &incremental);

            let fresh = make("rs");
            set_text(fresh, &expected);
            let fresh_spans = spans(fresh, 0, expected.len());
            assert_eq!(incremental, fresh_spans);
            free_hl(fresh);
            free_hl(hl);
        }
    }

    #[test]
    fn edit_on_fresh_highlighter_without_set_text() {
        let hl = unsafe { make("rs") };
        unsafe {
            let text = "fn a() {}\n";
            assert_eq!(
                kestrel_highlighter_edit_utf16(hl, 0, 0, text.as_ptr(), text.len()),
                KestrelStatus::Ok
            );
            let incremental = spans(hl, 0, text.len());
            let fresh = make("rs");
            set_text(fresh, text);
            assert_eq!(incremental, spans(fresh, 0, text.len()));
            free_hl(fresh);
            free_hl(hl);
        }
    }

    /// Deterministic pseudo-random edit sequences (LCG): after each
    /// sequence, incremental spans must equal a fresh parse of the
    /// mirrored expected text, multibyte fragments included.
    #[test]
    fn random_utf16_edit_sequences_equal_fresh() {
        struct Lcg(u64);
        impl Lcg {
            fn next(&mut self) -> u64 {
                self.0 = self
                    .0
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                self.0 >> 33
            }
            fn below(&mut self, bound: usize) -> usize {
                (self.next() % bound.max(1) as u64) as usize
            }
        }
        let fragments = [
            "a", "fn ", "é", "日本", "😀", "\n", "//x\n", "\"s\"", "42", "let ", "} ",
        ];
        let mut rng = Lcg(0x8340_2026_1217);
        for _sequence in 0..20 {
            let mut expected = String::new();
            for _ in 0..rng.below(10) {
                expected.push_str(fragments[rng.below(fragments.len())]);
            }
            let hl = unsafe { make("rs") };
            unsafe {
                set_text(hl, &expected);
                for _step in 0..10 {
                    // Char-boundary UTF-16 offsets of the expected
                    // text, computed with a plain per-char scan.
                    let mut boundaries = vec![0usize];
                    let mut units = 0usize;
                    for ch in expected.chars() {
                        units += ch.len_utf16();
                        boundaries.push(units);
                    }
                    let a = boundaries[rng.below(boundaries.len())];
                    let b = boundaries[rng.below(boundaries.len())];
                    let (start16, end16) = (a.min(b), a.max(b));
                    let inserted = if rng.below(3) == 0 {
                        ""
                    } else {
                        fragments[rng.below(fragments.len())]
                    };
                    assert_eq!(
                        kestrel_highlighter_edit_utf16(
                            hl,
                            start16,
                            end16,
                            inserted.as_ptr(),
                            inserted.len(),
                        ),
                        KestrelStatus::Ok
                    );
                    let byte_of = |target: usize| {
                        let mut units = 0usize;
                        for (byte, ch) in expected.char_indices() {
                            if units == target {
                                return byte;
                            }
                            units += ch.len_utf16();
                        }
                        expected.len()
                    };
                    expected.replace_range(
                        byte_of(start16)..byte_of(end16),
                        inserted,
                    );
                    assert_eq!(kestrel_highlighter_len_bytes(hl), expected.len());
                    assert_eq!(
                        kestrel_highlighter_len_utf16(hl),
                        expected.encode_utf16().count()
                    );
                }
                let incremental = spans(hl, 0, expected.len());
                assert_span_invariants(&expected, &incremental);
                let fresh = make("rs");
                set_text(fresh, &expected);
                assert_eq!(incremental, spans(fresh, 0, expected.len()));
                free_hl(fresh);
                free_hl(hl);
            }
        }
    }

    #[test]
    fn spans_lines_matches_byte_range_spans() {
        let text = "fn a() {}\nlet s = \"x\";\n// café end";
        let hl = unsafe { make("rs") };
        unsafe {
            set_text(hl, text);
            let line1_end = text.find('\n').unwrap();
            let line2_start = line1_end + 1;
            let line2_end = text[line2_start..].find('\n').unwrap() + line2_start;
            let line3_start = line2_end + 1;
            assert_eq!(
                spans_lines(hl, 1, 1),
                spans(hl, line2_start, line2_end + 1)
            );
            assert_eq!(spans_lines(hl, 0, 3), spans(hl, 0, text.len()));
            assert_eq!(
                spans_lines(hl, 2, 999),
                spans(hl, line3_start, text.len())
            );
            assert!(spans_lines(hl, 99, 5).is_empty());
            assert!(spans_lines(hl, 0, 0).is_empty());
            assert_span_invariants(text, &spans_lines(hl, 0, 3));
            free_hl(hl);
        }
    }

    #[test]
    fn language_designators_resolve_like_the_editor() {
        for language in ["java", ".java", ".rs", "Main.swift", "C++", "TypeScript", "src/Day01.java", "Rust"] {
            let hl = unsafe { make(language) };
            unsafe { free_hl(hl) };
        }
        for language in ["boguslang", "blood", "Blood", ""] {
            let name = CString::new(language).unwrap();
            let hl = unsafe { kestrel_highlighter_new(name.as_ptr()) };
            assert!(hl.is_null(), "{language:?} must not resolve");
        }
        let hl = unsafe { kestrel_highlighter_new(std::ptr::null()) };
        assert!(hl.is_null());
        // Invalid UTF-8 designator: bytes FF 00.
        let bad: [u8; 2] = [0xFF, 0];
        let hl = unsafe { kestrel_highlighter_new(bad.as_ptr().cast()) };
        assert!(hl.is_null());
    }

    #[test]
    fn errors_leave_text_unchanged_and_zero_the_out_list() {
        let text = "fn café() { let s = \"😀\"; }\n";
        let hl = unsafe { make("rs") };
        unsafe {
            set_text(hl, text);
            let before = spans(hl, 0, text.len());
            let total16 = kestrel_highlighter_len_utf16(hl);
            let emoji_byte = text.find('😀').unwrap();
            let split16 = utf16_of(text, emoji_byte) + 1;
            let invalid: [u8; 1] = [0xFF];

            // Null handle on every status-returning export.
            assert_eq!(
                kestrel_highlighter_set_text(std::ptr::null_mut(), b"x".as_ptr(), 1),
                KestrelStatus::NullHandle
            );
            assert_eq!(
                kestrel_highlighter_edit_utf16(std::ptr::null_mut(), 0, 0, b"x".as_ptr(), 1),
                KestrelStatus::NullHandle
            );
            assert_eq!(
                kestrel_highlighter_edit_bytes(std::ptr::null_mut(), 0, 0, b"x".as_ptr(), 1),
                KestrelStatus::NullHandle
            );
            let mut out = KestrelSyntaxSpanList {
                ptr: b"stale!".as_ptr().cast_mut(),
                len: 99,
            };
            assert_eq!(
                kestrel_highlighter_spans(std::ptr::null_mut(), 0, 1, &mut out),
                KestrelStatus::NullHandle
            );
            assert!(out.ptr.is_null() && out.len == 0, "out zeroed on error");
            assert_eq!(
                kestrel_highlighter_spans_lines(std::ptr::null_mut(), 0, 1, &mut out),
                KestrelStatus::NullHandle
            );
            assert!(out.ptr.is_null() && out.len == 0);
            assert_eq!(kestrel_highlighter_len_bytes(std::ptr::null()), 0);
            assert_eq!(kestrel_highlighter_len_utf16(std::ptr::null()), 0);
            assert_eq!(
                kestrel_highlighter_free(std::ptr::null_mut()),
                KestrelStatus::Ok
            );

            // Null out-pointer.
            assert_eq!(
                kestrel_highlighter_spans(hl, 0, 1, std::ptr::null_mut()),
                KestrelStatus::InvalidArgument
            );
            assert_eq!(
                kestrel_highlighter_spans_lines(hl, 0, 1, std::ptr::null_mut()),
                KestrelStatus::InvalidArgument
            );

            // Null text / inserted with non-zero length.
            assert_eq!(
                kestrel_highlighter_set_text(hl, std::ptr::null(), 3),
                KestrelStatus::InvalidArgument
            );
            assert_eq!(
                kestrel_highlighter_edit_utf16(hl, 0, 0, std::ptr::null(), 1),
                KestrelStatus::InvalidArgument
            );
            assert_eq!(
                kestrel_highlighter_edit_bytes(hl, 0, 0, std::ptr::null(), 1),
                KestrelStatus::InvalidArgument
            );

            // Invalid UTF-8 (set_text and both edits).
            assert_eq!(
                kestrel_highlighter_set_text(hl, invalid.as_ptr(), 1),
                KestrelStatus::InvalidUtf8
            );
            assert_eq!(
                kestrel_highlighter_edit_utf16(hl, 0, 0, invalid.as_ptr(), 1),
                KestrelStatus::InvalidUtf8
            );
            assert_eq!(
                kestrel_highlighter_edit_bytes(hl, 0, 0, invalid.as_ptr(), 1),
                KestrelStatus::InvalidUtf8
            );

            // Reversed ranges.
            assert_eq!(
                kestrel_highlighter_edit_utf16(hl, 2, 1, b"x".as_ptr(), 1),
                KestrelStatus::InvalidArgument
            );
            assert_eq!(
                kestrel_highlighter_edit_bytes(hl, 2, 1, b"x".as_ptr(), 1),
                KestrelStatus::InvalidArgument
            );

            // Past-the-end offsets.
            assert_eq!(
                kestrel_highlighter_edit_utf16(hl, total16 + 1, total16 + 1, b"x".as_ptr(), 1),
                KestrelStatus::OutOfRange
            );
            assert_eq!(
                kestrel_highlighter_edit_bytes(hl, 0, text.len() + 1, b"x".as_ptr(), 1),
                KestrelStatus::OutOfRange
            );

            // Surrogate-splitting UTF-16 offset, and a byte offset
            // inside a multi-byte character.
            assert_eq!(
                kestrel_highlighter_edit_utf16(hl, split16, split16, b"x".as_ptr(), 1),
                KestrelStatus::InvalidArgument
            );
            let e_byte = text.find('é').unwrap();
            assert_eq!(
                kestrel_highlighter_edit_bytes(hl, e_byte + 1, e_byte + 1, b"x".as_ptr(), 1),
                KestrelStatus::InvalidArgument
            );

            // Nothing above mutated the text.
            assert_eq!(kestrel_highlighter_len_bytes(hl), text.len());
            assert_eq!(kestrel_highlighter_len_utf16(hl), total16);
            assert_eq!(spans(hl, 0, text.len()), before);

            // Appending at exactly the end is in range; deleting the
            // whole text through an edit mirrors set_text("").
            assert_eq!(
                kestrel_highlighter_edit_utf16(hl, total16, total16, b"//x".as_ptr(), 3),
                KestrelStatus::Ok
            );
            assert_eq!(kestrel_highlighter_len_bytes(hl), text.len() + 3);
            assert_eq!(
                kestrel_highlighter_set_text(hl, std::ptr::null(), 0),
                KestrelStatus::Ok
            );
            assert_eq!(kestrel_highlighter_len_bytes(hl), 0);
            assert!(spans(hl, 0, 0).is_empty());
            free_hl(hl);
        }
    }

    #[test]
    fn spans_free_handles_null_empty_and_double_free_of_same_variable() {
        let hl = unsafe { make("rs") };
        unsafe {
            set_text(hl, "fn a() {}\n");
            let mut out = KestrelSyntaxSpanList::EMPTY;
            assert_eq!(
                kestrel_highlighter_spans(hl, 0, 3, &mut out),
                KestrelStatus::Ok
            );
            assert_eq!(kestrel_syntax_spans_free(&mut out), KestrelStatus::Ok);
            assert!(out.ptr.is_null() && out.len == 0, "list zeroed by free");
            // Freeing the zeroed variable again is a no-op.
            assert_eq!(kestrel_syntax_spans_free(&mut out), KestrelStatus::Ok);
            // Null list pointer and a null-ptr list are no-ops.
            assert_eq!(
                kestrel_syntax_spans_free(std::ptr::null_mut()),
                KestrelStatus::Ok
            );
            assert_eq!(
                kestrel_syntax_spans_free(&KestrelSyntaxSpanList::EMPTY),
                KestrelStatus::Ok
            );
            free_hl(hl);
        }
    }

    #[test]
    fn kind_names_match_scope_capture_names() {
        for (kind, scope) in Scope::ALL.iter().enumerate() {
            let ptr = kestrel_syntax_kind_name(kind as u32);
            assert!(!ptr.is_null());
            let name = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap();
            assert_eq!(name, scope.capture_name(), "kind {kind}");
        }
        for unknown in [Scope::ALL.len() as u32, 999, u32::MAX] {
            let ptr = kestrel_syntax_kind_name(unknown);
            assert!(!ptr.is_null());
            let name = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap();
            assert_eq!(name, "none", "unknown kind {unknown}");
        }
        assert_eq!(
            unsafe { CStr::from_ptr(kestrel_syntax_kind_name(7)) }
                .to_str()
                .unwrap(),
            "keyword"
        );
        assert_eq!(
            unsafe { CStr::from_ptr(kestrel_syntax_kind_name(12)) }
                .to_str()
                .unwrap(),
            "function.call"
        );
    }

    #[test]
    fn set_text_replaces_previous_text() {
        let hl = unsafe { make("rs") };
        unsafe {
            set_text(hl, "fn a() { let x = \"longer text here\"; }\n");
            set_text(hl, "fn b() {}\n");
            let text = "fn b() {}\n";
            let fresh = make("rs");
            set_text(fresh, text);
            assert_eq!(spans(hl, 0, text.len()), spans(fresh, 0, text.len()));
            assert_eq!(kestrel_highlighter_len_bytes(hl), text.len());
            free_hl(fresh);
            free_hl(hl);
        }
    }
}
