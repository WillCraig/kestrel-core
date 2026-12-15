//! Sequence-level robustness proptests for the Vim ↔ Editor bridge
//! (issue #388).
//!
//! Drives random Vim notation sequences through
//! [`VimBridge::feed`] onto a real [`Editor`] and asserts after
//! every feed:
//!
//! - editor text equals the Vim engine text (the common-prefix/
//!   suffix diff in `apply_vim_to_editor` is exact);
//! - the Vim cursor and every editor selection stay in bounds;
//! - selections stay sorted/non-overlapping.
//!
//! At the end, editor-side undo-all must restore the original text
//! and redo-all must reproduce the tip text: every bridged feed is
//! recorded as editor transaction(s), vim-mode undo (`u`) included
//! (it arrives as its own diff transaction).
//!
//! `.` (dot-repeat) and `@` (macro playback) are excluded from the
//! sampler: unbounded dot-repeat nesting is a known, already-filed
//! stack-overflow bug (#382) — including it here would abort the
//! test process rather than fail an assertion.

use kestrel_editor::{Editor, EditorCommand};
use kestrel_vim::bridge::VimBridge;
use proptest::prelude::*;

const DOC_TOKENS: &[&str] = &[
    "foo", "bar", "  ", "x = 1;", "\t", "é", "(", ")", "\"q\"", "end",
];

fn doc_strategy() -> impl Strategy<Value = String> {
    (
        prop::collection::vec(
            prop::sample::select(DOC_TOKENS.iter().copied().collect::<Vec<_>>()),
            0..10,
        ),
        prop::collection::vec(
            prop::sample::select(DOC_TOKENS.iter().copied().collect::<Vec<_>>()),
            0..10,
        ),
    )
        .prop_map(|(a, b)| format!("{}\n{}", a.join(""), b.join("")))
}

/// One feed = one notation string, as the shell would send it.
fn feed_strategy() -> impl Strategy<Value = &'static str> {
    prop::sample::select(vec![
        // Motions and counts.
        "w",
        "b",
        "e",
        "W",
        "B",
        "E",
        "h",
        "l",
        "j",
        "k",
        "0",
        "$",
        "^",
        "gg",
        "G",
        "2w",
        "3j",
        "fx",
        "Fx",
        "tx",
        "Tx",
        ";",
        ",",
        "H",
        "M",
        "L",
        "%",
        "gj",
        "gk",
        // Operators / text objects / registers.
        "dw",
        "cw",
        "dd",
        "cc",
        "yy",
        "yw",
        "p",
        "P",
        "x",
        "X",
        "D",
        "C",
        "s",
        "S",
        "ciw",
        "diw",
        "yiw",
        "caw",
        "daw",
        "va(",
        "vi\"",
        "da(",
        "ci\"",
        ">>",
        "<<",
        "gUw",
        "guw",
        "~",
        "r z",
        "J",
        "o",
        "O",
        // Visual / block / select.
        "v",
        "V",
        "<C-V>",
        "vd",
        "vy",
        "vc",
        "Vj>",
        "vll",
        "<Esc>",
        "<C-G>",
        "gh",
        // Insert-mode entries and typing.
        "i",
        "a",
        "A",
        "I",
        "ihello<Esc>",
        "aXY<Esc>",
        "oNew line<Esc>",
        "cwZ<Esc>",
        "é",
        // Undo/redo (vim-side).
        "u",
        "<C-R>",
        // Search and substitute.
        "/foo<CR>",
        "?bar<CR>",
        "n",
        "N",
        "*",
        ":%s/foo/BAZ/g<CR>",
        ":s/x/y/<CR>",
        ":noh<CR>",
        // Plugins.
        "gcc",
        "gcw",
        "Vgc",
        "ysa\"",
        "ds\"",
        "cs\"'",
        "S(",
        // Misc modes.
        "R",
        "<C-W>",
        "<C-U>",
    ])
}

