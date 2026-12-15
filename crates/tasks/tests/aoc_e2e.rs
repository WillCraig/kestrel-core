//! Advent of Code end-to-end journey, through the public crate APIs
//! exactly as the iPad shell composes them.
//!
//! Will's live setup (Dec 15): a Java/Gradle repo —
//! `src/main/java/...`, `build.gradle.kts`, `./gradlew run`/`test`,
//! JUnit 5. This suite builds that repo in a tempdir and drives the
//! whole loop without a daemon or a JDK:
//!
//! 1. **Open folder** — `FileTree::scan` indexes sources (and prunes
//!    Gradle `build/` output), `detect_in_dir` sees the Gradle
//!    project, the file finder ranks `Day01`.
//! 2. **Edit** — the broken solution is fixed with `kestrel-vim`
//!    motions/ex commands; the failing test expectation is fixed
//!    with `kestrel-editor` selections; the C API (`kestrel-capi`)
//!    drives the same shape of edits, frame production and event
//!    polling a shell would.
//! 3. **Save** — through `LocalFs::write_atomic`, byte-exact.
//! 4. **Run** — `TaskRunner` started from the Gradle default tasks
//!    (`./gradlew test`) and from `project_plan`
//!    (`./gradlew run -Pday=1`), gated by `RunOnSave` debounce,
//!    driven by a fake executor replaying real-shaped
//!    javac/Gradle/JUnit output as streamed `Response` frames
//!    (split mid-line, as daemon output arrives).
//! 5. **Diagnose** — problem-matcher hits are resolved to workspace
//!    files (absolute javac paths stripped against the root, bare
//!    stack-frame filenames found via the finder index) and
//!    published into `kestrel-lsp`'s `DiagnosticsStore` with exact
//!    0-based line/col; the clean rerun clears them.
//!
//! Known seams exercised honestly rather than hidden: `VimState` is
//! a standalone engine (no Vim→Editor bridge yet, see #205), so the
//! vim fix and the editor fix run as two drives over the fixture
//! text that must each land byte-exact on disk; the
//! Problem→diagnostic mapping below is the shell-side reference
//! wiring (capi producer wiring is #206).

use std::collections::HashMap;
use std::ffi::CString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use kestrel_buffer::{Buffer, Point};
use kestrel_capi::editor::{
    kestrel_editor_close, kestrel_editor_handle_command, kestrel_editor_next_event,
    kestrel_editor_open, kestrel_editor_pending_events, kestrel_editor_set_selection_utf16,
    kestrel_editor_text, kestrel_frame, KestrelCommand, KestrelEvent, KestrelEventKind,
};
use kestrel_capi::{kestrel_string_free, KestrelStatus, KestrelString};
use kestrel_editor::movement::Motion;
use kestrel_editor::{Editor, EditorCommand, Selection, SelectionSet};
use kestrel_lsp::{path_to_file_uri, DiagnosticsStore, Severity as DiagSeverity};
use kestrel_project::fs::{block_on, Fs, LocalFs};
use kestrel_project::{FileTree, ScanOptions};
use kestrel_remote_proto::{Request, Response, Stream};
use kestrel_search::{FinderConfig, FinderIndex};
use kestrel_tasks::{
    default_tasks_for, detect_in_dir, run_plan, ApplyOutcome, Problem, ProjectKind, RunContext,
    RunOnSave, RunOutcome, SaveAction, Severity as ProblemSeverity, TaskContext, TaskGroup,
    TaskRunner, DEFAULT_DEBOUNCE_MS,
};
use kestrel_terminal::Terminal;
use kestrel_vim::state::VimState;

/// The broken solution as Will would open it on Dec 15: a typo'd
/// total (`totl`) and a missing `;` on line 21.
const DAY01_BROKEN: &str = r#"package aoc.day01;

import java.io.IOException;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.List;

public final class Day01 {
    public static void main(String[] args) throws IOException {
        Path input = Path.of("inputs/day01.txt");
        String data = Files.readString(input);
        System.out.println("part 1: " + solve(data));
    }

    static int solve(String data) {
        int totl = 0;
        for (String token : data.trim().split("\\s+")) {
            int value = Integer.parseInt(token);
            totl += value;
        }
        return totl
    }
}
"#;

/// The test file; line 10 carries the wrong expectation (`41`).
const DAY01_TEST: &str = r#"package aoc.day01;

import static org.junit.jupiter.api.Assertions.assertEquals;

import org.junit.jupiter.api.Test;

class Day01Test {
    @Test
    void part1() {
        assertEquals(41, Day01.solve("42\n"));
    }

