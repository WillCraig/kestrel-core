//! CI benchmark gate: absolute budgets plus a noise-adjusted regression
//! check of a pull request's criterion results against `main`.
//!
//! This module is the enforcement half of the budgets in
//! `crates/bench/budgets.toml` (see ARCHITECTURE.md, "Benchmark gate in
//! CI"). The `bench-gate` binary (`src/bin/bench-gate.rs`) is a thin CLI
//! over it; [`scripts/bench-gate`](../../../scripts/bench-gate) wraps that
//! binary for humans.
//!
//! # How a verdict is reached
//!
//! For every benchmark present in the head (PR) criterion run:
//!
//! 1. **Absolute budget.** If `budgets.toml` lists the bench and the head
//!    mean exceeds `max_ms`, the bench fails — regardless of what `main`
//!    did. Budgets are sized for GitHub-hosted runners, with generous
//!    headroom over local numbers, so they catch order-of-magnitude
//!    regressions rather than jitter.
//! 2. **Regression (frame-path benches only).** A bench regresses when
//!    the mean grew by more than the threshold (default
//!    [`DEFAULT_THRESHOLD`](crate::gate::DEFAULT_THRESHOLD) = 5%) over the baseline run in the same job,
//!    *and* that conclusion survives the noise adjustment: the lower
//!    bound of the change — `(head CI lower bound − baseline CI upper
//!    bound) / baseline mean`, using each run's 95% confidence interval
//!    — is itself over the threshold. Requiring the adjusted bound, not
//!    merely non-overlapping intervals, matters on shared runners: a
//!    bench whose point estimate lands at +5.02% with tight within-run
//!    intervals but no code change behind it is sequential-run drift,
//!    not a proven >5% regression. Moves past the threshold that don't
//!    survive the adjustment are reported as noise-suspect, not failed.
//!    The adjusted delta must also exceed
//!    [`MIN_REGRESSION_DELTA_NS`](crate::gate::MIN_REGRESSION_DELTA_NS)
//!    (1 ms): shared-runner benches drift far beyond their within-run
//!    intervals between sequential runs (and across binaries with
//!    identical source, via code layout), and a sub-1ms per-iteration
//!    move is at most an eighth of the 8 ms frame budget. The adjusted
//!    change must also prove a >25% move
//!    ([`MIN_PROVEN_REGRESSION_FRACTION`](crate::gate::MIN_PROVEN_REGRESSION_FRACTION)):
//!    cross-binary layout effects on identical source reach ~20% on
//!    ms-scale benches, systematically, across every re-measurement.
//!
//! Benches that are new (no baseline), removed (no head result), or listed
//! in `budgets.toml` but not run (no head result) are reported as warnings.
//! The last case is deliberate: several parallel PRs add budget entries for
//! benches that land in a different PR, and the union budgets file must not
//! fail a run just because a sibling bench has not merged yet.
//!
//! # Tolerating parallel additions to `budgets.toml`
//!
//! The parser accepts entries in either form other PRs already use
//! (`name` + `max_ms`, or `name` + `max_ns_per_iter` as merged from
//! #58/#59), ignores unknown fields, treats `frame_path` as
//! optional (inferring it from the bench name when absent — see
//! [`infer_frame_path`](crate::gate::infer_frame_path)), and deduplicates repeated names keeping the
//! strictest (smallest) budget. Adding an entry therefore never requires
//! touching this code.
//!
//! # Inputs are never trusted to be well-formed
//!
//! `budgets.toml` and criterion's `estimates.json`/`benchmark.json` files
//! are produced by whatever code a PR contains, so every parser here
//! returns `Err` on malformed input instead of panicking, and malformed
//! per-bench files degrade to warnings in [`load_criterion_dir`](crate::gate::load_criterion_dir). There is
//! deliberately no cargo-fuzz target: these files are generated inside CI
//! by the bench binary itself rather than arriving as external bytes, and
//! the never-panic property is covered by tear-pbt properties over arbitrary bytes
//! (see the tests in this module). Revisit if the gate ever accepts
//! uploaded results.
//!
//! # Example
//!
//! ```
//! use kestrel_bench::gate::{compare, Budgets, DEFAULT_THRESHOLD};
//! use std::collections::BTreeMap;
//!
//! let budgets = Budgets::from_toml_str(
//!     "[[bench]]\nname = \"buffer/insert_middle\"\nmax_ms = 1.0\nframe_path = true\n",
//! )
//! .unwrap();
//! let report = compare(&BTreeMap::new(), &BTreeMap::new(), &budgets, DEFAULT_THRESHOLD).unwrap();
//! assert!(report.passed());
//! ```

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;

/// Default regression threshold: a frame-path bench fails when its mean
/// time grows by more than this fraction over the baseline run.
pub const DEFAULT_THRESHOLD: f64 = 0.05;

/// Minimum absolute size of a proven regression, in nanoseconds per
/// iteration: the noise-adjusted delta (head CI lower bound minus
/// baseline CI upper bound) must also exceed this floor.
///
/// Why: benches on shared runners drift between sequential runs far
/// more than their within-run intervals suggest — sub-microsecond
/// benches by 5–10% (tight CIs from millions of samples), and even
/// sub-millisecond memory-bound benches by ~50% between binaries
/// with identical source (code-layout luck; observed in CI on
/// unchanged movement benches at +8.7%/2.3 µs, +5.8%/116 ns, +47% on
/// a ~100 µs move_down bench across four measurements, and +13.4%
/// (219 µs) on a 1.7 ms fuzzy-search bench across three measurements
/// — all with byte-identical bench and library source). The floor is
/// therefore 1 ms: an eighth of the 8 ms keystroke-to-pixel frame
/// budget. The absolute budgets in `budgets.toml` still catch
/// catastrophic moves at any scale, and genuine algorithmic
/// regressions on frame-path benches are ms-scale or breach those
/// budgets; what the floor rejects is cross-binary layout luck and
/// runner drift masquerading as a proven move.
pub const MIN_REGRESSION_DELTA_NS: f64 = 1_000_000.0;

/// Minimum noise-adjusted (CI lower-bound) fractional move that counts
/// as *proven* regression, on top of the reporting threshold: the
/// adjusted change must exceed this fraction of the baseline mean.
///
/// Why 25%: with identical source, different binaries (any link-context
/// change — a new bench, a new dependency — shifts code layout) measure
/// systematically differently on shared runners, consistently across
/// repeated measurement rounds: CI-bound moves of ~18% on a 15 ms
/// fuzzy-search bench and ~11% on a 1.7 ms one observed in CI, on top
/// of the sub-ms-scale swings the absolute floor absorbs. A relative
/// floor alone (the 5% reporting threshold) therefore cannot
/// distinguish layout luck from a real regression on ms-scale benches;
/// a proven bound beyond 25% can, and genuine algorithmic regressions
/// (what this gate exists to catch) are rarely subtle. Moves between
/// the reporting threshold and this bound are reported as NOISE?.
pub const MIN_PROVEN_REGRESSION_FRACTION: f64 = 0.25;

/// Errors the gate can report. Malformed input is an error value, never a
/// panic: bench and budget files come from the PR under test.
#[derive(Debug)]
pub enum GateError {
    /// An input file could not be read.
    Io {
        /// Path that could not be read.
        path: PathBuf,
        /// Human-readable cause.
        message: String,
    },
    /// `budgets.toml` (or an in-memory equivalent) was malformed or failed
    /// validation.
    Budgets(String),
    /// A criterion directory was malformed or contained no usable results.
    Criterion(String),
    /// A command-line threshold could not be parsed.
    Threshold(String),
}

impl fmt::Display for GateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GateError::Io { path, message } => {
                write!(f, "cannot read {}: {message}", path.display())
            }
            GateError::Budgets(message) => write!(f, "invalid budgets: {message}"),
            GateError::Criterion(message) => write!(f, "invalid criterion results: {message}"),
            GateError::Threshold(message) => write!(f, "invalid threshold: {message}"),
        }
    }
}

impl std::error::Error for GateError {}

/// One `[[bench]]` entry from `budgets.toml`: a criterion bench id and the
/// maximum mean time it may take on a GitHub-hosted runner.
#[derive(Debug, Clone, PartialEq)]
pub struct Budget {
    /// Full criterion bench id, e.g. `buffer/insert_middle_100k_lines`.
    pub name: String,
    /// Maximum permitted mean time, in milliseconds.
    pub max_ms: f64,
    /// Whether the bench is on the frame path (regression-gated). `None`
    /// when the entry omits the field; see [`Budget::is_frame_path`].
    pub frame_path: Option<bool>,
}

impl Budget {
    /// Effective frame-path flag: the explicit `frame_path` field when the
    /// entry declares one, otherwise inferred from the bench name by
    /// [`infer_frame_path`].
    pub fn is_frame_path(&self) -> bool {
        self.frame_path
            .unwrap_or_else(|| infer_frame_path(&self.name))
    }
}

