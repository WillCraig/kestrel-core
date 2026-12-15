//! Running tasks end to end over the remote protocol: build the
//! `Exec` request for a [`TaskSpec`](crate::TaskSpec) expansion or a
//! [`RunPlan`](crate::RunPlan), stream the daemon's `Output` frames
//! into a [`RunCapture`] and a [`ProblemParser`], support `Cancel`,
//! sequence a plan's compile step into its run step, and re-issue the
//! last run ("rerun last").
//!
//! This module is the client-side bridge only: it performs no I/O. The
//! shell owns the framed connection to `kestrel-remote`, sends the
//! [`Request::Exec`]/[`Request::Cancel`] values produced here, and
//! feeds every incoming [`Response`] back through
//! [`TaskRunner::apply`]. That keeps the state machine deterministic
//! and unit-testable with recorded frames — the same injected-clock
//! discipline as [`RunCapture`](crate::RunCapture) and
//! [`RunOnSave`](crate::RunOnSave). One run at a time is assumed
//! per runner; concurrent runs need one runner per run (the daemon
//! multiplexes by id, and ids are allocated per runner here, so the
//! shell must keep concurrent runners' id leases disjoint — or,
//! simply, use one runner per pane).
//!
//! # Example
//!
//! ```
//! use kestrel_remote_proto::{Request, Response, Stream};
//! use kestrel_tasks::run::{ApplyOutcome, TaskRunner};
//! use kestrel_tasks::spec::{TaskContext, TaskSpec};
//!
//! let spec = TaskSpec::new("Rust: Build", "cargo");
//! let mut spec = spec;
//! spec.args = vec!["build".to_string()];
//! let expanded = spec.expand(&TaskContext::new("/work/app"));
//!
//! let mut runner = TaskRunner::new();
//! let req = runner.start_task(&expanded, "/work/app", 1_000).unwrap();
//! let id = req.id();
//! assert!(matches!(req, Request::Exec { .. }));
//!
//! assert_eq!(
//!     runner.apply(
//!         &Response::Output {
//!             id,
//!             stream: Stream::Stderr,
//!             data: "error[E0308]: mismatched types\n  --> src/main.rs:4:13\n".into(),
//!         },
//!         1_100,
//!     ),
//!     ApplyOutcome::Consumed
//! );
//! match runner.apply(&Response::Exit { id, code: 101 }, 1_200) {
//!     ApplyOutcome::Finished(summary) => {
//!         assert_eq!(summary.label, "Rust: Build");
//!         assert_eq!(summary.problems.len(), 1);
//!         assert_eq!(summary.problems[0].line, Some(4));
//!     }
//!     other => panic!("expected Finished, got {other:?}"),
//! }
//! ```

use std::collections::BTreeMap;

use kestrel_remote_proto::{EnvEntry, ErrorCode, Request, Response, Stream};

use crate::problems::{Problem, ProblemParser};
use crate::run_config::{RunConfig, RunPlan};
use crate::run_session::{RunCapture, RunOutcome};
use crate::spec::ExpandedTask;

/// Why a run could not be started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunnerError {
    /// The (expanded) command is empty — nothing to execute.
    EmptyCommand,
    /// A run is already in flight; the carried id is the in-flight
    /// exec's request id. Cancel it (or wait for it to finish) before
    /// starting another run on this runner.
    AlreadyRunning(u64),
    /// The step carries a `stdin_file` (puzzle input) but no stdin
    /// contents were supplied to the run. Supply the file's contents
    /// or clear the field; running silently without input would
    /// produce a misleading failure.
    MissingStdin,
    /// A compile step carries a `stdin_file`, which the plan model
    /// reserves for the run step only.
    UnexpectedStdin,
}

impl std::fmt::Display for RunnerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RunnerError::EmptyCommand => write!(f, "task command is empty"),
            RunnerError::AlreadyRunning(id) => {
                write!(f, "a run (id {id}) is already in flight")
            }
            RunnerError::MissingStdin => {
                write!(f, "step needs stdin_file contents but none were supplied")
            }
            RunnerError::UnexpectedStdin => {
                write!(f, "compile step must not carry stdin_file")
            }
        }
    }
}

impl std::error::Error for RunnerError {}

/// Outcome of feeding one daemon frame to [`TaskRunner::apply`].
#[derive(Debug, Clone, PartialEq)]
pub enum ApplyOutcome {
    /// Frame did not belong to the active run (foreign id, a `Cancel`
    /// `Ack`, or no run active).
    Ignored,
    /// Frame consumed (an `Output` chunk for the active run).
    Consumed,
    /// A compile step succeeded; send this `Exec` request to start
    /// the plan's run step.
    Next(Request),
    /// The run (or plan) is complete; `RunSummary` is also retained
    /// for [`TaskRunner::last_summary`].
    Finished(RunSummary),
}

/// A completed run: outcome, matched problems, and totals across
/// every step of a plan (compile + run).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunSummary {
    /// Display label (task label or run-step label).
    pub label: String,
    /// How the final step ended.
    pub outcome: RunOutcome,
    /// All problems matched across all steps, in output order.
    pub problems: Vec<Problem>,
    /// Wall time from first send to final terminal frame (sum of
    /// step durations; the gap between steps is not counted).
    pub elapsed_ms: u64,
    /// Completed output lines across both streams and all steps.
    pub line_count: usize,
}

impl RunSummary {
    /// The final exit code, when the run exited (vs. errored).
    pub fn exit_code(&self) -> Option<i32> {
        match self.outcome {
            RunOutcome::Exited(code) => Some(code),
            RunOutcome::Failed(_, _) => None,
        }
    }

    /// Whether the run succeeded (exit 0).
    pub fn succeeded(&self) -> bool {
        self.exit_code() == Some(0)
    }
}

