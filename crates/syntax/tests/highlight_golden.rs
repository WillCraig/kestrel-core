//! Golden-file highlight tests: each fixture in `fixtures/<name>.txt`
//! must parse without errors and highlight to exactly the spans in
//! `fixtures/<name>.expected`.
//!
//! Golden format, one span per line:
//! `<start_byte> <end_byte> <Scope Debug name> <source text as Rust Debug>`
//!
//! Regenerate after an intentional grammar/query change with:
//! `KESTREL_UPDATE_GOLDEN=1 cargo test -p kestrel-syntax --test highlight_golden`
//! then review the diff line by line — every changed span should be a
//! deliberate highlighting improvement, not drift.

use kestrel_syntax::{HighlightSpan, Language, LanguageRegistry};

/// `(fixture name, language)` pairs covered by golden files. Blood has
/// no tree-sitter grammar yet; its fixture exercises the lexer
/// fallback (see `languages/blood.rs`) instead of a parser, so it is
/// exempt from the clean-parse assertion.
const CASES: &[(&str, Language)] = &[
    ("rust", Language::Rust),
    ("swift", Language::Swift),
    ("c", Language::C),
    ("cpp", Language::Cpp),
    ("python", Language::Python),
    ("typescript", Language::TypeScript),
    ("tsx", Language::Tsx),
    ("java", Language::Java),
    ("blood", Language::Blood),
];

fn fixture_dir() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn render(source: &str, spans: &[HighlightSpan]) -> String {
    let mut out = String::new();
    for span in spans {
        let text = &source[span.start_byte..span.end_byte];
        out.push_str(&format!(
            "{} {} {:?} {:?}\n",
            span.start_byte, span.end_byte, span.scope, text
        ));
    }
    out
}

fn assert_invariants(source_len: usize, spans: &[HighlightSpan]) {
    let mut previous_end = 0;
    for span in spans {
        assert!(
            span.start_byte >= previous_end,
            "spans overlap or are unsorted: {spans:?}"
        );
        assert!(span.start_byte < span.end_byte, "empty span: {span:?}");
        assert!(
            span.end_byte <= source_len,
            "span escapes source: {span:?} (len {source_len})"
        );
        assert!(!span.scope.is_plain(), "plain spans emitted: {span:?}");
        previous_end = span.end_byte;
    }
}

fn highlight_fixture(language: Language, source: &str) -> Vec<HighlightSpan> {
    let registry = LanguageRegistry::builtin();
    if language == Language::Blood {
        return registry
            .fallback_highlight(language, source.as_bytes())
            .expect("Blood must have a fallback highlighter");
    }
    let definition = registry
        .get(language)
        .unwrap_or_else(|| panic!("no builtin definition for {language:?}"));
    let mut parser = definition.parser().unwrap();
    let tree = parser.parse_str(source, None).unwrap();
    assert!(
        !tree.has_error(),
        "fixture for {language:?} must parse cleanly; sexp: {}",
        tree.to_sexp()
    );
    definition
        .highlighter()
        .unwrap()
        .highlight_all(&tree, source.as_bytes())
}

#[test]
fn golden_highlights_match() {
    let update = std::env::var_os("KESTREL_UPDATE_GOLDEN").is_some();
    for &(name, language) in CASES {
        let source_path = fixture_dir().join(format!("{name}.txt"));
        let golden_path = fixture_dir().join(format!("{name}.expected"));
        let source = std::fs::read_to_string(&source_path)
            .unwrap_or_else(|e| panic!("read {}: {e}", source_path.display()));
        let spans = highlight_fixture(language, &source);
        assert_invariants(source.len(), &spans);
        let rendered = render(&source, &spans);
        assert!(!rendered.is_empty(), "{name}: no spans highlighted at all");
        if update {
            std::fs::write(&golden_path, &rendered)
                .unwrap_or_else(|e| panic!("write {}: {e}", golden_path.display()));
            continue;
        }
        let expected = std::fs::read_to_string(&golden_path).unwrap_or_else(|e| {
            panic!(
                "read {}: {e} (run with KESTREL_UPDATE_GOLDEN=1 to create)",
                golden_path.display()
            )
        });
        assert_eq!(
            rendered, expected,
            "{name}: highlight drift — if intentional, regenerate with \
             KESTREL_UPDATE_GOLDEN=1 and review every changed line"
        );
    }
}
