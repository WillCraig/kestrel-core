//! Remote task execution C ABI for the Swift shell (issue #201).
//!
//! Wraps `kestrel-tasks`' `TaskRunner` — the client-side state machine
//! that turns a task spec into a daemon `Exec` request, streams
//! `Output` frames into a capture plus problem-matcher diagnostics,
//! and finishes with a run summary — behind one opaque handle. The
//! engine performs no I/O (by design): the shell owns the framed
//! connection to `kestrel-remote`, sends the frame bytes these exports
//! produce, and feeds every incoming frame back through
//! [`kestrel_task_runner_feed_frame`]. Frames are the
//! `kestrel-remote-proto` wire format (4-byte big-endian length +
//! JSON), carried as core-owned [`KestrelString`] byte strings.
//!
//! All exports follow the crate contract in [`crate`]: panic-guarded,
//! [`KestrelStatus`] errors, core-owned strings out freed with
//! [`kestrel_string_free`](crate::kestrel_string_free), outs zeroed on
//! error. Handles are not thread-safe; drive one runner from one
//! thread (the shell's connection thread), like the editor handle.
//!
//! # Shell loop
//!
//! 1. Parse the project's tasks file with
//!    [`kestrel_tasks_parse_file`] and list the specs.
//! 2. [`kestrel_task_runner_start_task`] with the chosen spec's JSON,
//!    the workspace root, the active file/line (`$FILE`/`$LINE`
//!    expansion happens here), and a monotonic `now_ms`. Send the
//!    returned frame verbatim. For Cmd-R on the active file, build
//!    the plan with [`kestrel_tasks_run_plan_json`] (project plan
//!    preferred — e.g. `./gradlew run -Pday=<N>` — else single-file,
//!    with puzzle-input resolution) and start it with
//!    [`kestrel_task_runner_start_plan`], passing the resolved
//!    input file's contents as stdin when the plan names one.
//! 3. For each daemon frame, [`kestrel_task_runner_feed_frame`]:
//!    write the effects JSON (`outcome` +
//!    `summary` when finished) and, when a plan's compile step
//!    succeeds, the next step's `Exec` frame in `frame_out`. Streamed
//!    output chunks, newly matched problems, and the finished summary
//!    are also queued as events (see below).
//! 4. Cancel with [`kestrel_task_runner_cancel`]; re-run the last task
//!    with [`kestrel_task_runner_rerun_last`]. Both return a frame to
//!    send, or an empty frame when idle / nothing has run. When the
//!    connection itself dies (socket drop, iPad sleep), call
//!    [`kestrel_task_runner_connection_lost`] instead: it finishes
//!    the in-flight run locally with a `failed`/`io` summary and the
//!    usual `finished` event, so nothing wedges waiting for a
//!    terminal frame that will never arrive.
//!
//! # Events
//!
//! Events are JSON objects, delivered two ways (use one per feed):
//!
//! - **Polling (canonical, per ARCHITECTURE.md):**
//!   [`kestrel_task_runner_next_event`] drains the queue one event per
//!   call (`NoEvent` = drained). The queue caps at 1024 events;
//!   oldest are dropped.
//! - **Synchronous callback:** [`kestrel_task_runner_set_event_callback`]
//!   registers a callback invoked on the feeding thread with each
//!   event's JSON bytes during `feed_frame`, before the effects JSON
//!   is written. This is the git-transport precedent (credential /
//!   progress callbacks): never called from a background Rust thread.
//!   The callback must not call back into the same runner handle.
//!   Queued events are still recorded when a callback is set, so a
//!   shell that sets one should ignore the poll queue.
//!
//! Event kinds: `{"kind":"output","stream":"stdout"|"stderr","data":…}`
//! (one per consumed daemon chunk, raw text, ANSI intact),
//! `{"kind":"problem","problem":{…}}` (one per newly matched
//! diagnostic), `{"kind":"next_step","id":…}` (a plan's compile step
//! succeeded and the run step's frame is in the feed's `frame_out`),
//! and `{"kind":"finished","summary":{…}}` (terminal).
//!
//! # Summary and problem JSON
//!
//! Summary: `{"label":…,"outcome":{"kind":"exited","code":…}|
//! {"kind":"failed","code":"io","message":…},
//! "exit_code":…|null,"succeeded":bool,"elapsed_ms":…,
//! "line_count":…,"problems":[…]}`.
//! Problem: `{"severity":"error"|"warning"|"note","message":…,
//! "file":…|null,"line":…|null,"col":…|null,"code":…|null,
//! "kind":"rust"|…,"context":[…]}`. `line`/`col` are 1-based when
//! present. The engine's conversion model treats `col` as a
//! Unicode-scalar-char count from the line start (javac's
//! caret-derived columns are char-counted as they are parsed;
//! other toolchains' printed columns are taken at face value and
//! converted the same way) — not bytes, not UTF-16 units. Place a
//! caret from one with `kestrel_editor_set_selection_line_col` /
//! `kestrel_editor_offset_utf16_for_line_col` (issue #512).
//! Test results (one-shot parsers below): console →
//! `{"results":[TestResult…],"total":n,"passed":n,"failed":n,
//! "error":n,"skipped":n}`; JUnit XML → `{"suites":
//! [{"name":…|null,"duration_secs":…|null,"results":[TestResult…],
//! counts…}], totals…}`. TestResult: `{"class_name":…|null,
//! "name":…,"outcome":"passed"|"failed"|"error"|"skipped",
//! "duration_secs":…|null,"failure":{"message":…,"type":…|null,
//! "stack_trace":…|null,"file":…|null,"line":…|null}|null}`.
//!
//! # Example
//!
//! ```
//! use kestrel_capi::tasks::*;
//! use kestrel_capi::{kestrel_string_free, KestrelStatus, KestrelString};
//! use kestrel_remote_proto::{decode, encode, Request, Response, Stream};
//!
//! unsafe {
//!     let runner = kestrel_task_runner_new();
//!     assert!(!runner.is_null());
//!     let mut frame = KestrelString::EMPTY;
//!     assert_eq!(
//!         kestrel_task_runner_start_task(
//!             runner,
//!             c"{\"label\":\"Rust: Build\",\"command\":\"cargo\",\"args\":[\"build\"]}".as_ptr(),
//!             c"/work/app".as_ptr(),
//!             std::ptr::null(),
//!             -1,
//!             1_000,
//!             &mut frame,
//!             std::ptr::null_mut(),
//!         ),
//!         KestrelStatus::Ok
//!     );
//!     let frame_bytes = std::slice::from_raw_parts(frame.ptr.cast::<u8>(), frame.len);
//!     let (req, _): (Request, usize) = decode(frame_bytes).unwrap().unwrap();
//!     let id = req.id();
//!     assert_eq!(kestrel_string_free(&frame), KestrelStatus::Ok);
//!
//!     let mut effects = KestrelString::EMPTY;
//!     let chunk = encode(&Response::Output {
//!         id,
//!         stream: Stream::Stderr,
//!         data: "error[E0308]: mismatched types\n  --> src/main.rs:4:13\n".into(),
//!     });
//!     assert_eq!(
//!         kestrel_task_runner_feed_frame(runner, chunk.as_ptr(), chunk.len(), 1_100, &mut frame, &mut effects),
//!         KestrelStatus::Ok
//!     );
//!     assert!(std::str::from_utf8(std::slice::from_raw_parts(effects.ptr.cast::<u8>(), effects.len)).unwrap().contains("\"consumed\""));
//!     assert_eq!(kestrel_string_free(&effects), KestrelStatus::Ok);
//!     assert_eq!(frame.len, 0, "output frames produce no new request");
//!
//!     let mut problems = KestrelString::EMPTY;
//!     assert_eq!(kestrel_task_runner_problems(runner, &mut problems), KestrelStatus::Ok);
//!     let problems = std::str::from_utf8(std::slice::from_raw_parts(problems.ptr.cast::<u8>(), problems.len)).unwrap();
//!     assert!(problems.contains("\"line\":4"), "{problems}");
//!     assert_eq!(kestrel_task_runner_close(runner), KestrelStatus::Ok);
//! }
//! ```

use std::collections::{HashSet, VecDeque};
use std::ffi::{c_char, c_void};
use std::path::{Path, PathBuf};

use kestrel_remote_proto::{decode, try_encode, Request, Response, Stream};
use kestrel_tasks::problems::{parse_problems, strip_ansi, Problem};
use kestrel_tasks::run::{ApplyOutcome, RunSummary, RunnerError, TaskRunner};
use kestrel_tasks::run_config::{
    day_paths, java_day_template, project_plan, run_plan, InputMode, RunContext, RunPlan,
};
use kestrel_tasks::spec::{parse_tasks_file, TaskContext, TaskSpec, MAX_TASKS_FILE_BYTES};
use kestrel_tasks::test_results::{
    parse_gradle_console_tests, parse_junit_xml, TestFailure, TestOutcome, TestResult,
    TestSuiteResult,
};
use kestrel_tasks::RunOutcome;
use serde_json::{json, Value};

use crate::{
    guard, guard_status, json_out, optional_string, required_string, string_out, KestrelStatus,
    KestrelString,
};

/// Opaque task-runner handle. Created by [`kestrel_task_runner_new`],
/// released by [`kestrel_task_runner_close`]; never construct or
/// inspect one directly.
pub struct KestrelTaskRunner {
    runner: TaskRunner,
    last_error: String,
    events: VecDeque<Value>,
    stdout_text: String,
    stderr_text: String,
    event_callback: KestrelTaskEventCallback,
    event_user_data: *mut c_void,
}

/// Receives one queued event's JSON bytes (one `Value` serialized)
/// synchronously on the thread calling
/// [`kestrel_task_runner_feed_frame`], before that call writes its
/// effects JSON. `event_json`/`event_len` borrow bytes valid only
/// for the duration of the call (copy what you need). The callback
/// must not call back into the same runner handle. Polling
/// [`kestrel_task_runner_next_event`] sees the same events.
pub type KestrelTaskEventCallback = Option<unsafe extern "C" fn(*mut c_void, *const u8, usize)>;

/// Cap on queued (unpolled) events; oldest are dropped beyond it,
/// mirroring the editor event queue.
const MAX_QUEUED_EVENTS: usize = 1024;

/// Cap on accumulated raw output text per stream (the live capture
/// in the engine caps completed lines; this bounds the retained
/// text after a run finishes). Further chunks still stream as
/// events; they stop extending the retained text.
const MAX_ACCUMULATED_BYTES: usize = 1024 * 1024;

// ---------------------------------------------------------------------------
// Inner helpers.
// ---------------------------------------------------------------------------

unsafe fn state_mut<'a>(
    runner: *mut KestrelTaskRunner,
) -> Result<&'a mut KestrelTaskRunner, KestrelStatus> {
    if runner.is_null() {
        return Err(KestrelStatus::NullHandle);
    }
    // SAFETY: caller guarantees a live handle.
    Ok(unsafe { &mut *runner })
}

unsafe fn state_ref<'a>(
    runner: *const KestrelTaskRunner,
) -> Result<&'a KestrelTaskRunner, KestrelStatus> {
    if runner.is_null() {
        return Err(KestrelStatus::NullHandle);
    }
    // SAFETY: caller guarantees a live handle.
    Ok(unsafe { &*runner })
}

/// Zeroes a string out-parameter.
///
/// # Safety
/// `out` must be writable for one `KestrelString` (checked by caller).
unsafe fn zero_out(out: *mut KestrelString) {
    unsafe { *out = KestrelString::EMPTY };
}

/// Records `message` as the handle's sticky error and returns
/// `status`.
fn fail(
    state: &mut KestrelTaskRunner,
    status: KestrelStatus,
    message: impl Into<String>,
) -> KestrelStatus {
    state.last_error = message.into();
    status
}

fn problem_value(problem: &Problem) -> Value {
    json!({
        "severity": problem.severity.as_str(),
        "message": problem.message,
        "file": problem.file,
        "line": problem.line,
        "col": problem.col,
        "code": problem.code,
        "kind": problem.kind.name(),
        "context": problem.context,
    })
}

fn problems_value(problems: &[Problem]) -> Value {
    Value::Array(problems.iter().map(problem_value).collect())
}

/// Finite-or-null duration: a hostile report can carry `time="inf"`
/// or `time="NaN"`, which JSON cannot represent.
fn duration_value(secs: Option<f64>) -> Value {
    match secs.filter(|v| v.is_finite()) {
        Some(v) => json!(v),
        None => Value::Null,
    }
}

fn test_failure_value(failure: &TestFailure) -> Value {
    json!({
        "message": failure.message,
        "type": failure.type_name,
        "stack_trace": failure.stack_trace,
        "file": failure.file,
        "line": failure.line,
    })
}

