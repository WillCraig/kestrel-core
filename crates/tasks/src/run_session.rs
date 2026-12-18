//! Client-side capture of one remote run: streamed stdout/stderr,
//! exit/error outcome, and elapsed time measured between sending the
//! request and receiving its terminal frame.
//!
//! Timing is deliberately client-side (the iPad measures from `Exec`
//! send to terminal `Exit`/`Error`): that is the latency the user
//! feels, and it needs no daemon clock agreement, so protocol v1's
//! `Exit` stays unchanged. All timestamps are injected monotonic
//! milliseconds — this module never reads a clock, which keeps tests
//! deterministic and lets the shell supply `Instant`-based values.
//!
//! Frames for other request ids, and any frame after the terminal one,
//! are ignored: streamed transports interleave runs, and a late chunk
//! must never resurrect a finished capture.
//!
//! # Example
//!
//! ```
//! use kestrel_remote_proto::{Response, Stream};
//! use kestrel_tasks::run_session::RunCapture;
//!
//! let mut cap = RunCapture::new(7, 1_000, 100);
//! assert!(cap.apply(
//!     &Response::Output {
//!         id: 7,
//!         stream: Stream::Stdout,
//!         data: "Part 1: 42\n".into(),
//!     },
//!     1_100,
//! ));
//! cap.apply(&Response::Exit { id: 7, code: 0 }, 2_250);
//! assert_eq!(cap.elapsed_ms(9_999), 1_250);
//! assert_eq!(cap.summary(9_999), "exit 0 · 1.25s · 1 line");
//! ```

use kestrel_remote_proto::{ErrorCode, Response, Stream};
use kestrel_terminal::OutputBuffer;

/// Default scrollback lines kept per stream.
pub const DEFAULT_MAX_LINES: usize = 2_000;

/// How a finished run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunOutcome {
    /// The process exited on its own (0 = success by convention).
    Exited(i32),
    /// The stream ended in a terminal error (spawn failure, daemon
    /// timeout, cancellation, ...).
    Failed(ErrorCode, String),
}

/// Capture state for one `Exec` request id.
#[derive(Debug, Clone)]
pub struct RunCapture {
    id: u64,
    started_ms: u64,
    ended_ms: Option<u64>,
    outcome: Option<RunOutcome>,
    stdout: OutputBuffer,
    stderr: OutputBuffer,
}

impl RunCapture {
    /// Starts capturing request `id` at monotonic time `started_ms`.
    /// `max_lines` caps scrollback per stream (0 selects
    /// [`DEFAULT_MAX_LINES`]).
    pub fn new(id: u64, started_ms: u64, max_lines: usize) -> Self {
        let cap = if max_lines == 0 {
            DEFAULT_MAX_LINES
        } else {
            max_lines
        };
        Self {
            id,
            started_ms,
            ended_ms: None,
            outcome: None,
            stdout: OutputBuffer::new(cap),
            stderr: OutputBuffer::new(cap),
        }
    }

    /// The request id this capture belongs to.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Whether the terminal frame has arrived.
    pub fn is_finished(&self) -> bool {
        self.outcome.is_some()
    }

    /// The outcome, once finished.
    pub fn outcome(&self) -> Option<&RunOutcome> {
        self.outcome.as_ref()
    }

    /// Applies one daemon frame at monotonic time `now_ms`.
    ///
    /// Returns `true` when the frame belonged to this run and was not
    /// preceded by the terminal frame. `Output`, `Exit` and `Error`
    /// frames for `id` are consumed; every other variant is ignored.
    pub fn apply(&mut self, resp: &Response, now_ms: u64) -> bool {
        if self.is_finished() || resp.id() != self.id {
            return false;
        }
        match resp {
            Response::Output { stream, data, .. } => {
                self.on_output(*stream, data);
                true
            }
            Response::Exit { code, .. } => {
                self.finish(RunOutcome::Exited(*code), now_ms);
                true
            }
            Response::Error { code, message, .. } => {
                self.finish(RunOutcome::Failed(*code, message.clone()), now_ms);
                true
            }
            _ => false,
        }
    }

