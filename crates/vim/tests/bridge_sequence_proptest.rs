//! Sequence-level robustness property tests for the Vim ↔ Editor bridge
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
//! `@` (macro playback) is excluded from the sampler. Dot-repeat
//! is included: its nesting depth is capped since #391 (the
//! unbounded recursion was #382).

use kestrel_editor::{Editor, EditorCommand};
use kestrel_vim::bridge::VimBridge;
use tear_pbt::prelude::*;

const DOC_TOKENS: &[&str] = &[
    "foo", "bar", "  ", "x = 1;", "\t", "é", "(", ")", "\"q\"", "end",
];

fn doc_strategy() -> Gen<String> {
    gens::tuple((
        gens::vec(gens::constant_from(DOC_TOKENS.iter().copied()), 0..10),
        gens::vec(gens::constant_from(DOC_TOKENS.iter().copied()), 0..10),
    ))
    .map(|(a, b): (Vec<&'static str>, Vec<&'static str>)| format!("{}\n{}", a.concat(), b.concat()))
}

/// One feed = one notation string, as the shell would send it.
fn feed_strategy() -> Gen<&'static str> {
    gens::constant_from(vec![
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
        // Undo/redo (vim-side) and dot-repeat (depth-capped, #391).
        "u",
        "<C-R>",
        ".",
        "3.",
        "dw.",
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

fn assert_bridge_invariants(editor: &Editor, bridge: &VimBridge, ctx: &str) -> Result<(), String> {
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

fn run_sequence(doc: &str, feeds: &[String]) -> Result<(), String> {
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

/// Random vim notation over random small documents: bridge
/// texts/cursors stay in sync and in bounds, and the editor
/// undo history round-trips to the original / tip texts.
#[test]
fn random_vim_feeds_keep_bridge_invariants() {
    property(
        gens::tuple((doc_strategy(), gens::vec(feed_strategy(), 0..16))),
        |_cx, (doc, feeds): (String, Vec<&'static str>)| -> Result<(), String> {
            run_sequence(
                &doc,
                &feeds.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            )
        },
    )
    .example(("x = 1;x = 1;é\n".to_string(), vec![":s/x/y/<CR>"]))
    .runs(128)
    .failure_dir("none")
    .check();
}

/// Arbitrary notation strings assembled from a Vim key alphabet:
/// pending operators, counts, visual toggles and partial
/// sequences left open across feeds must still keep the bridge
/// in sync and in bounds. `@` is excluded (see the module
/// docs).
#[test]
fn random_notation_strings_keep_bridge_invariants() {
    let notation = gens::vec(
        gens::vec(
            gens::constant_from(vec![
                'd', 'c', 'y', 'w', 'b', 'e', 'i', 'v', 'V', 'x', 'u', 'p', '2', '0', 'G', 'g',
                'j', 'k', '$', '%', '"', '\'', '(', ')', '<', '>', '~', ':', '/', ' ', '.', '3',
            ]),
            0..6,
        )
        .map(|cs| cs.into_iter().collect::<String>()),
        0..16,
    );
    property(
        gens::tuple((doc_strategy(), notation)),
        |_cx, (doc, feeds): (String, Vec<String>)| -> Result<(), String> {
            run_sequence(&doc, &feeds)
        },
    )
    .runs(128)
    .failure_dir("none")
    .check();
}
