//! Behaviour tests for the shipped default keymaps (issue #53),
//! exercised through the public API exactly as the shell loads them:
//! `assets/keymaps/default.json` (Mac conventions) and the Vim layer
//! in `assets/keymaps/vim.json`.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use kestrel_commands::{
    CommandId, CommandRegistry, Context, DispatchOutcome, KeySequence, Keymap, Keystroke, Layer,
    DEFAULT_KEYMAP_JSON, VIM_KEYMAP_JSON,
};

fn dispatch(keymap: &Keymap, keys: &str, ctx: &Context) -> DispatchOutcome {
    let mut dispatcher = keymap.dispatcher();
    let t0 = Instant::now();
    let mut outcome = DispatchOutcome::Unbound;
    for (i, part) in keys.split_whitespace().enumerate() {
        outcome = dispatcher.dispatch_at(
            &Keystroke::parse(part).unwrap(),
            ctx,
            t0 + Duration::from_millis(10 * i as u64),
        );
    }
    outcome
}

fn bound(id: &str) -> DispatchOutcome {
    DispatchOutcome::Bound(CommandId::new(id))
}

#[test]
fn embedded_assets_load_cleanly_with_expected_counts() {
    let mut keymap = Keymap::new();
    let report = keymap
        .load_json(DEFAULT_KEYMAP_JSON, Layer::Default)
        .unwrap();
    assert!(
        report.is_clean(),
        "default keymap conflicts: {:?}",
        report.conflicts
    );
    assert_eq!(report.added, 27);
    assert_eq!(keymap.binding_count(), 27);

    let report = keymap.load_json(VIM_KEYMAP_JSON, Layer::Default).unwrap();
    assert!(
        report.is_clean(),
        "Vim layer conflicts with defaults: {:?}",
        report.conflicts
    );
    assert_eq!(report.added, 2);
    assert_eq!(keymap.binding_count(), 29);
}

#[test]
fn default_keymap_covers_every_builtin_command() {
    let registry = CommandRegistry::with_defaults();
    let keymap = Keymap::with_defaults();
    assert!(
        keymap.unregistered_commands(&registry).is_empty(),
        "default keymap binds unregistered commands"
    );
    let bound: HashSet<&str> = keymap
        .bindings()
        .iter()
        .map(|b| b.command().as_str())
        .collect();
    for command in registry.iter() {
        if command.id.as_str() == "vim.toNormalMode" {
            continue; // bound by the Vim layer, tested below
        }
        assert!(
            bound.contains(command.id.as_str()),
            "unbound built-in: {}",
            command.id
        );
    }
    // And the Vim command is bound exactly by the Vim layer.
    assert!(!bound.contains("vim.toNormalMode"));
    let vim_keymap = Keymap::with_defaults_and_vim();
    assert!(vim_keymap
        .bindings()
        .iter()
        .any(|b| b.command().as_str() == "vim.toNormalMode"));
    assert!(vim_keymap.unregistered_commands(&registry).is_empty());
}

#[test]
fn no_conflicting_bindings_in_either_layer() {
    // LoadReport.is_clean is the same-layer clash check; also verify
    // pairwise that no two default-layer bindings share a sequence and
    // overlapping predicates for different commands.
    let mut keymap = Keymap::new();
    for (json, name) in [(DEFAULT_KEYMAP_JSON, "default"), (VIM_KEYMAP_JSON, "vim")] {
        let report = keymap.load_json(json, Layer::Default).unwrap();
        assert!(
            report.is_clean(),
            "{name} layer conflicts: {:?}",
            report.conflicts
        );
    }
    let bindings = keymap.bindings();
    for (i, a) in bindings.iter().enumerate() {
        for b in &bindings[i + 1..] {
            if a.sequence() == b.sequence() && a.command() != b.command() {
                assert!(
                    !a.predicate().overlaps(b.predicate()),
                    "conflicting bindings for {}: {} vs {}",
                    a.sequence(),
                    a.command(),
                    b.command()
                );
            }
        }
    }
}