    /// Records one output chunk on `stream`.
    pub fn on_output(&mut self, stream: Stream, data: &str) {
        if self.is_finished() {
            return;
        }
        match stream {
            Stream::Stdout => self.stdout.push(data),
            Stream::Stderr => self.stderr.push(data),
        }
    }

    /// Records successful termination with exit `code` at `now_ms`.
    pub fn on_exit(&mut self, code: i32, now_ms: u64) {
        if !self.is_finished() {
            self.finish(RunOutcome::Exited(code), now_ms);
        }
    }

    /// Records terminal failure at `now_ms`.
    pub fn on_error(&mut self, code: ErrorCode, message: impl Into<String>, now_ms: u64) {
        if !self.is_finished() {
            self.finish(RunOutcome::Failed(code, message.into()), now_ms);
        }
    }

    fn finish(&mut self, outcome: RunOutcome, now_ms: u64) {
        self.outcome = Some(outcome);
        self.ended_ms = Some(now_ms);
    }

    /// Elapsed milliseconds: start → terminal frame, or start → `now_ms`
    /// while still running. Saturates at 0 if the clock goes backwards.
    pub fn elapsed_ms(&self, now_ms: u64) -> u64 {
        self.ended_ms
            .unwrap_or(now_ms)
            .saturating_sub(self.started_ms)
    }

    /// Completed output lines across both streams (excludes the
    /// still-open trailing partial line of each stream).
    pub fn line_count(&self) -> usize {
        self.stdout.lines().count() + self.stderr.lines().count()
    }

    /// Completed stdout lines.
    pub fn stdout_lines(&self) -> impl Iterator<Item = &str> {
        self.stdout.lines()
    }

    /// Completed stderr lines.
    pub fn stderr_lines(&self) -> impl Iterator<Item = &str> {
        self.stderr.lines()
    }

    /// Current unterminated stdout tail.
    pub fn stdout_partial(&self) -> &str {
        self.stdout.partial()
    }

    /// Current unterminated stderr tail.
    pub fn stderr_partial(&self) -> &str {
        self.stderr.partial()
    }

    /// One-line status for the output pane, e.g.
    /// `exit 0 · 1.25s · 1 line`, `error timeout · 30.00s`, or
    /// `running · 3ms` while the run is still going. `now_ms` only
    /// matters before the terminal frame arrives.
    pub fn summary(&self, now_ms: u64) -> String {
        let elapsed = format_elapsed(self.elapsed_ms(now_ms));
        match &self.outcome {
            Some(RunOutcome::Exited(code)) => {
                let n = self.line_count();
                let noun = if n == 1 { "line" } else { "lines" };
                format!("exit {code} · {elapsed} · {n} {noun}")
            }
            Some(RunOutcome::Failed(code, _)) => format!("error {code} · {elapsed}"),
            None => format!("running · {elapsed}"),
        }
    }
}

