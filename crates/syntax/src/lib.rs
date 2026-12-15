//! Syntax: language registry, tree-sitter parsing and highlighting.
//!
//! [`parser`] owns incremental parsing and the [`LanguageRegistry`] other
//! grammars plug into (one module per language under [`languages`]);
//! [`highlight`] compiles highlight queries and produces viewport-limited
//! [`HighlightSpan`]s tagged with the stable [`Scope`] enum that
//! `kestrel-theme` styles; [`incremental`] keeps trees and highlight
//! caches current per keystroke with version-tagged background reparses. The launch languages plus Java (issue #103)
//! are wired up end to end; Blood registers once its compiler ships.
//! [`fold`] (tree-sitter fold queries, issue #36), [`indent`]
//! (newline auto-indent) and [`brackets`] (pair matching + rainbow
//! depth) build on the same parse trees and source text.

pub mod brackets;
pub mod edit_config;
pub mod fold;
pub mod highlight;
pub mod incremental;
pub mod indent;
pub mod languages;
pub mod outline;
pub mod parser;

pub use brackets::{BracketIndex, BracketKind, BracketPair};
pub use edit_config::{edit_config_for_language, edit_config_for_path, LanguageEditConfig};
pub use fold::{FoldRange, Folder};
pub use highlight::{HighlightSpan, Highlighter, Scope};
pub use incremental::{
    ByteEdit, CancellationToken, CommitOutcome, HighlightCache, IncrementalSession, ReparseJob,
    ReparseResult,
};
pub use outline::{OutlineKind, OutlineSymbol, Outliner};
pub use parser::{
    LanguageDefinition, LanguageRegistry, Parser, SyntaxError, SyntaxTree, TreeSitterLanguageFn,
};

use std::path::Path;

/// Languages Kestrel supports at launch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Language {
    Swift,
    /// Kit Langton's Blood (blood-lang.org). Compiler not public yet; the
    /// grammar and LSP slots are reserved.
    Blood,
    Rust,
    Cpp,
    C,
    Python,
    TypeScript,
    /// TypeScript with JSX (`.tsx`). tree-sitter-typescript ships a
    /// separate TSX grammar: the TypeScript grammar cannot parse JSX
    /// and the TSX grammar rejects `<T>` type assertions, so TSX is
    /// its own registry entry rather than a query variant.
    Tsx,
    /// Java (`.java`), e.g. Will's Gradle-based Advent of Code repo
    /// (issue #103). Appended after the launch languages so existing
    /// `ALL` indices stay stable.
    Java,
}

/// Whether a grammar is wired up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrammarStatus {
    /// Grammar crate chosen, integration pending.
    Planned,
    /// Grammar integrated: parsing and highlighting work end to end and
    /// the language is in [`LanguageRegistry::builtin`].
    Ready,
    /// No upstream grammar exists yet.
    AwaitingUpstream,
}

impl Language {
    pub const ALL: [Language; 9] = [
        Language::Swift,
        Language::Blood,
        Language::Rust,
        Language::Cpp,
        Language::C,
        Language::Python,
        Language::TypeScript,
        Language::Tsx,
        Language::Java,
    ];

    /// Detects a language from a file extension (case-insensitive).
    pub fn from_extension(ext: &str) -> Option<Self> {
        Some(match ext.to_ascii_lowercase().as_str() {
            "swift" => Language::Swift,
            // TODO: confirm Blood's file extension once the compiler ships.
            "blood" => Language::Blood,
            "rs" => Language::Rust,
            "cc" | "cpp" | "cxx" | "c++" | "hpp" | "hh" | "hxx" => Language::Cpp,
            "c" | "h" => Language::C,
            "py" | "pyi" => Language::Python,
            "ts" | "mts" | "cts" => Language::TypeScript,
            "tsx" => Language::Tsx,
            "java" => Language::Java,
            _ => return None,
        })
    }

    /// Detects a language from a path's extension.
    pub fn from_path(path: &Path) -> Option<Self> {
        path.extension()
            .and_then(|e| e.to_str())
            .and_then(Self::from_extension)
    }

    pub fn name(self) -> &'static str {
        match self {
            Language::Swift => "Swift",
            Language::Blood => "Blood",
            Language::Rust => "Rust",
            Language::Cpp => "C++",
            Language::C => "C",
            Language::Python => "Python",
            Language::TypeScript => "TypeScript",
            Language::Tsx => "TSX",
            Language::Java => "Java",
        }
    }

    pub fn grammar_status(self) -> GrammarStatus {
        match self {
            Language::Rust
            | Language::Swift
            | Language::C
            | Language::Cpp
            | Language::Python
            | Language::TypeScript
            | Language::Tsx
            | Language::Java => GrammarStatus::Ready,
            Language::Blood => GrammarStatus::AwaitingUpstream,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_all_languages() {
        let cases = [
            ("a.swift", Language::Swift),
            ("a.blood", Language::Blood),
            ("a.rs", Language::Rust),
            ("a.cpp", Language::Cpp),
            ("a.h", Language::C),
            ("a.py", Language::Python),
            ("a.ts", Language::TypeScript),
            ("a.TSX", Language::Tsx),
            ("Day01.java", Language::Java),
            ("src/main/java/aoc/day01/Day01.JAVA", Language::Java),
        ];
        for (p, l) in cases {
            assert_eq!(Language::from_path(Path::new(p)), Some(l), "{p}");
        }
        assert_eq!(Language::from_path(Path::new("README")), None);
        assert_eq!(Language::from_extension("java"), Some(Language::Java));
        assert_eq!(Language::Java.name(), "Java");
        // Seven launch languages plus TSX and Java as their own entries.
        assert_eq!(Language::ALL.len(), 9);
    }

    #[test]
    fn ready_languages_match_builtin_registry() {
        for language in Language::ALL {
            if language == Language::Blood {
                assert_eq!(
                    language.grammar_status(),
                    GrammarStatus::AwaitingUpstream,
                    "{language:?}"
                );
            } else {
                assert_eq!(
                    language.grammar_status(),
                    GrammarStatus::Ready,
                    "{language:?}"
                );
            }
        }
        // The builtin registry agrees with the statuses.
        let registry = LanguageRegistry::builtin();
        for definition in registry.definitions() {
            assert_eq!(definition.language().grammar_status(), GrammarStatus::Ready);
        }
    }
}
