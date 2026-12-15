//! Benchmark fixtures shared by the criterion benches in benches/.

/// Generates "lines" lines of code-like text.
pub fn sample_text(lines: usize) -> String {
    let mut s = String::with_capacity(lines * 40);
    for i in 0..lines {
        s.push_str("    let value_");
        s.push_str(&i.to_string());
        s.push_str(" = compute(input, 42);\n");
    }
    s
}

/// Generates approximately "lines" lines of valid Rust code (structs,
/// impls, functions, consts, comments) for parse/highlight benches.
///
/// Output is exactly "lines" lines when "lines" is a multiple of the
/// 6-line block size; otherwise a final block is followed by filler
/// comment lines so the count is exact.
pub fn sample_rust(lines: usize) -> String {
    const BLOCK: &str = "\
pub struct Counter{i} { value: i64 }
impl Counter{i} { fn add(&mut self, delta: i64) -> i64 { self.value += delta; self.value } }
pub fn compute_{i}(input: i64) -> i64 { let mut c = Counter{i} { value: input }; c.add(1) }
const LIMIT_{i}: i64 = 42;
const ENABLED_{i}: bool = true;
// kestrel sample block {i}
";
    let mut s = String::with_capacity(lines * 48);
    let mut written = 0usize;
    let mut block = 0usize;
    while written + 6 <= lines {
        s.push_str(&BLOCK.replace("{i}", &block.to_string()));
        written += 6;
        block += 1;
    }
    while written < lines {
        s.push_str("// filler\n");
        written += 1;
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_rust_has_requested_lines_and_parses() {
        let source = sample_rust(600);
        assert_eq!(source.lines().count(), 600);
        assert_eq!(sample_rust(7).lines().count(), 7);
        assert_eq!(sample_rust(0), "");
        let registry = kestrel_syntax::LanguageRegistry::builtin();
        let mut parser = registry.parser(kestrel_syntax::Language::Rust).unwrap();
        let tree = parser.parse_str(&source, None).unwrap();
        assert!(!tree.has_error(), "sample_rust must be valid Rust");
    }

    #[test]
    fn sample_text_has_requested_lines() {
        let t = sample_text(100);
        assert_eq!(t.lines().count(), 100);
        assert_eq!(kestrel_buffer::Buffer::from_text(&t).line_count(), 101);
    }
}
