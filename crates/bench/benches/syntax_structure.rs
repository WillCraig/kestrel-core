//! Criterion benches: bracket index build/lookup, newline indent
//! suggestion and fold-range computation (issue #36), over a
//! ~1,000-line multi-line Rust source. Benchmark names are mirrored
//! in `crates/bench/budgets.toml`.

use criterion::{black_box, criterion_group, criterion_main, BatchSize, Criterion};
use kestrel_syntax::brackets::BracketIndex;
use kestrel_syntax::indent::{suggest_indent, IndentOptions};
use kestrel_syntax::{Language, LanguageRegistry, Parser};

/// ~1,000 lines of multi-line Rust (blocks, vec literals, calls).
fn sample() -> String {
    let mut s = String::with_capacity(48_000);
    for i in 0..200 {
        s.push_str(&format!(
            "fn compute_{i}(x: i64) -> i64 {{\n    let y = vec![x,\n        {i}];\n    if y[0] > 0 {{\n        y[0] + x\n    }} else {{\n        x\n    }}\n}}\n"
        ));
    }
    s
}

fn syntax_structure_benches(c: &mut Criterion) {
    let source = sample();
    let bytes = source.as_bytes();
    let registry = LanguageRegistry::builtin();
    let definition = registry.get(Language::Rust).unwrap();
    let folder = definition.folder().unwrap();
    let options = IndentOptions::for_language(Language::Rust);

    c.bench_function("syntax/brackets/build_1k_lines", |b| {
        b.iter(|| BracketIndex::build(black_box(bytes), Language::Rust))
    });

    let index = BracketIndex::build(bytes, Language::Rust);
    let probes: Vec<usize> = index.pairs().iter().map(|p| p.open_byte).collect();
    c.bench_function("syntax/brackets/lookup_1k_lines", |b| {
        b.iter(|| {
            let mut acc = 0usize;
            for &at in &probes {
                acc += index.matching(at).unwrap_or(0);
                acc += index.rainbow_depth(at).unwrap_or(0) as usize;
            }
            acc
        })
    });

    // One newline suggestion per line end (the pre-edit cursor
    // positions an editor would ask about while typing).
    let offsets: Vec<usize> = source.match_indices('\n').map(|(i, _)| i).collect();
    c.bench_function("syntax/indent/suggest_1k_lines", |b| {
        b.iter(|| {
            let mut acc = 0usize;
            for &at in &offsets {
                acc += suggest_indent(black_box(&source), at, Language::Rust, &options).len();
            }
            acc
        })
    });

    c.bench_function("syntax/fold/ranges_1k_lines", |b| {
        b.iter_batched(
            || Parser::new(*definition).unwrap(),
            |mut parser| {
                let tree = parser.parse(black_box(bytes), None).unwrap();
                folder.fold_ranges(&tree, bytes)
            },
            BatchSize::SmallInput,
        )
    });
}

criterion_group!(benches, syntax_structure_benches);
criterion_main!(benches);