fn test_result_value(result: &TestResult) -> Value {
    json!({
        "class_name": result.class_name,
        "name": result.name,
        "outcome": result.outcome.as_str(),
        "duration_secs": duration_value(result.duration_secs),
        "failure": result.failure.as_ref().map(test_failure_value),
    })
}

fn count_outcome(results: &[TestResult], outcome: TestOutcome) -> usize {
    results.iter().filter(|r| r.outcome == outcome).count()
}

fn test_results_value(results: &[TestResult]) -> Value {
    json!({
        "results": results.iter().map(test_result_value).collect::<Vec<_>>(),
        "total": results.len(),
        "passed": count_outcome(results, TestOutcome::Passed),
        "failed": count_outcome(results, TestOutcome::Failed),
        "error": count_outcome(results, TestOutcome::Error),
        "skipped": count_outcome(results, TestOutcome::Skipped),
    })
}

fn test_suite_value(suite: &TestSuiteResult) -> Value {
    json!({
        "name": suite.name,
        "duration_secs": duration_value(suite.duration_secs),
        "results": suite.results.iter().map(test_result_value).collect::<Vec<_>>(),
        "total": suite.total(),
        "passed": suite.passed(),
        "failed": suite.failed(),
        "error": suite.errors(),
        "skipped": suite.skipped(),
    })
}

fn test_suites_value(suites: &[TestSuiteResult]) -> Value {
    let totals = |outcome: TestOutcome| {
        suites
            .iter()
            .map(|s| s.results.iter().filter(|r| r.outcome == outcome).count())
            .sum::<usize>()
    };
    json!({
        "suites": suites.iter().map(test_suite_value).collect::<Vec<_>>(),
        "total": suites.iter().map(TestSuiteResult::total).sum::<usize>(),
        "passed": totals(TestOutcome::Passed),
        "failed": totals(TestOutcome::Failed),
        "error": totals(TestOutcome::Error),
        "skipped": totals(TestOutcome::Skipped),
    })
}

fn outcome_value(outcome: &RunOutcome) -> Value {
    match outcome {
        RunOutcome::Exited(code) => json!({"kind": "exited", "code": code}),
        RunOutcome::Failed(code, message) => {
            json!({"kind": "failed", "code": code.as_str(), "message": message})
        }
    }
}

fn summary_value(summary: &RunSummary) -> Value {
    json!({
        "label": summary.label,
        "outcome": outcome_value(&summary.outcome),
        "exit_code": summary.exit_code(),
        "succeeded": summary.succeeded(),
        "elapsed_ms": summary.elapsed_ms,
        "line_count": summary.line_count,
        "problems": problems_value(&summary.problems),
    })
}

/// Queues `event` for polling and invokes the synchronous callback,
/// if any, with its serialized JSON bytes.
fn push_event(state: &mut KestrelTaskRunner, event: Value) {
    if state.events.len() >= MAX_QUEUED_EVENTS {
        state.events.pop_front();
    }
    state.events.push_back(event.clone());
    if let Some(callback) = state.event_callback {
        if let Ok(text) = serde_json::to_string(&event) {
            // SAFETY: callback contract — `text` outlives the call,
            // `event_user_data` is caller-owned per the setter docs.
            unsafe { callback(state.event_user_data, text.as_ptr(), text.len()) };
        }
    }
}

/// Queues one `problem` event per problem matched since the runner
/// held `before` problems.
fn push_new_problem_events(state: &mut KestrelTaskRunner, before: usize) {
    let fresh: Vec<Value> = state.runner.problems()[before..]
        .iter()
        .map(problem_value)
        .collect();
    for problem in fresh {
        push_event(state, json!({"kind": "problem", "problem": problem}));
    }
}

fn accumulate(text: &mut String, chunk: &str) {
    if text.len() < MAX_ACCUMULATED_BYTES {
        text.push_str(chunk);
    }
}

/// Encodes `request` as a frame to `frame_out` (zeroed by the caller
/// on every error path) and writes its id to `id_out` when non-null.
fn frame_out_write(
    state: &mut KestrelTaskRunner,
    request: &Request,
    frame_out: *mut KestrelString,
    id_out: *mut u64,
) -> KestrelStatus {
    match try_encode(request) {
        Ok(frame) => {
            if !id_out.is_null() {
                // SAFETY: `id_out` writable per the export contract.
                unsafe { *id_out = request.id() };
            }
            // SAFETY: `frame_out` checked non-null by callers.
            unsafe { string_out(frame_out, &frame) }
        }
        Err(e) => fail(state, KestrelStatus::InvalidArgument, e.to_string()),
    }
}

/// Maps a runner start failure to a status, recording its message.
fn runner_fail(state: &mut KestrelTaskRunner, error: &RunnerError) -> KestrelStatus {
    let status = match error {
        RunnerError::EmptyCommand => KestrelStatus::InvalidArgument,
        RunnerError::AlreadyRunning(_) => KestrelStatus::InvalidArgument,
        RunnerError::MissingStdin => KestrelStatus::InvalidArgument,
        RunnerError::UnexpectedStdin => KestrelStatus::InvalidArgument,
    };
    fail(state, status, error.to_string())
}

/// Resets per-run streaming state at a successful start.
fn reset_run_state(state: &mut KestrelTaskRunner) {
    state.events.clear();
    state.stdout_text.clear();
    state.stderr_text.clear();
}

// ---------------------------------------------------------------------------
// Lifecycle.
// ---------------------------------------------------------------------------

/// Creates a task runner (no run in flight, nothing run yet).
///
/// # Safety
/// No pointer arguments; the returned handle must be released with
/// [`kestrel_task_runner_close`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_task_runner_new() -> *mut KestrelTaskRunner {
    guard(|| {
        Box::into_raw(Box::new(KestrelTaskRunner {
            runner: TaskRunner::new(),
            last_error: String::new(),
            events: VecDeque::new(),
            stdout_text: String::new(),
            stderr_text: String::new(),
            event_callback: None,
            event_user_data: std::ptr::null_mut(),
        }))
    })
    .unwrap_or(std::ptr::null_mut())
}

/// Frees a task-runner handle, dropping queued events. Null is a
/// no-op returning `Ok`.
///
/// # Safety
/// `runner` must come from [`kestrel_task_runner_new`] and must not
/// be used afterwards.
#[no_mangle]
pub unsafe extern "C" fn kestrel_task_runner_close(
    runner: *mut KestrelTaskRunner,
) -> KestrelStatus {
    guard_status(|| {
        if runner.is_null() {
            return KestrelStatus::Ok;
        }
        // SAFETY: caller guarantees a live handle, unused afterwards.
        drop(unsafe { Box::from_raw(runner) });
        KestrelStatus::Ok
    })
}

