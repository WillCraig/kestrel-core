//! Built-in default tasks per project kind, and detection of project kinds
//! from workspace marker files.
//!
//! [`default_tasks_for`] returns sensible starting points — editors and CI
//! conventions, not project-specific customisation. Projects override or
//! extend them in `.kestrel/tasks.json`; see [`crate::spec`] for that format.
//!
//! Detection is deliberately shallow and filename-only: callers pass the
//! paths of a directory listing (typically the workspace root) and get back
//! the kinds whose marker files are present. It never reads file contents,
//! so it is cheap enough to run on project open and safe on untrusted trees.

use crate::spec::{TaskGroup, TaskSpec, TasksFile};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// A kind of project Kestrel can offer built-in tasks for.
///
/// `CMake` and `Make` are the C/C++ entries: a build system alone cannot
/// tell C from C++ (that needs `project()` contents or source extensions),
/// and both languages share the same task shapes, so Kestrel does not
/// pretend to distinguish them here.
///
/// `Blood` is reserved for Kit Langton's Blood compiler, which is not
/// public yet; see [`ProjectKind::is_tbd`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ProjectKind {
    Swift,
    Rust,
    CMake,
    Make,
    Python,
    TypeScript,
    /// Java projects built with Gradle (`build.gradle` /
    /// `build.gradle.kts`, usually with the `gradlew` wrapper);
    /// mirrors `Language::Java` in `kestrel-syntax` (issue #103).
    Gradle,
    Blood,
}

impl ProjectKind {
    pub const ALL: [ProjectKind; 8] = [
        ProjectKind::Swift,
        ProjectKind::Rust,
        ProjectKind::CMake,
        ProjectKind::Make,
        ProjectKind::Python,
        ProjectKind::TypeScript,
        ProjectKind::Gradle,
        ProjectKind::Blood,
    ];

    /// Human-readable kind name for menus and diagnostics.
    pub fn name(self) -> &'static str {
        match self {
            ProjectKind::Swift => "Swift",
            ProjectKind::Rust => "Rust",
            ProjectKind::CMake => "C/C++ (CMake)",
            ProjectKind::Make => "C/C++ (Make)",
            ProjectKind::Python => "Python",
            ProjectKind::TypeScript => "TypeScript",
            ProjectKind::Gradle => "Java (Gradle)",
            ProjectKind::Blood => "Blood",
        }
    }

    /// Whether built-in tasks for this kind are still TBD.
    ///
    /// Blood has no public compiler yet, so there is nothing sensible to
    /// run: [`default_tasks_for`] returns no tasks for it. This mirrors
    /// `GrammarStatus::AwaitingUpstream` in `kestrel-syntax`.
    pub fn is_tbd(self) -> bool {
        matches!(self, ProjectKind::Blood)
    }

    /// The workspace-root marker file that identifies this kind, if any.
    ///
    /// Blood has no known manifest yet, so it is never detected from
    /// markers; the variant exists so the API is complete when the
    /// compiler ships.
    pub fn marker(self) -> Option<&'static str> {
        self.markers().first().copied()
    }

    /// Every workspace-root file name that identifies this kind.
    ///
    /// Most kinds have exactly one marker; Gradle has three (the Groovy
    /// and Kotlin build scripts plus the `gradlew` wrapper), any one of
    /// which identifies a Gradle project — `gradlew` alone implies a
    /// build script sits next to it. Blood has none yet.
    pub fn markers(self) -> &'static [&'static str] {
        match self {
            ProjectKind::Swift => &["Package.swift"],
            ProjectKind::Rust => &["Cargo.toml"],
            ProjectKind::CMake => &["CMakeLists.txt"],
            ProjectKind::Make => &["Makefile"],
            ProjectKind::Python => &["pyproject.toml"],
            ProjectKind::TypeScript => &["package.json"],
            ProjectKind::Gradle => &["build.gradle", "build.gradle.kts", "gradlew"],
            ProjectKind::Blood => &[],
        }
    }

    /// The kind identified by a bare file name such as `"Cargo.toml"`.
    ///
    /// Matching is exact and case-sensitive: marker files have canonical
    /// names, and a case-insensitive match would misfire on case-sensitive
    /// filesystems holding unrelated files.
    pub fn from_marker(file_name: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|kind| kind.markers().contains(&file_name))
    }
}

