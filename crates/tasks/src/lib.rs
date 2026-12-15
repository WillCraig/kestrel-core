//! Tasks: run/build task definitions, variable substitution, local or
//! remote execution.
//!
//! Projects define tasks in `.kestrel/tasks.json` (format, parsing, and
//! `$FILE`/`$ROOT`/`$LINE` expansion live in [`spec`]); Kestrel also ships
//! built-in defaults per project kind, detected from workspace marker
//! files (see [`defaults`]). This crate owns the format and expansion
//! only — actually running a task (locally or over `kestrel-remote`) is
//! the executor's job.

pub mod defaults;
pub mod spec;

pub use defaults::{default_tasks_for, detect_in_dir, detect_kinds, tasks_file_for, ProjectKind};
pub use spec::{
    parse_tasks_file, substitute, ExpandedTask, ParseError, TaskContext, TaskGroup, TaskSpec,
    TasksFile, MAX_TASKS_FILE_BYTES, TASKS_FILE_REL_PATH, TASKS_FILE_VERSION,
};
