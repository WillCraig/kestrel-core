#![no_main]
//! Fuzz target for the editor-side Vim C ABI and the bridge reseed
//! path (`kestrel_editor_vim_*`, issue #205/#314).
//!
//! Drives `kestrel_editor_open` + `kestrel_editor_set_vim_enabled` /
//! `kestrel_editor_vim_feed` / `kestrel_editor_vim_mode` interleaved
//! with the non-Vim editor surface a real shell mixes in: external
//! `insert_text` / handle-command edits, UTF-16 selection moves
//! (touch taps), IME marked text, undo/redo, and vim enable toggles.
//! Every external text change makes the bridge's Vim snapshot
//! diverge, so the next `vim_feed` must reseed cleanly
//! (`VimBridge::sync_from_editor` in `crates/vim/src/bridge.rs`)
//! instead of replaying stale offsets onto the new buffer.
//!
//! Invariants: no `Panic` status, the editor text always reads
//! back as valid UTF-8 with a matching UTF-16 length, selections
//! stay inside the document, `vim_mode` reports a known mode code
//! (and `InvalidArgument` with a zeroed out while disabled), the
//! queued-event drain terminates with well-formed events, and
//! unknown command codes / null inputs are rejected untouched.
//!
//! Known gaps deliberately NOT asserted (tracked separately):
//! #304 enabling vim never loads the ideavimrc, #305 a reseed
//! discards the loaded config, #306 `vim_feed` effects are dropped
//! on this path, #307 no clock/filename surface here.
//!
//! One harness bound: the session reopens when the buffer grows
//! past 256K chars. Without it, macro-insert feeds (each resetting
//! the engine's per-feed key budget) can grow an 8K seed into a
//! megabyte buffer whose every later O(n) operation crawls —
//! multi-minute units that teach the fuzzer nothing new (the
//! underlying per-key quadratic was issue #375, fixed upstream by
//! in-place insert edits in #341).
//!
//! Run with: `cargo +nightly fuzz run capi_editor_vim`.

use std::ffi::CString;

use kestrel_capi::editor::*;
use kestrel_capi::{kestrel_string_free, KestrelStatus, KestrelString};
use libfuzzer_sys::fuzz_target;

fn take(out: &KestrelString) -> Vec<u8> {
    let bytes = if out.len == 0 {
        Vec::new()
    } else {
        assert!(!out.ptr.is_null(), "non-empty out with null ptr");
        // SAFETY: `out` came from a core export and is freed below.
        unsafe { std::slice::from_raw_parts(out.ptr.cast::<u8>(), out.len) }.to_vec()
    };
    assert_eq!(
        unsafe { kestrel_string_free(out) },
        KestrelStatus::Ok,
        "freeing a core-owned out-string must succeed"
    );
    bytes
}

fn editor_text(ed: *mut KestrelEditor) -> String {
    let mut out = KestrelString::EMPTY;
    let status = unsafe { kestrel_editor_text(ed, &mut out) };
    assert_ne!(status, KestrelStatus::Panic, "editor_text panicked");
    assert_eq!(status, KestrelStatus::Ok, "editor_text -> {status:?}");
    String::from_utf8(take(&out)).expect("editor text must be UTF-8")
}

fn check_not_panic(status: KestrelStatus, ctx: &str) {
    assert_ne!(
        status,
        KestrelStatus::Panic,
        "{ctx}: panic crossed the C boundary"
    );
}

fn empty_event() -> KestrelEvent {
    KestrelEvent {
        kind: KestrelEventKind::BufferChanged,
        value: 0,
        code: 0,
        line: 0,
        column_utf16: 0,
        message: KestrelString::EMPTY,
        path: KestrelString::EMPTY,
    }
}