/// Writes the handle's last error message (empty after success) to
/// `out`.
///
/// # Safety
/// `runner` must be a live handle (or null, reported), and `out`
/// writable for one `KestrelString` (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_task_runner_last_error(
    runner: *const KestrelTaskRunner,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` writable.
        unsafe { zero_out(out) };
        // SAFETY: null handle reported by state_ref.
        let Ok(state) = (unsafe { state_ref(runner) }) else {
            return KestrelStatus::NullHandle;
        };
        // SAFETY: `out` checked non-null and writable per contract.
        unsafe { string_out(out, state.last_error.as_bytes()) }
    })
}

/// Registers (or, with a null callback, clears) the synchronous
/// event callback. `user_data` is caller-owned and must stay valid
/// while the callback is registered.
///
/// # Safety
/// `runner` must be a live handle (or null, reported). `user_data`
/// must be valid for the callback's duration of use (the core never
/// dereferences it).
#[no_mangle]
pub unsafe extern "C" fn kestrel_task_runner_set_event_callback(
    runner: *mut KestrelTaskRunner,
    callback: KestrelTaskEventCallback,
    user_data: *mut c_void,
) -> KestrelStatus {
    guard_status(|| {
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(runner) }) else {
            return KestrelStatus::NullHandle;
        };
        state.event_callback = callback;
        state.event_user_data = user_data;
        state.last_error.clear();
        KestrelStatus::Ok
    })
}

// ---------------------------------------------------------------------------
// Starting runs.
// ---------------------------------------------------------------------------

/// Starts a task from its spec JSON and writes the daemon `Exec`
/// frame to `frame_out` (send it verbatim). `id_out`, when non-null,
/// receives the frame's request id.
///
/// `spec_json` is one `TaskSpec` object (`label`/`command` required;
/// `args`, `cwd`, `env`, `group` optional) — e.g. one entry of the
/// [`kestrel_tasks_parse_file`] output. `root` is the workspace root
/// on the daemon host (relative `cwd` resolves against it); `file`
/// (nullable) and `line` (`-1` = none, otherwise ≥ 1) feed
/// `$FILE`/`$LINE` expansion. Starting while a run is in flight, or
/// with an empty (post-expansion) command, is `InvalidArgument` and
/// leaves the runner untouched.
///
/// # Safety
/// `runner` must be a live handle (or null, reported); the string
/// arguments must be valid NUL-terminated UTF-8 or null (`file`
/// only); `frame_out` must be writable (or null, reported);
/// `id_out` must be writable or null.
#[no_mangle]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn kestrel_task_runner_start_task(
    runner: *mut KestrelTaskRunner,
    spec_json: *const c_char,
    root: *const c_char,
    file: *const c_char,
    line: i32,
    now_ms: u64,
    frame_out: *mut KestrelString,
    id_out: *mut u64,
) -> KestrelStatus {
    guard_status(|| {
        if frame_out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `frame_out` writable.
        unsafe { zero_out(frame_out) };
        if !id_out.is_null() {
            // SAFETY: `id_out` writable per contract (mirrors
            // rerun/cancel: zeroed before any failable validation).
            unsafe { *id_out = 0 };
        }
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(runner) }) else {
            return KestrelStatus::NullHandle;
        };
        // SAFETY: caller guarantees the string contract.
        let Ok(spec_text) = (unsafe { required_string(spec_json) }) else {
            state.last_error = "spec_json is null or not UTF-8".to_string();
            return if spec_json.is_null() {
                KestrelStatus::NullString
            } else {
                KestrelStatus::InvalidUtf8
            };
        };
        // SAFETY: caller guarantees the string contract.
        let Ok(root) = (unsafe { required_string(root) }) else {
            state.last_error = "root is null or not UTF-8".to_string();
            return if root.is_null() {
                KestrelStatus::NullString
            } else {
                KestrelStatus::InvalidUtf8
            };
        };
        // SAFETY: caller guarantees the string contract.
        let Ok(file) = (unsafe { optional_string(file) }) else {
            state.last_error = "file is not UTF-8".to_string();
            return KestrelStatus::InvalidUtf8;
        };
        if line < -1 || line == 0 {
            return fail(
                state,
                KestrelStatus::InvalidArgument,
                "line must be -1 (none) or >= 1",
            );
        }
        if spec_text.len() > MAX_TASKS_FILE_BYTES {
            return fail(
                state,
                KestrelStatus::InvalidArgument,
                format!("task spec exceeds {MAX_TASKS_FILE_BYTES} bytes"),
            );
        }
        let spec: TaskSpec = match serde_json::from_str(&spec_text) {
            Ok(spec) => spec,
            Err(e) => {
                return fail(
                    state,
                    KestrelStatus::InvalidArgument,
                    format!("invalid task spec json: {e}"),
                )
            }
        };
        let mut context = TaskContext::new(&root);
        if let Some(file) = file.as_deref() {
            context = context.with_file(file);
        }
        if line >= 1 {
            context = context.with_line(line as u32);
        }
        let expanded = spec.expand(&context);
        match state.runner.start_task(&expanded, &root, now_ms) {
            Ok(request) => {
                reset_run_state(state);
                state.last_error.clear();
                // SAFETY: `frame_out` checked non-null above.
                frame_out_write(state, &request, frame_out, id_out)
            }
            Err(error) => runner_fail(state, &error),
        }
    })
}

/// Starts a run plan (issue #513): `plan_json` is one serialized
/// `RunPlan` (`{"compile":{…}|null,"run":{…}}`, steps in
/// `RunConfig` shape with `label`/`program`/`args` required — see
/// [`kestrel_tasks_run_plan_json`], whose output feeds straight
/// in). A compile step runs first and the
/// run step is issued when it exits 0 (the `next` outcome of
/// [`kestrel_task_runner_feed_frame`]); without one the run step
/// starts immediately. `stdin` carries the puzzle-input contents
/// (the shell reads the run step's `stdin_file` when one is named
/// — typically `inputs/dayNN.txt` — and passes its text); it is
/// attached to the run step's `Exec` whenever supplied, whether
/// or not a `stdin_file` is named (`stdin_file` only records
/// where to read it from, issue #720). Omitting `stdin` for a
/// plan that names one, a compile step carrying `stdin_file`, a
/// plan that does not parse, an empty first-step program, or
/// starting while a run is in flight is
/// `InvalidArgument` (message in
/// [`kestrel_task_runner_last_error`]) and changes nothing.
/// Rerun ([`kestrel_task_runner_rerun_last`]) re-issues the plan
/// with the same stdin.
///
/// # Safety
/// Same handle/out contract as [`kestrel_task_runner_start_task`];
/// `stdin` must be valid NUL-terminated UTF-8 or null.
#[no_mangle]
pub unsafe extern "C" fn kestrel_task_runner_start_plan(
    runner: *mut KestrelTaskRunner,
    plan_json: *const c_char,
    stdin: *const c_char,
    now_ms: u64,
    frame_out: *mut KestrelString,
    id_out: *mut u64,
) -> KestrelStatus {
    guard_status(|| {
        if frame_out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `frame_out` writable.
        unsafe { zero_out(frame_out) };
        if !id_out.is_null() {
            // SAFETY: `id_out` writable per contract (mirrors start_task).
            unsafe { *id_out = 0 };
        }
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(runner) }) else {
            return KestrelStatus::NullHandle;
        };
        // SAFETY: caller guarantees the string contract.
        let Ok(plan_text) = (unsafe { required_string(plan_json) }) else {
            state.last_error = "plan_json is null or not UTF-8".to_string();
            return if plan_json.is_null() {
                KestrelStatus::NullString
            } else {
                KestrelStatus::InvalidUtf8
            };
        };
        // SAFETY: caller guarantees the string contract.
        let Ok(stdin) = (unsafe { optional_string(stdin) }) else {
            state.last_error = "stdin is not UTF-8".to_string();
            return KestrelStatus::InvalidUtf8;
        };
        if plan_text.len() > MAX_TASKS_FILE_BYTES {
            return fail(
                state,
                KestrelStatus::InvalidArgument,
                format!("run plan exceeds {MAX_TASKS_FILE_BYTES} bytes"),
            );
        }
        let plan: RunPlan = match serde_json::from_str(&plan_text) {
            Ok(plan) => plan,
            Err(e) => {
                return fail(
                    state,
                    KestrelStatus::InvalidArgument,
                    format!("invalid run plan json: {e}"),
                );
            }
        };
        match state.runner.start_plan(&plan, stdin.as_deref(), now_ms) {
            Ok(request) => {
                reset_run_state(state);
                state.last_error.clear();
                // SAFETY: `frame_out` checked non-null above.
                frame_out_write(state, &request, frame_out, id_out)
            }
            Err(error) => runner_fail(state, &error),
        }
    })
}

/// Re-issues the last started run (the same expanded task) with a
/// fresh request id, writing its frame to `frame_out`. When nothing
/// has run yet this is `Ok` with an empty frame and `id_out` (when
/// given) zeroed. While a run is in flight it is `InvalidArgument`.
///
/// # Safety
/// Same handle/out contract as [`kestrel_task_runner_start_task`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_task_runner_rerun_last(
    runner: *mut KestrelTaskRunner,
    now_ms: u64,
    frame_out: *mut KestrelString,
    id_out: *mut u64,
) -> KestrelStatus {
    guard_status(|| {
        if frame_out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `frame_out` writable.
        unsafe { zero_out(frame_out) };
        if !id_out.is_null() {
            // SAFETY: `id_out` writable per contract.
            unsafe { *id_out = 0 };
        }
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(runner) }) else {
            return KestrelStatus::NullHandle;
        };
        match state.runner.rerun_last(now_ms) {
            Ok(Some(request)) => {
                reset_run_state(state);
                state.last_error.clear();
                // SAFETY: `frame_out` checked non-null above.
                frame_out_write(state, &request, frame_out, id_out)
            }
            Ok(None) => {
                state.last_error.clear();
                KestrelStatus::Ok
            }
            Err(error) => runner_fail(state, &error),
        }
    })
}

/// Asks the daemon to abort the active run, writing the `Cancel`
/// frame to `frame_out`. When idle this is `Ok` with an empty frame
/// and `id_out` (when given) zeroed. The run then finishes when its
/// stream ends with the cancelled terminal frame (feed it back
/// through [`kestrel_task_runner_feed_frame`]).
///
/// # Safety
/// Same handle/out contract as [`kestrel_task_runner_start_task`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_task_runner_cancel(
    runner: *mut KestrelTaskRunner,
    frame_out: *mut KestrelString,
    id_out: *mut u64,
) -> KestrelStatus {
    guard_status(|| {
        if frame_out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `frame_out` writable.
        unsafe { zero_out(frame_out) };
        if !id_out.is_null() {
            // SAFETY: `id_out` writable per contract.
            unsafe { *id_out = 0 };
        }
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(runner) }) else {
            return KestrelStatus::NullHandle;
        };
        match state.runner.cancel() {
            Some(request) => {
                state.last_error.clear();
                // SAFETY: `frame_out` checked non-null above.
                frame_out_write(state, &request, frame_out, id_out)
            }
            None => {
                state.last_error.clear();
                KestrelStatus::Ok
            }
        }
    })
}

/// Reports that the connection to the daemon is gone (socket drop,
/// iPad sleep, daemon death) and finishes any in-flight run without
/// waiting for a terminal frame that will never arrive (issue
/// #401). Writes the effects JSON `{"outcome":"finished",
/// "summary":{…}}` when a run was active — and queues the same
/// `finished` event [`kestrel_task_runner_feed_frame`] queues for a
/// daemon terminal frame, so pollers and callback shells see one
/// path — or `{"outcome":"idle","summary":null}` when no run was
/// active. The finished run's outcome is `failed` with code `io`
/// and `message` (null/empty uses a built-in message naming the
/// drop); problems matched so far are preserved and the run can be
/// re-issued with [`kestrel_task_runner_rerun_last`].
///
/// # Safety
/// Same handle/out contract as [`kestrel_task_runner_start_task`];
/// `message` must be valid NUL-terminated UTF-8 or null; the shell
/// must have already sent / given up on any `Cancel` frame for the
/// dead connection (frames fed afterwards for the old id are
/// `ignored`).
#[no_mangle]
pub unsafe extern "C" fn kestrel_task_runner_connection_lost(
    runner: *mut KestrelTaskRunner,
    message: *const c_char,
    now_ms: u64,
    effects_out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if effects_out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `effects_out` writable.
        unsafe { zero_out(effects_out) };
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(runner) }) else {
            return KestrelStatus::NullHandle;
        };
        // SAFETY: caller guarantees `message` is a valid string or null.
        let message = match unsafe { optional_string(message) } {
            Ok(message) => message.unwrap_or_default(),
            Err(status) => {
                return fail(state, status, "message is not UTF-8");
            }
        };
        let problems_before = state.runner.problems().len();
        let finished = state.runner.connection_lost(now_ms, message);
        state.last_error.clear();
        let effects = match finished {
            Some(summary) => {
                push_new_problem_events(state, problems_before);
                let value = summary_value(&summary);
                push_event(state, json!({"kind": "finished", "summary": value.clone()}));
                json!({"outcome": "finished", "summary": value})
            }
            None => json!({"outcome": "idle", "summary": Value::Null}),
        };
        // SAFETY: `effects_out` checked non-null above.
        unsafe { json_out(effects_out, &effects) }
    })
}

// ---------------------------------------------------------------------------
// Feeding daemon frames.
// ---------------------------------------------------------------------------

/// Feeds exactly one daemon frame (`bytes`/`len` = one
/// `kestrel-remote-proto` frame, prefix included) to the runner at
/// monotonic `now_ms`, writing the effects JSON to `effects_out`:
/// `{"outcome":"consumed"|"ignored"|"next"|"finished",
/// "summary":{…}|null}`. On `next` (a plan compile step succeeded)
/// the run step's `Exec` frame is in `frame_out`; otherwise
/// `frame_out` is empty. Streamed output / problem / finished
/// events are queued for [`kestrel_task_runner_next_event`] (and the
/// synchronous callback, when set).
///
/// Frames for a foreign id, `Ack`s, and any frame while idle are
/// `ignored` — never an error. Malformed input (empty, truncated,
/// trailing bytes, undecodable JSON) is `InvalidArgument` with the
/// runner untouched.
///
/// # Safety
/// `runner` must be a live handle (or null, reported);
/// `bytes` must point to `len` readable bytes; both outs must be
/// writable (or null, reported — validated before the frame is
/// consumed, so a null out never eats a frame).
#[no_mangle]
pub unsafe extern "C" fn kestrel_task_runner_feed_frame(
    runner: *mut KestrelTaskRunner,
    bytes: *const u8,
    len: usize,
    now_ms: u64,
    frame_out: *mut KestrelString,
    effects_out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if frame_out.is_null() || effects_out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees both outs writable.
        unsafe {
            zero_out(frame_out);
            zero_out(effects_out);
        }
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(runner) }) else {
            return KestrelStatus::NullHandle;
        };
        if len == 0 || bytes.is_null() {
            return fail(
                state,
                KestrelStatus::InvalidArgument,
                "frame bytes are empty",
            );
        }
        // SAFETY: caller guarantees `len` readable bytes at `bytes`.
        let slice = unsafe { std::slice::from_raw_parts(bytes, len) };
        let response: Response = match decode(slice) {
            Ok(Some((response, used))) if used == len => response,
            Ok(Some((_, used))) => {
                return fail(
                    state,
                    KestrelStatus::InvalidArgument,
                    format!("frame has {used} of {len} bytes consumed; pass exactly one frame"),
                )
            }
            Ok(None) => return fail(state, KestrelStatus::InvalidArgument, "incomplete frame"),
            Err(e) => return fail(state, KestrelStatus::InvalidArgument, e.to_string()),
        };

        let problems_before = state.runner.problems().len();
        let outcome = state.runner.apply(&response, now_ms);
        state.last_error.clear();

        let (outcome_name, summary) = match &outcome {
            ApplyOutcome::Ignored => ("ignored", None),
            ApplyOutcome::Consumed => ("consumed", None),
            ApplyOutcome::Next(request) => {
                push_new_problem_events(state, problems_before);
                push_event(state, json!({"kind": "next_step", "id": request.id()}));
                // SAFETY: `frame_out` checked non-null above.
                let status = frame_out_write(state, request, frame_out, std::ptr::null_mut());
                if !status.is_ok() {
                    return status;
                }
                ("next", None)
            }
            ApplyOutcome::Finished(finished) => {
                push_new_problem_events(state, problems_before);
                let value = summary_value(finished);
                push_event(state, json!({"kind": "finished", "summary": value.clone()}));
                ("finished", Some(value))
            }
        };
        if matches!(outcome, ApplyOutcome::Consumed) {
            if let Response::Output { stream, data, .. } = &response {
                let (stream_name, text) = match stream {
                    Stream::Stdout => ("stdout", &mut state.stdout_text),
                    Stream::Stderr => ("stderr", &mut state.stderr_text),
                };
                accumulate(text, data);
                push_event(
                    state,
                    json!({"kind": "output", "stream": stream_name, "data": data}),
                );
                push_new_problem_events(state, problems_before);
            }
        }

        let effects = json!({"outcome": outcome_name, "summary": summary});
        // SAFETY: `effects_out` checked non-null above.
        unsafe { json_out(effects_out, &effects) }
    })
}

/// Pops the oldest queued event as JSON to `out` (see the module
/// docs for kinds). Returns `NoEvent` (with `out` zeroed) when the
/// queue is drained.
///
/// # Safety
/// Same handle/out contract as [`kestrel_task_runner_last_error`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_task_runner_next_event(
    runner: *mut KestrelTaskRunner,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` writable.
        unsafe { zero_out(out) };
        // SAFETY: null handle reported by state_mut.
        let Ok(state) = (unsafe { state_mut(runner) }) else {
            return KestrelStatus::NullHandle;
        };
        match state.events.pop_front() {
            Some(event) => {
                state.last_error.clear();
                // SAFETY: `out` checked non-null above.
                unsafe { json_out(out, &event) }
            }
            None => KestrelStatus::NoEvent,
        }
    })
}

// ---------------------------------------------------------------------------
// State accessors.
// ---------------------------------------------------------------------------

/// Writes runner status JSON to `out`:
/// `{"running":bool,"active_id":…|null,"has_last":bool,
/// "problem_count":…,"queued_events":…}`.
///
/// # Safety
/// Same out contract as [`kestrel_task_runner_last_error`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_task_runner_status(
    runner: *const KestrelTaskRunner,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` writable.
        unsafe { zero_out(out) };
        // SAFETY: null handle reported by state_ref.
        let Ok(state) = (unsafe { state_ref(runner) }) else {
            return KestrelStatus::NullHandle;
        };
        let value = json!({
            "running": state.runner.is_running(),
            "active_id": state.runner.active_id(),
            "has_last": state.runner.last_summary().is_some() || state.runner.is_running(),
            "problem_count": state.runner.problems().len(),
            "queued_events": state.events.len(),
        });
        // SAFETY: `out` checked non-null above.
        unsafe { json_out(out, &value) }
    })
}

/// Writes the problems matched so far (active run, or the last
/// finished run's) as a JSON array to `out`.
///
/// # Safety
/// Same out contract as [`kestrel_task_runner_last_error`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_task_runner_problems(
    runner: *const KestrelTaskRunner,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` writable.
        unsafe { zero_out(out) };
        // SAFETY: null handle reported by state_ref.
        let Ok(state) = (unsafe { state_ref(runner) }) else {
            return KestrelStatus::NullHandle;
        };
        let value = problems_value(state.runner.problems());
        // SAFETY: `out` checked non-null above.
        unsafe { json_out(out, &value) }
    })
}

