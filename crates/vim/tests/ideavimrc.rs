//! Issue #96 acceptance replay tests: Will's shipped `.ideavimrc`
//! applied to [`VimState`], feeding key sequences and asserting
//! text, cursor, mode, registers and emitted command ids.

use kestrel_editor::Editor;
use kestrel_vim::bridge::VimBridge;
use kestrel_vim::config::VimConfig;
use kestrel_vim::state::{Key, VimEffect, VimState};
use kestrel_vim::Mode;

fn shipped(text: &str) -> VimState {
    let mut state = VimState::new(text);
    let diagnostics = state.load_shipped_ideavimrc();
    assert!(
        diagnostics.is_empty(),
        "shipped ideavimrc must load clean: {diagnostics:?}"
    );
    state
}

fn commands(effects: &[VimEffect]) -> Vec<&str> {
    effects
        .iter()
        .filter_map(|e| match e {
            VimEffect::Command(id) => Some(id.as_str()),
            _ => None,
        })
        .collect()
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

fn line_of(text: &str, offset: usize) -> usize {
    text[..offset.min(text.len())].matches('\n').count()
}

#[test]
fn shipped_options_applied() {
    let s = shipped("hello");
    let o = s.options();
    assert!(o.number && o.relativenumber);
    assert_eq!((o.scrolloff, o.sidescrolloff), (4, 8));
    assert!(!o.wrap, "nowrap");
    assert!(o.incsearch && o.hlsearch && o.ignorecase && o.smartcase);
    assert!(o.showmode && o.showcmd);
    assert!(o.highlightedyank, "shipped config enables yank flash");
    assert_eq!(o.timeoutlen, 500);
    assert!(o.unnamedplus && o.ideaput && o.ideajoin);
    assert_eq!(o.idearefactormode, "select");
    assert!(o.commentary && o.surround && o.mini_ai && o.argtextobj && o.nerdtree);
    assert!(o.which_key);
    assert!(!o.timeout, "which-key block: set notimeout");
    let search = s.search().options();
    assert!(search.ignorecase && search.smartcase && search.hlsearch && search.incsearch);
    assert!(s.registers().unnamedplus(), "clipboard=unnamedplus,ideaput");
    assert!(s.show_mode() && s.show_cmd());
}

#[test]
fn leader_space_is_nop_and_ff_opens_finder() {
    let mut s = shipped("hello world");
    s.feed(" ");
    assert_eq!(s.cursor(), 0, "the leader itself never moves the cursor");
    assert_eq!(s.pending_mapping(), &[Key::Char(' ')][..]);
    let fx = s.feed("ff");
    assert_eq!(commands(&fx), vec!["finder.show"]);
}

#[test]
fn ctrl_s_saves_all_in_every_mode_and_keeps_mode() {
    let mut s = shipped("hello");
    let fx = s.feed("<C-s>");
    assert_eq!(commands(&fx), vec!["editor.saveAll"]);
    assert_eq!(s.mode(), Mode::Normal);

    let mut s = shipped("hello");
    s.feed("i");
    let fx = s.feed("<C-s>");
    assert_eq!(commands(&fx), vec!["editor.saveAll"]);
    assert_eq!(s.mode(), Mode::Insert, "SaveAll retains Insert mode");

    let mut s = shipped("hello");
    s.feed("v");
    let fx = s.feed("<C-s>");
    assert_eq!(commands(&fx), vec!["editor.saveAll"]);
    assert_eq!(s.mode(), Mode::Visual);
}

#[test]
fn esc_clears_highlight_in_normal_only() {
    let mut s = shipped("one two one");
    s.feed("/one<CR>");
    assert!(s.search().highlight_active());
    let fx = s.feed("<Esc>");
    assert!(!s.search().highlight_active());
    assert_eq!(commands(&fx), vec!["vim.clearSearchHighlight"]);
    assert_eq!(s.search().pattern(), "one", "pattern kept, highlight gone");

    let fx = s.feed(" ur");
    assert_eq!(commands(&fx), vec!["vim.clearSearchHighlight"]);

    // Insert-mode Esc keeps plain Vim behaviour.
    let mut s = shipped("ab");
    s.feed("ix<Esc>");
    assert_eq!(s.text(), "xab");
    assert_eq!(s.mode(), Mode::Normal);
}

#[test]
fn jj_escapes_insert_within_timeoutlen() {
    let mut s = shipped("ab");
    s.feed("i");
    s.feed_at("j", 0);
    assert_eq!(s.text(), "ab", "first j is buffered, not inserted yet");
    assert_eq!(s.mode(), Mode::Insert);
    s.feed_at("j", 200);
    assert_eq!(s.text(), "ab");
    assert_eq!(s.mode(), Mode::Normal);
}

#[test]
fn single_j_in_insert_inserts_literally() {
    let mut s = shipped("ab");
    s.feed("i");
    s.feed_at("j", 0);
    s.feed_at("x", 100);
    assert_eq!(s.text(), "jxab");
    assert_eq!(s.mode(), Mode::Insert);
    s.feed("<Esc>");

    // And after the timeout the buffered j lands as text.
    let mut s = shipped("ab");
    s.feed("i");
    s.feed_at("j", 0);
    s.poll_at(501);
    assert_eq!(s.text(), "jab");
    assert_eq!(s.mode(), Mode::Insert);
    s.feed_at("j", 600);
    s.poll_at(1200);
    assert_eq!(s.text(), "jjab");
}

#[test]
fn normal_leader_prefix_waits_with_notimeout() {
    // Will's which-key autocmds: no timeout in Normal/Visual.
    let mut s = shipped("hello");
    s.feed_at(" ", 0);
    s.poll_at(60_000);
    assert_eq!(s.pending_mapping(), &[Key::Char(' ')][..]);
    let fx = s.feed_at("ff", 60_100);
    assert_eq!(commands(&fx), vec!["finder.show"]);
}

#[test]
fn timeout_expires_pending_mapping_when_enabled() {
    let mut s = VimState::new("hello");
    let diags = s.load_ideavimrc(
        "set timeout\nset timeoutlen=500\nlet mapleader = \" \"\nnnoremap <Space> <Nop>\nnnoremap <leader>ff :nohlsearch<CR>\n",
    );
    assert!(diags.is_empty());
    s.feed_at(" ", 0);
    s.feed_at("f", 100);
    assert!(!s.pending_mapping().is_empty(), "waiting for the second f");
    s.poll_at(1000);
    assert!(
        s.pending_mapping().is_empty(),
        "exact mapping fired on expiry"
    );
}

#[test]
fn count_j_k_and_display_line_motion() {
    // nowrap (shipped): gj behaves like j; counts are real lines.
    let text = "l1\nl2\nl3\nl4\nl5\nl6";
    let mut s = shipped(text);
    s.feed("j");
    assert_eq!(line_of(s.text(), s.cursor()), 1);
    s.feed("2j");
    assert_eq!(line_of(s.text(), s.cursor()), 3);
    s.feed("k");
    assert_eq!(line_of(s.text(), s.cursor()), 2);

    // Wrapped: no count moves by display line, a count by real lines.
    let mut s = VimState::new("abcdefghij\nsecond line here\nthird");
    let diags = s.load_ideavimrc(
        "set wrap\nnnoremap <expr> j v:count == 0 ? 'gj' : 'j'\nnnoremap <expr> k v:count == 0 ? 'gk' : 'k'\n",
    );
    assert!(diags.is_empty());
    s.set_wrap_width(5);
    s.feed("j");
    assert_eq!(s.cursor(), 5, "second display segment of the first line");
    s.feed("j");
    // Two 5-wide segments fill the line, so gj wraps to the next line.
    assert_eq!(s.cursor(), 11);
    s.feed("2j");
    assert_eq!(line_of(s.text(), s.cursor()), 2, "count = real lines");
    // Direct gj/gk built-ins:
    let mut s2 = VimState::new("abcdefghij\nsecond");
    s2.load_ideavimrc("set wrap\n");
    s2.set_wrap_width(5);
    s2.feed("gj");
    assert_eq!(s2.cursor(), 5);
    s2.feed("gk");
    assert_eq!(s2.cursor(), 0);
}

#[test]
fn lazyvim_n_and_n_after_reverse_search() {
    let text = "one two one two one";
    let mut s = shipped(text);
    s.feed("?two<CR>");
    assert_eq!(s.cursor(), 12);
    s.feed("n");
    assert_eq!(s.cursor(), 4, "n always goes forward after ? (wraps)");
    s.feed("N");
    assert_eq!(s.cursor(), 12, "N always goes backward");
    assert_eq!(s.mode(), Mode::Normal, "nzv must not leave Visual mode");

    let mut s = shipped(text);
    s.feed("/two<CR>");
    assert_eq!(s.cursor(), 4);
    s.feed("n");
    assert_eq!(s.cursor(), 12);
    s.feed("n");
    assert_eq!(s.cursor(), 4, "forward search wraps to the first match");

    // Visual n/N are plain (no zv).
    let mut s = shipped(text);
    s.feed("/two<CR>");
    s.feed("v");
    s.feed("n");
    assert_eq!(s.cursor(), 12);
}

#[test]
fn shipped_visual_and_operator_search_gaps_849() {
    // search-dn-001: `d` sits behind the shipped `ds` mapping prefix
    // and flushes into operator-pending when `n` arrives; `n` must
    // then resolve `onoremap n` (v:searchforward is false after `?`,
    // so it becomes `dN`, forward) rather than running built-in `dn`
    // backward and deleting the previous match.
    let mut s = shipped("start Foo middle foo FOO end foo");
    s.set_cursor(29);
    s.feed("?foo<CR>");
    assert_eq!(s.cursor(), 21);
    s.feed("dn");
    assert_eq!(s.text(), "start Foo middle foo foo");
    assert_eq!(s.cursor(), 21);

    // search-vis-q-001 / search-vis-n-001: `?` starts a backward
    // search in Visual mode, keeping the anchor at offset 29 and
    // landing the cursor on the previous match start 21; LazyVim's
    // visual `n` then goes forward (xnoremap n -> N after `?`) to
    // match start 29.
    let mut s = shipped("start Foo middle foo FOO end foo");
    s.set_cursor(29);
    s.feed("v?foo<CR>");
    assert_eq!(s.mode(), Mode::Visual);
    assert_eq!(s.cursor(), 21);
    assert_eq!(s.visual_selections(), vec![21..30]);
    s.feed("n");
    assert_eq!(s.mode(), Mode::Visual);
    assert_eq!(s.cursor(), 29);
    assert_eq!(s.visual_selections(), vec![29..30]);

    // vis-vip-001: visual `ip` keeps the starting cursor as its
    // anchor and puts the linewise head at column 0 of the last
    // paragraph line.
    let mut s = shipped("first para line\nsecond line\n\nnext para here\nmore text");
    s.set_cursor(2);
    s.feed("vip");
    assert_eq!(s.mode(), Mode::VisualLine);
    assert_eq!(s.cursor(), 16);
    assert_eq!(s.visual_selections().len(), 1);
}

#[test]
fn visual_paragraph_from_later_line_anchors_at_object_start() {
    // nvim 0.12.6 probed: `vip`/`vap` from a middle or last line of a
    // paragraph keep the whole paragraph selected, anchoring at the
    // object's first line start (not at the starting line, which
    // would collapse the linewise selection to the tail). From the
    // first line the starting cursor stays the anchor (vis-vip-001).
    let mut s = shipped("one\ntwo\nthree");
    s.set_cursor(5); // line 1, column 1
    s.feed("vip");
    assert_eq!(s.mode(), Mode::VisualLine);
    assert_eq!(s.cursor(), 8, "head on column 0 of the last line");
    assert_eq!(s.visual_selections(), vec![0..13]);

    let mut s = shipped("aa\nbb\n\ncc\ndd");
    s.set_cursor(4); // last line of the first paragraph
    s.feed("vap");
    assert_eq!(s.mode(), Mode::VisualLine);
    assert_eq!(s.cursor(), 3);
    assert_eq!(s.visual_selections(), vec![0..5]);

    // Single-line paragraph from a nonzero column keeps the head at
    // the line start and still selects the whole line.
    let mut s = shipped("only line");
    s.set_cursor(3);
    s.feed("vip");
    assert_eq!(s.mode(), Mode::VisualLine);
    assert_eq!(s.cursor(), 0);
    assert_eq!(s.visual_selections(), vec![0..9]);
}

#[test]
fn visual_indent_reselects() {
    let mut s = shipped("a\nb");
    s.set_shiftwidth(4);
    s.feed("Vj");
    s.feed(">");
    assert_eq!(s.text(), "    a\n    b");
    assert_eq!(s.mode(), Mode::VisualLine, "gv reselects after indent");
    assert_eq!(s.visual_selections().len(), 1);
    s.feed("<");
    s.feed("<");
    // The second `<` above: after reselect, <gv again.
    assert_eq!(s.text(), "a\nb");
    assert_eq!(s.mode(), Mode::VisualLine);
}

#[test]
fn ctrl_window_and_tab_keys() {
    let mut s = shipped("hello");
    assert_eq!(commands(&s.feed("<C-h>")), vec!["window.focusLeft"]);
    assert_eq!(commands(&s.feed("<C-j>")), vec!["window.focusDown"]);
    assert_eq!(commands(&s.feed("<C-k>")), vec!["window.focusUp"]);
    assert_eq!(commands(&s.feed("<C-l>")), vec!["window.focusRight"]);
    assert_eq!(commands(&s.feed(" wh")), vec!["window.focusLeft"]);
    assert_eq!(commands(&s.feed(" wd")), vec!["window.close"]);
    assert_eq!(commands(&s.feed("<C-w>c")), vec!["window.close"]);
    assert_eq!(commands(&s.feed("H")), vec!["buffer.previousTab"]);
    assert_eq!(commands(&s.feed("L")), vec!["buffer.nextTab"]);
    assert_eq!(commands(&s.feed("[b")), vec!["buffer.previousTab"]);
    assert_eq!(commands(&s.feed("]b")), vec!["buffer.nextTab"]);
    assert_eq!(commands(&s.feed("gt")), vec!["buffer.nextTab"]);
    assert_eq!(commands(&s.feed("gT")), vec!["buffer.previousTab"]);
    assert_eq!(commands(&s.feed(" bb")), vec!["buffer.alternate"]);
    assert_eq!(commands(&s.feed(" `")), vec!["buffer.alternate"]);
    // `<leader>bd`/`:bd` now emit the typed BufferDelete effect
    // (#532); see `bd_with_count_name_and_force_surface_the_target`.
}

/// Collects the target carried by each `BufferDelete` effect, in
/// order (#532): `(range, name, force)`.
fn buffer_deletes(
    effects: &[VimEffect],
) -> Vec<(Option<kestrel_vim::ex::AddressRange>, Option<String>, bool)> {
    effects
        .iter()
        .filter_map(|e| match e {
            VimEffect::BufferDelete { range, name, force } => {
                Some((range.clone(), name.clone(), *force))
            }
            _ => None,
        })
        .collect()
}

#[test]
fn bd_with_count_name_and_force_surface_the_target() {
    // #532 probes (shipped ideavimrc loaded): `:2bdelete` used to
    // error E492 and `:bd foo.txt` used to close the *current*
    // buffer while discarding `foo.txt`. Both now surface the
    // typed target for the shell; plain `:bd` targets current.
    let mut s = shipped("hello");
    assert_eq!(
        buffer_deletes(&s.feed(":bd<CR>")),
        vec![(None, None, false)]
    );
    assert_eq!(
        buffer_deletes(&s.feed(":bdelete<CR>")),
        vec![(None, None, false)]
    );
    // The shipped `<leader>bd`/`<leader>bD` mappings expand to
    // `:bdelete<CR>` and surface the same current-buffer target.
    assert_eq!(buffer_deletes(&s.feed(" bd")), vec![(None, None, false)]);
    assert_eq!(buffer_deletes(&s.feed(" bD")), vec![(None, None, false)]);

    // Count: buffer number 2 from the leading address, no E492.
    let deletes = buffer_deletes(&s.feed(":2bdelete<CR>"));
    assert_eq!(
        deletes.len(),
        1,
        "expected one BufferDelete, got {deletes:?}"
    );
    let (range, name, force) = &deletes[0];
    assert_eq!(name, &None);
    assert!(!force);
    let range = range.as_ref().expect("count range");
    assert_eq!(range.start, range.end);
    assert!(matches!(
        range.start.base,
        kestrel_vim::ex::LineBase::Absolute(2)
    ));

    // Name: `:bd foo.txt` targets foo.txt, not the current buffer.
    assert_eq!(
        buffer_deletes(&s.feed(":bd foo.txt<CR>")),
        vec![(None, Some("foo.txt".to_string()), false)]
    );
    // Force, with and without a name/count alongside.
    assert_eq!(
        buffer_deletes(&s.feed(":bd! foo.txt<CR>")),
        vec![(None, Some("foo.txt".to_string()), true)]
    );
    let deletes = buffer_deletes(&s.feed(":2bd!<CR>"));
    assert_eq!(deletes.len(), 1);
    assert!(deletes[0].2, "force carried");
    assert!(deletes[0].0.is_some(), "count carried alongside force");

    // None of the above produced an error message (no E492).
    assert!(
        messages(&s.feed(":2bd<CR>"))
            .iter()
            .all(|m| !m.starts_with("E492")),
        "no E492 for :2bd"
    );
}

#[test]
fn page_scroll_keys_stay_vim() {
    let text: Vec<String> = (0..30).map(|i| format!("line{i}")).collect();
    let mut s = shipped(&text.join("\n"));
    s.feed("<C-d>");
    assert_eq!(line_of(s.text(), s.cursor()), 5, "half page down");
    s.feed("<C-u>");
    assert_eq!(line_of(s.text(), s.cursor()), 0);
    s.feed("<C-f>");
    assert_eq!(line_of(s.text(), s.cursor()), 10, "full page down");
    s.feed("<C-b>");
    assert_eq!(line_of(s.text(), s.cursor()), 0);
}

#[test]
fn commentary_gcc_gc_motion_visual_and_counts() {
    let mut s = shipped("let x = 1;\nlet y = 2;\nlet z = 3;");
    s.set_filename("main.rs");
    s.feed("gcc");
    assert_eq!(s.text(), "// let x = 1;\nlet y = 2;\nlet z = 3;");
    s.feed("gcc");
    assert_eq!(
        s.text(),
        "let x = 1;\nlet y = 2;\nlet z = 3;",
        "toggles back"
    );

    let mut s = shipped("let x = 1;\nlet y = 2;\nlet z = 3;");
    s.set_filename("main.rs");
    s.feed("2gcc");
    assert_eq!(s.text(), "// let x = 1;\n// let y = 2;\nlet z = 3;");

    let mut s = shipped("let x = 1;\nlet y = 2;");
    s.set_filename("main.rs");
    s.feed("gcw");
    assert_eq!(
        s.text(),
        "// let x = 1;\nlet y = 2;",
        "gc-motion comments the line"
    );

    let mut s = shipped("one\ntwo\n\nthree four");
    s.set_filename("main.rs");
    s.feed("gcip");
    assert_eq!(s.text(), "// one\n// two\n\nthree four");

    let mut s = shipped("alpha\nbeta\ngamma");
    s.set_filename("main.rs");
    s.feed("Vjgc");
    assert_eq!(s.text(), "// alpha\n// beta\ngamma", "Visual gc");

    // Python comment syntax.
    let mut s = shipped("x = 1");
    s.set_filename("script.py");
    s.feed("gcc");
    assert_eq!(s.text(), "# x = 1");

    // Dot-repeat comments the next line too.
    let mut s = shipped("one\ntwo\nthree");
    s.set_filename("main.rs");
    s.feed("gcc");
    s.feed("j.");
    assert_eq!(s.text(), "// one\n// two\nthree");
}

#[test]
fn surround_ys_cs_ds_visual_and_aliases() {
    let mut s = shipped("hello world");
    s.feed("ysiw\"");
    assert_eq!(s.text(), "\"hello\" world");

    let mut s = shipped("hello world");
    s.feed("ysiw(");
    assert_eq!(s.text(), "( hello ) world", "opening bracket pads");

    let mut s = shipped("hello world");
    s.feed("ysiw)");
    assert_eq!(s.text(), "(hello) world", "closing bracket does not pad");

    let mut s = shipped("hello");
    s.feed("yss\"");
    assert_eq!(s.text(), "\"hello\"");

    let mut s = shipped("\"hi\" ok");
    s.feed("cs\"'");
    assert_eq!(s.text(), "'hi' ok");

    let mut s = shipped("(hi) there");
    s.feed("ds)");
    assert_eq!(s.text(), "hi there");

    let mut s = shipped("( hi ) there");
    s.feed("ds(");
    assert_eq!(s.text(), "hi there", "ds( also drops the padding");

    let mut s = shipped("hello world");
    s.feed("viwS\"");
    assert_eq!(s.text(), "\"hello\" world", "Visual S");

    // mini.surround aliases, originals keep working.
    let mut s = shipped("hello world");
    s.feed("gsaiw\"");
    assert_eq!(s.text(), "\"hello\" world");
    let mut s = shipped("\"hi\" ok");
    s.feed("gsd\"");
    assert_eq!(s.text(), "hi ok");
    let mut s = shipped("\"hi\" ok");
    s.feed("gsr\"'");
    assert_eq!(s.text(), "'hi' ok");

    // Tags.
    let mut s = shipped("hello world");
    s.feed("ysiw");
    s.feed("tspan>");
    assert_eq!(s.text(), "<span>hello</span> world");

    let mut s = shipped("<div>hi</div> ok");
    s.set_cursor(6);
    s.feed("cstspan>");
    assert_eq!(s.text(), "<span>hi</span> ok");

    let mut s = shipped("<div>hi</div> ok");
    s.set_cursor(6);
    s.feed("dst");
    assert_eq!(s.text(), "hi ok");
}

#[test]
fn surround_tag_single_feed_and_attributes() {
    // Issue #630: the whole tag gesture in ONE feed must behave
    // exactly like the same keys split across feeds (`ysiw` then
    // `tspan>`), and the tag input may carry attributes. (The
    // marker is the `t` after the motion: `ysiw` + `t` + tag + `>`.)
    let mut s = shipped("hello world");
    let effects = s.feed(concat!("ysiw", "t", "span>"));
    assert!(messages(&effects).is_empty(), "{effects:?}");
    assert_eq!(s.text(), "<span>hello</span> world");
    assert_eq!(s.mode(), Mode::Normal);

    let mut s = shipped("hello world");
    let effects = s.feed(concat!("ysiw", "t", "span class=\"x\">"));
    assert!(messages(&effects).is_empty(), "{effects:?}");
    assert_eq!(s.text(), "<span class=\"x\">hello</span> world");
    assert_eq!(s.mode(), Mode::Normal);

    // The `gsa` alias in a single feed, attributes included.
    let mut s = shipped("hello world");
    s.feed(concat!("gsaiw", "t", "span class=\"x\">"));
    assert_eq!(s.text(), "<span class=\"x\">hello</span> world");

    // Split feeds with attributes reach the same text.
    let mut s = shipped("hello world");
    s.feed("ysiw");
    s.feed("tspan class=\"x\">");
    assert_eq!(s.text(), "<span class=\"x\">hello</span> world");

    // `cs` to an attributed tag, and from a tag to one, single feed.
    let mut s = shipped("\"hi\" ok");
    s.set_cursor(1);
    let effects = s.feed(concat!("cs\"t", "span class=\"x\">"));
    assert!(messages(&effects).is_empty(), "{effects:?}");
    assert_eq!(s.text(), "<span class=\"x\">hi</span> ok");

    let mut s = shipped("<div>hi</div> ok");
    s.set_cursor(6);
    s.feed(concat!("cst", "span class=\"x\">"));
    assert_eq!(s.text(), "<span class=\"x\">hi</span> ok");

    // Visual `S{t}` in a single feed, attributes included.
    let mut s = shipped("hello world");
    let effects = s.feed(concat!("viwSt", "span id=\"y\">"));
    assert!(messages(&effects).is_empty(), "{effects:?}");
    assert_eq!(s.text(), "<span id=\"y\">hello</span> world");
    assert_eq!(s.mode(), Mode::Normal);
}

#[test]
fn surround_bbra_alias_replay() {
    // Issue #458: b/B/r/a alias ), }, ], > (documented
    // vim-surround targets/replacements) through the shipped
    // config's ys/ds/cs/S gestures.
    let mut s = shipped("hello world");
    s.feed("ysiwb");
    assert_eq!(s.text(), "(hello) world");
    let mut s = shipped("hello world");
    s.feed("yssB");
    assert_eq!(s.text(), "{hello world}");
    let mut s = shipped("hello world");
    s.feed("viwSr");
    assert_eq!(s.text(), "[hello] world");
    let mut s = shipped("(hi) ok");
    s.feed("dsb");
    assert_eq!(s.text(), "hi ok");
    let mut s = shipped("{hi} ok");
    s.feed("dsB");
    assert_eq!(s.text(), "hi ok");
    let mut s = shipped("\"hi\" ok");
    s.feed("cs\"a");
    assert_eq!(s.text(), "<hi> ok");
}

#[test]
fn surround_plugin_without_mappings_fallback() {
    // `set surround` alone (no ys/cs/ds mappings): the built-in
    // operator+S handling still provides the gestures.
    let mut s = VimState::new("hello world");
    s.load_ideavimrc("set surround\n");
    s.feed("ysiw\"");
    assert_eq!(s.text(), "\"hello\" world");
    let mut s = VimState::new("hello world");
    s.load_ideavimrc("set surround\n");
    s.feed("viwS\"");
    assert_eq!(s.text(), "\"hello\" world");
    // Issue #630: tag targets on the fallback path too, in one feed.
    let mut s = VimState::new("hello world");
    s.load_ideavimrc("set surround\n");
    s.feed(concat!("ysiw", "t", "span class=\"x\">"));
    assert_eq!(s.text(), "<span class=\"x\">hello</span> world");
    assert_eq!(s.mode(), Mode::Normal);
}

#[test]
fn mini_ai_and_arg_text_objects() {
    let mut s = shipped("say \"hi there\" ok");
    s.set_cursor(6);
    s.feed("ciqbye<Esc>");
    assert_eq!(s.text(), "say \"bye\" ok");

    let mut s = shipped("say 'hi there' ok");
    s.set_cursor(6);
    s.feed("diq");
    assert_eq!(s.text(), "say '' ok", "iq is any quote");

    let mut s = shipped("f[a, b] g");
    s.set_cursor(4);
    s.feed("dab");
    assert_eq!(s.text(), "f g", "ab is any bracket");

    let mut s = shipped("f(a, b, c)");
    s.set_cursor(4);
    s.feed("viq");
    // iq with no quotes on the line: no selection change; use ib.
    let mut s = shipped("f(a, b, c)");
    s.set_cursor(4);
    s.feed("vib");
    assert_eq!(s.visual_selections(), vec![2..9]);

    let mut s = shipped("f(a, b, c) g");
    s.set_cursor(4);
    s.feed("ciaX<Esc>");
    assert_eq!(s.text(), "f(a, X, c) g");

    let mut s = shipped("f(a, b, c) g");
    s.set_cursor(4);
    s.feed("daa");
    assert_eq!(s.text(), "f(a, c) g", "aa includes the trailing comma");
}

#[test]
fn argument_text_object_gated_on_argtextobj_option() {
    // #462: `ia`/`aa` are gated on `set argtextobj` like the other
    // bundled IdeaVim plugins (#351) — inert without the option
    // (this supersedes the #182 always-available pin).
    let mut s = VimState::new("f(a, b)");
    s.set_cursor(3);
    s.feed("dia");
    assert_eq!(s.text(), "f(a, b)", "ia inert by default");

    let mut s = VimState::new("f(a, b)");
    s.load_ideavimrc("set argtextobj\n");
    s.set_cursor(3);
    s.feed("dia");
    assert_eq!(s.text(), "f(, b)", "ia live with set argtextobj");
}

#[test]
fn leader_action_table_replay() {
    // (keys, expected command id) for every mapped row of the
    // issue table that is reachable without a stub.
    let cases: &[(&str, &str)] = &[
        (" ff", "finder.show"),
        ("  ", "finder.show"), // <leader><Space>
        (" ,", "buffer.switcher"),
        (" fb", "buffer.switcher"),
        (" bj", "buffer.switcher"),
        (" fr", "buffer.recent"),
        (" fn", "buffer.newScratch"),
        (" e", "explorer.toggle"),
        (" fe", "explorer.toggle"),
        (" fP", "explorer.revealCurrent"),
        (" ft", "workbench.toggleTerminal"),
        (" bo", "buffer.closeOthers"),
        (" bp", "buffer.togglePin"),
        (" bP", "buffer.closeUnpinned"),
        (" bl", "buffer.closeToLeft"),
        (" br", "buffer.closeToRight"),
        (" /", "search.project"),
        (" sg", "search.project"),
        (" sb", "editor.find"),
        (" sr", "search.replaceProject"),
        (" ss", "symbol.documentSymbols"),
        (" sS", "symbol.workspaceSymbols"),
        (" sC", "workbench.showCommands"),
        (" sc", "vim.commandHistory"),
        (" :", "vim.commandHistory"),
        (" s/", "vim.searchHistory"),
        (" s\"", "vim.showRegisters"),
        (" sj", "vim.showJumps"),
        (" sm", "vim.showMarks"),
        (" sk", "vim.listMappings"),
        (" ?", "vim.listLeaderMappings"),
        ("gd", "lsp.gotoDefinition"),
        ("gD", "lsp.gotoDefinition"),
        ("gI", "lsp.gotoImplementation"),
        ("gy", "lsp.gotoTypeDefinition"),
        ("gr", "lsp.references"),
        ("K", "lsp.hover"),
        ("gK", "lsp.signatureHelp"),
        (" ca", "lsp.codeActions"),
        (" cr", "lsp.rename"),
        (" cf", "lsp.format"),
        (" co", "lsp.organizeImports"),
        (" cs", "outline.toggle"),
        (" cd", "diagnostics.showDetail"),
        ("]d", "diagnostics.next"),
        ("[d", "diagnostics.previous"),
        (" xx", "diagnostics.togglePanel"),
        (" sd", "diagnostics.togglePanel"),
        (" xq", "search.toggleResults"),
        (" -", "window.splitBelow"),
        (" |", "window.splitRight"), // <leader><Bar>
        (" ws", "window.splitBelow"),
        (" wv", "window.splitRight"),
        (" wm", "window.toggleMaximize"),
        (" gg", "git.togglePanel"),
        (" gs", "git.commitPanel"),
        (" gl", "git.log"),
        (" gf", "git.fileHistory"),
        (" gd", "git.diffFile"),
        (" ghd", "git.diffFile"),
        ("]h", "git.nextHunk"),
        ("[h", "git.previousHunk"),
        (" rr", "task.run"),
        (" rc", "task.runContext"),
        (" rs", "task.choose"),
        (" dd", "task.run"),
        (" dS", "task.choose"),
        (" dt", "task.cancel"),
        (" du", "task.toggleOutput"),
        (" uz", "workbench.toggleZen"),
        (" uZ", "window.toggleMaximize"),
    ];
    for (keys, expected) in cases {
        let mut s = shipped("fn main() { let x = 1; }");
        let fx = s.feed(keys);
        assert_eq!(
            commands(&fx),
            vec![*expected],
            "keys {keys:?} should emit {expected}, got effects {fx:?}"
        );
    }
    // Visual variants of the dual-mode mappings.
    for (keys, expected) in [
        (" sr", "search.replaceProject"),
        (" ca", "lsp.codeActions"),
        (" cf", "lsp.format"),
    ] {
        let mut s = shipped("fn main() { let x = 1; }");
        s.feed("v");
        let fx = s.feed(keys);
        assert_eq!(commands(&fx), vec![expected], "visual keys {keys:?}");
    }
}

#[test]
fn stub_actions_show_not_available_yet() {
    let cases: &[(&str, &str)] = &[
        (" gb", "Toggle Blame"),
        (" dc", "Resume Debugger"),
        (" db", "Toggle Breakpoint"),
        (" dB", "Edit Breakpoint"),
        (" dC", "Run to Cursor"),
        (" di", "Step Into"),
        (" do", "Step Out"),
        (" dO", "Step Over"),
        (" dP", "Pause Debugger"),
        (" de", "Evaluate Expression"),
        (" aa", "Copilot Chat"),
        (" aq", "Copilot Inline Chat"),
        (" as", "Copilot Status"),
        (" aS", "Copilot Settings"),
    ];
    for (keys, fragment) in cases {
        let mut s = shipped("hello");
        let fx = s.feed(keys);
        assert!(
            commands(&fx).is_empty(),
            "stub {keys:?} must not emit a command"
        );
        assert!(
            messages(&fx)
                .iter()
                .any(|m| m.contains("Not available yet:") && m.contains(fragment)),
            "stub {keys:?} should say Not available yet ({fragment}), got {fx:?}"
        );
    }
}

#[test]
fn inline_completion_mappings_in_insert() {
    let cases: &[(&str, &str)] = &[
        ("<C-g>a", "completion.accept"),
        ("<C-g>w", "completion.acceptWord"),
        ("<C-g>l", "completion.acceptLine"),
        ("<C-g>s", "completion.trigger"),
        ("<C-g>n", "completion.next"),
        ("<C-g>p", "completion.previous"),
    ];
    for (keys, expected) in cases {
        let mut s = shipped("hello");
        s.feed("i");
        let fx = s.feed(keys);
        assert_eq!(commands(&fx), vec![*expected], "keys {keys:?}");
        assert_eq!(s.mode(), Mode::Insert);
        assert_eq!(s.text(), "hello", "completion keys insert nothing");
    }
}

#[test]
fn display_toggles_via_leader_and_ex() {
    let mut s = shipped("one\ntwo");
    assert!(s.options().number && s.options().relativenumber && !s.options().wrap);
    let fx = s.feed(" ul");
    assert_eq!(commands(&fx), vec!["editor.toggleLineNumbers"]);
    assert!(!s.options().number);
    let fx = s.feed(" uL");
    assert_eq!(commands(&fx), vec!["editor.toggleRelativeLineNumbers"]);
    assert!(!s.options().relativenumber);
    let fx = s.feed(" uw");
    assert_eq!(commands(&fx), vec!["editor.toggleWrap"]);
    assert!(s.options().wrap);
    // Typed :set toggles behave the same.
    let fx = s.feed(":set number!<CR>");
    assert_eq!(commands(&fx), vec!["editor.toggleLineNumbers"]);
    assert!(s.options().number);
}

#[test]
fn set_query_and_bare_listing() {
    // Issue #353: `:set opt?` queries and bare `:set` lists values;
    // neither is an error, and querying changes nothing.
    let mut s = shipped("one\ntwo");
    assert!(s.options().number && !s.options().wrap);

    let fx = s.feed(":set number?<CR>");
    assert_eq!(messages(&fx), vec!["number"]);
    assert!(s.options().number, "query leaves the option alone");

    let fx = s.feed(":set wrap?<CR>");
    assert_eq!(messages(&fx), vec!["nowrap"]);

    let fx = s.feed(":set scrolloff?<CR>");
    assert_eq!(messages(&fx), vec!["scrolloff=4"]);

    let fx = s.feed(":set clipboard?<CR>");
    assert_eq!(messages(&fx), vec!["clipboard=unnamedplus,ideaput"]);

    // Unknown query targets still error, without the `?`.
    let fx = s.feed(":set frobnicate?<CR>");
    assert_eq!(messages(&fx), vec!["E518: Unknown option: frobnicate"]);

    // Bare `:set` lists current values instead of E492.
    let fx = s.feed(":set<CR>");
    let listed = messages(&fx);
    assert_eq!(listed.len(), 1, "one listing message, got {fx:?}");
    assert!(!listed[0].contains("E492"), "bare :set must not E492");
    for line in ["number", "nowrap", "scrolloff=4", "timeoutlen=500"] {
        assert!(listed[0].lines().any(|l| l == line), "listing has {line:?}");
    }

    // Toggles keep working after queries.
    let fx = s.feed(":set number!<CR>");
    assert_eq!(commands(&fx), vec!["editor.toggleLineNumbers"]);
    assert!(!s.options().number);
    let fx = s.feed(":set number?<CR>");
    assert_eq!(messages(&fx), vec!["nonumber"]);
}

#[test]
fn ex_buffer_window_tab_navigation() {
    // Issue #739: the ex forms emit the same shell commands as
    // `gt`/`gT`/`<C-w>` sequences instead of E492.
    let mut s = shipped("one\ntwo");
    for (keys, id) in [
        (":bnext<CR>", "buffer.nextTab"),
        (":bn<CR>", "buffer.nextTab"),
        (":bprevious<CR>", "buffer.previousTab"),
        (":bfirst<CR>", "buffer.firstTab"),
        (":blast<CR>", "buffer.lastTab"),
        (":split<CR>", "window.splitBelow"),
        (":vsplit<CR>", "window.splitRight"),
        (":close<CR>", "window.close"),
        (":only<CR>", "window.closeOthers"),
        (":tabnext<CR>", "buffer.nextTab"),
        (":tabprevious<CR>", "buffer.previousTab"),
        (":tabfirst<CR>", "buffer.firstTab"),
        (":tablast<CR>", "buffer.lastTab"),
    ] {
        let fx = s.feed(keys);
        assert_eq!(commands(&fx), vec![id], "{keys}");
        assert!(messages(&fx).is_empty(), "{keys}: {:?}", messages(&fx));
    }

    // `:buffer N` carries its target verbatim, like `:bd` (#532):
    // a leading address is the buffer-number range…
    let fx = s.feed(":2buffer<CR>");
    assert_eq!(fx.len(), 1, "{fx:?}");
    match &fx[0] {
        VimEffect::BufferSwitch { range, name, force } => {
            assert!(range.is_some());
            assert_eq!(name.as_deref(), None);
            assert!(!force);
        }
        other => panic!("expected BufferSwitch, got {other:?}"),
    }
    // …while a trailing argument is the buffer name.
    let fx = s.feed(":buffer 2<CR>");
    match &fx[0] {
        VimEffect::BufferSwitch { name, .. } => {
            assert_eq!(name.as_deref(), Some("2"));
        }
        other => panic!("expected BufferSwitch, got {other:?}"),
    }
    let fx = s.feed(":b foo.txt<CR>");
    match &fx[0] {
        VimEffect::BufferSwitch { name, .. } => {
            assert_eq!(name.as_deref(), Some("foo.txt"));
        }
        other => panic!("expected BufferSwitch, got {other:?}"),
    }

    // `<C-w>T` speaks up like the other unavailable subcommands
    // instead of being silently consumed.
    let fx = s.feed("<C-w>T");
    assert_eq!(
        messages(&fx),
        vec!["Not available yet: Move Split to New Tab"]
    );
}

#[test]
fn ex_undo_redo_and_empty_messages() {
    // Issue #737: `:undo`/`:redo` run the snapshot stacks (with
    // the `:und`/`:red` abbreviations); at the ends Vim reports
    // a message instead of the old E492/silent no-op.
    let mut s = shipped("abc");
    let fx = s.feed(":undo<CR>");
    assert_eq!(messages(&fx), vec!["Already at oldest change"]);
    let fx = s.feed(":redo<CR>");
    assert_eq!(messages(&fx), vec!["Already at newest change"]);

    s.feed("x");
    assert_eq!(s.text(), "bc");
    s.feed(":undo<CR>");
    assert_eq!(s.text(), "abc");
    s.feed(":red<CR>");
    assert_eq!(s.text(), "bc");
    s.feed(":und<CR>");
    assert_eq!(s.text(), "abc");

    let fx = s.feed(":undo foo<CR>");
    assert_eq!(messages(&fx), vec!["E488: Trailing characters: foo"]);
    assert_eq!(s.text(), "abc");

    // `:u`/`:un` are the short `:undo` abbreviations.
    s.feed(":red<CR>");
    assert_eq!(s.text(), "bc");
    s.feed(":u<CR>");
    assert_eq!(s.text(), "abc");
    let fx = s.feed(":un<CR>");
    assert_eq!(messages(&fx), vec!["Already at oldest change"]);

    // `:undo {N}` jumps to the state after change N in either
    // direction — it is not a repeat count. A bare number before
    // the command is the same argument (`2undo`), and an
    // explicit trailing number wins over the prefix. Unknown
    // numbers are E830, non-numeric arguments E488, and a
    // non-numeric range before `:undo` is ignored (one step).
    let mut s = shipped("abc");
    s.feed("x");
    s.feed("x");
    assert_eq!(s.text(), "c");
    s.feed(":undo 1<CR>");
    assert_eq!(s.text(), "bc");
    s.feed(":undo 2<CR>");
    assert_eq!(s.text(), "c");
    s.feed(":undo 0<CR>");
    assert_eq!(s.text(), "abc");
    let fx = s.feed(":undo 99<CR>");
    assert_eq!(messages(&fx), vec!["E830: Undo number 99 not found"]);
    assert_eq!(s.text(), "abc");
    s.feed(":2undo<CR>");
    assert_eq!(s.text(), "c");
    s.feed(":undo 1<CR>");
    assert_eq!(s.text(), "bc");
    let fx = s.feed(":2undo 3<CR>");
    assert_eq!(messages(&fx), vec!["E830: Undo number 3 not found"]);
    assert_eq!(s.text(), "bc");
    let fx = s.feed(":undo -1<CR>");
    assert_eq!(messages(&fx), vec!["E488: Trailing characters: -1"]);
    s.feed(":undo 2<CR>");
    assert_eq!(s.text(), "c");
    s.feed(":%undo<CR>");
    assert_eq!(s.text(), "bc");
    s.feed(":1,2undo<CR>");
    assert_eq!(s.text(), "abc");

    // A new change after an undo takes a fresh number; the
    // abandoned branch's number is gone (E830) while the states
    // on the current branch stay reachable.
    s.feed(":undo 1<CR>");
    assert_eq!(s.text(), "bc");
    s.feed("x");
    assert_eq!(s.text(), "c");
    let fx = s.feed(":undo 2<CR>");
    assert_eq!(messages(&fx), vec!["E830: Undo number 2 not found"]);
    assert_eq!(s.text(), "c");
    s.feed(":undo 1<CR>");
    assert_eq!(s.text(), "bc");
    s.feed(":undo 0<CR>");
    assert_eq!(s.text(), "abc");

    // Ranges/counts before `:redo`/`:echo` are E481, and `!` is
    // E477 on both (Vim-probed).
    let fx = s.feed(":2redo<CR>");
    assert_eq!(messages(&fx), vec!["E481: No range allowed: 2redo"]);
    let fx = s.feed(":2echo 1<CR>");
    assert_eq!(messages(&fx), vec!["E481: No range allowed: 2echo 1"]);
    let fx = s.feed(":redo!<CR>");
    assert_eq!(messages(&fx), vec!["E477: No ! allowed: redo!"]);
    let fx = s.feed(":echo! 1<CR>");
    assert_eq!(messages(&fx), vec!["E477: No ! allowed: echo!"]);
    assert_eq!(s.text(), "abc");
}

#[test]
fn ex_echo_evaluates_expressions() {
    // Issue #737: `:echo` values probed against Vim 9.1.
    let mut s = shipped("x");
    let cases = [
        (":echo 'hi there'<CR>", "hi there"),
        (":ech \"a\" . 'b'<CR>", "ab"),
        (":echo 1 + 2<CR>", "3"),
        (":echo 1 + 2 . 3<CR>", "33"),
        (":echo (1 + 2) * 3<CR>", "9"),
        (":echo 1 2 3<CR>", "1 2 3"),
        (":echo \"12x\" + 1<CR>", "13"),
        (":echo 1 / 0<CR>", "9223372036854775807"),
        (":echo 5 % 0<CR>", "0"),
        (":echo 'it''s'<CR>", "it's"),
        (":echo g:lazyvim_which_key<CR>", "1"),
        (":echo &number<CR>", "1"),
        (":echo &scrolloff<CR>", "4"),
        (":echo &nosuchopt<CR>", "E113: Unknown option: nosuchopt"),
        (":echo g:nope<CR>", "E121: Undefined variable: g:nope"),
        (":echo hello<CR>", "E121: Undefined variable: hello"),
        (":echo 1 +<CR>", "E15: Invalid expression: \"1 +\""),
        (":echo<CR>", ""),
        // `+`/`-`/`.` share one precedence level (Vim-probed).
        (":echo 'x' . 1 + 2<CR>", "2"),
        (":echo 1 . 'x' + 2<CR>", "3"),
        (":echo 1 .. 2<CR>", "12"),
        // Vim number literals and string→number coercion.
        (":echo 017<CR>", "15"),
        (":echo 019<CR>", "19"),
        (":echo 0x10<CR>", "16"),
        (":echo 0b101<CR>", "5"),
        (":echo 0o17<CR>", "15"),
        (":echo -0x10<CR>", "-16"),
        (":echo '0100' + 0<CR>", "64"),
        (":echo '0x10' + 0<CR>", "16"),
        (":echo '0b102' + 0<CR>", "2"),
        (":echo '+8' + 0<CR>", "0"),
        (":echo ' 12' + 0<CR>", "0"),
        (":echo !0<CR>", "1"),
        (":echo !'foo'<CR>", "1"),
        (":echo 0o18<CR>", "E15: Invalid expression: \"0o18\""),
        (":echo 1e3<CR>", "E15: Invalid expression: \"1e3\""),
        // Variable/option scope: option abbreviations resolve,
        // bare names read the config globals, other scopes are
        // undefined (E121 with the full scoped name).
        (":echo &nu<CR>", "1"),
        (":echo lazyvim_which_key<CR>", "1"),
        (":echo l:nope<CR>", "E121: Undefined variable: l:nope"),
    ];
    for (keys, want) in cases {
        let fx = s.feed(keys);
        assert_eq!(messages(&fx), vec![want], "{keys}");
    }
}

#[test]
fn which_key_model_from_shipped_file() {
    let cfg = VimConfig::shipped();
    let model = &cfg.which_key;
    assert_eq!(model.entries().len(), 100);
    assert_eq!(model.default_delay_ms, 200);
    assert!(!model.process_unknown_mappings);
    assert!(!model.show_vim_actions);
    assert_eq!(model.sort_order, "by_key_prefix_first");
    assert_eq!(
        model.hidden_keys(),
        vec![vec![Key::Char('j'), Key::Char('j')]],
        "jj hint hidden"
    );
    for (keys, desc) in [
        ("<leader>f", "Files"),
        ("<leader>b", "Buffers"),
        ("<leader>s", "Search"),
        ("<leader>c", "Code"),
        ("<leader>x", "Diagnostics and results"),
        ("<leader>w", "Windows"),
        ("<leader>g", "Git"),
        ("<leader>d", "Debug"),
        ("<leader>r", "Run"),
        ("<leader>a", "Copilot"),
        ("<leader>u", "Display"),
    ] {
        let parsed = kestrel_vim::keymap_vim::tokenize_lhs(keys, " ", "\\").unwrap();
        let entry = model
            .describe(&parsed)
            .unwrap_or_else(|| panic!("no entry for {keys}"));
        assert_eq!(entry.description, desc);
        assert!(entry.is_group, "{keys} is a group label");
    }
    let gh = kestrel_vim::keymap_vim::tokenize_lhs("<leader>gh", " ", "\\").unwrap();
    assert!(model.describe(&gh).unwrap().is_group);

    // Pending popup data after the leader: groups first.
    let mut s = shipped("hello");
    s.feed(" ");
    let hints = s.which_key_hints();
    assert!(!hints.is_empty());
    let groups = hints.iter().filter(|h| h.is_group).count();
    assert!(groups >= 10, "group labels shown after leader: {hints:?}");
    assert!(hints[..groups].iter().all(|h| h.is_group));
    assert!(hints.iter().any(|h| h.description == "Files"));
}

#[test]
fn optional_commented_lines_parse_when_uncommented() {
    let cfg = VimConfig::load(
        "nmap <A-j> <Action>(MoveLineDown)\nxmap <A-k> <Action>(MoveLineUp)\nimap <A-j> <Action>(MoveLineDown)\nset sneak\n",
    );
    assert!(cfg.diagnostics.is_empty(), "{:?}", cfg.diagnostics);
    assert!(cfg.options.sneak);
    assert!(cfg
        .mappings
        .exact(kestrel_vim::keymap_vim::SCOPE_NORMAL, &[Key::Alt('j')])
        .is_some());
    // ...but stay disabled in the shipped file.
    let shipped_cfg = VimConfig::shipped();
    assert!(!shipped_cfg.options.sneak);
    assert!(shipped_cfg
        .mappings
        .exact(kestrel_vim::keymap_vim::SCOPE_NORMAL, &[Key::Alt('j')])
        .is_none());
}

#[test]
fn unknown_option_warns_with_line_and_load_continues() {
    let mut s = VimState::new("hello");
    let diags = s.load_ideavimrc("set frobnicate=3\nset number\n");
    assert_eq!(diags.len(), 1);
    assert_eq!(diags[0].line, 1);
    assert!(diags[0].message.contains("E518"));
    assert!(s.options().number, "later lines still apply");
}

#[test]
fn unnamedplus_yank_reaches_clipboard() {
    let mut s = shipped("hello world");
    s.feed("yw");
    assert_eq!(
        s.registers()
            .get(kestrel_vim::register::RegisterName::Plus)
            .unwrap()
            .text,
        "hello "
    );
}

#[test]
fn operator_search_motion() {
    let mut s = shipped("one two one two");
    s.feed("/two<CR>");
    assert_eq!(s.cursor(), 4);
    s.feed("dn");
    // Vim 9.1 (probed): `dn` deletes from the cursor up to the target
    // match, exclusive of it — "one " + the target "two" remains.
    assert_eq!(s.text(), "one two");
    assert_eq!(s.cursor(), 4);
}

#[test]
fn at_colon_repeats_last_ex_command() {
    // Issue #628: `@:` was a no-op (register `:` is always empty).
    // It repeats the last executed ex command; a count repeats
    // it that many times.
    let mut s = shipped("one two one two");
    s.feed(":s/one/1/<CR>");
    assert_eq!(s.text(), "1 two one two");
    s.feed("@:");
    assert_eq!(s.text(), "1 two 1 two", "@: repeats the :s");

    // (Cumulative command so each repeat is observable; a
    // pattern-based one would re-match its own replacement
    // under `smartcase`.)
    let mut s = shipped("ab");
    s.feed(":s/$/x/<CR>");
    assert_eq!(s.text(), "abx");
    s.feed("2@:");
    assert_eq!(s.text(), "abxxx", "counted @: repeats twice");

    // No ex command yet: no-op.
    let mut s = shipped("one");
    s.feed("@:");
    assert_eq!(s.text(), "one");
    assert_eq!(s.mode(), Mode::Normal);

    // After `:g…`, `@:` repeats the whole `:g` command, not its
    // inner command.
    let mut s = shipped("one\ntwo\none");
    s.feed(":g/one/s/one/1/<CR>");
    assert_eq!(s.text(), "1\ntwo\n1");
    s.feed("@:"); // :g/one/s/one/1/ again: no matches left
    assert_eq!(s.text(), "1\ntwo\n1");
}

#[test]
fn gi_reenters_insert_at_last_insert_position() {
    // Issue #627: `gi` was a silent no-op. It re-enters Insert
    // where the last Insert session ended.
    let mut s = shipped("one two");
    s.feed("aXX<Esc>");
    assert_eq!(s.text(), "oXXne two");
    assert_eq!(s.mode(), Mode::Normal);
    s.feed("gg");
    assert_eq!(s.cursor(), 0);
    s.feed("gi");
    assert_eq!(s.mode(), Mode::Insert);
    assert_eq!(s.cursor(), 3, "back where typing ended, after `XX`");
    s.feed("Y<Esc>");
    assert_eq!(s.text(), "oXXYne two");

    // No insert session yet: no-op.
    let mut s = shipped("one");
    s.feed("gi");
    assert_eq!(s.mode(), Mode::Normal);
    assert_eq!(s.text(), "one");

    // A remembered position past the (now shorter) text clamps
    // to the line end instead of stranding the cursor.
    let mut s = shipped("one two three");
    s.feed("A!<Esc>0d$");
    assert_eq!(s.text(), "");
    s.feed("gi");
    assert_eq!(s.mode(), Mode::Insert);
    assert_eq!(s.cursor(), 0);
    s.feed("x<Esc>");
    assert_eq!(s.text(), "x");
}

#[test]
fn visual_j_joins_selected_lines() {
    // Issue #625: Visual `J` was a silent no-op (the key leaked
    // through). It joins every line the selection spans, returns
    // to Normal, and (under Will's `set ideajoin`) strips the
    // trailing blank of the first line like IDEA's join.
    let mut s = shipped("one \ntwo\nthree");
    s.feed("VjJ");
    assert_eq!(s.text(), "one two\nthree");
    assert_eq!(s.mode(), Mode::Normal);

    // Charwise selection spanning lines joins the same way.
    let mut s = shipped("one\ntwo\nthree");
    s.feed("vjJ");
    assert_eq!(s.text(), "one two\nthree");
    assert_eq!(s.mode(), Mode::Normal);

    // `gJ` inserts no space at the join.
    let mut s = shipped("one\ntwo\nthree");
    s.feed("VjgJ");
    assert_eq!(s.text(), "onetwo\nthree");
    assert_eq!(s.mode(), Mode::Normal);

    // Single-line selection: Vim no-ops and stays Visual.
    let mut s = shipped("one two");
    s.feed("vjJ");
    assert_eq!(s.text(), "one two");
    assert_eq!(s.mode(), Mode::Visual);
}

#[test]
fn cmdline_editing_keys_and_history_recall() {
    // Issue #623: search/ex prompts ignored `<C-U>`, `<C-W>` and
    // `<Up>`/`<Down>` history. Vim cmdline editing: `<C-U>` deletes
    // everything before the cursor, `<C-W>` the word before it,
    // arrows walk the prompt's history.
    use kestrel_vim::search::SearchDirection;

    // Search `<C-U>` clears the pattern being typed.
    let mut s = shipped("one two");
    s.feed("/one<C-u>two<CR>");
    assert_eq!(s.cursor(), 4, "pattern is just `two` after <C-U>");
    assert_eq!(s.search().pattern(), "two");

    // Search `<C-W>` deletes the word (and trailing blanks) before
    // the cursor.
    let mut s = shipped("alpha beta");
    s.feed("/alpha <C-w>beta<CR>");
    assert_eq!(s.cursor(), 6, "pattern is just `beta` after <C-W>");
    assert_eq!(s.search().pattern(), "beta");

    // Ex `<C-U>` / `<C-W>` edit the command line the same way.
    let mut s = shipped("one two");
    s.feed(":s/on<C-u>%s/two/2/<CR>");
    assert_eq!(s.text(), "one 2", ":s/on cleared by <C-U>, then %s ran");

    let mut s = shipped("one two");
    s.feed(":s/two/three<C-w>2/<CR>");
    assert_eq!(s.text(), "one 2", "`three` word-deleted by <C-W>");

    // Incsearch preview follows backspaces (shortened pattern
    // re-matches instead of jumping to the origin).
    let mut s = shipped("one two");
    s.feed("/tw");
    assert_eq!(s.cursor(), 4, "incsearch preview on `tw`");
    s.feed("<BS>");
    assert_eq!(s.cursor(), 4, "preview follows `t` after backspace");
    s.feed("<BS><BS>");
    assert_eq!(s.cursor(), 0, "empty pattern returns to the origin");

    // Search history: <Up> recalls older patterns, <Down> newer,
    // past the newest restores the in-progress line.
    let mut s = shipped("one two one two");
    s.feed("/one<CR>/two<CR>");
    s.feed("/");
    s.feed("<Up>");
    assert_eq!(
        s.search_input(),
        Some((SearchDirection::Forward, "two")),
        "newest entry recalled"
    );
    s.feed("<Up>");
    assert_eq!(s.search_input(), Some((SearchDirection::Forward, "one")));
    s.feed("<Down>");
    assert_eq!(s.search_input(), Some((SearchDirection::Forward, "two")));
    s.feed("<Down>");
    assert_eq!(
        s.search_input(),
        Some((SearchDirection::Forward, "")),
        "past the newest restores the typed line"
    );
    s.feed("<C-c>");

    // A recalled pattern runs with the new prompt's direction.
    let mut s = shipped("one two one two");
    s.feed("/one<CR>/two<CR>");
    s.set_cursor(11); // between the two matches
    s.feed("?<Up><CR>");
    assert_eq!(s.cursor(), 4, "recalled `two` searched backward");

    // Ex history: recorded on Enter, recalled the same way.
    let mut s = shipped("abc");
    s.feed(":set number<CR>");
    s.feed(":set wrap<CR>");
    assert_eq!(
        s.ex_history(),
        ["set number", "set wrap"],
        "executed commands recorded oldest first"
    );
    assert!(s.options().wrap);
    s.feed(":");
    s.feed("<Up>");
    assert_eq!(s.ex_input(), Some("set wrap"));
    s.feed("<Up>");
    assert_eq!(s.ex_input(), Some("set number"));
    s.feed("<Down><Down>");
    assert_eq!(s.ex_input(), Some(""));
    s.feed("<Esc>");
    assert_eq!(s.ex_input(), None);
}

#[test]
fn zz_zq_write_quit_effects() {
    // Issue #624: `ZZ`/`ZQ` were silent no-ops. Vim: `ZZ` writes
    // (only when modified) and quits like `:x`; `ZQ` quits like
    // `:q!`, discarding changes.
    let mut s = shipped("abc");
    s.feed("x");
    let fx = s.feed("ZZ");
    assert_eq!(
        fx,
        vec![VimEffect::WriteQuit {
            only_if_modified: true,
            force: false,
            path: None,
            range: None,
        }],
        "ZZ mirrors :x"
    );
    assert_eq!(s.text(), "bc", "ZZ itself edits nothing");

    let mut s = shipped("abc");
    let fx = s.feed("ZZ");
    assert_eq!(
        fx,
        vec![VimEffect::WriteQuit {
            only_if_modified: true,
            force: false,
            path: None,
            range: None,
        }],
        "ZZ on a clean buffer still quits (shell skips the write)"
    );

    let mut s = shipped("abc");
    s.feed("x");
    let fx = s.feed("ZQ");
    assert_eq!(
        fx,
        vec![VimEffect::Quit],
        "ZQ mirrors :q! even when modified"
    );

    // A lone Z waits; another key cancels the prefix and is
    // consumed by it (Vim beeps; the key is not re-executed).
    let mut s = shipped("one two");
    let fx = s.feed("Z");
    assert!(fx.is_empty(), "{fx:?}");
    let fx = s.feed("x");
    assert!(fx.is_empty(), "{fx:?}");
    assert_eq!(
        s.text(),
        "one two",
        "x was consumed cancelling the Z prefix"
    );
    s.feed("x");
    assert_eq!(s.text(), "ne two", "the next x deletes normally");

    // Escape cancels too.
    let mut s = shipped("abc");
    s.feed("Z<Esc>Z");
    let fx = s.feed("Q");
    assert_eq!(fx, vec![VimEffect::Quit], "fresh ZQ after Escape works");
}

#[test]
fn column_motion_through_state() {
    // Issue #622: `{count}|` was a silent no-op. Vim: go to column
    // {count} (1-based, default 1), inclusive, clamped to the line.
    let mut s = shipped("abcdefghij\nxy\n\nlonger line here");
    s.feed("5|");
    assert_eq!(s.cursor(), 4, "5| is the fifth character");
    s.feed("1|");
    assert_eq!(s.cursor(), 0);
    s.feed("|");
    assert_eq!(s.cursor(), 0, "bare | goes to column 1");
    s.feed("40|");
    assert_eq!(s.cursor(), 9, "clamped to the last char of the line");

    // Operator form is inclusive; the operator count is the column
    // when no motion count is typed (`2d|`), the motion count wins
    // when both are present (`d3|`).
    let mut s = shipped("abcdefghij");
    s.feed("d3|");
    assert_eq!(s.text(), "defghij", "d3| deletes through column 3");
    let mut s = shipped("abcdefghij");
    s.feed("2d|");
    assert_eq!(s.text(), "cdefghij", "2d| deletes through column 2");

    // Dot-repeat reapplies the same column on the next line.
    let mut s = shipped("abcdefghij\nklmnopqrst");
    s.feed("d3|");
    s.feed("j.");
    assert_eq!(s.text(), "defghij\nnopqrst");

    // Visual extends to the column; empty lines clamp to line start.
    let mut s = shipped("abcdefghij");
    s.feed("v5|");
    assert_eq!(s.visual_selections(), vec![0..5]);
    let mut s = shipped("ab\n\ncd");
    s.set_cursor(3);
    s.feed("9|");
    assert_eq!(s.cursor(), 3, "empty line: stays at its start");
}

#[test]
fn gn_gn_select_next_and_previous_matches() {
    // Issue #620: `gn`/`gN` were silent no-ops. Vim: select the
    // next/previous match of the last search (Visual), or operate
    // on it with a pending operator (`dgn`/`cgn`).
    let mut s = shipped("one two one two");
    s.feed("/two<CR>");
    assert_eq!(s.cursor(), 4);
    let fx = s.feed("gn");
    assert!(fx.is_empty(), "{fx:?}");
    assert_eq!(s.mode(), Mode::Visual);
    assert_eq!(
        s.visual_selections(),
        vec![4..7],
        "cursor on match selects it"
    );
    assert_eq!(s.cursor(), 6, "head on the match's last char");

    // Repeat extends the selection to include the following match
    // while keeping the first match's start as the anchor (Vim-probed:
    // anchor 4, cursor 14); gN moves the head back to a match start
    // keeping the anchor (cursor 12, then 4).
    s.feed("gn");
    assert_eq!(s.visual_selections(), vec![4..15]);
    assert_eq!(s.cursor(), 14);
    s.feed("gN");
    assert_eq!(s.visual_selections(), vec![4..13]);
    assert_eq!(s.cursor(), 12);
    s.feed("gN");
    assert_eq!(s.visual_selections(), vec![4..5]);
    assert_eq!(s.cursor(), 4);

    // Corpus shape (smartcase-insensitive `foo`): after `/foo<CR>`
    // the cursor sits on `Foo`; gn selects it, gn again extends
    // through the next match keeping anchor 6 (corpus search-gn2-001).
    let mut s = shipped("start Foo middle foo FOO end foo");
    s.feed("/foo<CR>");
    s.feed("gn");
    assert_eq!(s.visual_selections(), vec![6..9]);
    assert_eq!(s.cursor(), 8);
    s.feed("gn");
    assert_eq!(s.visual_selections(), vec![6..20]);
    assert_eq!(s.cursor(), 19);
    s.feed("gn");
    assert_eq!(s.visual_selections(), vec![6..24]);
    assert_eq!(s.cursor(), 23);

    // Cursor inside a match selects the enclosing match.
    let mut s = shipped("one two one two");
    s.feed("/two<CR>");
    s.set_cursor(5);
    s.feed("gn");
    assert_eq!(s.visual_selections(), vec![4..7]);

    // Counts step multiple matches; wrapscan wraps to the first.
    let mut s = shipped("one two one two");
    s.feed("/two<CR>");
    s.feed("2gn");
    assert_eq!(s.visual_selections(), vec![12..15]);

    let mut s = shipped("one two one two three");
    s.feed("/two<CR>n");
    assert_eq!(s.cursor(), 12);
    s.set_cursor(16); // past the last match
    s.feed("gn");
    assert_eq!(
        s.visual_selections(),
        vec![4..7],
        "gn wraps to the first match"
    );

    // gN from Normal selects the enclosing/previous match (head on
    // its first char); a following visual gN moves the head back to
    // the previous match start without moving the anchor (Vim-probed:
    // selection spans offsets 4..=14).
    let mut s = shipped("one two one two");
    s.feed("/two<CR>n");
    s.feed("gN");
    assert_eq!(
        s.visual_selections(),
        vec![12..15],
        "cursor on match: gN selects it"
    );
    s.feed("gN");
    assert_eq!(s.visual_selections(), vec![4..15]);
    assert_eq!(s.cursor(), 4);

    // Operators over the match.
    let mut s = shipped("one two one two");
    s.feed("/two<CR>");
    s.feed("dgn");
    assert_eq!(s.text(), "one  one two");
    assert_eq!(s.cursor(), 4);
    assert_eq!(
        s.registers()
            .get(kestrel_vim::register::RegisterName::Unnamed)
            .unwrap()
            .text,
        "two"
    );

    let mut s = shipped("one two one two");
    s.feed("/two<CR>");
    s.feed("cgn");
    assert_eq!(s.mode(), Mode::Insert);
    s.feed("2<Esc>");
    assert_eq!(s.text(), "one 2 one two", "cgn changes the match");

    // No pattern: no-op, and a pending operator cancels (the `w`
    // after `dgn` is a motion, not a delete).
    let mut s = shipped("one two three");
    s.feed("dgn");
    assert_eq!(s.text(), "one two three");
    s.feed("w");
    assert_eq!(s.cursor(), 4, "operator was cancelled, w moved");
    assert_eq!(s.text(), "one two three");
}

#[test]
fn highlightedyank_emits_yank_ranges_when_set() {
    // Issue #459: operator, visual, and line yanks emit
    // YankHighlight char ranges only under `set highlightedyank`.
    let yank_ranges = |fx: &[VimEffect]| -> Vec<Vec<(usize, usize)>> {
        fx.iter()
            .filter_map(|e| match e {
                VimEffect::YankHighlight { ranges } => Some(ranges.clone()),
                _ => None,
            })
            .collect()
    };

    let mut s = VimState::new("hello world\nsecond");
    assert!(s.load_ideavimrc("set highlightedyank\n").is_empty());
    let fx = s.feed("yiw");
    assert_eq!(yank_ranges(&fx), vec![vec![(0, 5)]]);
    let fx = s.feed("yy");
    assert_eq!(yank_ranges(&fx), vec![vec![(0, 11)]], "whole first line");
    let fx = s.feed("viwy");
    assert_eq!(yank_ranges(&fx), vec![vec![(0, 5)]], "visual yank");
    // Deletes/changes never emit it.
    let fx = s.feed("diw");
    assert!(yank_ranges(&fx).is_empty(), "{fx:?}");

    // Off by default and after `set nohighlightedyank`.
    let mut s = VimState::new("hello world");
    let fx = s.feed("yiw");
    assert!(yank_ranges(&fx).is_empty(), "{fx:?}");
    let mut s = VimState::new("hello world");
    assert!(s
        .load_ideavimrc("set highlightedyank\nset nohighlightedyank\n")
        .is_empty());
    let fx = s.feed("yiw");
    assert!(yank_ranges(&fx).is_empty(), "{fx:?}");
    // Typed :set toggles it live, like the other boolean options.
    s.feed(":set highlightedyank<CR>");
    let fx = s.feed("yiw");
    assert_eq!(yank_ranges(&fx), vec![vec![(0, 5)]]);
}

#[test]
fn load_shipped_enables_highlightedyank_from_transient_states() {
    // kestrel#131 core slice: loading the shipped config must turn on
    // highlightedyank by itself and must not corrupt text or mode when
    // the engine is mid-Insert, mid-Replace or holding a pending
    // bracket motion (the shell previously fed raw `:set ...<CR>`).
    let has_yank_highlight = |fx: &[VimEffect]| -> bool {
        fx.iter().any(|e| match e {
            VimEffect::YankHighlight { ranges } => ranges.iter().any(|(s, e)| e > s),
            _ => false,
        })
    };

    // Insert mode: reload leaves Insert, text and the in-flight edit
    // untouched; typing continues as text, not as ex commands.
    let mut s = shipped("class FoldDemo {}\nsecond line");
    s.feed("i");
    assert_eq!(s.mode(), Mode::Insert);
    let text = s.text().to_string();
    assert!(s.load_shipped_ideavimrc().is_empty());
    assert_eq!(s.text(), text, "Insert: shipped load leaves text alone");
    assert_eq!(s.mode(), Mode::Insert, "Insert survives shipped load");
    assert!(
        s.options().highlightedyank,
        "shipped config enables highlightedyank"
    );
    s.feed("Z");
    assert_eq!(s.text(), format!("Z{text}"), "typing still inserts text");
    s.feed("<Esc>");
    assert_eq!(s.mode(), Mode::Normal);
    assert!(
        has_yank_highlight(&s.feed("yiw")),
        "yank flashes after shipped load"
    );

    // Replace mode: reload leaves Replace and the text untouched; the
    // next key still overwrites rather than running a Normal command.
    let mut s = shipped("hello world\nsecond");
    s.feed("R");
    assert_eq!(s.mode(), Mode::Replace);
    assert!(s.load_shipped_ideavimrc().is_empty());
    assert_eq!(s.text(), "hello world\nsecond");
    assert_eq!(s.mode(), Mode::Replace, "Replace survives shipped load");
    assert!(s.options().highlightedyank);
    s.feed("H");
    assert_eq!(s.text(), "Hello world\nsecond");
    s.feed("<Esc>");
    assert_eq!(s.mode(), Mode::Normal);
    assert!(has_yank_highlight(&s.feed("yiw")));

    // Pending bracket: start from a user config without `[` mappings
    // so `[` lands in pending_bracket, then reset to shipped config.
    // Reload leaves Normal mode and the pending `[` intact so the
    // second `[` completes `[[` instead of the old raw feed turning
    // `:` into a substitute command.
    let mut s = VimState::new("{\n  a;\n  b;\n}");
    assert!(s.load_ideavimrc("set number\n").is_empty());
    s.feed("G");
    let before = s.text().to_string();
    s.feed("[");
    assert_eq!(s.mode(), Mode::Normal);
    assert!(s.load_shipped_ideavimrc().is_empty());
    assert_eq!(s.text(), before, "pending bracket: text unchanged");
    assert_eq!(s.mode(), Mode::Normal, "pending bracket: mode unchanged");
    assert!(s.options().highlightedyank);
    s.feed("[");
    assert_eq!(s.cursor(), 0, "pending `[` survived and completed [[");
    assert_eq!(s.text(), before);
    assert!(has_yank_highlight(&s.feed("yiw")));
}

#[test]
fn uncommented_move_line_action_mappings_move_lines() {
    // Issue #457: the shipped file's optional <A-j>/<A-k> block,
    // with the comment markers removed, must move lines (the
    // engine's built-in move-line), not emit a bare
    // editor.moveLineDown/Up command the shell cannot fulfil.
    const CFG: &str = "nmap <A-j> <Action>(MoveLineDown)\n\
nmap <A-k> <Action>(MoveLineUp)\n\
xmap <A-j> <Action>(MoveLineDown)\n\
xmap <A-k> <Action>(MoveLineUp)\n\
imap <A-j> <Action>(MoveLineDown)\n\
imap <A-k> <Action>(MoveLineUp)\n";
    let load = |text: &str| {
        let mut s = VimState::new(text);
        assert!(s.load_ideavimrc(CFG).is_empty());
        s
    };

    let mut s = load("one\ntwo\nthree");
    let fx = s.feed("<A-j>");
    assert_eq!(s.text(), "two\none\nthree");
    assert!(commands(&fx).is_empty(), "no command effect: {fx:?}");
    s.feed("<A-k>");
    assert_eq!(s.text(), "one\ntwo\nthree");
    // Counts still apply through the mapping.
    s.feed("2<A-j>");
    assert_eq!(s.text(), "two\nthree\none");
    // And the plain-Normal form dot-repeats like the built-in.
    let mut s = load("one\ntwo\nthree\nfour");
    s.feed("<A-j>.");
    assert_eq!(s.text(), "two\nthree\none\nfour");

    // Visual: selected lines move and stay selected.
    let mut s = load("one\ntwo\nthree");
    s.feed("Vj");
    let fx = s.feed("<A-j>");
    assert_eq!(s.text(), "three\none\ntwo");
    assert_eq!(s.mode(), Mode::VisualLine);
    assert!(commands(&fx).is_empty(), "no command effect: {fx:?}");
    s.feed("<A-k>");
    assert_eq!(s.text(), "one\ntwo\nthree");

    // Insert: line moves, Insert mode retained.
    let mut s = load("one\ntwo");
    s.feed("i");
    let fx = s.feed("<A-j>");
    assert_eq!(s.text(), "two\none");
    assert_eq!(s.mode(), Mode::Insert);
    assert!(commands(&fx).is_empty(), "no command effect: {fx:?}");
    s.feed("<A-k><Esc>");
    assert_eq!(s.text(), "one\ntwo");
    assert_eq!(s.mode(), Mode::Normal);
}

#[test]
fn user_config_overrides_shipped_leader() {
    // A user file with a different leader falls back to itself, not
    // to the shipped defaults (the shell decides which to load).
    let mut s = VimState::new("hello");
    let diags = s.load_ideavimrc("let mapleader = \",\"\nnnoremap <leader>ff :nohlsearch<CR>\n");
    assert!(diags.is_empty());
    let fx = s.feed(",ff");
    assert_eq!(commands(&fx), vec!["vim.clearSearchHighlight"]);
    assert_eq!(s.mappings().leader(), &[Key::Char(',')][..]);
}

#[test]
fn shipped_display_toggles_sync_to_editor_rendering() {
    // Issue #519: <leader>uw/ul/uL toggled VimOptions (and emitted
    // shell command effects) but never reached the Editor's frame
    // configuration, so wrap/gutter rendering never changed.
    let mut editor = Editor::from_text("l1\nl2\nl3");
    let mut bridge = VimBridge::new(&editor);
    assert!(bridge.vim_mut().load_shipped_ideavimrc().is_empty());
    bridge.sync_display_options(&mut editor);
    // Shipped: nowrap, number + relativenumber on.
    assert!(!editor.wrap_enabled());
    assert!(editor.config().show_gutter);
    assert!(editor.config().absolute_line_numbers);
    assert!(editor.config().relative_line_numbers);

    // <leader>uw turns soft wrap on in the editor, through the feed.
    bridge.feed(&mut editor, " uw");
    assert!(editor.wrap_enabled(), "wrap! reached the Editor");
    bridge.feed(&mut editor, " uw");
    assert!(!editor.wrap_enabled());

    // <leader>ul drops absolute numbers; the gutter stays (relative).
    bridge.feed(&mut editor, " ul");
    assert!(
        editor.config().show_gutter,
        "relativenumber keeps the gutter"
    );
    assert!(!editor.config().absolute_line_numbers);
    assert!(editor.config().relative_line_numbers);

    // <leader>uL drops relative too: both off hides the gutter.
    bridge.feed(&mut editor, " uL");
    assert!(!editor.config().show_gutter);
    assert!(!editor.config().absolute_line_numbers);
    assert!(!editor.config().relative_line_numbers);

    // Typed :set toggles sync the same way.
    bridge.feed(&mut editor, ":set number!<CR>");
    assert!(editor.config().show_gutter);
    assert!(editor.config().absolute_line_numbers);
}

#[test]
fn insert_ctrl_r_inserts_register_and_ctrl_o_runs_one_normal_command() {
    // Issue #518: both keys used to fall through to literal text.

    // <C-r>0 inserts the numbered yank register, inserts nothing else.
    let mut s = shipped("hello world");
    s.feed("yiw");
    s.feed("A");
    let fx = s.feed("<C-r>0");
    assert_eq!(s.text(), "hello worldhello");
    assert_eq!(s.mode(), Mode::Insert);
    assert!(fx.is_empty(), "consumed keys emit no UnconsumedKey: {fx:?}");
    s.feed("<Esc>");

    // <C-r>" inserts the unnamed register; named registers work too.
    let mut s = shipped("alpha beta");
    s.feed("\"ayiw");
    s.feed("A");
    s.feed("<C-r>a");
    assert_eq!(s.text(), "alpha betaalpha");

    // Linewise register inserts the line plus its newline verbatim.
    let mut s = shipped("first\nsecond");
    s.feed("yy");
    s.feed("G");
    s.feed("A");
    s.feed("<C-r>0");
    assert_eq!(s.text(), "first\nsecondfirst\n");

    // Unknown register names insert nothing (and are consumed).
    let mut s = shipped("abc");
    s.feed("i");
    let fx = s.feed("<C-r>~");
    assert_eq!(s.text(), "abc");
    assert_eq!(s.mode(), Mode::Insert);
    assert!(fx.is_empty(), "{fx:?}");
    s.feed("<Esc>");

    // <C-r> followed by <Esc> just leaves Insert, inserting nothing.
    let mut s = shipped("abc");
    s.feed("i");
    s.feed("<C-r><Esc>");
    assert_eq!(s.text(), "abc");
    assert_eq!(s.mode(), Mode::Normal);

    // <C-o> runs one Normal motion, then Insert resumes: no literal
    // motion characters land in the buffer.
    let mut s = shipped("hello world");
    s.feed("i");
    s.feed("<C-o>w");
    assert_eq!(s.mode(), Mode::Insert, "<C-o>w resumes Insert");
    assert_eq!(s.text(), "hello world", "the w was a motion, not text");
    assert_eq!(s.cursor(), 6);
    s.feed("X");
    s.feed("<Esc>");
    assert_eq!(s.text(), "hello Xworld");

    // <C-o> with an operator: <C-o>dw deletes a word, resumes Insert.
    let mut s = shipped("one two three");
    s.feed("i");
    s.feed("<C-o>dw");
    assert_eq!(s.text(), "two three");
    assert_eq!(s.mode(), Mode::Insert);
    s.feed("X<Esc>");
    assert_eq!(s.text(), "Xtwo three");

    // <C-o>gg jumps to the top and resumes Insert.
    let mut s = shipped("l1\nl2\nl3");
    s.feed("G");
    s.feed("i");
    s.feed("<C-o>gg");
    assert_eq!(s.cursor(), 0);
    assert_eq!(s.mode(), Mode::Insert);
    s.feed("X<Esc>");
    assert_eq!(s.text(), "Xl1\nl2\nl3");

    // A <C-o> command that enters Insert itself (i) consumes the
    // <C-o>: the next key is typed text, not another Normal motion.
    let mut s = shipped("abc def");
    s.feed("i");
    s.feed("<C-o>");
    assert_eq!(s.mode(), crate::Mode::Normal);
    s.feed("i");
    assert_eq!(s.mode(), Mode::Insert);
    s.feed("w<Esc>");
    assert_eq!(s.text(), "wabc def");

    // <C-o><Esc> returns to Insert without side effects.
    let mut s = shipped("abc");
    s.feed("i");
    s.feed("<C-o><Esc>");
    assert_eq!(s.mode(), Mode::Insert);
    assert_eq!(s.text(), "abc");
    s.feed("<Esc>");

    // Undo: the <C-o> edit joins the surrounding insert session's
    // undo unit (typing + <C-o>dw + typing undoes together).
    let mut s = shipped("one two");
    s.feed("i");
    s.feed("X");
    s.feed("<C-o>dw");
    s.feed("Y<Esc>");
    assert_eq!(s.text(), "XYtwo");
    s.feed("u");
    assert_eq!(s.text(), "one two");
}

#[test]
fn ctrl_a_ctrl_x_increment_decrement_numbers() {
    // Issue #517: <C-a>/<C-x> were silent no-ops.
    let mut s = shipped("x = 41 + 1");
    s.set_cursor(4);
    s.feed("<C-a>");
    assert_eq!(s.text(), "x = 42 + 1");
    assert_eq!(s.cursor(), 4, "cursor parks on the number");
    s.feed("3<C-x>");
    assert_eq!(s.text(), "x = 39 + 1", "count before the key applies");
    s.feed("u");
    assert_eq!(s.text(), "x = 42 + 1", "one undo step per invocation");

    // Number after the cursor on the same line is found.
    let mut s = shipped("n = 7");
    s.set_cursor(0);
    s.feed("<C-a>");
    assert_eq!(s.text(), "n = 8");

    // No number on the line: text untouched.
    let mut s = shipped("no digits here");
    s.feed("<C-a>");
    assert_eq!(s.text(), "no digits here");

    // Crossing zero, negatives, and width preservation.
    let mut s = shipped("v = 5");
    s.set_cursor(4);
    s.feed("<C-x>");
    assert_eq!(s.text(), "v = 4");
    s.feed("9<C-x>");
    assert_eq!(s.text(), "v = -5");
    let mut s = shipped("v = 099");
    s.set_cursor(4);
    s.feed("<C-a>");
    assert_eq!(s.text(), "v = 100");
    let mut s = shipped("v = -5");
    s.set_cursor(5);
    s.feed("<C-a>");
    assert_eq!(s.text(), "v = -4", "cursor on the digit keeps the sign");
    let mut s = shipped("v = 123");
    s.set_cursor(5);
    s.feed("<C-a>");
    assert_eq!(
        s.text(),
        "v = 124",
        "cursor mid-number edits the whole number"
    );
    let mut s = shipped("v = 3-5");
    s.set_cursor(6);
    s.feed("<C-a>");
    assert_eq!(
        s.text(),
        "v = 3-6",
        "a digit before '-' means subtraction, not a sign"
    );

    // Hex (prefix + case + width) and octal (leading zero).
    let mut s = shipped("m = 0x0f");
    s.set_cursor(4);
    s.feed("<C-a>");
    assert_eq!(s.text(), "m = 0x10");
    let mut s = shipped("m = 0XAB");
    s.set_cursor(4);
    s.feed("<C-a>");
    assert_eq!(s.text(), "m = 0XAC");
    let mut s = shipped("m = 010");
    s.set_cursor(4);
    s.feed("<C-a>");
    assert_eq!(s.text(), "m = 011", "leading-zero stays octal");
    s.feed("<C-x>");
    assert_eq!(s.text(), "m = 010");
    s.feed("8<C-a>");
    assert_eq!(s.text(), "m = 020");

    // Visual: every selected line's first number moves together,
    // as one undo step, and Visual is exited.
    let mut s = shipped("a = 1\nb = 2\nc = 3");
    s.feed("Vj");
    s.feed("<C-a>");
    assert_eq!(s.text(), "a = 2\nb = 3\nc = 3");
    assert_eq!(s.mode(), Mode::Normal);
    s.feed("u");
    assert_eq!(s.text(), "a = 1\nb = 2\nc = 3");

    // Dot-repeat reapplies at the next number.
    let mut s = shipped("x = 10\ny = 20");
    s.set_cursor(4);
    s.feed("<C-a>");
    s.feed("j.");
}

#[test]
fn brace_text_objects_big_b_stays_braces_under_shipped_mini_ai() {
    // Issue #516: with `set mini-ai` shipped, `ib`/`ab` mean any
    // bracket, but the classic `iB`/`aB` must remain the brace
    // objects (they silently cancelled before).
    let mut s = shipped("a { b c } d");
    s.set_cursor(5);
    s.feed("ciB");
    assert_eq!(s.text(), "a {} d", "ciB clears the brace interior");
    s.feed("x<Esc>");
    assert_eq!(s.text(), "a {x} d");

    let mut s = shipped("a { b c } d");
    s.set_cursor(5);
    s.feed("daB");
    assert_eq!(s.text(), "a  d", "daB removes braces too");

    let mut s = shipped("f(a, {b, c}) g");
    s.set_cursor(8);
    s.feed("diB");
    assert_eq!(s.text(), "f(a, {}) g", "iB is braces, not any-bracket");

    // Visual form selects the brace interior, in both mini-ai modes.
    let mut s = shipped("a { b c } d");
    s.set_cursor(5);
    s.feed("viB");
    assert_eq!(s.visual_selections(), vec![3..8]);

    let mut s = VimState::new("a { b c } d");
    s.set_cursor(5);
    s.feed("diB");
    assert_eq!(s.text(), "a {} d", "iB works with mini-ai off too");

    // Dot-repeat of a brace-object change replays as i{.
    let mut s = shipped("{a} {b} {c}");
    s.set_cursor(1);
    s.feed("ciBX<Esc>");
    s.set_cursor(5);
    s.feed(".");
    assert_eq!(s.text(), "{X} {X} {c}");
}

#[test]
fn ex_move_copy_yank_through_state() {
    // Issue #525: :move/:copy/:yank used to be E492.
    let mut s = shipped("l1\nl2\nl3\nl4");
    s.feed(":m .+1<CR>");
    assert_eq!(s.text(), "l2\nl1\nl3\nl4");
    s.feed("u");
    assert_eq!(s.text(), "l1\nl2\nl3\nl4", "one undo step");

    let mut s = shipped("l1\nl2\nl3\nl4");
    s.feed(":1t3<CR>");
    assert_eq!(s.text(), "l1\nl2\nl3\nl1\nl4");

    // :y fills the unnamed register linewise without editing.
    let mut s = shipped("l1\nl2\nl3");
    s.feed(":2y<CR>");
    assert_eq!(s.text(), "l1\nl2\nl3");
    s.feed("Gp");
    assert_eq!(s.text(), "l1\nl2\nl3\nl2");

    // Moving into itself reports E134 and changes nothing.
    let mut s = shipped("l1\nl2\nl3");
    let fx = s.feed(":2,3m2<CR>");
    assert_eq!(s.text(), "l1\nl2\nl3");
    assert!(
        messages(&fx).iter().any(|m| m.starts_with("E134")),
        "{fx:?}"
    );
}

#[test]
fn gcc_is_noop_in_json_files() {
    // Issue #533: JSON has no comments, so gcc must not insert
    // `//`. The derivation is by file name; an explicit
    // commentstring still wins.
    let mut s = shipped("{\"a\": 1}");
    s.set_filename("data.json");
    assert_eq!(s.commentstring(), "");
    s.feed("gcc");
    assert_eq!(s.text(), "{\"a\": 1}");
    assert_eq!(s.cursor(), 0);

    // Java (Will's AoC files) still toggles `//`.
    let mut s = shipped("int x = 1;");
    s.set_filename("Day01.java");
    s.feed("gcc");
    assert_eq!(s.text(), "// int x = 1;");
    s.feed("gcc");
    assert_eq!(s.text(), "int x = 1;");

    // An explicit empty commentstring is inactive too, and an
    // explicit non-empty one overrides the JSON derivation.
    let mut s = shipped("{\"a\": 1}");
    s.set_filename("data.json");
    s.set_commentstring("// %s");
    s.feed("gcc");
    assert_eq!(s.text(), "// {\"a\": 1}");
}

#[test]
fn jump_list_ctrl_o_ctrl_i_and_search_landings() {
    // Issue #520: <C-o>/<C-i> moved nothing (no list was recorded).
    let text: Vec<String> = (0..30).map(|i| format!("line{i} xx")).collect();
    let text = text.join("\n");
    let last_line_start = text.rfind('\n').unwrap() + 1;

    let mut s = shipped(&text);
    s.feed("G");
    assert_eq!(s.cursor(), last_line_start);
    assert_eq!(s.jump_positions(), &[0], "G records its origin");
    s.feed("<C-o>");
    assert_eq!(s.cursor(), 0, "<C-o> jumps back");
    s.feed("<C-i>");
    assert_eq!(s.cursor(), last_line_start, "<C-i> jumps forward");
    s.feed("<C-o>");
    s.feed("<Tab>");
    assert_eq!(s.cursor(), last_line_start, "Tab is <C-i> in Normal");

    // Counts walk multiple entries.
    let mut s = shipped(&text);
    s.feed("10jG");
    s.feed("gg");
    assert_eq!(s.cursor(), 0);
    s.feed("2<C-o>");
    assert_eq!(
        s.cursor(),
        text.find("line10").unwrap(),
        "two jumps back: gg origin (last line), then G origin (line 10)"
    );
    s.feed("2<C-i>");
    assert_eq!(s.cursor(), 0);

    // A new jump mid-history truncates the forward entries.
    let mut s = shipped(&text);
    s.feed("G");
    s.feed("<C-o>");
    s.feed("5jG");
    s.feed("<C-i>");
    assert_eq!(
        s.cursor(),
        last_line_start,
        "forward history was truncated by the new jump"
    );

    // Search landings record their origin; n records again.
    let mut s = shipped("alpha beta gamma beta delta");
    s.feed("/beta<CR>");
    assert_eq!(s.cursor(), 6);
    s.feed("<C-o>");
    assert_eq!(s.cursor(), 0, "back to the search origin");
    s.feed("<C-i>");
    assert_eq!(s.cursor(), 6);
    s.feed("n");
    assert_eq!(s.cursor(), 17);
    s.feed("<C-o>");
    assert_eq!(s.cursor(), 6, "n recorded its own origin");

    // Empty list: no-op, no panic.
    let mut s = shipped("abc");
    s.feed("<C-o><C-i>");
    assert_eq!(s.cursor(), 0);
}

#[test]
fn change_list_g_semicolon_g_comma() {
    // Issue #520: g;/g, moved nothing (no list was recorded).
    let mut s = shipped("aaa bbb\nccc ddd\neee fff");
    s.feed("dw");
    assert_eq!(s.text(), "bbb\nccc ddd\neee fff");
    assert_eq!(s.change_positions(), &[0], "dw recorded at its start");
    s.feed("j");
    s.feed("g;");
    assert_eq!(s.cursor(), 0, "g; returns to the last change");
    s.feed("g,");
    assert_eq!(s.cursor(), 4, "g, returns forward (start of line 2) ");

    // Insert sessions record once, at the session start.
    s.feed("G");
    s.feed("i");
    let line3_start = s.text().rfind('\n').unwrap() + 1;
    s.feed("XYZ<Esc>");
    s.feed("gg");
    s.feed("g;");
    assert_eq!(
        s.cursor(),
        line3_start,
        "insert session recorded at its start"
    );
    s.feed("g,");
    assert_eq!(
        s.cursor(),
        0,
        "forward returns to the pre-gg present position"
    );

    // Two edits: g; steps back through both, counts included.
    let mut s = shipped("one two\nthree four");
    s.feed("dw");
    s.feed("j");
    s.feed("dw");
    s.feed("gg");
    s.feed("2g;");
    assert_eq!(s.cursor(), 0, "two changes back lands on the first edit");
    s.feed("g;");
    assert_eq!(s.cursor(), 0, "already at the oldest change: no-op");

    // Empty list: no-op.
    let mut s = shipped("abc");
    s.feed("g;g,");
    assert_eq!(s.cursor(), 0);
}

#[test]
fn ctrl_w_o_equalize_and_friends() {
    // Issue #521: <C-w>o/= and the resize/move subcommands were
    // silently swallowed.
    let mut s = shipped("hello");
    assert_eq!(commands(&s.feed("<C-w>o")), vec!["window.closeOthers"]);
    assert_eq!(commands(&s.feed("<C-w>=")), vec!["window.equalizeSizes"]);
    assert_eq!(commands(&s.feed("<C-w>p")), vec!["window.focusPrevious"]);
    // <C-w><C-h> is <C-w>h.
    assert_eq!(commands(&s.feed("<C-w><C-h>")), vec!["window.focusLeft"]);
    assert_eq!(commands(&s.feed("<C-w><C-w>")), vec!["window.cycleFocus"]);
    // Existing subcommands unchanged.
    assert_eq!(commands(&s.feed("<C-w>s")), vec!["window.splitBelow"]);
    assert_eq!(commands(&s.feed("<C-w>c")), vec!["window.close"]);

    // Move/rotate/resize subcommands report instead of vanishing.
    for (keys, title) in [
        ("<C-w>H", "Move Split"),
        ("<C-w>J", "Move Split"),
        ("<C-w>r", "Rotate Splits"),
        ("<C-w>x", "Exchange Splits"),
        ("<C-w>t", "Open Tab"),
        ("<C-w>+", "Resize Split"),
        ("<C-w>-", "Resize Split"),
        ("<C-w>_", "Resize Split"),
        ("<C-w>|", "Resize Split"),
    ] {
        let mut s = shipped("hello");
        let fx = s.feed(keys);
        assert!(commands(&fx).is_empty(), "{keys}: {fx:?}");
        assert_eq!(
            messages(&fx),
            vec![format!("Not available yet: {title}")],
            "{keys}"
        );
    }

    // The new command ids are registered shell specs.
    let specs = kestrel_vim::keymap_vim::ideavim_command_specs();
    for id in [
        "window.closeOthers",
        "window.equalizeSizes",
        "window.focusPrevious",
    ] {
        assert!(specs.iter().any(|sp| sp.id == id && !sp.stub), "{id}");
    }
}

#[test]
fn screen_motions_and_z_scroll() {
    // Issue #528: `M` never moved (no viewport-top state), and
    // `H`/`L` only did anything via the shipped tab remaps.
    let text = vec!["xx"; 30].join("\n");

    // Plain state (no config): H/M/L measure from the viewport.
    let mut s = VimState::new(&text);
    s.set_page_lines(10);
    s.set_viewport_top(10);
    s.set_cursor(45); // line 15
    s.feed("H");
    assert_eq!(s.cursor(), 30, "top line 10");
    s.feed("M");
    assert_eq!(s.cursor(), 45, "middle line 15");
    s.feed("L");
    assert_eq!(s.cursor(), 57, "bottom line 19");
    s.feed("2H");
    assert_eq!(s.cursor(), 33, "one below the top");
    s.feed("2L");
    assert_eq!(s.cursor(), 54, "one above the bottom");
    assert!(s.jump_positions().contains(&45), "H/M/L are jumps");

    // Operator form is exclusive toward the screen line.
    let mut s = VimState::new(&text);
    s.set_page_lines(10);
    s.set_viewport_top(10);
    s.set_cursor(45);
    s.feed("dH");
    assert_eq!(s.text().lines().count(), 25);
    assert_eq!(s.cursor(), 30);

    // zt/zz/zb reposition the viewport around the cursor line.
    let mut s = shipped(&text);
    s.set_cursor(45); // line 15, page height still the default 10
    s.feed("zz");
    assert_eq!(s.viewport_top(), 10);
    s.feed("zt");
    assert_eq!(s.viewport_top(), 15);
    s.feed("zb");
    assert_eq!(s.viewport_top(), 6);

    // Under Will's shipped config `H` is the tab mapping, which
    // still wins over the raw screen motion.
    let mut s = shipped(&text);
    assert_eq!(commands(&s.feed("H")), vec!["buffer.previousTab"]);
    assert_eq!(commands(&s.feed("L")), vec!["buffer.nextTab"]);
}

#[test]
fn ctrl_e_ctrl_y_scroll_and_scrolloff_context() {
    // Issue #632: `<C-e>`/`<C-y>` were no-ops and the shipped
    // `scrolloff=4` was never honoured. Probes: page height 10,
    // 30 lines of "xx" (line i starts at char 3*i).
    let text = vec!["xx"; 30].join("\n");

    // `<C-e>` scrolls the top by count (default 1); the cursor is
    // dragged only when the scroll would push it out of the window.
    let mut s = shipped(&text);
    s.set_page_lines(10);
    s.set_cursor(15); // line 5
    s.feed("<C-e>");
    assert_eq!((s.viewport_top(), s.cursor()), (1, 15));
    s.feed("3<C-e>");
    assert_eq!((s.viewport_top(), s.cursor()), (4, 15));
    s.feed("<C-e>");
    assert_eq!(
        (s.viewport_top(), s.cursor()),
        (5, 15),
        "at the new top edge"
    );
    s.feed("<C-e>");
    assert_eq!(
        (s.viewport_top(), s.cursor()),
        (6, 18),
        "pushed onto the new top line, same column"
    );

    // `<C-y>` mirrors it upward, clamping at the top of the buffer.
    let mut s = shipped(&text);
    s.set_page_lines(10);
    s.set_viewport_top(10);
    s.set_cursor(45); // line 15, the window's bottom line
    s.feed("<C-y>");
    assert_eq!((s.viewport_top(), s.cursor()), (9, 45));
    s.feed("5<C-y>");
    assert_eq!(
        (s.viewport_top(), s.cursor()),
        (4, 39),
        "pushed onto the new bottom line 13"
    );
    s.feed("99<C-y>");
    assert_eq!((s.viewport_top(), s.cursor()), (0, 27), "clamped at line 0");

    // `<C-e>` clamps at the buffer's last line, dragging the cursor.
    let mut s = shipped(&text);
    s.set_page_lines(10);
    s.feed("99<C-e>");
    assert_eq!((s.viewport_top(), s.cursor()), (29, 87));

    // Visual mode scrolls the same way, extending the selection head.
    let mut s = shipped(&text);
    s.set_page_lines(10);
    s.set_cursor(15); // line 5
    s.feed("v6<C-e>");
    assert_eq!((s.viewport_top(), s.cursor()), (6, 18));
    assert_eq!(s.mode(), Mode::Visual);

    // Cursor motions keep the shipped `scrolloff=4` context: the
    // viewport scrolls just enough, in both directions.
    let mut s = shipped(&text);
    s.set_page_lines(10);
    assert_eq!(s.options().scrolloff, 4);
    s.feed("15j");
    assert_eq!(
        (s.viewport_top(), s.cursor()),
        (10, 45),
        "line 15 with 4 lines below (bottom 19)"
    );
    s.feed("5k");
    assert_eq!(
        (s.viewport_top(), s.cursor()),
        (6, 30),
        "line 10 with 4 lines above"
    );
    s.feed("j");
    assert_eq!(
        (s.viewport_top(), s.cursor()),
        (6, 33),
        "within context: no scroll"
    );
    s.feed("2j");
    assert_eq!(
        (s.viewport_top(), s.cursor()),
        (8, 39),
        "line 13 needs 4 below (bottom 17)"
    );

    // `G` clamps to the last full page; `gg` returns to the top.
    let mut s = shipped(&text);
    s.set_page_lines(10);
    s.feed("G");
    assert_eq!((s.viewport_top(), s.cursor()), (20, 87));
    s.feed("gg");
    assert_eq!((s.viewport_top(), s.cursor()), (0, 0));

    // Even with `scrolloff=0` (plain state) a motion that leaves
    // the window scrolls it back into view.
    let mut s = VimState::new(&text);
    s.set_page_lines(10);
    s.feed("G");
    assert_eq!((s.viewport_top(), s.cursor()), (20, 87));
}

#[test]
fn tag_text_objects_through_state() {
    // Issue #524: `it`/`at` did not exist — `dit` was a no-op and
    // `vit` selected only the cursor character.
    let text = "<div><p>hello</p><p>bye</p></div>";
    let hello = text.find("hello").unwrap();

    // Inner: contents of the innermost enclosing pair.
    let mut s = shipped(text);
    s.set_cursor(hello);
    s.feed("dit");
    assert_eq!(s.text(), "<div><p></p><p>bye</p></div>");

    // Outer: the pair including its tags.
    let mut s = shipped(text);
    s.set_cursor(hello);
    s.feed("dat");
    assert_eq!(s.text(), "<div><p>bye</p></div>");

    // Visual inner selection.
    let mut s = shipped(text);
    s.set_cursor(hello);
    s.feed("vit");
    assert_eq!(s.visual_selections(), vec![hello..hello + 5]);

    // Same-name nesting: count expands to the outer pair.
    let nested = "<div><div>x</div></div>";
    let mut s = shipped(nested);
    s.set_cursor(nested.find('x').unwrap());
    s.feed("d2it");
    assert_eq!(s.text(), "<div></div>");
    let mut s = shipped(nested);
    s.set_cursor(nested.find('x').unwrap());
    s.feed("cit");
    s.feed("y<Esc>");
    assert_eq!(s.text(), "<div><div>y</div></div>");

    // Cursor on the open tag itself still selects its contents.
    let mut s = shipped(text);
    s.set_cursor(6); // inside the first `<p>`
    s.feed("dit");
    assert_eq!(s.text(), "<div><p></p><p>bye</p></div>");

    // Attributes (including `>` inside quotes) and self-closing
    // tags do not confuse the pairing.
    let attr = "<a href=\"x>y\">text</a>";
    let mut s = shipped(attr);
    s.set_cursor(attr.find("text").unwrap());
    s.feed("dit");
    assert_eq!(s.text(), "<a href=\"x>y\"></a>");
    // `<br/>` never pairs: from `x` the innermost pair is the div,
    // whose inner content includes the self-closing tag.
    let selfclose = "<div><br/>x</div>";
    let mut s = shipped(selfclose);
    s.set_cursor(selfclose.find('x').unwrap());
    s.feed("dit");
    assert_eq!(s.text(), "<div></div>");

    // Multiline pair, and no-tag failure leaves the buffer alone.
    let multi = "<div>\n  <p>hi</p>\n</div>";
    let mut s = shipped(multi);
    s.set_cursor(multi.find("hi").unwrap());
    s.feed("dit");
    assert_eq!(s.text(), "<div>\n  <p></p>\n</div>");
    let mut s = shipped("plain text");
    s.set_cursor(2);
    s.feed("dit");
    assert_eq!(s.text(), "plain text");
}

#[test]
fn block_motions_through_state() {
    // Issue #523: `[[`/`]]`/`][`/`[]`/`[{`/`]}` were silent no-ops.
    let text = "{\n  a;\n  if {\n    b;\n  }\n}\n{\n  c;\n}";
    let mut s = shipped(text);
    s.feed("]]");
    assert_eq!(s.cursor(), 27);
    assert_eq!(s.jump_positions(), &[0], "]] is a jump motion");
    s.feed("]]");
    assert_eq!(s.cursor(), 27, "no further open-brace line: stays put");
    s.feed("[[");
    assert_eq!(s.cursor(), 0);
    s.feed("][");
    assert_eq!(s.cursor(), 25);
    s.feed("[]");
    assert_eq!(s.cursor(), 25, "no earlier close-brace line: stays put");

    // Unmatched-brace motions land on the brace itself.
    let mut s = shipped(text);
    s.set_cursor(16);
    s.feed("[{");
    assert_eq!(s.cursor(), 12);
    s.feed("]}");
    assert_eq!(s.cursor(), 23);

    // Operator form is exclusive toward the target line start
    // (the nearest `{` line above the last line is @27).
    let mut s = shipped(text);
    s.set_cursor(34);
    s.feed("d[[");
    assert_eq!(s.text(), "{\n  a;\n  if {\n    b;\n  }\n}\n}");

    // Shipped `[b`/`]d` mappings still win over the raw brackets.
    let mut s = shipped(text);
    assert_eq!(commands(&s.feed("[b")), vec!["buffer.previousTab"]);
    assert_eq!(commands(&s.feed("]b")), vec!["buffer.nextTab"]);
}

#[test]
fn gq_operator_formats_via_lsp_command() {
    // Issue #529: `gq` was swallowed whole, and `gqip` typed the
    // `p` into the buffer as text.
    let mut s = shipped("one two three");
    let fx = s.feed("gqip");
    assert_eq!(commands(&fx), vec!["lsp.format"]);
    assert_eq!(s.text(), "one two three", "no leaked motion characters");
    assert_eq!(s.mode(), Mode::Normal);

    // Linewise doubling, word motion, and to-end-of-buffer.
    let mut s = shipped("l1\nl2\nl3");
    assert_eq!(commands(&s.feed("gqq")), vec!["lsp.format"]);
    assert_eq!(s.text(), "l1\nl2\nl3");
    let mut s = shipped("one two three");
    assert_eq!(commands(&s.feed("gqiw")), vec!["lsp.format"]);
    let mut s = shipped("one two\nthree four");
    assert_eq!(commands(&s.feed("gqG")), vec!["lsp.format"]);
    assert_eq!(s.text(), "one two\nthree four");

    // A count still emits exactly one format command.
    let mut s = shipped("l1\nl2\nl3");
    assert_eq!(commands(&s.feed("2gqq")), vec!["lsp.format"]);

    // Visual `gq` formats the selection and returns to Normal.
    let mut s = shipped("one two three");
    let fx = s.feed("viwgq");
    assert_eq!(commands(&fx), vec!["lsp.format"]);
    assert_eq!(s.mode(), Mode::Normal);
    assert_eq!(s.text(), "one two three");

    // Escape cancels the pending operator: no format, and the
    // next key is a plain motion again.
    let mut s = shipped("one two three");
    s.feed("gq");
    s.feed("<Esc>");
    let fx = s.feed("w");
    assert!(commands(&fx).is_empty(), "{fx:?}");
    assert_eq!(s.cursor(), 4);
    assert_eq!(s.text(), "one two three");
}

#[test]
fn equal_operator_formats_via_lsp_command() {
    // Issue #631: `=` copied the line above's indent (`=ip`
    // de-indented `x=1;` to column 0). Like `gq` (#529) it now
    // emits `lsp.format` and changes no engine text.
    let text = "void f() {\n        x=1;\n        y=2;\n}";
    let mut s = shipped(text);
    s.feed("j");
    let fx = s.feed("=ip");
    assert_eq!(commands(&fx), vec!["lsp.format"]);
    assert_eq!(s.text(), text, "no copy-indent approximation");
    assert_eq!(s.mode(), Mode::Normal);

    // Doubled `==`, a count, and a motion to end of buffer.
    let mut s = shipped(text);
    assert_eq!(commands(&s.feed("j==")), vec!["lsp.format"]);
    assert_eq!(s.text(), text);
    let mut s = shipped("l1\nl2\nl3");
    assert_eq!(commands(&s.feed("2==")), vec!["lsp.format"]);
    assert_eq!(s.text(), "l1\nl2\nl3");
    let mut s = shipped(text);
    assert_eq!(commands(&s.feed("gg=G")), vec!["lsp.format"]);
    assert_eq!(s.text(), text);
    let mut s = shipped("one two three");
    assert_eq!(commands(&s.feed("=iw")), vec!["lsp.format"]);
    assert_eq!(s.text(), "one two three");

    // Visual `=` (char and line) formats and returns to Normal.
    let mut s = shipped("one two three");
    let fx = s.feed("viw=");
    assert_eq!(commands(&fx), vec!["lsp.format"]);
    assert_eq!(s.mode(), Mode::Normal);
    assert_eq!(s.text(), "one two three");
    let mut s = shipped(text);
    let fx = s.feed("Vj=");
    assert_eq!(commands(&fx), vec!["lsp.format"]);
    assert_eq!(s.mode(), Mode::Normal);
    assert_eq!(s.text(), text);

    // Escape cancels the pending operator: no format.
    let mut s = shipped("one two three");
    s.feed("=");
    s.feed("<Esc>");
    let fx = s.feed("w");
    assert!(commands(&fx).is_empty(), "{fx:?}");
    assert_eq!(s.text(), "one two three");
}

#[test]
fn visual_case_operators_and_gw_format() {
    // Issue #621: Visual `gu`/`gU`/`g~` were silent no-ops (the
    // pending-`g` visual handler only knew `gq`), and `gw` was
    // swallowed so following keys (`i`, `p`) leaked into the buffer
    // as edits. Vim: visual g-case operators case-change the
    // selection; `gw{motion}` formats like `gq`.
    let mut s = shipped("FOO BAR");
    s.feed("viwgu");
    assert_eq!(s.text(), "foo BAR", "visual gu lowercases the selection");
    assert_eq!(s.mode(), Mode::Normal, "visual gu exits Visual");

    let mut s = shipped("foo bar");
    s.feed("viwgU");
    assert_eq!(s.text(), "FOO bar");
    assert_eq!(s.mode(), Mode::Normal);

    let mut s = shipped("fOO");
    s.feed("vllg~");
    assert_eq!(s.text(), "Foo", "visual g~ toggles case");
    assert_eq!(s.mode(), Mode::Normal);

    // The g-prefix forms repeat as one undo step like the plain ones.
    let mut s = shipped("FOO");
    s.feed("viwgu");
    s.feed("u");
    assert_eq!(s.text(), "FOO");

    // `gw` formats exactly like `gq` (#529/#564): no leaked letters.
    let mut s = shipped("one two three");
    let fx = s.feed("gwip");
    assert_eq!(commands(&fx), vec!["lsp.format"]);
    assert_eq!(s.text(), "one two three", "no leaked motion characters");
    assert_eq!(s.mode(), Mode::Normal);

    let mut s = shipped("l1\nl2\nl3");
    assert_eq!(
        commands(&s.feed("gww")),
        vec!["lsp.format"],
        "gw doubles like gqq"
    );

    // Visual `gw` formats the selection and returns to Normal.
    let mut s = shipped("one two three");
    let fx = s.feed("viwgw");
    assert_eq!(commands(&fx), vec!["lsp.format"]);
    assert_eq!(s.mode(), Mode::Normal);
    assert_eq!(s.text(), "one two three");
}

#[test]
fn sentence_motions_through_state() {
    // Issue #522: `(` and `)` were silent no-ops (the `is`/`as`
    // text objects existed, the motions did not).
    let text = "One two. Three four! Five six? Seven eight";
    let mut s = shipped(text);
    s.feed(")");
    assert_eq!(s.cursor(), 9);
    s.feed(")");
    assert_eq!(s.cursor(), 21);
    s.feed("(");
    assert_eq!(s.cursor(), 9);
    assert_eq!(
        s.jump_positions(),
        &[0, 9, 21],
        "sentence motions are jumps"
    );
    s.feed("<C-o>");
    assert_eq!(s.cursor(), 21, "<C-o> returns along the jump list");

    // Counts.
    let mut s = shipped(text);
    s.feed("2)");
    assert_eq!(s.cursor(), 21);

    // Operators: exclusive in both directions.
    let mut s = shipped(text);
    s.feed("d)");
    assert_eq!(s.text(), "Three four! Five six? Seven eight");
    let mut s = shipped(text);
    s.set_cursor(22);
    s.feed("d(");
    assert_eq!(s.text(), "One two. Three four! ive six? Seven eight");

    // Visual extension.
    let mut s = shipped(text);
    s.feed("v)");
    assert_eq!(s.visual_selections(), vec![0..10]);
}

#[test]
fn ideajoin_strips_trailing_blanks_on_join() {
    // Issue #527: the shipped config sets `ideajoin`, so J must
    // strip trailing blanks like IDEA instead of keeping them
    // Vim-style.
    let mut s = shipped("hello   \n   world");
    s.feed("J");
    assert_eq!(s.text(), "hello world");
    assert_eq!(s.cursor(), 5);

    // Counted join strips at every join point (3J = three lines).
    let mut s = shipped("a  \nb \n c");
    s.feed("3J");
    assert_eq!(s.text(), "a b c");

    // gJ keeps no-space behaviour but still strips trailing blanks.
    let mut s = shipped("hello   \nworld");
    s.feed("gJ");
    assert_eq!(s.text(), "helloworld");

    // Without `set ideajoin`, plain Vim behaviour is retained.
    let mut s = VimState::new("hello   \n   world");
    s.feed("J");
    assert_eq!(s.text(), "hello   world");
}

#[test]
fn quote_objects_skip_escaped_quotes_in_java_strings() {
    // Regression (#728): `\"` inside a string literal is content, so
    // ci"/diq from after the escape still select the whole content.
    // Buffer: String s = "a\"b";  (cursor on `b`, char offset 15)
    let mut s = shipped(r#"String s = "a\"b";"#);
    s.set_cursor_exact(15);
    s.feed("ci\"");
    assert_eq!(s.text(), "String s = \"\";");
    assert_eq!(s.mode(), Mode::Insert);

    let mut s = shipped(r#"String s = "a\"b";"#);
    s.set_cursor_exact(15);
    s.feed("diq");
    assert_eq!(s.text(), "String s = \"\";");
}

#[test]
fn gn_motion_count_survives_dot_repeat() {
    // Regression (#731 narrowed by a Vim 9.1 oracle probe): counted
    // gn/gN *step* to the count-th match (the engine already matched
    // Vim there), but dot-repeat dropped a motion-side count:
    // `c2gn` then `n.` changed only the first stepped-to match.
    // Plain state (no incsearch) mirrors the oracle run exactly.
    let mut s = VimState::new("two two two two two\n");
    s.feed("/two<CR>");
    assert_eq!(s.cursor(), 4, "search excludes the at-cursor match");
    s.feed("c2gnXX<Esc>");
    assert_eq!(s.text(), "two two XX two two\n");
    s.feed("n.");
    assert_eq!(
        s.text(),
        "two two XX two XX\n",
        "dot repeats the two-step c2gn"
    );

    // Operator-side count form keeps working the same way.
    let mut s = VimState::new("two two two two two\n");
    s.feed("/two<CR>2cgnXX<Esc>n.");
    assert_eq!(s.text(), "two two XX two XX\n");

    // A second dot repeats two steps again, not four: the recorded
    // multiplied count replaces the motion count on replay, so it
    // never re-multiplies.
    let mut s = VimState::new("two two two two two two two two two\n");
    s.feed("/two<CR>c2gnXX<Esc>n.n.");
    assert_eq!(s.text(), "two two XX two XX two XX two two\n");

    // Delete form: `d2gn` then `n.` steps two again.
    let mut s = VimState::new("two two two two two two two two two\n");
    s.feed("/two<CR>d2gnn.");
    assert_eq!(s.text(), "two two  two  two two two two\n");

    // Empty last pattern: the gn family no-ops and records no dot
    // change to repeat.
    let mut s = VimState::new("two two two\n");
    s.feed("c2gn");
    assert_eq!(s.text(), "two two two\n");
    s.feed(".");
    assert_eq!(s.text(), "two two two\n");
}

#[test]
fn shipped_incsearch_accept_lands_like_plain_search() {
    // Regression (#732): the shipped config sets incsearch, and
    // accepting `/x<CR>` from on top of a match used to land on that
    // same match (inclusive preview), shifting `n`/`3n` by one.
    let mut s = shipped("x x x x x\n");
    s.feed("/x<CR>");
    assert_eq!(s.cursor(), 2);
    s.feed("3n");
    assert_eq!(s.cursor(), 8);
}
