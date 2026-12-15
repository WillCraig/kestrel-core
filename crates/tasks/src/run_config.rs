//! Run configuration for the current file: a shell-free compile+run plan
//! with Advent of Code puzzle-input resolution.
//!
//! [`TaskSpec`](crate::TaskSpec) describes *named project tasks*; this
//! module answers the narrower, more frequent question an editor asks on
//! Cmd-R: "run what I'm looking at". The result is a [`RunPlan`] — an
//! optional compile step plus exactly one run step — where each step is a
//! single program invocation the remote daemon can execute over
//! `Exec` without a shell.
//!
//! Single-file defaults (no package needed):
//!
//! | Language | Compile step | Run step |
//! |---|---|---|
//! | Swift | — | `swift <file>` |
//! | Rust | `rustc -O <file> -o <out>` | `<out>` |
//! | C++ | `c++ -O2 -std=c++20 <file> -o <out>` | `<out>` |
//! | C | `cc -O2 -std=c17 <file> -o <out>` | `<out>` |
//! | Python | — | `python3 -u <file>` |
//! | TypeScript | — | `bun run <file>` |
//! | Java | — | `java <file>` |
//! | Blood | — | *(none — compiler TBD)* |
//!
//! TypeScript single-file runs assume `bun` on the host (it runs `.ts`
//! directly); override the program in settings for Node/tsx hosts.
//! Project plans exist only where the entry point is conventional
//! (Gradle `run -Pday=N`, Cargo `run`, SwiftPM `run`); C/C++ project
//! runs return `None` because the binary name is project-specific.
//!
//! Puzzle input: AoC solutions read stdin or a path argument, while the
//! project layout keeps inputs at `inputs/dayNN.txt` next to the code.
//! [`input_candidates`] lists every conventional location for a file's
//! day and [`resolve_input`] picks the first that exists (the caller
//! injects the existence check so the logic is testable without a
//! filesystem and works unchanged over a remote `Fs`).

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

/// Default per-step deadline in milliseconds (2 minutes): long enough
/// for AoC part 2, short enough that a stuck loop cannot hang the run
/// pane forever. `0` in a [`RunContext`] disables the deadline.
pub const DEFAULT_TIMEOUT_MS: u64 = 120_000;

/// How a resolved puzzle-input file reaches the program.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputMode {
    /// Feed the file's contents to the child's stdin. The default:
    /// most AoC solutions read stdin.
    #[default]
    Stdin,
    /// Pass the input path as the final argument.
    Arg,
    /// Do not involve the input file (the program/project locates it
    /// itself, e.g. Gradle AoC code reading `inputs/dayNN.txt`).
    None,
}

/// One shell-free command: a compile step or the run step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunConfig {
    /// Display label, e.g. `"Rust: Run day01.rs"`.
    pub label: String,
    /// Program to execute (name or path), as for remote `Exec`.
    pub program: String,
    /// Arguments, excluding the program name.
    pub args: Vec<String>,
    /// Working directory; `None` means the workspace root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    /// Extra environment variables layered over the inherited ones.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// File whose contents are fed to stdin before EOF. Only ever set
    /// on the run step, never on a compile step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdin_file: Option<PathBuf>,
    /// Deadline in milliseconds; `None` means no daemon deadline
    /// (the client can still cancel).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

/// A compile step (when the language needs one) plus the run step.
///
/// The runner executes `compile` first and only starts `run` when the
/// compile step exits 0.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunPlan {
    /// Build step for compiled languages, `None` for interpreted ones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compile: Option<RunConfig>,
    /// The program under test.
    pub run: RunConfig,
}

/// Everything a run decision needs: where the project is and which file
/// is active.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunContext {
    /// Workspace root (the `$ROOT` substitution and `cwd` fallback).
    pub root: PathBuf,
    /// Active editor file.
    pub file: PathBuf,
    /// 1-based caret line (`$LINE` substitution), if known.
    pub line: Option<u32>,
    /// How puzzle input reaches the program.
    pub input_mode: InputMode,
    /// Explicit input file overriding [`input_candidates`].
    pub input_override: Option<PathBuf>,
    /// Extra arguments appended to the run step (never the compile step).
    pub extra_args: Vec<String>,
    /// Per-step deadline in milliseconds; `0` disables it.
    pub timeout_ms: u64,
}

impl RunContext {
    /// A context anchored at `root`/`file` with stdin input and the
    /// default deadline.
    pub fn new(root: impl Into<PathBuf>, file: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            file: file.into(),
            line: None,
            input_mode: InputMode::Stdin,
            input_override: None,
            extra_args: Vec::new(),
            timeout_ms: DEFAULT_TIMEOUT_MS,
        }
    }

    fn timeout(&self) -> Option<u64> {
        (self.timeout_ms != 0).then_some(self.timeout_ms)
    }

    fn step(&self, label: String, program: &str, args: Vec<String>) -> RunConfig {
        RunConfig {
            label,
            program: program.to_string(),
            args,
            cwd: Some(self.root.clone()),
            env: BTreeMap::new(),
            stdin_file: None,
            timeout_ms: self.timeout(),
        }
    }
}

