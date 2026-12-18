//! Task specification: the `.kestrel/tasks.json` file format, variable
//! substitution, and expansion of a task against the current editor
//! context.
//!
//! A tasks file looks like:
//!
//! ```json
//! {
//!   "version": 1,
//!   "tasks": [
//!     {
//!       "label": "Python: Run",
//!       "command": "python3",
//!       "args": ["$FILE"],
//!       "group": "run",
//!       "env": { "PYTHONUNBUFFERED": "1" }
//!     }
//!   ]
//! }
//! ```
//!
//! Only `label` and `command` are required; `args`, `cwd`, `env`, and
//! `group` all default sensibly when omitted. A bare top-level JSON array
//! of tasks is also accepted (see [`parse_tasks_file`]).

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fmt;

/// The tasks-file format version written by this build.
pub const TASKS_FILE_VERSION: u32 = 1;

/// Maximum accepted tasks-file size in bytes.
///
/// Tasks files are read from disk — potentially from a freshly cloned,
/// untrusted repository — so parsing is hardened like every other
/// untrusted-input parser in Kestrel (compare `MAX_FRAME` in
/// `kestrel-remote-proto`). One megabyte is orders of magnitude beyond any
/// real tasks file.
pub const MAX_TASKS_FILE_BYTES: usize = 1024 * 1024;

/// Location of the project tasks file, relative to the workspace root.
pub const TASKS_FILE_REL_PATH: &str = ".kestrel/tasks.json";

/// Which kind of lifecycle step a task performs, for grouping in menus
/// (for example "Build" vs "Run" vs "Test" task pickers).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskGroup {
    Build,
    Run,
    Test,
}

/// A single task definition, as written in `.kestrel/tasks.json` or
/// produced by [`crate::defaults`].
///
/// `command` and `args` are expanded against a [`TaskContext`] by
/// [`TaskSpec::expand`] at run time; the spec itself is stored verbatim.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskSpec {
    /// Display name shown in task menus. Kept verbatim on expansion.
    pub label: String,
    /// Program to run. May contain `$FILE`/`$ROOT`/`$LINE` variables.
    pub command: String,
    /// Arguments passed to `command`. Each is variable-expanded.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Working directory for the task. `None` means the workspace root.
    /// May contain variables; relative paths are interpreted by the
    /// executor relative to the workspace root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Extra environment variables for the task process; these override
    /// the inherited environment. Values are variable-expanded; keys are
    /// not (a variable-looking key is almost certainly a mistake).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Lifecycle group, or `None` for an ungrouped utility task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<TaskGroup>,
}

impl TaskSpec {
    /// A task with no arguments, working-directory override, environment,
    /// or group. Set fields afterwards as needed.
    pub fn new(label: impl Into<String>, command: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            command: command.into(),
            args: Vec::new(),
            cwd: None,
            env: BTreeMap::new(),
            group: None,
        }
    }

    /// Expands `$FILE`, `$ROOT`, and `$LINE` (and their `${...}` braced
    /// forms) in `command`, `args`, `cwd`, and `env` values against `ctx`.
    ///
    /// `label` and `env` keys are copied unchanged. Unknown variables are
    /// left verbatim; known variables with no value in `ctx` expand to the
    /// empty string. See [`TaskContext`] and [`substitute`] for the exact
    /// token rules.
    ///
    /// # Examples
    ///
    /// ```
    /// use kestrel_tasks::spec::{TaskContext, TaskSpec};
    ///
    /// let mut spec = TaskSpec::new("Run file", "python3");
    /// spec.args = vec!["$FILE".to_string()];
    ///
    /// let ctx = TaskContext::new("/workspaces/demo").with_file("app/main.py");
    /// let expanded = spec.expand(&ctx);
    /// assert_eq!(expanded.command, "python3");
    /// assert_eq!(expanded.args, ["app/main.py"]);
    /// ```
    pub fn expand(&self, ctx: &TaskContext) -> ExpandedTask {
        let sub = |s: &str| substitute_with(s, &|name| ctx.lookup(name));
        ExpandedTask {
            label: self.label.clone(),
            command: sub(&self.command),
            args: self.args.iter().map(|a| sub(a)).collect(),
            cwd: self.cwd.as_deref().map(sub),
            env: self.env.iter().map(|(k, v)| (k.clone(), sub(v))).collect(),
            group: self.group,
        }
    }
}

