//! Easymotion replay tests (issue #460): `set easymotion` is
//! accepted (no E518), `<Plug>(easymotion-s)` / `<Plug>(easymotion-f)`
//! tokenise and resolve through the sneak/find pending machinery,
//! and other `(easymotion-…)` plugs report unsupported.

use kestrel_vim::keymap_vim::{tokenize_rhs, RhsToken};
use kestrel_vim::state::{VimEffect, VimState};

/// The IdeaVim README-shaped config from #460.
fn easymotion(text: &str) -> VimState {
    let mut s = VimState::new(text);
    let diagnostics = s.load_ideavimrc(
        "set easymotion\n\
         let mapleader = \" \"\n\
         map <leader>f <Plug>(easymotion-s)\n\
         map <leader>e <Plug>(easymotion-f)\n",
    );
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    s
}

fn messages(effects: &[VimEffect]) -> Vec<&str> {
    effects
        .iter()
        .filter_map(|e| match e {
            VimEffect::Message(m) => Some(m.as_str()),
            _ => None,
        })
        .collect()
}

#[test]
fn option_accepted_in_all_forms() {
    let mut s = VimState::new("hello");
    assert!(!s.easymotion_enabled());

    let diagnostics = s.load_ideavimrc("set easymotion\n");
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    assert!(s.easymotion_enabled());
    assert!(s.options().easymotion);

    let effects = s.feed(":set noeasymotion<CR>");
    assert!(!s.easymotion_enabled());
    assert!(
        !messages(&effects).iter().any(|m| m.contains("E518")),
        "{effects:?}"
    );
    s.feed(":set easymotion!<CR>");
    assert!(s.easymotion_enabled());
    s.feed(":set easymotion!<CR>");
    assert!(!s.easymotion_enabled());
}

#[test]
fn easymotion_option_alone_does_not_rebind_s() {
    // `set easymotion` must not steal `s`/`S` — that remains
    // `set sneak`'s behaviour (#209).
    let mut s = VimState::new("hello world");
    s.load_ideavimrc("set easymotion\n");
    assert!(!s.sneak_enabled());
    s.feed("sbye<Esc>");
    assert_eq!(s.text(), "byeello world");
}

#[test]
fn parenthesised_plug_tokenises() {
    let toks = tokenize_rhs("<Plug>(easymotion-s)", " ", "\\").unwrap();
    assert_eq!(toks, vec![RhsToken::Plug("(easymotion-s)".into())]);
    let toks = tokenize_rhs("<Plug>(easymotion-f)", " ", "\\").unwrap();
    assert_eq!(toks, vec![RhsToken::Plug("(easymotion-f)".into())]);
    // Bare form unchanged.
    let toks = tokenize_rhs("<Plug>YSurround", " ", "\\").unwrap();
    assert_eq!(toks, vec![RhsToken::Plug("YSurround".into())]);
    // Unterminated / empty parenthesised names are errors.
    let err = tokenize_rhs("<Plug>(easymotion-s", " ", "\\").unwrap_err();
    assert!(err.contains("unterminated"), "{err}");
    assert!(tokenize_rhs("<Plug>()", " ", "\\").is_err());
}

#[test]
fn easymotion_s_is_the_two_char_sneak_jump() {
    let mut s = easymotion("hello world hello");
    // Shipped-config leader is a space.
    s.feed(" flo");
    assert_eq!(s.cursor(), 3);
    // Repeat machinery is shared with sneak: `;` jumps again.
    s.feed(";");
    assert_eq!(s.cursor(), 15);
}

#[test]
fn easymotion_s_honours_count_and_operators() {
    let mut s = easymotion("hello world hello");
    s.feed("2 flo");
    assert_eq!(s.cursor(), 15, "count before the mapping reaches the jump");

    let mut s = easymotion("hello world");
    s.feed("d flo");
    assert_eq!(s.text(), " world");
    assert_eq!(s.cursor(), 0);
}

#[test]
fn easymotion_s_extends_visual_selection() {
    let mut s = easymotion("hello world hello");
    s.feed("v flo");
    assert_eq!(s.visual_selections(), vec![0..4]);
}

#[test]
fn easymotion_f_is_the_one_char_forward_find() {
    let mut s = easymotion("hello world");
    s.feed(" el");
    assert_eq!(s.cursor(), 2, "f lands on the next l");

    let mut s = easymotion("hello world");
    s.feed("d el");
    assert_eq!(s.text(), "lo world", "operator + find is inclusive");
}

#[test]
fn other_easymotion_plugs_report_unsupported() {
    let mut s = VimState::new("hello world");
    let diagnostics = s.load_ideavimrc(
        "set easymotion\nlet mapleader = \" \"\nnmap <leader>w <Plug>(easymotion-w)\n",
    );
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    let effects = s.feed(" w");
    let msgs = messages(&effects);
    assert!(
        msgs.iter()
            .any(|m| m.contains("Unsupported <Plug> mapping: <Plug>(easymotion-w)")),
        "{effects:?}"
    );
    assert_eq!(s.cursor(), 0, "unsupported plug moves nothing");
}

#[test]
fn plug_resolution_is_not_gated_on_the_option() {
    // Mapping the plug is itself the opt-in (like the typed
    // gestures); `set easymotion` is accepted/stored but a config
    // that only maps the plug still jumps.
    let mut s = VimState::new("hello world hello");
    let diagnostics =
        s.load_ideavimrc("let mapleader = \" \"\nmap <leader>f <Plug>(easymotion-s)\n");
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    assert!(!s.easymotion_enabled());
    s.feed(" flo");
    assert_eq!(s.cursor(), 3);
}