/// The AoC day a path belongs to, if any.
///
/// Looks at the file stem, then the parent directory name: `day01`,
/// `Day01`, `day1` and a bare `01` all yield `Some(1)`, as does a
/// test-class stem carrying a trailing `Test` (`Day15Test` → `Some(15)`,
/// the flat `src/test/java/DayNNTest.java` layout whose parent directory
/// has no day to fall back on; issue #591). Anything else —
/// `solution2024`, `day`, `README` — yields `None`, so unrelated files
/// never acquire a phantom input.
pub fn day_number(path: &Path) -> Option<u32> {
    parse_day_component(path.file_stem()?.to_str()?)
        .or_else(|| parse_day_component(path.parent()?.file_name()?.to_str()?))
}

fn parse_day_component(component: &str) -> Option<u32> {
    let bytes = component.as_bytes();
    let digits = if bytes.len() >= 3 && bytes[..3].eq_ignore_ascii_case(b"day") {
        &component[3..]
    } else {
        component
    };
    // A trailing `Test` marks the day's test class (`Day15Test` in the
    // flat `src/test/java/` layout, issue #591): strip it when what
    // remains still parses as a day, so `Fastest`/`Contest` stay None.
    let digits = match digits.strip_suffix("Test").or_else(|| {
        digits
            .strip_suffix("test")
            .filter(|_| digits.len() > "test".len())
    }) {
        Some(stripped) if !stripped.is_empty() => stripped,
        _ => digits,
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// Where a file's puzzle input would live, most conventional first.
///
/// For `day01.rs` under root `/w`:
///
/// 1. `/w/inputs/day01.txt` (the layout Will's AoC repo uses)
/// 2. `/w/inputs/day1.txt` (unpadded variant)
/// 3. `<file dir>/day01.txt`
/// 4. `<file dir>/input.txt`
/// 5. `<file dir>/inputs/day01.txt`
///
/// Without a day number only the two `input.txt`-style candidates in
/// the file's own directory apply. The list is deduplicated.
pub fn input_candidates(root: &Path, file: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut push = |p: PathBuf| {
        if seen.insert(p.clone()) {
            out.push(p);
        }
    };
    let file_dir = file.parent().unwrap_or_else(|| Path::new(""));
    if let Some(day) = day_number(file) {
        push(root.join("inputs").join(format!("day{day:02}.txt")));
        push(root.join("inputs").join(format!("day{day}.txt")));
        push(file_dir.join(format!("day{day:02}.txt")));
    }
    push(file_dir.join("input.txt"));
    if let Some(day) = day_number(file) {
        push(file_dir.join("inputs").join(format!("day{day:02}.txt")));
    }
    out
}

/// The first input candidate that `exists`, or `None` when the puzzle
/// input has not been fetched yet (runs then proceed without stdin —
/// the program's own error is more useful than a guessed path).
pub fn resolve_input(root: &Path, file: &Path, exists: &dyn Fn(&Path) -> bool) -> Option<PathBuf> {
    input_candidates(root, file)
        .into_iter()
        .find(|candidate| exists(candidate))
}

/// The conventional source and puzzle-input paths for `day` under a
/// workspace `root`: `<root>/src/main/java/DayNN.java` and
/// `<root>/inputs/dayNN.txt`, with `NN` zero-padded to two digits
/// (`Day01`…`Day25`; wider day numbers keep their full width). This
/// is the layout [`project_plan`]'s Gradle run and
/// [`input_candidates`] already assume, named once here so a shell
/// creating a new day's files does not re-derive it (#682). An empty
/// `root` yields root-relative paths.
pub fn day_paths(root: &Path, day: u32) -> (PathBuf, PathBuf) {
    (
        root.join("src/main/java").join(format!("Day{day:02}.java")),
        root.join("inputs").join(format!("day{day:02}.txt")),
    )
}

/// The starting `DayNN.java` for a new AoC day (#682): a `public
/// final class DayNN` (matching [`day_paths`]' file stem, as Java
/// requires) whose `main` reads `inputs/dayNN.txt` by default — the
/// Gradle project plan attaches no stdin, so the program locates
/// its input itself — or the path given as the first argument, and
/// prints `part1`/`part2` stubs to fill in. An empty `data` splits
/// to nothing, so the stubs are safe to run before any solving.
pub fn java_day_template(day: u32) -> String {
    let class_name = format!("Day{day:02}");
    let input_name = format!("day{day:02}.txt");
    let mut out = String::with_capacity(640);
    out.push_str("import java.io.IOException;\n");
    out.push_str("import java.nio.file.Files;\n");
    out.push_str("import java.nio.file.Path;\n\n");
    out.push_str(&format!("public final class {class_name} {{\n"));
    out.push_str("    public static void main(String[] args) throws IOException {\n");
    out.push_str(&format!(
        "        Path input = args.length > 0 ? Path.of(args[0]) : Path.of(\"inputs/{input_name}\");\n"
    ));
    out.push_str("        String data = Files.readString(input);\n");
    out.push_str("        System.out.println(\"part 1: \" + part1(data));\n");
    out.push_str("        System.out.println(\"part 2: \" + part2(data));\n");
    out.push_str("    }\n\n");
    out.push_str("    static long part1(String data) {\n");
    out.push_str("        // TODO: solve part 1.\n");
    out.push_str("        return 0;\n    }\n\n");
    out.push_str("    static long part2(String data) {\n");
    out.push_str("        // TODO: solve part 2.\n");
    out.push_str("        return 0;\n    }\n");
    out.push_str("}\n");
    out
}

/// Deterministic sibling binary path for a compiled single file,
/// e.g. `day01.cpp` → `day01.cpp.kestrel-run`. Keeping the source
/// extension in the name stops `day01.cpp` and `day01.rs` in one AoC
/// folder from clobbering each other's binary.
pub fn compiled_output_path(file: &Path) -> PathBuf {
    let mut name = file
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(".kestrel-run");
    file.with_file_name(name)
}

fn apply_input(ctx: &RunContext, exists: &dyn Fn(&Path) -> bool, run: &mut RunConfig) {
    let resolved = match &ctx.input_override {
        Some(path) => Some(path.clone()),
        None => match ctx.input_mode {
            InputMode::None => None,
            InputMode::Stdin | InputMode::Arg => resolve_input(&ctx.root, &ctx.file, exists),
        },
    };
    match (ctx.input_mode, resolved) {
        (_, None) => {}
        (InputMode::Stdin, Some(path)) => run.stdin_file = Some(path),
        (InputMode::Arg, Some(path)) => run.args.push(path.to_string_lossy().into_owned()),
        (InputMode::None, Some(_)) => {}
    }
    if !ctx.extra_args.is_empty() {
        run.args.extend(ctx.extra_args.iter().cloned());
    }
}

/// Source kinds with single-file run defaults.
///
/// Deliberately local to this module instead of depending on
/// `kestrel-syntax::Language`: the crate map keeps `kestrel-tasks` off
/// the tree-sitter build graph, and run planning only needs the same
/// extension table. Keep in sync with `Language::from_extension`
/// (plus `java`, the AoC repo's language — see issue #103).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SourceKind {
    Swift,
    Blood,
    Rust,
    Cpp,
    C,
    Python,
    TypeScript,
    Java,
}

impl SourceKind {
    fn from_extension(ext: Option<&str>) -> Option<Self> {
        Some(match ext? {
            "swift" => SourceKind::Swift,
            "blood" => SourceKind::Blood,
            "rs" => SourceKind::Rust,
            "cc" | "cpp" | "cxx" | "c++" | "hpp" | "hh" | "hxx" => SourceKind::Cpp,
            "c" | "h" => SourceKind::C,
            "py" | "pyi" => SourceKind::Python,
            "ts" | "tsx" | "mts" | "cts" => SourceKind::TypeScript,
            "java" => SourceKind::Java,
            _ => return None,
        })
    }
}

/// Plan for running one source file directly, with no project system.
///
/// Returns `None` for Blood (no public compiler yet) and for files in
/// languages Kestrel does not detect. `exists` decides which puzzle
/// input (if any) is attached; pass `|_| false` for a bare run.
///
/// # Examples
///
/// ```
/// use kestrel_tasks::run_config::{single_file_plan, RunContext};
/// ///
/// let ctx = RunContext::new("/w", "/w/day01.py");
/// let plan = single_file_plan(&ctx, &|_| false).unwrap();
/// assert_eq!(plan.run.program, "python3");
/// assert_eq!(plan.run.args, ["-u", "/w/day01.py"]);
/// assert!(plan.compile.is_none());
/// ```
pub fn single_file_plan(ctx: &RunContext, exists: &dyn Fn(&Path) -> bool) -> Option<RunPlan> {
    let file_arg = ctx.file.to_string_lossy().into_owned();
    let stem_label = ctx
        .file
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let ext = ctx
        .file
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    let (compile, run) = match SourceKind::from_extension(ext.as_deref()) {
        // JDK 11+ single-file source-code programs: `java Day01.java`.
        // Multi-file Gradle projects take the project plan instead.
        Some(SourceKind::Java) => (
            None,
            ctx.step(format!("Java: Run {stem_label}"), "java", vec![file_arg]),
        ),
        Some(SourceKind::Swift) => (
            None,
            ctx.step(format!("Swift: Run {stem_label}"), "swift", vec![file_arg]),
        ),
        Some(SourceKind::Rust) => {
            compiled_plan(ctx, &stem_label, "rustc", vec!["-O".to_string(), file_arg])
        }
        Some(SourceKind::Cpp) => compiled_plan(
            ctx,
            &stem_label,
            "c++",
            vec!["-O2".to_string(), "-std=c++20".to_string(), file_arg],
        ),
        Some(SourceKind::C) => compiled_plan(
            ctx,
            &stem_label,
            "cc",
            vec!["-O2".to_string(), "-std=c17".to_string(), file_arg],
        ),
        Some(SourceKind::Python) => (
            None,
            ctx.step(
                format!("Python: Run {stem_label}"),
                "python3",
                vec!["-u".to_string(), file_arg],
            ),
        ),
        Some(SourceKind::TypeScript) => (
            None,
            ctx.step(
                format!("TypeScript: Run {stem_label}"),
                "bun",
                vec!["run".to_string(), file_arg],
            ),
        ),
        // No public compiler yet; mirrors GrammarStatus::AwaitingUpstream
        // in kestrel-syntax.
        Some(SourceKind::Blood) | None => return None,
    };

    let mut plan = RunPlan { compile, run };
    apply_input(ctx, exists, &mut plan.run);
    Some(plan)
}

fn compiled_plan(
    ctx: &RunContext,
    stem_label: &str,
    compiler: &str,
    mut args: Vec<String>,
) -> (Option<RunConfig>, RunConfig) {
    let out = compiled_output_path(&ctx.file);
    let out_arg = out.to_string_lossy().into_owned();
    args.push("-o".to_string());
    args.push(out_arg.clone());
    let language = compiler_language_name(compiler);
    (
        Some(ctx.step(format!("{language}: Build {stem_label}"), compiler, args)),
        ctx.step(
            format!("{language}: Run {stem_label}"),
            &out_arg,
            Vec::new(),
        ),
    )
}

fn compiler_language_name(compiler: &str) -> &'static str {
    match compiler {
        "rustc" => "Rust",
        "c++" => "C++",
        "cc" => "C",
        _ => "Compiled",
    }
}

