//! Behaviour tests for the `bench-gate` binary: exit codes, the Markdown
//! report, and the override path, driven over fabricated criterion
//! directories exactly as CI produces them.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct Fixture {
    root: PathBuf,
    budgets: PathBuf,
    base: PathBuf,
    head: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
        let root = std::env::temp_dir().join(format!(
            "kestrel-bench-gate-cli-{}-{unique}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let fixture = Fixture {
            budgets: root.join("budgets.toml"),
            base: root.join("base"),
            head: root.join("head"),
            root,
        };
        fs::write(
            &fixture.budgets,
            "[[bench]]\nname = \"buffer/insert_x\"\nmax_ms = 100.0\nframe_path = true\n",
        )
        .unwrap();
        fixture
    }

    fn bench(&self, side: &Path, bench_id: &str, mean_ns: f64) {
        let dir = side.join(bench_id.replace('/', "_")).join("new");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("benchmark.json"),
            format!(
                "{{\"group_id\":\"{bench_id}\",\"full_id\":\"{bench_id}\",\
                 \"directory_name\":\"{}\"}}",
                bench_id.replace('/', "_")
            ),
        )
        .unwrap();
        fs::write(
            dir.join("estimates.json"),
            format!(
                "{{\"mean\":{{\"confidence_interval\":{{\"confidence_level\":0.95,\
                 \"lower_bound\":{},\"upper_bound\":{}}},\"point_estimate\":{},\
                 \"standard_error\":1.0}}}}",
                mean_ns * 0.95,
                mean_ns * 1.05,
                mean_ns
            ),
        )
        .unwrap();
    }

    fn run(&self, extra: &[&str]) -> Output {
        let mut args: Vec<String> = vec![
            "--base".into(),
            self.base.to_string_lossy().into_owned(),
            "--head".into(),
            self.head.to_string_lossy().into_owned(),
            "--budgets".into(),
            self.budgets.to_string_lossy().into_owned(),
        ];
        args.extend(extra.iter().map(|s| s.to_string()));
        Command::new(env!("CARGO_BIN_EXE_bench-gate"))
            .args(&args)
            .output()
            .unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn slowed_frame_path_bench_exits_1_with_markdown() {
    let fixture = Fixture::new();
    fixture.bench(&fixture.base, "buffer/insert_x", 1_000_000.0);
    fixture.bench(&fixture.head, "buffer/insert_x", 10_000_000.0); // +900%
    let report = fixture.root.join("report.md");
    let output = fixture.run(&["--markdown", report.to_string_lossy().as_ref()]);
    assert_eq!(
        output.status.code(),
        Some(1),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let markdown = fs::read_to_string(&report).unwrap();
    assert!(markdown.contains("Result: FAIL"), "markdown:\n{markdown}");
    assert!(markdown.contains("REGRESSION"), "markdown:\n{markdown}");
    assert!(
        markdown.contains("buffer/insert_x"),
        "markdown:\n{markdown}"
    );
}

#[test]
fn unchanged_run_exits_0() {
    let fixture = Fixture::new();
    fixture.bench(&fixture.base, "buffer/insert_x", 100_000.0);
    fixture.bench(&fixture.head, "buffer/insert_x", 100_000.0);
    let output = fixture.run(&[]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Result: PASS"), "stdout:\n{stdout}");
}

#[test]
fn override_with_justification_exits_0_and_banners() {
    let fixture = Fixture::new();
    fixture.bench(&fixture.base, "buffer/insert_x", 1_000_000.0);
    fixture.bench(&fixture.head, "buffer/insert_x", 10_000_000.0);
    let output = fixture.run(&["--allow-regression", "traded for a documented win"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("override"), "stdout:\n{stdout}");
    assert!(
        stdout.contains("traded for a documented win"),
        "stdout:\n{stdout}"
    );
}

#[test]
fn missing_directories_exit_2() {
    let fixture = Fixture::new();
    let output = fixture.run(&[]);
    assert_eq!(
        output.status.code(),
        Some(2),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn empty_head_run_exits_2_not_vacuous_pass() {
    let fixture = Fixture::new();
    fixture.bench(&fixture.base, "buffer/insert_x", 100_000.0);
    fs::create_dir_all(&fixture.head).unwrap();
    let output = fixture.run(&[]);
    assert_eq!(
        output.status.code(),
        Some(2),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn help_exits_0() {
    let output = Command::new(env!("CARGO_BIN_EXE_bench-gate"))
        .arg("--help")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&output.stdout).contains("usage: bench-gate"));
}

#[test]
fn self_test_mode_exits_0() {
    let output = Command::new(env!("CARGO_BIN_EXE_bench-gate"))
        .args(["--self-test"])
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("slowed frame-path bench trips"),
        "stdout:\n{stdout}"
    );
    assert!(stdout.contains("self-test: PASS"), "stdout:\n{stdout}");
}
