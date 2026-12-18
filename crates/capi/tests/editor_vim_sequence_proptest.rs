//! Sequence-level robustness property tests for the editor + Vim C ABI
//! surfaces (issue #388).
//!
//! Drives random sequences through `kestrel_editor_*` and
//! `kestrel_editor_vim_*` (handle_command with arbitrary codes,
//! insert_text, UTF-16 selection setters, marked text, vim
//! feed/feed_at/poll_at, vim enable toggles, replace_bytes reseeds,
//! frame production) and asserts after every op:
//!
//! - no call reports [`KestrelStatus::Panic`] (or any unexpected
//!   status: the documented Ok/InvalidArgument/NullString set);
//! - the editor text round-trips as UTF-8 and its UTF-16 length
//!   matches;
//! - the primary selection read back is inside the document;
//! - a frame encodes successfully.
//!
//! `@` vim notation is excluded for the same reason as in the
//! bridge harness; dot-repeat is included (depth-capped, #391).

use std::ffi::CString;

use kestrel_capi::editor::*;
use kestrel_capi::{kestrel_string_free, KestrelStatus, KestrelString};
use tear_pbt::prelude::*;

const DOC_TOKENS: &[&str] = &["foo", "bar ", "x=1\n", "\t", "é", "(", "\"q\""];

fn doc_strategy() -> Gen<String> {
    gens::vec(gens::constant_from(DOC_TOKENS.iter().copied()), 0..8).map(|ts| ts.concat())
}

fn feed_strategy() -> Gen<&'static str> {
    gens::constant_from(vec![
        "w",
        "b",
        "e",
        "$",
        "0",
        "gg",
        "G",
        "dw",
        "dd",
        "yy",
        "p",
        "x",
        "ciw",
        "diw",
        ">>",
        "v",
        "V",
        "<C-V>",
        "<Esc>",
        "i",
        "a",
        "A",
        "iZZ<Esc>",
        "u",
        "<C-R>",
        ".",
        "3.",
        "gcc",
        "k",
        "j",
        "/foo<CR>",
        "n",
        ":%s/foo/z/g<CR>",
        "R",
        "<C-D>",
        "<C-U>",
        "<C-F>",
        "<C-B>",
    ])
}

