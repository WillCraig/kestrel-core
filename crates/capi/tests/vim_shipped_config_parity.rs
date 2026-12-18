//! Shipped-ideavimrc parity through the C API (issue #461).
//!
//! The VimState-level replay corpus (`crates/vim/tests/ideavimrc.rs`)
//! already pins Will's shipped `assets/ideavimrc` behaviour on the
//! engine. This module drives the same shipped lines through the
//! exact surface the iPad shell uses — `kestrel_vim_*` (and, for the
//! timeout field, `kestrel_editor_vim_*`) — so a mapping, scope or
//! status-JSON regression that only exists across the FFI boundary
//! fails here instead of on device. Every expectation mirrors the
//! engine-level behaviour for the same key sequence.

use std::ffi::CString;

use kestrel_capi::editor::*;
use kestrel_capi::vim::*;
use kestrel_capi::{kestrel_string_free, KestrelStatus, KestrelString};

fn take(out: &KestrelString) -> String {
    let bytes = if out.len == 0 {
        Vec::new()
    } else {
        // SAFETY: `out` holds a live core-owned string.
        unsafe { std::slice::from_raw_parts(out.ptr.cast::<u8>(), out.len) }.to_vec()
    };
    // SAFETY: `out` came from a core export above.
    let _ = unsafe { kestrel_string_free(out) };
    String::from_utf8(bytes).expect("core strings are UTF-8 JSON/text")
}

/// RAII wrapper over a `kestrel_vim_*` handle.
struct Vim {
    handle: *mut KestrelVim,
}

impl Vim {
    fn new(text: &str) -> Self {
        let c = CString::new(text).expect("no interior NULs in fixtures");
        // SAFETY: `c` is a valid NUL-terminated string for the call.
        let handle = unsafe { kestrel_vim_new(c.as_ptr()) };
        assert!(!handle.is_null(), "kestrel_vim_new({text:?}) returned null");
        Self { handle }
    }

    /// Loads the shipped ideavimrc and asserts it is clean, exactly
    /// as the shell does on first Vim enable.
    fn with_shipped(text: &str) -> Self {
        let vim = Self::new(text);
        let mut out = KestrelString::EMPTY;
        // SAFETY: live handle, writable out.
        assert_eq!(
            unsafe { kestrel_vim_load_shipped_ideavimrc(vim.handle, &mut out) },
            KestrelStatus::Ok
        );
        assert_eq!(take(&out), "[]", "shipped ideavimrc must load clean");
        vim
    }

    fn load_ideavimrc(&self, rc: &str) -> serde_json::Value {
        let c = CString::new(rc).expect("no interior NULs in fixtures");
        let mut out = KestrelString::EMPTY;
        // SAFETY: live handle, NUL-terminated text, writable out.
        assert_eq!(
            unsafe { kestrel_vim_load_ideavimrc(self.handle, c.as_ptr(), &mut out) },
            KestrelStatus::Ok
        );
        serde_json::from_str(&take(&out)).expect("diagnostics JSON")
    }

    fn feed(&self, notation: &str) -> serde_json::Value {
        let c = CString::new(notation).expect("no interior NULs in fixtures");
        let mut out = KestrelString::EMPTY;
        // SAFETY: live handle, NUL-terminated notation, writable out.
        assert_eq!(
            unsafe { kestrel_vim_feed(self.handle, c.as_ptr(), &mut out) },
            KestrelStatus::Ok,
            "feed {notation:?}"
        );
        serde_json::from_str(&take(&out)).expect("effects JSON")
    }

    fn status(&self) -> serde_json::Value {
        let mut out = KestrelString::EMPTY;
        // SAFETY: live handle, writable out.
        assert_eq!(
            unsafe { kestrel_vim_status(self.handle, &mut out) },
            KestrelStatus::Ok
        );
        serde_json::from_str(&take(&out)).expect("status JSON")
    }

    fn text(&self) -> String {
        let mut out = KestrelString::EMPTY;
        // SAFETY: live handle, writable out.
        assert_eq!(
            unsafe { kestrel_vim_text(self.handle, &mut out) },
            KestrelStatus::Ok
        );
        take(&out)
    }

