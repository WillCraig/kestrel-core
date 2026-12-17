//! Cmd-hold discoverability data: the export the shell renders while
//! the user holds Cmd, showing every command's current keybinding.
//!
//! [`discoverability_entries`] turns a [`Keymap`] plus a
//! [`CommandRegistry`] into a flat, sorted list of
//! [`DiscoverabilityEntry`]s — one per (effective) binding of a
//! registered command, grouped by category, then title, then keys.
//! The shell can filter by [`DiscoverabilityEntry::when`] against the
//! active context (show `editor` bindings in the editor, Vim-layer
//! bindings in Vim modes) and render
//! [`DiscoverabilityEntry::keys`] as-is, or format any
//! [`KeySequence`] itself with [`display_sequence`].
//!
//! "Effective" means user-layer duplicates collapse: if the user
//! rebinds the same keys to the same command under the same context,
//! only the user entry is exported. A default binding the user has
//! overridden to a *different* command still appears under its own
//! command — it simply never wins dispatch; the `when` predicate and
//! layer fields let the shell decide whether to show it.
//!
//! ```
//! use kestrel_commands::{
//!     discoverability_entries, CommandRegistry, Keymap,
//! };
//!
//! let registry = CommandRegistry::with_defaults();
//! let keymap = Keymap::with_defaults();
//! let entries = discoverability_entries(&keymap, &registry);
//! let palette = entries
//!     .iter()
//!     .find(|e| e.command.as_str() == "workbench.showCommands")
//!     .expect("palette shortcut is discoverable");
//! assert_eq!(palette.keys, "⌘⇧P");
//! ```

use std::collections::HashMap;

use crate::keymap::{KeySequence, Keymap, Layer};
use crate::registry::{Category, CommandId, CommandRegistry};
use crate::Keystroke;

/// One row of the Cmd-hold discoverability overlay: a command, the
/// keys currently bound to it, and the context it applies in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoverabilityEntry {
    /// The bound command's id.
    pub command: CommandId,
    /// The command's palette title.
    pub title: String,
    /// The command's palette category (the overlay's group heading).
    pub category: Category,
    /// Mac-style display form of the bound sequence, e.g. `⌘⇧P` or
    /// `⌘K ⌘S` (see [`display_sequence`]).
    pub keys: String,
    /// The bound key sequence itself, for shells that format or
    /// match keys differently.
    pub sequence: KeySequence,
    /// Context predicate the binding applies under, in
    /// [`Predicate`](crate::Predicate) display form. `None` means the
    /// binding is unconditional.
    pub when: Option<String>,
    /// Which layer the binding came from.
    pub layer: Layer,
}

/// Exports the discoverability overlay data for `keymap` against
/// `registry`: one entry per effective binding of a registered
/// command, sorted by category, then title, then keys, then command
/// id. Bindings naming unregistered commands are skipped (the shell
/// cannot title them), and exact duplicates across layers collapse
/// to the higher-layer entry.
pub fn discoverability_entries(
    keymap: &Keymap,
    registry: &CommandRegistry,
) -> Vec<DiscoverabilityEntry> {
    // (command, sequence, when) → winning binding. The `when` string
    // is the dedupe key: the same keys bound to the same command
    // under different contexts are distinct overlay rows.
    let mut winning: HashMap<(CommandId, KeySequence, String), &crate::Binding> = HashMap::new();
    for binding in keymap.bindings() {
        if registry.get(binding.command()).is_none() {
            continue;
        }
        let key = (
            binding.command().clone(),
            binding.sequence().clone(),
            binding.predicate().to_string(),
        );
        match winning.get(&key) {
            Some(existing) if existing.layer() >= binding.layer() => {}
            _ => {
                winning.insert(key, binding);
            }
        }
    }
    let mut entries: Vec<DiscoverabilityEntry> = winning
        .into_values()
        .map(|binding| {
            let command = registry
                .get(binding.command())
                .expect("filtered to registered commands above");
            DiscoverabilityEntry {
                command: command.id.clone(),
                title: command.title.clone(),
                category: command.category.clone(),
                keys: display_sequence(binding.sequence()),
                sequence: binding.sequence().clone(),
                when: if binding.predicate().is_always() {
                    None
                } else {
                    Some(binding.predicate().to_string())
                },
                layer: binding.layer(),
            }
        })
        .collect();
    entries.sort_by(|a, b| {
        a.category
            .cmp(&b.category)
            .then_with(|| a.title.cmp(&b.title))
            .then_with(|| a.keys.cmp(&b.keys))
            .then_with(|| a.command.cmp(&b.command))
            .then_with(|| a.when.cmp(&b.when))
    });
    entries
}

