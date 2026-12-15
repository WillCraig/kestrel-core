#![no_main]
//! Fuzz target for the Vim C ABI (`kestrel_vim_*`, issue #199/#314).
//!
//! Drives the actual C exports in `crates/capi/src/vim.rs` — not just
//! the pure-Rust `VimState` engine (`vim_state` / `vimrc_parse`
//! targets) — with derived text, notation, `.ideavimrc`, clock,
//! cursor and register inputs:
//!
//! - `kestrel_vim_new` over valid, lossy and invalid-UTF-8 strings,
//!   plus the null-handle / null-out / null-string error contract.
//! - `kestrel_vim_load_ideavimrc` / `_load_shipped_ideavimrc`
//!   diagnostics JSON, then feeds under the loaded config.
//! - `kestrel_vim_feed` / `_feed_at` / `_poll_at` effects JSON
//!   (write/quit/edit/message/command kinds) and the fake clock.
//! - The reseed path: `kestrel_vim_set_text` with derived text and
//!   huge cursors, `kestrel_vim_set_cursor`, then more feeds.
//! - `kestrel_vim_register`, `_queue_confirmations`, the numeric
//!   setters (shiftwidth/page-lines/wrap-width with 0 and huge
//!   values), filename/commentstring setters, status/which-key
//!   JSON, and the clipboard callback bridge.
//!
//! Invariants on every call: no `Panic` status crosses the boundary
//! (a panic in core becomes `Panic`, which is a finding), every
//! `Ok` JSON out parses, error outs are zeroed, and the status
//! cursor / visual ranges stay inside the current text.
//!
//! Run with: `cargo +nightly fuzz run capi_vim` from the repo root
//! (cargo-fuzz: https://github.com/rust-fuzz/cargo-fuzz). Not run in
//! CI as a fuzzer; the crate unit tests pin the same contracts.

use std::ffi::{c_char, c_void, CString};

use kestrel_capi::vim::*;
use kestrel_capi::{kestrel_string_clone, kestrel_string_free, KestrelStatus, KestrelString};
use libfuzzer_sys::fuzz_target;

/// Builds a C string from raw bytes up to the first NUL. The bytes
/// may be invalid UTF-8, which is deliberate: several probes feed
/// them to the exports to pin the `InvalidUtf8` paths.
fn raw_cstring(bytes: &[u8]) -> CString {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    CString::new(&bytes[..end]).expect("truncated at first NUL")
}

/// Builds a C string from lossy UTF-8 text truncated at the first
/// NUL (a C caller cannot pass interior NULs anyway).
fn text_cstring(text: &str) -> CString {
    let truncated = text.split('\0').next().unwrap_or("");
    CString::new(truncated).expect("NUL-free by construction")
}

/// Copies a core-owned out-string out and frees it, asserting the
/// free succeeds. `EMPTY` frees as a no-op.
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

fn take_json(out: &KestrelString, ctx: &str) -> serde_json::Value {
    let bytes = take(out);
    serde_json::from_slice(&bytes)
        .unwrap_or_else(|e| panic!("{ctx}: out is not JSON ({e}): {bytes:?}"))
}

fn check_status(status: KestrelStatus, ctx: &str) {
    assert_ne!(
        status,
        KestrelStatus::Panic,
        "{ctx}: a panic crossed the C boundary"
    );
}

/// On error the out-parameter must be zeroed (module contract).
fn check_zeroed_on_error(status: KestrelStatus, out: &KestrelString, ctx: &str) {
    check_status(status, ctx);
    if status != KestrelStatus::Ok {
        assert!(
            out.ptr.is_null() && out.len == 0,
            "{ctx}: error {status:?} left a non-zeroed out (ptr={:p}, len={})",
            out.ptr,
            out.len
        );
        // Freeing the zeroed sentinel is a no-op, never a crash.
        let _ = unsafe { kestrel_string_free(out) };
    }
}

const FEED_BATTERY: &[&str] = &[
    "dw",
    "dd",
    "cwbye<Esc>",
    "2d2w",
    "vlld",
    "<C-V>jj$d",
    "viwu",
    "gUU",
    "ywp",
    "\"ayw",
    "/a<CR>n",
    "?a<CR>N",
    ":%s/a/b/g<CR>",
    ":s/a/b/gi<CR>",
    ":s/a/b/gc<CR>",
    "qaxxq@a",
    "diw",
    "oNew<Esc>",
    "u<C-R>",
    "gcc",
    "ysiw\"",
    "cs\"'",
    "gh",
    ":w<CR>",
    ":q<CR>",
    ":wq<CR>",
    ":x<CR>",
    ":e some/path.rs<CR>",
    ":noh<CR>",
    "999999999999999999999dw",
];

