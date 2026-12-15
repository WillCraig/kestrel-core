//! Criterion benches: full parse + highlight of a 5,000-line file per
//! launch language (issues #33/#34/#37). Benchmark names are mirrored
//! in `crates/bench/budgets.toml`.
//!
//! The highlighter is compiled once outside the timed region; each
//! iteration builds a fresh `Parser` (via `iter_batched`), parses the
//! whole fixture, and highlights the whole file — the cold-open cost
//! for a large file, not the viewport path (see `core.rs` for the
//! Rust 10k-line parse/viewport benches from #10).

use criterion::{black_box, criterion_group, criterion_main, BatchSize, Criterion};
use kestrel_bench::{
    sample_blood, sample_c, sample_cpp, sample_java, sample_python, sample_rust, sample_swift,
    sample_tsx, sample_typescript,
};
use kestrel_syntax::{Language, LanguageRegistry, Parser};

const LINES: usize = 5_000;

fn bench_language(c: &mut Criterion, language: Language, source: &str) {
    let registry = LanguageRegistry::builtin();
    let definition = registry.get(language).unwrap();
    let highlighter = definition.highlighter().unwrap();
    let name = format!(
        "syntax/{}/parse_highlight_5k_lines",
        language.name().to_ascii_lowercase().replace('+', "p")
    );
    c.bench_function(&name, |b| {
        b.iter_batched(
            || Parser::new(*definition).unwrap(),
            |mut parser| {
                let tree = parser.parse(black_box(source.as_bytes()), None).unwrap();
                highlighter.highlight_all(&tree, source.as_bytes())
            },
            BatchSize::SmallInput,
        )
    });
}

fn syntax_highlight_benches(c: &mut Criterion) {
    bench_language(c, Language::Rust, &sample_rust(LINES));
    bench_language(c, Language::Swift, &sample_swift(LINES));
    bench_language(c, Language::C, &sample_c(LINES));
    bench_language(c, Language::Cpp, &sample_cpp(LINES));
    bench_language(c, Language::Python, &sample_python(LINES));
    bench_language(c, Language::TypeScript, &sample_typescript(LINES));
    bench_language(c, Language::Tsx, &sample_tsx(LINES));
    bench_language(c, Language::Java, &sample_java(LINES));

    // Blood has no tree-sitter grammar yet: bench the lexer fallback
    // (issue #37). Rename to parse_highlight_5k_lines when the real
    // grammar lands (see docs/blood.md).
    let blood_source = sample_blood(LINES);
    let registry = LanguageRegistry::builtin();
    c.bench_function("syntax/blood/fallback_highlight_5k_lines", |b| {
        b.iter(|| {
            registry
                .fallback_highlight(Language::Blood, black_box(blood_source.as_bytes()))
                .unwrap()
        })
    });
}

criterion_group!(benches, syntax_highlight_benches);
criterion_main!(benches);