/// Plan for running the project at `root` (entry point by convention).
///
/// Gradle wins for Java files: `./gradlew run -Pday=<N>` (plain
/// `./gradlew run` when the file carries no day number) with `cwd`
/// set to the root so the program finds `inputs/dayNN.txt` itself —
/// no stdin is attached (the project's `Input` helper reads the file).
/// A marker only produces a plan when it is compatible with `file`
/// (a Python file in a mixed-language folder never gets a Gradle run).
pub fn project_plan(
    root: &Path,
    file: Option<&Path>,
    exists: &dyn Fn(&Path) -> bool,
) -> Option<RunPlan> {
    let ext = file
        .and_then(|f| f.extension())
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    let compatible = |wanted: &str| ext.as_deref().is_none_or(|e| e == wanted);
    // The active file may be today's puzzle input itself (`inputs/day15.txt`
    // flipped to while checking the format): Cmd-R there should run that
    // day's program, so a day-numbered `.txt` under an `inputs/` directory
    // counts as Java-compatible for the Gradle plan (issue #593).
    let puzzle_input = ext.as_deref() == Some("txt")
        && file.is_some_and(|f| day_number(f).is_some())
        && file.is_some_and(|f| {
            f.parent()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case("inputs"))
        });

    // Any single Gradle marker identifies the project, mirroring
    // `detect_kinds` (issue #593): requiring both the wrapper and a build
    // script made a partially-listed root silently degrade to the JDK
    // single-file launcher, bypassing the Gradle build. A missing half
    // then fails loudly inside Gradle instead of running the wrong thing.
    if (compatible("java") || puzzle_input)
        && (exists(&root.join("gradlew"))
            || exists(&root.join("build.gradle.kts"))
            || exists(&root.join("build.gradle")))
    {
        // With a day number the project reads it from `-Pday=<N>`;
        // a day-less file (the `Solution.java` entry point, a helper
        // class) still belongs to the Gradle project — running it via
        // the JDK single-file launcher would bypass the build and
        // its `inputs/` layout entirely. The default `run` task's own
        // main class decides what to execute then.
        let (label, args) = match file.and_then(day_number) {
            Some(day) => (
                format!("Gradle: Run day{day}"),
                vec!["run".to_string(), format!("-Pday={day}")],
            ),
            None => ("Gradle: Run".to_string(), vec!["run".to_string()]),
        };
        return Some(RunPlan {
            compile: None,
            run: RunConfig {
                label,
                program: "./gradlew".to_string(),
                args,
                cwd: Some(root.to_path_buf()),
                env: BTreeMap::new(),
                stdin_file: None,
                timeout_ms: Some(DEFAULT_TIMEOUT_MS),
            },
        });
    }
    if compatible("rs") && exists(&root.join("Cargo.toml")) {
        return Some(RunPlan {
            compile: None,
            run: RunConfig {
                label: "Rust: Run (cargo)".to_string(),
                program: "cargo".to_string(),
                args: vec!["run".to_string()],
                cwd: Some(root.to_path_buf()),
                env: BTreeMap::new(),
                stdin_file: None,
                timeout_ms: Some(DEFAULT_TIMEOUT_MS),
            },
        });
    }
    if compatible("swift") && exists(&root.join("Package.swift")) {
        return Some(RunPlan {
            compile: None,
            run: RunConfig {
                label: "Swift: Run (package)".to_string(),
                program: "swift".to_string(),
                args: vec!["run".to_string()],
                cwd: Some(root.to_path_buf()),
                env: BTreeMap::new(),
                stdin_file: None,
                timeout_ms: Some(DEFAULT_TIMEOUT_MS),
            },
        });
    }
    None
}