const REGISTERS: &[char] = &[
    '"', 'a', 'A', 'z', 'Z', '0', '9', '-', '+', '*', '/', '%', '_', '!', 'q',
];

struct TestClipboard {
    stored: String,
    gets: usize,
    sets: usize,
    last_kind: i32,
    last_width: usize,
}

unsafe extern "C" fn clip_get(data: *mut c_void, out: *mut KestrelString) -> i32 {
    // SAFETY: the fuzz harness owns this box for the whole install.
    let clip = unsafe { &mut *(data as *mut TestClipboard) };
    clip.gets += 1;
    if clip.stored.is_empty() {
        0
    } else {
        // SAFETY: `out` is writable per the callback contract.
        let status = unsafe { kestrel_string_clone(clip.stored.as_ptr(), clip.stored.len(), out) };
        i32::from(status == KestrelStatus::Ok)
    }
}

unsafe extern "C" fn clip_set(data: *mut c_void, text: *const c_char, kind: i32, width: usize) {
    // SAFETY: the fuzz harness owns this box for the whole install,
    // and the bridge only passes NUL-terminated text.
    let clip = unsafe { &mut *(data as *mut TestClipboard) };
    clip.sets += 1;
    clip.last_kind = kind;
    clip.last_width = width;
    if !text.is_null() {
        clip.stored = unsafe { std::ffi::CStr::from_ptr(text) }
            .to_string_lossy()
            .into_owned();
    }
}

