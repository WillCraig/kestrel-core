//! Per-language grammar definitions.
//!
//! One module per language: each exposes a `definition()` returning a
//! [`LanguageDefinition`] that bundles its tree-sitter grammar loader and
//! its highlight query (`queries/<language>/highlights.scm`, embedded with
//! `include_str!`). [`LanguageRegistry::builtin`](crate::LanguageRegistry::builtin)
//! registers every definition listed here.
//!
//! To add a language: create a module
//! here following [`rust`]'s shape, add its `highlights.scm` under
//! `queries/`, and list its definition in [`builtin_definitions`]. The
//! registry, parser, and highlighter need no changes.

use crate::parser::LanguageDefinition;

pub mod blood;
pub mod c;
pub mod cpp;
pub mod java;
pub mod python;
pub mod rust;
pub mod swift;
pub mod typescript;

/// Every grammar definition shipped in the builtin registry.
pub fn builtin_definitions() -> [LanguageDefinition; 8] {
    [
        rust::definition(),
        swift::definition(),
        c::definition(),
        cpp::definition(),
        python::definition(),
        typescript::definition(),
        typescript::tsx_definition(),
        java::definition(),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{GrammarStatus, Language};

    #[test]
    fn builtin_definitions_cover_ready_grammars() {
        for definition in builtin_definitions() {
            assert_eq!(
                definition.language().grammar_status(),
                GrammarStatus::Ready,
                "{} is registered but not Ready",
                definition.name()
            );
            // The definition must actually work: query compiles and the
            // grammar loads.
            let _ = definition.tree_sitter_language();
            let highlighter = definition.highlighter().unwrap();
            assert!(
                !highlighter.capture_names().is_empty(),
                "{} query defines no captures",
                definition.name()
            );
        }
        assert_eq!(Language::Rust.grammar_status(), GrammarStatus::Ready);
        assert_eq!(
            Language::Blood.grammar_status(),
            GrammarStatus::AwaitingUpstream
        );
        assert_eq!(Language::Swift.grammar_status(), GrammarStatus::Ready);
        assert_eq!(Language::Python.grammar_status(), GrammarStatus::Ready);
        assert_eq!(Language::Tsx.grammar_status(), GrammarStatus::Ready);
        assert_eq!(Language::Java.grammar_status(), GrammarStatus::Ready);
    }
}