/// The plan for the editor's current file: the compatible project plan
/// when one exists (multi-file AoC solutions, Gradle `Input` helper),
/// otherwise the single-file plan.
pub fn run_plan(ctx: &RunContext, exists: &dyn Fn(&Path) -> bool) -> Option<RunPlan> {
    project_plan(&ctx.root, Some(&ctx.file), exists).or_else(|| single_file_plan(ctx, exists))
}

/// Bridge from a named [`TaskSpec`](crate::TaskSpec): expand
/// `$FILE`/`$ROOT`/`$LINE` with [`substitute`](crate::substitute) and
/// attach puzzle input exactly like a built-in plan.
pub fn from_task_spec(
    spec: &crate::TaskSpec,
    ctx: &RunContext,
    exists: &dyn Fn(&Path) -> bool,
) -> RunConfig {
    let line = ctx.line.map_or_else(String::new, |l| l.to_string());
    let vars = std::collections::HashMap::from([
        ("FILE", ctx.file.to_string_lossy().into_owned()),
        ("ROOT", ctx.root.to_string_lossy().into_owned()),
        ("LINE", line),
    ]);
    let refs: std::collections::HashMap<&str, &str> =
        vars.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let mut run = ctx.step(
        spec.label.clone(),
        &crate::substitute(&spec.command, &refs),
        spec.args
            .iter()
            .map(|a| crate::substitute(a, &refs))
            .collect(),
    );
    // `step` hardcodes cwd=root/env={} for built-in plans; a named
    // spec's own cwd/env (variable-expanded, mirroring
    // `TaskSpec::expand`) must override them.
    if let Some(cwd) = &spec.cwd {
        run.cwd = Some(PathBuf::from(crate::substitute(cwd, &refs)));
    }
    run.env = spec
        .env
        .iter()
        .map(|(k, v)| (k.clone(), crate::substitute(v, &refs)))
        .collect();
    apply_input(ctx, exists, &mut run);
    run
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet as Set;

    fn exists_in(paths: &[&str]) -> impl Fn(&Path) -> bool {
        let set: Set<PathBuf> = paths.iter().map(PathBuf::from).collect();
        move |p: &Path| set.contains(p)
    }

    #[test]
    fn day_number_from_stems_and_dirs() {
        let cases: &[(&str, Option<u32>)] = &[
            ("day01.rs", Some(1)),
            ("Day01.java", Some(1)),
            ("day1.py", Some(1)),
            ("01.swift", Some(1)),
            ("src/day12/main.c", Some(12)),
            ("aoc/day01/Day01.java", Some(1)),
            // Test-class stems keep their day (issue #591): the flat
            // src/test/java layout has no day-bearing parent directory.
            ("Day15Test.java", Some(15)),
            ("src/test/java/Day15Test.java", Some(15)),
            ("day1test.py", Some(1)),
            ("01Test.java", Some(1)),
            ("DayTest.java", None),
            ("Fastest.java", None),
            ("Contest.py", None),
            ("solution2024.py", None),
            ("day.rs", None),
            ("dayx1.rs", None),
            ("README.md", None),
            ("input.txt", None),
        ];
        for (path, want) in cases {
            assert_eq!(day_number(Path::new(path)), *want, "{path}");
        }
    }

    #[test]
    fn input_candidates_prefer_root_inputs_padded() {
        let got = input_candidates(Path::new("/w"), Path::new("/w/src/day01.rs"));
        assert_eq!(
            got[0],
            PathBuf::from("/w/inputs/day01.txt"),
            "Will's AoC layout first: {got:?}"
        );
        assert_eq!(got[1], PathBuf::from("/w/inputs/day1.txt"));
        assert!(got.contains(&PathBuf::from("/w/src/day01.txt")));
        assert!(got.contains(&PathBuf::from("/w/src/input.txt")));
        // No day number: only the generic candidates survive.
        let generic = input_candidates(Path::new("/w"), Path::new("/w/sol.py"));
        assert_eq!(generic, vec![PathBuf::from("/w/input.txt")]);
    }

    #[test]
    fn day_paths_use_the_aoc_layout() {
        // The layout project_plan/input_candidates assume (#682):
        // zero-padded DayNN source under src/main/java, dayNN input
        // under inputs/, at any root including an empty (relative) one.
        assert_eq!(
            day_paths(Path::new("/w"), 15),
            (
                PathBuf::from("/w/src/main/java/Day15.java"),
                PathBuf::from("/w/inputs/day15.txt")
            )
        );
        assert_eq!(
            day_paths(Path::new("/w"), 1),
            (
                PathBuf::from("/w/src/main/java/Day01.java"),
                PathBuf::from("/w/inputs/day01.txt")
            )
        );
        assert_eq!(
            day_paths(Path::new(""), 9),
            (
                PathBuf::from("src/main/java/Day09.java"),
                PathBuf::from("inputs/day09.txt")
            )
        );
        // Wider day numbers keep their full width, and the input
        // path is the first candidate resolve_input would pick.
        let (source, input) = day_paths(Path::new("/w"), 100);
        assert_eq!(source, PathBuf::from("/w/src/main/java/Day100.java"));
        let exists = exists_in(&["/w/inputs/day100.txt"]);
        assert_eq!(
            resolve_input(Path::new("/w"), &source, &exists),
            Some(input)
        );
        assert_eq!(day_number(&source), Some(100));
    }

    #[test]
    fn java_day_template_matches_its_file_and_layout() {
        for day in [1_u32, 9, 15, 25, 100] {
            let template = java_day_template(day);
            let (source, _) = day_paths(Path::new("/w"), day);
            let stem = source.file_stem().unwrap().to_str().unwrap();
            // Java requires the public class to match the file stem.
            assert!(
                template.contains(&format!("public final class {stem} {{")),
                "day {day}: template names {stem}:\n{template}"
            );
            // The Gradle plan attaches no stdin: the program finds
            // its own input under inputs/ (or argv[0]).
            let input_name = format!("day{day:02}.txt");
            assert!(
                template.contains(&format!("\"inputs/{input_name}\"")),
                "day {day}: reads inputs/{input_name}:\n{template}"
            );
            assert!(template.contains("part1(data)"), "day {day}:\n{template}");
            assert!(template.contains("part2(data)"), "day {day}:\n{template}");
            assert!(template.ends_with("}\n"), "day {day}:\n{template}");
        }
        // The day-15 skeleton verbatim (the walkthrough shape).
        let expected = [
            "import java.io.IOException;",
            "import java.nio.file.Files;",
            "import java.nio.file.Path;",
            "",
            "public final class Day15 {",
            "    public static void main(String[] args) throws IOException {",
            "        Path input = args.length > 0 ? Path.of(args[0]) : Path.of(\"inputs/day15.txt\");",
            "        String data = Files.readString(input);",
            "        System.out.println(\"part 1: \" + part1(data));",
            "        System.out.println(\"part 2: \" + part2(data));",
            "    }",
            "",
            "    static long part1(String data) {",
            "        // TODO: solve part 1.",
            "        return 0;",
            "    }",
            "",
            "    static long part2(String data) {",
            "        // TODO: solve part 2.",
            "        return 0;",
            "    }",
            "}",
        ]
        .join("\n")
            + "\n";
        assert_eq!(java_day_template(15), expected);
    }

    #[test]
    fn resolve_input_picks_first_existing() {
        let exists = exists_in(&["/w/src/input.txt", "/w/inputs/day01.txt"]);
        assert_eq!(
            resolve_input(Path::new("/w"), Path::new("/w/src/day01.rs"), &exists),
            Some(PathBuf::from("/w/inputs/day01.txt"))
        );
        let none = exists_in(&[]);
        assert_eq!(
            resolve_input(Path::new("/w"), Path::new("/w/src/day01.rs"), &none),
            None
        );
    }

    #[test]
    fn compiled_output_keeps_extension_to_avoid_collisions() {
        assert_eq!(
            compiled_output_path(Path::new("/w/day01.cpp")),
            PathBuf::from("/w/day01.cpp.kestrel-run")
        );
        assert_ne!(
            compiled_output_path(Path::new("/w/day01.cpp")),
            compiled_output_path(Path::new("/w/day01.rs"))
        );
    }

    #[test]
    fn single_file_defaults_per_language() {
        let never = |_: &Path| false;
        let cases: &[(&str, Option<&str>, Option<&str>)] = &[
            // file, compile program, run program
            ("day01.swift", None, Some("swift")),
            ("day01.rs", Some("rustc"), None), // run program is the output path
            ("day01.cpp", Some("c++"), None),
            ("day01.c", Some("cc"), None),
            ("day01.py", None, Some("python3")),
            ("day01.ts", None, Some("bun")),
            ("Day01.java", None, Some("java")),
            ("day01.blood", None, None),
            ("notes.txt", None, None),
        ];
        for (file, compile, run) in cases {
            let ctx = RunContext::new("/w", format!("/w/{file}"));
            let plan = single_file_plan(&ctx, &never);
            match (compile, plan) {
                (None, None) => {}
                (_, None) => panic!("{file}: expected a plan"),
                (Some(want), Some(plan)) => {
                    assert_eq!(
                        plan.compile.as_ref().map(|c| c.program.as_str()),
                        Some(*want),
                        "{file} compile"
                    );
                    let want_run = run.unwrap_or("/w/");
                    assert!(
                        plan.run.program.contains(want_run) || run.is_none(),
                        "{file} run program {}",
                        plan.run.program
                    );
                    assert!(plan.compile.unwrap().stdin_file.is_none(), "{file}");
                }
                (None, Some(plan)) => {
                    assert!(plan.compile.is_none(), "{file} must not compile");
                    assert_eq!(plan.run.program, run.unwrap(), "{file}");
                }
            }
        }
    }

    #[test]
    fn input_modes_attach_to_run_step_only() {
        let exists = exists_in(&["/w/inputs/day01.txt"]);
        // Stdin (default)
        let ctx = RunContext::new("/w", "/w/day01.py");
        let plan = single_file_plan(&ctx, &exists).unwrap();
        assert_eq!(
            plan.run.stdin_file,
            Some(PathBuf::from("/w/inputs/day01.txt"))
        );
        // Arg
        let ctx = RunContext {
            input_mode: InputMode::Arg,
            ..RunContext::new("/w", "/w/day01.py")
        };
        let plan = single_file_plan(&ctx, &exists).unwrap();
        assert!(plan.run.stdin_file.is_none());
        assert_eq!(plan.run.args.last().unwrap(), "/w/inputs/day01.txt");
        // None
        let ctx = RunContext {
            input_mode: InputMode::None,
            ..RunContext::new("/w", "/w/day01.py")
        };
        let plan = single_file_plan(&ctx, &exists).unwrap();
        assert!(plan.run.stdin_file.is_none());
        assert!(!plan.run.args.iter().any(|a| a.contains("day01.txt")));
        // Explicit override wins over candidates.
        let ctx = RunContext {
            input_override: Some(PathBuf::from("/elsewhere/sample.txt")),
            ..RunContext::new("/w", "/w/day01.py")
        };
        let plan = single_file_plan(&ctx, &exists).unwrap();
        assert_eq!(
            plan.run.stdin_file,
            Some(PathBuf::from("/elsewhere/sample.txt"))
        );
        // Missing input: run bare instead of inventing a path.
        let never = |_: &Path| false;
        let plan = single_file_plan(&RunContext::new("/w", "/w/day01.py"), &never).unwrap();
        assert!(plan.run.stdin_file.is_none());
    }

    #[test]
    fn gradle_project_plan_uses_day_and_root_cwd() {
        let exists = exists_in(&["/w/gradlew", "/w/build.gradle.kts"]);
        let plan = project_plan(
            Path::new("/w"),
            Some(Path::new("/w/src/main/java/aoc/day01/Day01.java")),
            &exists,
        )
        .unwrap();
        assert_eq!(plan.run.program, "./gradlew");
        assert_eq!(plan.run.args, ["run", "-Pday=1"]);
        assert_eq!(plan.run.cwd, Some(PathBuf::from("/w")));
        assert!(
            plan.run.stdin_file.is_none(),
            "Gradle program reads inputs/ itself"
        );
        // Incompatible file (Python in a Gradle folder) gets no project plan.
        assert!(project_plan(Path::new("/w"), Some(Path::new("/w/day01.py")), &exists).is_none());
    }

    #[test]
    fn gradle_project_plan_without_day_still_uses_gradle() {
        // A day-less Java file in a Gradle root (the conventional
        // `Solution.java` entry point) must not fall back to the JDK
        // single-file launcher — that bypasses the build entirely.
        let exists = exists_in(&["/w/gradlew", "/w/build.gradle"]);
        let plan = project_plan(
            Path::new("/w"),
            Some(Path::new("/w/src/main/java/Solution.java")),
            &exists,
        )
        .unwrap();
        assert_eq!(plan.run.program, "./gradlew");
        assert_eq!(plan.run.args, ["run"]);
        assert_eq!(plan.run.label, "Gradle: Run");
        assert_eq!(plan.run.cwd, Some(PathBuf::from("/w")));

        // No file at all (run-the-project entry point) also plans Gradle.
        let plan = project_plan(Path::new("/w"), None, &exists).unwrap();
        assert_eq!(plan.run.args, ["run"]);

        // Markerless folder: still no plan (single-file fallback owns it).
        let never = |_: &Path| false;
        assert!(
            project_plan(Path::new("/w"), Some(Path::new("/w/Solution.java")), &never).is_none()
        );
    }

    #[test]
    fn gradle_plan_accepts_any_single_marker() {
        // Issue #593: one marker identifies a Gradle project (mirroring
        // detect_kinds); a partially-listed root must not silently
        // degrade to the single-file java launcher.
        for marker in ["gradlew", "build.gradle", "build.gradle.kts"] {
            let exists = exists_in(&[&format!("/w/{marker}")]);
            let plan = project_plan(
                Path::new("/w"),
                Some(Path::new("/w/src/main/java/Day15.java")),
                &exists,
            )
            .unwrap_or_else(|| panic!("single marker {marker} must plan Gradle"));
            assert_eq!(plan.run.program, "./gradlew", "{marker}");
            assert_eq!(plan.run.args, ["run", "-Pday=15"], "{marker}");
        }
        // Incompatible languages are still rejected with a lone marker.
        let exists = exists_in(&["/w/gradlew"]);
        assert!(project_plan(Path::new("/w"), Some(Path::new("/w/day01.py")), &exists).is_none());
    }

    #[test]
    fn gradle_plan_for_active_puzzle_input() {
        // Issue #593: Cmd-R with inputs/day15.txt active runs day 15.
        let exists = exists_in(&["/w/build.gradle"]);
        let plan = project_plan(
            Path::new("/w"),
            Some(Path::new("/w/inputs/day15.txt")),
            &exists,
        )
        .unwrap();
        assert_eq!(plan.run.program, "./gradlew");
        assert_eq!(plan.run.args, ["run", "-Pday=15"]);
        assert!(plan.run.stdin_file.is_none());

        // A day-numbered .txt outside inputs/, and a day-less .txt inside
        // inputs/, are not puzzle inputs for this purpose.
        assert!(project_plan(Path::new("/w"), Some(Path::new("/w/day15.txt")), &exists).is_none());
        assert!(project_plan(
            Path::new("/w"),
            Some(Path::new("/w/inputs/input.txt")),
            &exists
        )
        .is_none());
        // And without any marker the input file gets no plan at all.
        let never = |_: &Path| false;
        assert!(project_plan(
            Path::new("/w"),
            Some(Path::new("/w/inputs/day15.txt")),
            &never
        )
        .is_none());
    }

    #[test]
    fn gradle_plan_for_flat_test_file_keeps_its_day() {
        // Issue #591: src/test/java/Day15Test.java (flat layout, no
        // day-bearing parent) must still plan `./gradlew run -Pday=15`,
        // and its puzzle input must resolve to inputs/day15.txt.
        let exists = exists_in(&["/w/gradlew", "/w/build.gradle", "/w/inputs/day15.txt"]);
        let plan = project_plan(
            Path::new("/w"),
            Some(Path::new("/w/src/test/java/Day15Test.java")),
            &exists,
        )
        .unwrap();
        assert_eq!(plan.run.args, ["run", "-Pday=15"]);

        let ctx = RunContext::new("/w", "/w/src/test/java/Day15Test.java");
        let resolved = resolve_input(&ctx.root, &ctx.file, &exists);
        assert_eq!(resolved, Some(PathBuf::from("/w/inputs/day15.txt")));
    }

    #[test]
    fn run_plan_falls_back_to_single_file() {
        let never = |_: &Path| false;
        let ctx = RunContext::new("/w", "/w/loose/day02.py");
        let plan = run_plan(&ctx, &never).unwrap();
        assert_eq!(plan.run.program, "python3");
    }

    #[test]
    fn from_task_spec_substitutes_and_attaches_input() {
        let exists = exists_in(&["/w/inputs/day01.txt"]);
        let spec = crate::TaskSpec {
            label: "Mine".to_string(),
            command: "python3".to_string(),
            args: vec!["$FILE".to_string()],
            cwd: None,
            env: Default::default(),
            group: None,
        };
        let ctx = RunContext {
            line: Some(7),
            ..RunContext::new("/w", "/w/day01.py")
        };
        let run = from_task_spec(&spec, &ctx, &exists);
        assert_eq!(run.args, ["/w/day01.py"]);
        assert_eq!(run.stdin_file, Some(PathBuf::from("/w/inputs/day01.txt")));
        assert_eq!(run.timeout_ms, Some(DEFAULT_TIMEOUT_MS));
    }

    #[test]
    fn from_task_spec_applies_cwd_and_env() {
        let never = |_: &Path| false;
        let spec = crate::TaskSpec {
            label: "Mine".to_string(),
            command: "python3".to_string(),
            args: vec!["$FILE".to_string()],
            cwd: Some("$ROOT/sub".to_string()),
            env: [
                ("INPUT".to_string(), "$FILE".to_string()),
                ("PLAIN".to_string(), "x".to_string()),
            ]
            .into_iter()
            .collect(),
            group: None,
        };
        let ctx = RunContext::new("/w", "/w/day01.py");
        let run = from_task_spec(&spec, &ctx, &never);
        assert_eq!(run.cwd, Some(PathBuf::from("/w/sub")));
        assert_eq!(
            run.env.get("INPUT").map(String::as_str),
            Some("/w/day01.py")
        );
        assert_eq!(run.env.get("PLAIN").map(String::as_str), Some("x"));
    }

    #[test]
    fn serde_round_trip() {
        let ctx = RunContext::new("/w", "/w/day01.rs");
        let plan = single_file_plan(&ctx, &|_| false).unwrap();
        let json = serde_json::to_string(&plan).unwrap();
        let back: RunPlan = serde_json::from_str(&json).unwrap();
        assert_eq!(back, plan);
    }
}
