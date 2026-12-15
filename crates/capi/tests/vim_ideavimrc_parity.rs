//! Shipped-ideavimrc parity through the standalone Vim C API
//! (issue #461, round-3 audit).
//!
//! `crates/vim/tests/ideavimrc.rs` replays Will's config lines
//! against `VimState` directly; this module drives the same lines
//! through `kestrel_vim_*` — the exact surface the shell polls —
//! for the rows that previously had no C-API coverage: Select-mode
//! `<C-s>`, visual `gsa`, visual Copilot/debug stub messages,
//! leader window-focus keys, operator-pending `N`, `set sneak`
//! via `kestrel_vim_load_ideavimrc`, the uncommented `<A-j>`
//! move-line block (#457), and the effective-timeout status field.

use std::ffi::CString;

use kestrel_capi::vim::*;
use kestrel_capi::{kestrel_string_free, KestrelStatus, KestrelString};

fn cs(s: &str) -> CString {
    CString::new(s).unwrap()
}

/// # Safety-caller: `out` must hold a live core string.
unsafe fn take(out: &KestrelString) -> String {
    let bytes = if out.len == 0 {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(out.ptr.cast::<u8>(), out.len) }.to_vec()
    };
    assert_eq!(unsafe { kestrel_string_free(out) }, KestrelStatus::Ok);
    String::from_utf8(bytes).unwrap()
}

struct Vim(*mut KestrelVim);

impl Vim {
    fn new(text: &str) -> Self {
        let vim = unsafe { kestrel_vim_new(cs(text).as_ptr()) };
        assert!(!vim.is_null());
        Self(vim)
    }

    fn load_shipped(&self) -> String {
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_vim_load_shipped_ideavimrc(self.0, &mut out) },
            KestrelStatus::Ok
        );
        unsafe { take(&out) }
    }

    fn load(&self, rc: &str) -> String {
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_vim_load_ideavimrc(self.0, cs(rc).as_ptr(), &mut out) },
            KestrelStatus::Ok
        );
        unsafe { take(&out) }
    }

    fn feed(&self, notation: &str) -> serde_json::Value {
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_vim_feed(self.0, cs(notation).as_ptr(), &mut out) },
            KestrelStatus::Ok,
            "feed {notation:?}"
        );
        serde_json::from_str(&unsafe { take(&out) }).unwrap()
    }

    fn text(&self) -> String {
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_vim_text(self.0, &mut out) },
            KestrelStatus::Ok
        );
        unsafe { take(&out) }
    }

    fn status(&self) -> serde_json::Value {
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_vim_status(self.0, &mut out) },
            KestrelStatus::Ok
        );
        serde_json::from_str(&unsafe { take(&out) }).unwrap()
    }
}

impl Drop for Vim {
    fn drop(&mut self) {
        assert_eq!(unsafe { kestrel_vim_close(self.0) }, KestrelStatus::Ok);
    }
}

fn command_ids(effects: &serde_json::Value) -> Vec<&str> {
    effects
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| {
            if e["kind"] == "command" {
                e["id"].as_str()
            } else {
                None
            }
        })
        .collect()
}

fn messages(effects: &serde_json::Value) -> Vec<&str> {
    effects
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| {
            if e["kind"] == "message" {
                e["text"].as_str()
            } else {
                None
            }
        })
        .collect()
}

#[test]
fn select_mode_ctrl_s_saves_and_stays_in_select() {
    let vim = Vim::new("hello");
    assert_eq!(vim.load_shipped(), "[]");
    vim.feed("gh");
    assert_eq!(vim.status()["mode"], "select");
    let fx = vim.feed("<C-s>");
    assert_eq!(command_ids(&fx), vec!["editor.saveAll"], "{fx}");
    assert_eq!(vim.status()["mode"], "select", "SaveAll retains mode");
}

#[test]
fn visual_gsa_surrounds_through_c_api() {
    let vim = Vim::new("hello world");
    vim.load_shipped();
    vim.feed("viw");
    vim.feed("gsa\"");
    assert_eq!(vim.text(), "\"hello\" world");
}