/// Builds the wire `Exec` request for an expanded task.
///
/// `cwd` resolution: an absent `cwd` stays `None` (daemon root); an
/// absolute `cwd` is used verbatim; a relative `cwd` is joined onto
/// `root` (the workspace root on the daemon host, since expansion
/// happens client-side with remote paths). `env` entries are emitted
/// in sorted key order (BTreeMap order). Tasks carry no stdin or
/// deadline in the v1 file format, so both are `None` — use
/// [`exec_request_for_config`] for steps that need them.
///
/// # Examples
///
/// ```
/// use kestrel_remote_proto::Request;
/// use kestrel_tasks::run::exec_request_for_task;
/// use kestrel_tasks::spec::{TaskContext, TaskSpec};
///
/// let mut spec = TaskSpec::new("Run", "python3");
/// spec.args = vec!["$FILE".into()];
/// spec.cwd = Some("sub".into());
/// let expanded = spec.expand(&TaskContext::new("/work/app").with_file("main.py"));
/// match exec_request_for_task(9, &expanded, "/work/app") {
///     Request::Exec { id, program, cwd, .. } => {
///         assert_eq!(id, 9);
///         assert_eq!(program, "python3");
///         assert_eq!(cwd.as_deref(), Some("/work/app/sub"));
///     }
///     other => panic!("expected Exec, got {other:?}"),
/// }
/// ```
pub fn exec_request_for_task(id: u64, task: &ExpandedTask, root: &str) -> Request {
    Request::Exec {
        id,
        program: task.command.clone(),
        args: task.args.clone(),
        cwd: resolve_cwd(root, task.cwd.as_deref()),
        env: task
            .env
            .iter()
            .map(|(key, value)| EnvEntry {
                key: key.clone(),
                value: value.clone(),
            })
            .collect(),
        stdin: None,
        timeout_ms: None,
    }
}

/// Builds the wire `Exec` request for one [`RunConfig`] step,
/// attaching `stdin` contents (the caller reads `stdin_file` — this
/// crate never touches the filesystem, so the same code works for
/// local and remote `Fs` paths) and the step's deadline.
///
/// # Examples
///
/// ```
/// use kestrel_remote_proto::Request;
/// use kestrel_tasks::run::exec_request_for_config;
/// use kestrel_tasks::run_config::RunContext;
///
/// let ctx = RunContext::new("/w", "/w/day01.py");
/// let plan = kestrel_tasks::run_config::single_file_plan(&ctx, &|_| false).unwrap();
/// match exec_request_for_config(3, &plan.run, Some("1\n2\n")) {
///     Request::Exec { program, stdin, .. } => {
///         assert_eq!(program, "python3");
///         assert_eq!(stdin.as_deref(), Some("1\n2\n"));
///     }
///     other => panic!("expected Exec, got {other:?}"),
/// }
/// ```
pub fn exec_request_for_config(id: u64, cfg: &RunConfig, stdin: Option<&str>) -> Request {
    Request::Exec {
        id,
        program: cfg.program.clone(),
        args: cfg.args.clone(),
        cwd: cfg.cwd.as_ref().map(|p| p.to_string_lossy().into_owned()),
        env: cfg
            .env
            .iter()
            .map(|(key, value)| EnvEntry {
                key: key.clone(),
                value: value.clone(),
            })
            .collect(),
        stdin: stdin.map(str::to_string),
        timeout_ms: cfg.timeout_ms,
    }
}

/// Builds a wire `Cancel` request: `id` correlates the daemon's
/// `Ack`; `target` is the exec to abort. The target stream ends with
/// `Error { code: cancelled }` (unless it already finished).
pub fn cancel_request(id: u64, target: u64) -> Request {
    Request::Cancel { id, target }
}

/// Resolves a possibly-relative working directory against the
/// workspace `root`. Absolute paths and an empty root pass through;
/// a relative path with no root stays relative (the daemon resolves
/// it against its own project root).
pub fn resolve_cwd(root: &str, cwd: Option<&str>) -> Option<String> {
    let cwd = cwd?;
    if cwd.starts_with('/') || root.is_empty() {
        return Some(cwd.to_string());
    }
    if cwd.is_empty() {
        return Some(root.to_string());
    }
    Some(format!("{}/{cwd}", root.trim_end_matches('/')))
}

/// The last started run, retained verbatim for `rerun_last`. Stdin
/// contents are kept in memory (puzzle inputs are small; the cap is
/// the caller's responsibility).
#[derive(Clone)]
enum LastRun {
    Task(ExpandedTask, String),
    Config(RunConfig, Option<String>),
    Plan(RunPlan, Option<String>),
}

/// Per-stream problem parsers with problems merged in completion
/// order (issue #465). Diagnostics never span streams, and the
/// daemon forwards stdout/stderr independently, so feeding both
/// into one parser in frame-arrival order let one stream's lines
/// land mid-diagnostic on the other stream and mangle the match
/// (frame interleave is scheduler-dependent, so the mangling was
/// nondeterministic).
struct ParserSet {
    stdout: ProblemParser,
    stderr: ProblemParser,
    problems: Vec<Problem>,
}

impl ParserSet {
    fn new(program: &str) -> Self {
        Self {
            stdout: ProblemParser::for_program(program),
            stderr: ProblemParser::for_program(program),
            problems: Vec::new(),
        }
    }

    fn feed(&mut self, stream: Stream, data: &str) {
        let done = match stream {
            Stream::Stdout => self.stdout.feed(data),
            Stream::Stderr => self.stderr.feed(data),
        };
        self.problems.extend(done);
    }

    fn finish(&mut self) {
        let mut out_done = self.stdout.finish();
        let mut err_done = self.stderr.finish();
        self.problems.append(&mut out_done);
        self.problems.append(&mut err_done);
    }

