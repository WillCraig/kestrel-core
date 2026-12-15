//! TypeScript and TSX grammar definitions.
//!
//! Grammar: `tree-sitter-typescript` (MIT,
//! tree-sitter/tree-sitter-typescript) ships two grammars in one
//! crate: TypeScript and TSX (TypeScript + JSX). They are distinct
//! tree-sitter languages — the TypeScript grammar cannot parse JSX
//! and the TSX grammar rejects `<T>` type assertions — so `.ts` and
//! `.tsx` register as separate [`Language`]s with separate queries.
//!
//! Highlight queries: `queries/typescript/highlights.scm` and
//! `queries/tsx/highlights.scm` (the latter is the former plus JSX
//! patterns), hand-written for Kestrel against the grammars' node
//! kinds — not copied from any other editor (see LICENSING.md).

use crate::parser::LanguageDefinition;
use crate::Language;

/// The highlight query for TypeScript, embedded at compile time.
pub const HIGHLIGHT_QUERY: &str = include_str!("../../queries/typescript/highlights.scm");

/// The highlight query for TSX, embedded at compile time.
pub const TSX_HIGHLIGHT_QUERY: &str = include_str!("../../queries/tsx/highlights.scm");

fn load_typescript() -> tree_sitter::Language {
    tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into()
}

fn load_tsx() -> tree_sitter::Language {
    tree_sitter_typescript::LANGUAGE_TSX.into()
}

/// The [`LanguageDefinition`] for TypeScript (`.ts`).
pub fn definition() -> LanguageDefinition {
    LanguageDefinition::new(Language::TypeScript, load_typescript, HIGHLIGHT_QUERY)
}

/// The [`LanguageDefinition`] for TSX (`.tsx`, TypeScript + JSX).
pub fn tsx_definition() -> LanguageDefinition {
    LanguageDefinition::new(Language::Tsx, load_tsx, TSX_HIGHLIGHT_QUERY)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typescript_queries_compile_against_grammars() {
        for (definition, language) in [
            (definition(), Language::TypeScript),
            (tsx_definition(), Language::Tsx),
        ] {
            assert_eq!(definition.language(), language);
            let highlighter = definition.highlighter().unwrap();
            for expected in [
                "comment",
                "keyword",
                "keyword.control",
                "function",
                "function.call",
                "type",
                "type.builtin",
                "string",
                "string.escape",
                "number",
                "constant.builtin",
                "variable.parameter",
                "property",
                "constant",
                "macro",
                "operator",
            ] {
                assert!(
                    highlighter.capture_names().contains(&expected),
                    "missing capture @{expected} for {language:?}"
                );
            }
        }
    }
}