#[test]
fn mac_conventions_dispatch_in_editor() {
    let keymap = Keymap::with_defaults();
    let editor = Context::with("editor");
    for (keys, command) in [
        ("cmd-shift-p", "workbench.showCommands"),
        ("cmd-p", "finder.show"),
        ("cmd-f", "editor.find"),
        ("cmd-g", "editor.findNext"),
        ("cmd-shift-g", "editor.findPrevious"),
        ("cmd-alt-f", "editor.replace"),
        ("ctrl-g", "editor.goToLine"),
        ("cmd-z", "editor.undo"),
        ("cmd-shift-z", "editor.redo"),
        ("cmd-s", "editor.save"),
        ("cmd-alt-s", "editor.saveAll"),
        ("cmd-n", "file.new"),
        ("cmd-a", "editor.selectAll"),
        ("cmd-alt-arrowdown", "editor.addCursorBelow"),
        ("cmd-alt-arrowup", "editor.addCursorAbove"),
        ("cmd-shift-l", "editor.selectAllOccurrences"),
        ("alt-shift-f", "editor.formatDocument"),
        ("cmd-/", "editor.toggleLineComment"),
        ("cmd-r", "tasks.run"),
        ("cmd-w", "workbench.closeTab"),
        ("cmd-alt-]", "workbench.nextTab"),
        ("cmd-alt-[", "workbench.previousTab"),
        ("alt-z", "workbench.toggleWordWrap"),
        ("cmd-k cmd-s", "editor.openKeybindings"),
        ("cmd-k cmd-v", "vim.toggleMode"),
    ] {
        assert_eq!(dispatch(&keymap, keys, &editor), bound(command), "{keys}");
    }
    // Unconditional bindings fire outside the editor too.
    let nowhere = Context::new();
    assert_eq!(
        dispatch(&keymap, "cmd-shift-p", &nowhere),
        bound("workbench.showCommands")
    );
    assert_eq!(dispatch(&keymap, "cmd-p", &nowhere), bound("finder.show"));
    assert_eq!(
        dispatch(&keymap, "cmd-,", &nowhere),
        bound("workbench.showSettings")
    );
    assert_eq!(
        dispatch(&keymap, "cmd-`", &nowhere),
        bound("workbench.toggleTerminal")
    );
    // Editor-gated bindings do not fire without the editor context.
    assert_eq!(
        dispatch(&keymap, "cmd-f", &nowhere),
        DispatchOutcome::Unbound
    );
    assert_eq!(
        dispatch(&keymap, "cmd-r", &nowhere),
        DispatchOutcome::Unbound
    );
}

#[test]
fn vim_layer_exits_non_normal_modes_only() {
    let keymap = Keymap::with_defaults_and_vim();
    for mode in [
        "vim-insert",
        "vim-visual",
        "vim-visual-line",
        "vim-visual-block",
        "vim-replace",
    ] {
        let ctx = Context::from_names(["editor", mode]);
        assert_eq!(
            dispatch(&keymap, "escape", &ctx),
            bound("vim.toNormalMode"),
            "{mode}"
        );
        assert_eq!(
            dispatch(&keymap, "ctrl-[", &ctx),
            bound("vim.toNormalMode"),
            "{mode}"
        );
    }
    // Already normal (or no Vim at all): Escape is not a keymap command.
    let normal = Context::from_names(["editor", "vim-normal"]);
    assert_eq!(
        dispatch(&keymap, "escape", &normal),
        DispatchOutcome::Unbound
    );
    assert_eq!(
        dispatch(&keymap, "escape", &Context::with("editor")),
        DispatchOutcome::Unbound
    );
    // Without the layer loaded, non-normal modes have no exit binding.
    let bare = Keymap::with_defaults();
    let insert = Context::from_names(["editor", "vim-insert"]);
    assert_eq!(dispatch(&bare, "escape", &insert), DispatchOutcome::Unbound);
}

#[test]
fn vim_layer_keeps_command_chords_and_leaves_plain_keys_to_vim() {
    let keymap = Keymap::with_defaults_and_vim();
    // The shell reports `editor` alongside the vim context, so command
    // chords stay live in every Vim mode.
    for mode in ["vim-normal", "vim-insert", "vim-visual"] {
        let ctx = Context::from_names(["editor", mode]);
        assert_eq!(
            dispatch(&keymap, "cmd-p", &ctx),
            bound("finder.show"),
            "{mode}"
        );
        assert_eq!(
            dispatch(&keymap, "cmd-z", &ctx),
            bound("editor.undo"),
            "{mode}"
        );
        assert_eq!(
            dispatch(&keymap, "cmd-r", &ctx),
            bound("tasks.run"),
            "{mode}"
        );
        assert_eq!(
            dispatch(&keymap, "cmd-k cmd-v", &ctx),
            bound("vim.toggleMode"),
            "{mode}"
        );
        // Plain keys are text/motions owned by kestrel-vim: the keymap
        // must not swallow them (counts and operator-pending sequences
        // cannot be expressed as fixed chords).
        for key in ["i", "a", "d", "w", "j", "x"] {
            assert_eq!(
                dispatch(&keymap, key, &ctx),
                DispatchOutcome::Unbound,
                "plain key {key} in {mode} must reach the Vim engine"
            );
        }
    }
}

#[test]
fn cmd_k_is_a_menu_prefix_not_a_command() {
    // cmd-k prefixes both chords; it must stay pending, never fire
    // (and never time out into a surprise command in normal use).
    let keymap = Keymap::with_defaults();
    let mut dispatcher = keymap.dispatcher();
    let t0 = Instant::now();
    let editor = Context::with("editor");
    assert_eq!(
        dispatcher.dispatch_at(&Keystroke::parse("cmd-k").unwrap(), &editor, t0),
        DispatchOutcome::Pending
    );
    assert_eq!(
        dispatcher.dispatch_at(&Keystroke::parse("cmd-s").unwrap(), &editor, t0),
        bound("editor.openKeybindings")
    );
}

#[test]
fn sequences_in_assets_are_canonical() {
    // Every shipped sequence display-round-trips (the asset is the
    // canonical spelling the shell learns from discoverability).
    for binding in Keymap::with_defaults_and_vim().bindings() {
        let reparsed = KeySequence::parse(&binding.sequence().to_string()).unwrap();
        assert_eq!(&reparsed, binding.sequence());
    }
}