/// Infers frame-path membership from a bench id for budget entries that do
/// not declare `frame_path` explicitly.
///
/// Frame-path benches are the ones ARCHITECTURE.md lists for the regression
/// gate: buffer edits, layout, display-list build, highlight update, and
/// fuzzy search. Everything else (loads, anchor resolution, …) is still
/// budget-checked but does not fail CI on a >5% move alone.
///
/// # Example
///
/// ```
/// use kestrel_bench::gate::infer_frame_path;
///
/// assert!(infer_frame_path("buffer/insert_middle_100k_lines"));
/// assert!(infer_frame_path("text/layout_viewport_60_warm"));
/// assert!(infer_frame_path("render/encode_60_line_viewport"));
/// assert!(infer_frame_path("search/fuzzy_10k_paths"));
/// assert!(!infer_frame_path("buffer/load_100k_lines"));
/// assert!(!infer_frame_path("buffer/anchor_resolve_10k_no_edits"));
/// ```
pub fn infer_frame_path(name: &str) -> bool {
    // Buffer edits are on the keystroke path; loads and anchor resolution
    // are not listed as frame path in ARCHITECTURE.md.
    if let Some(rest) = name.strip_prefix("buffer/") {
        if rest.starts_with("anchor") {
            return false;
        }
        return rest.starts_with("insert") || rest.contains("edit");
    }
    name.starts_with("index/")
        || name.starts_with("movement/")
        || name.starts_with("editor/")
        || name.starts_with("text/layout")
        || name.starts_with("text/hit_test")
        || (name.starts_with("text/")
            && (name.contains("column")
                || name.contains("display_columns")
                || name.contains("incremental_edit")))
        || name.starts_with("render/encode")
        || name.starts_with("render/decode")
        || name.starts_with("render/display")
        || name.contains("highlight")
        || name.starts_with("search/fuzzy")
        || name.contains("/fuzzy")
}

/// A parsed, validated, deduplicated `budgets.toml`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Budgets {
    benches: BTreeMap<String, Budget>,
}

/// Wire shape of `budgets.toml`. Unknown fields are ignored by serde, which
/// is what lets parallel PRs add fields or entries without breaking a gate
/// built from an older checkout.
#[derive(Debug, Deserialize)]
struct BudgetsFile {
    #[serde(default)]
    bench: Vec<BudgetEntry>,
}

#[derive(Debug, Deserialize)]
struct BudgetEntry {
    name: String,
    /// Budget in milliseconds (float or int in TOML). Kept as a generic
    /// `toml::Value` so integer spellings deserialize too.
    #[serde(default)]
    max_ms: Option<toml::Value>,
    /// Budget in nanoseconds per criterion iteration (the spelling
    /// merged from #58/#59, required for throughput benches whose one
    /// iteration is a whole batch). Also kept generic for int/float.
    #[serde(default)]
    max_ns_per_iter: Option<toml::Value>,
    #[serde(default)]
    frame_path: Option<bool>,
}

/// Numeric TOML value (int or float) as `f64`, if it is numeric at all.
fn toml_number(value: &toml::Value) -> Option<f64> {
    value
        .as_float()
        .or_else(|| value.as_integer().map(|i| i as f64))
}

impl Budgets {
    /// Parses `budgets.toml` contents.
    ///
    /// Tolerates entries written in either spelling already in use:
    /// `max_ms` (float or int, milliseconds per iteration) or
    /// `max_ns_per_iter` (integer nanoseconds per criterion iteration,
    /// from #58/#59 — estimates.json divides batch/throughput benches
    /// by iteration, so this is the correct unit there). If both are
    /// present the strictest wins. Also tolerates unknown extra fields
    /// and repeated names (strictest budget wins). Rejects empty names
    /// and missing, non-positive, or non-finite budgets.
    ///
    /// # Example
    ///
    /// ```
    /// use kestrel_bench::gate::Budgets;
    ///
    /// let budgets = Budgets::from_toml_str("[[bench]]\nname = \"a/b\"\nmax_ms = 2.5\n").unwrap();
    /// assert_eq!(budgets.len(), 1);
    /// assert_eq!(budgets.for_name("a/b").unwrap().max_ms, 2.5);
    /// ```
    pub fn from_toml_str(contents: &str) -> Result<Self, GateError> {
        let file: BudgetsFile =
            toml::from_str(contents).map_err(|e| GateError::Budgets(e.to_string()))?;
        let mut benches: BTreeMap<String, Budget> = BTreeMap::new();
        for entry in file.bench {
            if entry.name.trim().is_empty() {
                return Err(GateError::Budgets("bench entry with empty name".into()));
            }
            let mut candidates: Vec<f64> = Vec::new();
            if let Some(value) = &entry.max_ms {
                candidates.push(toml_number(value).ok_or_else(|| {
                    GateError::Budgets(format!(
                        "bench `{}` has non-numeric max_ms {value}",
                        entry.name
                    ))
                })?);
            }
            if let Some(value) = &entry.max_ns_per_iter {
                let ns = toml_number(value).ok_or_else(|| {
                    GateError::Budgets(format!(
                        "bench `{}` has non-numeric max_ns_per_iter {value}",
                        entry.name
                    ))
                })?;
                candidates.push(ns / 1_000_000.0);
            }
            let max_ms = candidates.into_iter().fold(f64::INFINITY, f64::min);
            if !max_ms.is_finite() || max_ms <= 0.0 {
                return Err(GateError::Budgets(format!(
                    "bench `{}` needs max_ms or max_ns_per_iter, finite and > 0",
                    entry.name
                )));
            }
            let budget = Budget {
                name: entry.name.clone(),
                max_ms,
                frame_path: entry.frame_path,
            };
            match benches.get_mut(&entry.name) {
                // Duplicate name (e.g. after merging parallel PRs that each
                // created budgets.toml): keep the strictest budget, and let
                // an explicit frame_path=true from any copy win.
                Some(existing) => {
                    if budget.max_ms < existing.max_ms {
                        existing.max_ms = budget.max_ms;
                    }
                    if budget.frame_path == Some(true) {
                        existing.frame_path = Some(true);
                    }
                }
                None => {
                    benches.insert(entry.name, budget);
                }
            }
        }
        Ok(Budgets { benches })
    }

    /// Loads and parses a budgets file from disk.
    pub fn load(path: &Path) -> Result<Self, GateError> {
        let contents = fs::read_to_string(path).map_err(|e| GateError::Io {
            path: path.to_path_buf(),
            message: e.to_string(),
        })?;
        Self::from_toml_str(&contents)
    }

    /// Builds budgets in memory (used by the self-test and by callers that
    /// construct entries programmatically). Validates like
    /// [`Budgets::from_toml_str`].
    pub fn from_entries(entries: Vec<Budget>) -> Result<Self, GateError> {
        let mut benches = BTreeMap::new();
        for budget in entries {
            if budget.name.trim().is_empty() {
                return Err(GateError::Budgets("bench entry with empty name".into()));
            }
            if !budget.max_ms.is_finite() || budget.max_ms <= 0.0 {
                return Err(GateError::Budgets(format!(
                    "bench `{}` has invalid max_ms {} (must be finite and > 0)",
                    budget.name, budget.max_ms
                )));
            }
            benches.insert(budget.name.clone(), budget);
        }
        Ok(Budgets { benches })
    }

    /// Number of distinct benches with a budget.
    pub fn len(&self) -> usize {
        self.benches.len()
    }

    /// Whether no budgets are configured.
    pub fn is_empty(&self) -> bool {
        self.benches.is_empty()
    }

    /// All budgets, sorted by bench name.
    pub fn iter(&self) -> impl Iterator<Item = &Budget> {
        self.benches.values()
    }

    /// The budget for one bench id, if any.
    pub fn for_name(&self, name: &str) -> Option<&Budget> {
        self.benches.get(name)
    }
}

/// Mean-time estimate for one benchmark, in nanoseconds, as written by
/// criterion in `estimates.json`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Estimate {
    /// Point estimate of the mean iteration time, in nanoseconds.
    pub mean_ns: f64,
    /// Lower bound of the mean's 95% confidence interval, in nanoseconds.
    pub lower_ns: f64,
    /// Upper bound of the mean's 95% confidence interval, in nanoseconds.
    pub upper_ns: f64,
}

#[derive(Debug, Deserialize)]
struct EstimatesFile {
    mean: StatFile,
}

#[derive(Debug, Deserialize)]
struct StatFile {
    point_estimate: f64,
    confidence_interval: ConfidenceIntervalFile,
}

#[derive(Debug, Deserialize)]
struct ConfidenceIntervalFile {
    lower_bound: f64,
    upper_bound: f64,
}

impl Estimate {
    /// Parses one criterion `estimates.json` document. Returns `Err` —
    /// never panics — on truncated, forged, or nonsensical input
    /// (non-finite, negative, or internally inconsistent values).
    pub fn parse(contents: &[u8]) -> Result<Self, GateError> {
        let file: EstimatesFile = serde_json::from_slice(contents)
            .map_err(|e| GateError::Criterion(format!("malformed estimates.json: {e}")))?;
        let estimate = Estimate {
            mean_ns: file.mean.point_estimate,
            lower_ns: file.mean.confidence_interval.lower_bound,
            upper_ns: file.mean.confidence_interval.upper_bound,
        };
        estimate.validate()?;
        Ok(estimate)
    }