/// Writes the last finished run's summary JSON to `out`, or JSON
/// `null` when no run has finished.
///
/// # Safety
/// Same out contract as [`kestrel_task_runner_last_error`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_task_runner_last_summary(
    runner: *const KestrelTaskRunner,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` writable.
        unsafe { zero_out(out) };
        // SAFETY: null handle reported by state_ref.
        let Ok(state) = (unsafe { state_ref(runner) }) else {
            return KestrelStatus::NullHandle;
        };
        let value = match state.runner.last_summary() {
            Some(summary) => summary_value(summary),
            None => Value::Null,
        };
        // SAFETY: `out` checked non-null above.
        unsafe { json_out(out, &value) }
    })
}

/// Writes the active run's live capture JSON to `out` at monotonic
/// `now_ms`: `{"elapsed_ms":…,"line_count":…,"summary":"running · …",
/// "stdout_lines":[…],"stderr_lines":[…],"stdout_partial":…,
/// "stderr_partial":…}`, or JSON `null` when no run is active (after
/// finishing, use [`kestrel_task_runner_last_summary`] and
/// [`kestrel_task_runner_output_text`]).
///
/// # Safety
/// Same out contract as [`kestrel_task_runner_last_error`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_task_runner_capture(
    runner: *const KestrelTaskRunner,
    now_ms: u64,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` writable.
        unsafe { zero_out(out) };
        // SAFETY: null handle reported by state_ref.
        let Ok(state) = (unsafe { state_ref(runner) }) else {
            return KestrelStatus::NullHandle;
        };
        let value = match state.runner.capture() {
            Some(capture) => json!({
                "elapsed_ms": capture.elapsed_ms(now_ms),
                "line_count": capture.line_count(),
                "summary": capture.summary(now_ms),
                "stdout_lines": capture.stdout_lines().collect::<Vec<_>>(),
                "stderr_lines": capture.stderr_lines().collect::<Vec<_>>(),
                "stdout_partial": capture.stdout_partial(),
                "stderr_partial": capture.stderr_partial(),
            }),
            None => Value::Null,
        };
        // SAFETY: `out` checked non-null above.
        unsafe { json_out(out, &value) }
    })
}

/// Writes the accumulated raw output text of the current (or last)
/// run to `out` as `{"stdout":…,"stderr":…}` (chunks verbatim, ANSI
/// intact; strip with [`kestrel_tasks_strip_ansi`] for display).
/// Retained after the run finishes; reset by the next start.
///
/// # Safety
/// Same out contract as [`kestrel_task_runner_last_error`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_task_runner_output_text(
    runner: *const KestrelTaskRunner,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` writable.
        unsafe { zero_out(out) };
        // SAFETY: null handle reported by state_ref.
        let Ok(state) = (unsafe { state_ref(runner) }) else {
            return KestrelStatus::NullHandle;
        };
        let value = json!({
            "stdout": state.stdout_text,
            "stderr": state.stderr_text,
        });
        // SAFETY: `out` checked non-null above.
        unsafe { json_out(out, &value) }
    })
}

// ---------------------------------------------------------------------------
// Pure helpers (no handle).
// ---------------------------------------------------------------------------

/// Builds the run plan for the active file (issue #513, Cmd-R):
/// the compatible project plan when one exists (for a Gradle AoC
/// tree, `./gradlew run -Pday=<N>` with the day taken from the file
/// name), else the single-file plan (`java <file>`, `python3 -u
/// <file>`, compiled-language compile+run pairs, …), per
/// `kestrel-tasks`' `run_plan`. Writes the serialized `RunPlan`
/// JSON (`{"compile":{…}|null,"run":{…}}`, steps carrying
/// `label`/`program`/`args` and optional `cwd`/`env`/`stdin_file`/
/// `timeout_ms`) to `out` — feed it to
/// [`kestrel_task_runner_start_plan`], supplying the `stdin_file`
/// contents as its stdin when one is named — or JSON `null` when
/// no plan exists (unknown/binary language, Blood).
///
/// `file` (nullable) is the active editor file; with no file, only
/// a project plan anchored at `root` is considered. `line` is the
/// 1-based caret line (`-1` = none; `0` or below is
/// `InvalidArgument`). `input_mode` selects how puzzle input
/// reaches a single-file run: 0 = stdin (default), 1 = path
/// argument, 2 = none (the program/project locates
/// `inputs/dayNN.txt` itself, as Gradle AoC code does);
/// `input_override` (nullable) names the input file explicitly.
/// Existence probes (`gradlew`/`build.gradle` markers, input
/// candidates) consult `known_paths_json` when given — a JSON
/// array of path strings the shell has already confirmed (e.g.
/// from its `fs_list`/`fs_stat` round trips; entries match either
/// as written or resolved under `root` when relative) — and fall
/// back to probing the real filesystem when it is null, which is
/// only meaningful for local workspaces.
///
/// # Safety
/// `root` must be valid NUL-terminated UTF-8; `file`,
/// `input_override`, and `known_paths_json` likewise or null;
/// `out` must be writable (or null, reported).
#[no_mangle]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn kestrel_tasks_run_plan_json(
    root: *const c_char,
    file: *const c_char,
    line: i32,
    input_mode: i32,
    input_override: *const c_char,
    known_paths_json: *const c_char,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` writable.
        unsafe { zero_out(out) };
        // SAFETY: caller guarantees the string contract.
        let Ok(root) = (unsafe { required_string(root) }) else {
            return if root.is_null() {
                KestrelStatus::NullString
            } else {
                KestrelStatus::InvalidUtf8
            };
        };
        // SAFETY: caller guarantees the string contract.
        let Ok(file) = (unsafe { optional_string(file) }) else {
            return KestrelStatus::InvalidUtf8;
        };
        // SAFETY: caller guarantees the string contract.
        let Ok(input_override) = (unsafe { optional_string(input_override) }) else {
            return KestrelStatus::InvalidUtf8;
        };
        // SAFETY: caller guarantees the string contract.
        let Ok(known_paths_json) = (unsafe { optional_string(known_paths_json) }) else {
            return KestrelStatus::InvalidUtf8;
        };
        if line < -1 || line == 0 {
            return KestrelStatus::InvalidArgument;
        }
        let mode = match input_mode {
            0 => InputMode::Stdin,
            1 => InputMode::Arg,
            2 => InputMode::None,
            _ => return KestrelStatus::InvalidArgument,
        };
        let root_buf = PathBuf::from(&root);
        let known: Option<HashSet<PathBuf>> = match &known_paths_json {
            None => None,
            Some(text) => {
                let parsed: Result<Vec<String>, _> = serde_json::from_str(text);
                match parsed {
                    Ok(entries) => {
                        // Both forms (issue #721): probes are
                        // `root`-joined, so a root-relative entry
                        // (`gradlew` under root `/aoc`) matches via
                        // the joined form, while a root-prefixed
                        // entry (`aoc/gradlew` under relative root
                        // `aoc`) matches as written — per the
                        // documented either-form contract.
                        let mut set = HashSet::new();
                        for e in &entries {
                            let p = PathBuf::from(e);
                            if p.is_absolute() {
                                set.insert(p);
                            } else {
                                set.insert(root_buf.join(&p));
                                set.insert(p);
                            }
                        }
                        Some(set)
                    }
                    Err(_) => return KestrelStatus::InvalidArgument,
                }
            }
        };
        let exists = |probe: &Path| match &known {
            Some(set) => set.contains(probe),
            None => probe.exists(),
        };
        let plan = match &file {
            Some(file) => {
                let mut ctx = RunContext::new(&root_buf, PathBuf::from(file));
                if line >= 1 {
                    ctx.line = Some(line as u32);
                }
                ctx.input_mode = mode;
                ctx.input_override = input_override.as_deref().map(PathBuf::from);
                run_plan(&ctx, &exists)
            }
            None => project_plan(&root_buf, None, &exists),
        };
        let value = match &plan {
            Some(plan) => match serde_json::to_value(plan) {
                Ok(value) => value,
                Err(_) => return KestrelStatus::InvalidArgument,
            },
            None => Value::Null,
        };
        // SAFETY: `out` checked non-null above.
        unsafe { json_out(out, &value) }
    })
}

/// Names today's files and starting source for a new AoC day
/// (issue #682): writes `{"day":N,"source_path":…,"input_path":…,
/// "template":…}` to `out`, where the paths are the conventional
/// `<root>/src/main/java/DayNN.java` and `<root>/inputs/dayNN.txt`
/// (zero-padded, `NN` = `day`) and `template` is the matching
/// `DayNN.java` skeleton (public class `DayNN`, reads
/// `inputs/dayNN.txt` by default, `part1`/`part2` stubs) — the
/// "create today's file" step, previously shell-side string work.
/// `root` may be empty for root-relative paths. `day` must be
/// 1..=9999 (`InvalidArgument` otherwise, `out` zeroed).
///
/// # Safety
/// `root` must be valid NUL-terminated UTF-8; `out` must be
/// writable (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_tasks_aoc_day_json(
    root: *const c_char,
    day: i32,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` writable.
        unsafe { zero_out(out) };
        // SAFETY: caller guarantees the string contract.
        let Ok(root) = (unsafe { required_string(root) }) else {
            return if root.is_null() {
                KestrelStatus::NullString
            } else {
                KestrelStatus::InvalidUtf8
            };
        };
        if !(1..=9999).contains(&day) {
            return KestrelStatus::InvalidArgument;
        }
        let (source_path, input_path) = day_paths(std::path::Path::new(&root), day as u32);
        let value = serde_json::json!({
            "day": day,
            "source_path": source_path.to_string_lossy(),
            "input_path": input_path.to_string_lossy(),
            "template": java_day_template(day as u32),
        });
        // SAFETY: `out` checked non-null above.
        unsafe { json_out(out, &value) }
    })
}

/// Parses a `.kestrel/tasks.json` document (`text`) and writes the
/// normalized `{"version":1,"tasks":[{…spec…}]}` JSON to `out`.
/// Malformed or oversized input is `InvalidArgument` with `out`
/// zeroed. There is no handle, so no sticky error is recorded;
/// check the status.
///
/// # Safety
/// `text` must be a valid NUL-terminated string (or null,
/// reported); `out` must be writable (or null, reported).
#[no_mangle]
pub unsafe extern "C" fn kestrel_tasks_parse_file(
    text: *const c_char,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` writable.
        unsafe { zero_out(out) };
        // SAFETY: caller guarantees `text` NUL-terminated or null.
        let Ok(text) = (unsafe { required_string(text) }) else {
            return if text.is_null() {
                KestrelStatus::NullString
            } else {
                KestrelStatus::InvalidUtf8
            };
        };
        match parse_tasks_file(&text) {
            Ok(file) => {
                let value = match serde_json::to_value(&file) {
                    Ok(value) => value,
                    Err(_) => return KestrelStatus::InvalidArgument,
                };
                // SAFETY: `out` checked non-null above.
                unsafe { json_out(out, &value) }
            }
            Err(_) => KestrelStatus::InvalidArgument,
        }
    })
}

/// Parses complete output `text` for problems (all matchers) and
/// writes the JSON array (see the module docs) to `out`. For
/// streamed output the runner's problem events are the source; this
/// is for one-shot text (saved logs, pasted output).
///
/// # Safety
/// Same contract as [`kestrel_tasks_parse_file`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_tasks_parse_problems(
    text: *const c_char,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` writable.
        unsafe { zero_out(out) };
        // SAFETY: caller guarantees `text` NUL-terminated or null.
        let Ok(text) = (unsafe { required_string(text) }) else {
            return if text.is_null() {
                KestrelStatus::NullString
            } else {
                KestrelStatus::InvalidUtf8
            };
        };
        let value = problems_value(&parse_problems(&text));
        // SAFETY: `out` checked non-null above.
        unsafe { json_out(out, &value) }
    })
}

/// Writes `text` with ANSI escape sequences stripped to `out`
/// (CSI colour/cursor, OSC hyperlinks). Idempotent; never fails on
/// well-formed string input.
///
/// # Safety
/// Same contract as [`kestrel_tasks_parse_file`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_tasks_strip_ansi(
    text: *const c_char,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` writable.
        unsafe { zero_out(out) };
        // SAFETY: caller guarantees `text` NUL-terminated or null.
        let Ok(text) = (unsafe { required_string(text) }) else {
            return if text.is_null() {
                KestrelStatus::NullString
            } else {
                KestrelStatus::InvalidUtf8
            };
        };
        // SAFETY: `out` checked non-null above.
        unsafe { string_out(out, strip_ansi(&text).as_bytes()) }
    })
}