#[test]
fn visual_copilot_and_debug_stubs_message() {
    for (keys, fragment) in [(" aa", "Copilot Chat"), (" de", "Evaluate Expression")] {
        let vim = Vim::new("hello");
        vim.load_shipped();
        vim.feed("v");
        let fx = vim.feed(keys);
        assert!(command_ids(&fx).is_empty(), "{keys:?}: {fx}");
        assert!(
            messages(&fx)
                .iter()
                .any(|m| m.contains("Not available yet:") && m.contains(fragment)),
            "{keys:?}: {fx}"
        );
    }
}

#[test]
fn leader_window_focus_keys_through_c_api() {
    let vim = Vim::new("hello");
    vim.load_shipped();
    for (keys, expected) in [
        (" wh", "window.focusLeft"),
        (" wj", "window.focusDown"),
        (" wk", "window.focusUp"),
        (" wl", "window.focusRight"),
    ] {
        let fx = vim.feed(keys);
        assert_eq!(command_ids(&fx), vec![expected], "{keys:?}: {fx}");
    }
}

#[test]
fn operator_pending_n_expr_after_both_search_directions() {
    // LazyVim rule, operator form (`onoremap <expr> N …` in the
    // shipped file): N always goes opposite the last search
    // direction's repeat.
    let after_reverse = Vim::new("one two one two one");
    after_reverse.load_shipped();
    after_reverse.feed("?two<CR>");
    assert_eq!(after_reverse.status()["cursor"], 12);
    after_reverse.feed("dN");
    assert_eq!(after_reverse.text(), "one two one");

    let after_forward = Vim::new("one two one two one");
    after_forward.load_shipped();
    after_forward.feed("/two<CR>");
    assert_eq!(after_forward.status()["cursor"], 4);
    after_forward.feed("dN");
    assert_eq!(after_forward.text(), "one two one");
}

#[test]
fn set_sneak_via_c_api_load() {
    let vim = Vim::new("hello hello");
    assert_eq!(vim.load("set sneak\n"), "[]");
    assert_eq!(vim.status()["sneak_enabled"], true);
    vim.feed("slo");
    assert_eq!(vim.status()["cursor"], 3);
}

#[test]
fn uncommented_alt_j_move_line_through_c_api() {
    // Issue #457 at the C-API level: the shipped file's optional
    // block, uncommented, moves the line instead of emitting a
    // bare command effect.
    let vim = Vim::new("one\ntwo\nthree");
    assert_eq!(
        vim.load("nmap <A-j> <Action>(MoveLineDown)\nnmap <A-k> <Action>(MoveLineUp)\n"),
        "[]"
    );
    let fx = vim.feed("<A-j>");
    assert_eq!(fx, serde_json::json!([]), "{fx}");
    assert_eq!(vim.text(), "two\none\nthree");
    vim.feed("<A-k>");
    assert_eq!(vim.text(), "one\ntwo\nthree");
}

#[test]
fn status_reports_effective_timeout() {
    // Shipped config: base `notimeout`, but the InsertEnter
    // autocmd derives `set timeout` while inserting (#461).
    let vim = Vim::new("hello");
    vim.load_shipped();
    let options = vim.status()["options"].clone();
    assert_eq!(options["timeout"], false);
    assert_eq!(options["timeout_effective"], false);

    vim.feed("i");
    let status = vim.status();
    assert_eq!(status["mode"], "insert");
    assert_eq!(status["options"]["timeout"], false, "base unchanged");
    assert_eq!(
        status["options"]["timeout_effective"], true,
        "InsertEnter autocmd in force"
    );

    vim.feed("<Esc>");
    let options = vim.status()["options"].clone();
    assert_eq!(options["timeout_effective"], false);

    // No autocmds: effective follows the base option.
    let plain = Vim::new("hello");
    plain.load("set timeout\n");
    assert_eq!(plain.status()["options"]["timeout_effective"], true);
}