    @Test
    void part2IgnoresBlankTokens() {
        assertEquals(3, Day01.solve("1 2"));
    }
}
"#;

/// Line 12 (`repositories {`, column 5) is the Kotlin DSL error site
/// replayed in the kotlin test.
const BUILD_GRADLE_KTS: &str = r#"plugins {
    java
    application
}

group = "aoc"
version = "1.0"

description = "Advent of Code solutions"

// Repositories are declared below.
repositories {
    mavenCentral()
}

dependencies {
    testImplementation("org.junit.jupiter:junit-jupiter:5.10.2")
}

application {
    mainClass.set("aoc.day01.Day01")
}

tasks.test {
    useJUnitPlatform()
}
"#;

const MAIN_REL: &str = "src/main/java/aoc/day01/Day01.java";
const TEST_REL: &str = "src/test/java/aoc/day01/Day01Test.java";

/// A tempdir shaped like Will's AoC repo. Removed on drop.
struct AocFixture {
    root: PathBuf,
}

impl AocFixture {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("kestrel-aoc-e2e-{tag}-{}-{n}", std::process::id()));
        let fixture = Self { root };
        fixture.write("build.gradle.kts", BUILD_GRADLE_KTS);
        fixture.write("settings.gradle.kts", "rootProject.name = \"aoc\"\n");
        fixture.write("gradlew", "#!/bin/sh\nexec gradle \"$@\"\n");
        fixture.write(".gitignore", "build/\n.gradle/\n");
        fixture.write(MAIN_REL, DAY01_BROKEN);
        fixture.write(TEST_REL, DAY01_TEST);
        fixture.write("inputs/day01.txt", "42\n17\n");
        // Generated output a scan must never index.
        fixture.write(
            "build/generated/sources/Day01Gen.java",
            "package generated;\nfinal class Day01Gen {}\n",
        );
        fixture.write(".gradle/caches/modules.bin", "not a source file");
        fixture
    }

    fn root(&self) -> &Path {
        &self.root
    }

    fn root_str(&self) -> &str {
        self.root.to_str().expect("tempdir path is UTF-8")
    }

    fn write(&self, rel: &str, contents: &str) {
        let path = self.root.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("fixture dirs");
        }
        std::fs::write(&path, contents).expect("fixture file");
    }

    fn read(&self, rel: &str) -> String {
        std::fs::read_to_string(self.root.join(rel)).expect("fixture read")
    }
}