/// Detects project kinds from a set of paths (typically a directory
/// listing of the workspace root).
///
/// Only each path's final component is considered, so nested paths such as
/// `crates/foo/Cargo.toml` also match. The result is deduplicated and in
/// [`ProjectKind::ALL`] order, regardless of input order.
///
/// If both `CMakeLists.txt` and `Makefile` are present, only
/// [`ProjectKind::CMake`] is reported: CMake is the more specific build
/// system for C/C++, and offering both task sets would duplicate
/// build/test entries. (A project that only wants Make can delete its
/// `CMakeLists.txt` or override tasks in `.kestrel/tasks.json`.)
pub fn detect_kinds<'a>(paths: impl IntoIterator<Item = &'a Path>) -> Vec<ProjectKind> {
    let mut found: BTreeSet<ProjectKind> = BTreeSet::new();
    for path in paths {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if let Some(kind) = ProjectKind::from_marker(name) {
            found.insert(kind);
        }
    }
    if found.contains(&ProjectKind::CMake) {
        found.remove(&ProjectKind::Make);
    }
    found.into_iter().collect()
}

/// Detects project kinds from the top level of `root`.
///
/// This is a thin filesystem wrapper over [`detect_kinds`]: it lists one
/// directory level (not recursive) and matches file names. An unreadable
/// or missing directory yields no kinds rather than an error, so callers
/// can use it unconditionally on project open.
pub fn detect_in_dir(root: &Path) -> Vec<ProjectKind> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    detect_kinds(paths.iter().map(PathBuf::as_path))
}

/// Builds one default task. All defaults run in the workspace root
/// (`cwd: None`) with no extra environment, unless the caller adds some.
fn task(label: &str, command: &str, args: &[&str], group: TaskGroup) -> TaskSpec {
    let mut spec = TaskSpec::new(label, command);
    spec.args = args.iter().map(|a| (*a).to_string()).collect();
    spec.group = Some(group);
    spec
}

/// Built-in starting tasks for a project kind.
///
/// Every non-TBD kind gets at least a build and a test task. Run tasks are
/// included where the entry point is conventional (Swift/Rust packages,
/// `./gradlew run`, `make run`, `python3 $FILE`, `npm start`); CMake gets
/// configure + build instead, because the produced binary's name is
/// project-specific. Gradle defaults go through the `gradlew` wrapper
/// (the convention `run_config`'s project plan also uses); projects on a
/// bare system `gradle` override the command in `.kestrel/tasks.json`.
///
/// These are conventions, not guarantees: e.g. `npm run build` assumes a
/// `build` script exists in `package.json`. Users refine them in
/// `.kestrel/tasks.json`.
///
/// # Examples
///
/// ```
/// use kestrel_tasks::defaults::{default_tasks_for, ProjectKind};
///
/// let rust = default_tasks_for(ProjectKind::Rust);
/// assert_eq!(rust.len(), 3);
/// assert_eq!(rust[0].command, "cargo");
/// assert_eq!(rust[0].args, ["build"]);
///
/// // Blood is TBD until its compiler ships.
/// assert!(default_tasks_for(ProjectKind::Blood).is_empty());
/// ```
pub fn default_tasks_for(kind: ProjectKind) -> Vec<TaskSpec> {
    match kind {
        ProjectKind::Swift => vec![
            task("Swift: Build", "swift", &["build"], TaskGroup::Build),
            task("Swift: Run", "swift", &["run"], TaskGroup::Run),
            task("Swift: Test", "swift", &["test"], TaskGroup::Test),
        ],
        ProjectKind::Rust => vec![
            task("Rust: Build", "cargo", &["build"], TaskGroup::Build),
            task("Rust: Run", "cargo", &["run"], TaskGroup::Run),
            task("Rust: Test", "cargo", &["test"], TaskGroup::Test),
        ],
        ProjectKind::CMake => vec![
            task(
                "C/C++: Configure (CMake)",
                "cmake",
                &["-S", ".", "-B", "build"],
                TaskGroup::Build,
            ),
            task(
                "C/C++: Build (CMake)",
                "cmake",
                &["--build", "build"],
                TaskGroup::Build,
            ),
            task(
                "C/C++: Test (CMake)",
                "ctest",
                &["--test-dir", "build"],
                TaskGroup::Test,
            ),
        ],
        ProjectKind::Make => vec![
            task("C/C++: Build (Make)", "make", &[], TaskGroup::Build),
            task("C/C++: Run (Make)", "make", &["run"], TaskGroup::Run),
            task("C/C++: Test (Make)", "make", &["test"], TaskGroup::Test),
        ],
        ProjectKind::Python => {
            let mut run = task("Python: Run", "python3", &["$FILE"], TaskGroup::Run);
            // Stream output unbuffered so print() shows up live in the
            // task terminal while a script runs.
            run.env
                .insert("PYTHONUNBUFFERED".to_string(), "1".to_string());
            vec![
                task(
                    "Python: Build",
                    "python3",
                    &["-m", "compileall", "."],
                    TaskGroup::Build,
                ),
                run,
                task(
                    "Python: Test",
                    "python3",
                    &["-m", "pytest"],
                    TaskGroup::Test,
                ),
            ]
        }
        ProjectKind::TypeScript => vec![
            task(
                "TypeScript: Build",
                "npm",
                &["run", "build"],
                TaskGroup::Build,
            ),
            task("TypeScript: Run", "npm", &["start"], TaskGroup::Run),
            task("TypeScript: Test", "npm", &["test"], TaskGroup::Test),
            task(
                "TypeScript: Typecheck",
                "tsc",
                &["--noEmit"],
                TaskGroup::Build,
            ),
        ],
        ProjectKind::Gradle => vec![
            task(
                "Java: Build (Gradle)",
                "./gradlew",
                &["build"],
                TaskGroup::Build,
            ),
            task("Java: Run (Gradle)", "./gradlew", &["run"], TaskGroup::Run),
            task(
                "Java: Test (Gradle)",
                "./gradlew",
                &["test"],
                TaskGroup::Test,
            ),
        ],
        ProjectKind::Blood => Vec::new(),
    }
}

