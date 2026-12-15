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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hot_path_benches_have_budget_entries() {
        // Every hot-path bench must appear in budgets.toml so the CI bench
        // gate can enforce it; keep this list in step with benches/core.rs.
        let budgets = include_str!("../budgets.toml");
        for bench in [
            "search/project_50k_files/literal/50000",
            "search/project_50k_files/regex/50000",
            "search/project_50k_files/streaming_parallel/50000",
        ] {
            assert!(
                budgets.contains(bench),
                "budgets.toml is missing an entry for {bench}"
            );
        }
    }

    #[test]
    fn sample_text_has_requested_lines() {
        let t = sample_text(100);
        assert_eq!(t.lines().count(), 100);
        assert_eq!(kestrel_buffer::Buffer::from_text(&t).line_count(), 101);
    }
}
