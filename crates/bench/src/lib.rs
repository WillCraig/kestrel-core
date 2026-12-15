//! Benchmark fixtures shared by the criterion benches in benches/.
//!
//! Also home of the CI benchmark gate ([`gate`]): absolute budgets in
//! `budgets.toml` plus the noise-adjusted regression check the
//! `.github/workflows/bench.yml` workflow runs on every PR.

/// CI benchmark gate: budgets, criterion-result comparison, and the
/// deliberately-slowed self-test. See the module docs for how verdicts
/// are reached and how parallel PRs add budget entries.
pub mod gate;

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

/// Generates `lines` lines cycling through ASCII code, CJK, emoji ZWJ
/// sequences, combining accents and tab-indented text, for display-width
/// benchmarks (`kestrel-text`).
pub fn mixed_width_lines(lines: usize) -> Vec<String> {
    const TEMPLATES: [&str; 5] = [
        "    let value_{i} = compute(input, 42);",
        "// 中文注释：计算偏移量 {i} 并返回列宽结果",
        "let label = \"👨‍👩‍👧‍👦👋🏽🇺🇸\"; // {i}",
        "let café = résumé(\"e\u{301}\", {i});",
        "\tfn step_{i}(x: i32) -> i32 {\tx + {i}\t}",
    ];
    (0..lines)
        .map(|i| TEMPLATES[i % TEMPLATES.len()].replace("{i}", &i.to_string()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_text_has_requested_lines() {
        let t = sample_text(100);
        assert_eq!(t.lines().count(), 100);
        assert_eq!(kestrel_buffer::Buffer::from_text(&t).line_count(), 101);
    }
}