/// Drains the event queue, asserting every event is well-formed
/// and the drain terminates (queue cap is 1024).
fn drain_events(ed: *mut KestrelEditor) {
    for _ in 0..1100 {
        let mut ev = empty_event();
        let status = unsafe { kestrel_editor_next_event(ed, &mut ev) };
        check_not_panic(status, "next_event");
        match status {
            KestrelStatus::Ok => {
                assert!(
                    KestrelEventKind::ALL.contains(&ev.kind),
                    "unknown event kind: {:?}",
                    ev.kind
                );
                let message = take(&ev.message);
                let path = take(&ev.path);
                assert!(
                    std::str::from_utf8(&message).is_ok(),
                    "event message not UTF-8"
                );
                assert!(std::str::from_utf8(&path).is_ok(), "event path not UTF-8");
            }
            KestrelStatus::NoEvent => {
                assert!(
                    ev.message.ptr.is_null() && ev.message.len == 0,
                    "NoEvent must leave a zeroed event"
                );
                return;
            }
            other => panic!("next_event -> {other:?}, expected Ok/NoEvent"),
        }
    }
    panic!("event queue did not drain within 1100 pops");
}

const FEEDS: &[&str] = &[
    "dw",
    "dd",
    "cwbye<Esc>",
    "vlld",
    "<C-V>jld",
    ":%s/a/b/g<CR>",
    "ciwbye<Esc>j.",
    "gcc",
    "ysiw\"",
    "/a<CR>n",
    "u",
    "<C-R>",
    "x",
    "3dw",
    "qa.xq@a",
    "ggdG",
    "G",
    "oNew<Esc>",
];