/// A [`TaskSpec`] after variable substitution, ready to execute.
///
/// Produced by [`TaskSpec::expand`]. The executor merges `env` over the
/// inherited environment and resolves a `None` `cwd` to the workspace
/// root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpandedTask {
    pub label: String,
    pub command: String,
    pub args: Vec<String>,
    pub cwd: Option<String>,
    pub env: BTreeMap<String, String>,
    pub group: Option<TaskGroup>,
}

/// Values available for `$VAR` substitution when a task runs.
///
/// | Variable | Meaning |
/// |---|---|
/// | `$FILE` | Path of the active editor file, as shown to the user (for example `src/main.rs` relative to the root, or an absolute remote path). Empty when no file is active. |
/// | `$ROOT` | Workspace root path. Empty when unknown. |
/// | `$LINE` | 1-based line number of the caret in the active file. Empty when unknown. |
///
/// Any other `$NAME` is left verbatim, so task definitions can pass
/// literal dollar amounts or environment-style tokens through untouched.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TaskContext<'a> {
    /// Active file path (`$FILE`), if any editor is focused.
    pub file: Option<&'a str>,
    /// Workspace root path (`$ROOT`).
    pub root: &'a str,
    /// 1-based caret line (`$LINE`), if known.
    pub line: Option<u32>,
}

impl<'a> TaskContext<'a> {
    /// A context anchored at `root`, with no active file or line.
    pub fn new(root: &'a str) -> Self {
        Self {
            file: None,
            root,
            line: None,
        }
    }

    /// Sets the active file (`$FILE`).
    pub fn with_file(mut self, file: &'a str) -> Self {
        self.file = Some(file);
        self
    }

    /// Sets the 1-based caret line (`$LINE`).
    pub fn with_line(mut self, line: u32) -> Self {
        self.line = Some(line);
        self
    }

    /// Resolves a variable name. Known names always resolve (to the empty
    /// string when unset); unknown names return `None` so the caller can
    /// leave the token verbatim.
    fn lookup(&self, name: &str) -> Option<String> {
        match name {
            "FILE" => Some(self.file.unwrap_or_default().to_string()),
            "ROOT" => Some(self.root.to_string()),
            "LINE" => Some(self.line.map_or_else(String::new, |l| l.to_string())),
            _ => None,
        }
    }
}

/// The project tasks file (`.kestrel/tasks.json`, see
/// [`TASKS_FILE_REL_PATH`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TasksFile {
    /// Format version. Files without one are read as version 1; unknown
    /// fields are ignored so newer files degrade gracefully.
    #[serde(default = "default_version")]
    pub version: u32,
    /// The task definitions, in menu order.
    pub tasks: Vec<TaskSpec>,
}

fn default_version() -> u32 {
    TASKS_FILE_VERSION
}

impl TasksFile {
    /// A version-1 tasks file wrapping `tasks`.
    pub fn new(tasks: Vec<TaskSpec>) -> Self {
        Self {
            version: TASKS_FILE_VERSION,
            tasks,
        }
    }

    /// Serializes as pretty JSON suitable for writing to
    /// `.kestrel/tasks.json`. Round-trips through [`parse_tasks_file`].
    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).expect("task specs always serialize")
    }
}

/// Errors from [`parse_tasks_file`].
#[derive(Debug)]
pub enum ParseError {
    /// The input exceeded [`MAX_TASKS_FILE_BYTES`].
    TooLarge(usize),
    /// The input was not valid tasks-file JSON.
    Json(serde_json::Error),
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ParseError::TooLarge(n) => {
                write!(f, "tasks file of {n} bytes exceeds limit")
            }
            ParseError::Json(e) => write!(f, "invalid tasks file: {e}"),
        }
    }
}

