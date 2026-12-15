//! Which-Key pending-key hint model (issue #96).
//!
//! Will's file declares one `g:WhichKeyDesc_<name>` global per hint:
//! the value is `"<keys> <description>"` (e.g. `"<leader>ff Find file"`;
//! `WhichKeyDesc_insert_escape = "jj"` carries no description and hides
//! the `jj` hint in Insert). This module turns those globals into the
//! model the shell popup renders: group labels (`<leader>f` →
//! “Files”) plus every leaf, sorted prefix-groups-first when
//! `WhichKey_SortOrder = "by_key_prefix_first"`, after
//! `WhichKey_DefaultDelay` (200 ms in Will's file).
//!
//! Only the *model* lives here; painting the popup is the shell's.

use std::collections::BTreeMap;

use crate::config::VimValue;
use crate::keymap_vim::{keys_to_notation, tokenize_lhs};
use crate::state::Key;

/// One Which-Key hint entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WhichKeyEntry {
    /// Global suffix as written (`f`, `ff`, `insert_escape`, …).
    pub name: String,
    /// Keys as written in the description (`<leader>ff`).
    pub keys_display: String,
    /// Parsed keys (leader expanded), when notation parses.
    pub keys: Vec<Key>,
    /// Human description after the keys token (may be empty for the
    /// hidden-hint entry).
    pub description: String,
    /// Hidden entries (no description) are never shown; the `jj`
    /// entry exists to suppress the Insert hint.
    pub hidden: bool,
    /// Group label: this entry's keys are a prefix of other entries'
    /// keys (or it has no description use besides naming a group).
    pub is_group: bool,
}

/// The Which-Key configuration + entries parsed from a config.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WhichKeyModel {
    entries: Vec<WhichKeyEntry>,
    /// `g:WhichKey_DefaultDelay` in milliseconds (default 200).
    pub default_delay_ms: u64,
    /// `g:WhichKey_ProcessUnknownMappings` ("false" in Will's file).
    pub process_unknown_mappings: bool,
    /// `g:WhichKey_ShowVimActions` ("false" in Will's file).
    pub show_vim_actions: bool,
    /// `g:WhichKey_SortOrder` ("by_key_prefix_first" in Will's file).
    pub sort_order: String,
}

impl WhichKeyModel {
    /// Builds the model from `g:WhichKey*` globals plus the leader
    /// in force. Entries keep globals order (BTreeMap by name);
    /// [`Self::pending`] applies the sort order.
    pub fn from_globals(globals: &BTreeMap<String, VimValue>, leader_keys: &[Key]) -> Self {
        let leader = leader_keys
            .iter()
            .map(|k| match k {
                Key::Char(c) => c.to_string(),
                other => other.notation(),
            })
            .collect::<String>();
        let leader = if leader.is_empty() { "\\" } else { &leader };
        let mut entries = Vec::new();
        for (name, value) in globals {
            let Some(desc_key) = name.strip_prefix("WhichKeyDesc_") else {
                continue;
            };
            let text = value.as_string();
            let (keys_display, description) = match text.split_once(' ') {
                Some((keys, rest)) => (keys.trim().to_string(), rest.trim().to_string()),
                None => (text.trim().to_string(), String::new()),
            };
            let keys = tokenize_lhs(&keys_display, leader, "\\").unwrap_or_else(|_| {
                keys_display.chars().map(Key::Char).collect()
            });
            entries.push(WhichKeyEntry {
                name: desc_key.to_string(),
                keys_display,
                hidden: description.is_empty(),
                keys,
                description,
                is_group: false,
            });
        }
        // Group = keys are a proper prefix of another entry's keys.
        for i in 0..entries.len() {
            let keys_i = entries[i].keys.clone();
            entries[i].is_group = entries.iter().enumerate().any(|(j, e)| {
                j != i && e.keys.len() > keys_i.len() && e.keys.starts_with(&keys_i)
            });
        }
        let mut model = Self {
            entries,
            default_delay_ms: 200,
            process_unknown_mappings: true,
            show_vim_actions: true,
            sort_order: "by_key_prefix_first".to_string(),
        };
        if let Some(v) = globals.get("WhichKey_DefaultDelay") {
            if let Some(n) = value_as_u64(v) {
                model.default_delay_ms = n;
            }
        }
        if let Some(v) = globals.get("WhichKey_ProcessUnknownMappings") {
            model.process_unknown_mappings = truthy_string(&v.as_string());
        }
        if let Some(v) = globals.get("WhichKey_ShowVimActions") {
            model.show_vim_actions = truthy_string(&v.as_string());
        }
        if let Some(v) = globals.get("WhichKey_SortOrder") {
            model.sort_order = v.as_string();
        }
        model
    }

