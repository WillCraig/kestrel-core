use criterion::{black_box, criterion_group, criterion_main, Criterion};
use kestrel_tasks::problems::{parse_problems, ProblemParser};

/// Recorded cargo/rustc output block with two diagnostics, repeated
/// to a realistic build-log size. The parse is line-oriented and
/// allocation-light per line, so this measures the matcher scan over
/// a quarter megabyte of typical output.
const BLOCK: &str = "\
   Compiling demo v0.1.0 (/home/dev/demo)
warning: unused variable: `y`
  --> src/main.rs:2:9
   |
 2 |     let y = 3;
   |         ^
   |
   = note: `#[warn(unused_variables)]` on by default

error[E0308]: mismatched types
  --> src/main.rs:4:13
   |
 4 |     let x: i32 = \"hello\";
   |                ^^^^^^^ expected integer, found `&str`
   |
   = note: expected type `i32`
             found type `&str`

error: could not compile `demo` (bin \"demo\") due to 1 previous error
";

fn recorded_output() -> String {
    let mut text = String::with_capacity(256 * 1024);
    while text.len() < 256 * 1024 {
        text.push_str(BLOCK);
    }
    text
}

fn problem_benches(c: &mut Criterion) {
    let text = recorded_output();
    c.bench_function("tasks/parse_problems_recorded_256kib", |b| {
        b.iter(|| black_box(parse_problems(black_box(&text))));
    });
    c.bench_function("tasks/feed_problems_streaming_256kib", |b| {
        b.iter(|| {
            let mut parser = ProblemParser::default();
            // Feed in 1 KiB slices snapped to char boundaries, the
            // shape of split `Output` frames arriving live.
            let mut at = 0;
            while at < text.len() {
                let mut end = (at + 1024).min(text.len());
                while end < text.len() && !text.is_char_boundary(end) {
                    end += 1;
                }
                parser.feed(black_box(&text[at..end]));
                at = end;
            }
            parser.finish();
            black_box(parser.problems().len())
        });
    });
}

criterion_group!(benches, problem_benches);
criterion_main!(benches);