    fn problems(&self) -> &[Problem] {
        &self.problems
    }
}

/// How a step starts: fresh parsers, or the compile step's parsers
/// carried into the run step of a plan (problems accumulate across
/// steps), plus the totals of already-finished steps.
#[derive(Default)]
struct StepStart {
    existing_parsers: Option<ParserSet>,
    plan_run: Option<RunConfig>,
    prior_elapsed_ms: u64,
    prior_lines: usize,
}

/// State of the in-flight exec (one step of a plan).
struct Active {
    id: u64,
    /// Overall label for the final summary.
    label: String,
    capture: RunCapture,
    parsers: ParserSet,
    /// Run step to start when a compile step succeeds.
    plan_run: Option<RunConfig>,
    /// Elapsed/line totals from finished earlier steps of the plan.
    prior_elapsed_ms: u64,
    prior_lines: usize,
}

/// Drives one run at a time from `Exec` request to finished summary.
/// See the module docs for the shell-side loop.
pub struct TaskRunner {
    next_id: u64,
    active: Option<Active>,
    last: Option<LastRun>,
    last_summary: Option<RunSummary>,
}

impl Default for TaskRunner {
    fn default() -> Self {
        Self::new()
    }
}

impl TaskRunner {
    /// A runner allocating request ids from 1 upward.
    pub fn new() -> Self {
        Self {
            next_id: 1,
            active: None,
            last: None,
            last_summary: None,
        }
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        if self.next_id == 0 {
            self.next_id = 1;
        }
        id
    }

    fn ensure_idle(&self) -> Result<(), RunnerError> {
        match &self.active {
            Some(active) => Err(RunnerError::AlreadyRunning(active.id)),
            None => Ok(()),
        }
    }

    /// Whether a run is currently in flight on this runner.
    pub fn is_running(&self) -> bool {
        self.active.is_some()
    }

    /// The in-flight exec's request id, if any.
    pub fn active_id(&self) -> Option<u64> {
        self.active.as_ref().map(|a| a.id)
    }

    /// The in-flight run's output capture (streamed lines, timing).
    pub fn capture(&self) -> Option<&RunCapture> {
        self.active.as_ref().map(|a| &a.capture)
    }

    /// Problems matched so far in the active run, or those of the
    /// last finished run once it completes.
    pub fn problems(&self) -> &[Problem] {
        static EMPTY: &[Problem] = &[];
        match (&self.active, &self.last_summary) {
            (Some(active), _) => active.parsers.problems(),
            (None, Some(summary)) => &summary.problems,
            (None, None) => EMPTY,
        }
    }

    /// The most recently finished run's summary, if any.
    pub fn last_summary(&self) -> Option<&RunSummary> {
        self.last_summary.as_ref()
    }

    fn begin(&mut self, id: u64, label: String, program: &str, now_ms: u64, step: StepStart) {
        self.active = Some(Active {
            id,
            label,
            capture: RunCapture::new(id, now_ms, 0),
            parsers: step
                .existing_parsers
                .unwrap_or_else(|| ParserSet::new(program)),
            plan_run: step.plan_run,
            prior_elapsed_ms: step.prior_elapsed_ms,
            prior_lines: step.prior_lines,
        });
        self.last_summary = None;
    }

    /// Starts an expanded task. `root` is the workspace root on the
    /// daemon host, used to resolve a relative `cwd`.
    pub fn start_task(
        &mut self,
        task: &ExpandedTask,
        root: &str,
        now_ms: u64,
    ) -> Result<Request, RunnerError> {
        self.ensure_idle()?;
        if task.command.trim().is_empty() {
            return Err(RunnerError::EmptyCommand);
        }
        let id = self.alloc_id();
        let req = exec_request_for_task(id, task, root);
        self.last = Some(LastRun::Task(task.clone(), root.to_string()));
        self.begin(
            id,
            task.label.clone(),
            &task.command,
            now_ms,
            StepStart::default(),
        );
        Ok(req)
    }

    /// Starts one config step, attaching `stdin` contents to its
    /// `Exec` whenever supplied (a step carrying a `stdin_file`
    /// requires them; see [`start_plan`](Self::start_plan)).
    pub fn start_config(
        &mut self,
        cfg: &RunConfig,
        stdin: Option<&str>,
        now_ms: u64,
    ) -> Result<Request, RunnerError> {
        self.ensure_idle()?;
        if cfg.program.trim().is_empty() {
            return Err(RunnerError::EmptyCommand);
        }
        if cfg.stdin_file.is_some() && stdin.is_none() {
            return Err(RunnerError::MissingStdin);
        }
        let id = self.alloc_id();
        let req = exec_request_for_config(id, cfg, stdin);
        self.last = Some(LastRun::Config(cfg.clone(), stdin.map(str::to_string)));
        self.begin(
            id,
            cfg.label.clone(),
            &cfg.program,
            now_ms,
            StepStart::default(),
        );
        Ok(req)
    }