    /// Checks the estimate is finite, non-negative, and ordered.
    fn validate(&self) -> Result<(), GateError> {
        for (label, value) in [
            ("mean", self.mean_ns),
            ("lower bound", self.lower_ns),
            ("upper bound", self.upper_ns),
        ] {
            if !value.is_finite() || value < 0.0 {
                return Err(GateError::Criterion(format!(
                    "estimate {label} is {value}, expected finite and >= 0"
                )));
            }
        }
        if self.lower_ns > self.upper_ns {
            return Err(GateError::Criterion(format!(
                "estimate confidence interval is inverted ({} > {})",
                self.lower_ns, self.upper_ns
            )));
        }
        if self.mean_ns < self.lower_ns || self.mean_ns > self.upper_ns {
            return Err(GateError::Criterion(format!(
                "estimate mean {} lies outside its confidence interval [{}, {}]",
                self.mean_ns, self.lower_ns, self.upper_ns
            )));
        }
        Ok(())
    }

    /// Mean iteration time in milliseconds.
    pub fn mean_ms(&self) -> f64 {
        self.mean_ns / 1_000_000.0
    }

    /// Whether `self` is statistically distinguishable from `baseline`:
    /// our confidence interval sits entirely above theirs.
    pub fn significantly_above(&self, baseline: &Estimate) -> bool {
        self.lower_ns > baseline.upper_ns
    }
}

#[derive(Debug, Deserialize)]
struct BenchmarkFile {
    full_id: String,
}

/// Result for one benchmark from a criterion run.
#[derive(Debug, Clone, PartialEq)]
pub struct BenchResult {
    /// Full criterion bench id (`group/function`), from `benchmark.json`
    /// when available, else derived from the directory name.
    pub name: String,
    /// Flattened directory name criterion used on disk.
    pub directory_name: String,
    /// Mean-time estimate.
    pub estimate: Estimate,
}

/// A loaded criterion directory: results keyed by bench id, plus
/// non-fatal problems seen while loading (malformed per-bench files are
/// skipped with a warning rather than failing the whole gate).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LoadedCriterion {
    /// Bench results keyed by full bench id.
    pub benches: BTreeMap<String, BenchResult>,
    /// Warnings for skipped or deduplicated files.
    pub warnings: Vec<String>,
}

/// Loads every benchmark under a criterion output directory.
///
/// Criterion writes `<root>/<flattened bench>/<baseline>/estimates.json`
/// plus a sibling `benchmark.json` carrying the full bench id. The `new/`
/// copy is always the most recent run in that directory, while named
/// baselines may be stale snapshots from earlier runs in a reused
/// directory, so this loader prefers `new/` over named baselines and
/// otherwise takes results in deterministic path order. (In CI each run
/// uses a fresh target directory, where `new/` and the saved baseline
/// are the same run anyway.) Criterion's `change/` directory — its
/// fractional-change comparison against a previous baseline, in
/// different units — is skipped entirely: treating it as a result
/// once manufactured a fake 0 ns baseline in CI. Deduplication is by
/// separator-normalised id, so a result named from `benchmark.json`
/// (`group/function`) and one named from the flattened directory
/// (`group_function`) still collide correctly. Malformed per-bench
/// files become warnings; a missing directory is an error.
pub fn load_criterion_dir(root: &Path) -> Result<LoadedCriterion, GateError> {
    if !root.is_dir() {
        return Err(GateError::Criterion(format!(
            "criterion directory {} does not exist or is not a directory",
            root.display()
        )));
    }
    let mut estimate_files: Vec<PathBuf> = Vec::new();
    collect_estimates(root, &mut estimate_files)?;
    estimate_files.sort();

    let mut loaded = LoadedCriterion::default();
    // Baseline-dir rank per normalised bench id: `new/` (the latest run)
    // beats any named baseline snapshot. Keyed by the separator-folded
    // id so full (`group/function`) and flattened (`group_function`)
    // spellings of the same bench deduplicate against each other.
    let mut rank_by_key: BTreeMap<String, u8> = BTreeMap::new();
    let mut name_by_key: BTreeMap<String, String> = BTreeMap::new();
    for file in estimate_files {
        let baseline_dir = file
            .parent()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if baseline_dir == "change" {
            // Criterion's fractional-change comparison artifact, not a
            // bench result (different units; values near zero).
            continue;
        }
        let rank = if baseline_dir == "new" { 0 } else { 1 };
        let result = match load_one(&file) {
            Ok(result) => result,
            Err(message) => {
                loaded
                    .warnings
                    .push(format!("{}: {message}", file.display()));
                continue;
            }
        };
        let dedupe_key = key_for(&result.name);
        match rank_by_key.get(&dedupe_key) {
            Some(existing) if *existing <= rank => {
                loaded.warnings.push(format!(
                    "{}: duplicate result for `{}` ignored (preferring {} result)",
                    file.display(),
                    result.name,
                    if *existing == 0 { "new/" } else { "first" }
                ));
            }
            _ => {
                if let Some(old_name) = name_by_key.get(&dedupe_key) {
                    loaded.benches.remove(old_name);
                }
                rank_by_key.insert(dedupe_key.clone(), rank);
                name_by_key.insert(dedupe_key, result.name.clone());
                loaded.benches.insert(result.name.clone(), result);
            }
        }
    }
    Ok(loaded)
}

fn collect_estimates(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), GateError> {
    let entries = fs::read_dir(dir).map_err(|e| GateError::Io {
        path: dir.to_path_buf(),
        message: e.to_string(),
    })?;
    for entry in entries {
        let entry = entry.map_err(|e| GateError::Io {
            path: dir.to_path_buf(),
            message: e.to_string(),
        })?;
        let path = entry.path();
        if path.is_dir() {
            collect_estimates(&path, out)?;
        } else if path.file_name().is_some_and(|n| n == "estimates.json") {
            out.push(path);
        }
    }
    Ok(())
}

fn load_one(estimates_path: &Path) -> Result<BenchResult, String> {
    let read =
        |path: &Path| fs::read(path).map_err(|e| format!("cannot read {}: {e}", path.display()));
    let estimate = Estimate::parse(&read(estimates_path)?).map_err(|e| e.to_string())?;

    let baseline_dir = estimates_path.parent().unwrap_or(Path::new(""));
    let bench_dir = baseline_dir.parent().unwrap_or(Path::new(""));
    let directory_name = bench_dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();

    // benchmark.json carries the authoritative full id ("group/function");
    // fall back to the flattened directory name, which the budget lookup
    // also accepts via_/separator-tolerant matching in `key_for`.
    let name = match fs::read(baseline_dir.join("benchmark.json")) {
        Ok(bytes) => serde_json::from_slice::<BenchmarkFile>(&bytes)
            .map(|b| b.full_id)
            .unwrap_or_else(|_| directory_name.clone()),
        Err(_) => directory_name.clone(),
    };
    Ok(BenchResult {
        name,
        directory_name,
        estimate,
    })
}

/// Per-bench gate outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Within budget and not regressed.
    Pass,
    /// Grew by more than the threshold on a frame-path bench, with the
    /// noise-adjusted (CI lower-bound) change proven past
    /// [`MIN_PROVEN_REGRESSION_FRACTION`] and the delta past
    /// [`MIN_REGRESSION_DELTA_NS`]. Fails the gate.
    Regression,
    /// Mean time exceeds the absolute `max_ms` budget. Fails the gate.
    BudgetExceeded,
    /// Grew by more than the threshold on point estimates, but the
    /// noise-adjusted change does not clear it, so the move may be
    /// drift/noise. Reported, does not fail.
    WithinNoise,
    /// Present in the head run with no baseline to compare against.
    NewBench,
    /// Present in the baseline run but gone from the head run.
    RemovedBench,
    /// Listed in `budgets.toml` but absent from the head run. Tolerated
    /// (see module docs): usually a bench that lands in a parallel PR.
    BudgetNotRun,
}

impl Verdict {
    /// Whether this verdict fails the gate (before any override).
    pub fn is_failure(&self) -> bool {
        matches!(self, Verdict::Regression | Verdict::BudgetExceeded)
    }

    /// Short uppercase label for the Markdown summary.
    pub fn label(&self) -> &'static str {
        match self {
            Verdict::Pass => "PASS",
            Verdict::Regression => "REGRESSION",
            Verdict::BudgetExceeded => "OVER BUDGET",
            Verdict::WithinNoise => "NOISE?",
            Verdict::NewBench => "NEW",
            Verdict::RemovedBench => "REMOVED",
            Verdict::BudgetNotRun => "NOT RUN",
        }
    }
}

