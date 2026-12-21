//! Commands and keymap: the command registry, keystroke parsing,
//! context-aware multi-stroke bindings, and dispatch.
//!
//! * [`CommandRegistry`] — every action is a named [`Command`]
//!   (`id`, `title`, `category`) for the palette and keymap files.
//! * [`Keymap`] — binds key sequences (including chords like
//!   `cmd-k cmd-s`) to command ids under context [`Predicate`]s, in
//!   `Default`/`User` layers, loadable from JSON.
//! * [`Dispatcher`] — the pending-state/timeout state machine fed one
//!   keystroke at a time.
//! * [`CommandPalette`] — fuzzy palette search ranked by fuzzy score
//!   plus recency/frequency of use, with persistable history.
//! * [`discoverability_entries`] — the Cmd-hold overlay export: every
//!   registered command's effective binding, formatted for display.

pub mod discoverability;
pub mod keymap;
pub mod palette;
pub mod registry;

pub use discoverability::{discoverability_entries, display_sequence, DiscoverabilityEntry};
pub use keymap::{
    Binding, Conflict, Context, DispatchOutcome, Dispatcher, KeySequence, Keymap, Layer, LoadError,
    LoadReport, Predicate, PredicateParseError, SequenceParseError, DEFAULT_KEYMAP_JSON,
    VIM_KEYMAP_JSON,
};
pub use palette::{
    CommandPalette, MatchedField, PaletteConfig, PaletteHit, PaletteUsage, UsageRecord,
};
pub use registry::{
    ideavim_commands, Category, Command, CommandId, CommandRegistry, RegisterError,
};

use std::fmt;

/// The modifier keys held during a keystroke.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct Modifiers {
    pub cmd: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
}

impl Modifiers {
    /// No modifiers held.
    pub const NONE: Self = Self {
        cmd: false,
        ctrl: false,
        alt: false,
        shift: false,
    };

    /// Whether no modifiers are held.
    pub fn is_none(&self) -> bool {
        !self.cmd && !self.ctrl && !self.alt && !self.shift
    }
}

/// One key press: modifiers plus a key name.
///
/// The key is a canonical lowercase name: a single character (`"p"`,
/// `"["`), a function key (`"f5"`), or a named key (`"enter"`,
/// `"escape"`, `"space"`, `"arrowup"`). Named keys are carried as
/// strings so new keys need no core change; the shell maps hardware
/// keys onto canonical names. Note that `"-"` itself cannot be written
/// in the parsed `mod-key` syntax (it is the separator) — construct
/// such a keystroke directly with [`Keystroke::new`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Keystroke {
    pub modifiers: Modifiers,
    pub key: String,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ParseError(pub String);

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid keystroke: {}", self.0)
    }
}

impl std::error::Error for ParseError {}

impl Keystroke {
    /// Parses `"cmd-shift-p"` style keystrokes.
    ///
    /// Modifier names are case-insensitive and accept the aliases
    /// `command`/`meta` (cmd), `control` (ctrl) and `opt`/`option`
    /// (alt). The key name is normalised to lowercase, so `"CMD-P"`,
    /// `"cmd-p"` and `"Cmd-P"` are the same keystroke. Whitespace
    /// around `-` separators is ignored. Duplicate modifiers and an
    /// empty key are errors.
    pub fn parse(s: &str) -> Result<Self, ParseError> {
        let mut modifiers = Modifiers::default();
        let parts: Vec<&str> = s.split('-').map(str::trim).collect();
        let (key, mods) = parts.split_last().ok_or_else(|| ParseError(s.into()))?;
        if key.is_empty() {
            return Err(ParseError(s.into()));
        }
        for m in mods {
            let flag = match m.to_ascii_lowercase().as_str() {
                "cmd" | "command" | "meta" => &mut modifiers.cmd,
                "ctrl" | "control" => &mut modifiers.ctrl,
                "alt" | "opt" | "option" => &mut modifiers.alt,
                "shift" => &mut modifiers.shift,
                _ => return Err(ParseError(s.into())),
            };
            if *flag {
                return Err(ParseError(s.into()));
            }
            *flag = true;
        }
        Ok(Self {
            modifiers,
            key: key.to_ascii_lowercase(),
        })
    }

    /// Creates a keystroke from modifiers and a key name, normalising
    /// the key to lowercase (no validation — see [`Keystroke::parse`]
    /// for the validating constructor).
    pub fn new(modifiers: Modifiers, key: impl Into<String>) -> Self {
        Self {
            modifiers,
            key: key.into().to_ascii_lowercase(),
        }
    }
}

