//! Per-language editing configuration (issue #193).
//!
//! Pure data answering the questions every editing gesture asks of a
//! language, without a parse tree:
//!
//! * comment tokens — the line marker (and optional block pair) the
//!   `gcc` toggle consumes as a `commentstring`
//!   ([`LanguageEditConfig::commentstring`], fed to
//!   `kestrel_vim::VimState::set_commentstring` by the editor layer);
//! * the default indent unit (mirrors
//!   [`crate::indent::default_indent_unit`] for grammar languages);
//! * bracket/quote auto-pairs — what to insert when the user types
//!   an opener ([`LanguageEditConfig::auto_close_for`]). Context
//!   checks (inside a string already, before a closer, …) stay with
//!   the editor; this table is only the language's pair set.
//!
//! Grammar languages resolve through
//! [`edit_config_for_language`]. [`edit_config_for_path`] additionally
//! covers the Gradle build scripts Will's Java/Advent-of-Code repo
//! is written in — Groovy DSL (`.gradle`) and Kotlin DSL
//! (`.kts` / `build.gradle.kts` / `settings.gradle.kts`) — which have
//! no tree-sitter grammar or LSP entry here, only this lexical
//! editing config (indent/comment/pairs), so a build script indents
//! and toggles comments like the Java it drives.
//!
//! ```
//! use kestrel_syntax::edit_config::edit_config_for_language;
//! use kestrel_syntax::Language;
//!
//! let java = edit_config_for_language(Language::Java);
//! assert_eq!(java.line_comment(), "//");
//! assert_eq!(java.block_comment(), Some(("/*", "*/")));
//! assert_eq!(java.commentstring(), "// %s");
//! assert_eq!(java.indent_unit(), "    ");
//! assert_eq!(java.auto_close_for('{'), Some('}'));
//! assert_eq!(java.auto_close_for('"'), Some('"'));
//! ```

use crate::indent::default_indent_unit;
use crate::Language;
use std::path::Path;

/// `(` `[` `{` plus `"` and `'` quotes (C-family, Java, Groovy/Kotlin
/// DSL): both quote kinds are string/char delimiters there.
const BRACKET_AND_QUOTE_PAIRS: [(char, char); 5] =
    [('(', ')'), ('[', ']'), ('{', '}'), ('"', '"'), ('\'', '\'')];

/// C-family comment tokens: `//` lines, `/* … */` blocks.
const C_STYLE_BLOCK: Option<(&'static str, &'static str)> = Some(("/*", "*/"));

/// Editing configuration for one language or DSL (see module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LanguageEditConfig {
    line_comment: &'static str,
    block_comment: Option<(&'static str, &'static str)>,
    indent_unit: &'static str,
    auto_pairs: &'static [(char, char)],
}

impl LanguageEditConfig {
    /// The line-comment marker, e.g. `"//"` or `"#"`.
    pub const fn line_comment(&self) -> &'static str {
        self.line_comment
    }

    /// The block-comment pair `(open, close)`, when the language has
    /// one (Python has none).
    pub const fn block_comment(&self) -> Option<(&'static str, &'static str)> {
        self.block_comment
    }

    /// One level of default indentation, as the literal string.
    pub const fn indent_unit(&self) -> &'static str {
        self.indent_unit
    }

    /// All auto-pairs (brackets first, then quotes) as
    /// `(open, close)` chars. Quote pairs are symmetric
    /// (`'"' → '"'`).
    pub const fn auto_pairs(&self) -> &'static [(char, char)] {
        self.auto_pairs
    }

    /// The closing char to insert after typing `open`, if `open`
    /// starts an auto-pair in this language. Pure table lookup; the
    /// editor decides from context whether to apply it.
    pub fn auto_close_for(&self, open: char) -> Option<char> {
        self.auto_pairs
            .iter()
            .find(|&&(o, _)| o == open)
            .map(|&(_, c)| c)
    }

    /// The Vim `commentstring` for this language (`"// %s"`,
    /// `"# %s"`): the line marker plus the `%s` placeholder the
    /// commentary toggle (`gcc`) splices line content into.
    pub fn commentstring(&self) -> String {
        format!("{} %s", self.line_comment)
    }
}

