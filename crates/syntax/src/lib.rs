//! Syntax: language registry, tree-sitter parsing and highlighting.
//!
//! [`parser`] owns incremental parsing and the [`LanguageRegistry`] other
//! grammars plug into (one module per language under [`languages`]);
//! [`highlight`] compiles highlight queries and produces viewport-limited
//! [`HighlightSpan`]s tagged with the stable [`Scope`] enum that
//! `kestrel-theme` styles. Rust is wired up end to end today (issue #10);
//! the remaining launch languages register the same way as their grammars
//! land. Folding and indentation build on the same parse trees later.

pub mod highlight;
pub mod languages;
pub mod parser;

pub use highlight::{HighlightSpan, Highlighter, Scope};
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
    pub const ALL: [Language; 7] = [
        Language::Swift,
        Language::Blood,
        Language::Rust,
        Language::Cpp,
        Language::C,
        Language::Python,
        Language::TypeScript,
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
            "ts" | "tsx" | "mts" | "cts" => Language::TypeScript,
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
        }
    }

    pub fn grammar_status(self) -> GrammarStatus {
        match self {
            Language::Rust | Language::Swift | Language::C | Language::Cpp => GrammarStatus::Ready,
            Language::Blood => GrammarStatus::AwaitingUpstream,
            _ => GrammarStatus::Planned,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_all_seven_languages() {
        let cases = [
            ("a.swift", Language::Swift),
            ("a.blood", Language::Blood),
            ("a.rs", Language::Rust),
            ("a.cpp", Language::Cpp),
            ("a.h", Language::C),
            ("a.py", Language::Python),
            ("a.TSX", Language::TypeScript),
        ];
        for (p, l) in cases {
            assert_eq!(Language::from_path(Path::new(p)), Some(l), "{p}");
        }
        assert_eq!(Language::from_path(Path::new("README")), None);
        assert_eq!(Language::ALL.len(), 7);
    }

    #[test]
    fn rust_is_ready_others_pending() {
        for language in [Language::Rust, Language::Swift, Language::C, Language::Cpp] {
            assert_eq!(
                language.grammar_status(),
                GrammarStatus::Ready,
                "{language:?}"
            );
        }
        assert_eq!(
            Language::Blood.grammar_status(),
            GrammarStatus::AwaitingUpstream
        );
        for language in Language::ALL {
            if language != Language::Rust
                && language != Language::Swift
                && language != Language::C
                && language != Language::Cpp
                && language != Language::Blood
            {
                assert_eq!(language.grammar_status(), GrammarStatus::Planned);
            }
        }
        // The builtin registry agrees with the statuses.
        let registry = LanguageRegistry::builtin();
        for definition in registry.definitions() {
            assert_eq!(definition.language().grammar_status(), GrammarStatus::Ready);
        }
    }
}