impl Drop for AocFixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Hermetic scan options (mirrors the project crate's own test
/// helper): no global/parent gitignore leakage from the host.
fn test_scan_options() -> ScanOptions {
    ScanOptions {
        respect_global_gitignore: false,
        respect_parent_ignores: false,
        ..ScanOptions::default()
    }
}

fn scan_fixture(fixture: &AocFixture) -> (FileTree, FinderIndex) {
    let tree = FileTree::scan(fixture.root(), &test_scan_options()).expect("scan");
    let finder = FinderIndex::from_file_tree(&tree, FinderConfig::default());
    (tree, finder)
}

/// The fake executor: replays one recorded run's output into the
/// `TaskRunner` as streamed `Response` frames — stdout split
/// mid-line the way daemon `Output` chunks arrive — and returns the
/// finished summary.
fn replay(
    runner: &mut TaskRunner,
    id: u64,
    stdout: &str,
    stderr: &str,
    exit_code: i32,
    now_ms: &mut u64,
) -> kestrel_tasks::RunSummary {
    let mut split = stdout.len() / 2;
    while split < stdout.len() && !stdout.is_char_boundary(split) {
        split += 1;
    }
    for chunk in [&stdout[..split], &stdout[split..]] {
        if chunk.is_empty() {
            continue;
        }
        *now_ms += 1;
        let outcome = runner.apply(
            &Response::Output {
                id,
                stream: Stream::Stdout,
                data: (*chunk).to_string(),
            },
            *now_ms,
        );
        assert!(
            matches!(outcome, ApplyOutcome::Consumed),
            "stdout chunk consumed: {outcome:?}"
        );
    }
    if !stderr.is_empty() {
        *now_ms += 1;
        let outcome = runner.apply(
            &Response::Output {
                id,
                stream: Stream::Stderr,
                data: stderr.to_string(),
            },
            *now_ms,
        );
        assert!(
            matches!(outcome, ApplyOutcome::Consumed),
            "stderr chunk consumed: {outcome:?}"
        );
    }
    *now_ms += 1;
    match runner.apply(
        &Response::Exit {
            id,
            code: exit_code,
        },
        *now_ms,
    ) {
        ApplyOutcome::Finished(summary) => summary,
        other => panic!("run finished after Exit frame, got {other:?}"),
    }
}

/// Starts the Gradle `test` default task (expanded like the shell
/// would) and returns the exec id plus the wire-visible command.
fn start_gradle_test(runner: &mut TaskRunner, fixture: &AocFixture, now_ms: u64) -> u64 {
    let spec = default_tasks_for(ProjectKind::Gradle)
        .into_iter()
        .find(|s| s.group == Some(TaskGroup::Test))
        .expect("gradle test task");
    let ctx = TaskContext::new(fixture.root_str()).with_file(MAIN_REL);
    let expanded = spec.expand(&ctx);
    let request = runner
        .start_task(&expanded, fixture.root_str(), now_ms)
        .expect("start ./gradlew test");
    match request {
        Request::Exec {
            id, program, args, ..
        } => {
            assert_eq!(program, "./gradlew");
            assert_eq!(args, ["test"]);
            id
        }
        other => panic!("exec request, got {other:?}"),
    }
}

/// Outcome of [`publish_problems`]: which files received located
/// diagnostics, and the location-less problems the output pane
/// would show instead.
struct PublishReport {
    located_uris: Vec<String>,
    locationless: Vec<Problem>,
}

/// Resolves one problem's file against the workspace: absolute
/// paths strip the root; root-relative paths join it; bare frame
/// filenames (`Day01Test.java`) are found through the finder index.
fn resolve_problem_file(problem: &Problem, root: &Path, finder: &FinderIndex) -> Option<PathBuf> {
    let file = problem.file.as_deref()?;
    let path = Path::new(file);
    if path.is_absolute() {
        return Some(
            path.strip_prefix(root)
                .map(Path::to_path_buf)
                .unwrap_or_else(|_| path.to_path_buf()),
        );
    }
    if file.contains('/') {
        return Some(path.to_path_buf());
    }
    finder
        .paths()
        .find(|candidate| candidate.file_name().is_some_and(|name| name == file))
        .map(Path::to_path_buf)
}

/// Shell-side reference wiring: group located problems per file,
/// publish `lsp_types::Diagnostic`s into the store (1-based
/// line/col → 0-based LSP positions, severity mapping, matcher
/// kind as source), and hand back the location-less remainder.
fn publish_problems(
    store: &mut DiagnosticsStore,
    problems: &[Problem],
    root: &Path,
    finder: &FinderIndex,
    buffers: &mut HashMap<PathBuf, Buffer>,
) -> PublishReport {
    let mut by_uri: HashMap<String, Vec<lsp_types::Diagnostic>> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    let mut locationless = Vec::new();
    for problem in problems {
        let Some(rel) = resolve_problem_file(problem, root, finder) else {
            locationless.push(problem.clone());
            continue;
        };
        let (line, col) = match problem.line {
            Some(line) => (line, problem.col),
            None => {
                locationless.push(problem.clone());
                continue;
            }
        };
        let uri = path_to_file_uri(&root.join(&rel).to_string_lossy());
        let severity = match problem.severity {
            ProblemSeverity::Error => lsp_types::DiagnosticSeverity::ERROR,
            ProblemSeverity::Warning => lsp_types::DiagnosticSeverity::WARNING,
            ProblemSeverity::Note => lsp_types::DiagnosticSeverity::INFORMATION,
        };
        let start = lsp_types::Position {
            line: line - 1,
            character: col.map_or(0, |c| c - 1),
        };
        let end = match col {
            Some(c) => lsp_types::Position {
                line: line - 1,
                character: c,
            },
            None => start,
        };
        let diag = lsp_types::Diagnostic {
            range: lsp_types::Range { start, end },
            severity: Some(severity),
            code: problem.code.clone().map(lsp_types::NumberOrString::String),
            source: Some(problem.kind.name().to_string()),
            message: problem.message.clone(),
            ..Default::default()
        };
        if !by_uri.contains_key(&uri) {
            order.push(uri.clone());
        }
        by_uri.entry(uri).or_default().push(diag);
        buffers.entry(rel.clone()).or_insert_with(|| {
            let text = std::fs::read_to_string(root.join(&rel)).expect("problem file reads");
            Buffer::from_text(&text)
        });
    }
    for uri in &order {
        let rel = rel_for_uri(uri, root, buffers);
        let buffer = buffers.get(&rel).expect("buffer loaded");
        let diags = by_uri.remove(uri).unwrap_or_default();
        store.publish(uri, None, diags, buffer);
    }
    PublishReport {
        located_uris: order,
        locationless,
    }
}

/// Recovers the workspace-relative path a URI was minted from, via
/// the buffers cache keys (`file://` root prefix strip).
fn rel_for_uri(uri: &str, root: &Path, buffers: &HashMap<PathBuf, Buffer>) -> PathBuf {
    let root_uri = format!("{}/", path_to_file_uri(&root.to_string_lossy()));
    let rel = uri.strip_prefix(&root_uri).unwrap_or(uri);
    let candidate = PathBuf::from(rel);
    if buffers.contains_key(&candidate) {
        candidate
    } else {
        buffers
            .keys()
            .find(|k| k.to_path_buf() == candidate)
            .cloned()
            .unwrap_or(candidate)
    }
}

/// The full text of a 0-based buffer line (diagnostic range checks).
fn line_text(buffer: &Buffer, zero_based_line: usize) -> String {
    let start = buffer.point_to_char(Point {
        line: zero_based_line,
        col: 0,
    });
    let next = buffer.point_to_char(Point {
        line: zero_based_line + 1,
        col: 0,
    });
    buffer
        .slice(start..next)
        .trim_end_matches(['\n', '\r'])
        .to_string()
}

/// Saved through the same atomic-write path the shell uses, then
/// read back byte-exact.
fn save_via_local_fs(fixture: &AocFixture, rel: &str, text: &str) {
    let fs = LocalFs::new(fixture.root()).expect("local fs");
    block_on(fs.write_atomic(Path::new(rel), text.as_bytes())).expect("atomic save");
    assert_eq!(fixture.read(rel), text, "save is byte-exact");
}

/// Recorded `javac` + Gradle compile-failure output. Absolute paths
/// interpolate the tempdir root, as Gradle prints them.
fn compile_failure_output(root: &str) -> String {
    format!(
        "\
> Task :compileJava FAILED
{root}/{MAIN_REL}:21: error: ';' expected
        return totl
                   ^
{root}/{MAIN_REL}:6: warning: [deprecation] Day01 is deprecated
1 error
1 warning

FAILURE: Build failed with an exception.

* What went wrong:
Execution failed for task ':compileJava'.
> Compilation failed; see the compiler error output for details.

* Try:
> Run with --stacktrace option to get the stack trace.

BUILD FAILED in 1s
"
    )
}

/// Recorded JUnit 5 failure output (`expected: <41> but was: <42>`
/// at `Day01Test.java:10`).
fn junit_failure_output(root: &str) -> String {
    format!(
        "\
> Task :test
Day01Test > part1() FAILED
    org.opentest4j.AssertionFailedError: expected: <41> but was: <42>
        at org.junit.jupiter.api.AssertionUtils.fail(AssertionUtils.java:55)
        at org.junit.jupiter.api.Assertions.fail(Assertions.java:112)
        at aoc.day01.Day01Test.part1(Day01Test.java:10)

1 test completed, 1 failed

> Task :test FAILED
FAILURE: Build failed with an exception.

* What went wrong:
Execution failed for task ':test'.
> There were failing tests. See the report at: file://{root}/build/reports/tests/test/index.html

* Try:
> Run with --stacktrace option to get the stack trace.

BUILD FAILED in 2s
"
    )
}

const SUCCESS_OUTPUT: &str = "\
> Task :compileJava
> Task :processResources NO-SOURCE
> Task :classes
> Task :compileTestJava
> Task :test

BUILD SUCCESSFUL in 2s
5 actionable tasks: 5 executed
";

/// Recorded `./gradlew run` app-crash output (throw site first).
fn app_crash_output() -> &'static str {
    "\
> Task :run FAILED
Exception in thread \"main\" java.lang.NullPointerException: Cannot invoke \"String.trim()\" because \"data\" is null
\tat aoc.day01.Day01.solve(Day01.java:16)
\tat aoc.day01.Day01.main(Day01.java:12)

FAILURE: Build failed with an exception.

* What went wrong:
Execution failed for task ':run'.
> Process 'command '/opt/jdk/bin/java'' finished with non-zero exit value 1

* Try:
> Run with --stacktrace option to get the stack trace.

BUILD FAILED in 1s
"
}