/// Formats a key sequence the way a Mac keyboard shows it: modifiers
/// as `⌘` (cmd), `⌃` (ctrl), `⌥` (alt), `⇧` (shift) in that order
/// immediately before the key, chords separated by a space. Named
/// keys become their glyphs (`↓`, `⎋`, `↩`, …) or a capitalised name
/// (`Space`, `Home`, `F5`); a single character is uppercased.
///
/// ```
/// use kestrel_commands::{display_sequence, KeySequence};
///
/// assert_eq!(
///     display_sequence(&KeySequence::parse("cmd-k cmd-s").unwrap()),
///     "⌘K ⌘S"
/// );
/// assert_eq!(
///     display_sequence(&KeySequence::parse("cmd-alt-arrowdown").unwrap()),
///     "⌘⌥↓"
/// );
/// ```
pub fn display_sequence(sequence: &KeySequence) -> String {
    let mut out = String::new();
    for (i, stroke) in sequence.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        display_stroke(stroke, &mut out);
    }
    out
}

fn display_stroke(stroke: &Keystroke, out: &mut String) {
    // Same order as `Keystroke`'s Display: cmd, ctrl, alt, shift —
    // so ⌘⌃⌥⇧P reads like its `cmd-ctrl-alt-shift-p` spelling.
    if stroke.modifiers.cmd {
        out.push('⌘');
    }
    if stroke.modifiers.ctrl {
        out.push('⌃');
    }
    if stroke.modifiers.alt {
        out.push('⌥');
    }
    if stroke.modifiers.shift {
        out.push('⇧');
    }
    out.push_str(&display_key(&stroke.key));
}