fn assert_bridge_invariants(
    editor: &Editor,
    bridge: &VimBridge,
    ctx: &str,
) -> Result<(), TestCaseError> {
    prop_assert_eq!(
        editor.buffer().text(),
        bridge.vim().text(),
        "{}: editor text diverged from vim text",
        ctx
    );
    let len = editor.buffer().len_chars();
    prop_assert!(
        bridge.vim().cursor() <= len,
        "{}: vim cursor {} out of bounds for len {}",
        ctx,
        bridge.vim().cursor(),
        len
    );
    let mut prev_end: Option<usize> = None;
    for sel in editor.selections().as_slice() {
        prop_assert!(
            sel.anchor <= len && sel.head <= len,
            "{}: selection {:?} out of bounds for len {}",
            ctx,
            sel,
            len
        );
        if let Some(pe) = prev_end {
            prop_assert!(
                sel.start() > pe,
                "{}: selections not strictly separated",
                ctx
            );
        }
        prev_end = Some(sel.end());
    }
    Ok(())
}

fn run_sequence(doc: &str, feeds: &[String]) -> Result<(), TestCaseError> {
    let mut editor = Editor::new(kestrel_editor::Buffer::from_text(doc));
    let mut bridge = VimBridge::new(&editor);
    for (i, keys) in feeds.iter().enumerate() {
        bridge.feed(&mut editor, keys);
        assert_bridge_invariants(&editor, &bridge, &format!("feed {i}: {keys:?}"))?;
    }

    // Editor-side undo-all / redo-all over the bridged transactions.
    editor.flush_undo_group();
    while editor.can_redo() {
        editor.handle(EditorCommand::Redo).unwrap();
    }
    assert_bridge_invariants(&editor, &bridge, "pre-undo-all")?;
    let tip_text = editor.buffer().text();

    let mut guard = 0usize;
    while editor.can_undo() {
        editor.handle(EditorCommand::Undo).unwrap();
        guard += 1;
        prop_assert!(guard <= 10_000, "undo-all did not terminate");
        let len = editor.buffer().len_chars();
        for sel in editor.selections().as_slice() {
            prop_assert!(sel.anchor <= len && sel.head <= len, "undo-all bounds");
        }
    }
    prop_assert_eq!(
        editor.buffer().text(),
        doc.to_owned(),
        "editor undo-all must restore the original text"
    );

    let mut guard = 0usize;
    while editor.can_redo() {
        editor.handle(EditorCommand::Redo).unwrap();
        guard += 1;
        prop_assert!(guard <= 10_000, "redo-all did not terminate");
    }
    prop_assert_eq!(
        editor.buffer().text(),
        tip_text,
        "editor redo-all must reproduce the tip text"
    );
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    /// Random vim notation over random small documents: bridge
    /// texts/cursors stay in sync and in bounds, and the editor
    /// undo history round-trips to the original / tip texts.
    #[test]
    fn random_vim_feeds_keep_bridge_invariants(
        doc in doc_strategy(),
        feeds in prop::collection::vec(feed_strategy(), 0..16),
    ) {
        run_sequence(&doc, &feeds.iter().map(|s| s.to_string()).collect::<Vec<_>>())?;
    }

    /// Arbitrary notation strings assembled from a Vim key alphabet:
    /// pending operators, counts, visual toggles and partial
    /// sequences left open across feeds must still keep the bridge
    /// in sync and in bounds. `.` and `@` are excluded (see the
    /// module docs, #382).
    #[test]
    fn random_notation_strings_keep_bridge_invariants(
        doc in doc_strategy(),
        feeds in prop::collection::vec(
            prop::collection::vec(
                prop::sample::select(vec![
                    'd', 'c', 'y', 'w', 'b', 'e', 'i', 'v', 'V', 'x', 'u', 'p', '2', '0', 'G', 'g',
                    'j', 'k', '$', '%', '"', '\'', '(', ')', '<', '>', '~', ':', '/', ' ',
                ]),
                0..6,
            ).prop_map(|cs| cs.into_iter().collect::<String>()),
            0..16,
        ),
    ) {
        run_sequence(&doc, &feeds)?;
    }
}
