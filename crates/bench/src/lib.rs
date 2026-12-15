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
