//! Bridge conformance (issue #205): replay every corpus case
//! through the Vim→Editor bridge (`kestrel-vim::bridge`) key by key
//! and compare buffer/cursor/mode with `VimState` alone over the
//! same keys. The bridge must be a faithful translation — any drift
//! means the editor state the shell displays is not the state the
//! Vim engine computed.

use kestrel_editor::{Editor, EditorCommand, Selection, SelectionSet};
use kestrel_vim::bridge::VimBridge;
use kestrel_vim::state::VimState;
use kestrel_vim_corpus::load_corpus;

/// Commentary/surround/mini-ai/argtextobj are gated on their
/// `set` options since #351 (#462 for argtextobj; off by default);
/// enable them on both sides so the plugin corpus cases exercise
/// the real bridged paths.
fn enable_plugins(vim: &mut VimState) {
    let mut options = vim.options().clone();
    options.commentary = true;
    options.surround = true;
    options.mini_ai = true;
    options.argtextobj = true;
    vim.set_options(options);
}

#[test]
fn bridged_replay_matches_vim_state_alone() {
    let corpus = load_corpus();
    let mut checked = 0usize;
    let mut skipped: Vec<String> = Vec::new();
    for case in &corpus.cases {
        // Reference: VimState alone. A case the engine itself
        // panics on cannot conform; that is a failure, not a skip —
        // the caught panics are asserted empty below (the former
        // `search-dn-001` pin was removed when #229 landed).
        let reference = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut vim = VimState::new(&case.buffer);
            enable_plugins(&mut vim);
            vim.set_cursor(case.cursor);
            for key in &case.keys {
                vim.feed(key);
            }
            vim
        }));
        let vim = match reference {
            Ok(vim) => vim,
            Err(_) => {
                skipped.push(case.id.clone());
                continue;
            }
        };

        // Bridged: editor seeded at the same text/cursor, keys fed
        // through the bridge one token at a time (as a shell sends
        // hardware keys).
        let mut editor = Editor::from_text(&case.buffer);
        let mut set = SelectionSet::default();
        set.add(Selection::cursor(case.cursor));
        editor
            .handle(EditorCommand::SetSelections(set))
            .expect("seed cursor");
        let mut bridge = VimBridge::new(&editor);
        enable_plugins(bridge.vim_mut());
        // Mirror the reference's set_cursor clamp on the seed.
        bridge.vim_mut().set_cursor(case.cursor);
        for key in &case.keys {
            bridge.feed(&mut editor, key);
        }

        assert_eq!(
            editor.buffer().text(),
            vim.text(),
            "case {} buffer drift",
            case.id
        );
        assert_eq!(bridge.mode(), vim.mode(), "case {} mode drift", case.id);
        let heads: Vec<usize> = editor
            .selections()
            .as_slice()
            .iter()
            .map(|s| s.head)
            .collect();
        assert!(
            heads.contains(&vim.cursor()),
            "case {} cursor drift: vim cursor {} not among editor heads {heads:?}",
            case.id,
            vim.cursor()
        );
        checked += 1;
    }
    assert!(checked >= 500, "expected the full corpus, ran {checked}");
    // No case may panic inside VimState alone (#229 fixed the last
    // one, `search-dn-001`); a future panic fails here by id.
    assert!(skipped.is_empty(), "VimState-alone panics: {skipped:?}");
}