/// Groovy DSL (`build.gradle`, `settings.gradle`): C-style comments
/// and both quote kinds (single quotes are plain strings, double
/// quotes GStrings — both worth pairing).
const GRADLE_GROOVY_CONFIG: LanguageEditConfig = LanguageEditConfig {
    line_comment: "//",
    block_comment: C_STYLE_BLOCK,
    indent_unit: "    ",
    auto_pairs: &BRACKET_AND_QUOTE_PAIRS,
};

/// Kotlin DSL (`build.gradle.kts`, `settings.gradle.kts`, `.kts`):
/// C-style comments (block comments nest in Kotlin, but the toggle
/// only needs the line token) and both quote kinds.
const KOTLIN_DSL_CONFIG: LanguageEditConfig = LanguageEditConfig {
    line_comment: "//",
    block_comment: C_STYLE_BLOCK,
    indent_unit: "    ",
    auto_pairs: &BRACKET_AND_QUOTE_PAIRS,
};

/// The editing configuration for a grammar [`Language`].
///
/// Indent units defer to [`default_indent_unit`] so the config and
/// the auto-indent engine can never drift apart. Blood has no
/// grammar yet; its row is provisional C-style (matching the
/// lexical bracket scanner's treatment) until the compiler ships.
pub const fn edit_config_for_language(language: Language) -> LanguageEditConfig {
    // A const fn, so the indent unit is matched here rather than
    // calling default_indent_unit (also const — kept explicit so
    // each row reads as one table); the tests pin the two together.
    let indent_unit = default_indent_unit(language);
    match language {
        Language::Python => LanguageEditConfig {
            line_comment: "#",
            block_comment: None,
            indent_unit,
            auto_pairs: &BRACKET_AND_QUOTE_PAIRS,
        },
        // Rust `'` is a lifetime more often than a char quote
        // (`&'a str`); pairing it would mangle signatures, so only
        // `"` pairs.
        Language::Rust => LanguageEditConfig {
            line_comment: "//",
            block_comment: C_STYLE_BLOCK,
            indent_unit,
            auto_pairs: &[('(', ')'), ('[', ']'), ('{', '}'), ('"', '"')],
        },
        Language::Swift
        | Language::Blood
        | Language::Cpp
        | Language::C
        | Language::TypeScript
        | Language::Tsx
        | Language::Java => LanguageEditConfig {
            line_comment: "//",
            block_comment: C_STYLE_BLOCK,
            indent_unit,
            auto_pairs: &BRACKET_AND_QUOTE_PAIRS,
        },
    }
}