fuzz_target!(|data: &[u8]| {
    if data.len() < 9 {
        return;
    }
    let seed = u64::from_le_bytes(data[1..9].try_into().expect("seed"));
    let bounded = &data[..data.len().min(1 << 14)];
    let lossy = String::from_utf8_lossy(bounded).into_owned();
    let initial = lossy.split('\0').next().unwrap_or("");
    let initial_c = CString::new(initial).unwrap();

    // Null-handle contract for the vim editor surface.
    unsafe {
        let notation = CString::new("dw").unwrap();
        assert_eq!(
            kestrel_editor_vim_feed(std::ptr::null_mut(), notation.as_ptr()),
            KestrelStatus::NullHandle
        );
        assert_eq!(kestrel_editor_vim_enabled(std::ptr::null()), 0);
        let mut mode: i32 = -7;
        assert_eq!(
            kestrel_editor_vim_mode(std::ptr::null(), &mut mode),
            KestrelStatus::NullHandle
        );
        assert_eq!(mode, 0, "error must zero the mode out");
        assert_eq!(
            kestrel_editor_set_vim_enabled(std::ptr::null_mut(), 1),
            KestrelStatus::NullHandle
        );
    }

    let mut ed = unsafe { kestrel_editor_open(initial_c.as_ptr()) };
    assert!(!ed.is_null(), "valid text must open an editor");

    // Enable vim the way the shell does, then drive a derived
    // interleaving of vim feeds and external (non-vim) edits.
    let mut vim_on = true;
    unsafe {
        check_not_panic(kestrel_editor_set_vim_enabled(ed, 1), "enable vim");
    }

    let bytes = &data[9..];
    for (step, &b) in bytes.iter().enumerate().take(48) {
        let pick =
            |salt: usize| -> usize { ((seed >> (salt % 56)) as usize).wrapping_add(b as usize) };
        match b % 9 {
            0 => {
                // Vim feed: fixed battery or derived notation.
                let notation_text = if pick(step) % 3 == 0 {
                    FEEDS[(b as usize) % FEEDS.len()].to_string()
                } else {
                    const ALPHABET: &[char] = &[
                        'd', 'c', 'y', 'w', 'b', 'e', 'x', 'v', 'V', 'i', 'a', 'j', 'k', 'h', 'l',
                        '0', '$', 'p', 'u', '.', '"', 'g', '/', ':', 'q', '@', '<', '>',
                    ];
                    let mut s = String::new();
                    for (i, &bb) in bytes.iter().skip(step).take(24).enumerate() {
                        if i % 5 == 2 {
                            s.push_str("<Esc>");
                        } else {
                            s.push(ALPHABET[(bb as usize) % ALPHABET.len()]);
                        }
                    }
                    s
                };
                let notation = CString::new(notation_text.clone()).unwrap();
                let before = editor_text(ed);
                let status = unsafe { kestrel_editor_vim_feed(ed, notation.as_ptr()) };
                check_not_panic(status, "vim_feed");
                if vim_on {
                    assert_eq!(
                        status,
                        KestrelStatus::Ok,
                        "vim_feed({notation_text:?}) -> {status:?} after {before:?}"
                    );
                } else {
                    assert_eq!(
                        status,
                        KestrelStatus::InvalidArgument,
                        "vim_feed while disabled must be rejected"
                    );
                    assert_eq!(
                        editor_text(ed),
                        before,
                        "rejected vim_feed mutated the editor"
                    );
                }
            }
            1 => {
                // External edit (touch/IME/paste): diverges the vim
                // snapshot, so the next vim_feed exercises reseed.
                let snippet: String = lossy.chars().skip(pick(step) % 17).take(8).collect();
                let snippet = snippet.split('\0').next().unwrap_or("");
                let snippet_c = CString::new(snippet).unwrap();
                let status = unsafe { kestrel_editor_insert_text(ed, snippet_c.as_ptr()) };
                check_not_panic(status, "external insert_text");
                assert_eq!(status, KestrelStatus::Ok);
            }
            2 => {
                // Editor command by derived code, sometimes unknown.
                let code = if pick(step) % 5 == 0 {
                    [i32::MIN, -1, 17, 999, i32::MAX][b as usize % 5]
                } else {
                    (b as i32) % 17
                };
                let arg = CString::new("Z").unwrap();
                let before = editor_text(ed);
                let status = unsafe { kestrel_editor_handle_command(ed, code, arg.as_ptr()) };
                check_not_panic(status, "handle_command");
                if KestrelCommand::from_i32(code).is_none() {
                    assert_eq!(
                        status,
                        KestrelStatus::InvalidArgument,
                        "unknown command {code}"
                    );
                    assert_eq!(
                        editor_text(ed),
                        before,
                        "unknown command {code} mutated text"
                    );
                } else {
                    assert_eq!(status, KestrelStatus::Ok, "command {code} -> {status:?}");
                }
            }
            3 => {
                // Touch-style selection move with derived UTF-16
                // offsets (often past the end: must clamp, not panic).
                let status = unsafe {
                    kestrel_editor_set_selection_utf16(
                        ed,
                        pick(step + 1) % 4096,
                        pick(step + 2) % 4096,
                    )
                };
                check_not_panic(status, "set_selection_utf16");
                assert_eq!(status, KestrelStatus::Ok);
            }
            4 => {
                // IME marked text with derived range, then commit.
                let snippet = CString::new("éx").unwrap();
                let status = unsafe {
                    kestrel_editor_set_marked_text(
                        ed,
                        snippet.as_ptr(),
                        pick(step) % 4096,
                        pick(step + 3) % 4096,
                    )
                };
                check_not_panic(status, "set_marked_text");
                assert_eq!(status, KestrelStatus::Ok);
                let status = unsafe { kestrel_editor_commit_marked_text(ed) };
                check_not_panic(status, "commit_marked_text");
                assert_eq!(status, KestrelStatus::Ok);
            }
            5 => {
                // Toggle vim off/on — re-enabling reseeds a fresh
                // bridge from the editor's current text/cursor.
                let enable = if vim_on { 0 } else { 1 };
                let status = unsafe { kestrel_editor_set_vim_enabled(ed, enable) };
                check_not_panic(status, "toggle vim");
                assert_eq!(status, KestrelStatus::Ok);
                vim_on = enable != 0;
                assert_eq!(unsafe { kestrel_editor_vim_enabled(ed) }, i32::from(vim_on));
            }
            6 => {
                // Mode read: known code while on, rejected+zeroed
                // while off.
                let mut mode: i32 = -7;
                let status = unsafe { kestrel_editor_vim_mode(ed, &mut mode) };
                check_not_panic(status, "vim_mode");
                if vim_on {
                    assert_eq!(status, KestrelStatus::Ok);
                    assert!((0..=8).contains(&mode), "vim mode code {mode} out of range");
                } else {
                    assert_eq!(status, KestrelStatus::InvalidArgument);
                    assert_eq!(mode, 0, "disabled vim_mode must zero the out");
                }
            }
            7 => {
                // Frame encode over the (possibly vim-driven)
                // selections, with derived geometry incl. non-finite.
                let widths = [0.0f32, -1.0, 80.0, f32::NAN, f32::INFINITY, 1e30];
                let width = widths[(b as usize) % widths.len()];
                let mut out = KestrelString::EMPTY;
                let status = unsafe {
                    kestrel_frame(
                        ed,
                        pick(step) % 100_000,
                        pick(step + 1) % 1000,
                        width,
                        &mut out,
                    )
                };
                check_not_panic(status, "frame");
                if status == KestrelStatus::Ok {
                    let blob = take(&out);
                    if !blob.is_empty() {
                        assert_eq!(&blob[..4], b"KDL1", "frame blob must carry the KDL1 magic");
                    }
                } else {
                    assert!(
                        out.ptr.is_null() && out.len == 0,
                        "frame error must zero out"
                    );
                    let _ = unsafe { kestrel_string_free(&out) };
                }
            }
            _ => {
                // External undo/redo: another divergence source.
                let code = if b % 18 == 8 {
                    KestrelCommand::Undo
                } else {
                    KestrelCommand::Redo
                };
                let status =
                    unsafe { kestrel_editor_handle_command(ed, code.as_i32(), std::ptr::null()) };
                check_not_panic(status, "undo/redo");
                assert_eq!(status, KestrelStatus::Ok);
            }
        }

        // After every step: text round-trips, UTF-16 length agrees,
        // selection is in bounds, and the event drain terminates.
        let text = editor_text(ed);
        let expected_utf16 = text.encode_utf16().count();
        assert_eq!(
            unsafe { kestrel_editor_len_utf16(ed) },
            expected_utf16,
            "len_utf16 disagrees with text {text:?}"
        );
        let (mut anchor, mut head) = (usize::MAX, usize::MAX);
        let status = unsafe { kestrel_editor_selection_utf16(ed, &mut anchor, &mut head) };
        check_not_panic(status, "selection_utf16");
        if status == KestrelStatus::Ok {
            assert!(
                anchor <= expected_utf16 && head <= expected_utf16,
                "selection {anchor}..{head} past len_utf16 {expected_utf16} for {text:?}"
            );
        }
        if step % 6 == 5 {
            drain_events(ed);
        }

        // Bound cumulative growth (see the module docs): reopen a
        // fresh session over the seed text and re-enable vim.
        if text.chars().count() > 262_144 {
            assert_eq!(unsafe { kestrel_editor_close(ed) }, KestrelStatus::Ok);
            ed = unsafe { kestrel_editor_open(initial_c.as_ptr()) };
            assert!(!ed.is_null(), "reopen after growth bound must succeed");
            check_not_panic(
                unsafe { kestrel_editor_set_vim_enabled(ed, 1) },
                "re-enable vim after reopen",
            );
            vim_on = true;
        }
    }

    drain_events(ed);
    assert_eq!(unsafe { kestrel_editor_close(ed) }, KestrelStatus::Ok);
    assert_eq!(
        unsafe { kestrel_editor_close(std::ptr::null_mut()) },
        KestrelStatus::Ok
    );
});