#[test]
fn open_folder_scan_find_and_detect_gradle() {
    let fixture = AocFixture::new("open");
    let (tree, mut finder) = scan_fixture(&fixture);

    // Sources are indexed; Gradle outputs are not.
    assert!(tree.entry_by_path(Path::new(MAIN_REL)).is_some());
    assert!(tree.entry_by_path(Path::new(TEST_REL)).is_some());
    assert!(tree.entry_by_path(Path::new("build.gradle.kts")).is_some());
    assert!(tree.entry_by_path(Path::new("build")).is_none());
    assert!(tree.entry_by_path(Path::new(".gradle")).is_none());
    assert!(
        finder
            .paths()
            .all(|p| !p.starts_with("build") && !p.starts_with(".gradle")),
        "generated outputs stay out of the finder"
    );

    // Fuzzy find surfaces both Day01 files; recency then ranks the
    // one being edited first (the shell's open-buffer boost shape).
    let hits = finder.query_at("Day01", 10, 0);
    let hit_paths: Vec<String> = hits
        .iter()
        .map(|h| h.path.to_string_lossy().into_owned())
        .collect();
    assert!(
        hit_paths.iter().any(|p| p == MAIN_REL),
        "solution found: {hit_paths:?}"
    );
    assert!(
        hit_paths.iter().any(|p| p == TEST_REL),
        "test found: {hit_paths:?}"
    );
    finder.record_access_at(Path::new(MAIN_REL), 1_000);
    let recent = finder.query_at("", 1, 1_000);
    assert_eq!(recent[0].path, Path::new(MAIN_REL));

    // Project detection and the default Gradle task set.
    assert_eq!(detect_in_dir(fixture.root()), [ProjectKind::Gradle]);
    let tasks = default_tasks_for(ProjectKind::Gradle);
    let by_group = |group: TaskGroup| {
        tasks
            .iter()
            .find(|s| s.group == Some(group))
            .unwrap_or_else(|| panic!("{group:?} task"))
    };
    assert_eq!(by_group(TaskGroup::Build).command, "./gradlew");
    assert_eq!(by_group(TaskGroup::Build).args, ["build"]);
    assert_eq!(by_group(TaskGroup::Run).args, ["run"]);
    assert_eq!(by_group(TaskGroup::Test).args, ["test"]);
}