/// The editing configuration for the file at `path`, if the editor
/// knows one: grammar languages by extension (see
/// [`edit_config_for_language`]), plus the Gradle DSL scripts —
/// `.gradle` (Groovy) and `.kts` (Kotlin), which also covers
/// `build.gradle.kts` / `settings.gradle.kts` by extension.
/// Detection is case-insensitive, like [`Language::from_path`].
pub fn edit_config_for_path(path: &Path) -> Option<LanguageEditConfig> {
    if let Some(language) = Language::from_path(path) {
        return Some(edit_config_for_language(language));
    }
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "gradle" => Some(GRADLE_GROOVY_CONFIG),
        "kts" => Some(KOTLIN_DSL_CONFIG),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn java_config_is_c_style_four_space() {
        let java = edit_config_for_language(Language::Java);
        assert_eq!(java.line_comment(), "//");
        assert_eq!(java.block_comment(), Some(("/*", "*/")));
        assert_eq!(java.commentstring(), "// %s");
        assert_eq!(java.indent_unit(), "    ");
        for (open, close) in [('{', '}'), ('(', ')'), ('[', ']'), ('"', '"'), ('\'', '\'')] {
            assert_eq!(java.auto_close_for(open), Some(close), "{open:?}");
        }
        assert_eq!(java.auto_close_for('<'), None, "angle brackets never pair");
        assert_eq!(java.auto_close_for('x'), None);
    }

    #[test]
    fn every_language_has_coherent_config() {
        for language in Language::ALL {
            let config = edit_config_for_language(language);
            assert!(!config.line_comment().is_empty(), "{language:?}");
            assert!(
                config.commentstring().ends_with(" %s"),
                "{language:?} commentstring"
            );
            // The config and the indent engine share one truth.
            assert_eq!(
                config.indent_unit(),
                default_indent_unit(language),
                "{language:?} indent unit drifted from indent.rs"
            );
            // Brackets pair in every language; quotes are the
            // per-language choice.
            for (open, close) in [('(', ')'), ('[', ']'), ('{', '}')] {
                assert_eq!(
                    config.auto_close_for(open),
                    Some(close),
                    "{language:?} {open:?}"
                );
            }
        }
        let python = edit_config_for_language(Language::Python);
        assert_eq!(python.line_comment(), "#");
        assert_eq!(python.block_comment(), None);
        assert_eq!(python.commentstring(), "# %s");
        // Rust lifetimes: `'` must not auto-pair.
        let rust = edit_config_for_language(Language::Rust);
        assert_eq!(rust.auto_close_for('\''), None);
        assert_eq!(rust.auto_close_for('"'), Some('"'));
    }

    #[test]
    fn gradle_dsl_paths_resolve_without_a_grammar() {
        let groovy = edit_config_for_path(Path::new("build.gradle")).unwrap();
        assert_eq!(groovy.line_comment(), "//");
        assert_eq!(groovy.commentstring(), "// %s");
        assert_eq!(groovy.indent_unit(), "    ");
        assert_eq!(groovy.auto_close_for('{'), Some('}'));
        assert_eq!(
            edit_config_for_path(Path::new("settings.gradle")),
            Some(groovy)
        );
        assert_eq!(
            edit_config_for_path(Path::new("sub/build.GRADLE")),
            Some(groovy)
        );

        let kotlin = edit_config_for_path(Path::new("build.gradle.kts")).unwrap();
        assert_eq!(kotlin.line_comment(), "//");
        assert_eq!(kotlin.block_comment(), Some(("/*", "*/")));
        assert_eq!(kotlin.indent_unit(), "    ");
        assert_eq!(
            edit_config_for_path(Path::new("settings.gradle.kts")),
            Some(kotlin)
        );
        assert_eq!(edit_config_for_path(Path::new("script.kts")), Some(kotlin));
    }

    #[test]
    fn java_paths_and_unknown_paths() {
        let java = edit_config_for_language(Language::Java);
        assert_eq!(
            edit_config_for_path(Path::new("src/main/java/aoc/day01/Day01.java")),
            Some(java)
        );
        assert_eq!(edit_config_for_path(Path::new("Day01.JAVA")), Some(java));
        for language in Language::ALL {
            let ext = match language {
                Language::Swift => "swift",
                Language::Blood => "blood",
                Language::Rust => "rs",
                Language::Cpp => "cpp",
                Language::C => "c",
                Language::Python => "py",
                Language::TypeScript => "ts",
                Language::Tsx => "tsx",
                Language::Java => "java",
            };
            assert_eq!(
                edit_config_for_path(&std::path::PathBuf::from(format!("main.{ext}"))),
                Some(edit_config_for_language(language)),
                "{ext}"
            );
        }
        assert_eq!(edit_config_for_path(Path::new("README.md")), None);
        assert_eq!(edit_config_for_path(Path::new("Makefile")), None);
        assert_eq!(edit_config_for_path(Path::new("gradlew")), None);
    }

    #[test]
    fn aoc_gradle_files_get_their_gcc_tokens() {
        // The files Will edits on Dec 15: AoC Java plus its Gradle
        // build scripts — all three toggle `//` comments.
        for path in [
            "src/main/java/aoc/Day01.java",
            "build.gradle",
            "build.gradle.kts",
            "settings.gradle.kts",
        ] {
            let config = edit_config_for_path(Path::new(path)).unwrap();
            assert_eq!(config.commentstring(), "// %s", "{path}");
            assert_eq!(config.indent_unit(), "    ", "{path}");
        }
    }
}