    /// All entries (groups flagged), in globals order.
    pub fn entries(&self) -> &[WhichKeyEntry] {
        &self.entries
    }

    /// Whether any entry describes `keys` exactly.
    pub fn has_description(&self, keys: &[Key]) -> bool {
        self.entries.iter().any(|e| e.keys.as_slice() == keys)
    }

    /// The description for an exact key sequence, if any.
    pub fn describe(&self, keys: &[Key]) -> Option<&WhichKeyEntry> {
        self.entries.iter().find(|e| e.keys.as_slice() == keys)
    }

    /// Hidden entry keys (the `jj` Insert hint suppression).
    pub fn hidden_keys(&self) -> Vec<Vec<Key>> {
        self.entries
            .iter()
            .filter(|e| e.hidden)
            .map(|e| e.keys.clone())
            .collect()
    }

    /// Hints to show for a pending key prefix: the visible entries
    /// one key past `prefix` (the choices the next keystroke picks
    /// among — group labels for prefixes with children), groups
    /// first when the sort order asks for it.
    pub fn pending(&self, prefix: &[Key]) -> Vec<WhichKeyEntry> {
        let mut out: Vec<WhichKeyEntry> = self
            .entries
            .iter()
            .filter(|e| {
                !e.hidden
                    && e.keys.len() == prefix.len() + 1
                    && e.keys.starts_with(prefix)
            })
            .cloned()
            .collect();
        if self.sort_order == "by_key_prefix_first" {
            out.sort_by(|a, b| {
                b.is_group
                    .cmp(&a.is_group)
                    .then_with(|| keys_to_notation(&a.keys).cmp(&keys_to_notation(&b.keys)))
            });
        } else {
            out.sort_by_key(|e| keys_to_notation(&e.keys));
        }
        out
    }

    /// Hints for a pending prefix that begins with the leader: same
    /// as [`Self::pending`] (kept as a named entry point for the
    /// shell, which only pops up after the leader).
    pub fn pending_leader(&self, prefix: &[Key]) -> Vec<WhichKeyEntry> {
        self.pending(prefix)
    }
}

fn value_as_u64(v: &VimValue) -> Option<u64> {
    match v {
        VimValue::Int(n) if *n >= 0 => Some(*n as u64),
        VimValue::Int(_) => None,
        VimValue::Str(s) => s.trim().parse().ok(),
        VimValue::Bool(b) => Some(if *b { 1 } else { 0 }),
    }
}

fn truthy_string(s: &str) -> bool {
    let s = s.trim();
    !(s.is_empty() || s == "0" || s.eq_ignore_ascii_case("false"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn globals(pairs: &[(&str, &str)]) -> BTreeMap<String, VimValue> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), VimValue::Str(v.to_string())))
            .collect()
    }

    #[test]
    fn parses_descriptions_groups_and_hidden() {
        let mut g = globals(&[
            ("WhichKeyDesc_f", "<leader>f Files"),
            ("WhichKeyDesc_ff", "<leader>ff Find file"),
            ("WhichKeyDesc_insert_escape", "jj"),
            ("WhichKey_DefaultDelay", "200"),
            ("WhichKey_ProcessUnknownMappings", "false"),
            ("WhichKey_SortOrder", "by_key_prefix_first"),
        ]);
        g.insert("lazyvim_which_key".into(), VimValue::Int(1));
        let model = WhichKeyModel::from_globals(&g, &[Key::Char(' ')]);
        assert_eq!(model.default_delay_ms, 200);
        assert!(!model.process_unknown_mappings);
        let f = model.describe(&[Key::Char(' '), Key::Char('f')]).unwrap();
        assert!(f.is_group);
        assert_eq!(f.description, "Files");
        assert_eq!(model.hidden_keys(), vec![vec![Key::Char('j'), Key::Char('j')]]);
        let pending = model.pending(&[Key::Char(' ')]);
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].description, "Files");
        assert!(model.has_description(&[Key::Char(' '), Key::Char('f'), Key::Char('f')]));
    }

    #[test]
    fn groups_sort_first() {
        let g = globals(&[
            ("WhichKeyDesc_ff", "<leader>ff Find file"),
            ("WhichKeyDesc_f", "<leader>f Files"),
            ("WhichKeyDesc_b", "<leader>b Buffers"),
            ("WhichKeyDesc_bb", "<leader>bb Alternate file"),
        ]);
        let model = WhichKeyModel::from_globals(&g, &[Key::Char(' ')]);
        let pending = model.pending(&[Key::Char(' ')]);
        assert!(pending[0].is_group && pending[1].is_group);
        assert_eq!(pending[0].description, "Buffers");
    }
}