/// Formats a duration in milliseconds compactly: `0ms`, `999ms`,
/// `1.25s`, `12.34s`, `1m05s`, `2h03m`. Sub-second values keep raw
/// milliseconds; seconds keep centiseconds (truncated, never rounded
/// up into the next second).
pub fn format_elapsed(ms: u64) -> String {
    if ms < 1_000 {
        return format!("{ms}ms");
    }
    let total_secs = ms / 1_000;
    if total_secs < 60 {
        let centis = (ms / 10) % 100;
        format!("{total_secs}.{centis:02}s")
    } else if total_secs < 3_600 {
        format!("{}m{:02}s", total_secs / 60, total_secs % 60)
    } else {
        format!("{}h{:02}m", total_secs / 3_600, (total_secs / 60) % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tear_pbt::prelude::*;

    #[test]
    fn lifecycle_output_exit_and_timing() {
        let mut cap = RunCapture::new(7, 1_000, 100);
        assert!(!cap.is_finished());
        assert_eq!(cap.summary(1_003), "running · 3ms");
        assert!(cap.apply(
            &Response::Output {
                id: 7,
                stream: Stream::Stdout,
                data: "Part 1: 42\nPart 2:".into(),
            },
            1_100,
        ));
        assert_eq!(cap.stdout_lines().collect::<Vec<_>>(), ["Part 1: 42"]);
        assert_eq!(cap.stdout_partial(), "Part 2:");
        assert!(cap.apply(&Response::Exit { id: 7, code: 0 }, 2_250));
        assert!(cap.is_finished());
        assert_eq!(cap.outcome(), Some(&RunOutcome::Exited(0)));
        // Post-finish frames never mutate the capture.
        assert!(!cap.apply(
            &Response::Output {
                id: 7,
                stream: Stream::Stdout,
                data: "late\n".into(),
            },
            9_999,
        ));
        assert_eq!(cap.elapsed_ms(9_999), 1_250);
        assert_eq!(cap.summary(9_999), "exit 0 · 1.25s · 1 line");
    }

    #[test]
    fn foreign_ids_and_error_outcome() {
        let mut cap = RunCapture::new(7, 0, 100);
        assert!(!cap.apply(&Response::Exit { id: 8, code: 0 }, 10));
        assert!(!cap.is_finished());
        cap.on_output(Stream::Stderr, "error: boom\n");
        cap.on_error(ErrorCode::Timeout, "deadline exceeded", 30_000);
        assert_eq!(
            cap.outcome(),
            Some(&RunOutcome::Failed(
                ErrorCode::Timeout,
                "deadline exceeded".into()
            ))
        );
        assert_eq!(cap.summary(99_999), "error timeout · 30.00s");
        assert_eq!(cap.line_count(), 1);
    }

    #[test]
    fn elapsed_saturates_on_backwards_clock() {
        let cap = RunCapture::new(1, 500, 10);
        assert_eq!(cap.elapsed_ms(100), 0);
    }

    #[test]
    fn format_elapsed_table() {
        let cases: &[(u64, &str)] = &[
            (0, "0ms"),
            (3, "3ms"),
            (999, "999ms"),
            (1_000, "1.00s"),
            (1_250, "1.25s"),
            (12_349, "12.34s"),
            (59_999, "59.99s"),
            (60_000, "1m00s"),
            (65_000, "1m05s"),
            (3_599_000, "59m59s"),
            (3_600_000, "1h00m"),
            (7_380_000, "2h03m"),
        ];
        for (ms, want) in cases {
            assert_eq!(format_elapsed(*ms), *want, "{ms}ms");
        }
    }

    /// Arbitrary chunk splits never panic, and once finished the
    /// capture is immutable under further frames.
    #[test]
    fn capture_never_panics_and_freezes_on_finish() {
        const CHARS: &[char] = &[
            'a', 'b', 'c', 'd', 'e', 'f', 'g', 'h', 'i', 'j', 'k', 'l', 'm', 'n', 'o', 'p', 'q',
            'r', 's', 't', 'u', 'v', 'w', 'x', 'y', 'z', '0', '1', '2', '3', '4', '5', '6', '7',
            '8', '9', ' ', '\n',
        ];
        let chunk_gen = gens::string_of(gens::constant_from(CHARS.iter().copied()), 0..=20);
        property(
            gens::tuple((
                gens::vec(chunk_gen, 0..12),
                gens::i32_range(i32::MIN..=i32::MAX),
            )),
            |_cx, (chunks, code): (Vec<String>, i32)| {
                let mut cap = RunCapture::new(3, 100, 4);
                for chunk in &chunks {
                    cap.on_output(Stream::Stdout, chunk);
                    cap.on_output(Stream::Stderr, chunk);
                }
                cap.on_exit(code, 200);
                let frozen = (cap.line_count(), cap.summary(200));
                for chunk in &chunks {
                    cap.on_output(Stream::Stdout, chunk);
                }
                cap.on_exit(code.wrapping_add(1), 300);
                prop_assert_eq!(cap.outcome(), Some(&RunOutcome::Exited(code)));
                prop_assert_eq!((cap.line_count(), cap.summary(200)), frozen);
                prop_assert_eq!(cap.elapsed_ms(9_999), 100);
            },
        )
        .runs(256)
        .failure_dir("none")
        .check();
    }
}
