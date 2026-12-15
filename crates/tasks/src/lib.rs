//! Tasks: run/build task definitions, variable substitution, local or
//! remote execution.
//!
//! Projects define tasks in `.kestrel/tasks.json` (format, parsing, and
//! `$FILE`/`$ROOT`/`$LINE` expansion live in [`spec`]); Kestrel also ships
//! built-in defaults per project kind, detected from workspace marker
//! files (see [`defaults`]). [`run`] executes a task/plan over the
//! remote `Exec` protocol (streaming output into a [`RunCapture`],
//! with cancel and rerun-last), and [`problems`] turns that output
//! into structured diagnostics linked to `file:line:col` locations.

pub mod defaults;
pub mod problems;
pub mod run;
pub mod run_config;
pub mod run_on_save;
pub mod run_session;
pub mod spec;
pub mod test_results;

pub use defaults::{default_tasks_for, detect_in_dir, detect_kinds, tasks_file_for, ProjectKind};
pub use problems::{parse_problems, strip_ansi, MatcherKind, Problem, ProblemParser, Severity};
pub use run::{
    cancel_request, env_entries, exec_request_for_config, exec_request_for_task, resolve_cwd,
    ApplyOutcome, RunSummary, RunnerError, TaskRunner,
};
pub use run_config::{
    compiled_output_path, day_number, day_paths, from_task_spec, input_candidates,
    java_day_template, project_plan, resolve_input, run_plan, single_file_plan, InputMode,
    RunConfig, RunContext, RunPlan, DEFAULT_TIMEOUT_MS,
};
pub use run_on_save::{RunOnSave, RunRequest, SaveAction, DEFAULT_DEBOUNCE_MS};
pub use run_session::{format_elapsed, RunCapture, RunOutcome, DEFAULT_MAX_LINES};
pub use spec::{
    parse_tasks_file, substitute, ExpandedTask, ParseError, TaskContext, TaskGroup, TaskSpec,
    TasksFile, MAX_TASKS_FILE_BYTES, TASKS_FILE_REL_PATH, TASKS_FILE_VERSION,
};
pub use test_results::{
    parse_gradle_console_tests, parse_junit_xml, suites_to_problems, test_results_to_problems,
    JUnitXmlError, TestFailure, TestOutcome, TestResult, TestSuiteResult,
};
