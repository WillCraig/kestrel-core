//! `bench-gate` — CI benchmark gate CLI (see [`kestrel_bench::gate`]).
//!
//! Compares a baseline criterion run (the PR's base) against a head run
//! (the PR head) in the same job, plus absolute budgets from
//! `crates/bench/budgets.toml`. Frame-path benches fail on a
//! noise-adjusted regression over the threshold (default 5%); any bench
//! over its absolute budget fails.
//!
//! ```text
//! bench-gate --base <criterion-dir> --head <criterion-dir>
//!            [--budgets crates/bench/budgets.toml]
//!            [--threshold 5 | 5% | 0.05]
//!            [--markdown <path>]
//!            [--allow-regression <justification>]
//! bench-gate --self-test
//! ```
//!
//! `--allow-regression <justification>` is the override: in CI it is only
//! passed when the PR carries the `bench-gate-override` label *and* a
//! `bench-gate justification:` line in its body (see ARCHITECTURE.md).
//! The justification may also come from the `BENCH_GATE_OVERRIDE_REASON`
//! environment variable.
//!
//! Exit codes: `0` pass (or self-test passed), `1` gate failure,
//! `2` usage / IO / parse error.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use kestrel_bench::gate::{
    compare, load_criterion_dir, parse_threshold_arg, run_self_test, Budgets, GateError,
    DEFAULT_THRESHOLD,
};

fn usage() -> &'static str {
    "usage: bench-gate --base <criterion-dir> --head <criterion-dir> \
     [--budgets <path>] [--threshold <5|5%|0.05>] [--markdown <path>] \
     [--allow-regression <justification>] | --self-test"
}

struct Args {
    base: Option<PathBuf>,
    head: Option<PathBuf>,
    budgets: PathBuf,
    threshold: f64,
    markdown: Option<PathBuf>,
    allow_regression: Option<String>,
    self_test: bool,
}

fn parse_args(argv: &[String]) -> Result<Args, String> {
    let mut args = Args {
        base: None,
        head: None,
        budgets: PathBuf::from("crates/bench/budgets.toml"),
        threshold: DEFAULT_THRESHOLD,
        markdown: None,
        allow_regression: std::env::var("BENCH_GATE_OVERRIDE_REASON")
            .ok()
            .filter(|v| !v.trim().is_empty()),
        self_test: false,
    };
    let mut iter = argv.iter().peekable();
    while let Some(arg) = iter.next() {
        // Support --flag=value as well as --flag value.
        let (flag, inline_value) = match arg.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => (flag, Some(value.to_string())),
            _ => (arg.as_str(), None),
        };
        let mut take_value = |name: &str| -> Result<String, String> {
            if let Some(value) = &inline_value {
                return Ok(value.clone());
            }
            iter.next()
                .cloned()
                .ok_or_else(|| format!("{name} requires a value\n{}", usage()))
        };
        match flag {
            "--self-test" => args.self_test = true,
            "--base" => args.base = Some(PathBuf::from(take_value("--base")?)),
            "--head" => args.head = Some(PathBuf::from(take_value("--head")?)),
            "--budgets" => args.budgets = PathBuf::from(take_value("--budgets")?),
            "--markdown" => {
                let value = take_value("--markdown")?;
                args.markdown = Some(PathBuf::from(value));
            }
            "--threshold" => {
                let value = take_value("--threshold")?;
                args.threshold =
                    parse_threshold_arg(&value).map_err(|e| format!("{e}\n{}", usage()))?;
            }
            "--allow-regression" => {
                let value = take_value("--allow-regression")?;
                if value.trim().is_empty() {
                    return Err(format!(
                        "--allow-regression requires a justification\n{}",
                        usage()
                    ));
                }
                args.allow_regression = Some(value);
            }
            "-h" | "--help" => return Err("help".into()),
            other => return Err(format!("unknown argument `{other}`\n{}", usage())),
        }
    }
    Ok(args)
}

fn run() -> Result<ExitCode, GateError> {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    if argv.iter().any(|a| a == "-h" || a == "--help") {
        println!("{}", usage());
        return Ok(ExitCode::SUCCESS);
    }
    let args = parse_args(&argv).map_err(GateError::Budgets)?;

    if args.self_test {
        let outcome = run_self_test()?;
        print!("{}", outcome.markdown);
        if outcome.passed() {
            println!("bench-gate self-test: PASS");
            return Ok(ExitCode::SUCCESS);
        }
        eprintln!("bench-gate self-test: FAIL");
        return Ok(ExitCode::from(1));
    }

    let (Some(base_dir), Some(head_dir)) = (&args.base, &args.head) else {
        eprintln!("both --base and --head are required\n{}", usage());
        return Ok(ExitCode::from(2));
    };

    let budgets = Budgets::load(&args.budgets)?;
    let base = load_criterion_dir(base_dir)?;
    for warning in &base.warnings {
        eprintln!("warning: {warning}");
    }
    let head = load_criterion_dir(head_dir)?;
    for warning in &head.warnings {
        eprintln!("warning: {warning}");
    }
    if head.benches.is_empty() {
        // An empty head run would make the gate vacuously pass; refuse.
        return Err(GateError::Criterion(format!(
            "no benchmarks found under {} — refusing to pass an empty run",
            head_dir.display()
        )));
    }

    let mut report = compare(&base.benches, &head.benches, &budgets, args.threshold)?;
    report.override_justification = args.allow_regression.clone();
    let markdown = report.to_markdown();

    match &args.markdown {
        Some(path) if path != Path::new("-") => {
            std::fs::write(path, &markdown).map_err(|e| GateError::Io {
                path: path.clone(),
                message: e.to_string(),
            })?;
        }
        _ => print!("{markdown}"),
    }

    if report.passed() {
        Ok(ExitCode::SUCCESS)
    } else {
        eprintln!(
            "bench-gate: FAIL (see summary; override requires the bench-gate-override \
             label plus a `bench-gate justification:` line in the PR body)"
        );
        Ok(ExitCode::from(1))
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(error) => {
            // Usage problems are reported by parse_args via GateError::Budgets
            // carrying the usage text; keep both on stderr with exit 2.
            eprintln!("bench-gate: {error}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_flags_and_threshold_forms() {
        let args = parse_args(&[
            "--base".into(),
            "b".into(),
            "--head=h".into(),
            "--threshold".into(),
            "10%".into(),
            "--allow-regression".into(),
            "because reasons".into(),
        ])
        .unwrap();
        assert_eq!(args.base, Some(PathBuf::from("b")));
        assert_eq!(args.head, Some(PathBuf::from("h")));
        assert_eq!(args.threshold, 0.10);
        assert_eq!(args.allow_regression.as_deref(), Some("because reasons"));
    }

    #[test]
    fn rejects_unknown_and_missing_values() {
        assert!(parse_args(&["--nope".into()]).is_err());
        assert!(parse_args(&["--base".into()]).is_err());
        assert!(parse_args(&["--allow-regression".into(), "  ".into()]).is_err());
    }
}