#[derive(Debug, Clone)]
enum Op {
    VimFeed(&'static str),
    VimFeedAt(&'static str, u32),
    VimPollAt(u32),
    InsertText(String),
    HandleCommand(i32, bool),
    SetSelectionUtf16(u32, u32),
    SetMarkedText(String, u32, u32),
    CommitMarked,
    SetVimEnabled(bool),
    ReplaceBytes(Vec<u8>),
    Frame(u32, u32, u32),
    SetIndentLanguage(i32),
}

fn op_strategy() -> Gen<Op> {
    let text = gens::vec(
        gens::constant_from(vec!['a', 'b', ' ', 'é', '\n', 'x']),
        0..6,
    )
    .map(|cs| cs.into_iter().collect::<String>());
    let any_u32 = || gens::u32_range(u32::MIN..=u32::MAX);
    gens::one_of(vec![
        feed_strategy().map(Op::VimFeed),
        gens::tuple((feed_strategy(), any_u32())).map(|(s, t)| Op::VimFeedAt(s, t)),
        any_u32().map(Op::VimPollAt),
        text.clone().map(Op::InsertText),
        gens::tuple((gens::i32_range(-3..=19), gens::bool())).map(|(c, t)| Op::HandleCommand(c, t)),
        gens::tuple((any_u32(), any_u32())).map(|(a, b)| Op::SetSelectionUtf16(a, b)),
        gens::tuple((text.clone(), any_u32(), any_u32()))
            .map(|(s, a, b)| Op::SetMarkedText(s, a, b)),
        gens::constant(Op::CommitMarked),
        gens::bool().map(Op::SetVimEnabled),
        gens::bytes_len(0..24).map(Op::ReplaceBytes),
        gens::tuple((any_u32(), any_u32(), any_u32())).map(|(a, b, c)| Op::Frame(a, b, c)),
        gens::i32_range(-2..=11).map(Op::SetIndentLanguage),
    ])
}

fn editor_text(ed: *mut KestrelEditor) -> Result<String, String> {
    let mut out = KestrelString::EMPTY;
    let status = unsafe { kestrel_editor_text(ed, &mut out) };
    prop_assert_eq!(status, KestrelStatus::Ok);
    let text = if out.len == 0 {
        String::new()
    } else {
        let bytes = unsafe { std::slice::from_raw_parts(out.ptr.cast::<u8>(), out.len) };
        String::from_utf8(bytes.to_vec()).map_err(|e| format!("editor text not UTF-8: {e}"))?
    };
    prop_assert_eq!(unsafe { kestrel_string_free(&out) }, KestrelStatus::Ok);
    Ok(text)
}

fn assert_ffi_invariants(ed: *mut KestrelEditor, ctx: &str) -> Result<(), String> {
    let text = editor_text(ed)?;
    let len16 = unsafe { kestrel_editor_len_utf16(ed) };
    prop_assert_eq!(
        len16,
        text.encode_utf16().count(),
        "{}: len_utf16 mismatch",
        ctx
    );
    let (mut anchor, mut head) = (usize::MAX, usize::MAX);
    let status = unsafe { kestrel_editor_selection_utf16(ed, &mut anchor, &mut head) };
    prop_assert_eq!(status, KestrelStatus::Ok, "{}: selection readback", ctx);
    prop_assert!(
        anchor <= len16 && head <= len16,
        "{}: selection ({anchor},{head}) out of bounds for len16 {len16}",
        ctx
    );
    // Frame must always encode (status Ok), whatever the shape.
    let mut blob = KestrelString::EMPTY;
    let status = unsafe { kestrel_frame(ed, 0, 4, 200.0, &mut blob) };
    prop_assert_eq!(status, KestrelStatus::Ok, "{}: frame", ctx);
    prop_assert_eq!(unsafe { kestrel_string_free(&blob) }, KestrelStatus::Ok);
    Ok(())
}

fn check_status(status: KestrelStatus, ctx: &str) -> Result<(), String> {
    // `Unconsumed` is the documented vim-feed outcome when the
    // engine does not consume the last key (e.g. an insert-mode
    // control key) — the shell falls back to plain editing for it.
    prop_assert!(
        status == KestrelStatus::Ok
            || status == KestrelStatus::InvalidArgument
            || status == KestrelStatus::NullString
            || status == KestrelStatus::Unconsumed,
        "{}: unexpected status {:?} (Panic/OutOfRange would be a bug)",
        ctx,
        status
    );
    Ok(())
}

fn run_sequence(doc: &str, ops: &[Op]) -> Result<(), String> {
    let c_doc = CString::new(doc).unwrap();
    let ed = unsafe { kestrel_editor_open(c_doc.as_ptr()) };
    prop_assert!(!ed.is_null(), "open returned null");
    let result: Result<(), String> = (|| {
        for (i, op) in ops.iter().enumerate() {
            let ctx = format!("op {i}: {op:?}");
            match op {
                Op::VimFeed(s) => {
                    let c = CString::new(*s).unwrap();
                    check_status(unsafe { kestrel_editor_vim_feed(ed, c.as_ptr()) }, &ctx)?;
                }
                Op::VimFeedAt(s, t) => {
                    let c = CString::new(*s).unwrap();
                    check_status(
                        unsafe { kestrel_editor_vim_feed_at(ed, c.as_ptr(), u64::from(*t)) },
                        &ctx,
                    )?;
                }
                Op::VimPollAt(t) => {
                    check_status(
                        unsafe { kestrel_editor_vim_poll_at(ed, u64::from(*t)) },
                        &ctx,
                    )?;
                }
                Op::InsertText(s) => {
                    let c = CString::new(s.clone()).unwrap();
                    prop_assert_eq!(
                        unsafe { kestrel_editor_insert_text(ed, c.as_ptr()) },
                        KestrelStatus::Ok,
                        "{}",
                        ctx
                    );
                }
                Op::HandleCommand(code, with_text) => {
                    let c = CString::new("z").unwrap();
                    let arg = if *with_text {
                        c.as_ptr()
                    } else {
                        std::ptr::null()
                    };
                    check_status(
                        unsafe { kestrel_editor_handle_command(ed, *code, arg) },
                        &ctx,
                    )?;
                }
                Op::SetSelectionUtf16(a, b) => {
                    prop_assert_eq!(
                        unsafe {
                            kestrel_editor_set_selection_utf16(
                                ed,
                                usize::try_from(*a).unwrap(),
                                usize::try_from(*b).unwrap(),
                            )
                        },
                        KestrelStatus::Ok,
                        "{}",
                        ctx
                    );
                }
                Op::SetMarkedText(s, loc, len) => {
                    let c = CString::new(s.clone()).unwrap();
                    prop_assert_eq!(
                        unsafe {
                            kestrel_editor_set_marked_text(
                                ed,
                                c.as_ptr(),
                                usize::try_from(*loc).unwrap(),
                                usize::try_from(*len).unwrap(),
                            )
                        },
                        KestrelStatus::Ok,
                        "{}",
                        ctx
                    );
                }
                Op::CommitMarked => {
                    prop_assert_eq!(
                        unsafe { kestrel_editor_commit_marked_text(ed) },
                        KestrelStatus::Ok,
                        "{}",
                        ctx
                    );
                }
                Op::SetVimEnabled(on) => {
                    prop_assert_eq!(
                        unsafe { kestrel_editor_set_vim_enabled(ed, i32::from(*on)) },
                        KestrelStatus::Ok,
                        "{}",
                        ctx
                    );
                }
                Op::ReplaceBytes(bytes) => {
                    prop_assert_eq!(
                        unsafe { kestrel_editor_replace_bytes(ed, bytes.as_ptr(), bytes.len(),) },
                        KestrelStatus::Ok,
                        "{}",
                        ctx
                    );
                }
                Op::Frame(first, rows, width_bits) => {
                    let mut blob = KestrelString::EMPTY;
                    let status = unsafe {
                        kestrel_frame(
                            ed,
                            usize::try_from(*first).unwrap() % 64,
                            usize::try_from(*rows).unwrap() % 64,
                            f32::from_bits(*width_bits),
                            &mut blob,
                        )
                    };
                    prop_assert_eq!(status, KestrelStatus::Ok, "{}: frame", ctx);
                    prop_assert_eq!(unsafe { kestrel_string_free(&blob) }, KestrelStatus::Ok);
                }
                Op::SetIndentLanguage(code) => {
                    check_status(
                        unsafe { kestrel_editor_set_indent_language(ed, *code) },
                        &ctx,
                    )?;
                }
            }
            assert_ffi_invariants(ed, &ctx)?;
        }
        Ok(())
    })();
    prop_assert_eq!(unsafe { kestrel_editor_close(ed) }, KestrelStatus::Ok);
    result
}

/// Random FFI sequences over the editor + vim surfaces: never a
/// Panic status, text/selection/frame always consistent.
#[test]
fn random_ffi_sequences_never_panic() {
    property(
        gens::tuple((doc_strategy(), gens::vec(op_strategy(), 0..24))),
        |_cx, (doc, ops): (String, Vec<Op>)| -> Result<(), String> { run_sequence(&doc, &ops) },
    )
    .example((
        String::new(),
        vec![
            Op::ReplaceBytes(vec![0]),
            Op::SetVimEnabled(true),
            Op::VimFeed("ciw"),
            Op::VimFeed("<C-V>"),
        ],
    ))
    .runs(128)
    .failure_dir("none")
    .check();
}