/// One row of the gate report.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    /// Bench id.
    pub name: String,
    /// Baseline mean, in nanoseconds.
    pub base_ns: Option<f64>,
    /// Head mean, in nanoseconds.
    pub head_ns: Option<f64>,
    /// Fractional change from baseline to head (`(head-base)/base`).
    pub change: Option<f64>,
    /// Absolute budget in milliseconds, if one is configured.
    pub budget_ms: Option<f64>,
    /// Effective frame-path flag for this bench.
    pub frame_path: bool,
    /// Outcome for this bench.
    pub verdict: Verdict,
}

/// The full gate outcome for one base/head pair.
#[derive(Debug, Clone, PartialEq)]
pub struct Report {
    /// One row per bench name seen in the baseline, the head run, or the
    /// budgets file, sorted by name.
    pub rows: Vec<Row>,
    /// Regression threshold that was applied, as a fraction.
    pub threshold: f64,
    /// Override justification supplied by the author, if any. An override
    /// turns failures into passes but is always displayed in the summary.
    pub override_justification: Option<String>,
}

impl Report {
    /// Whether the gate passes: no failing rows, or an override applies.
    pub fn passed(&self) -> bool {
        self.override_justification.is_some() || !self.rows.iter().any(|r| r.verdict.is_failure())
    }

    /// Rows that fail the gate (ignoring any override).
    pub fn failures(&self) -> impl Iterator<Item = &Row> {
        self.rows.iter().filter(|r| r.verdict.is_failure())
    }

    /// Renders the Markdown summary written to the CI job summary.
    ///
    /// Bench ids are escaped for table cells. The output is deterministic:
    /// rows are already sorted by name.
    pub fn to_markdown(&self) -> String {
        let mut out = String::new();
        out.push_str("## Kestrel bench gate\n\n");
        if self.passed() {
            out.push_str("**Result: PASS**");
        } else {
            out.push_str("**Result: FAIL**");
        }
        let (floor_value, floor_unit) = if MIN_REGRESSION_DELTA_NS >= 1_000_000.0 {
            (MIN_REGRESSION_DELTA_NS / 1_000_000.0, "ms")
        } else {
            (MIN_REGRESSION_DELTA_NS / 1_000.0, "µs")
        };
        out.push_str(&format!(
            " — frame-path regressions fail when the noise-adjusted change (lower bound from the \
             95% confidence intervals) proves >{:.0}% and over {:.0} {}/iteration; moves over \
             >{:.0}% that are not proven past that bar are reported as NOISE?. Every listed bench \
             must also stay within its absolute budget in `crates/bench/budgets.toml`.\n\n",
            MIN_PROVEN_REGRESSION_FRACTION * 100.0,
            floor_value,
            floor_unit,
            self.threshold * 100.0,
        ));
        if let Some(justification) = &self.override_justification {
            out.push_str(&format!(
                "> **Bench-gate override applied.** The PR carries the `bench-gate-override` label \
                 with this justification: {justification}\n\n"
            ));
        }
        out.push_str(
            "| Bench | Baseline | Current | Change | Budget | Frame path | Verdict |\n\
             | --- | ---: | ---: | ---: | ---: | :---: | :--- |\n",
        );
        for row in &self.rows {
            let base = row
                .base_ns
                .map(format_duration_ns)
                .unwrap_or_else(|| "—".into());
            let head = row
                .head_ns
                .map(format_duration_ns)
                .unwrap_or_else(|| "—".into());
            let change = match row.change {
                Some(c) if c.is_infinite() && c > 0.0 => "+∞%".into(),
                Some(c) if c.is_infinite() => "−∞%".into(),
                Some(c) => format!("{:+.1}%", c * 100.0),
                None => "—".into(),
            };
            let budget = row
                .budget_ms
                .map(format_budget_ms)
                .unwrap_or_else(|| "—".into());
            out.push_str(&format!(
                "| {} | {} | {} | {} | {} | {} | {} |\n",
                escape_cell(&row.name),
                base,
                head,
                change,
                budget,
                if row.frame_path { "yes" } else { "no" },
                row.verdict.label(),
            ));
        }
        out.push_str(
            "\nTo override a failure: add the `bench-gate-override` label and a \
             `bench-gate justification: <reason>` line to the PR body (maintainer approval \
             still required). See ARCHITECTURE.md, \"Benchmark gate in CI\".\n",
        );
        out
    }
}

/// Compares a baseline criterion run against a head run under `budgets`.
///
/// `threshold` is a fraction (0.05 = 5%) and must be finite and in
/// `(0, 10]`. Budget lookup is separator-tolerant: a budget named
/// `buffer/insert_x` matches a result criterion recorded under the
/// flattened directory id `buffer_insert_x`, and vice versa, so entries
/// from parallel PRs match however criterion happened to name the files.
pub fn compare(
    base: &BTreeMap<String, BenchResult>,
    head: &BTreeMap<String, BenchResult>,
    budgets: &Budgets,
    threshold: f64,
) -> Result<Report, GateError> {
    if !threshold.is_finite() || threshold <= 0.0 || threshold > 10.0 {
        return Err(GateError::Threshold(format!(
            "threshold {threshold} must be finite and in (0, 10]"
        )));
    }

    let base_by_key: BTreeMap<String, &BenchResult> =
        base.keys().map(|k| (key_for(k), &base[k])).collect();
    let head_by_key: BTreeMap<String, &BenchResult> =
        head.keys().map(|k| (key_for(k), &head[k])).collect();
    let budget_by_key: BTreeMap<String, &Budget> =
        budgets.iter().map(|b| (key_for(&b.name), b)).collect();

    let mut names: BTreeMap<String, String> = BTreeMap::new(); // key -> display name
    for (key, result) in &head_by_key {
        names
            .entry(key.clone())
            .or_insert_with(|| result.name.clone());
    }
    for (key, result) in &base_by_key {
        names
            .entry(key.clone())
            .or_insert_with(|| result.name.clone());
    }
    for (key, budget) in &budget_by_key {
        names
            .entry(key.clone())
            .or_insert_with(|| budget.name.clone());
    }

    let mut rows = Vec::new();
    for (key, display_name) in &names {
        let base_result = base_by_key.get(key).copied();
        let head_result = head_by_key.get(key).copied();
        let budget = budget_by_key.get(key).copied();
        let frame_path =
            budget.map_or_else(|| infer_frame_path(display_name), |b| b.is_frame_path());
        let change = match (base_result, head_result) {
            (Some(b), Some(h)) => Some(percent_change(b.estimate.mean_ns, h.estimate.mean_ns)),
            _ => None,
        };
        let verdict = match (base_result, head_result) {
            (_, None) if base_result.is_some() => Verdict::RemovedBench,
            (_, None) => Verdict::BudgetNotRun,
            (Some(b), Some(h)) => {
                let over_budget = budget.is_some_and(|budget| h.estimate.mean_ms() > budget.max_ms);
                let grew_past_threshold = change.is_some_and(|c| c > threshold);
                let adjusted_delta_ns = h.estimate.lower_ns - b.estimate.upper_ns;
                let proven_fraction = threshold.max(MIN_PROVEN_REGRESSION_FRACTION);
                let proven_past_threshold = match noise_adjusted_change(&b.estimate, &h.estimate) {
                    Some(adjusted) => {
                        adjusted > proven_fraction && adjusted_delta_ns > MIN_REGRESSION_DELTA_NS
                    }
                    // Zero baseline: a head CI entirely above the
                    // baseline's by more than the absolute floor is a
                    // proven (infinite) regression.
                    None => h.estimate.mean_ns > 0.0 && adjusted_delta_ns > MIN_REGRESSION_DELTA_NS,
                };
                if over_budget {
                    Verdict::BudgetExceeded
                } else if frame_path && grew_past_threshold && proven_past_threshold {
                    Verdict::Regression
                } else if frame_path && grew_past_threshold {
                    Verdict::WithinNoise
                } else {
                    Verdict::Pass
                }
            }
            (None, Some(h)) => {
                let over_budget = budget.is_some_and(|budget| h.estimate.mean_ms() > budget.max_ms);
                if over_budget {
                    Verdict::BudgetExceeded
                } else {
                    Verdict::NewBench
                }
            }
        };
        rows.push(Row {
            name: display_name.clone(),
            base_ns: base_result.map(|r| r.estimate.mean_ns),
            head_ns: head_result.map(|r| r.estimate.mean_ns),
            change,
            budget_ms: budget.map(|b| b.max_ms),
            frame_path,
            verdict,
        });
    }

    Ok(Report {
        rows,
        threshold,
        override_justification: None,
    })
}

/// Normalised lookup key: criterion flattens `/` to `_` in directory
/// names, and budget entries use `/`. Folding both to `_` makes matching
/// tolerant of either spelling.
fn key_for(name: &str) -> String {
    name.chars()
        .map(|c| if c == '/' { '_' } else { c })
        .collect()
}

/// Fractional change from `base` to `head`. A zero baseline with a
/// non-zero head is an infinite regression; zero to zero is no change.
fn percent_change(base: f64, head: f64) -> f64 {
    if base == 0.0 {
        if head == 0.0 {
            0.0
        } else {
            f64::INFINITY
        }
    } else {
        (head - base) / base
    }
}

