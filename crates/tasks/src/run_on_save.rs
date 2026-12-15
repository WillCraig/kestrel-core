//! Rerun-on-save policy: pure debounce/coalesce state machine with an
//! injected clock (no threads, no real time).
//!
//! AoC editing is save → run → tweak → save → run. The shell reports
//! saves via [`RunOnSave::on_saved`], polls [`RunOnSave::poll`] (e.g.
//! once per frame), and reports run completion via
//! [`RunOnSave::on_run_finished`]. Bursts of saves coalesce into one
//! run; a save that lands mid-run queues exactly one rerun.
//!
//! Debounce is a fixed window: the first save schedules a run at
//! `now + debounce_ms`, and further saves before that deadline do not
//! extend it — a run starts promptly after at most one window, never
//! starved by continuous typing saves.
//!
//! # Example
//!
//! ```
//! use kestrel_tasks::run_on_save::{RunOnSave, SaveAction};
//!
//! let mut policy = RunOnSave::new(300);
//! assert_eq!(policy.on_saved(0, true), SaveAction::Schedule(300));
//! assert_eq!(policy.on_saved(120, true), SaveAction::Schedule(300));
//! assert!(policy.poll(299).is_none());
//! assert!(policy.poll(300).is_some());
//! assert!(policy.poll(301).is_none(), "coalesced: exactly one run");
//! ```

/// Default debounce window in milliseconds.
pub const DEFAULT_DEBOUNCE_MS: u64 = 300;

/// Result of reporting a save.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveAction {
    /// A run is scheduled for this monotonic-ms deadline (an earlier
    /// pending deadline is kept, not extended).
    Schedule(u64),
    /// A run is in flight; one rerun is queued for when it finishes.
    Queued,
    /// Nothing scheduled (disabled, or the path is not watched).
    Ignored,
}

/// A run the caller should start now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunRequest {
    /// Monotonic-ms time at which the run became due.
    pub triggered_ms: u64,
}

/// Rerun-on-save state machine. See the module docs for the contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunOnSave {
    debounce_ms: u64,
    enabled: bool,
    pending_since: Option<u64>,
    running: bool,
    queued: bool,
}

impl Default for RunOnSave {
    fn default() -> Self {
        Self::new(DEFAULT_DEBOUNCE_MS)
    }
}

impl RunOnSave {
    /// A policy with the given debounce window, enabled.
    pub fn new(debounce_ms: u64) -> Self {
        Self {
            debounce_ms,
            enabled: true,
            pending_since: None,
            running: false,
            queued: false,
        }
    }