#[test]
fn aoc_loop_compile_fail_fix_junit_fail_fix_green() {
    let fixture = AocFixture::new("loop");
    let (_tree, finder) = scan_fixture(&fixture);
    let root = fixture.root().to_path_buf();
    let mut runner = TaskRunner::new();
    let mut store = DiagnosticsStore::new();
    let mut buffers: HashMap<PathBuf, Buffer> = HashMap::new();
    let mut now: u64 = 1_000;
    let mut on_save = RunOnSave::new(DEFAULT_DEBOUNCE_MS);

    // --- Run 1: `./gradlew test` on the broken solution -----------
    // Save event → debounce → run (the shell's rerun-on-save gate).
    assert_eq!(
        on_save.on_saved(now, true),
        SaveAction::Schedule(now + DEFAULT_DEBOUNCE_MS)
    );
    assert!(on_save.poll(now + DEFAULT_DEBOUNCE_MS - 1).is_none());
    assert!(on_save.poll(now + DEFAULT_DEBOUNCE_MS).is_some());
    let id = start_gradle_test(&mut runner, &fixture, now);
    let summary = replay(
        &mut runner,
        id,
        &compile_failure_output(fixture.root_str()),
        "",
        1,
        &mut now,
    );
    assert_eq!(summary.exit_code(), Some(1));
    assert!(on_save.on_run_finished(now).is_none());
    assert_eq!(summary.problems.len(), 3, "{:?}", summary.problems);

    let report = publish_problems(&mut store, &summary.problems, &root, &finder, &mut buffers);
    assert_eq!(
        report.located_uris.len(),
        1,
        "both javac hits land on Day01.java"
    );
    assert_eq!(
        report.locationless.len(),
        1,
        "the Gradle summary stays location-less"
    );
    assert_eq!(report.locationless[0].code.as_deref(), Some(":compileJava"));

    let main_uri = path_to_file_uri(&root.join(MAIN_REL).to_string_lossy());
    let main_buffer = buffers.get(Path::new(MAIN_REL)).expect("main buffer");
    let resolved = store.document(&main_uri, main_buffer);
    assert_eq!(resolved.len(), 2, "error + warning on Day01.java");
    // Document order: the line-6 warning resolves before the
    // line-21 error.
    assert_eq!(resolved[0].severity, DiagSeverity::Warning);
    assert_eq!(
        main_buffer.char_to_point(resolved[0].range.start),
        Point { line: 5, col: 0 }
    );
    assert_eq!(resolved[1].severity, DiagSeverity::Error);
    // javac reports no column on the diagnostic line; the caret
    // line pins it just past `totl` (#397): char col 19 of line 21
    // (0-based 20), where the `;` belongs.
    assert_eq!(
        main_buffer.char_to_point(resolved[1].range.start),
        Point { line: 20, col: 19 }
    );
    assert_eq!(line_text(main_buffer, 20), "        return totl");

    // --- Fix the solution with Vim motions, save ------------------
    let mut vim = VimState::new(DAY01_BROKEN);
    let _ = vim.feed(":%s/totl/total/g<CR>");
    let _ = vim.feed("/return total<CR>");
    let _ = vim.feed("A;<Esc>");
    let fixed = vim.text().to_string();
    assert!(!fixed.contains("totl"), "typo renamed everywhere:\n{fixed}");
    assert!(
        fixed.contains("return total;"),
        "semicolon appended:\n{fixed}"
    );
    assert_eq!(
        line_text(&Buffer::from_text(&fixed), 20),
        "        return total;"
    );
    save_via_local_fs(&fixture, MAIN_REL, &fixed);

    // --- Run 2: compiles now; JUnit assertion fails ----------------
    assert_eq!(
        on_save.on_saved(now, true),
        SaveAction::Schedule(now + DEFAULT_DEBOUNCE_MS)
    );
    assert!(on_save.poll(now + DEFAULT_DEBOUNCE_MS).is_some());
    let id = start_gradle_test(&mut runner, &fixture, now);
    let summary = replay(
        &mut runner,
        id,
        &junit_failure_output(fixture.root_str()),
        "",
        1,
        &mut now,
    );
    assert_eq!(summary.exit_code(), Some(1));
    assert!(on_save.on_run_finished(now).is_none());
    assert_eq!(summary.problems.len(), 2, "{:?}", summary.problems);

    // Refresh the cached main buffer from disk (the engine's buffer
    // is authoritative post-save) and republish both files' state.
    buffers.insert(
        PathBuf::from(MAIN_REL),
        Buffer::from_text(&fixture.read(MAIN_REL)),
    );
    let report = publish_problems(&mut store, &summary.problems, &root, &finder, &mut buffers);
    assert_eq!(report.located_uris.len(), 1);
    assert_eq!(report.locationless[0].code.as_deref(), Some(":test"));

    let test_uri = path_to_file_uri(&root.join(TEST_REL).to_string_lossy());
    let test_buffer = buffers.get(Path::new(TEST_REL)).expect("test buffer");
    let resolved = store.document(&test_uri, test_buffer);
    assert_eq!(resolved.len(), 1, "one JUnit diagnostic on the test file");
    assert_eq!(resolved[0].severity, DiagSeverity::Error);
    assert_eq!(
        resolved[0].diagnostic.code,
        Some(lsp_types::NumberOrString::String(
            "org.opentest4j.AssertionFailedError".into()
        ))
    );
    // Anchored at the user frame (line 10 → 0-based 9), not at
    // JUnit's AssertionUtils.
    assert_eq!(
        test_buffer.char_to_point(resolved[0].range.start),
        Point { line: 9, col: 0 }
    );
    assert!(
        line_text(test_buffer, 9).contains("assertEquals(41"),
        "{}",
        line_text(test_buffer, 9)
    );
    assert!(resolved[0]
        .diagnostic
        .message
        .contains("expected: <41> but was: <42>"));

    // --- Fix the expectation with the editor, save -----------------
    let mut editor = Editor::from_text(&fixture.read(TEST_REL));
    editor
        .handle(EditorCommand::Move(Motion::DocumentEnd))
        .expect("move to end");
    assert_eq!(
        editor.selections().as_slice()[0].head,
        editor.buffer().text().chars().count()
    );
    let at = DAY01_TEST.find("assertEquals(41").unwrap() + "assertEquals(".len();
    let mut set = SelectionSet::default();
    set.add(Selection {
        anchor: at,
        head: at + 2,
    });
    editor
        .handle(EditorCommand::SetSelections(set))
        .expect("select 41");
    let outcome = editor
        .handle(EditorCommand::InsertText("42".to_string()))
        .expect("insert 42");
    assert!(outcome.buffer_changed);
    let fixed_test = editor.buffer().text();
    assert!(fixed_test.contains("assertEquals(42,"), "{fixed_test}");
    assert!(!fixed_test.contains("assertEquals(41,"), "{fixed_test}");
    save_via_local_fs(&fixture, TEST_REL, &fixed_test);

    // --- Run 3: green; diagnostics clear ---------------------------
    assert_eq!(
        on_save.on_saved(now, true),
        SaveAction::Schedule(now + DEFAULT_DEBOUNCE_MS)
    );
    assert!(on_save.poll(now + DEFAULT_DEBOUNCE_MS).is_some());
    let id = start_gradle_test(&mut runner, &fixture, now);
    let summary = replay(&mut runner, id, SUCCESS_OUTPUT, "", 0, &mut now);
    assert_eq!(summary.exit_code(), Some(0));
    assert!(summary.problems.is_empty(), "{:?}", summary.problems);
    assert!(on_save.on_run_finished(now).is_none());

    // Clean run publishes empty sets (buffers reloaded from disk).
    buffers.insert(
        PathBuf::from(MAIN_REL),
        Buffer::from_text(&fixture.read(MAIN_REL)),
    );
    buffers.insert(
        PathBuf::from(TEST_REL),
        Buffer::from_text(&fixture.read(TEST_REL)),
    );
    let report = publish_problems(&mut store, &[], &root, &finder, &mut buffers);
    assert!(report.located_uris.is_empty());
    for (uri, rel) in [(&main_uri, MAIN_REL), (&test_uri, TEST_REL)] {
        let cleared = store.publish(uri, None, Vec::new(), buffers.get(Path::new(rel)).unwrap());
        assert!(matches!(
            cleared,
            kestrel_lsp::ApplyOutcome::Applied { count: 0 }
        ));
    }
    assert_eq!(store.project_counts().total(), 0);

    // --- `./gradlew run -Pday=1` via project_plan ------------------
    let exists = |p: &Path| p.exists();
    let ctx = RunContext::new(root.clone(), root.join(MAIN_REL));
    let plan = run_plan(&ctx, &exists).expect("gradle run plan for day01");
    assert_eq!(plan.run.program, "./gradlew");
    assert_eq!(plan.run.args, ["run", "-Pday=1"]);
    assert_eq!(plan.run.cwd, Some(root.clone()));

    let request = runner.start_plan(&plan, None, now).expect("start plan");
    let Request::Exec {
        id, program, args, ..
    } = request
    else {
        panic!("exec request");
    };
    assert_eq!(program, "./gradlew");
    assert_eq!(args, ["run", "-Pday=1"]);
    let summary = replay(&mut runner, id, app_crash_output(), "", 1, &mut now);
    assert_eq!(summary.outcome, RunOutcome::Exited(1));
    assert_eq!(summary.problems.len(), 2, "{:?}", summary.problems);
    let crash = &summary.problems[0];
    assert!(crash.has_location(), "{crash:?}");
    assert_eq!(crash.file.as_deref(), Some("Day01.java"));
    assert_eq!(crash.line, Some(16));
    assert_eq!(summary.problems[1].code.as_deref(), Some(":run"));
}

