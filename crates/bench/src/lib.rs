//! Benchmark fixtures shared by the criterion benches in benches/.
//!
//! Realistic editor workloads live in [`workloads`].
//!
//! Also home of the CI benchmark gate ([`gate`]): absolute budgets in
//! budgets.toml plus the noise-adjusted regression check the
//! .github/workflows/bench.yml workflow runs on every PR.

/// CI benchmark gate: budgets, criterion-result comparison, and the
/// deliberately-slowed self-test. See the module docs for how verdicts
/// are reached and how parallel PRs add budget entries.
pub mod gate;
pub mod workloads;

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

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

/// A fresh, not-yet-created directory path under the system temp dir,
/// unique per call. Pair with [`generate_file_tree`] and
/// [`remove_generated_tree`].
pub fn generated_tree_root(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    std::env::temp_dir().join(format!(
        "kestrel-bench-{tag}-{}-{nanos}",
        std::process::id()
    ))
}

/// Generates a project-shaped fixture tree under `root`:
/// `dir_{top}/sub_{sub}/file_{n}.rs` for each combination, and returns
/// the number of files created. With `(100, 10, 100)` this is the
/// 100k-file tree used by the scanner benches.
pub fn generate_file_tree(
    root: &Path,
    top_dirs: usize,
    sub_dirs_per_top: usize,
    files_per_subdir: usize,
) -> usize {
    let mut total = 0usize;
    for top in 0..top_dirs {
        for sub in 0..sub_dirs_per_top {
            let dir = root
                .join(format!("dir_{top:03}"))
                .join(format!("sub_{sub:03}"));
            std::fs::create_dir_all(&dir).expect("create generated fixture directory");
            for file in 0..files_per_subdir {
                std::fs::write(dir.join(format!("file_{file:04}.rs")), b"// fixture\n")
                    .expect("write generated fixture file");
                total += 1;
            }
        }
    }
    total
}

/// Best-effort removal of a tree made by [`generate_file_tree`].
pub fn remove_generated_tree(root: &Path) {
    let _ = std::fs::remove_dir_all(root);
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

    #[test]
    fn generated_file_tree_creates_requested_files() {
        let root = generated_tree_root("fixture-test");
        let total = generate_file_tree(&root, 2, 2, 3);
        assert_eq!(total, 12);
        assert!(root.join("dir_001/sub_001/file_0002.rs").is_file());
        assert!(root.join("dir_000/sub_000/file_0000.rs").is_file());
        remove_generated_tree(&root);
        assert!(!root.exists());
    }
}