    /// Whether scheduling is on. Disabling clears any pending/queued
    /// run (an in-flight run is unaffected).
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled {
            self.pending_since = None;
            self.queued = false;
        }
    }

    /// Whether scheduling is on.
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Whether a run is currently in flight (per this policy).
    pub fn is_running(&self) -> bool {
        self.running
    }

    /// Whether a (re)run is scheduled or queued.
    pub fn has_pending(&self) -> bool {
        self.pending_since.is_some() || self.queued
    }

    /// Reports a save of a `relevant` file at monotonic time `now_ms`.
    /// The caller owns path filtering (watched file, project sources);
    /// irrelevant saves are `Ignored` and never disturb a pending run.
    pub fn on_saved(&mut self, now_ms: u64, relevant: bool) -> SaveAction {
        if !self.enabled || !relevant {
            return SaveAction::Ignored;
        }
        if self.running {
            self.queued = true;
            return SaveAction::Queued;
        }
        let since = *self.pending_since.get_or_insert(now_ms);
        SaveAction::Schedule(since.saturating_add(self.debounce_ms))
    }

    /// Returns a run request once the debounce deadline has passed.
    /// Marks the run in flight; call [`on_run_finished`](Self::on_run_finished)
    /// when it ends. Returns `None` while running or unscheduled.
    pub fn poll(&mut self, now_ms: u64) -> Option<RunRequest> {
        if self.running {
            return None;
        }
        let since = self.pending_since?;
        if now_ms >= since.saturating_add(self.debounce_ms) {
            self.pending_since = None;
            self.running = true;
            Some(RunRequest {
                triggered_ms: now_ms,
            })
        } else {
            None
        }
    }

    /// Reports that the in-flight run finished at `now_ms`. When a
    /// save queued a rerun during the run, returns it immediately
    /// (the save has already waited out the run; no second debounce)
    /// and stays in flight. Otherwise clears the running flag.
    pub fn on_run_finished(&mut self, now_ms: u64) -> Option<RunRequest> {
        if !self.running {
            return None;
        }
        if self.queued && self.enabled {
            self.queued = false;
            Some(RunRequest {
                triggered_ms: now_ms,
            })
        } else {
            self.running = false;
            self.queued = false;
            None
        }
    }

    /// Drops any pending/queued run (e.g. the file was closed).
    /// Does not affect an in-flight run.
    pub fn cancel_pending(&mut self) {
        self.pending_since = None;
        self.queued = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn burst_coalesces_to_one_run() {
        let mut p = RunOnSave::new(300);
        assert_eq!(p.on_saved(0, true), SaveAction::Schedule(300));
        assert_eq!(p.on_saved(100, true), SaveAction::Schedule(300));
        assert_eq!(p.on_saved(299, true), SaveAction::Schedule(300));
        assert!(p.poll(299).is_none());
        let req = p.poll(300).expect("due");
        assert_eq!(req.triggered_ms, 300);
        assert!(p.is_running());
        assert!(p.poll(10_000).is_none(), "one run only");
        assert_eq!(p.on_run_finished(400), None);
        assert!(!p.is_running());
        // A fresh save after completion schedules normally.
        assert_eq!(p.on_saved(500, true), SaveAction::Schedule(800));
    }

    #[test]
    fn save_during_run_queues_exactly_one_rerun() {
        let mut p = RunOnSave::new(100);
        p.on_saved(0, true);
        assert!(p.poll(100).is_some());
        assert_eq!(p.on_saved(150, true), SaveAction::Queued);
        assert_eq!(p.on_saved(180, true), SaveAction::Queued);
        assert!(p.has_pending());
        let again = p.on_run_finished(200).expect("queued rerun");
        assert_eq!(again.triggered_ms, 200);
        assert!(p.is_running(), "rerun is in flight");
        assert_eq!(p.on_run_finished(260), None);
        assert!(!p.has_pending());
    }

    #[test]
    fn irrelevant_and_disabled_saves_are_ignored() {
        let mut p = RunOnSave::new(100);
        assert_eq!(p.on_saved(0, false), SaveAction::Ignored);
        assert!(!p.has_pending());
        p.on_saved(0, true);
        // An irrelevant save must not disturb the pending run.
        assert_eq!(p.on_saved(50, false), SaveAction::Ignored);
        assert!(p.poll(100).is_some());
        p.on_run_finished(120);
        p.set_enabled(false);
        assert_eq!(p.on_saved(200, true), SaveAction::Ignored);
        assert!(p.poll(1_000).is_none());
    }

    #[test]
    fn disabling_cancels_pending_and_cancel_pending_works() {
        let mut p = RunOnSave::new(100);
        p.on_saved(0, true);
        p.set_enabled(false);
        assert!(!p.has_pending());
        p.set_enabled(true);
        p.on_saved(0, true);
        p.cancel_pending();
        assert!(p.poll(1_000).is_none());
        assert_eq!(p.on_run_finished(0), None, "finish without run is a no-op");
    }

    #[test]
    fn zero_debounce_runs_immediately() {
        let mut p = RunOnSave::new(0);
        assert_eq!(p.on_saved(42, true), SaveAction::Schedule(42));
        assert!(p.poll(42).is_some());
    }
}