#[test]
fn kotlin_dsl_error_maps_to_build_script() {
    let fixture = AocFixture::new("kotlin");
    let (_tree, finder) = scan_fixture(&fixture);
    let root = fixture.root().to_path_buf();
    let mut runner = TaskRunner::new();
    let mut store = DiagnosticsStore::new();
    let mut buffers: HashMap<PathBuf, Buffer> = HashMap::new();
    let mut now: u64 = 5_000;

    // The Build task fails before compiling anything: kotlinc
    // rejects the script and Gradle reports it on stderr.
    let spec = default_tasks_for(ProjectKind::Gradle)
        .into_iter()
        .find(|s| s.group == Some(TaskGroup::Build))
        .expect("gradle build task");
    let expanded = spec.expand(&TaskContext::new(fixture.root_str()));
    let request = runner
        .start_task(&expanded, fixture.root_str(), now)
        .expect("start ./gradlew build");
    let Request::Exec { id, .. } = request else {
        panic!("exec request");
    };
    let stderr = format!(
        "e: file://{}/build.gradle.kts:12:5: Unresolved reference: repositories\n",
        fixture.root_str()
    );
    let summary = replay(&mut runner, id, "", &stderr, 1, &mut now);
    assert_eq!(summary.exit_code(), Some(1));
    assert_eq!(summary.problems.len(), 1, "{:?}", summary.problems);

    let report = publish_problems(&mut store, &summary.problems, &root, &finder, &mut buffers);
    assert_eq!(report.located_uris.len(), 1);
    assert!(report.locationless.is_empty());
    let uri = path_to_file_uri(&root.join("build.gradle.kts").to_string_lossy());
    let buffer = buffers
        .get(Path::new("build.gradle.kts"))
        .expect("script buffer");
    let resolved = store.document(&uri, buffer);
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0].severity, DiagSeverity::Error);
    // Line 12 col 5 (1-based) → 0-based (11, 4) UTF-16, one char wide.
    assert_eq!(
        buffer.char_to_point(resolved[0].range.start),
        Point { line: 11, col: 4 }
    );
    // Column 5 in `repositories` is the `s` (`r`=1, `e`=2, `p`=3, `o`=4).
    assert_eq!(buffer.slice(resolved[0].range.clone()), "s");
    assert_eq!(line_text(buffer, 11), "repositories {");
    assert!(resolved[0]
        .diagnostic
        .message
        .contains("Unresolved reference"));
}