/// Parses Gradle console test events (`Day01Test > part1() PASSED`,
/// with failure detail under `FAILED` lines) in complete output
/// `text` and writes the test-results JSON (see the module docs) to
/// `out`: every test, its outcome, and failure message/`file:line`
/// where reported. Lines that are not test events are ignored, so
/// full task output can be passed verbatim.
///
/// # Safety
/// Same contract as [`kestrel_tasks_parse_file`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_tasks_parse_test_results_console(
    text: *const c_char,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` writable.
        unsafe { zero_out(out) };
        // SAFETY: caller guarantees `text` NUL-terminated or null.
        let Ok(text) = (unsafe { required_string(text) }) else {
            return if text.is_null() {
                KestrelStatus::NullString
            } else {
                KestrelStatus::InvalidUtf8
            };
        };
        let value = test_results_value(&parse_gradle_console_tests(&text));
        // SAFETY: `out` checked non-null above.
        unsafe { json_out(out, &value) }
    })
}

/// Parses one JUnit XML report (a `build/test-results/test/TEST-*.xml`
/// file's contents) and writes the test-suites JSON (see the module
/// docs) to `out`. Malformed XML is [`KestrelStatus::InvalidArgument`]
/// with `out` zeroed.
///
/// # Safety
/// Same contract as [`kestrel_tasks_parse_file`].
#[no_mangle]
pub unsafe extern "C" fn kestrel_tasks_parse_test_results_junit_xml(
    text: *const c_char,
    out: *mut KestrelString,
) -> KestrelStatus {
    guard_status(|| {
        if out.is_null() {
            return KestrelStatus::InvalidArgument;
        }
        // SAFETY: caller guarantees `out` writable.
        unsafe { zero_out(out) };
        // SAFETY: caller guarantees `text` NUL-terminated or null.
        let Ok(text) = (unsafe { required_string(text) }) else {
            return if text.is_null() {
                KestrelStatus::NullString
            } else {
                KestrelStatus::InvalidUtf8
            };
        };
        match parse_junit_xml(&text) {
            Ok(suites) => {
                let value = test_suites_value(&suites);
                // SAFETY: `out` checked non-null above.
                unsafe { json_out(out, &value) }
            }
            Err(_) => KestrelStatus::InvalidArgument,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use kestrel_remote_proto::{encode, ErrorCode};
    use std::ffi::CString;

    fn read(out: &KestrelString) -> String {
        if out.len == 0 {
            return String::new();
        }
        let bytes = unsafe { std::slice::from_raw_parts(out.ptr.cast::<u8>(), out.len) };
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    fn read_json(out: &KestrelString) -> Value {
        serde_json::from_str(&read(out)).unwrap()
    }

    fn free(out: &KestrelString) {
        // SAFETY: `out` came from a capi export above.
        assert_eq!(
            unsafe { crate::kestrel_string_free(out) },
            KestrelStatus::Ok
        );
    }

    fn new_runner() -> *mut KestrelTaskRunner {
        // SAFETY: no pointer arguments.
        unsafe { kestrel_task_runner_new() }
    }

    fn c(text: &str) -> CString {
        CString::new(text).unwrap()
    }

    /// Starts a simple echo task; returns (runner, exec id).
    fn start_echo() -> (*mut KestrelTaskRunner, u64) {
        let runner = new_runner();
        assert!(!runner.is_null());
        let mut frame = KestrelString::EMPTY;
        let mut id = 0u64;
        let status = unsafe {
            kestrel_task_runner_start_task(
                runner,
                c(r#"{"label":"Echo","command":"echo","args":["hi"]}"#).as_ptr(),
                c("/w").as_ptr(),
                std::ptr::null(),
                -1,
                1_000,
                &mut frame,
                &mut id,
            )
        };
        assert_eq!(status, KestrelStatus::Ok);
        assert!(id >= 1);
        let bytes = unsafe { std::slice::from_raw_parts(frame.ptr.cast::<u8>(), frame.len) };
        let (req, _): (Request, usize) = decode(bytes).unwrap().unwrap();
        assert_eq!(req.id(), id);
        free(&frame);
        (runner, id)
    }

    fn feed(
        runner: *mut KestrelTaskRunner,
        resp: &Response,
        now_ms: u64,
    ) -> (KestrelStatus, Value, Vec<u8>) {
        let frame = encode(resp);
        let mut frame_out = KestrelString::EMPTY;
        let mut effects = KestrelString::EMPTY;
        let status = unsafe {
            kestrel_task_runner_feed_frame(
                runner,
                frame.as_ptr(),
                frame.len(),
                now_ms,
                &mut frame_out,
                &mut effects,
            )
        };
        let effects_value = if effects.len == 0 {
            Value::Null
        } else {
            read_json(&effects)
        };
        let out_bytes = if frame_out.len == 0 {
            Vec::new()
        } else {
            unsafe { std::slice::from_raw_parts(frame_out.ptr.cast::<u8>(), frame_out.len) }
                .to_vec()
        };
        free(&frame_out);
        free(&effects);
        (status, effects_value, out_bytes)
    }

    fn drain_kinds(runner: *mut KestrelTaskRunner) -> Vec<Value> {
        let mut events = Vec::new();
        loop {
            let mut out = KestrelString::EMPTY;
            let status = unsafe { kestrel_task_runner_next_event(runner, &mut out) };
            if status == KestrelStatus::NoEvent {
                assert_eq!(out.len, 0);
                break;
            }
            assert_eq!(status, KestrelStatus::Ok);
            events.push(read_json(&out));
            free(&out);
        }
        events
    }

    #[test]
    fn lifecycle_output_problems_and_finished_summary() {
        let runner = new_runner();
        assert!(!runner.is_null());
        let mut frame = KestrelString::EMPTY;
        let mut id = 0u64;
        let status = unsafe {
            kestrel_task_runner_start_task(
                runner,
                c(r#"{"label":"Rust: Build","command":"cargo","args":["build"],"cwd":"sub","env":{"ZED":"last","ALPHA":"first"}}"#).as_ptr(),
                c("/work/app").as_ptr(),
                std::ptr::null(),
                -1,
                1_000,
                &mut frame,
                &mut id,
            )
        };
        assert_eq!(status, KestrelStatus::Ok);
        let bytes = unsafe { std::slice::from_raw_parts(frame.ptr.cast::<u8>(), frame.len) };
        let (req, _): (Request, usize) = decode(bytes).unwrap().unwrap();
        match &req {
            Request::Exec {
                program,
                args,
                cwd,
                env,
                ..
            } => {
                assert_eq!(program, "cargo");
                assert_eq!(
                    args.iter().map(String::as_str).collect::<Vec<_>>(),
                    ["build"]
                );
                assert_eq!(cwd.as_deref(), Some("/work/app/sub"));
                assert_eq!(env[0].key, "ALPHA");
                assert_eq!(env[1].key, "ZED");
            }
            other => panic!("expected Exec, got {other:?}"),
        }
        free(&frame);

        // Diagnostic split mid-line across two chunks.
        let (status, effects, _) = feed(
            runner,
            &Response::Output {
                id,
                stream: Stream::Stderr,
                data: "error[E0308]: mismatched types\n  --> src/ma".into(),
            },
            1_050,
        );
        assert_eq!(status, KestrelStatus::Ok);
        assert_eq!(effects["outcome"], "consumed");
        let (status, effects, _) = feed(
            runner,
            &Response::Output {
                id,
                stream: Stream::Stderr,
                data: "in.rs:4:13\n".into(),
            },
            1_100,
        );
        assert_eq!(status, KestrelStatus::Ok);
        assert_eq!(effects["outcome"], "consumed");

        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_task_runner_problems(runner, &mut out) },
            KestrelStatus::Ok
        );
        let problems = read_json(&out);
        free(&out);
        assert_eq!(problems.as_array().unwrap().len(), 1);
        assert_eq!(problems[0]["line"], 4);
        assert_eq!(problems[0]["col"], 13);
        assert_eq!(problems[0]["code"], "E0308");
        assert_eq!(problems[0]["severity"], "error");

        let (status, effects, _) = feed(runner, &Response::Exit { id, code: 101 }, 1_400);
        assert_eq!(status, KestrelStatus::Ok);
        assert_eq!(effects["outcome"], "finished");
        assert_eq!(effects["summary"]["label"], "Rust: Build");
        assert_eq!(effects["summary"]["exit_code"], 101);
        assert_eq!(effects["summary"]["succeeded"], false);
        assert_eq!(effects["summary"]["elapsed_ms"], 400);
        assert_eq!(effects["summary"]["line_count"], 2);

        // Retained after finish: summary + raw output text; capture gone.
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_task_runner_last_summary(runner, &mut out) },
            KestrelStatus::Ok
        );
        assert_eq!(read_json(&out)["exit_code"], 101);
        free(&out);
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_task_runner_output_text(runner, &mut out) },
            KestrelStatus::Ok
        );
        let text = read_json(&out);
        free(&out);
        assert!(text["stderr"]
            .as_str()
            .unwrap()
            .contains("src/main.rs:4:13"));
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_task_runner_capture(runner, 2_000, &mut out) },
            KestrelStatus::Ok
        );
        assert_eq!(read_json(&out), Value::Null);
        free(&out);

        // Event stream: output, output, problem, finished.
        let events = drain_kinds(runner);
        let kinds: Vec<&str> = events.iter().map(|e| e["kind"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["output", "output", "problem", "finished"]);
        assert_eq!(events[2]["problem"]["line"], 4);
        assert_eq!(events[3]["summary"]["exit_code"], 101);

        assert_eq!(
            unsafe { kestrel_task_runner_close(runner) },
            KestrelStatus::Ok
        );
    }

    #[test]
    fn foreign_and_idle_frames_are_ignored_without_events() {
        let (runner, id) = start_echo();
        let (status, effects, _) = feed(
            runner,
            &Response::Output {
                id: id + 99,
                stream: Stream::Stdout,
                data: "foreign\n".into(),
            },
            1_010,
        );
        assert_eq!(status, KestrelStatus::Ok);
        assert_eq!(effects["outcome"], "ignored");
        let (status, effects, _) = feed(runner, &Response::Ack { id: 555 }, 1_020);
        assert_eq!(status, KestrelStatus::Ok);
        assert_eq!(effects["outcome"], "ignored");

        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_task_runner_status(runner, &mut out) },
            KestrelStatus::Ok
        );
        let status_json = read_json(&out);
        free(&out);
        assert_eq!(status_json["running"], true);
        assert_eq!(status_json["active_id"], id);
        assert_eq!(status_json["queued_events"], 0);

        let (status, effects, _) = feed(runner, &Response::Exit { id, code: 0 }, 1_100);
        assert_eq!(status, KestrelStatus::Ok);
        assert_eq!(effects["outcome"], "finished");
        let events = drain_kinds(runner);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["kind"], "finished");

        // Idle feed after finish: ignored, queue stays empty.
        let (status, effects, _) = feed(
            runner,
            &Response::Output {
                id,
                stream: Stream::Stdout,
                data: "late\n".into(),
            },
            1_200,
        );
        assert_eq!(status, KestrelStatus::Ok);
        assert_eq!(effects["outcome"], "ignored");
        assert!(drain_kinds(runner).is_empty());
        assert_eq!(
            unsafe { kestrel_task_runner_close(runner) },
            KestrelStatus::Ok
        );
    }

    #[test]
    fn cancel_rerun_and_idle_frames() {
        let runner = new_runner();
        assert!(!runner.is_null());
        // Nothing run yet / idle: Ok with empty frames.
        let mut frame = KestrelString::EMPTY;
        let mut id_out = 77u64;
        assert_eq!(
            unsafe { kestrel_task_runner_rerun_last(runner, 0, &mut frame, &mut id_out) },
            KestrelStatus::Ok
        );
        assert_eq!(frame.len, 0);
        assert_eq!(id_out, 0);
        assert_eq!(
            unsafe { kestrel_task_runner_cancel(runner, &mut frame, &mut id_out) },
            KestrelStatus::Ok
        );
        assert_eq!(frame.len, 0);
        assert_eq!(id_out, 0);
        free(&frame);

        let mut frame = KestrelString::EMPTY;
        let mut exec_id = 0u64;
        assert_eq!(
            unsafe {
                kestrel_task_runner_start_task(
                    runner,
                    c(r#"{"label":"Sleep","command":"sleep","args":["60"]}"#).as_ptr(),
                    c("/w").as_ptr(),
                    std::ptr::null(),
                    -1,
                    0,
                    &mut frame,
                    &mut exec_id,
                )
            },
            KestrelStatus::Ok
        );
        free(&frame);

        // While running: rerun and re-start are refused.
        let mut frame = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_task_runner_rerun_last(runner, 10, &mut frame, std::ptr::null_mut()) },
            KestrelStatus::InvalidArgument
        );
        assert_eq!(frame.len, 0);
        free(&frame);
        let mut err = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_task_runner_last_error(runner, &mut err) },
            KestrelStatus::Ok
        );
        assert!(read(&err).contains("already in flight"), "{}", read(&err));
        free(&err);

        // Cancel frame targets the exec id with its own ack id.
        let mut frame = KestrelString::EMPTY;
        let mut cancel_id = 0u64;
        assert_eq!(
            unsafe { kestrel_task_runner_cancel(runner, &mut frame, &mut cancel_id) },
            KestrelStatus::Ok
        );
        let bytes = unsafe { std::slice::from_raw_parts(frame.ptr.cast::<u8>(), frame.len) };
        let (req, _): (Request, usize) = decode(bytes).unwrap().unwrap();
        match req {
            Request::Cancel { id, target } => {
                assert_eq!(target, exec_id);
                assert_ne!(id, exec_id);
                assert_eq!(id, cancel_id);
            }
            other => panic!("expected Cancel, got {other:?}"),
        }
        free(&frame);

        let (status, effects, _) = feed(
            runner,
            &Response::Error {
                id: exec_id,
                code: ErrorCode::Cancelled,
                message: "cancelled by client".into(),
            },
            500,
        );
        assert_eq!(status, KestrelStatus::Ok);
        assert_eq!(effects["outcome"], "finished");
        assert_eq!(effects["summary"]["outcome"]["kind"], "failed");
        assert_eq!(effects["summary"]["outcome"]["code"], "cancelled");
        assert_eq!(effects["summary"]["exit_code"], Value::Null);

        // Rerun after finish: fresh Exec frame, new id.
        let mut frame = KestrelString::EMPTY;
        let mut new_id = 0u64;
        assert_eq!(
            unsafe { kestrel_task_runner_rerun_last(runner, 600, &mut frame, &mut new_id) },
            KestrelStatus::Ok
        );
        assert!(new_id > exec_id);
        let bytes = unsafe { std::slice::from_raw_parts(frame.ptr.cast::<u8>(), frame.len) };
        let (req, _): (Request, usize) = decode(bytes).unwrap().unwrap();
        assert!(matches!(req, Request::Exec { .. }));
        free(&frame);
        assert_eq!(
            unsafe { kestrel_task_runner_close(runner) },
            KestrelStatus::Ok
        );
    }

    #[test]
    fn connection_lost_finishes_run_queues_finished_and_unblocks_rerun() {
        // #401: the shell reports a dead socket (iPad sleep) instead
        // of waiting for a terminal frame that will never arrive.
        let (runner, exec_id) = start_echo();
        let mut effects = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_task_runner_connection_lost(
                    runner,
                    c("socket closed after sleep").as_ptr(),
                    5_000,
                    &mut effects,
                )
            },
            KestrelStatus::Ok
        );
        let parsed = read_json(&effects);
        free(&effects);
        let effects = parsed;
        assert_eq!(effects["outcome"], "finished");
        assert_eq!(effects["summary"]["outcome"]["kind"], "failed");
        assert_eq!(effects["summary"]["outcome"]["code"], "io");
        assert_eq!(
            effects["summary"]["outcome"]["message"],
            "socket closed after sleep"
        );
        assert_eq!(effects["summary"]["exit_code"], Value::Null);
        assert_eq!(effects["summary"]["elapsed_ms"], 4_000);

        // The finished event is queued like a daemon terminal frame.
        let events = drain_kinds(runner);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["kind"], "finished");
        assert_eq!(events[0]["summary"]["outcome"]["code"], "io");

        // Idle now: a second report is a no-op with idle effects,
        // and rerun is unblocked (previously: AlreadyRunning forever).
        let mut effects = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_task_runner_connection_lost(runner, std::ptr::null(), 6_000, &mut effects)
            },
            KestrelStatus::Ok
        );
        let parsed = read_json(&effects);
        free(&effects);
        let effects = parsed;
        assert_eq!(effects["outcome"], "idle");
        assert_eq!(effects["summary"], Value::Null);
        assert!(drain_kinds(runner).is_empty());

        let mut frame = KestrelString::EMPTY;
        let mut new_id = 0u64;
        assert_eq!(
            unsafe { kestrel_task_runner_rerun_last(runner, 7_000, &mut frame, &mut new_id) },
            KestrelStatus::Ok
        );
        assert!(new_id > exec_id);
        free(&frame);
        assert_eq!(
            unsafe { kestrel_task_runner_close(runner) },
            KestrelStatus::Ok
        );
    }

    #[test]
    fn connection_lost_validation_and_default_message() {
        let runner = new_runner();
        // Null effects out: InvalidArgument, nothing consumed.
        assert_eq!(
            unsafe {
                kestrel_task_runner_connection_lost(
                    runner,
                    std::ptr::null(),
                    0,
                    std::ptr::null_mut(),
                )
            },
            KestrelStatus::InvalidArgument
        );
        // Null handle with a valid out: NullHandle, out zeroed.
        let mut effects = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_task_runner_connection_lost(
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    0,
                    &mut effects,
                )
            },
            KestrelStatus::NullHandle
        );
        assert_eq!(effects.len, 0);

        // Null message on an idle runner: idle effects, no events.
        assert_eq!(
            unsafe {
                kestrel_task_runner_connection_lost(runner, std::ptr::null(), 0, &mut effects)
            },
            KestrelStatus::Ok
        );
        free(&effects);

        // Null message on a running runner: clear built-in default.
        let mut frame = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_task_runner_start_task(
                    runner,
                    c(r#"{"label":"Echo","command":"echo"}"#).as_ptr(),
                    c("/w").as_ptr(),
                    std::ptr::null(),
                    -1,
                    100,
                    &mut frame,
                    std::ptr::null_mut(),
                )
            },
            KestrelStatus::Ok
        );
        free(&frame);
        let mut effects = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_task_runner_connection_lost(runner, std::ptr::null(), 200, &mut effects)
            },
            KestrelStatus::Ok
        );
        let parsed = read_json(&effects);
        free(&effects);
        let effects = parsed;
        let message = effects["summary"]["outcome"]["message"].as_str().unwrap();
        assert!(
            message.contains("connection") && message.contains("lost"),
            "default message names the drop: {message:?}"
        );
        assert_eq!(
            unsafe { kestrel_task_runner_close(runner) },
            KestrelStatus::Ok
        );
    }

    #[test]
    fn expansion_variables_and_start_validation_errors() {
        let runner = new_runner();
        assert!(!runner.is_null());
        let spec =
            c(r#"{"label":"Run","command":"python3","args":["$FILE","$LINE","$ROOT","$NOPE"]}"#);
        let mut frame = KestrelString::EMPTY;
        let mut exec_id = 0u64;
        assert_eq!(
            unsafe {
                kestrel_task_runner_start_task(
                    runner,
                    spec.as_ptr(),
                    c("/w").as_ptr(),
                    c("day01.py").as_ptr(),
                    7,
                    100,
                    &mut frame,
                    &mut exec_id,
                )
            },
            KestrelStatus::Ok
        );
        let bytes = unsafe { std::slice::from_raw_parts(frame.ptr.cast::<u8>(), frame.len) };
        let (req, _): (Request, usize) = decode(bytes).unwrap().unwrap();
        match req {
            Request::Exec { args, .. } => {
                assert_eq!(
                    args.iter().map(String::as_str).collect::<Vec<_>>(),
                    ["day01.py", "7", "/w", "$NOPE"]
                );
            }
            other => panic!("expected Exec, got {other:?}"),
        }
        free(&frame);
        // Finish it so the errors below start from idle.
        let mut frame = KestrelString::EMPTY;
        let mut cancel_id = 0u64;
        assert_eq!(
            unsafe { kestrel_task_runner_cancel(runner, &mut frame, &mut cancel_id) },
            KestrelStatus::Ok
        );
        free(&frame);
        let (status, _, _) = feed(
            runner,
            &Response::Exit {
                id: exec_id,
                code: 0,
            },
            200,
        );
        assert_eq!(status, KestrelStatus::Ok);

        // Null spec string.
        let mut frame = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_task_runner_start_task(
                    runner,
                    std::ptr::null(),
                    c("/w").as_ptr(),
                    std::ptr::null(),
                    -1,
                    300,
                    &mut frame,
                    std::ptr::null_mut(),
                )
            },
            KestrelStatus::NullString
        );
        assert_eq!(frame.len, 0);
        free(&frame);

        // Invalid UTF-8 spec.
        let bad: Vec<u8> = vec![0xff, 0x00];
        let mut frame = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_task_runner_start_task(
                    runner,
                    bad.as_ptr().cast(),
                    c("/w").as_ptr(),
                    std::ptr::null(),
                    -1,
                    300,
                    &mut frame,
                    std::ptr::null_mut(),
                )
            },
            KestrelStatus::InvalidUtf8
        );
        free(&frame);

        // Malformed JSON, bad line values, empty command: InvalidArgument.
        for (spec_text, line) in [
            ("not json", -1),
            (r#"{"label":"X","command":"echo"}"#, -2),
            (r#"{"label":"X","command":"echo"}"#, 0),
            (r#"{"label":"X","command":""}"#, -1),
        ] {
            let mut frame = KestrelString::EMPTY;
            assert_eq!(
                unsafe {
                    kestrel_task_runner_start_task(
                        runner,
                        c(spec_text).as_ptr(),
                        c("/w").as_ptr(),
                        std::ptr::null(),
                        line,
                        300,
                        &mut frame,
                        std::ptr::null_mut(),
                    )
                },
                KestrelStatus::InvalidArgument,
                "spec={spec_text} line={line}"
            );
            assert_eq!(frame.len, 0);
            free(&frame);
        }

        // Null frame_out is refused before anything starts.
        assert_eq!(
            unsafe {
                kestrel_task_runner_start_task(
                    runner,
                    c(r#"{"label":"X","command":"echo"}"#).as_ptr(),
                    c("/w").as_ptr(),
                    std::ptr::null(),
                    -1,
                    300,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            },
            KestrelStatus::InvalidArgument
        );
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_task_runner_status(runner, &mut out) },
            KestrelStatus::Ok
        );
        assert_eq!(read_json(&out)["running"], false, "no failed start may run");
        free(&out);
        assert_eq!(
            unsafe { kestrel_task_runner_close(runner) },
            KestrelStatus::Ok
        );
    }

    #[test]
    fn start_task_errors_zero_id_out() {
        // Regression (#267): start_task must zero id_out on error,
        // like rerun_last/cancel already do.
        let runner = new_runner();
        for spec_text in ["not json", r#"{"label":"X","command":""}"#] {
            let mut frame = KestrelString::EMPTY;
            let mut id = 4242u64;
            assert_eq!(
                unsafe {
                    kestrel_task_runner_start_task(
                        runner,
                        c(spec_text).as_ptr(),
                        c("/w").as_ptr(),
                        std::ptr::null(),
                        -1,
                        300,
                        &mut frame,
                        &mut id,
                    )
                },
                KestrelStatus::InvalidArgument,
                "spec={spec_text}"
            );
            assert_eq!(id, 0, "spec={spec_text}");
            assert_eq!(frame.len, 0);
            free(&frame);
        }
        // Null handle: id_out still zeroed.
        let mut frame = KestrelString::EMPTY;
        let mut id = 4242u64;
        assert_eq!(
            unsafe {
                kestrel_task_runner_start_task(
                    std::ptr::null_mut(),
                    c(r#"{"label":"X","command":"echo"}"#).as_ptr(),
                    c("/w").as_ptr(),
                    std::ptr::null(),
                    -1,
                    300,
                    &mut frame,
                    &mut id,
                )
            },
            KestrelStatus::NullHandle
        );
        assert_eq!(id, 0);
        free(&frame);
        assert_eq!(
            unsafe { kestrel_task_runner_close(runner) },
            KestrelStatus::Ok
        );
    }

    fn run_plan_json(
        root: &str,
        file: Option<&str>,
        line: i32,
        input_mode: i32,
        known_paths_json: Option<&str>,
    ) -> (KestrelStatus, Value) {
        let file_c = file.map(c);
        let known_c = known_paths_json.map(c);
        let mut out = KestrelString::EMPTY;
        let st = unsafe {
            kestrel_tasks_run_plan_json(
                c(root).as_ptr(),
                file_c.as_ref().map_or(std::ptr::null(), |f| f.as_ptr()),
                line,
                input_mode,
                std::ptr::null(),
                known_c.as_ref().map_or(std::ptr::null(), |f| f.as_ptr()),
                &mut out,
            )
        };
        let value = if out.len == 0 {
            Value::Null
        } else {
            read_json(&out)
        };
        free(&out);
        (st, value)
    }

    #[test]
    fn run_plan_json_gradle_single_file_and_validation() {
        // Gradle project wins: -Pday derived from Day15.java, no
        // stdin attached in mode None even when the input exists.
        // Known paths resolve under the root when relative…
        let (st, plan) = run_plan_json(
            "/aoc",
            Some("/aoc/src/main/java/Day15.java"),
            -1,
            2,
            Some(r#"["gradlew","build.gradle","inputs/day15.txt"]"#),
        );
        assert_eq!(st, KestrelStatus::Ok);
        assert_eq!(plan["run"]["program"], "./gradlew");
        assert_eq!(plan["run"]["args"], json!(["run", "-Pday=15"]));
        assert_eq!(plan["compile"], Value::Null);
        assert_eq!(plan["run"]["stdin_file"], Value::Null);
        assert_eq!(plan["run"]["cwd"], "/aoc");

        // A flat-layout test file keeps its day (issue #591):
        // src/test/java/Day15Test.java plans -Pday=15, not a bare run.
        let (st, plan) = run_plan_json(
            "/aoc",
            Some("/aoc/src/test/java/Day15Test.java"),
            -1,
            2,
            Some(r#"["gradlew","build.gradle"]"#),
        );
        assert_eq!(st, KestrelStatus::Ok);
        assert_eq!(plan["run"]["args"], json!(["run", "-Pday=15"]));

        // …and absolute known paths match too (fs_stat-shaped).
        let (st, plan) = run_plan_json(
            "/aoc",
            Some("/aoc/src/main/java/Day15.java"),
            -1,
            2,
            Some(r#"["/aoc/gradlew","/aoc/build.gradle.kts"]"#),
        );
        assert_eq!(st, KestrelStatus::Ok);
        assert_eq!(plan["run"]["program"], "./gradlew");

        // No Gradle markers: single-file java plan; Stdin mode
        // attaches the resolved inputs/day15.txt as stdin_file.
        let (st, plan) = run_plan_json(
            "/aoc",
            Some("/aoc/src/main/java/Day15.java"),
            -1,
            0,
            Some(r#"["inputs/day15.txt"]"#),
        );
        assert_eq!(st, KestrelStatus::Ok);
        assert_eq!(plan["run"]["program"], "java");
        assert_eq!(
            plan["run"]["args"],
            json!(["/aoc/src/main/java/Day15.java"])
        );
        assert_eq!(plan["run"]["stdin_file"], "/aoc/inputs/day15.txt");

        // Arg mode appends the input path instead of stdin_file.
        let (st, plan) = run_plan_json(
            "/aoc",
            Some("/aoc/src/main/java/Day15.java"),
            -1,
            1,
            Some(r#"["inputs/day15.txt"]"#),
        );
        assert_eq!(st, KestrelStatus::Ok);
        assert_eq!(plan["run"]["args"][1], "/aoc/inputs/day15.txt");
        assert_eq!(plan["run"]["stdin_file"], Value::Null);

        // Unknown extension: JSON null, still Ok.
        let (st, plan) = run_plan_json("/aoc", Some("/aoc/x.blood"), -1, 0, Some("[]"));
        assert_eq!(st, KestrelStatus::Ok);
        assert_eq!(plan, Value::Null);

        // Validation: bad line / mode / known-paths JSON zero the out.
        for (line, mode, known) in [
            (0, 0, Some("[]")),
            (-2, 0, Some("[]")),
            (-1, 3, Some("[]")),
            (-1, 0, Some("{oops")),
            (-1, 0, Some(r#"{"a":1}"#)),
        ] {
            let (st, _) = run_plan_json("/aoc", Some("/aoc/Day15.java"), line, mode, known);
            assert_eq!(
                st,
                KestrelStatus::InvalidArgument,
                "line={line} mode={mode} known={known:?}"
            );
        }
        let mut out = KestrelString {
            ptr: b"x".as_ptr().cast(),
            len: 9,
        };
        assert_eq!(
            unsafe {
                kestrel_tasks_run_plan_json(
                    std::ptr::null(),
                    c("/aoc/Day15.java").as_ptr(),
                    -1,
                    0,
                    std::ptr::null(),
                    std::ptr::null(),
                    &mut out,
                )
            },
            KestrelStatus::NullString
        );
        assert!(out.ptr.is_null() && out.len == 0);
        assert_eq!(
            unsafe {
                kestrel_tasks_run_plan_json(
                    c("/aoc").as_ptr(),
                    std::ptr::null(),
                    -1,
                    0,
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null_mut(),
                )
            },
            KestrelStatus::InvalidArgument
        );
    }

    #[test]
    fn run_plan_json_single_marker_and_active_input() {
        // Issue #593: a lone gradlew (no build script in the known set)
        // still plans Gradle instead of degrading to `java <file>`.
        let (st, plan) = run_plan_json(
            "/aoc",
            Some("/aoc/src/main/java/Day15.java"),
            -1,
            2,
            Some(r#"["gradlew"]"#),
        );
        assert_eq!(st, KestrelStatus::Ok);
        assert_eq!(plan["run"]["program"], "./gradlew");
        assert_eq!(plan["run"]["args"], json!(["run", "-Pday=15"]));

        // Cmd-R with the puzzle input itself active runs its day.
        let (st, plan) = run_plan_json(
            "/aoc",
            Some("/aoc/inputs/day15.txt"),
            -1,
            0,
            Some(r#"["build.gradle"]"#),
        );
        assert_eq!(st, KestrelStatus::Ok);
        assert_eq!(plan["run"]["program"], "./gradlew");
        assert_eq!(plan["run"]["args"], json!(["run", "-Pday=15"]));
    }

    fn aoc_day_json(root: &str, day: i32) -> (KestrelStatus, Value, KestrelString) {
        let mut out = KestrelString::EMPTY;
        let st = unsafe { kestrel_tasks_aoc_day_json(c(root).as_ptr(), day, &mut out) };
        let value = if out.len == 0 {
            Value::Null
        } else {
            read_json(&out)
        };
        (st, value, out)
    }

    #[test]
    fn aoc_day_json_names_today_and_validates() {
        // Issue #682: one call names the new day's source/input
        // paths and carries the Day15 skeleton for fs_write.
        let (st, day, out) = aoc_day_json("/aoc", 15);
        assert_eq!(st, KestrelStatus::Ok);
        assert_eq!(day["day"], 15);
        assert_eq!(day["source_path"], "/aoc/src/main/java/Day15.java");
        assert_eq!(day["input_path"], "/aoc/inputs/day15.txt");
        let template = day["template"].as_str().expect("template string");
        assert!(
            template.contains("public final class Day15 {"),
            "{template}"
        );
        assert!(
            template.contains("Path.of(\"inputs/day15.txt\")"),
            "{template}"
        );
        free(&out);

        // Zero-padded single-digit days and a relative root.
        let (st, day, out) = aoc_day_json("", 1);
        assert_eq!(st, KestrelStatus::Ok);
        assert_eq!(day["source_path"], "src/main/java/Day01.java");
        assert_eq!(day["input_path"], "inputs/day01.txt");
        assert!(day["template"]
            .as_str()
            .unwrap()
            .contains("public final class Day01 {"));
        free(&out);

        // Out-of-range days and a null root report and zero `out`.
        for bad_day in [0, -1, 10_000] {
            let (st, value, out) = aoc_day_json("/aoc", bad_day);
            assert_eq!(st, KestrelStatus::InvalidArgument, "day {bad_day}");
            assert_eq!(value, Value::Null);
            assert_eq!(out.len, 0, "day {bad_day}: out zeroed on error");
            free(&out);
        }
        let mut out = KestrelString::EMPTY;
        let st = unsafe { kestrel_tasks_aoc_day_json(std::ptr::null(), 15, &mut out) };
        assert_eq!(st, KestrelStatus::NullString);
        assert_eq!(out.len, 0);
        free(&out);
        let st =
            unsafe { kestrel_tasks_aoc_day_json(c("/aoc").as_ptr(), 15, std::ptr::null_mut()) };
        assert_eq!(st, KestrelStatus::InvalidArgument);
    }

    #[test]
    fn run_plan_json_known_paths_match_as_written_or_root_joined() {
        // Issue #721: relative entries match probes either as
        // written or resolved under the root (the documented
        // contract). Root-prefixed entries under a relative root
        // match as written; plain entries match root-joined.
        let (st, plan) = run_plan_json(
            "aoc",
            Some("src/main/java/Day15.java"),
            -1,
            2,
            Some(r#"["aoc/gradlew"]"#),
        );
        assert_eq!(st, KestrelStatus::Ok);
        assert_eq!(plan["run"]["program"], "./gradlew", "{plan}");
        assert_eq!(plan["run"]["args"], json!(["run", "-Pday=15"]));

        let (st, plan) = run_plan_json(
            "aoc",
            Some("src/main/java/Day15.java"),
            -1,
            2,
            Some(r#"["gradlew"]"#),
        );
        assert_eq!(st, KestrelStatus::Ok);
        assert_eq!(plan["run"]["program"], "./gradlew", "{plan}");

        // Absolute entries are unaffected, and an unrelated
        // relative entry still does not invent a Gradle project.
        let (st, plan) = run_plan_json(
            "/aoc",
            Some("/aoc/src/main/java/Day15.java"),
            -1,
            2,
            Some(r#"["/aoc/gradlew"]"#),
        );
        assert_eq!(st, KestrelStatus::Ok);
        assert_eq!(plan["run"]["program"], "./gradlew", "{plan}");

        let (st, plan) = run_plan_json(
            "aoc",
            Some("src/main/java/Day15.java"),
            -1,
            2,
            Some(r#"["other/gradlew"]"#),
        );
        assert_eq!(st, KestrelStatus::Ok);
        assert_eq!(plan["run"]["program"], "java", "{plan}");
    }

    #[test]
    fn start_plan_runs_validates_stdin_and_chains_compile() {
        let runner = new_runner();
        assert!(!runner.is_null());

        // stdin_file named but no stdin supplied: refused, named.
        let mut frame = KestrelString::EMPTY;
        let mut id = 0u64;
        let plan = r#"{"compile":null,"run":{"label":"Java","program":"java","args":["Day15.java"],"stdin_file":"/aoc/inputs/day15.txt"}}"#;
        assert_eq!(
            unsafe {
                kestrel_task_runner_start_plan(
                    runner,
                    c(plan).as_ptr(),
                    std::ptr::null(),
                    100,
                    &mut frame,
                    &mut id,
                )
            },
            KestrelStatus::InvalidArgument
        );
        assert_eq!(frame.len, 0);
        assert_eq!(id, 0);
        free(&frame);
        let mut err = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_task_runner_last_error(runner, &mut err) },
            KestrelStatus::Ok
        );
        assert!(read(&err).contains("stdin"), "{}", read(&err));
        free(&err);

        // With stdin: the Exec frame carries it.
        let mut frame = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_task_runner_start_plan(
                    runner,
                    c(plan).as_ptr(),
                    c("42\n").as_ptr(),
                    100,
                    &mut frame,
                    &mut id,
                )
            },
            KestrelStatus::Ok
        );
        let bytes = unsafe { std::slice::from_raw_parts(frame.ptr.cast::<u8>(), frame.len) };
        let (req, _): (Request, usize) = decode(bytes).unwrap().unwrap();
        match req {
            Request::Exec { program, stdin, .. } => {
                assert_eq!(program, "java");
                assert_eq!(stdin.as_deref(), Some("42\n"));
            }
            other => panic!("expected Exec, got {other:?}"),
        }
        free(&frame);
        let (status, effects, _) = feed(runner, &Response::Exit { id, code: 0 }, 200);
        assert_eq!(status, KestrelStatus::Ok);
        assert_eq!(effects["outcome"], "finished");

        // Compile+run plan: compile frame first, `next` chains run.
        let plan = r#"{"compile":{"label":"Build","program":"cc","args":["-c","x.c"]},"run":{"label":"Run","program":"./x","args":[]}}"#;
        let mut frame = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_task_runner_start_plan(
                    runner,
                    c(plan).as_ptr(),
                    std::ptr::null(),
                    300,
                    &mut frame,
                    &mut id,
                )
            },
            KestrelStatus::Ok
        );
        let bytes = unsafe { std::slice::from_raw_parts(frame.ptr.cast::<u8>(), frame.len) };
        let (req, _): (Request, usize) = decode(bytes).unwrap().unwrap();
        assert!(matches!(req, Request::Exec { ref program, .. } if program == "cc"));
        free(&frame);
        let (status, effects, next_frame) = feed(runner, &Response::Exit { id, code: 0 }, 400);
        assert_eq!(status, KestrelStatus::Ok);
        assert_eq!(effects["outcome"], "next");
        let (req, _): (Request, usize) = decode(&next_frame).unwrap().unwrap();
        assert!(matches!(req, Request::Exec { ref program, .. } if program == "./x"));

        // Malformed / null plans and while-running starts refuse.
        assert_eq!(
            unsafe {
                kestrel_task_runner_start_plan(
                    runner,
                    c("{oops").as_ptr(),
                    std::ptr::null(),
                    500,
                    &mut frame,
                    &mut id,
                )
            },
            KestrelStatus::InvalidArgument
        );
        free(&frame);
        assert_eq!(id, 0);
        assert_eq!(
            unsafe {
                kestrel_task_runner_start_plan(
                    runner,
                    std::ptr::null(),
                    std::ptr::null(),
                    500,
                    &mut frame,
                    &mut id,
                )
            },
            KestrelStatus::NullString
        );
        free(&frame);
        assert_eq!(
            unsafe { kestrel_task_runner_close(runner) },
            KestrelStatus::Ok
        );
    }

    #[test]
    fn feed_frame_validation_errors_zero_outs() {
        let (runner, id) = start_echo();
        let good = encode(&Response::Exit { id, code: 0 });

        // Null frame_out / effects_out: refused before consuming.
        let mut effects = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_task_runner_feed_frame(
                    runner,
                    good.as_ptr(),
                    good.len(),
                    1_100,
                    std::ptr::null_mut(),
                    &mut effects,
                )
            },
            KestrelStatus::InvalidArgument
        );
        free(&effects);

        // Empty / null bytes.
        for (ptr, len) in [(good.as_ptr(), 0), (std::ptr::null(), 3usize)] {
            let mut frame_out = KestrelString::EMPTY;
            let mut effects = KestrelString::EMPTY;
            assert_eq!(
                unsafe {
                    kestrel_task_runner_feed_frame(
                        runner,
                        ptr,
                        len,
                        1_100,
                        &mut frame_out,
                        &mut effects,
                    )
                },
                KestrelStatus::InvalidArgument
            );
            assert_eq!(frame_out.len, 0);
            assert_eq!(effects.len, 0);
            free(&frame_out);
            free(&effects);
        }

        // Garbage, truncated, and trailing-byte frames.
        let garbage = b"not a frame at all".to_vec();
        let truncated = good[..good.len() - 2].to_vec();
        let mut trailing = good.clone();
        trailing.push(b'x');
        for bad in [garbage, truncated, trailing] {
            let mut frame_out = KestrelString::EMPTY;
            let mut effects = KestrelString::EMPTY;
            assert_eq!(
                unsafe {
                    kestrel_task_runner_feed_frame(
                        runner,
                        bad.as_ptr(),
                        bad.len(),
                        1_100,
                        &mut frame_out,
                        &mut effects,
                    )
                },
                KestrelStatus::InvalidArgument
            );
            assert_eq!(frame_out.len, 0);
            assert_eq!(effects.len, 0);
            free(&frame_out);
            free(&effects);
        }

        // The run survived every rejected frame.
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_task_runner_status(runner, &mut out) },
            KestrelStatus::Ok
        );
        assert_eq!(read_json(&out)["running"], true);
        free(&out);

        // Null handle.
        let mut frame_out = KestrelString::EMPTY;
        let mut effects = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_task_runner_feed_frame(
                    std::ptr::null_mut(),
                    good.as_ptr(),
                    good.len(),
                    1_100,
                    &mut frame_out,
                    &mut effects,
                )
            },
            KestrelStatus::NullHandle
        );
        free(&frame_out);
        free(&effects);
        assert_eq!(
            unsafe { kestrel_task_runner_close(runner) },
            KestrelStatus::Ok
        );
        assert_eq!(
            unsafe { kestrel_task_runner_close(std::ptr::null_mut()) },
            KestrelStatus::Ok
        );
    }

    unsafe extern "C" fn record_event(user_data: *mut c_void, ptr: *const u8, len: usize) {
        let recorded = unsafe { &mut *(user_data.cast::<Vec<String>>()) };
        let bytes = unsafe { std::slice::from_raw_parts(ptr, len) };
        recorded.push(String::from_utf8_lossy(bytes).into_owned());
    }

    #[test]
    fn synchronous_callback_receives_same_events_as_queue() {
        let (runner, id) = start_echo();
        let mut recorded: Vec<String> = Vec::new();
        assert_eq!(
            unsafe {
                kestrel_task_runner_set_event_callback(
                    runner,
                    Some(record_event),
                    (&mut recorded as *mut Vec<String>).cast(),
                )
            },
            KestrelStatus::Ok
        );
        let (status, _, _) = feed(
            runner,
            &Response::Output {
                id,
                stream: Stream::Stdout,
                data: "answer 42\n".into(),
            },
            1_050,
        );
        assert_eq!(status, KestrelStatus::Ok);
        let (status, _, _) = feed(runner, &Response::Exit { id, code: 0 }, 1_100);
        assert_eq!(status, KestrelStatus::Ok);

        assert_eq!(recorded.len(), 2);
        let kinds: Vec<String> = recorded
            .iter()
            .map(|e| {
                serde_json::from_str::<Value>(e).unwrap()["kind"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect();
        assert_eq!(
            kinds.iter().map(String::as_str).collect::<Vec<_>>(),
            ["output", "finished"]
        );
        assert!(recorded[0].contains("answer 42"));

        // The queue holds the same events for pollers.
        let events = drain_kinds(runner);
        assert_eq!(events.len(), recorded.len());
        for (queued, recorded_event) in events.iter().zip(&recorded) {
            assert_eq!(
                serde_json::to_string(queued).unwrap(),
                *recorded_event,
                "callback and queue must carry identical JSON"
            );
        }
        assert_eq!(
            unsafe { kestrel_task_runner_close(runner) },
            KestrelStatus::Ok
        );
    }

    #[test]
    fn capture_while_running_reports_lines_and_partials() {
        let (runner, id) = start_echo();
        let (status, _, _) = feed(
            runner,
            &Response::Output {
                id,
                stream: Stream::Stdout,
                data: "hello\nwor".into(),
            },
            1_050,
        );
        assert_eq!(status, KestrelStatus::Ok);
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_task_runner_capture(runner, 1_250, &mut out) },
            KestrelStatus::Ok
        );
        let capture = read_json(&out);
        free(&out);
        assert_eq!(capture["elapsed_ms"], 250);
        assert_eq!(capture["line_count"], 1);
        assert_eq!(capture["stdout_lines"], json!(["hello"]));
        assert_eq!(capture["stdout_partial"], "wor");
        assert!(capture["summary"].as_str().unwrap().starts_with("running"));

        assert_eq!(
            unsafe { kestrel_task_runner_close(runner) },
            KestrelStatus::Ok
        );
    }

    #[test]
    fn pure_helpers_parse_file_problems_and_strip_ansi() {
        // Object form.
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_tasks_parse_file(
                    c(r#"{"version":1,"tasks":[{"label":"Run","command":"python3","args":["$FILE"],"group":"run"}]}"#)
                        .as_ptr(),
                    &mut out,
                )
            },
            KestrelStatus::Ok
        );
        let file = read_json(&out);
        free(&out);
        assert_eq!(file["version"], 1);
        assert_eq!(file["tasks"][0]["label"], "Run");
        assert_eq!(file["tasks"][0]["group"], "run");

        // Bare array form.
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_tasks_parse_file(
                    c(r#"[{"label":"Build","command":"cargo"}]"#).as_ptr(),
                    &mut out,
                )
            },
            KestrelStatus::Ok
        );
        assert_eq!(read_json(&out)["tasks"][0]["command"], "cargo");
        free(&out);

        // Malformed + null.
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_tasks_parse_file(c("{oops").as_ptr(), &mut out) },
            KestrelStatus::InvalidArgument
        );
        assert_eq!(out.len, 0);
        free(&out);
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_tasks_parse_file(std::ptr::null(), &mut out) },
            KestrelStatus::NullString
        );
        free(&out);

        // One-shot problem parsing (tsc shape).
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_tasks_parse_problems(
                    c("src/main.ts(3,5): error TS2322: bad type\n").as_ptr(),
                    &mut out,
                )
            },
            KestrelStatus::Ok
        );
        let problems = read_json(&out);
        free(&out);
        assert_eq!(problems[0]["code"], "TS2322");
        assert_eq!(problems[0]["kind"], "tsc");
        assert_eq!(problems[0]["file"], "src/main.ts");

        // ANSI stripping.
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe {
                kestrel_tasks_strip_ansi(c("\u{1b}[31merror\u{1b}[0m: boom").as_ptr(), &mut out)
            },
            KestrelStatus::Ok
        );
        assert_eq!(read(&out), "error: boom");
        free(&out);
    }

    #[test]
    fn test_results_console_json_and_errors() {
        let console = "\
> Task :test
Day01Test > part1() PASSED
Day01Test > part2() FAILED
    org.opentest4j.AssertionFailedError: expected: <42> but was: <41>
        at aoc.day01.Day01Test.part2(Day01Test.java:57)

BUILD FAILED in 2s
";
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_tasks_parse_test_results_console(c(console).as_ptr(), &mut out) },
            KestrelStatus::Ok
        );
        let value = read_json(&out);
        free(&out);
        assert_eq!(value["total"], 2);
        assert_eq!(value["passed"], 1);
        assert_eq!(value["failed"], 1);
        assert_eq!(value["error"], 0);
        assert_eq!(value["results"][0]["outcome"], "passed");
        assert_eq!(value["results"][0]["class_name"], "Day01Test");
        assert_eq!(value["results"][0]["failure"], Value::Null);
        let failure = &value["results"][1]["failure"];
        assert_eq!(failure["file"], "Day01Test.java");
        assert_eq!(failure["line"], 57);
        assert_eq!(failure["type"], "org.opentest4j.AssertionFailedError");

        // Error paths zero the out-param.
        let mut out = KestrelString {
            ptr: b"stale!".as_ptr().cast(),
            len: 99,
        };
        assert_eq!(
            unsafe { kestrel_tasks_parse_test_results_console(std::ptr::null(), &mut out) },
            KestrelStatus::NullString
        );
        assert!(out.ptr.is_null() && out.len == 0);
        let invalid: [u8; 2] = [0xFF, 0x00];
        assert_eq!(
            unsafe { kestrel_tasks_parse_test_results_console(invalid.as_ptr().cast(), &mut out) },
            KestrelStatus::InvalidUtf8
        );
        assert!(out.ptr.is_null() && out.len == 0);
        assert_eq!(
            unsafe {
                kestrel_tasks_parse_test_results_console(c("x").as_ptr(), std::ptr::null_mut())
            },
            KestrelStatus::InvalidArgument
        );
    }

    #[test]
    fn test_results_junit_xml_json_and_errors() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuite name="aoc.day01.Day01Test" tests="2" time="0.42">
  <testcase name="part1()" classname="aoc.day01.Day01Test" time="0.01"/>
  <testcase name="part2()" classname="aoc.day01.Day01Test" time="0.02">
    <failure message="expected: &lt;42&gt; but was: &lt;41&gt;" type="org.opentest4j.AssertionFailedError">org.opentest4j.AssertionFailedError: expected: &lt;42&gt; but was: &lt;41&gt;
	at aoc.day01.Day01Test.part2(Day01Test.java:57)
</failure>
  </testcase>
</testsuite>
"#;
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            unsafe { kestrel_tasks_parse_test_results_junit_xml(c(xml).as_ptr(), &mut out) },
            KestrelStatus::Ok
        );
        let value = read_json(&out);
        free(&out);
        assert_eq!(value["total"], 2);
        assert_eq!(value["failed"], 1);
        let suite = &value["suites"][0];
        assert_eq!(suite["name"], "aoc.day01.Day01Test");
        assert_eq!(suite["passed"], 1);
        assert_eq!(suite["results"][0]["duration_secs"], 0.01);
        let failure = &suite["results"][1]["failure"];
        assert_eq!(failure["message"], "expected: <42> but was: <41>");
        assert_eq!(failure["file"], "Day01Test.java");
        assert_eq!(failure["line"], 57);

        // Malformed XML: InvalidArgument, out zeroed.
        let mut out = KestrelString {
            ptr: b"stale!".as_ptr().cast(),
            len: 99,
        };
        assert_eq!(
            unsafe {
                kestrel_tasks_parse_test_results_junit_xml(c("<testsuite>").as_ptr(), &mut out)
            },
            KestrelStatus::InvalidArgument
        );
        assert!(out.ptr.is_null() && out.len == 0);
        assert_eq!(
            unsafe { kestrel_tasks_parse_test_results_junit_xml(std::ptr::null(), &mut out) },
            KestrelStatus::NullString
        );
    }
}
