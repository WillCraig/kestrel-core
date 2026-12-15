//! Issue #351: `set commentary` / `set surround` / `set mini-ai`
//! gate their plugin gestures in `VimState` dispatch. With the
//! option off (the no-config default, or after `set no<plugin>`)
//! the gestures are inert; with it on they behave as before.
//! Issue #462 completes the set: `set argtextobj` gates `ia`/`aa`
//! the same way (superseding the #182 always-available pin).

use kestrel_vim::state::VimState;

fn with_plugins(text: &str, rc: &str) -> VimState {
    let mut s = VimState::new(text);
    let diags = s.load_ideavimrc(rc);
    assert!(diags.is_empty(), "rc must load clean: {diags:?}");
    s
}

#[test]
fn commentary_gate_off_by_default_and_on_with_set() {
    // No config at all: gcc is inert (was: always commented).
    let mut s = VimState::new("let x = 1;\nlet y = 2;");
    s.feed("gcc");
    assert_eq!(s.text(), "let x = 1;\nlet y = 2;", "gcc inert by default");
    s.feed("gcw");
    assert_eq!(s.text(), "let x = 1;\nlet y = 2;", "gc-motion inert");
    s.feed("Vjgc");
    assert_eq!(s.text(), "let x = 1;\nlet y = 2;", "visual gc inert");
    s.feed("<Esc>");

    // `set commentary` enables gcc/gc/visual-gc.
    let mut s = with_plugins("let x = 1;\nlet y = 2;", "set commentary\n");
    s.feed("gcc");
    assert_eq!(s.text(), "// let x = 1;\nlet y = 2;");
    s.feed("gcc");
    assert_eq!(s.text(), "let x = 1;\nlet y = 2;", "toggles back off");
}

#[test]
fn surround_gate_off_by_default_and_on_with_set() {
    // No config: ys/ds/cs and visual S are inert. Feed stepwise so
    // the cancel point is observable (the following motion key is a
    // plain motion again, proving no operator is left pending).
    let mut s = VimState::new("say hello there friend");
    s.set_cursor(4);
    s.feed("y");
    s.feed("s");
    assert_eq!(s.text(), "say hello there friend", "ys inert by default");
    s.feed("w");
    assert_eq!(s.cursor(), 10, "cancelled operator: w is a plain motion");

    let mut s = VimState::new("say \"hello\" there");
    s.set_cursor(5);
    s.feed("d");
    s.feed("s");
    assert_eq!(s.text(), "say \"hello\" there", "ds inert by default");

    let mut s = VimState::new("say hello there");
    s.set_cursor(4);
    s.feed("vll");
    s.feed("S");
    assert_eq!(s.text(), "say hello there", "visual S inert by default");
    s.feed("<Esc>");

    // `set surround` enables the gestures (incl. the gs aliases).
    let mut s = with_plugins("say hello there friend", "set surround\n");
    s.set_cursor(4);
    s.feed("ysiw\"");
    assert_eq!(s.text(), "say \"hello\" there friend");

    let mut s = with_plugins("say hello there friend", "set surround\n");
    s.set_cursor(4);
    s.feed("gsaiw\"");
    assert_eq!(s.text(), "say \"hello\" there friend", "gsa enabled too");
}

#[test]
fn mini_ai_gate_off_by_default_and_on_with_set() {
    // No config: iq is not a text object.
    let mut s = VimState::new("x = \"hello\" + 'world' end");
    s.set_cursor(6);
    s.feed("diq");
    assert_eq!(s.text(), "x = \"hello\" + 'world' end", "diq inert");

    // `set mini-ai` enables iq (any quote) and ib (any bracket).
    let mut s = with_plugins("x = \"hello\" + 'world' end", "set mini-ai\n");
    s.set_cursor(6);
    s.feed("diq");
    assert_eq!(s.text(), "x = \"\" + 'world' end");

    let mut s = with_plugins("cfg = {key: [1, 2], other: 3}", "set mini-ai\n");
    s.set_cursor(16);
    s.feed("dib");
    assert_eq!(s.text(), "cfg = {key: [], other: 3}", "ib is any bracket");
}