    /// Starts a plan: the compile step when present (the run step is
    /// issued from [`apply`](Self::apply) on compile success), else
    /// the run step directly. `stdin` is attached to the run step's
    /// `Exec` (and replayed by [`rerun_last`](Self::rerun_last))
    /// whenever supplied, whether or not the run step names a
    /// `stdin_file` — that field only records where the caller
    /// should read the contents from. Supplying no `stdin` for a
    /// step that names one is [`RunnerError::MissingStdin`]; a
    /// compile step carrying `stdin_file` is
    /// [`RunnerError::UnexpectedStdin`] (issue #720).
    pub fn start_plan(
        &mut self,
        plan: &RunPlan,
        stdin: Option<&str>,
        now_ms: u64,
    ) -> Result<Request, RunnerError> {
        self.ensure_idle()?;
        if plan.compile.is_some() && plan.compile.as_ref().unwrap().stdin_file.is_some() {
            return Err(RunnerError::UnexpectedStdin);
        }
        if plan.run.stdin_file.is_some() && stdin.is_none() {
            return Err(RunnerError::MissingStdin);
        }
        let first = plan.compile.as_ref().unwrap_or(&plan.run);
        if first.program.trim().is_empty() {
            return Err(RunnerError::EmptyCommand);
        }
        let id = self.alloc_id();
        let (req, plan_run, program) = match &plan.compile {
            Some(compile) => (
                exec_request_for_config(id, compile, None),
                Some(plan.run.clone()),
                compile.program.clone(),
            ),
            None => (
                exec_request_for_config(id, &plan.run, stdin),
                None,
                plan.run.program.clone(),
            ),
        };
        self.last = Some(LastRun::Plan(plan.clone(), stdin.map(str::to_string)));
        self.begin(
            id,
            plan.run.label.clone(),
            &program,
            now_ms,
            StepStart {
                plan_run,
                ..StepStart::default()
            },
        );
        Ok(req)
    }

    /// Asks the daemon to abort the active run. Returns the `Cancel`
    /// request to send (`None` when idle); the run's own stream then
    /// ends with `Error { code: cancelled }`, which
    /// [`apply`](Self::apply) reports as [`ApplyOutcome::Finished`].
    pub fn cancel(&mut self) -> Option<Request> {
        let target = self.active.as_ref()?.id;
        let id = self.alloc_id();
        Some(cancel_request(id, target))
    }

    /// Finishes the in-flight run because the connection to the
    /// daemon is gone (socket drop, iPad sleep, daemon death): no
    /// terminal frame for the active exec will ever arrive, so
    /// without this the runner stays `is_running` forever and every
    /// later start/rerun fails `AlreadyRunning`. The run ends as
    /// [`RunOutcome::Failed`] with [`ErrorCode::Io`]: problems matched
    /// so far and elapsed/line totals are preserved exactly as a
    /// daemon `Error` frame would leave them, and the summary is
    /// retained for [`last_summary`](Self::last_summary) /
    /// [`rerun_last`](Self::rerun_last). An empty `message` becomes
    /// a clear default naming the drop. Returns `None` when idle —
    /// there is nothing to finish and no state changes.
    pub fn connection_lost(
        &mut self,
        now_ms: u64,
        message: impl Into<String>,
    ) -> Option<RunSummary> {
        let mut active = self.active.take()?;
        let message = message.into();
        let message = if message.trim().is_empty() {
            "connection to the remote daemon was lost while the run was in flight".to_string()
        } else {
            message
        };
        active.parsers.finish();
        active.capture.on_error(ErrorCode::Io, message, now_ms);
        let outcome = match active.capture.outcome().cloned() {
            Some(outcome) => outcome,
            None => RunOutcome::Failed(
                ErrorCode::Io,
                "connection lost while the run was in flight".to_string(),
            ),
        };
        match self.finish(active, outcome, now_ms) {
            ApplyOutcome::Finished(summary) => Some(summary),
            // `finish` always reports Finished; keep this total
            // instead of panicking on a state-machine invariant.
            _ => self.last_summary.clone(),
        }
    }

    /// Re-issues the last started task/plan/config (plan reruns start
    /// again from the compile step) with a fresh request id.
    /// `Ok(None)` when nothing has run yet; `Err(AlreadyRunning)` —
    /// via [`RunnerError`] — while a run is in flight.
    pub fn rerun_last(&mut self, now_ms: u64) -> Result<Option<Request>, RunnerError> {
        self.ensure_idle()?;
        let Some(last) = self.last.clone() else {
            return Ok(None);
        };
        let req = match &last {
            LastRun::Task(task, root) => self.start_task(task, root, now_ms)?,
            LastRun::Config(cfg, stdin) => self.start_config(cfg, stdin.as_deref(), now_ms)?,
            LastRun::Plan(plan, stdin) => self.start_plan(plan, stdin.as_deref(), now_ms)?,
        };
        Ok(Some(req))
    }

    /// Feeds one daemon frame. See [`ApplyOutcome`] for the result
    /// taxonomy; on [`ApplyOutcome::Next`] the caller sends the
    /// returned `Exec` request (the plan's run step).
    pub fn apply(&mut self, resp: &Response, now_ms: u64) -> ApplyOutcome {
        let Some(active) = self.active.as_mut() else {
            return ApplyOutcome::Ignored;
        };
        if resp.id() != active.id {
            return ApplyOutcome::Ignored;
        }
        match resp {
            Response::Output { stream, data, .. } => {
                active.parsers.feed(*stream, data);
                active.capture.apply(resp, now_ms);
                ApplyOutcome::Consumed
            }
            Response::Exit { .. } | Response::Error { .. } => {
                let mut active = self.active.take().unwrap();
                active.parsers.finish();
                active.capture.apply(resp, now_ms);
                let outcome = match active.capture.outcome().cloned() {
                    Some(o) => o,
                    // Unreachable in practice (capture.apply just
                    // consumed this terminal frame for this id), but a
                    // runner must never panic on a daemon frame.
                    None => {
                        return self.finish(
                            active,
                            RunOutcome::Failed(
                                kestrel_remote_proto::ErrorCode::Internal,
                                "terminal frame without outcome".into(),
                            ),
                            now_ms,
                        );
                    }
                };
                match outcome {
                    RunOutcome::Exited(0) => {
                        if let Some(run_cfg) = active.plan_run.take() {
                            let elapsed =
                                active.capture.elapsed_ms(now_ms) + active.prior_elapsed_ms;
                            let lines = active.capture.line_count() + active.prior_lines;
                            let id = self.alloc_id();
                            // The last-remembered run already holds
                            // the plan + stdin; only the step changes.
                            let label = active.label.clone();
                            self.begin(
                                id,
                                label,
                                &run_cfg.program,
                                now_ms,
                                StepStart {
                                    existing_parsers: Some(active.parsers),
                                    prior_elapsed_ms: elapsed,
                                    prior_lines: lines,
                                    ..StepStart::default()
                                },
                            );
                            let stdin = match &self.last {
                                Some(LastRun::Plan(_, stdin)) => stdin.clone(),
                                _ => None,
                            };
                            ApplyOutcome::Next(exec_request_for_config(
                                id,
                                &run_cfg,
                                stdin.as_deref(),
                            ))
                        } else {
                            self.finish(active, RunOutcome::Exited(0), now_ms)
                        }
                    }
                    other => self.finish(active, other, now_ms),
                }
            }
            _ => ApplyOutcome::Ignored,
        }
    }