impl std::error::Error for ParseError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ParseError::TooLarge(_) => None,
            ParseError::Json(e) => Some(e),
        }
    }
}

impl From<serde_json::Error> for ParseError {
    fn from(e: serde_json::Error) -> Self {
        ParseError::Json(e)
    }
}

/// Parses a `.kestrel/tasks.json` document.
///
/// Accepts both the canonical object form (`{"version": 1, "tasks": [...]}`)
/// and a bare top-level array of tasks (`[...]`), which is convenient for
/// hand-written files. Missing optional fields fall back to their
/// defaults; unknown fields are ignored.
///
/// Inputs larger than [`MAX_TASKS_FILE_BYTES`] are rejected without being
/// parsed. This function never panics on arbitrary input; it is fuzzed
/// (see `fuzz/fuzz_targets/parse_tasks_file.rs`) and property-tested.
pub fn parse_tasks_file(json: &str) -> Result<TasksFile, ParseError> {
    if json.len() > MAX_TASKS_FILE_BYTES {
        return Err(ParseError::TooLarge(json.len()));
    }
    if json.trim_start().starts_with('[') {
        let tasks: Vec<TaskSpec> = serde_json::from_str(json)?;
        Ok(TasksFile::new(tasks))
    } else {
        Ok(serde_json::from_str(json)?)
    }
}

/// Replaces `$NAME` and `${NAME}` tokens (uppercase ASCII and `_`) with
/// values from `vars`. Unknown tokens are left as-is.
///
/// This is the general-purpose substitution used for task expansion; see
/// [`TaskSpec::expand`] for the `$FILE`/`$ROOT`/`$LINE` context rules.
///
/// # Examples
///
/// ```
/// use std::collections::HashMap;
///
/// let vars = HashMap::from([("FILE", "src/main.rs")]);
/// assert_eq!(
///     kestrel_tasks::spec::substitute("rustc ${FILE}", &vars),
///     "rustc src/main.rs"
/// );
/// assert_eq!(
///     kestrel_tasks::spec::substitute("echo $NOPE", &vars),
///     "echo $NOPE"
/// );
/// ```
pub fn substitute(template: &str, vars: &HashMap<&str, &str>) -> String {
    substitute_with(template, &|name| vars.get(name).map(|v| (*v).to_string()))
}