#[test]
fn mini_ai_off_ib_ab_fall_back_to_classic_parens() {
    // Classic Vim: ib/ab select the enclosing parens only.
    let mut s = VimState::new("f(a, [b, c], d)");
    s.set_cursor(6);
    s.feed("dib");
    assert_eq!(s.text(), "f()", "without mini-ai, ib is parens-only");

    // No enclosing parens: ib does nothing (the [] pair is passed by).
    let mut s = VimState::new("cfg = {key: [1, 2], other: 3}");
    s.set_cursor(16);
    s.feed("dib");
    assert_eq!(s.text(), "cfg = {key: [1, 2], other: 3}");

    // Visual form follows the same rule.
    let mut s = VimState::new("f(a, [b, c], d)");
    s.set_cursor(6);
    s.feed("vib");
    assert_eq!(s.visual_selections(), vec![2..14]);
}

#[test]
fn set_no_plugin_at_runtime_disables_gestures() {
    // The shipped config turns all three on; `:set no<plugin>`
    // must actually turn them off (the #351 bug), and back on.
    let mut s = VimState::new("let x = 1;\nlet y = 2;");
    s.load_shipped_ideavimrc();
    s.feed("gcc");
    assert_eq!(s.text(), "// let x = 1;\nlet y = 2;", "on via shipped rc");

    s.feed(":set nocommentary<CR>");
    assert!(!s.options().commentary);
    s.feed("gcc");
    assert_eq!(s.text(), "// let x = 1;\nlet y = 2;", "gcc off at runtime");
    // The trailing `c` of the inert `gcc` is a fresh change
    // operator; cancel it before the ex line.
    s.feed("<Esc>");

    s.feed(":set commentary<CR>");
    s.feed("gcc");
    assert_eq!(s.text(), "let x = 1;\nlet y = 2;", "gcc back on");

    let mut s = VimState::new("say hello there friend");
    s.load_shipped_ideavimrc();
    s.set_cursor(4);
    s.feed(":set nosurround<CR>");
    assert!(!s.options().surround);
    s.feed("y");
    s.feed("s");
    assert_eq!(s.text(), "say hello there friend", "ys off at runtime");
    s.feed("gs");
    assert_eq!(s.text(), "say hello there friend", "gs off at runtime");
    s.feed("<Esc>");

    let mut s = VimState::new("x = \"hello\" end");
    s.load_shipped_ideavimrc();
    s.set_cursor(5);
    // The no-form of `mini-ai` is `nomini-ai` (\"no\" + option name).
    s.feed(":set nomini-ai<CR>");
    assert!(!s.options().mini_ai);
    s.feed("diq");
    assert_eq!(s.text(), "x = \"hello\" end", "diq off at runtime");
}

#[test]
fn argtextobj_gate_off_by_default_and_on_with_set() {
    // #462: the last ungated plugin family. Bare state: operator
    // and visual forms of ia/aa are inert (the pending text object
    // cancels without edits or a stuck operator).
    let mut s = VimState::new("f(a, b, c)");
    s.set_cursor(4);
    s.feed("dia");
    assert_eq!(s.text(), "f(a, b, c)", "dia inert by default");
    s.feed("daa");
    assert_eq!(s.text(), "f(a, b, c)", "daa inert by default");
    s.feed("via");
    assert_eq!(
        s.visual_selections(),
        vec![4..5],
        "via inert by default: selection stays on the cursor char"
    );
    s.feed("<Esc>");

    // `set argtextobj` enables ia/aa in operator and visual forms.
    let mut s = with_plugins("f(a, b, c)", "set argtextobj\n");
    s.set_cursor(4);
    s.feed("dia");
    assert_eq!(s.text(), "f(a, , c)");

    let mut s = with_plugins("f(a, b, c) g", "set argtextobj\n");
    s.set_cursor(4);
    s.feed("via");
    assert_eq!(s.visual_selections(), vec![5..6]);

    // The gate composes with the other plugins: `ysia`/`gcia`
    // resolve their text object through the same gate.
    let mut s = with_plugins("f(a, b, c)", "set surround\n");
    s.set_cursor(4);
    s.feed("ysia\"");
    assert_eq!(s.text(), "f(a, b, c)", "ysia inert without argtextobj");

    // Runtime negation on the shipped config (which sets it on).
    let mut s = VimState::new("f(a, b, c)");
    s.load_shipped_ideavimrc();
    s.set_cursor(4);
    s.feed("dia");
    assert_eq!(s.text(), "f(a, , c)", "on via shipped rc");
    s.feed("u");
    s.feed(":set noargtextobj<CR>");
    assert!(!s.options().argtextobj);
    s.feed("dia");
    assert_eq!(s.text(), "f(a, b, c)", "dia off at runtime");
    s.feed(":set argtextobj<CR>");
    s.feed("dia");
    assert_eq!(s.text(), "f(a, , c)", "dia back on");
}