    fn cursor(&self) -> u64 {
        self.status()["cursor"].as_u64().expect("cursor number")
    }

    fn mode(&self) -> String {
        self.status()["mode"]
            .as_str()
            .expect("mode string")
            .to_string()
    }

    fn register_text(&self, name: &str) -> String {
        let c = CString::new(name).expect("single-char register names");
        let mut out = KestrelString::EMPTY;
        // SAFETY: live handle, NUL-terminated name, writable out.
        assert_eq!(
            unsafe { kestrel_vim_register(self.handle, c.as_ptr(), &mut out) },
            KestrelStatus::Ok
        );
        let value: serde_json::Value = serde_json::from_str(&take(&out)).expect("register JSON");
        value["text"].as_str().expect("register text").to_string()
    }

    fn set_cursor(&self, pos: usize) {
        // SAFETY: live handle.
        assert_eq!(
            unsafe { kestrel_vim_set_cursor(self.handle, pos) },
            KestrelStatus::Ok
        );
    }
}

impl Drop for Vim {
    fn drop(&mut self) {
        // SAFETY: the handle is live and unused after this.
        let _ = unsafe { kestrel_vim_close(self.handle) };
    }
}

fn command_ids(effects: &serde_json::Value) -> Vec<&str> {
    effects
        .as_array()
        .expect("effects array")
        .iter()
        .filter(|e| e["kind"] == "command")
        .filter_map(|e| e["id"].as_str())
        .collect()
}

fn messages(effects: &serde_json::Value) -> Vec<&str> {
    effects
        .as_array()
        .expect("effects array")
        .iter()
        .filter(|e| e["kind"] == "message")
        .filter_map(|e| e["text"].as_str())
        .collect()
}

#[test]
fn status_reports_insert_enter_effective_timeout() {
    // #461 part 1: the shipped config ends in `set notimeout` with
    // InsertEnter/InsertLeave autocmds switching timeout on only
    // while typing. The base option stays false in every mode; the
    // additive `timeout_effective` field carries the mode-derived
    // value the shell needs for expiry UI (jj waits at most
    // timeoutlen in Insert, leader prefixes never expire).
    let vim = Vim::with_shipped("hello");
    let options = &vim.status()["options"];
    assert_eq!(options["timeout"], false, "base: set notimeout");
    assert_eq!(options["timeout_effective"], false, "Normal: notimeout");
    assert_eq!(options["timeoutlen"], 500);

    vim.feed("i");
    assert_eq!(vim.mode(), "insert");
    let options = &vim.status()["options"];
    assert_eq!(options["timeout"], false, "base unchanged in Insert");
    assert_eq!(
        options["timeout_effective"], true,
        "InsertEnter set timeout: jj must expire"
    );

    vim.feed("<Esc>");
    assert_eq!(vim.mode(), "normal");
    let options = &vim.status()["options"];
    assert_eq!(options["timeout"], false);
    assert_eq!(
        options["timeout_effective"], false,
        "InsertLeave set notimeout"
    );

    // Without autocmd overrides the effective value follows the
    // base option in both modes (engine default: timeout on).
    let plain = Vim::new("hello");
    let options = &plain.status()["options"];
    assert_eq!(options["timeout"], true);
    assert_eq!(options["timeout_effective"], true);
    plain.feed("i");
    let options = &plain.status()["options"];
    assert_eq!(options["timeout_effective"], true);
}