/// Noise-adjusted change: the lower bound of the fractional change,
/// `(head lower bound − baseline upper bound) / baseline mean`, from
/// the two 95% confidence intervals. A regression is proven only when
/// this bound itself exceeds the threshold — point estimates a hair
/// over 5% with tight within-run intervals are sequential-run drift on
/// shared runners (observed in CI: +5.02% on an unchanged bench).
/// Returns `None` exactly when the baseline mean is zero (handled by
/// the infinite-change path in [`compare`]).
fn noise_adjusted_change(baseline: &Estimate, head: &Estimate) -> Option<f64> {
    if baseline.mean_ns == 0.0 {
        return None;
    }
    Some((head.lower_ns - baseline.upper_ns) / baseline.mean_ns)
}

/// Parses a `--threshold` argument: `5`, `5%`, or `0.05` all mean 5%.
/// Bare values greater than 1 are percentages; values in `(0, 1]` are
/// already fractions.
pub fn parse_threshold_arg(arg: &str) -> Result<f64, GateError> {
    let trimmed = arg.trim();
    let (value, is_percent): (f64, bool) = match trimmed.strip_suffix('%') {
        Some(number) => (
            number
                .trim()
                .parse()
                .map_err(|_| GateError::Threshold(format!("`{arg}` is not a number")))?,
            true,
        ),
        None => (
            trimmed
                .parse()
                .map_err(|_| GateError::Threshold(format!("`{arg}` is not a number")))?,
            false,
        ),
    };
    let fraction = if is_percent || value > 1.0 {
        value / 100.0
    } else {
        value
    };
    if !fraction.is_finite() || fraction <= 0.0 || fraction > 10.0 {
        return Err(GateError::Threshold(format!(
            "`{arg}` must describe a threshold in (0%, 1000%]"
        )));
    }
    Ok(fraction)
}

fn format_duration_ns(ns: f64) -> String {
    if ns < 1_000.0 {
        format!("{ns:.0} ns")
    } else if ns < 1_000_000.0 {
        format!("{:.2} µs", ns / 1_000.0)
    } else if ns < 1_000_000_000.0 {
        format!("{:.3} ms", ns / 1_000_000.0)
    } else {
        format!("{:.3} s", ns / 1_000_000_000.0)
    }
}

fn format_budget_ms(ms: f64) -> String {
    if ms < 1.0 {
        format!("{:.1} µs", ms * 1_000.0)
    } else {
        format!("{ms:.3} ms")
    }
}

fn escape_cell(text: &str) -> String {
    text.replace('\\', "\\\\").replace('|', "\\|")
}

/// Outcome of [`run_self_test`]: each scenario the gate must behave a
/// specific way in, all of which the self-test asserts.
#[derive(Debug, Clone, PartialEq)]
pub struct SelfTestOutcome {
    /// The artificially slowed (+900%) frame-path bench tripped the
    /// regression gate. This is the acceptance self-test for issue #29.
    pub slowed_bench_trips_gate: bool,
    /// An unchanged bench passed.
    pub unchanged_passes: bool,
    /// A bench pushed over its absolute budget tripped the gate even
    /// without a baseline regression.
    pub over_budget_trips_gate: bool,
    /// Markdown proof recorded for the CI job summary / PR description.
    pub markdown: String,
}

impl SelfTestOutcome {
    /// Whether every self-test scenario behaved as required.
    pub fn passed(&self) -> bool {
        self.slowed_bench_trips_gate && self.unchanged_passes && self.over_budget_trips_gate
    }
}