fuzz_target!(|data: &[u8]| {
    if data.len() < 9 {
        return;
    }
    let selector = data[0];
    let seed = u64::from_le_bytes(data[1..9].try_into().expect("8-byte seed"));
    let bounded = &data[..data.len().min(1 << 15)];
    let lossy = String::from_utf8_lossy(bounded).into_owned();
    let text_c = text_cstring(&lossy);

    // The raw-bytes probe: invalid UTF-8 must yield a null handle
    // (and must not crash); valid bytes must yield a live one whose
    // text round-trips. We do not reuse this handle further — the
    // main handle below is built from guaranteed-valid text.
    unsafe {
        let raw = raw_cstring(&data[1..]);
        let probe = kestrel_vim_new(raw.as_ptr());
        if std::str::from_utf8(raw.as_bytes()).is_ok() {
            assert!(!probe.is_null(), "valid UTF-8 must open a Vim handle");
            let mut out = KestrelString::EMPTY;
            let status = kestrel_vim_text(probe, &mut out);
            check_status(status, "probe text");
            if status == KestrelStatus::Ok {
                assert_eq!(take(&out), raw.as_bytes());
            } else {
                check_zeroed_on_error(status, &out, "probe text");
            }
        }
        assert_eq!(kestrel_vim_close(probe), KestrelStatus::Ok);
    }

    let vim = unsafe { kestrel_vim_new(text_c.as_ptr()) };
    assert!(!vim.is_null(), "valid text must open a Vim handle");

    // Null-handle / null-out / null-string contract, pinned once.
    unsafe {
        let mut stale = KestrelString {
            ptr: b"stale!".as_ptr().cast::<c_char>(),
            len: 99,
        };
        let status = kestrel_vim_feed(std::ptr::null_mut(), c"x".as_ptr(), &mut stale);
        assert_eq!(status, KestrelStatus::NullHandle);
        assert!(
            stale.ptr.is_null() && stale.len == 0,
            "null-handle feed must zero out"
        );
        let _ = kestrel_string_free(&stale);

        let mut out = KestrelString::EMPTY;
        assert_eq!(
            kestrel_vim_feed(vim, std::ptr::null(), &mut out),
            KestrelStatus::NullString
        );
        check_zeroed_on_error(KestrelStatus::NullString, &out, "null notation");
        assert_eq!(
            kestrel_vim_feed(vim, c"x".as_ptr(), std::ptr::null_mut()),
            KestrelStatus::InvalidArgument
        );
        assert_eq!(
            kestrel_vim_text(vim, std::ptr::null_mut()),
            KestrelStatus::InvalidArgument
        );
        assert_eq!(
            kestrel_vim_status(std::ptr::null(), &mut out),
            KestrelStatus::NullHandle
        );
    }

    // Clipboard bridge: install well-behaved callbacks, exercise
    // unnamedplus routing under the shipped config, then remove.
    let mut clip = TestClipboard {
        stored: String::from_utf8_lossy(data.get(9..data.len().min(64)).unwrap_or(&[]))
            .into_owned(),
        gets: 0,
        sets: 0,
        last_kind: -1,
        last_width: usize::MAX,
    };
    unsafe {
        let mut out = KestrelString::EMPTY;
        let status = kestrel_vim_set_clipboard_callbacks(
            vim,
            Some(clip_get),
            &mut clip as *mut TestClipboard as *mut c_void,
            Some(clip_set),
            &mut clip as *mut TestClipboard as *mut c_void,
        );
        check_status(status, "set_clipboard_callbacks");
        if selector % 3 == 0 {
            let status = kestrel_vim_load_shipped_ideavimrc(vim, &mut out);
            check_status(status, "load_shipped_ideavimrc");
            if status == KestrelStatus::Ok {
                let diags = take_json(&out, "shipped ideavimrc diagnostics");
                assert!(
                    diags.as_array().is_some(),
                    "diagnostics must be an array: {diags}"
                );
            } else {
                check_zeroed_on_error(status, &out, "load_shipped_ideavimrc");
            }
        }
        let yank = text_cstring("yiw");
        let status = kestrel_vim_feed(vim, yank.as_ptr(), &mut out);
        check_status(status, "clipboard yank feed");
        let _ = take_json(&out, "clipboard yank effects");
        let status = kestrel_vim_set_clipboard_callbacks(
            vim,
            None,
            std::ptr::null_mut(),
            None,
            std::ptr::null_mut(),
        );
        check_status(status, "clear_clipboard_callbacks");
        assert!(
            clip.sets <= 64 && clip.gets <= 64,
            "callback storm: gets={} sets={}",
            clip.gets,
            clip.sets
        );
        let _ = (clip.last_kind, clip.last_width);
    }

    // Ideavimrc loading over the C boundary (the derived text is the
    // config), then feeds replay under whatever it defined.
    unsafe {
        let mut out = KestrelString::EMPTY;
        let rc = text_cstring(&lossy);
        let status = kestrel_vim_load_ideavimrc(vim, rc.as_ptr(), &mut out);
        check_status(status, "load_ideavimrc");
        if status == KestrelStatus::Ok {
            let diags = take_json(&out, "ideavimrc diagnostics");
            let diags = diags.as_array().expect("diagnostics must be an array");
            for d in diags {
                assert!(
                    d["line"].as_u64().is_some_and(|l| l >= 1),
                    "bad diag line: {d}"
                );
                assert!(
                    d["message"].as_str().is_some_and(|m| !m.is_empty()),
                    "diag without message: {d}"
                );
            }
        } else {
            check_zeroed_on_error(status, &out, "load_ideavimrc");
        }
    }

    // Derived scalar setters, including 0 / huge / clock extremes.
    let derived_usize = |shift: u32| -> usize { (seed >> shift) as usize % 1_000_003 };
    unsafe {
        assert_eq!(
            kestrel_vim_set_shiftwidth(vim, (seed as usize) % 4),
            KestrelStatus::Ok
        );
        check_status(
            kestrel_vim_set_page_lines(vim, derived_usize(8)),
            "set_page_lines",
        );
        check_status(
            kestrel_vim_set_wrap_width(vim, derived_usize(20)),
            "set_wrap_width",
        );
        check_status(kestrel_vim_set_cursor(vim, derived_usize(32)), "set_cursor");
        let name = text_cstring(&lossy);
        check_status(kestrel_vim_set_filename(vim, name.as_ptr()), "set_filename");
        let comment = text_cstring(if selector % 2 == 0 { "// %s" } else { &lossy });
        check_status(
            kestrel_vim_set_commentstring(vim, comment.as_ptr()),
            "set_commentstring",
        );
        // Confirmations: a derived alphabet string (mostly invalid,
        // sometimes valid when all chars land in yYnN).
        let answers: String = data
            .iter()
            .skip(9)
            .take(32)
            .map(|&b| b"yYnNxa "[(b as usize) % 7] as char)
            .collect();
        let answers_c = CString::new(answers.as_str()).unwrap();
        let status = kestrel_vim_queue_confirmations(vim, answers_c.as_ptr());
        check_status(status, "queue_confirmations");
        let all_valid = answers.chars().all(|c| matches!(c, 'y' | 'Y' | 'n' | 'N'));
        assert_eq!(
            status == KestrelStatus::Ok,
            all_valid,
            "queue_confirmations({answers:?}) -> {status:?}"
        );
        check_status(kestrel_vim_mark_saved(vim), "mark_saved");
        check_status(kestrel_vim_mark_modified(vim), "mark_modified");
    }

    // Feed battery + a derived random notation string. After every
    // feed the effects/status JSON must parse and the cursor and
    // visual ranges must stay in bounds.
    let feed_and_check = |vim: *mut KestrelVim, notation: &CString, ctx: &str| unsafe {
        let mut out = KestrelString::EMPTY;
        let status = kestrel_vim_feed(vim, notation.as_ptr(), &mut out);
        check_status(status, ctx);
        assert_eq!(status, KestrelStatus::Ok, "{ctx}: valid notation must feed");
        let effects = take_json(&out, ctx);
        let effects = effects.as_array().expect("effects must be an array");
        for effect in effects {
            assert!(
                effect["kind"].as_str().is_some_and(|k| !k.is_empty()),
                "{ctx}: effect without kind: {effect}"
            );
        }
    };

    for seq in FEED_BATTERY {
        feed_and_check(vim, &CString::new(*seq).unwrap(), &format!("feed {seq:?}"));
    }
    {
        const ALPHABET: &[char] = &[
            'd', 'c', 'y', 'w', 'b', 'e', 'x', 'v', 'V', 'i', 'a', 'j', 'k', 'h', 'l', '0', '$',
            'p', 'u', '.', '"', 'g', '>', '<', '/', ':', 'q', '@', 'r', '~', '%', 's', 'S',
        ];
        let mut notation = String::new();
        for (i, &b) in data.iter().enumerate().skip(9).take(64) {
            if i % 7 == 3 {
                notation.push_str("<Esc>");
            } else if i % 11 == 5 {
                notation.push_str("<CR>");
            } else {
                notation.push(ALPHABET[(b as usize) % ALPHABET.len()]);
            }
        }
        feed_and_check(vim, &text_cstring(&notation), "feed derived notation");
    }

    // Fake-clock paths: feed_at with a jumping clock, then poll_at
    // far in the future must expire any pending mapping cleanly.
    unsafe {
        let mut out = KestrelString::EMPTY;
        let j = CString::new("j").unwrap();
        let at = (seed % 1_000_000) + 1_000;
        for delta in [0u64, 1, 100, 5_000, u64::MAX - at] {
            let status = kestrel_vim_feed_at(vim, j.as_ptr(), at.wrapping_add(delta), &mut out);
            check_status(status, "feed_at");
            if status == KestrelStatus::Ok {
                let _ = take_json(&out, "feed_at effects");
            } else {
                check_zeroed_on_error(status, &out, "feed_at");
            }
        }
        let status = kestrel_vim_poll_at(vim, u64::MAX, &mut out);
        check_status(status, "poll_at");
        if status == KestrelStatus::Ok {
            let _ = take_json(&out, "poll_at effects");
        } else {
            check_zeroed_on_error(status, &out, "poll_at");
        }
    }

    // Reseed over the C boundary: replace the whole text with a
    // derived value and a derived (often huge) cursor, then feed
    // again. `replace_text` clamps the cursor to the new length.
    unsafe {
        let replacement = text_cstring(&lossy);
        let cursor = ((seed >> 40) as usize) % 1_000_003;
        let status = kestrel_vim_set_text(vim, replacement.as_ptr(), cursor);
        check_status(status, "set_text reseed");
        assert_eq!(status, KestrelStatus::Ok);

        let mut out = KestrelString::EMPTY;
        let status = kestrel_vim_status(vim, &mut out);
        check_status(status, "status after reseed");
        assert_eq!(status, KestrelStatus::Ok);
        let status_json = take_json(&out, "status after reseed");
        let text_status = kestrel_vim_text(vim, &mut out);
        assert_eq!(text_status, KestrelStatus::Ok);
        let text = take(&out);
        let char_len = String::from_utf8_lossy(&text).chars().count();
        let cursor_at = status_json["cursor"].as_u64().expect("status cursor");
        assert!(
            cursor_at as usize <= char_len,
            "cursor {cursor_at} past reseeded text of {char_len} chars"
        );
        feed_and_check(vim, &CString::new("dw").unwrap(), "feed after reseed");
    }

    // Status / text / which-key / register / last-error reads, with
    // invariant checks on the JSON shapes.
    unsafe {
        let mut out = KestrelString::EMPTY;

        let status = kestrel_vim_status(vim, &mut out);
        check_status(status, "status");
        assert_eq!(status, KestrelStatus::Ok);
        let json = take_json(&out, "status");
        let mode = json["mode"].as_str().expect("status mode");
        assert!(
            matches!(
                mode,
                "normal"
                    | "insert"
                    | "visual"
                    | "visual_line"
                    | "visual_block"
                    | "select"
                    | "select_line"
                    | "select_block"
                    | "replace"
            ),
            "unknown mode {mode:?} in {json}"
        );

        let status = kestrel_vim_which_key_hints(vim, &mut out);
        check_status(status, "which_key_hints");
        if status == KestrelStatus::Ok {
            let hints = take_json(&out, "which_key_hints");
            assert!(
                hints.as_array().is_some(),
                "hints must be an array: {hints}"
            );
        } else {
            check_zeroed_on_error(status, &out, "which_key_hints");
        }

        for &reg in REGISTERS {
            let name = CString::new(reg.to_string()).unwrap();
            let status = kestrel_vim_register(vim, name.as_ptr(), &mut out);
            check_status(status, "register");
            if status == KestrelStatus::Ok {
                let value = take_json(&out, "register");
                if !value.is_null() {
                    assert!(value["text"].is_string(), "register text: {value}");
                    assert!(
                        matches!(
                            value["kind"].as_str(),
                            Some("charwise" | "linewise" | "blockwise")
                        ),
                        "register kind: {value}"
                    );
                }
            } else {
                check_zeroed_on_error(status, &out, "register");
            }
        }
        // Multi-char and empty register names are InvalidArgument.
        for bad in ["", "ab", "!!", "abc"] {
            let name = CString::new(bad).unwrap();
            let status = kestrel_vim_register(vim, name.as_ptr(), &mut out);
            assert_eq!(status, KestrelStatus::InvalidArgument, "register {bad:?}");
            check_zeroed_on_error(status, &out, "register bad name");
        }

        // Error, then last_error must be readable UTF-8 (possibly
        // sticky-empty — the register path does not set it).
        let ab = CString::new("ab").unwrap();
        let _ = kestrel_vim_register(vim, ab.as_ptr(), &mut out);
        let status = kestrel_vim_last_error(vim, &mut out);
        check_status(status, "last_error");
        if status == KestrelStatus::Ok {
            let bytes = take(&out);
            assert!(
                std::str::from_utf8(&bytes).is_ok(),
                "last_error not UTF-8: {bytes:?}"
            );
        } else {
            check_zeroed_on_error(status, &out, "last_error");
        }

        // Final bounds: cursor and visual ranges inside the text.
        let mut text_out = KestrelString::EMPTY;
        assert_eq!(kestrel_vim_text(vim, &mut text_out), KestrelStatus::Ok);
        let text = take(&text_out);
        let char_len = String::from_utf8_lossy(&text).chars().count();
        let status = kestrel_vim_status(vim, &mut out);
        assert_eq!(status, KestrelStatus::Ok);
        let json = take_json(&out, "final status");
        let cursor = json["cursor"].as_u64().expect("final cursor") as usize;
        assert!(
            cursor <= char_len + 1,
            "cursor {cursor} out of bounds (len {char_len}) in {json}"
        );
        if let Some(ranges) = json["visual_selections"].as_array() {
            for range in ranges {
                let (start, end) = (
                    range[0].as_u64().expect("range start") as usize,
                    range[1].as_u64().expect("range end") as usize,
                );
                assert!(
                    start <= end && end <= char_len + 1,
                    "visual range {start}..{end} out of bounds (len {char_len})"
                );
            }
        }

        assert_eq!(kestrel_vim_close(vim), KestrelStatus::Ok);
        assert_eq!(kestrel_vim_close(std::ptr::null_mut()), KestrelStatus::Ok);
    }
});