#[test]
fn editor_status_reports_same_effective_timeout() {
    // The editor path (`kestrel_editor_vim_status`) shares the pure
    // path's status builder; pin the field there too so the shell
    // gets the same answer whichever handle it holds (#461).
    // SAFETY: raw editor handle, closed at the end of the test.
    unsafe {
        let ed = kestrel_editor_open(c"hello".as_ptr());
        assert!(!ed.is_null());
        assert_eq!(kestrel_editor_set_vim_enabled(ed, 1), KestrelStatus::Ok);
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            kestrel_editor_vim_load_shipped_ideavimrc(ed, &mut out),
            KestrelStatus::Ok
        );
        assert_eq!(take(&out), "[]");

        let status = |ed: *mut KestrelEditor| {
            let mut out = KestrelString::EMPTY;
            assert_eq!(kestrel_editor_vim_status(ed, &mut out), KestrelStatus::Ok);
            serde_json::from_str::<serde_json::Value>(&take(&out)).expect("status JSON")
        };
        let options = &status(ed)["options"];
        assert_eq!(options["timeout"], false);
        assert_eq!(options["timeout_effective"], false);

        assert_eq!(
            kestrel_editor_vim_feed(ed, c"i".as_ptr()),
            KestrelStatus::Ok
        );
        let status = status(ed);
        assert_eq!(status["mode"], "insert");
        assert_eq!(status["options"]["timeout"], false);
        assert_eq!(status["options"]["timeout_effective"], true);

        assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
    }
}

#[test]
fn ctrl_s_saves_all_in_select_mode() {
    // Shipped: `smap <C-s> <Action>(SaveAll)` alongside the n/x/i
    // variants. Engine-level coverage pins Normal/Insert/Visual;
    // Select (entered with gh) must dispatch through the smap scope
    // and keep Select mode, like the other modes keep theirs.
    let vim = Vim::with_shipped("hello");
    vim.feed("gh");
    assert_eq!(vim.mode(), "select");
    let effects = vim.feed("<C-s>");
    assert_eq!(command_ids(&effects), ["editor.saveAll"]);
    assert_eq!(vim.mode(), "select", "SaveAll retains the current mode");
    assert_eq!(vim.text(), "hello", "SaveAll edits nothing");
}

#[test]
fn visual_gsa_wraps_selection_via_vsurround_plug() {
    // Shipped: `xmap gsa <Plug>VSurround` (the mini.surround-style
    // alias; plain Visual S reaches the same Plug natively).
    let vim = Vim::with_shipped("say hello there");
    vim.set_cursor(4);
    let effects = vim.feed("vllgsa\"");
    assert_eq!(effects, serde_json::json!([]));
    assert_eq!(vim.text(), "say \"hel\"lo there");
    assert_eq!(vim.cursor(), 4);
    assert_eq!(vim.mode(), "normal");
}

#[test]
fn visual_copilot_and_debug_stubs_report_not_available_yet() {
    // Shipped xmap rows: <leader>aa (Copilot chat), <leader>aq
    // (Copilot inline) and <leader>de (Evaluate Expression) are
    // stub actions. In Visual mode they must surface the same
    // "Not available yet" message as Normal mode, emit no command,
    // and leave the selection (and mode) untouched.
    for (keys, fragment) in [
        (" aa", "Not available yet: Copilot Chat"),
        (" aq", "Not available yet: Copilot Inline Chat"),
        (" de", "Not available yet: Evaluate Expression"),
    ] {
        let vim = Vim::with_shipped("hello world");
        vim.feed("v");
        assert_eq!(vim.mode(), "visual");
        let effects = vim.feed(keys);
        assert!(
            command_ids(&effects).is_empty(),
            "{keys:?} is a stub, got {effects:?}"
        );
        assert!(
            messages(&effects).contains(&fragment),
            "{keys:?} should say {fragment:?}, got {effects:?}"
        );
        assert_eq!(vim.mode(), "visual", "{keys:?} keeps Visual mode");
        assert_eq!(vim.text(), "hello world");
    }
}

#[test]
fn leader_wj_wk_wl_focus_windows() {
    // Shipped: nnoremap <leader>wj <C-w>j (and wk/wl/wh) — the
    // explicit Space-w aliases alongside raw <C-h/j/k/l>.
    for (keys, expected) in [
        (" wj", "window.focusDown"),
        (" wk", "window.focusUp"),
        (" wl", "window.focusRight"),
        (" wh", "window.focusLeft"),
    ] {
        let vim = Vim::with_shipped("hello");
        let effects = vim.feed(keys);
        assert_eq!(
            command_ids(&effects),
            [expected],
            "keys {keys:?} should emit {expected}, got {effects:?}"
        );
    }
}