/// A [`TasksFile`] pre-populated with the defaults for `kinds`.
///
/// Kinds are emitted in [`ProjectKind::ALL`] order and deduplicated, so
/// the result does not depend on the caller's ordering. Suitable for
/// writing a starter `.kestrel/tasks.json` on first project open.
pub fn tasks_file_for(kinds: &[ProjectKind]) -> TasksFile {
    let mut tasks = Vec::new();
    for kind in ProjectKind::ALL {
        if kinds.contains(&kind) {
            tasks.extend(default_tasks_for(kind));
        }
    }
    TasksFile::new(tasks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec::TaskGroup;
    use std::path::PathBuf;

    fn has_group(tasks: &[TaskSpec], group: TaskGroup) -> bool {
        tasks.iter().any(|t| t.group == Some(group))
    }

    #[test]
    fn detects_each_marker() {
        let cases = [
            ("Package.swift", ProjectKind::Swift),
            ("Cargo.toml", ProjectKind::Rust),
            ("CMakeLists.txt", ProjectKind::CMake),
            ("Makefile", ProjectKind::Make),
            ("pyproject.toml", ProjectKind::Python),
            ("package.json", ProjectKind::TypeScript),
            ("build.gradle", ProjectKind::Gradle),
        ];
        for (marker, kind) in cases {
            assert_eq!(ProjectKind::from_marker(marker), Some(kind), "{marker}");
            assert_eq!(kind.marker(), Some(marker), "{marker}");
            assert_eq!(detect_kinds([Path::new(marker)]), vec![kind], "{marker}");
        }
        // Blood has no marker and is never detected.
        assert_eq!(ProjectKind::Blood.marker(), None);
        assert!(ProjectKind::ALL
            .iter()
            .all(|k| k.marker().is_none()
                || detect_kinds([Path::new(k.marker().unwrap())]).contains(k)));
    }

    #[test]
    fn ignores_non_markers_and_matches_nested_paths() {
        assert_eq!(
            detect_kinds([
                Path::new("README.md"),
                Path::new("src/main.rs"),
                Path::new("cargo.toml"), // wrong case: not a marker
            ]),
            Vec::<ProjectKind>::new()
        );
        assert_eq!(
            detect_kinds([Path::new("crates/foo/Cargo.toml")]),
            vec![ProjectKind::Rust]
        );
        assert_eq!(ProjectKind::from_marker(""), None);
        assert_eq!(ProjectKind::from_marker("Cargo.toml.bak"), None);
    }

    #[test]
    fn gradle_markers_kts_and_wrapper_detect_once() {
        // Kotlin DSL build script and the wrapper each identify Gradle
        // on their own (issue #103).
        for marker in ["build.gradle", "build.gradle.kts", "gradlew"] {
            assert_eq!(
                ProjectKind::from_marker(marker),
                Some(ProjectKind::Gradle),
                "{marker}"
            );
            assert_eq!(
                detect_kinds([Path::new(marker)]),
                vec![ProjectKind::Gradle],
                "{marker}"
            );
        }
        // All three markers together still report one Gradle kind.
        assert_eq!(
            detect_kinds([
                Path::new("build.gradle.kts"),
                Path::new("/aoc/gradlew"),
                Path::new("/aoc/settings.gradle.kts"),
                Path::new("sub/build.gradle"),
            ]),
            vec![ProjectKind::Gradle]
        );
        // `marker()` stays the primary (Groovy) build script; matching
        // is exact, so near-misses and wrong case do not detect.
        assert_eq!(ProjectKind::Gradle.marker(), Some("build.gradle"));
        assert_eq!(
            ProjectKind::Gradle.markers(),
            ["build.gradle", "build.gradle.kts", "gradlew"]
        );
        assert_eq!(ProjectKind::from_marker("Build.gradle"), None);
        assert_eq!(ProjectKind::from_marker("gradle"), None);
        assert_eq!(ProjectKind::from_marker("settings.gradle"), None);
    }

    #[test]
    fn gradle_defaults_use_the_wrapper() {
        let tasks = default_tasks_for(ProjectKind::Gradle);
        assert_eq!(tasks.len(), 3);
        for t in &tasks {
            assert_eq!(t.command, "./gradlew", "{}", t.label);
        }
        assert_eq!(
            tasks
                .iter()
                .find(|t| t.group == Some(TaskGroup::Run))
                .unwrap()
                .args,
            ["run"]
        );
        assert!(!ProjectKind::Gradle.is_tbd());
    }

    #[test]
    fn cmake_takes_precedence_over_make() {
        let kinds = detect_kinds([Path::new("Makefile"), Path::new("CMakeLists.txt")]);
        assert_eq!(kinds, vec![ProjectKind::CMake]);
    }

    #[test]
    fn detection_deduplicates_and_orders_canonically() {
        let a = detect_kinds([
            Path::new("package.json"),
            Path::new("Cargo.toml"),
            Path::new("sub/Cargo.toml"),
            Path::new("Package.swift"),
        ]);
        let b = detect_kinds([
            Path::new("Package.swift"),
            Path::new("Cargo.toml"),
            Path::new("package.json"),
        ]);
        assert_eq!(a, b);
        assert_eq!(
            a,
            vec![
                ProjectKind::Swift,
                ProjectKind::Rust,
                ProjectKind::TypeScript
            ]
        );
    }

    #[test]
    fn every_kind_except_blood_has_build_and_test_defaults() {
        for kind in ProjectKind::ALL {
            let tasks = default_tasks_for(kind);
            if kind.is_tbd() {
                assert!(tasks.is_empty(), "{kind:?} is TBD and must have no tasks");
                continue;
            }
            assert!(
                has_group(&tasks, TaskGroup::Build),
                "{kind:?} needs a build task"
            );
            assert!(
                has_group(&tasks, TaskGroup::Test),
                "{kind:?} needs a test task"
            );
            for t in &tasks {
                assert!(
                    !t.command.is_empty(),
                    "{kind:?} task {:?} has no command",
                    t.label
                );
                assert!(
                    t.group.is_some(),
                    "{kind:?} task {:?} is ungrouped",
                    t.label
                );
            }
        }
        assert!(ProjectKind::Blood.is_tbd());
        assert!(!ProjectKind::Rust.is_tbd());
    }

    #[test]
    fn run_defaults_where_conventional() {
        // Run tasks exist where the entry point is conventional; CMake
        // omits one because the binary name is project-specific.
        for kind in [
            ProjectKind::Swift,
            ProjectKind::Rust,
            ProjectKind::Make,
            ProjectKind::Python,
            ProjectKind::TypeScript,
            ProjectKind::Gradle,
        ] {
            assert!(
                has_group(&default_tasks_for(kind), TaskGroup::Run),
                "{kind:?} should have a run task"
            );
        }
        assert!(!has_group(
            &default_tasks_for(ProjectKind::CMake),
            TaskGroup::Run
        ));
    }

    #[test]
    fn python_run_uses_file_var_and_unbuffered_env() {
        let run = default_tasks_for(ProjectKind::Python)
            .into_iter()
            .find(|t| t.group == Some(TaskGroup::Run))
            .unwrap();
        assert_eq!(run.command, "python3");
        assert_eq!(run.args, ["$FILE"]);
        assert_eq!(
            run.env.get("PYTHONUNBUFFERED").map(String::as_str),
            Some("1")
        );
    }

    #[test]
    fn tasks_file_for_concatenates_dedupes_and_orders() {
        let file = tasks_file_for(&[ProjectKind::Rust, ProjectKind::Swift, ProjectKind::Rust]);
        assert_eq!(file.tasks.len(), 6);
        assert_eq!(file.tasks[0].label, "Swift: Build");
        assert_eq!(file.tasks[3].label, "Rust: Build");

        let empty = tasks_file_for(&[]);
        assert!(empty.tasks.is_empty());
        assert!(tasks_file_for(&[ProjectKind::Blood]).tasks.is_empty());
    }

    #[test]
    fn detect_in_dir_reads_top_level_only() {
        let root = std::env::temp_dir().join(format!(
            "kestrel-tasks-detect-test-{}-detect-in-dir",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("nested")).unwrap();
        std::fs::write(root.join("Package.swift"), "").unwrap();
        std::fs::write(root.join("Cargo.toml"), "").unwrap();
        std::fs::write(root.join("build.gradle.kts"), "").unwrap();
        std::fs::write(root.join("gradlew"), "").unwrap();
        std::fs::write(root.join("nested/pyproject.toml"), "").unwrap();

        // Nested markers are the caller's responsibility; only the top
        // level is scanned here. Both Gradle markers deduplicate into
        // one kind, in ALL order.
        assert_eq!(
            detect_in_dir(&root),
            vec![ProjectKind::Swift, ProjectKind::Rust, ProjectKind::Gradle]
        );

        let _ = std::fs::remove_dir_all(&root);
        // Missing/unreadable directories yield no kinds, not an error.
        let missing = PathBuf::from("/nonexistent/kestrel-tasks-detect-test");
        assert_eq!(detect_in_dir(&missing), Vec::<ProjectKind>::new());
    }

    mod prop {
        // Explicit imports (no `super::*` glob): a glob would also pull in
        // this module itself and make `prop::` ambiguous.
        use super::{detect_kinds, ProjectKind};
        use std::collections::BTreeSet;
        use std::path::PathBuf;
        use tear_pbt::prelude::*;

        fn any_path() -> Gen<PathBuf> {
            // Mostly markers and near-misses, so detection actually fires.
            gens::constant_from(vec![
                "Package.swift",
                "Cargo.toml",
                "CMakeLists.txt",
                "Makefile",
                "pyproject.toml",
                "package.json",
                "build.gradle",
                "build.gradle.kts",
                "gradlew",
                "README.md",
                "src/main.rs",
                "cargo.toml",
                "x/Cargo.toml",
                "deep/nested/Makefile",
                "deep/nested/build.gradle.kts",
            ])
            .map(PathBuf::from)
        }

        #[test]
        fn detection_is_order_independent() {
            property(gens::vec(any_path(), 0..16), |_cx, paths: Vec<PathBuf>| {
                let forward = detect_kinds(paths.iter().map(PathBuf::as_path));
                let mut reversed = paths.clone();
                reversed.reverse();
                let backward = detect_kinds(reversed.iter().map(PathBuf::as_path));
                prop_assert_eq!(forward, backward);
            })
            .runs(256)
            .failure_dir("none")
            .check();
        }

        #[test]
        fn detection_has_no_duplicates_and_is_sound() {
            property(gens::vec(any_path(), 0..16), |_cx, paths: Vec<PathBuf>| {
                let kinds = detect_kinds(paths.iter().map(PathBuf::as_path));
                let deduped: BTreeSet<ProjectKind> = kinds.iter().copied().collect();
                prop_assert_eq!(kinds.len(), deduped.len());
                // Soundness: every reported kind's marker was in the input.
                // (Make may be suppressed by CMake, never invented.)
                for kind in &kinds {
                    prop_assert!(
                        kind.markers().iter().any(|marker| paths
                            .iter()
                            .any(|p| p.file_name().and_then(|n| n.to_str()) == Some(*marker))),
                        "kind {kind:?} reported but no marker present"
                    );
                }
                // CMake precedence holds for any input.
                prop_assert!(
                    !(kinds.contains(&ProjectKind::CMake) && kinds.contains(&ProjectKind::Make))
                );
            })
            .runs(256)
            .failure_dir("none")
            .check();
        }
    }
}
