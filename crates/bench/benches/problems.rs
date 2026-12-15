use criterion::{black_box, criterion_group, criterion_main, Criterion};
use kestrel_tasks::problems::{parse_problems, ProblemParser};
use kestrel_tasks::test_results::{parse_gradle_console_tests, parse_junit_xml};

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

/// Recorded JUnit XML: 20 suites × 10 cases (2 failures each),
/// the shape `./gradlew test` leaves in `build/test-results`.
fn junit_xml_fixture() -> String {
    let mut xml = String::from("<testsuites>\n");
    for suite in 0..20 {
        xml.push_str(&format!(
            "<testsuite name=\"aoc.day{suite:02}.Day{suite:02}Test\" tests=\"10\" time=\"1.5\">\n"
        ));
        for case in 0..10 {
            if case == 3 {
                xml.push_str(&format!(
                    "<testcase name=\"part{case}()\" classname=\"aoc.Day{suite:02}Test\" time=\"0.01\">\
                     <failure message=\"expected: &lt;42&gt; but was: &lt;41&gt;\" \
                     type=\"org.opentest4j.AssertionFailedError\">\
                     org.opentest4j.AssertionFailedError: expected: &lt;42&gt; but was: &lt;41&gt;\n\
                     \tat org.junit.jupiter.api.Assertions.fail(Assertions.java:112)\n\
                     \tat aoc.Day{suite:02}Test.part{case}(Day{suite:02}Test.java:57)\n\
                     </failure></testcase>\n"
                ));
            } else {
                xml.push_str(&format!(
                    "<testcase name=\"part{case}()\" classname=\"aoc.Day{suite:02}Test\" time=\"0.01\"/>\n"
                ));
            }
        }
        xml.push_str("</testsuite>\n");
    }
    xml.push_str("</testsuites>\n");
    xml
}

/// Recorded Gradle console events: 200 tests, every 10th failed
/// with a printed exception + frames.
fn gradle_console_fixture() -> String {
    let mut out = String::from("> Task :test\n");
    for i in 0..200 {
        out.push_str(&format!("Day{:02}Test > part{}() ", i % 25 + 1, i));
        if i % 10 == 9 {
            out.push_str("FAILED\n");
            out.push_str("    org.opentest4j.AssertionFailedError: expected: <42> but was: <41>\n");
            out.push_str("        at org.junit.jupiter.api.Assertions.fail(Assertions.java:112)\n");
            out.push_str(&format!(
                "        at aoc.Day{:02}Test.part{}(Day{:02}Test.java:57)\n\n",
                i % 25 + 1,
                i,
                i % 25 + 1
            ));
        } else {
            out.push_str("PASSED\n");
        }
    }
    out.push_str("BUILD FAILED\n");
    out
}

fn test_result_benches(c: &mut Criterion) {
    let xml = junit_xml_fixture();
    c.bench_function("tasks/parse_junit_xml_200_cases", |b| {
        b.iter(|| black_box(parse_junit_xml(black_box(&xml)).map(|s| s.len())));
    });
    let console = gradle_console_fixture();
    c.bench_function("tasks/parse_gradle_console_200_cases", |b| {
        b.iter(|| black_box(parse_gradle_console_tests(black_box(&console)).len()));
    });
}

criterion_group!(benches, problem_benches, test_result_benches);
criterion_main!(benches);