fn display_key(key: &str) -> String {
    match key {
        "arrowup" => return "↑".to_string(),
        "arrowdown" => return "↓".to_string(),
        "arrowleft" => return "←".to_string(),
        "arrowright" => return "→".to_string(),
        "escape" => return "⎋".to_string(),
        "enter" => return "↩".to_string(),
        "tab" => return "⇥".to_string(),
        "backspace" => return "⌫".to_string(),
        "delete" => return "⌦".to_string(),
        "space" => return "Space".to_string(),
        "home" => return "Home".to_string(),
        "end" => return "End".to_string(),
        "pageup" => return "PgUp".to_string(),
        "pagedown" => return "PgDn".to_string(),
        _ => {}
    }
    let mut chars = key.chars();
    match chars.next() {
        None => String::new(),
        Some(first) if chars.as_str().is_empty() => first.to_uppercase().collect(),
        // Function keys (f1…f12) and any other multi-char name read
        // capitalised: F5, F12, Hyper, …
        Some(first) => {
            let mut out: String = first.to_uppercase().collect();
            out.push_str(&key[first.len_utf8()..]);
            out
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keymap::{Binding, Predicate};
    use crate::registry::Command;

    #[test]
    fn display_formats_mac_conventions() {
        let cases = [
            ("cmd-shift-p", "⌘⇧P"),
            ("cmd-k cmd-s", "⌘K ⌘S"),
            ("ctrl-g", "⌃G"),
            ("alt-z", "⌥Z"),
            ("cmd-,", "⌘,"),
            ("cmd-/", "⌘/"),
            ("cmd-`", "⌘`"),
            ("cmd-alt-arrowdown", "⌘⌥↓"),
            ("escape", "⎋"),
            ("ctrl-[", "⌃["),
            ("cmd-shift-z", "⌘⇧Z"),
            ("shift-f5", "⇧F5"),
            ("space", "Space"),
            ("enter", "↩"),
            ("p", "P"),
        ];
        for (input, expected) in cases {
            let seq = KeySequence::parse(input).unwrap();
            assert_eq!(display_sequence(&seq), expected, "{input}");
        }
    }

    #[test]
    fn default_entries_cover_bound_commands_sorted() {
        let registry = CommandRegistry::with_defaults();
        let keymap = Keymap::with_defaults_and_vim();
        let entries = discoverability_entries(&keymap, &registry);
        // Every registered command is discoverable under its effective
        // binding(s); vim.toNormalMode has two vim-layer bindings.
        for command in registry.iter() {
            assert!(
                entries.iter().any(|e| e.command == command.id),
                "no discoverability entry for {}",
                command.id
            );
        }
        let normal = entries
            .iter()
            .filter(|e| e.command.as_str() == "vim.toNormalMode")
            .collect::<Vec<_>>();
        assert_eq!(normal.len(), 2, "escape and ctrl-[ both listed");
        assert!(normal
            .iter()
            .all(|e| e.when.as_deref().is_some_and(|w| w.contains("vim-insert"))));
        // Sorted by category, then title, then keys.
        let mut sorted = entries.clone();
        sorted.sort_by(|a, b| {
            a.category
                .cmp(&b.category)
                .then_with(|| a.title.cmp(&b.title))
                .then_with(|| a.keys.cmp(&b.keys))
        });
        assert_eq!(entries, sorted);
        // Unconditional bindings export no `when`; editor ones do.
        let palette_entry = entries
            .iter()
            .find(|e| e.command.as_str() == "workbench.showCommands")
            .unwrap();
        assert_eq!(palette_entry.when, None);
        assert_eq!(palette_entry.layer, Layer::Default);
        let find = entries
            .iter()
            .find(|e| e.command.as_str() == "editor.find")
            .unwrap();
        assert_eq!(find.when.as_deref(), Some("editor"));
    }

    #[test]
    fn user_duplicate_collapses_and_unregistered_skipped() {
        let mut registry = CommandRegistry::new();
        registry
            .register(Command::new("editor.undo", "Undo", "editor"))
            .unwrap();
        let mut keymap = Keymap::new();
        keymap.bind(
            Binding::new(KeySequence::parse("cmd-z").unwrap(), "editor.undo")
                .when("editor")
                .unwrap(),
        );
        keymap.bind(
            Binding::new(KeySequence::parse("cmd-z").unwrap(), "editor.undo")
                .when("editor")
                .unwrap()
                .in_layer(Layer::User),
        );
        keymap.bind(Binding::new(
            KeySequence::parse("cmd-q").unwrap(),
            "not.registered",
        ));
        let entries = discoverability_entries(&keymap, &registry);
        assert_eq!(entries.len(), 1, "duplicate collapses, unknown skipped");
        assert_eq!(entries[0].layer, Layer::User, "user layer wins the dedupe");
        assert_eq!(entries[0].keys, "⌘Z");
    }

    #[test]
    fn different_contexts_stay_distinct_rows() {
        let mut registry = CommandRegistry::new();
        registry
            .register(Command::new("editor.undo", "Undo", "editor"))
            .unwrap();
        let mut keymap = Keymap::new();
        keymap.bind(
            Binding::new(KeySequence::parse("cmd-z").unwrap(), "editor.undo")
                .when("editor && vim-normal")
                .unwrap(),
        );
        keymap.bind(
            Binding::new(KeySequence::parse("cmd-z").unwrap(), "editor.undo")
                .when("editor")
                .unwrap(),
        );
        let entries = discoverability_entries(&keymap, &registry);
        assert_eq!(entries.len(), 2);
        let whens: Vec<Option<String>> = entries.iter().map(|e| e.when.clone()).collect();
        assert!(whens.contains(&Some("editor && vim-normal".to_string())));
        assert!(whens.contains(&Some("editor".to_string())));
        // And the predicate strings round-trip to the same predicates.
        for entry in &entries {
            let when = entry.when.clone().expect("both rows are conditional");
            assert_eq!(Predicate::parse(&when).unwrap().to_string(), when);
        }
    }

    #[test]
    fn display_formats_remaining_named_keys() {
        let cases = [
            ("arrowup", "↑"),
            ("arrowleft", "←"),
            ("arrowright", "→"),
            ("tab", "⇥"),
            ("backspace", "⌫"),
            ("delete", "⌦"),
            ("home", "Home"),
            ("end", "End"),
            ("pageup", "PgUp"),
            ("pagedown", "PgDn"),
            ("f12", "F12"),
            ("hyper", "Hyper"),
        ];
        for (input, expected) in cases {
            let seq = KeySequence::parse(input).unwrap();
            assert_eq!(display_sequence(&seq), expected, "{input}");
        }
        // Modifier order is cmd, ctrl, alt, shift with every glyph present.
        let seq = KeySequence::parse("cmd-ctrl-alt-shift-p").unwrap();
        assert_eq!(display_sequence(&seq), "⌘⌃⌥⇧P");
        // A directly built "-" keystroke displays as the bare glyph.
        let dash = KeySequence::single(crate::Keystroke::new(crate::Modifiers::NONE, "-"));
        assert_eq!(display_sequence(&dash), "-");
    }

    #[test]
    fn discoverability_entries_empty_keymap_is_empty() {
        let registry = CommandRegistry::with_defaults();
        let keymap = Keymap::new();
        assert!(discoverability_entries(&keymap, &registry).is_empty());
    }
}