#[test]
fn operator_pending_n_expr_inverts_after_forward_and_backward_search() {
    // Shipped: onoremap <expr> n/N following v:searchforward (the
    // LazyVim rule: n always forward, N always backward). With
    // matches at 2/8/14/20 the two directions delete different
    // spans, so a dropped expr mapping (built-in n/N following the
    // last search direction instead) fails these assertions.
    // NOTE: expectations follow the corrected incsearch landing
    // (#732): /two from a non-match cursor lands on the first match
    // either way, so this test is independent of that fix.
    const TEXT: &str = "x two a two b two c two";

    // After /two the cursor sits on the first match (2):
    // dn deletes forward to the next match (2..8), while the
    // expr-backed dN deletes backward, wrapping to the last
    // match and leaving only it (2..20).
    let vim = Vim::with_shipped(TEXT);
    vim.feed("/two<CR>");
    assert_eq!(vim.cursor(), 2);
    vim.feed("dn");
    assert_eq!(vim.text(), "x two b two c two");
    assert_eq!(vim.register_text("\""), "two a ");

    let vim = Vim::with_shipped(TEXT);
    vim.feed("/two<CR>");
    vim.feed("dN");
    assert_eq!(vim.text(), "x two");
    assert_eq!(vim.register_text("\""), "two a two b two c ");

    // After ?two the expr mappings still keep the LazyVim rule
    // (n forward, N backward): v:searchforward is false, so
    // onoremap n -> built-in N and onoremap N -> built-in n, which
    // swap the built-in directions after a reverse search. ?two
    // from G lands on the last match (20); dn now deletes forward
    // (wrapping past EOF to the first match), dN backward.
    // Probed nvim 0.12.6 with the two shipped onoremap lines:
    // `G?two<CR>dn` leaves "x two" ("two a two b two c "), and
    // `G?two<CR>dN` leaves "x two a two b two" ("two c ").
    let vim = Vim::with_shipped(TEXT);
    vim.feed("G?two<CR>");
    assert_eq!(vim.cursor(), 20);
    vim.feed("dn");
    assert_eq!(vim.text(), "x two");
    assert_eq!(vim.register_text("\""), "two a two b two c ");

    let vim = Vim::with_shipped(TEXT);
    vim.feed("G?two<CR>");
    vim.feed("dN");
    assert_eq!(vim.text(), "x two a two b two");
    assert_eq!(vim.register_text("\""), "two c ");

    // yN yanks the expr direction without touching the text.
    let vim = Vim::with_shipped(TEXT);
    vim.feed("/two<CR>");
    vim.feed("yN");
    assert_eq!(vim.text(), TEXT);
    assert_eq!(vim.register_text("\""), "two a two b two c ");
    assert_eq!(vim.cursor(), 2);
}

#[test]
fn set_sneak_via_load_ideavimrc_enables_status_and_jumps() {
    // `set sneak` is commented out in the shipped file (off by
    // default, plain s/S keep their substitute meanings); loading
    // it through kestrel_vim_load_ideavimrc must flip the status
    // flag the shell renders and arm the two-char jump.
    let vim = Vim::new("zz ab zz ab");
    assert_eq!(vim.status()["sneak_enabled"], false);
    let diagnostics = vim.load_ideavimrc("set sneak\n");
    assert_eq!(diagnostics, serde_json::json!([]));
    assert_eq!(vim.status()["sneak_enabled"], true);

    vim.feed("sab");
    assert_eq!(vim.cursor(), 3, "sneak lands on the first ab");
    vim.feed(";");
    assert_eq!(vim.cursor(), 9, "; repeats to the next ab");
    vim.feed("Sab");
    assert_eq!(vim.cursor(), 3, "S jumps backward to the previous ab");

    // The shipped file keeps sneak off: `sab` is plain substitute
    // (delete the char under the cursor, enter Insert, type "ab")
    // rather than a jump to the first "ab" at offset 3.
    let shipped = Vim::with_shipped("zz ab zz ab");
    assert_eq!(shipped.status()["sneak_enabled"], false);
    shipped.feed("sab");
    assert_eq!(shipped.text(), "abz ab zz ab");
    assert_eq!(shipped.mode(), "insert");
    assert_eq!(shipped.cursor(), 2);
}