#[test]
fn capi_editor_drives_like_the_shell() {
    assert!(
        DAY01_BROKEN.is_ascii(),
        "offsets below assume char == UTF-16 unit"
    );
    let initial = CString::new(DAY01_BROKEN).expect("fixture has no NUL");
    // SAFETY: `initial` outlives the open call; the handle is used
    // and closed on this thread only.
    unsafe {
        let ed = kestrel_editor_open(initial.as_ptr());
        assert!(!ed.is_null(), "editor opens");
        assert_eq!(kestrel_editor_pending_events(ed), 0);

        // Unknown command codes are rejected, never applied (#205/#206
        // note: there are no Vim codes to reject yet — the shell
        // drives plain commands today).
        assert_eq!(
            kestrel_editor_handle_command(ed, 999, std::ptr::null()),
            KestrelStatus::InvalidArgument
        );

        // Caret to the end of line 21 (`        return totl`), then
        // type the missing semicolon — the capi shape of the fix.
        let line21_end = DAY01_BROKEN
            .lines()
            .take(21)
            .map(|l| l.len() + 1)
            .sum::<usize>()
            - 1;
        assert_eq!(
            kestrel_editor_set_selection_utf16(ed, line21_end, line21_end),
            KestrelStatus::Ok
        );
        let semi = CString::new(";").unwrap();
        assert_eq!(
            kestrel_editor_handle_command(ed, KestrelCommand::InsertText as i32, semi.as_ptr()),
            KestrelStatus::Ok
        );

        // Text round-trips through the save/export path.
        let mut out = KestrelString::EMPTY;
        assert_eq!(kestrel_editor_text(ed, &mut out), KestrelStatus::Ok);
        let bytes = if out.len == 0 {
            Vec::new()
        } else {
            std::slice::from_raw_parts(out.ptr.cast::<u8>(), out.len).to_vec()
        };
        assert_eq!(kestrel_string_free(&out), KestrelStatus::Ok);
        let text = String::from_utf8(bytes).expect("editor text is UTF-8");
        assert!(text.contains("return totl;"), "{text}");

        // A frame renders and decodes as a KDL1 blob.
        let mut blob = KestrelString::EMPTY;
        assert_eq!(
            kestrel_frame(ed, 0, 10, 400.0, &mut blob),
            KestrelStatus::Ok
        );
        let frame_bytes = if blob.len == 0 {
            Vec::new()
        } else {
            std::slice::from_raw_parts(blob.ptr.cast::<u8>(), blob.len).to_vec()
        };
        assert_eq!(kestrel_string_free(&blob), KestrelStatus::Ok);
        assert!(frame_bytes.starts_with(b"KDL1"), "KDL1 magic");
        let _decoded = kestrel_render::encode::decode(&frame_bytes).expect("frame decodes");

        // The edit queued exactly one BufferChanged event; drain it
        // (freeing the owned message) and confirm the queue empties.
        assert!(kestrel_editor_pending_events(ed) >= 1);
        let mut seen_buffer_changed = false;
        loop {
            let mut ev: KestrelEvent = std::mem::zeroed();
            match kestrel_editor_next_event(ed, &mut ev) {
                KestrelStatus::Ok => {
                    if ev.kind == KestrelEventKind::BufferChanged {
                        seen_buffer_changed = true;
                    }
                    assert_eq!(kestrel_string_free(&ev.message), KestrelStatus::Ok);
                }
                KestrelStatus::NoEvent => break,
                other => panic!("unexpected event status {other:?}"),
            }
        }
        assert!(seen_buffer_changed, "insert queued BufferChanged");
        assert_eq!(kestrel_editor_close(ed), KestrelStatus::Ok);
    }
}

#[test]
fn terminal_links_the_javac_line() {
    let fixture = AocFixture::new("term");
    let mut terminal = Terminal::new(120, 24);
    terminal.feed_str(&format!(
        "{}/{MAIN_REL}:21: error: ';' expected\n",
        fixture.root_str()
    ));
    let links = terminal.grid().all_links();
    let link = links
        .iter()
        .find(|located| located.link.path.ends_with("Day01.java"))
        .unwrap_or_else(|| panic!("javac line is clickable: {links:?}"));
    assert_eq!(link.link.line, 21);
    assert!(link.link.path.contains(MAIN_REL), "{}", link.link.path);
}