/// The shared substitution scanner behind [`substitute`] and
/// [`TaskSpec::expand`].
///
/// Token rules: `$NAME` where `NAME` is a non-empty run of `[A-Z_]`, or
/// `${NAME}` up to the matching `}`. `lookup` returning `Some` replaces
/// the token; `None` (or an empty unbraced name, or an unterminated `${`)
/// leaves the source text untouched. Byte-based scanning is UTF-8 safe
/// because every delimiter is ASCII and slice points only ever fall on
/// ASCII boundaries.
fn substitute_with(template: &str, lookup: &dyn Fn(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(template.len());
    let bytes = template.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] != b'$' {
            let start = i;
            while i < bytes.len() && bytes[i] != b'$' {
                i += 1;
            }
            out.push_str(&template[start..i]);
            continue;
        }
        // bytes[i] == b'$'
        if i + 1 < bytes.len() && bytes[i + 1] == b'{' {
            match template[i + 2..].find('}') {
                Some(rel_end) => {
                    let name = &template[i + 2..i + 2 + rel_end];
                    match lookup(name) {
                        Some(v) => out.push_str(&v),
                        None => {
                            out.push('$');
                            out.push('{');
                            out.push_str(name);
                            out.push('}');
                        }
                    }
                    i += 2 + rel_end + 1;
                }
                None => {
                    out.push('$');
                    i += 1;
                }
            }
        } else {
            let name_start = i + 1;
            let mut end = name_start;
            while end < bytes.len() && (bytes[end].is_ascii_uppercase() || bytes[end] == b'_') {
                end += 1;
            }
            let name = &template[name_start..end];
            match lookup(name) {
                Some(v) if !name.is_empty() => out.push_str(&v),
                _ => {
                    out.push('$');
                    out.push_str(name);
                }
            }
            i = if end == name_start { i + 1 } else { end };
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars() -> HashMap<&'static str, &'static str> {
        HashMap::from([("FILE", "src/main.rs"), ("ROOT", "/w")])
    }

    #[test]
    fn substitutes_known_vars() {
        let v = vars();
        assert_eq!(
            substitute("rustc $FILE -o $ROOT/out", &v),
            "rustc src/main.rs -o /w/out"
        );
        assert_eq!(substitute("echo $NOPE $", &v), "echo $NOPE $");
    }

    #[test]
    fn substitutes_braced_vars() {
        let v = vars();
        assert_eq!(substitute("rustc ${FILE}x", &v), "rustc src/main.rsx");
        assert_eq!(substitute("${ROOT}::${FILE}", &v), "/w::src/main.rs");
        // Unknown, empty, and unterminated braced tokens stay verbatim.
        assert_eq!(substitute("${NOPE}", &v), "${NOPE}");
        assert_eq!(substitute("${} ${FILE", &v), "${} ${FILE");
    }

    #[test]
    fn dollar_edge_cases() {
        let v = vars();
        assert_eq!(substitute("", &v), "");
        assert_eq!(substitute("$", &v), "$");
        assert_eq!(substitute("$$", &v), "$$");
        assert_eq!(substitute("$file", &v), "$file");
        assert_eq!(substitute("$_", &v), "$_");
        // Digits terminate the name, as in the original scanner.
        assert_eq!(substitute("$FILE2", &v), "src/main.rs2");
        // The first '$' has an empty name and stays; the second expands.
        assert_eq!(substitute("$$FILE", &v), "$src/main.rs");
        assert_eq!(substitute("$FILE$ROOT", &v), "src/main.rs/w");
        assert_eq!(substitute("costs $5", &v), "costs $5");
        // Non-ASCII text passes through untouched.
        assert_eq!(substitute("héllo $FILE →", &v), "héllo src/main.rs →");
    }

    #[test]
    fn expand_replaces_all_fields() {
        let mut spec = TaskSpec::new("Run $FILE", "python3");
        spec.args = vec!["$FILE".into(), "--line=$LINE".into(), "${ROOT}/x".into()];
        spec.cwd = Some("$ROOT/sub".into());
        spec.env.insert("WHERE".into(), "$FILE".into());
        spec.env.insert("LITERAL_$FILE".into(), "kept".into());
        spec.group = Some(TaskGroup::Run);

        let ctx = TaskContext::new("/ws").with_file("a.py").with_line(42);
        let e = spec.expand(&ctx);
        // Labels and env keys are copied verbatim by design.
        assert_eq!(e.label, "Run $FILE");
        assert_eq!(e.command, "python3");
        assert_eq!(e.args, ["a.py", "--line=42", "/ws/x"]);
        assert_eq!(e.cwd.as_deref(), Some("/ws/sub"));
        assert_eq!(e.env.get("WHERE").map(String::as_str), Some("a.py"));
        assert_eq!(e.env.get("LITERAL_$FILE").map(String::as_str), Some("kept"));
        assert_eq!(e.group, Some(TaskGroup::Run));
    }

    #[test]
    fn expand_missing_values_and_unknown_vars() {
        let mut spec = TaskSpec::new("T", "echo");
        spec.args = vec![
            "$FILE".into(),
            "$LINE".into(),
            "$HOME".into(),
            "${ROOT}".into(),
        ];
        // No file, no line, empty root: known vars vanish, unknowns stay.
        let e = spec.expand(&TaskContext::default());
        assert_eq!(e.args, ["", "", "$HOME", ""]);
    }

    #[test]
    fn parse_canonical_object_form() {
        let f = parse_tasks_file(
            r#"{
                "version": 1,
                "tasks": [{
                    "label": "Build",
                    "command": "cargo",
                    "args": ["build"],
                    "cwd": "crates/app",
                    "env": { "RUSTFLAGS": "-D warnings" },
                    "group": "build",
                    "unknown_future_field": true
                }]
            }"#,
        )
        .unwrap();
        assert_eq!(f.version, 1);
        assert_eq!(f.tasks.len(), 1);
        let t = &f.tasks[0];
        assert_eq!(t.label, "Build");
        assert_eq!(t.command, "cargo");
        assert_eq!(t.args, ["build"]);
        assert_eq!(t.cwd.as_deref(), Some("crates/app"));
        assert_eq!(
            t.env.get("RUSTFLAGS").map(String::as_str),
            Some("-D warnings")
        );
        assert_eq!(t.group, Some(TaskGroup::Build));
    }

    #[test]
    fn parse_bare_array_and_defaults() {
        // Bare array form, with every optional field omitted.
        let f = parse_tasks_file(r#"[{"label": "Hi", "command": "echo"}]"#).unwrap();
        assert_eq!(f.version, TASKS_FILE_VERSION);
        let t = &f.tasks[0];
        assert!(t.args.is_empty());
        assert_eq!(t.cwd, None);
        assert!(t.env.is_empty());
        assert_eq!(t.group, None);

        // Object form without a version defaults to 1.
        let f = parse_tasks_file(r#"{"tasks": []}"#).unwrap();
        assert_eq!(f.version, 1);
        assert!(f.tasks.is_empty());

        // Leading whitespace before a bare array still counts as an array.
        let f = parse_tasks_file("  \n [{\"label\": \"a\", \"command\": \"b\"}]").unwrap();
        assert_eq!(f.tasks.len(), 1);
    }

    #[test]
    fn parse_rejects_invalid_and_oversized() {
        assert!(matches!(
            parse_tasks_file("not json"),
            Err(ParseError::Json(_))
        ));
        assert!(matches!(
            parse_tasks_file(r#"{"tasks": [{"label": 1}]}"#),
            Err(ParseError::Json(_))
        ));
        assert!(matches!(
            parse_tasks_file(r#"[{"label": "x", "command": "y", "group": "lint"}]"#),
            Err(ParseError::Json(_))
        ));
        let big = "x".repeat(MAX_TASKS_FILE_BYTES + 1);
        assert!(matches!(
            parse_tasks_file(&big),
            Err(ParseError::TooLarge(_))
        ));
        // Exactly at the limit is parsed (and fails as JSON, not size).
        let at_limit = "x".repeat(MAX_TASKS_FILE_BYTES);
        assert!(matches!(
            parse_tasks_file(&at_limit),
            Err(ParseError::Json(_))
        ));
    }

    #[test]
    fn json_round_trip() {
        let mut spec = TaskSpec::new("Test", "cargo");
        spec.args = vec!["test".into()];
        spec.group = Some(TaskGroup::Test);
        spec.env.insert("A".into(), "1".into());
        let file = TasksFile::new(vec![spec]);
        let json = file.to_json();
        assert!(json.contains("\"version\": 1"), "{json}");
        assert!(json.contains("\"group\": \"test\""), "{json}");
        assert_eq!(parse_tasks_file(&json).unwrap(), file);
    }

    mod prop {
        // Explicit imports (no `super::*` glob): a glob would also pull in
        // this module itself and make `prop::` ambiguous.
        use super::{parse_tasks_file, substitute, TaskContext, TaskGroup, TaskSpec, TasksFile};
        use std::collections::HashMap;
        use tear_pbt::prelude::*;

        fn any_string() -> Gen<String> {
            gens::vec(gens::char(), 0..48).map(|cs| cs.into_iter().collect())
        }

        fn var_name() -> Gen<String> {
            const CHARS: &[char] = &[
                'A', 'B', 'C', 'D', 'E', 'F', 'G', 'H', 'I', 'J', 'K', 'L', 'M', 'N', 'O', 'P',
                'Q', 'R', 'S', 'T', 'U', 'V', 'W', 'X', 'Y', 'Z', '_',
            ];
            gens::vec(gens::constant_from(CHARS.iter().copied()), 1..6)
                .map(|cs| cs.into_iter().collect())
        }

        /// Values with no '$', so expansion cannot reintroduce tokens.
        fn dollar_free() -> Gen<String> {
            const CHARS: &[char] = &['a', 'b', 'c', 'x', 'y', 'z', '0', '1', '/', '.', '-', '_'];
            gens::vec(gens::constant_from(CHARS.iter().copied()), 0..12)
                .map(|cs| cs.into_iter().collect())
        }

        fn task_spec() -> Gen<TaskSpec> {
            gens::tuple((
                any_string(),
                any_string(),
                gens::vec(any_string(), 0..3),
                gens::option(any_string()),
                gens::btree_map(var_name(), any_string(), 0..2),
                gens::option(gens::constant_from(vec![
                    TaskGroup::Build,
                    TaskGroup::Run,
                    TaskGroup::Test,
                ])),
            ))
            .map(|(label, command, args, cwd, env, group)| TaskSpec {
                label,
                command,
                args,
                cwd,
                env,
                group,
            })
        }

        /// Templates composed of whole variables and literals, the way
        /// real task definitions are written. (Arbitrary text can
        /// legitimately contain e.g. `$FILEX`, an unknown variable that
        /// stays verbatim, so "no `$FILE` substring" is only an invariant
        /// for well-formed templates.)
        fn well_formed_template() -> Gen<String> {
            gens::vec(
                gens::constant_from(vec![
                    "$FILE", "$ROOT", "$LINE", "${FILE}", "${ROOT}", "${LINE}", "$NOPE", "$", "x",
                    "/", " ", "abc", "}",
                ]),
                0..8,
            )
            .map(|parts| parts.concat())
        }

        #[test]
        fn substitute_never_panics() {
            property(
                gens::tuple((any_string(), gens::hash_map(var_name(), any_string(), 0..4))),
                |_cx, (template, vars): (String, HashMap<String, String>)| {
                    let map: HashMap<&str, &str> =
                        vars.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
                    let _ = substitute(&template, &map);
                },
            )
            .runs(256)
            .failure_dir("none")
            .check();
        }

        #[test]
        fn substitute_is_identity_without_dollar() {
            property(
                gens::vec(gens::char().filter(|c| *c != '$'), 0..48),
                |_cx, template: Vec<char>| {
                    let template: String = template.into_iter().collect();
                    prop_assert_eq!(substitute(&template, &HashMap::new()), template);
                },
            )
            .runs(256)
            .failure_dir("none")
            .check();
        }

        #[test]
        fn expand_eliminates_known_vars() {
            property(
                gens::tuple((
                    well_formed_template(),
                    dollar_free(),
                    dollar_free(),
                    gens::u32_range(u32::MIN..=u32::MAX),
                )),
                |_cx, (template, file, root, line): (String, String, String, u32)| {
                    let ctx = TaskContext {
                        file: Some(&file),
                        root: &root,
                        line: Some(line),
                    };
                    let mut spec = TaskSpec::new("t", "c");
                    spec.args = vec![template];
                    let out = &spec.expand(&ctx).args[0];
                    for token in ["$FILE", "$ROOT", "$LINE", "${FILE}", "${ROOT}", "${LINE}"] {
                        prop_assert!(
                            !out.contains(token),
                            "expanded {out:?} still contains {token}"
                        );
                    }
                },
            )
            .runs(256)
            .failure_dir("none")
            .check();
        }

        #[test]
        fn tasks_file_json_roundtrip() {
            property(gens::vec(task_spec(), 0..6), |_cx, tasks: Vec<TaskSpec>| {
                let file = TasksFile::new(tasks);
                let json = file.to_json();
                prop_assert_eq!(parse_tasks_file(&json).unwrap(), file);
            })
            .runs(256)
            .failure_dir("none")
            .check();
        }

        #[test]
        fn parse_arbitrary_bytes_never_panics() {
            property(gens::bytes_len(0..256), |_cx, data: Vec<u8>| {
                let text = String::from_utf8_lossy(&data);
                let _ = parse_tasks_file(&text);
            })
            .runs(256)
            .failure_dir("none")
            .check();
        }
    }
}