    fn finish(&mut self, active: Active, outcome: RunOutcome, now_ms: u64) -> ApplyOutcome {
        let summary = RunSummary {
            label: active.label.clone(),
            outcome,
            problems: active.parsers.problems().to_vec(),
            elapsed_ms: active.capture.elapsed_ms(now_ms) + active.prior_elapsed_ms,
            line_count: active.capture.line_count() + active.prior_lines,
        };
        self.last_summary = Some(summary.clone());
        ApplyOutcome::Finished(summary)
    }
}

/// Convenience: the env map of a task as wire entries, sorted by key
/// (the order [`exec_request_for_task`] emits). Exposed for shells
/// that build `Exec` requests by hand.
pub fn env_entries(env: &BTreeMap<String, String>) -> Vec<EnvEntry> {
    env.iter()
        .map(|(key, value)| EnvEntry {
            key: key.clone(),
            value: value.clone(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::problems::Severity;
    use crate::run_config::{InputMode, RunContext};
    use crate::spec::{TaskContext, TaskGroup, TaskSpec};
    use kestrel_remote_proto::{ErrorCode, Stream};

    fn out(id: u64, stream: Stream, data: &str) -> Response {
        Response::Output {
            id,
            stream,
            data: data.to_string(),
        }
    }

    #[test]
    fn exec_request_for_task_resolves_cwd_and_env() {
        let mut spec = TaskSpec::new("Build it", "cargo");
        spec.args = vec!["build".into()];
        spec.cwd = Some("crates/app".into());
        spec.env.insert("ZED".into(), "last".into());
        spec.env.insert("ALPHA".into(), "first".into());
        spec.group = Some(TaskGroup::Build);
        let expanded = spec.expand(&TaskContext::new("/work/app"));
        match exec_request_for_task(5, &expanded, "/work/app") {
            Request::Exec {
                id,
                program,
                args,
                cwd,
                env,
                stdin,
                timeout_ms,
            } => {
                assert_eq!(id, 5);
                assert_eq!(program, "cargo");
                assert_eq!(args, ["build"]);
                assert_eq!(cwd.as_deref(), Some("/work/app/crates/app"));
                // BTreeMap order: sorted by key.
                assert_eq!(env[0].key, "ALPHA");
                assert_eq!(env[1].key, "ZED");
                assert_eq!(stdin, None);
                assert_eq!(timeout_ms, None);
            }
            other => panic!("expected Exec, got {other:?}"),
        }
        // Absolute cwd and empty root pass through unchanged.
        assert_eq!(
            resolve_cwd("/w", Some("/abs/path")).as_deref(),
            Some("/abs/path")
        );
        assert_eq!(resolve_cwd("", Some("rel")).as_deref(), Some("rel"));
        assert_eq!(resolve_cwd("/w", None), None);
    }

    #[test]
    fn full_task_lifecycle_with_problems() {
        let expanded = TaskSpec::new("Rust: Build", "cargo").expand(&TaskContext::new("/work/app"));
        let mut runner = TaskRunner::new();
        let req = runner.start_task(&expanded, "/work/app", 1_000).unwrap();
        let id = req.id();
        assert!(runner.is_running());
        assert_eq!(runner.active_id(), Some(id));

        // Streamed in awkward chunks (split mid-line, mid-diagnostic).
        for (chunk, now) in [
            ("error[E0308]: mismatched types\n  --> src/ma", 1_050),
            ("in.rs:4:13\n   |\n 4 |     let x: i32 = \"hi\";\n", 1_100),
        ] {
            assert_eq!(
                runner.apply(&out(id, Stream::Stderr, chunk), now),
                ApplyOutcome::Consumed
            );
        }
        assert_eq!(runner.problems().len(), 1);
        assert_eq!(runner.problems()[0].line, Some(4));

        match runner.apply(&Response::Exit { id, code: 101 }, 1_400) {
            ApplyOutcome::Finished(summary) => {
                assert_eq!(summary.label, "Rust: Build");
                assert_eq!(summary.exit_code(), Some(101));
                assert!(!summary.succeeded());
                assert_eq!(summary.problems.len(), 1);
                assert_eq!(summary.problems[0].severity, Severity::Error);
                assert_eq!(summary.elapsed_ms, 400);
            }
            other => panic!("expected Finished, got {other:?}"),
        }
        assert!(!runner.is_running());
        // Late frames for the finished id are ignored, problems stay.
        assert_eq!(
            runner.apply(&out(id, Stream::Stdout, "late\n"), 2_000),
            ApplyOutcome::Ignored
        );
        assert_eq!(runner.problems().len(), 1);
        assert_eq!(runner.last_summary().unwrap().exit_code(), Some(101));
    }

    /// Issue #465: the daemon forwards stdout/stderr independently,
    /// so frames interleave in arrival order. Diagnostics never span
    /// streams — chrome lines from the other stream landing between
    /// a javac error line and its snippet must not mangle the match
    /// (the pre-fix single parser produced one location-less problem
    /// swallowing the whole output).
    #[test]
    fn interleaved_streams_do_not_mangle_diagnostics() {
        let expanded = TaskSpec::new("Java: Run", "./gradlew").expand(&TaskContext::new("/aoc"));
        let mut runner = TaskRunner::new();
        let req = runner.start_task(&expanded, "/aoc", 1_000).unwrap();
        let id = req.id();

        let frames = [
            (Stream::Stdout, "> Task :compileJava FAILED\n"),
            // Gradle chrome on stdout first (its own reader thread
            // wins the race): the single-parser pending-block state
            // then swallows the stderr diagnostic that follows.
            (
                Stream::Stdout,
                "* What went wrong:\nExecution failed for task ':compileJava'.\n> Compilation failed; see the compiler error output for details.\n",
            ),
            (
                Stream::Stderr,
                "/aoc/src/main/java/Day15.java:21: error: ';' expected\n        return totl\n                   ^\n1 error\n",
            ),
            (Stream::Stdout, "BUILD FAILED in 1s\n"),
        ];
        let mut now = 1_000;
        for (stream, chunk) in frames {
            now += 50;
            assert_eq!(
                runner.apply(&out(id, stream, chunk), now),
                ApplyOutcome::Consumed
            );
        }
        match runner.apply(&Response::Exit { id, code: 1 }, now + 50) {
            ApplyOutcome::Finished(summary) => {
                let located: Vec<&Problem> = summary
                    .problems
                    .iter()
                    .filter(|p| p.file.is_some())
                    .collect();
                assert_eq!(located.len(), 1, "problems: {:?}", summary.problems);
                assert!(located[0]
                    .file
                    .as_deref()
                    .unwrap()
                    .ends_with("src/main/java/Day15.java"));
                assert_eq!(located[0].line, Some(21));
                assert!(located[0].message.contains("';' expected"));
            }
            other => panic!("expected Finished, got {other:?}"),
        }
    }

    #[test]
    fn foreign_frames_and_idle_apply_are_ignored() {
        let mut runner = TaskRunner::new();
        assert_eq!(
            runner.apply(&Response::Exit { id: 1, code: 0 }, 0),
            ApplyOutcome::Ignored
        );
        let expanded = TaskSpec::new("Echo", "echo").expand(&TaskContext::new("/w"));
        let req = runner.start_task(&expanded, "/w", 0).unwrap();
        assert_eq!(
            runner.apply(
                &Response::Exit {
                    id: req.id() + 99,
                    code: 0
                },
                10
            ),
            ApplyOutcome::Ignored
        );
        assert!(
            runner.is_running(),
            "foreign terminal must not finish the run"
        );
        // A Cancel Ack (its own id) is likewise ignored.
        assert_eq!(
            runner.apply(&Response::Ack { id: 555 }, 10),
            ApplyOutcome::Ignored
        );
    }

    #[test]
    fn plan_compile_success_sequences_into_run() {
        let ctx = RunContext::new("/w", "/w/day01.rs");
        let plan = crate::run_config::single_file_plan(&ctx, &|_| false).unwrap();
        let mut runner = TaskRunner::new();
        let req = runner.start_plan(&plan, None, 0).unwrap();
        let compile_id = req.id();
        match &req {
            Request::Exec { program, .. } => assert_eq!(program, "rustc"),
            other => panic!("expected compile Exec, got {other:?}"),
        }
        assert_eq!(
            runner.apply(&out(compile_id, Stream::Stdout, "compiled\n"), 100),
            ApplyOutcome::Consumed
        );
        let next = runner.apply(
            &Response::Exit {
                id: compile_id,
                code: 0,
            },
            200,
        );
        let run_id = match next {
            ApplyOutcome::Next(req) => {
                assert!(
                    matches!(&req, Request::Exec { program, .. } if program.contains("day01.rs.kestrel-run"))
                );
                req.id()
            }
            other => panic!("expected Next, got {other:?}"),
        };
        assert_ne!(run_id, compile_id);
        assert!(runner.is_running());
        assert_eq!(
            runner.apply(&out(run_id, Stream::Stdout, "answer 42\n"), 300),
            ApplyOutcome::Consumed
        );
        match runner.apply(
            &Response::Exit {
                id: run_id,
                code: 0,
            },
            450,
        ) {
            ApplyOutcome::Finished(summary) => {
                assert!(summary.succeeded());
                assert_eq!(summary.line_count, 2, "compile + run lines accumulate");
                assert_eq!(summary.elapsed_ms, 450, "step durations accumulate");
            }
            other => panic!("expected Finished, got {other:?}"),
        }
    }

    #[test]
    fn plan_compile_failure_never_starts_run() {
        let ctx = RunContext::new("/w", "/w/day01.rs");
        let plan = crate::run_config::single_file_plan(&ctx, &|_| false).unwrap();
        let mut runner = TaskRunner::new();
        let req = runner.start_plan(&plan, None, 0).unwrap();
        let id = req.id();
        runner.apply(
            &out(
                id,
                Stream::Stderr,
                "error[E0308]: x\n  --> /w/day01.rs:1:5\n",
            ),
            50,
        );
        match runner.apply(&Response::Exit { id, code: 1 }, 100) {
            ApplyOutcome::Finished(summary) => {
                assert_eq!(summary.exit_code(), Some(1));
                assert_eq!(summary.problems.len(), 1);
                assert_eq!(summary.problems[0].file.as_deref(), Some("/w/day01.rs"));
            }
            other => panic!("expected Finished (no Next), got {other:?}"),
        }
        assert!(!runner.is_running());
    }

    #[test]
    fn spawn_failure_error_finishes_run() {
        let expanded = TaskSpec::new("Nope", "/definitely/missing").expand(&TaskContext::new("/w"));
        let mut runner = TaskRunner::new();
        let id = runner.start_task(&expanded, "/w", 0).unwrap().id();
        match runner.apply(
            &Response::Error {
                id,
                code: ErrorCode::Io,
                message: "failed to start".into(),
            },
            10,
        ) {
            ApplyOutcome::Finished(summary) => {
                assert_eq!(summary.exit_code(), None);
                assert!(matches!(
                    summary.outcome,
                    RunOutcome::Failed(ErrorCode::Io, _)
                ));
            }
            other => panic!("expected Finished, got {other:?}"),
        }
    }

    #[test]
    fn cancel_targets_active_run_and_finishes_on_cancelled() {
        let expanded = TaskSpec::new("Sleep", "sleep").expand(&TaskContext::new("/w"));
        let mut runner = TaskRunner::new();
        assert_eq!(runner.cancel(), None, "idle cancel is None");
        let id = runner.start_task(&expanded, "/w", 0).unwrap().id();
        match runner.cancel() {
            Some(Request::Cancel { id: ack_id, target }) => {
                assert_eq!(target, id);
                assert_ne!(ack_id, id);
            }
            other => panic!("expected Cancel, got {other:?}"),
        }
        assert!(
            runner.is_running(),
            "still running until the daemon ends it"
        );
        match runner.apply(
            &Response::Error {
                id,
                code: ErrorCode::Cancelled,
                message: "cancelled by client".into(),
            },
            500,
        ) {
            ApplyOutcome::Finished(summary) => {
                assert!(matches!(
                    summary.outcome,
                    RunOutcome::Failed(ErrorCode::Cancelled, _)
                ));
            }
            other => panic!("expected Finished, got {other:?}"),
        }
    }

    #[test]
    fn connection_lost_finishes_run_and_unblocks_rerun() {
        // Socket drop / iPad sleep mid-run: no terminal frame will
        // ever arrive, so the runner must finish the run itself
        // instead of wedging on AlreadyRunning forever (#401).
        let expanded = TaskSpec::new("Rust: Build", "cargo").expand(&TaskContext::new("/work/app"));
        let mut runner = TaskRunner::new();
        // Idle: nothing to finish, no state change.
        assert_eq!(runner.connection_lost(100, "gone"), None);

        let id = runner
            .start_task(&expanded, "/work/app", 1_000)
            .unwrap()
            .id();
        runner.apply(
            &out(
                id,
                Stream::Stderr,
                "error[E0308]: x\n  --> src/main.rs:4:13\n",
            ),
            1_100,
        );
        let summary = runner
            .connection_lost(2_500, "socket closed after iPad sleep")
            .expect("active run finishes");
        assert_eq!(summary.label, "Rust: Build");
        assert_eq!(
            summary.outcome,
            RunOutcome::Failed(ErrorCode::Io, "socket closed after iPad sleep".to_string())
        );
        assert_eq!(summary.exit_code(), None);
        assert!(!summary.succeeded());
        assert_eq!(summary.elapsed_ms, 1_500);
        assert_eq!(
            summary.problems.len(),
            1,
            "matched problems survive the drop"
        );
        assert!(!runner.is_running());
        assert_eq!(runner.last_summary(), Some(&summary));
        // A second call is an idle no-op and keeps the summary.
        assert_eq!(runner.connection_lost(3_000, "again"), None);
        assert_eq!(runner.last_summary(), Some(&summary));
        // Late frames for the dead run are ignored, and rerun works.
        assert_eq!(
            runner.apply(&Response::Exit { id, code: 0 }, 3_100),
            ApplyOutcome::Ignored
        );
        match runner.rerun_last(4_000) {
            Ok(Some(Request::Exec { id: new_id, .. })) => assert_ne!(new_id, id),
            other => panic!("expected rerun after connection loss, got {other:?}"),
        }
    }

    #[test]
    fn connection_lost_with_empty_message_uses_clear_default() {
        let expanded = TaskSpec::new("Echo", "echo").expand(&TaskContext::new("/w"));
        let mut runner = TaskRunner::new();
        runner.start_task(&expanded, "/w", 0).unwrap();
        let summary = runner.connection_lost(10, "  ").unwrap();
        match summary.outcome {
            RunOutcome::Failed(code, message) => {
                assert_eq!(code, ErrorCode::Io);
                assert!(
                    message.contains("connection") && message.contains("lost"),
                    "default message must name the drop: {message:?}"
                );
            }
            other => panic!("expected Failed(Io), got {other:?}"),
        }
    }

    #[test]
    fn rerun_last_reissues_with_fresh_id() {
        let mut runner = TaskRunner::new();
        assert_eq!(runner.rerun_last(0), Ok(None), "nothing run yet");
        let expanded = TaskSpec::new("Echo", "echo").expand(&TaskContext::new("/w"));
        let first = runner.start_task(&expanded, "/w", 0).unwrap();
        // While running, rerun and re-start are both refused.
        assert_eq!(
            runner.rerun_last(10),
            Err(RunnerError::AlreadyRunning(first.id()))
        );
        assert_eq!(
            runner.start_task(&expanded, "/w", 10),
            Err(RunnerError::AlreadyRunning(first.id()))
        );
        runner.apply(
            &Response::Exit {
                id: first.id(),
                code: 0,
            },
            20,
        );
        match runner.rerun_last(100) {
            Ok(Some(Request::Exec { id, program, .. })) => {
                assert_ne!(id, first.id());
                assert_eq!(program, "echo");
            }
            other => panic!("expected rerun Exec, got {other:?}"),
        }
    }

    #[test]
    fn rerun_last_for_plan_replays_stdin() {
        let exists = |p: &std::path::Path| p == std::path::Path::new("/w/inputs/day01.txt");
        let ctx = RunContext {
            input_mode: InputMode::Stdin,
            ..RunContext::new("/w", "/w/day01.py")
        };
        let plan = crate::run_config::single_file_plan(&ctx, &exists).unwrap();
        assert!(plan.run.stdin_file.is_some());
        let mut runner = TaskRunner::new();
        // Missing stdin contents is refused up front.
        assert_eq!(
            runner.start_plan(&plan, None, 0),
            Err(RunnerError::MissingStdin)
        );
        let first = runner.start_plan(&plan, Some("puzzle\n"), 0).unwrap();
        let id = first.id();
        runner.apply(&Response::Exit { id, code: 0 }, 10);
        match runner.rerun_last(100) {
            Ok(Some(Request::Exec { stdin, .. })) => {
                assert_eq!(stdin.as_deref(), Some("puzzle\n"));
            }
            other => panic!("expected rerun with stdin, got {other:?}"),
        }
    }

    #[test]
    fn plan_stdin_attaches_even_without_stdin_file() {
        // Issue #720: stdin supplied for a plan whose run step names
        // no `stdin_file` is attached to the run `Exec` (and
        // replayed), not rejected — `stdin_file` only records where
        // the caller reads the contents from.
        let never = |_: &std::path::Path| false;
        let ctx = RunContext {
            input_mode: InputMode::None,
            ..RunContext::new("/w", "/w/Day15.java")
        };
        let plan = crate::run_config::single_file_plan(&ctx, &never).unwrap();
        assert!(plan.run.stdin_file.is_none());
        let mut runner = TaskRunner::new();
        match runner.start_plan(&plan, Some("1 2 3\n"), 0) {
            Ok(Request::Exec { stdin, .. }) => {
                assert_eq!(stdin.as_deref(), Some("1 2 3\n"));
            }
            other => panic!("expected Exec with stdin, got {other:?}"),
        }
        let id = runner.active.as_ref().unwrap().id;
        runner.apply(&Response::Exit { id, code: 0 }, 10);
        match runner.rerun_last(100) {
            Ok(Some(Request::Exec { stdin, .. })) => {
                assert_eq!(stdin.as_deref(), Some("1 2 3\n"));
            }
            other => panic!("expected rerun with stdin, got {other:?}"),
        }

        // Compile-plan shape: stdin is held back from the compile
        // `Exec` and attached to the run step issued on compile
        // success — and replayed the same way by `rerun_last`.
        let ctx = RunContext {
            input_mode: InputMode::None,
            ..RunContext::new("/w", "/w/day01.cpp")
        };
        let plan = crate::run_config::single_file_plan(&ctx, &never).unwrap();
        assert!(plan.compile.is_some());
        assert!(plan.run.stdin_file.is_none());
        let compile_program = plan.compile.as_ref().unwrap().program.clone();
        let run_program = plan.run.program.clone();
        let mut runner = TaskRunner::new();
        match runner.start_plan(&plan, Some("1 2 3\n"), 0) {
            Ok(Request::Exec { program, stdin, .. }) => {
                assert_eq!(program, compile_program);
                assert_eq!(stdin, None);
            }
            other => panic!("expected compile Exec without stdin, got {other:?}"),
        }
        let mut now = 10;
        for rerun in [false, true] {
            let id = runner.active.as_ref().unwrap().id;
            match runner.apply(&Response::Exit { id, code: 0 }, now) {
                ApplyOutcome::Next(Request::Exec { program, stdin, .. }) => {
                    assert_eq!(program, run_program);
                    assert_eq!(stdin.as_deref(), Some("1 2 3\n"));
                }
                other => panic!("expected run Exec with stdin, got {other:?}"),
            }
            let id = runner.active.as_ref().unwrap().id;
            runner.apply(&Response::Exit { id, code: 0 }, now + 10);
            if rerun {
                break;
            }
            now = 100;
            match runner.rerun_last(now) {
                Ok(Some(Request::Exec { program, stdin, .. })) => {
                    assert_eq!(program, compile_program);
                    assert_eq!(stdin, None);
                }
                other => panic!("expected rerun compile Exec without stdin, got {other:?}"),
            }
        }
    }

    #[test]
    fn empty_command_and_compile_stdin_rejected() {
        let mut runner = TaskRunner::new();
        let expanded = TaskSpec::new("Empty", "").expand(&TaskContext::new("/w"));
        assert_eq!(
            runner.start_task(&expanded, "/w", 0),
            Err(RunnerError::EmptyCommand)
        );
        // Hand-built plan whose compile step carries stdin_file.
        let mut plan =
            crate::run_config::single_file_plan(&RunContext::new("/w", "/w/day01.rs"), &|_| false)
                .unwrap();
        plan.compile.as_mut().unwrap().stdin_file = Some("/w/in.txt".into());
        assert_eq!(
            runner.start_plan(&plan, None, 0),
            Err(RunnerError::UnexpectedStdin)
        );
    }

    #[test]
    fn config_request_carries_timeout_and_cwd() {
        let ctx = RunContext::new("/w", "/w/day01.cpp");
        let plan = crate::run_config::single_file_plan(&ctx, &|_| false).unwrap();
        let compile = plan.compile.unwrap();
        match exec_request_for_config(4, &compile, None) {
            Request::Exec {
                cwd,
                env,
                timeout_ms,
                ..
            } => {
                assert_eq!(cwd.as_deref(), Some("/w"));
                assert!(env.is_empty());
                assert_eq!(timeout_ms, Some(crate::run_config::DEFAULT_TIMEOUT_MS));
            }
            other => panic!("expected Exec, got {other:?}"),
        }
        assert_eq!(env_entries(&BTreeMap::new()).len(), 0);
    }
}