impl fmt::Display for Keystroke {
    /// Canonical form: modifiers in `cmd-ctrl-alt-shift` order followed
    /// by the key, e.g. `cmd-shift-p`. `Keystroke::parse` of this output
    /// yields an equal keystroke for any key not containing `-`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut wrote = false;
        for (name, on) in [
            ("cmd", self.modifiers.cmd),
            ("ctrl", self.modifiers.ctrl),
            ("alt", self.modifiers.alt),
            ("shift", self.modifiers.shift),
        ] {
            if on {
                if wrote {
                    f.write_str("-")?;
                }
                f.write_str(name)?;
                wrote = true;
            }
        }
        if wrote {
            f.write_str("-")?;
        }
        f.write_str(&self.key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_keystrokes() {
        let k = Keystroke::parse("cmd-shift-p").unwrap();
        assert!(k.modifiers.cmd && k.modifiers.shift && !k.modifiers.ctrl);
        assert_eq!(k.key, "p");
        assert!(Keystroke::parse("hyper-p").is_err());
        assert!(Keystroke::parse("").is_err());
    }

    #[test]
    fn parse_is_case_insensitive_and_canonical() {
        assert_eq!(
            Keystroke::parse("CMD-Shift-P").unwrap(),
            Keystroke::parse("cmd-shift-p").unwrap()
        );
        assert_eq!(
            Keystroke::parse("F5").unwrap().key,
            "f5",
            "named keys lowercase"
        );
        assert_eq!(
            Keystroke::parse("command-control-option-x")
                .unwrap()
                .to_string(),
            "cmd-ctrl-alt-x"
        );
        assert_eq!(
            Keystroke::parse("cmd - shift - p").unwrap().to_string(),
            "cmd-shift-p"
        );
    }

    #[test]
    fn parse_rejects_duplicates_and_empty_key() {
        assert!(Keystroke::parse("cmd-cmd-p").is_err());
        assert!(Keystroke::parse("cmd-").is_err());
        assert!(Keystroke::parse("-p").is_err());
        assert!(Keystroke::parse("cmd-shift-").is_err());
    }

    #[test]
    fn display_roundtrips() {
        for s in ["p", "cmd-p", "shift-a", "ctrl-alt-shift-f5", "escape"] {
            let k = Keystroke::parse(s).unwrap();
            assert_eq!(Keystroke::parse(&k.to_string()).unwrap(), k, "{s}");
        }
    }

    #[test]
    fn modifiers_none_and_is_none() {
        assert!(Modifiers::NONE.is_none());
        assert!(Modifiers::default().is_none());
        assert_eq!(Modifiers::NONE, Modifiers::default());
        for m in [
            Modifiers {
                cmd: true,
                ..Modifiers::NONE
            },
            Modifiers {
                ctrl: true,
                ..Modifiers::NONE
            },
            Modifiers {
                alt: true,
                ..Modifiers::NONE
            },
            Modifiers {
                shift: true,
                ..Modifiers::NONE
            },
        ] {
            assert!(!m.is_none(), "{m:?}");
        }
    }

    #[test]
    fn new_lowercases_key_and_can_hold_a_dash_key() {
        let k = Keystroke::new(
            Modifiers {
                cmd: true,
                ..Modifiers::NONE
            },
            "P",
        );
        assert_eq!(k.key, "p");
        assert!(k.modifiers.cmd);
        // '-' cannot be written in mod-key syntax (it is the separator);
        // direct construction is the documented escape hatch.
        let dash = Keystroke::new(Modifiers::NONE, "-");
        assert_eq!(dash.key, "-");
        assert_eq!(dash.to_string(), "-");
        assert!(Keystroke::parse("-").is_err());
    }

    #[test]
    fn parse_aliases_meta_opt_and_alias_duplicates() {
        assert_eq!(
            Keystroke::parse("meta-opt-x").unwrap().to_string(),
            "cmd-alt-x"
        );
        // Aliases canonicalise before the duplicate check.
        assert!(Keystroke::parse("cmd-command-p").is_err());
        assert!(Keystroke::parse("ctrl-control-p").is_err());
        assert!(Keystroke::parse("alt-option-p").is_err());
        // Empty modifier segment between separators is an error.
        assert!(Keystroke::parse("cmd--p").is_err());
    }

    #[test]
    fn a_lone_modifier_word_parses_as_the_key_itself() {
        let k = Keystroke::parse("shift").unwrap();
        assert_eq!(k.key, "shift");
        assert!(k.modifiers.is_none());
        assert_eq!(Keystroke::parse("cmd").unwrap().key, "cmd");
    }

    #[test]
    fn parse_error_display_names_the_input() {
        let err = Keystroke::parse("hyper-p").unwrap_err();
        assert_eq!(err.to_string(), "invalid keystroke: hyper-p");
        assert!(std::error::Error::source(&err).is_none());
        let err = Keystroke::parse("cmd-cmd-p").unwrap_err();
        assert_eq!(err.0, "cmd-cmd-p");
    }
}