/// Runs the gate against fabricated criterion results on disk: an
/// unchanged run, a deliberately slowed frame-path bench, and a bench
/// pushed over its absolute budget. Used by `bench-gate --self-test` and
/// by the test suite, so the "a slowed bench trips the gate" acceptance
/// criterion is proven without needing a real slowdown.
///
/// # Example
///
/// ```
/// use kestrel_bench::gate::run_self_test;
///
/// let outcome = run_self_test().unwrap();
/// assert!(outcome.passed());
/// ```
pub fn run_self_test() -> Result<SelfTestOutcome, GateError> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
    let root = std::env::temp_dir().join(format!(
        "kestrel-bench-gate-selftest-{}-{unique}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);

    let result = (|| {
        let budgets = Budgets::from_entries(vec![
            Budget {
                name: "buffer/insert_middle_100k_lines".into(),
                max_ms: 100.0,
                frame_path: Some(true),
            },
            Budget {
                name: "search/fuzzy_10k_paths".into(),
                max_ms: 1.0,
                frame_path: Some(true),
            },
        ])?;

        // Baseline: insert 1 ms, fuzzy 200 ns (both far under budget).
        write_fixture_bench(
            &root.join("base"),
            "buffer/insert_middle_100k_lines",
            1_000_000.0,
        )?;
        write_fixture_bench(&root.join("base"), "search/fuzzy_10k_paths", 200.0)?;

        // Scenario 1: head identical to baseline -> passes.
        write_fixture_bench(
            &root.join("head-same"),
            "buffer/insert_middle_100k_lines",
            1_000_000.0,
        )?;
        write_fixture_bench(&root.join("head-same"), "search/fuzzy_10k_paths", 200.0)?;
        let same = compare(
            &load_criterion_dir(&root.join("base"))?.benches,
            &load_criterion_dir(&root.join("head-same"))?.benches,
            &budgets,
            DEFAULT_THRESHOLD,
        )?;

        // Scenario 2 (acceptance self-test): the frame-path insert bench
        // is deliberately slowed 10x (1 ms -> 10 ms, well under its
        // 100 ms absolute budget, and past the 1 ms absolute
        // floor) -> the *regression* gate must trip on its own.
        write_fixture_bench(
            &root.join("head-slowed"),
            "buffer/insert_middle_100k_lines",
            10_000_000.0,
        )?;
        write_fixture_bench(&root.join("head-slowed"), "search/fuzzy_10k_paths", 200.0)?;
        let slowed_report = compare(
            &load_criterion_dir(&root.join("base"))?.benches,
            &load_criterion_dir(&root.join("head-slowed"))?.benches,
            &budgets,
            DEFAULT_THRESHOLD,
        )?;
        let slowed_bench_trips_gate = !slowed_report.passed()
            && slowed_report.rows.iter().any(|r| {
                r.name == "buffer/insert_middle_100k_lines" && r.verdict == Verdict::Regression
            });

        // Scenario 3: fuzzy bench 10x over its 1 ms budget with no
        // baseline change in shape -> the *budget* gate trips.
        write_fixture_bench(
            &root.join("head-over-budget"),
            "buffer/insert_middle_100k_lines",
            1_000_000.0,
        )?;
        write_fixture_bench(
            &root.join("head-over-budget"),
            "search/fuzzy_10k_paths",
            20_000_000.0,
        )?;
        let over_report = compare(
            &load_criterion_dir(&root.join("base"))?.benches,
            &load_criterion_dir(&root.join("head-over-budget"))?.benches,
            &budgets,
            DEFAULT_THRESHOLD,
        )?;
        let over_budget_trips_gate = !over_report.passed()
            && over_report.rows.iter().any(|r| {
                r.name == "search/fuzzy_10k_paths" && r.verdict == Verdict::BudgetExceeded
            });

        let markdown = format!(
            "### Bench-gate self-test\n\n\
             - unchanged run passes: **{}**\n\
             - deliberately slowed frame-path bench trips the regression gate: **{}**\n\
             - bench over its absolute budget trips the gate: **{}**\n\n{}\n",
            same.passed(),
            slowed_bench_trips_gate,
            over_budget_trips_gate,
            slowed_report.to_markdown(),
        );

        Ok(SelfTestOutcome {
            slowed_bench_trips_gate,
            unchanged_passes: same.passed(),
            over_budget_trips_gate,
            markdown,
        })
    })();

    let _ = fs::remove_dir_all(&root);
    result
}

/// Writes a minimal but real criterion fixture (`benchmark.json` +
/// `estimates.json`, mean CI ±5%) for one bench under `root`.
fn write_fixture_bench(root: &Path, bench_id: &str, mean_ns: f64) -> Result<(), GateError> {
    let dir_name = bench_id.replace('/', "_");
    let dir = root.join(&dir_name).join("new");
    fs::create_dir_all(&dir).map_err(|e| GateError::Io {
        path: dir.clone(),
        message: e.to_string(),
    })?;
    let benchmark = serde_json::json!({
        "group_id": bench_id,
        "function_id": serde_json::Value::Null,
        "value_str": serde_json::Value::Null,
        "throughput": serde_json::Value::Null,
        "full_id": bench_id,
        "directory_name": dir_name,
        "title": bench_id,
    });
    let estimates = serde_json::json!({
        "mean": {
            "confidence_interval": {
                "confidence_level": 0.95,
                "lower_bound": mean_ns * 0.95,
                "upper_bound": mean_ns * 1.05,
            },
            "point_estimate": mean_ns,
            "standard_error": mean_ns * 0.01,
        },
    });
    for (file, value) in [
        ("benchmark.json", &benchmark),
        ("estimates.json", &estimates),
    ] {
        let path = dir.join(file);
        fs::write(&path, value.to_string()).map_err(|e| GateError::Io {
            path: path.clone(),
            message: e.to_string(),
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tear_pbt::prelude::*;

    fn estimate(mean_ns: f64, half_width_ns: f64) -> Estimate {
        Estimate {
            mean_ns,
            lower_ns: (mean_ns - half_width_ns).max(0.0),
            upper_ns: mean_ns + half_width_ns,
        }
    }

    fn result(name: &str, mean_ns: f64, half_width_ns: f64) -> BenchResult {
        BenchResult {
            name: name.into(),
            directory_name: name.replace('/', "_"),
            estimate: estimate(mean_ns, half_width_ns),
        }
    }

    fn budgets(entries: Vec<Budget>) -> Budgets {
        Budgets::from_entries(entries).unwrap()
    }

    fn one_budget(name: &str, max_ms: f64, frame_path: Option<bool>) -> Budgets {
        budgets(vec![Budget {
            name: name.into(),
            max_ms,
            frame_path,
        }])
    }

    fn map_of(results: Vec<BenchResult>) -> BTreeMap<String, BenchResult> {
        results.into_iter().map(|r| (r.name.clone(), r)).collect()
    }

    #[test]
    fn parses_minimal_and_extended_entries() {
        let parsed = Budgets::from_toml_str(
            "# comment\n[[bench]]\nname = \"a/b\"\nmax_ms = 2.5\n\n\
             [[bench]]\nname = \"c/d\"\nmax_ms = 1\nframe_path = false\nfuture_field = \"ignored\"\n",
        )
        .unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed.for_name("a/b").unwrap().max_ms, 2.5);
        assert!(!parsed.for_name("c/d").unwrap().is_frame_path());
    }

    #[test]
    fn parses_max_ns_per_iter_spelling_from_merged_prs() {
        // #58/#59 (already merged) spell budgets as integer ns/iteration,
        // with underscore separators and a trailing comment.
        let parsed = Budgets::from_toml_str(
            "[[bench]]\nname = \"index/char_to_point_1m\"\n\
             max_ns_per_iter = 3_000_000_000 # measured 718ms\n\
             [[bench]]\nname = \"buffer/anchor_resolve_10k_no_edits\"\n\
             max_ns_per_iter = 5_000_000\n\
             [[bench]]\nname = \"a/b\"\nmax_ms = 7\n",
        )
        .unwrap();
        assert_eq!(
            parsed.for_name("index/char_to_point_1m").unwrap().max_ms,
            3_000.0
        );
        assert_eq!(
            parsed
                .for_name("buffer/anchor_resolve_10k_no_edits")
                .unwrap()
                .max_ms,
            5.0
        );
        assert_eq!(parsed.for_name("a/b").unwrap().max_ms, 7.0);
    }

    #[test]
    fn both_budget_spellings_strictest_wins_and_neither_is_rejected() {
        let parsed = Budgets::from_toml_str(
            "[[bench]]\nname = \"a/b\"\nmax_ms = 10.0\nmax_ns_per_iter = 2_000_000\n",
        )
        .unwrap();
        assert_eq!(parsed.for_name("a/b").unwrap().max_ms, 2.0);
        for contents in [
            "[[bench]]\nname = \"a/b\"\nmax_ns_per_iter = 0\n",
            "[[bench]]\nname = \"a/b\"\nmax_ns_per_iter = -5\n",
            "[[bench]]\nname = \"a/b\"\nmax_ms = \"fast\"\n",
            "[[bench]]\nname = \"a/b\"\nframe_path = true\n",
        ] {
            assert!(
                Budgets::from_toml_str(contents).is_err(),
                "expected Err for {contents:?}"
            );
        }
    }

    #[test]
    fn rejects_invalid_budgets() {
        for contents in [
            "[[bench]]\nname = \"\"\nmax_ms = 1.0\n",
            "[[bench]]\nname = \"a/b\"\nmax_ms = 0.0\n",
            "[[bench]]\nname = \"a/b\"\nmax_ms = -1.0\n",
            "[[bench]]\nname = \"a/b\"\nmax_ms = inf\n",
            "[[bench]]\nname = \"a/b\"\n",
            "not toml at all = =",
        ] {
            assert!(
                Budgets::from_toml_str(contents).is_err(),
                "expected Err for {contents:?}"
            );
        }
    }

    #[test]
    fn duplicate_budget_names_keep_strictest() {
        let parsed = Budgets::from_toml_str(
            "[[bench]]\nname = \"a/b\"\nmax_ms = 5.0\n\
             [[bench]]\nname = \"a/b\"\nmax_ms = 2.0\nframe_path = true\n",
        )
        .unwrap();
        assert_eq!(parsed.len(), 1);
        let budget = parsed.for_name("a/b").unwrap();
        assert_eq!(budget.max_ms, 2.0);
        assert!(budget.is_frame_path());
    }

    #[test]
    fn frame_path_inference_covers_known_benches() {
        for name in [
            "buffer/insert_middle_100k_lines",
            "text/layout_viewport_60_cold",
            "text/layout_viewport_60_warm",
            "text/hit_test_column_for_x",
            "render/encode_60_line_viewport",
            "search/fuzzy_10k_paths",
            "syntax/highlight_update",
            "index/char_to_point_1m",
        ] {
            assert!(infer_frame_path(name), "{name} should be frame path");
        }
        for name in [
            "buffer/load_100k_lines",
            "buffer/anchor_resolve_10k_no_edits",
            "buffer/anchor_resolve_10k_after_1k_edits",
        ] {
            assert!(!infer_frame_path(name), "{name} should not be frame path");
        }
    }

    #[test]
    fn shipped_budgets_cover_main_and_parallel_pr_benches() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("budgets.toml");
        let shipped = Budgets::load(&path).unwrap();
        for name in [
            // Benches on main today.
            "buffer/insert_middle_100k_lines",
            "buffer/load_100k_lines",
            "search/fuzzy_10k_paths",
            // Benches merged from #58/#59 (max_ns_per_iter spelling).
            "index/char_to_point_1m",
            "index/point_to_char_1m",
            "index/byte_to_char_1m",
            "index/utf16_to_char_1m",
            "index/char_to_byte_1m",
            "text/rewrap_100k_lines",
            "text/incremental_edit_100k_lines",
            "render/decode_60_line_viewport",
            "remote-proto/decode_exec",
            "buffer/load_streaming_10mb",
            "movement/next_grapheme_line_sweep",
            "movement/move_down_10k_lines_mid",
            "editor/type_char_1000_cursors_100k_lines",
            "editor/undo_record_typing_100",
            "text/column_mapping_mixed_line",
            "text/display_columns_100k_mixed_lines",
            // Benches added by parallel PRs #59, #61 and #63.
            "buffer/anchor_resolve_10k_after_1k_edits",
            "buffer/anchor_resolve_10k_no_edits",
            "text/layout_viewport_60_cold",
            "text/layout_viewport_60_warm",
            "text/layout_viewport_60_cold_no_cache",
            "text/hit_test_column_for_x",
            "render/encode_60_line_viewport",
        ] {
            assert!(
                shipped.for_name(name).is_some(),
                "missing budget for {name}"
            );
        }
        assert!(shipped
            .for_name("buffer/insert_middle_100k_lines")
            .unwrap()
            .is_frame_path());
        assert!(shipped
            .for_name("search/fuzzy_10k_paths")
            .unwrap()
            .is_frame_path());
        assert!(!shipped
            .for_name("buffer/load_100k_lines")
            .unwrap()
            .is_frame_path());
    }

    #[test]
    fn unchanged_and_improved_runs_pass() {
        let budgets = one_budget("buffer/insert_x", 100.0, Some(true));
        let base = map_of(vec![result("buffer/insert_x", 100.0, 2.0)]);
        let same = compare(&base, &base.clone(), &budgets, DEFAULT_THRESHOLD).unwrap();
        assert!(same.passed());
        let faster = map_of(vec![result("buffer/insert_x", 50.0, 2.0)]);
        assert!(compare(&base, &faster, &budgets, DEFAULT_THRESHOLD)
            .unwrap()
            .passed());
    }

    #[test]
    fn significant_regression_over_threshold_fails_frame_path_only() {
        let budgets = one_budget("buffer/insert_x", 100.0, Some(true));
        let base = map_of(vec![result("buffer/insert_x", 50_000_000.0, 1_000_000.0)]);
        let head = map_of(vec![result("buffer/insert_x", 70_000_000.0, 1_000_000.0)]); // +40%, bound +36%
        let report = compare(&base, &head, &budgets, DEFAULT_THRESHOLD).unwrap();
        assert!(!report.passed());
        assert_eq!(report.rows[0].verdict, Verdict::Regression);

        // Same move on a non-frame-path bench: reported, but passes.
        let budgets = one_budget("buffer/load_x", 100.0, Some(false));
        let base = map_of(vec![result("buffer/load_x", 50_000_000.0, 1_000_000.0)]);
        let head = map_of(vec![result("buffer/load_x", 70_000_000.0, 1_000_000.0)]);
        let report = compare(&base, &head, &budgets, DEFAULT_THRESHOLD).unwrap();
        assert!(
            report.passed(),
            "non-frame-path regression must not fail the gate"
        );
        assert_eq!(report.rows[0].verdict, Verdict::Pass);
    }

    #[test]
    fn overlapping_intervals_make_regression_noise_suspect_not_failure() {
        let budgets = one_budget("buffer/insert_x", 100.0, Some(true));
        let base = map_of(vec![result("buffer/insert_x", 100_000.0, 20_000.0)]);
        let head = map_of(vec![result("buffer/insert_x", 110_000.0, 20_000.0)]); // +10%, CIs overlap
        let report = compare(&base, &head, &budgets, DEFAULT_THRESHOLD).unwrap();
        assert!(report.passed());
        assert_eq!(report.rows[0].verdict, Verdict::WithinNoise);
    }

    #[test]
    fn borderline_point_estimate_with_disjoint_cis_is_noise_suspect() {
        // The incident from this gate's first CI run: an unchanged bench
        // measured +5.02% (33.356 ms -> 35.029 ms) with tight, disjoint
        // within-run intervals. The noise-adjusted lower bound of the
        // change is (34929 - 33456) / 33356 = 4.4%, under the 5%
        // threshold, so sequential-run drift must not fail the gate.
        let budgets = one_budget("text/display_columns_100k_mixed_lines", 500.0, Some(true));
        let base = map_of(vec![result(
            "text/display_columns_100k_mixed_lines",
            33_356.0,
            100.0,
        )]);
        let head = map_of(vec![result(
            "text/display_columns_100k_mixed_lines",
            35_029.0,
            100.0,
        )]);
        assert!(head["text/display_columns_100k_mixed_lines"]
            .estimate
            .significantly_above(&base["text/display_columns_100k_mixed_lines"].estimate));
        let report = compare(&base, &head, &budgets, DEFAULT_THRESHOLD).unwrap();
        assert!(report.passed());
        assert_eq!(report.rows[0].verdict, Verdict::WithinNoise);
        assert!((report.rows[0].change.unwrap() - 0.0502).abs() < 0.001);
    }

    #[test]
    fn sub_floor_delta_is_noise_even_when_proven_past_threshold() {
        // Second CI incident (unchanged movement benches): +8.7% on a
        // 2.13 us sweep and +5.8% on a 116 ns op, both proven past 5%
        // by the adjusted bound, but the absolute deltas (140 ns / 7 ns)
        // are far under the 1 ms floor — sequential-run drift on
        // sub-microsecond benches, not frame-relevant regressions.
        let budgets = one_budget("movement/next_grapheme_line_sweep", 0.02, Some(true));
        let base = map_of(vec![result(
            "movement/next_grapheme_line_sweep",
            2_130.0,
            20.0,
        )]);
        let head = map_of(vec![result(
            "movement/next_grapheme_line_sweep",
            2_310.0,
            20.0,
        )]);
        let report = compare(&base, &head, &budgets, DEFAULT_THRESHOLD).unwrap();
        assert!(report.passed());
        assert_eq!(report.rows[0].verdict, Verdict::WithinNoise);
    }

    #[test]
    fn proven_regression_needs_adjusted_change_past_threshold() {
        // +20% point estimate with intervals so wide the adjusted bound
        // ((108-120)/100 < 0) cannot prove anything: noise-suspect.
        let budgets = one_budget("a/b", 100.0, Some(true));
        let base = map_of(vec![result("a/b", 100.0, 20.0)]);
        let head = map_of(vec![result("a/b", 120.0, 12.0)]);
        let report = compare(&base, &head, &budgets, DEFAULT_THRESHOLD).unwrap();
        assert!(report.passed());
        assert_eq!(report.rows[0].verdict, Verdict::WithinNoise);
        // noise_adjusted_change agrees with the verdict inputs.
        assert_eq!(
            noise_adjusted_change(&base["a/b"].estimate, &head["a/b"].estimate),
            Some(-0.12)
        );
    }

    #[test]
    fn small_significant_move_under_threshold_passes() {
        let budgets = one_budget("buffer/insert_x", 100.0, Some(true));
        let base = map_of(vec![result("buffer/insert_x", 100.0, 0.5)]);
        let head = map_of(vec![result("buffer/insert_x", 104.0, 0.5)]); // +4%, significant
        let report = compare(&base, &head, &budgets, DEFAULT_THRESHOLD).unwrap();
        assert!(report.passed());
        assert_eq!(report.rows[0].verdict, Verdict::Pass);
    }

    #[test]
    fn budget_exceeded_fails_even_when_improving_and_when_new() {
        let budgets = one_budget("buffer/insert_x", 0.00005, Some(true)); // 50 ns budget
        let base = map_of(vec![result("buffer/insert_x", 200.0, 2.0)]);
        let head = map_of(vec![result("buffer/insert_x", 100.0, 2.0)]); // faster, still over
        let report = compare(&base, &head, &budgets, DEFAULT_THRESHOLD).unwrap();
        assert!(!report.passed());
        assert_eq!(report.rows[0].verdict, Verdict::BudgetExceeded);

        let new_report = compare(&BTreeMap::new(), &head, &budgets, DEFAULT_THRESHOLD).unwrap();
        assert!(!new_report.passed());
        assert_eq!(new_report.rows[0].verdict, Verdict::BudgetExceeded);
    }

    #[test]
    fn new_removed_and_budget_only_benches_do_not_fail() {
        let budgets = budgets(vec![
            Budget {
                name: "new_bench".into(),
                max_ms: 100.0,
                frame_path: Some(true),
            },
            Budget {
                name: "not_run_yet".into(),
                max_ms: 100.0,
                frame_path: Some(true),
            },
        ]);
        let base = map_of(vec![result("gone_bench", 100.0, 2.0)]);
        let head = map_of(vec![result("new_bench", 100.0, 2.0)]);
        let report = compare(&base, &head, &budgets, DEFAULT_THRESHOLD).unwrap();
        assert!(
            report.passed(),
            "tolerance cases must not fail: {:?}",
            report.rows
        );
        let verdicts: BTreeMap<&str, Verdict> = report
            .rows
            .iter()
            .map(|r| (r.name.as_str(), r.verdict))
            .collect();
        assert_eq!(verdicts["gone_bench"], Verdict::RemovedBench);
        assert_eq!(verdicts["new_bench"], Verdict::NewBench);
        assert_eq!(verdicts["not_run_yet"], Verdict::BudgetNotRun);
    }

    #[test]
    fn separator_tolerant_budget_matching() {
        // Budget uses criterion's flattened directory spelling.
        let budgets = one_budget("buffer_insert_x", 0.00005, Some(true));
        let head = map_of(vec![result("buffer/insert_x", 100.0, 2.0)]);
        let report = compare(&BTreeMap::new(), &head, &budgets, DEFAULT_THRESHOLD).unwrap();
        assert_eq!(report.rows[0].verdict, Verdict::BudgetExceeded);
        assert_eq!(report.rows[0].budget_ms, Some(0.00005));
    }

    #[test]
    fn zero_baseline_is_infinite_regression_not_panic() {
        assert_eq!(percent_change(0.0, 0.0), 0.0);
        assert!(percent_change(0.0, 1.0).is_infinite());
        let budgets = one_budget("a/b", 100.0, Some(true));
        let base = map_of(vec![result("a/b", 0.0, 0.0)]);
        let head = map_of(vec![result("a/b", 10_000_000.0, 100.0)]);
        let report = compare(&base, &head, &budgets, DEFAULT_THRESHOLD).unwrap();
        assert_eq!(report.rows[0].verdict, Verdict::Regression);
    }

    #[test]
    fn override_turns_failure_into_pass_but_keeps_rows() {
        let budgets = one_budget("a/b", 100.0, Some(true));
        let base = map_of(vec![result("a/b", 10_000_000.0, 10_000.0)]);
        let head = map_of(vec![result("a/b", 20_000_000.0, 10_000.0)]);
        let mut report = compare(&base, &head, &budgets, DEFAULT_THRESHOLD).unwrap();
        assert!(!report.passed());
        report.override_justification = Some("checked: trade-off accepted by Will".into());
        assert!(report.passed());
        assert_eq!(report.rows[0].verdict, Verdict::Regression);
        assert!(report.to_markdown().contains("override"));
    }

    #[test]
    fn threshold_arg_parsing() {
        assert_eq!(parse_threshold_arg("5").unwrap(), 0.05);
        assert_eq!(parse_threshold_arg("5%").unwrap(), 0.05);
        assert_eq!(parse_threshold_arg("0.05").unwrap(), 0.05);
        assert_eq!(parse_threshold_arg(" 10 % ").unwrap(), 0.10);
        for bad in ["", "abc", "0", "-1", "0%", "2000%"] {
            assert!(
                parse_threshold_arg(bad).is_err(),
                "expected Err for {bad:?}"
            );
        }
        assert!(compare(&BTreeMap::new(), &BTreeMap::new(), &Budgets::default(), 0.0).is_err());
    }

    #[test]
    fn estimate_parser_rejects_malformed_and_inconsistent_input() {
        for bad in [
            &b""[..],
            b"garbage",
            b"{}",
            b"{\"mean\":{}}",
            // negative mean
            b"{\"mean\":{\"point_estimate\":-1.0,\"confidence_interval\":{\"lower_bound\":-2.0,\"upper_bound\":0.0}}}",
            // inverted interval
            b"{\"mean\":{\"point_estimate\":5.0,\"confidence_interval\":{\"lower_bound\":9.0,\"upper_bound\":1.0}}}",
            // mean outside interval
            b"{\"mean\":{\"point_estimate\":50.0,\"confidence_interval\":{\"lower_bound\":1.0,\"upper_bound\":9.0}}}",
        ] {
            assert!(Estimate::parse(bad).is_err(), "expected Err for {:?}", String::from_utf8_lossy(bad));
        }
        let ok = Estimate::parse(
            br#"{"mean":{"point_estimate":100.0,"confidence_interval":{"confidence_level":0.95,"lower_bound":90.0,"upper_bound":110.0},"standard_error":1.0}}"#,
        )
        .unwrap();
        assert_eq!(ok.mean_ms(), 0.0001);
    }

    #[test]
    fn self_test_slowed_bench_trips_gate() {
        // Acceptance criterion: a deliberately slowed bench trips the gate.
        let outcome = run_self_test().unwrap();
        assert!(
            outcome.slowed_bench_trips_gate,
            "markdown:\n{}",
            outcome.markdown
        );
        assert!(outcome.unchanged_passes);
        assert!(outcome.over_budget_trips_gate);
        assert!(outcome.passed());
    }

    #[test]
    fn markdown_escapes_pipes_and_lists_verdicts() {
        let budgets = one_budget("a/b|c", 100.0, Some(true));
        let head = map_of(vec![result("a/b|c", 100.0, 1.0)]);
        let report = compare(&BTreeMap::new(), &head, &budgets, DEFAULT_THRESHOLD).unwrap();
        let markdown = report.to_markdown();
        assert!(markdown.contains("a/b\\|c"), "markdown:\n{markdown}");
        assert!(markdown.contains("Result: PASS"));
        assert!(markdown.contains("NEW"));
    }

    #[test]
    fn loader_prefers_new_over_stale_named_baseline() {
        // A reused criterion dir holds a stale named baseline (mean 100)
        // next to the latest run under `new/` (mean 200); `new/` must win,
        // or a re-run gate silently compares against the stale snapshot.
        use std::sync::atomic::{AtomicUsize, Ordering};
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
        let root = std::env::temp_dir().join(format!(
            "kestrel-bench-gate-loader-{}-{unique}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        for (baseline, mean) in [("gate-head", 100.0), ("new", 200.0)] {
            let dir = root.join("buffer_insert_x").join(baseline);
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join("benchmark.json"),
                r#"{"full_id":"buffer/insert_x","directory_name":"buffer_insert_x"}"#,
            )
            .unwrap();
            fs::write(
                dir.join("estimates.json"),
                serde_json::json!({
                    "mean": {
                        "confidence_interval": {
                            "lower_bound": mean * 0.9,
                            "upper_bound": mean * 1.1,
                        },
                        "point_estimate": mean,
                    }
                })
                .to_string(),
            )
            .unwrap();
        }
        let loaded = load_criterion_dir(&root).unwrap();
        let _ = fs::remove_dir_all(&root);
        assert_eq!(loaded.benches["buffer/insert_x"].estimate.mean_ns, 200.0);
    }

    #[test]
    fn loader_ignores_criterion_change_dir_and_dedupes_flattened_names() {
        // Regression test for the fake 0 ns baseline in CI: criterion's
        // `change/` estimates are fractional changes (near zero, no
        // benchmark.json), and the flattened-name fallback for them
        // used to dedupe separately from the full-id `new/` result —
        // then win the separator-folded comparison map, manufacturing
        // a +314055293% "regression" out of nothing.
        use std::sync::atomic::{AtomicUsize, Ordering};
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
        let root = std::env::temp_dir().join(format!(
            "kestrel-bench-gate-loader-change-{}-{unique}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let write_est = |dir: &Path, mean: f64, with_benchmark: bool| {
            fs::create_dir_all(dir).unwrap();
            if with_benchmark {
                fs::write(
                    dir.join("benchmark.json"),
                    r#"{"full_id":"movement/move_down_10k_lines_mid","directory_name":"movement_move_down_10k_lines_mid"}"#,
                )
                .unwrap();
            }
            fs::write(
                dir.join("estimates.json"),
                serde_json::json!({
                    "mean": {
                        "confidence_interval": {
                            "lower_bound": mean * 0.9,
                            "upper_bound": mean * 1.1,
                        },
                        "point_estimate": mean,
                    }
                })
                .to_string(),
            )
            .unwrap();
        };
        let bench_dir = root.join("movement_move_down_10k_lines_mid");
        write_est(&bench_dir.join("change"), 0.036, false);
        write_est(&bench_dir.join("gate-base"), 100.0, true);
        write_est(&bench_dir.join("new"), 200.0, true);
        let loaded = load_criterion_dir(&root).unwrap();
        let _ = fs::remove_dir_all(&root);
        assert_eq!(
            loaded.benches.len(),
            1,
            "benches: {:?}",
            loaded.benches.keys().collect::<Vec<_>>()
        );
        assert_eq!(
            loaded.benches["movement/move_down_10k_lines_mid"]
                .estimate
                .mean_ns,
            200.0
        );
    }

    #[test]
    fn load_missing_directory_is_error() {
        assert!(load_criterion_dir(Path::new("/nonexistent/kestrel-criterion")).is_err());
    }

    /// Arbitrary bytes fed to either parser must error or succeed —
    /// never panic.
    #[test]
    fn parsers_never_panic_on_arbitrary_bytes() {
        property(gens::bytes_len(0..256), |_cx, bytes: Vec<u8>| {
            let as_text = String::from_utf8_lossy(&bytes);
            let _ = Budgets::from_toml_str(&as_text);
            let _ = Estimate::parse(&bytes);
            let _ = parse_threshold_arg(&as_text);
        })
        .runs(256)
        .failure_dir("none")
        .check();
    }

    /// compare() invariants over randomised base/head estimates:
    /// a Regression verdict implies a >threshold significant move on a
    /// frame-path bench, and passed() agrees with the row verdicts.
    #[test]
    fn compare_invariants_hold() {
        property(
            gens::tuple((
                gens::u64_range(1..=999_999),
                gens::u64_range(1..=999_999),
                gens::u64_range(0..=19),
                gens::u64_range(0..=19),
                gens::bool(),
            )),
            |_cx,
             (base_raw, head_raw, base_half_pct, head_half_pct, frame): (
                u64,
                u64,
                u64,
                u64,
                bool,
            )| {
                let base_mean = base_raw as f64;
                let head_mean = head_raw as f64;
                let base_half = base_mean * base_half_pct as f64 / 100.0;
                let head_half = head_mean * head_half_pct as f64 / 100.0;
                let budgets = one_budget("a/b", 1_000.0, Some(frame));
                let base = map_of(vec![result("a/b", base_mean, base_half)]);
                let head = map_of(vec![result("a/b", head_mean, head_half)]);
                let report = compare(&base, &head, &budgets, DEFAULT_THRESHOLD).unwrap();
                let row = &report.rows[0];
                prop_assert_eq!(
                    report.passed(),
                    !row.verdict.is_failure(),
                    "passed() must agree with verdicts when no override applies"
                );
                if row.verdict == Verdict::Regression {
                    prop_assert!(frame, "only frame-path benches regress");
                    prop_assert!(row.change.unwrap() > DEFAULT_THRESHOLD);
                    prop_assert!(head_mean - head_half > base_mean + base_half);
                    // Proven past the threshold *and* past the absolute floor.
                    prop_assert!(
                        (head_mean - head_half - (base_mean + base_half)) / base_mean
                            > DEFAULT_THRESHOLD
                    );
                    prop_assert!(
                        head_mean - head_half - (base_mean + base_half) > MIN_REGRESSION_DELTA_NS
                    );
                }
                if row.verdict == Verdict::WithinNoise {
                    prop_assert!(frame);
                    prop_assert!(row.change.unwrap() > DEFAULT_THRESHOLD);
                    // Not proven past the threshold: either the noise-adjusted
                    // lower bound of the change stays at or under it, or the
                    // adjusted delta is at or under the absolute floor.
                    let adjusted = (head_mean - head_half - (base_mean + base_half)) / base_mean;
                    let delta = head_mean - head_half - (base_mean + base_half);
                    prop_assert!(adjusted <= DEFAULT_THRESHOLD || delta <= MIN_REGRESSION_DELTA_NS);
                }
                // Deterministic and total: formatting never panics.
                let _ = report.to_markdown();
            },
        )
        .runs(256)
        .failure_dir("none")
        .check();
    }
}
