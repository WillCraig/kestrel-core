//! Search: fuzzy matching for the file finder and project-wide text search.
//!
//! The fuzzy matcher (the hot path for the file finder and command
//! palette) lives in [`fuzzy`]: smart-case subsequence matching with
//! word-boundary, path-separator, camelCase and filename bonuses, optimal
//! alignment scoring via dynamic programming, matched character indices
//! for highlighting, and a parallel top-k ranker over many candidates.
//!
//! ```
//! use kestrel_search::{fuzzy_match, fuzzy_top_k};
//!
//! let paths = ["src/lib.rs", "src/main.rs"];
//! let hits = fuzzy_top_k("mrs", &paths, 1);
//! assert_eq!(hits[0].candidate, "src/main.rs");
//! assert_eq!(fuzzy_match("main", "src/main.rs").unwrap().indices, vec![4, 5, 6, 7]);
//! ```

/// Project-wide text search: literal/regex search over a worktree with
/// streaming results, cancellation, and a replace-preview model.
pub mod project;

pub mod fuzzy;

/// Incremental file-finder index (the Cmd-P list): paths fed by the
/// worktree scanner, kept current by add/remove/rename events, ranked by
/// fuzzy score plus recency and open-buffer boosts.
pub mod finder;

pub use finder::{FinderConfig, FinderEntry, FinderEvent, FinderHit, FinderIndex, SyncReport};
pub use fuzzy::{
    fuzzy_batch_scores, fuzzy_match, fuzzy_score, fuzzy_top_k, FuzzyMatch, ScoredCandidate,
};
