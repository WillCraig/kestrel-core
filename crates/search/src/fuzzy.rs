//! Fuzzy subsequence matching with scored, optimal alignments.
//!
//! The matcher is implemented here from scratch (no MPL-licensed matcher
//! crate): given a query it finds the highest-scoring increasing alignment
//! of query characters inside a candidate string and reports both the score
//! and the matched character indices, so the shell can highlight them.
//!
//! Scoring is a dynamic program over the candidate, maximising:
//!
//! * a base score per matched character, plus a small exact-case bonus;
//! * bonuses for matches at a word boundary, after a path separator, at the
//!   start of the filename, anywhere in the filename (over directories),
//!   after a camelCase or digit transition, and for consecutive matches;
//! * penalties for leading, inner and trailing gaps.
//!
//! Matching is **smart-case**: a query containing an uppercase character is
//! matched case-sensitively, otherwise it is matched case-insensitively.
//! Case-insensitive matching uses per-character simple case folding, not
//! full case folding: `ß` does not expand to `ss`, `İ` (whose lowercase is
//! `i` plus a combining dot) is not matched by `i`, and the Greek final
//! sigma `ς` stays distinct from `σ`. This is a deliberate trade: paths
//! are overwhelmingly ASCII, and per-character folding keeps matched
//! indices one-to-one with query characters.
//!
//! Indices are always *character* indices (not byte offsets) into the
//! candidate, which is what the editor's highlighting needs. ASCII inputs
//! take a byte path directly on the string slices; non-ASCII inputs fall
//! back to `char`s.

use std::cmp::Ordering;
use std::collections::BinaryHeap;

/// Smallest candidate count at which [`fuzzy_top_k`] spawns worker threads.
const MIN_PARALLEL_CANDIDATES: usize = 8_192;
/// Smallest number of candidates handed to one worker thread.
const MIN_CANDIDATES_PER_WORKER: usize = 4_096;
/// Sentinel for "no alignment ends here" in the DP tables.
const NEG_INF: i32 = i32::MIN / 4;

const SCORE_MATCH: i32 = 16;
const BONUS_EXACT_CASE: i32 = 1;
const BONUS_CONSECUTIVE: i32 = 5;
const BONUS_BOUNDARY_START: i32 = 8;
const BONUS_PATH_SEPARATOR: i32 = 8;
const BONUS_WORD_BOUNDARY: i32 = 7;
const BONUS_CAMEL_CASE: i32 = 7;
const BONUS_NUMBER_TRANSITION: i32 = 6;
const BONUS_FILENAME_START: i32 = 4;
const BONUS_IN_FILENAME: i32 = 2;
const PENALTY_LEADING_PER_CHAR: i32 = -1;
const PENALTY_GAP_START: i32 = -3;
const PENALTY_GAP_EXTENSION: i32 = -1;
const PENALTY_TRAILING_PER_CHAR: i32 = -1;

/// A single fuzzy match: its score and the matched character indices.
///
/// Indices are strictly increasing character (not byte) indices into the
/// candidate string, have one entry per query character, and score higher
/// for better matches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FuzzyMatch {
    /// Alignment score; higher is better.
    pub score: i32,
    /// Character index of each matched query character, in order.
    pub indices: Vec<u32>,
}

/// A candidate string ranked by [`fuzzy_top_k`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScoredCandidate<'a> {
    /// The candidate string that matched.
    pub candidate: &'a str,
    /// Index of the candidate in the input slice.
    pub index: usize,
    /// Alignment score; higher is better.
    pub score: i32,
    /// Character index of each matched query character, in order.
    pub indices: Vec<u32>,
}

/// Match `query` against `candidate`, returning the best-scoring alignment
/// and its matched character indices, or `None` if the query is not a
/// (smart-case) subsequence of the candidate.
///
/// An empty query matches every candidate with score `0` and no indices.
///
/// # Examples
///
/// ```
/// use kestrel_search::fuzzy_match;
///
/// let m = fuzzy_match("mrs", "src/main.rs").expect("subsequence");
/// assert_eq!(m.indices, vec![4, 9, 10]);
/// assert!(m.score > 0);
/// assert!(fuzzy_match("xyz", "src/main.rs").is_none());
/// ```
pub fn fuzzy_match(query: &str, candidate: &str) -> Option<FuzzyMatch> {
    if query.is_empty() {
        return Some(FuzzyMatch {
            score: 0,
            indices: Vec::new(),
        });
    }
    let case_sensitive = is_case_sensitive(query);
    let (score, indices) = if query.is_ascii() && candidate.is_ascii() {
        dp_match(query.as_bytes(), candidate.as_bytes(), case_sensitive)?
    } else {
        let q: Vec<char> = query.chars().collect();
        let c: Vec<char> = candidate.chars().collect();
        dp_match(&q, &c, case_sensitive)?
    };
    Some(FuzzyMatch { score, indices })
}

/// Score-only convenience wrapper kept for callers that only need a score.
///
/// This returns the same alignment score as [`fuzzy_match`], clamped to a
/// non-negative `u32`. Prefer [`fuzzy_match`] / [`fuzzy_top_k`] for new
/// code, which also produce the matched indices needed for highlighting.
///
/// # Examples
///
/// ```
/// use kestrel_search::fuzzy_score;
///
/// assert!(fuzzy_score("main", "src/main.rs").is_some());
/// assert_eq!(fuzzy_score("xyz", "src/main.rs"), None);
/// ```
pub fn fuzzy_score(query: &str, candidate: &str) -> Option<u32> {
    score_only(query, candidate).map(|s| u32::try_from(s.max(0)).unwrap_or(u32::MAX))
}

/// Return the highest-scoring `k` matches for `query` over `candidates`,
/// best first (ties broken by input order, so results are deterministic
/// regardless of threading).
///
/// Scoring is done in parallel over scoped worker threads when there are
/// enough candidates to amortise spawning them (see the benchmark budget:
/// 100k paths, top-k, under 16 ms). Only the surviving top-`k` candidates
/// pay for matched-index computation. An empty query matches every
/// candidate with score `0`, so the first `k` candidates are returned.
///
/// # Examples
///
/// ```
/// use kestrel_search::fuzzy_top_k;
///
/// let paths = ["src/lib.rs", "src/main.rs", "README.md"];
/// let hits = fuzzy_top_k("mrs", &paths, 1);
/// assert_eq!(hits.len(), 1);
/// assert_eq!(hits[0].candidate, "src/main.rs");
/// assert_eq!(hits[0].indices, vec![4, 9, 10]);
/// ```
pub fn fuzzy_top_k<'a, C: AsRef<str> + Sync>(
    query: &str,
    candidates: &'a [C],
    k: usize,
) -> Vec<ScoredCandidate<'a>> {
    if k == 0 || candidates.is_empty() {
        return Vec::new();
    }
    let case_sensitive = is_case_sensitive(query);
    let workers = parallel_workers(candidates.len());
    let mut entries: Vec<HeapEntry> = if workers <= 1 {
        local_top_k(query, candidates, 0, k, case_sensitive)
    } else {
        let chunk_size = candidates.len().div_ceil(workers);
        std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(workers);
            for (chunk_idx, chunk) in candidates.chunks(chunk_size).enumerate() {
                let offset = chunk_idx * chunk_size;
                handles.push(
                    scope.spawn(move || local_top_k(query, chunk, offset, k, case_sensitive)),
                );
            }
            let mut merged = Vec::new();
            for handle in handles {
                // A panicking worker must not poison the caller; its chunk
                // simply contributes no candidates.
                if let Ok(mut local) = handle.join() {
                    merged.append(&mut local);
                }
            }
            merged
        })
    };
    entries.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.index.cmp(&b.index)));
    entries.truncate(k);
    entries
        .into_iter()
        .map(|entry| {
            let candidate: &str = candidates[entry.index].as_ref();
            let matched = fuzzy_match(query, candidate);
            debug_assert_eq!(matched.as_ref().map(|m| m.score), Some(entry.score));
            let indices = matched.map(|m| m.indices).unwrap_or_default();
            ScoredCandidate {
                candidate,
                index: entry.index,
                score: entry.score,
                indices,
            }
        })
        .collect()
}

/// Score every candidate against `query`, returning one alignment score
/// per candidate (`None` for non-matches), in input order.
///
/// This is the batch counterpart of [`fuzzy_top_k`] for callers that
/// rank by more than the fuzzy score alone (the file finder adds
/// recency/open-buffer boosts, then applies its own tie-breaking): it
/// computes exactly the same scores as [`fuzzy_score`] /
/// [`fuzzy_match`], reusing scratch buffers per worker and scoring in
/// parallel over scoped threads when there are enough candidates to
/// amortise spawning them. An empty query scores every candidate `0`.
///
/// # Examples
///
/// ```
/// use kestrel_search::fuzzy_batch_scores;
///
/// let paths = ["src/main.rs", "README.md"];
/// let scores = fuzzy_batch_scores("mrs", &paths);
/// assert!(scores[0].is_some());
/// assert_eq!(scores[1], None);
/// ```
pub fn fuzzy_batch_scores<C: AsRef<str> + Sync>(query: &str, candidates: &[C]) -> Vec<Option<i32>> {
    let mut scores = vec![None; candidates.len()];
    if candidates.is_empty() {
        return scores;
    }
    let case_sensitive = is_case_sensitive(query);
    let workers = parallel_workers(candidates.len());
    if workers <= 1 {
        let mut scratch = Scratch::default();
        for (slot, candidate) in scores.iter_mut().zip(candidates.iter()) {
            *slot =
                score_only_with_scratch(query, candidate.as_ref(), case_sensitive, &mut scratch);
        }
        return scores;
    }
    let chunk_size = candidates.len().div_ceil(workers);
    std::thread::scope(|scope| {
        let mut rest_scores: &mut [Option<i32>] = &mut scores;
        let mut rest_candidates: &[C] = candidates;
        let mut handles = Vec::new();
        while !rest_candidates.is_empty() {
            let take = chunk_size.min(rest_candidates.len());
            let (cand_chunk, cand_rest) = rest_candidates.split_at(take);
            let (score_chunk, score_rest) = std::mem::take(&mut rest_scores).split_at_mut(take);
            rest_scores = score_rest;
            rest_candidates = cand_rest;
            handles.push(scope.spawn(move || {
                let mut scratch = Scratch::default();
                for (slot, candidate) in score_chunk.iter_mut().zip(cand_chunk.iter()) {
                    *slot = score_only_with_scratch(
                        query,
                        candidate.as_ref(),
                        case_sensitive,
                        &mut scratch,
                    );
                }
            }));
        }
        for handle in handles {
            // As in `fuzzy_top_k`, a panicking worker leaves its chunk
            // unscored (`None`) instead of poisoning the caller.
            let _ = handle.join();
        }
    });
    scores
}

fn parallel_workers(candidate_count: usize) -> usize {
    if candidate_count < MIN_PARALLEL_CANDIDATES {
        return 1;
    }
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(16);
    threads
        .min(candidate_count / MIN_CANDIDATES_PER_WORKER)
        .max(1)
}

/// Worst-first heap entry: the `BinaryHeap` top is the entry most worth
/// evicting (lowest score, then latest input position).
#[derive(Eq, PartialEq)]
struct HeapEntry {
    score: i32,
    index: usize,
}

impl Ord for HeapEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .score
            .cmp(&self.score)
            .then_with(|| self.index.cmp(&other.index))
    }
}

impl PartialOrd for HeapEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn is_better(score: i32, index: usize, worst: &HeapEntry) -> bool {
    score > worst.score || (score == worst.score && index < worst.index)
}

fn local_top_k<C: AsRef<str>>(
    query: &str,
    candidates: &[C],
    offset: usize,
    k: usize,
    case_sensitive: bool,
) -> Vec<HeapEntry> {
    let mut heap: BinaryHeap<HeapEntry> = BinaryHeap::with_capacity(k.min(candidates.len()));
    let mut scratch = Scratch::default();
    for (local_idx, candidate) in candidates.iter().enumerate() {
        let index = offset + local_idx;
        let Some(score) =
            score_only_with_scratch(query, candidate.as_ref(), case_sensitive, &mut scratch)
        else {
            continue;
        };
        if heap.len() < k {
            heap.push(HeapEntry { score, index });
        } else if let Some(worst) = heap.peek() {
            if is_better(score, index, worst) {
                heap.pop();
                heap.push(HeapEntry { score, index });
            }
        }
    }
    heap.into_vec()
}

/// Reusable buffers for the sparse score-only DP: per query character,
/// the candidate positions it matches and their best alignment scores.
#[derive(Default)]
struct Scratch {
    prev_pos: Vec<usize>,
    cur_pos: Vec<usize>,
    prev_scores: Vec<i32>,
    cur_scores: Vec<i32>,
}

fn is_case_sensitive(query: &str) -> bool {
    query.chars().any(|c| c.is_uppercase())
}

fn score_only_with_scratch(
    query: &str,
    candidate: &str,
    case_sensitive: bool,
    scratch: &mut Scratch,
) -> Option<i32> {
    if query.is_empty() {
        return Some(0);
    }
    if query.is_ascii() && candidate.is_ascii() {
        dp_score(
            query.as_bytes(),
            candidate.as_bytes(),
            case_sensitive,
            scratch,
        )
    } else {
        let q: Vec<char> = query.chars().collect();
        let c: Vec<char> = candidate.chars().collect();
        dp_score(&q, &c, case_sensitive, scratch)
    }
}

fn score_only(query: &str, candidate: &str) -> Option<i32> {
    let case_sensitive = is_case_sensitive(query);
    // Reuse one Scratch per thread: the DP buffers grow to the
    // largest candidate seen, and allocating/growing them from
    // empty for every candidate dominated `fuzzy_score` when it is
    // called in a loop over tens of thousands of paths (the file
    // finder's per-keystroke path). `score_only_with_scratch` never
    // re-enters `score_only`, so the RefCell borrow cannot conflict.
    thread_local! {
        static SCORE_SCRATCH: std::cell::RefCell<Scratch> =
            const { std::cell::RefCell::new(Scratch {
                prev_pos: Vec::new(),
                cur_pos: Vec::new(),
                prev_scores: Vec::new(),
                cur_scores: Vec::new(),
            }) };
    }
    SCORE_SCRATCH.with(|scratch| {
        let mut scratch = scratch.borrow_mut();
        score_only_with_scratch(query, candidate, case_sensitive, &mut scratch)
    })
}

/// One matchable unit: an ASCII byte on the fast path, a `char` otherwise.
trait Unit: Copy + PartialEq {
    fn fuzzy_eq(self, other: Self, case_sensitive: bool) -> bool;
    fn is_path_separator(self) -> bool;
    fn is_alphanumeric(self) -> bool;
    fn is_lowercase(self) -> bool;
    fn is_uppercase(self) -> bool;
    fn is_digit(self) -> bool;
    fn is_alphabetic(self) -> bool;
}

impl Unit for u8 {
    fn fuzzy_eq(self, other: Self, case_sensitive: bool) -> bool {
        if case_sensitive {
            self == other
        } else {
            self.eq_ignore_ascii_case(&other)
        }
    }
    fn is_path_separator(self) -> bool {
        matches!(self, b'/' | b'\\')
    }
    fn is_alphanumeric(self) -> bool {
        self.is_ascii_alphanumeric()
    }
    fn is_lowercase(self) -> bool {
        self.is_ascii_lowercase()
    }
    fn is_uppercase(self) -> bool {
        self.is_ascii_uppercase()
    }
    fn is_digit(self) -> bool {
        self.is_ascii_digit()
    }
    fn is_alphabetic(self) -> bool {
        self.is_ascii_alphabetic()
    }
}

impl Unit for char {
    fn fuzzy_eq(self, other: Self, case_sensitive: bool) -> bool {
        if case_sensitive {
            self == other
        } else {
            self.to_lowercase().eq(other.to_lowercase())
        }
    }
    fn is_path_separator(self) -> bool {
        matches!(self, '/' | '\\')
    }
    fn is_alphanumeric(self) -> bool {
        self.is_alphanumeric()
    }
    fn is_lowercase(self) -> bool {
        self.is_lowercase()
    }
    fn is_uppercase(self) -> bool {
        self.is_uppercase()
    }
    fn is_digit(self) -> bool {
        self.is_numeric()
    }
    fn is_alphabetic(self) -> bool {
        self.is_alphabetic()
    }
}

fn filename_start<U: Unit>(candidate: &[U]) -> usize {
    candidate
        .iter()
        .rposition(|u| u.is_path_separator())
        .map(|i| i + 1)
        .unwrap_or(0)
}

fn is_subsequence<U: Unit>(query: &[U], candidate: &[U], case_sensitive: bool) -> bool {
    let mut rest = candidate.iter();
    query
        .iter()
        .all(|&q| rest.by_ref().any(|&c| c.fuzzy_eq(q, case_sensitive)))
}

fn position_bonus<U: Unit>(candidate: &[U], pos: usize, filename_start: usize) -> i32 {
    let prev = if pos == 0 {
        None
    } else {
        Some(candidate[pos - 1])
    };
    bonus_for(
        prev,
        candidate[pos],
        candidate.get(pos + 1).copied(),
        pos >= filename_start,
        pos == filename_start,
    )
}

fn bonus_for<U: Unit>(
    prev: Option<U>,
    curr: U,
    next: Option<U>,
    in_filename: bool,
    is_filename_start: bool,
) -> i32 {
    let mut bonus = 0;
    if in_filename {
        bonus += BONUS_IN_FILENAME;
    }
    if is_filename_start {
        bonus += BONUS_FILENAME_START;
    }
    match prev {
        None => bonus += BONUS_BOUNDARY_START,
        Some(p) if p.is_path_separator() => bonus += BONUS_PATH_SEPARATOR,
        Some(p) if !p.is_alphanumeric() => bonus += BONUS_WORD_BOUNDARY,
        Some(p) => {
            let camel = (p.is_lowercase() && curr.is_uppercase())
                || (p.is_uppercase()
                    && curr.is_uppercase()
                    && next.is_some_and(|n| n.is_lowercase()));
            if camel {
                bonus += BONUS_CAMEL_CASE;
            } else if (p.is_alphabetic() && curr.is_digit())
                || (p.is_digit() && curr.is_alphabetic())
            {
                bonus += BONUS_NUMBER_TRANSITION;
            }
        }
    }
    bonus
}

fn gap_penalty(gap_len: usize) -> i32 {
    debug_assert!(gap_len >= 1);
    PENALTY_GAP_START + PENALTY_GAP_EXTENSION * (gap_len as i32 - 1)
}

fn exact_bonus<U: Unit>(candidate_unit: U, query_unit: U) -> i32 {
    if candidate_unit == query_unit {
        BONUS_EXACT_CASE
    } else {
        0
    }
}

/// Fill `cur_row` with the best score for matching `query_unit` (the row's
/// query character) at every candidate position, given the previous row.
fn compute_row<U: Unit>(
    query_unit: U,
    candidate: &[U],
    case_sensitive: bool,
    filename_start: usize,
    prev_row: Option<&[i32]>,
    cur_row: &mut [i32],
) {
    debug_assert_eq!(candidate.len(), cur_row.len());
    let mut gap_best = NEG_INF;
    for (j, &c) in candidate.iter().enumerate() {
        // Maintain, for the previous row, the best predecessor separated
        // from j by a gap: extending a gap by one char costs one
        // PENALTY_GAP_EXTENSION, and the predecessor at j-2 starts a new
        // gap of length 1 at PENALTY_GAP_START.
        if prev_row.is_some() && j >= 2 {
            let prev = prev_row.unwrap_or(&[]);
            let from_new = prev[j - 2];
            let new_gap = if from_new == NEG_INF {
                NEG_INF
            } else {
                from_new + PENALTY_GAP_START
            };
            let extended = if gap_best == NEG_INF {
                NEG_INF
            } else {
                gap_best + PENALTY_GAP_EXTENSION
            };
            gap_best = new_gap.max(extended);
        }
        cur_row[j] = NEG_INF;
        if !c.fuzzy_eq(query_unit, case_sensitive) {
            continue;
        }
        let matched = SCORE_MATCH + exact_bonus(c, query_unit);
        let bonus = position_bonus(candidate, j, filename_start);
        match prev_row {
            None => {
                cur_row[j] = matched + bonus + PENALTY_LEADING_PER_CHAR * j as i32;
            }
            Some(prev) => {
                let mut best: Option<i32> = None;
                if j > 0 && prev[j - 1] != NEG_INF {
                    best = Some(prev[j - 1] + bonus.max(BONUS_CONSECUTIVE));
                }
                if gap_best != NEG_INF {
                    let via_gap = gap_best + bonus;
                    best = Some(best.map_or(via_gap, |b| b.max(via_gap)));
                }
                if let Some(b) = best {
                    cur_row[j] = matched + b;
                }
            }
        }
    }
}

fn best_final_score(last_row: &[i32]) -> Option<(i32, usize)> {
    let n = last_row.len();
    let mut best: Option<(i32, usize)> = None;
    for (j, &value) in last_row.iter().enumerate() {
        if value == NEG_INF {
            continue;
        }
        let total = value + PENALTY_TRAILING_PER_CHAR * (n - 1 - j) as i32;
        match best {
            Some((best_score, _)) if total <= best_score => {}
            _ => best = Some((total, j)),
        }
    }
    best
}

/// Score-only DP over the sparse set of matching positions.
///
/// This computes exactly the same recurrence as the dense DP in
/// [`dp_match`] (which also recovers indices), but only visits candidate
/// positions where the current query character matches. For file paths
/// against a short query that is a handful of positions instead of
/// `query.len() * candidate.len()` cells, which is what makes ranking
/// 100k candidates per keystroke affordable. Buffers in `scratch` are
/// reused across candidates.
fn dp_score<U: Unit>(
    query: &[U],
    candidate: &[U],
    case_sensitive: bool,
    scratch: &mut Scratch,
) -> Option<i32> {
    if query.is_empty() {
        return Some(0);
    }
    if query.len() > candidate.len() {
        return None;
    }
    // One greedy scan rejects non-matches (the common case when ranking
    // many candidates) before the per-character scans below.
    if !is_subsequence(query, candidate, case_sensitive) {
        return None;
    }
    let start = filename_start(candidate);
    let Scratch {
        prev_pos,
        cur_pos,
        prev_scores,
        cur_scores,
    } = scratch;
    prev_pos.clear();
    prev_scores.clear();
    for (i, &q) in query.iter().enumerate() {
        cur_pos.clear();
        cur_scores.clear();
        for (j, &c) in candidate.iter().enumerate() {
            if c.fuzzy_eq(q, case_sensitive) {
                cur_pos.push(j);
            }
        }
        if cur_pos.is_empty() {
            return None;
        }
        cur_scores.resize(cur_pos.len(), NEG_INF);
        let mut any_valid = false;
        if i == 0 {
            for (idx, &pos) in cur_pos.iter().enumerate() {
                let matched = SCORE_MATCH + exact_bonus(candidate[pos], q);
                let bonus = position_bonus(candidate, pos, start);
                cur_scores[idx] = matched + bonus + PENALTY_LEADING_PER_CHAR * pos as i32;
                any_valid = true;
            }
        } else {
            // `gap_ptr` walks the previous row's positions in step with
            // the current row. Previous positions at `pos - 2` or earlier
            // join the gap pool; the position at `pos - 1`, if any, stays
            // at `gap_ptr` as the consecutive predecessor. For a gap
            // predecessor `k`, the transition is
            // `prev_score[k] + bonus + gap_penalty(pos - k - 1)` and
            // `gap_penalty(g) = PENALTY_GAP_START
            // + PENALTY_GAP_EXTENSION * (g - 1)`, so maximising over the
            // pool only needs `max(prev_score[k] + k)`, tracked as
            // `gap_best_key` (`- pos - 1` plus the bonus is added later,
            // using PENALTY_GAP_START == -3 and extension == -1).
            const _: () = assert!(PENALTY_GAP_START == -3 && PENALTY_GAP_EXTENSION == -1);
            let mut gap_ptr = 0usize;
            let mut gap_best_key: Option<i32> = None;
            for (idx, &pos) in cur_pos.iter().enumerate() {
                while gap_ptr < prev_pos.len() && prev_pos[gap_ptr] + 1 < pos {
                    let prev_score = prev_scores[gap_ptr];
                    if prev_score != NEG_INF {
                        let key = prev_score + prev_pos[gap_ptr] as i32;
                        gap_best_key = Some(gap_best_key.map_or(key, |b| b.max(key)));
                    }
                    gap_ptr += 1;
                }
                let bonus = position_bonus(candidate, pos, start);
                let matched = SCORE_MATCH + exact_bonus(candidate[pos], q);
                let mut best: Option<i32> = None;
                if gap_ptr < prev_pos.len() && prev_pos[gap_ptr] + 1 == pos {
                    let prev_score = prev_scores[gap_ptr];
                    if prev_score != NEG_INF {
                        best = Some(prev_score + bonus.max(BONUS_CONSECUTIVE));
                    }
                }
                if let Some(key) = gap_best_key {
                    let via_gap = key - pos as i32 - 1 + bonus;
                    best = Some(best.map_or(via_gap, |b| b.max(via_gap)));
                }
                if let Some(b) = best {
                    cur_scores[idx] = matched + b;
                    any_valid = true;
                }
            }
        }
        if !any_valid {
            return None;
        }
        std::mem::swap(prev_pos, cur_pos);
        std::mem::swap(prev_scores, cur_scores);
    }
    let mut best: Option<i32> = None;
    for (idx, &pos) in prev_pos.iter().enumerate() {
        let score = prev_scores[idx];
        if score == NEG_INF {
            continue;
        }
        let total = score + PENALTY_TRAILING_PER_CHAR * (candidate.len() - 1 - pos) as i32;
        best = Some(best.map_or(total, |b| b.max(total)));
    }
    best
}

fn dp_match<U: Unit>(
    query: &[U],
    candidate: &[U],
    case_sensitive: bool,
) -> Option<(i32, Vec<u32>)> {
    if query.is_empty() {
        return Some((0, Vec::new()));
    }
    if query.len() > candidate.len() || !is_subsequence(query, candidate, case_sensitive) {
        return None;
    }
    let start = filename_start(candidate);
    let n = candidate.len();
    let mut rows: Vec<Vec<i32>> = Vec::with_capacity(query.len());
    for &q in query {
        let mut cur = vec![NEG_INF; n];
        let prev_row = rows.last().map(|row| row.as_slice());
        compute_row(q, candidate, case_sensitive, start, prev_row, &mut cur);
        rows.push(cur);
    }
    let (best_score, best_end) = best_final_score(&rows[rows.len() - 1])?;
    let mut positions = vec![0u32; query.len()];
    let mut pos = best_end;
    for i in (0..query.len()).rev() {
        positions[i] = u32::try_from(pos).unwrap_or(u32::MAX);
        if i == 0 {
            break;
        }
        let bonus = position_bonus(candidate, pos, start);
        let matched = SCORE_MATCH + exact_bonus(candidate[pos], query[i]);
        let target = rows[i][pos];
        let mut found = None;
        // Prefer the tightest predecessor (consecutive first, then the
        // nearest gap), which achieves the same score with a shorter span.
        for k in (0..pos).rev() {
            let prev_value = rows[i - 1][k];
            if prev_value == NEG_INF {
                continue;
            }
            let transition = if k + 1 == pos {
                prev_value + matched + bonus.max(BONUS_CONSECUTIVE)
            } else {
                prev_value + matched + bonus + gap_penalty(pos - k - 1)
            };
            if transition == target {
                found = Some(k);
                break;
            }
        }
        pos = found?;
    }
    Some((best_score, positions))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tear_pbt::prelude::*;

    fn score(query: &str, candidate: &str) -> i32 {
        fuzzy_match(query, candidate).expect("should match").score
    }

    fn indices(query: &str, candidate: &str) -> Vec<u32> {
        fuzzy_match(query, candidate).expect("should match").indices
    }

    #[test]
    fn subsequence_or_none() {
        assert!(fuzzy_match("mrs", "src/main.rs").is_some());
        assert!(fuzzy_match("xyz", "src/main.rs").is_none());
        assert!(fuzzy_match("main", "").is_none());
        assert!(fuzzy_match("longerquery", "short").is_none());
        // Order matters: a subsequence, not a bag of characters.
        assert!(fuzzy_match("nm", "main").is_none());
    }

    #[test]
    fn empty_query_matches_everything() {
        let m = fuzzy_match("", "src/main.rs").unwrap();
        assert_eq!(m.score, 0);
        assert!(m.indices.is_empty());
        assert_eq!(fuzzy_score("", "").unwrap(), 0);
    }

    #[test]
    fn matched_indices_are_reported() {
        assert_eq!(indices("mrs", "src/main.rs"), vec![4, 9, 10]);
        assert_eq!(indices("main", "src/main.rs"), vec![4, 5, 6, 7]);
        let m = fuzzy_match("mrs", "src/main.rs").unwrap();
        assert_eq!(m.indices.len(), 3);
        assert!(m.indices.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn smart_case_lowercase_query_is_insensitive() {
        assert!(fuzzy_match("main", "src/MAIN.rs").is_some());
        assert!(fuzzy_match("MAIN", "src/MAIN.rs").is_some());
        assert_eq!(indices("main", "src/MAIN.rs"), vec![4, 5, 6, 7]);
    }

    #[test]
    fn smart_case_uppercase_query_is_sensitive() {
        assert!(fuzzy_match("Main", "src/Main.rs").is_some());
        assert!(fuzzy_match("Main", "src/main.rs").is_none());
        assert!(fuzzy_match("M", "src/main.rs").is_none());
        assert!(fuzzy_match("M", "src/Main.rs").is_some());
        // A single uppercase anywhere switches the whole query.
        assert!(fuzzy_match("maiN", "src/main.rs").is_none());
    }

    #[test]
    fn exact_case_preferred_when_insensitive() {
        assert!(score("main", "src/main.rs") > score("main", "src/MAIN.rs"));
    }

    #[test]
    fn consecutive_beats_scattered() {
        let tight = score("main", "src/main.rs");
        let loose = score("main", "src/my_app/init.rs");
        assert!(tight > loose, "tight {tight} should beat loose {loose}");
        assert!(
            fuzzy_score("main", "src/main.rs").unwrap()
                > fuzzy_score("main", "src/my_app/init.rs").unwrap()
        );
    }

    #[test]
    fn word_boundary_bonus() {
        // `b` after `_` beats `b` in the middle of a word.
        assert!(score("tb", "test_bar.rs") > score("tb", "testbar.rs"));
        assert!(score("tb", "test-bar.rs") > score("tb", "testbar.rs"));
        assert!(score("tb", "test.bar.rs") > score("tb", "testbar.rs"));
    }

    #[test]
    fn camel_case_bonus() {
        assert!(score("fb", "fooBar.rs") > score("fb", "foobar.rs"));
        assert!(score("mw", "myWidget.rs") > score("mw", "mywidget.rs"));
        // Acronym-to-word transition: the `P` in XMLParser.
        assert!(score("xp", "XMLParser.rs") > score("xp", "XMLparser.rs"));
    }

    #[test]
    fn path_separator_bonus() {
        // Match starting a path component beats a mid-component match.
        assert!(score("sr", "src/file.rs") > score("sr", "asr/file.rs"));
        assert!(score("fb", "foo/bar.rs") > score("fb", "fobar.rs"));
    }

    #[test]
    fn filename_beats_directory() {
        // Matching in the filename beats the same text in a directory.
        let in_file = score("util", "src/util.rs");
        let in_dir = score("util", "util/file.rs");
        assert!(
            in_file > in_dir,
            "filename {in_file} should beat directory {in_dir}"
        );
        // And the first filename character is especially salient.
        assert!(score("m", "src/main.rs") > score("m", "src/xm.rs"));
    }

    #[test]
    fn ranking_mrs_prefers_main_rs() {
        let candidates = [
            "src/models.rs",
            "murus/file.txt",
            "src/mouse.rs",
            "src/main.rs",
            "README.md",
            "src/lib.rs",
        ];
        let hits = fuzzy_top_k("mrs", &candidates, 3);
        assert_eq!(hits[0].candidate, "src/main.rs");
        assert_eq!(hits[0].index, 3);
        assert_eq!(hits[0].indices, vec![4, 9, 10]);
        // Descending scores.
        assert!(hits.windows(2).all(|w| w[0].score >= w[1].score));
    }

    #[test]
    fn ranking_orders_expected_first() {
        let candidates = ["src/my_app/init.rs", "src/main.rs", "domain.rs"];
        let hits = fuzzy_top_k("main", &candidates, 3);
        assert_eq!(hits[0].candidate, "src/main.rs");
    }

    #[test]
    fn unicode_indices_are_character_indices() {
        // `é` is two bytes in UTF-8 but one character.
        assert_eq!(indices("mé", "src/mé.rs"), vec![4, 5]);
        assert!(fuzzy_match("mé", "src/me.rs").is_none());
        // Smart case applies to non-ASCII uppercase too.
        assert!(fuzzy_match("Mé", "src/mé.rs").is_none());
        assert!(fuzzy_match("Mé", "src/Mé.rs").is_some());
        // Multibyte characters before the match do not shift indices.
        assert_eq!(indices("rs", "sré/main.rs"), vec![9, 10]);
    }

    #[test]
    fn unicode_case_folding_is_simple_and_smart_case() {
        // Lowercase (insensitive) queries fold non-ASCII capitals in
        // both directions; uppercase queries stay sensitive, exactly
        // as for ASCII (see the module docs on simple vs full folding).
        assert!(fuzzy_match("ä", "ÄPFEL.rs").is_some());
        assert!(fuzzy_match("Ä", "äpfel.rs").is_none());
        assert!(fuzzy_match("Ä", "Äpfel.rs").is_some());
        assert!(fuzzy_match("σ", "ΣΣ.rs").is_some());
        assert!(fuzzy_match("Σ", "σωσ").is_none());
        // Full-folding expansions are out of scope and pinned here so
        // the limitation is a decision, not an accident.
        assert!(
            fuzzy_match("ς", "ΣΣ.rs").is_none(),
            "final sigma is distinct"
        );
        assert!(fuzzy_match("i", "İ.rs").is_none(), "İ folds to two chars");
        assert!(
            fuzzy_match("ss", "ß.rs").is_none(),
            "ß does not expand to ss"
        );
        assert!(fuzzy_match("ß", "SS.rs").is_none());
    }

    #[test]
    fn long_candidates_match() {
        let candidate = format!("{}src/main.rs", "a".repeat(500));
        let m = fuzzy_match("mrs", &candidate).unwrap();
        assert_eq!(m.indices, vec![504, 509, 510]);
    }

    #[test]
    fn top_k_edge_cases() {
        let candidates = ["src/main.rs", "src/lib.rs"];
        assert!(fuzzy_top_k("mrs", &candidates, 0).is_empty());
        assert!(fuzzy_top_k("mrs", &[] as &[&str], 5).is_empty());
        // k larger than the match count returns only matches.
        let hits = fuzzy_top_k("mrs", &candidates, 10);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].candidate, "src/main.rs");
        // Empty query: first k in input order, score 0.
        let hits = fuzzy_top_k("", &candidates, 2);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].index, 0);
        assert!(hits.iter().all(|h| h.score == 0 && h.indices.is_empty()));
    }

    #[test]
    fn top_k_ties_keep_input_order() {
        let candidates = ["a/main.rs", "b/main.rs", "c/main.rs"];
        let hits = fuzzy_top_k("main", &candidates, 3);
        let order: Vec<usize> = hits.iter().map(|h| h.index).collect();
        assert_eq!(order, vec![0, 1, 2]);
        // Identical scores really are tied.
        assert!(hits.windows(2).all(|w| w[0].score == w[1].score));
    }

    #[test]
    fn top_k_over_many_candidates_finds_expected() {
        let mut candidates: Vec<String> = (0..20_000)
            .map(|i| format!("src/module_{i}/file_{i}.rs"))
            .collect();
        candidates.push("src/main.rs".to_string());
        let hits = fuzzy_top_k("mrs", &candidates, 5);
        assert_eq!(hits[0].candidate, "src/main.rs");
        assert!(hits.windows(2).all(|w| w[0].score >= w[1].score));
    }

    #[test]
    fn score_and_match_agree() {
        // The score-only path (used in bulk ranking) must agree with the
        // scoring alignment returned by fuzzy_match (used for highlighting).
        for (q, c) in [
            ("mrs", "src/main.rs"),
            ("main", "src/my_app/init.rs"),
            ("fb", "fooBar.rs"),
            ("util", "util/file.rs"),
            ("Mé", "src/Mé.rs"),
            ("xyz", "src/main.rs"),
        ] {
            assert_eq!(
                score_only(q, c),
                fuzzy_match(q, c).map(|m| m.score),
                "{q:?} vs {c:?}"
            );
        }
    }

    #[test]
    fn batch_scores_agree_with_match() {
        let long = "a".repeat(64);
        let candidates = [
            "src/main.rs",
            "src/models.rs",
            "README.md",
            "src/Mé.rs",
            "",
            long.as_str(),
        ];
        for query in ["", "mrs", "Mé", "xyz", "a"] {
            let batch = fuzzy_batch_scores(query, &candidates);
            assert_eq!(batch.len(), candidates.len());
            for (i, candidate) in candidates.iter().enumerate() {
                assert_eq!(
                    batch[i],
                    fuzzy_match(query, candidate).map(|m| m.score),
                    "{query:?} vs {candidate:?}"
                );
            }
        }
        assert!(fuzzy_batch_scores::<&str>("mrs", &[]).is_empty());
    }

    #[test]
    fn fuzzy_score_clamps_negative_alignment_to_zero() {
        // Documented: `fuzzy_score` clamps to a non-negative u32, while
        // `fuzzy_match` reports the raw (here negative) alignment score.
        let candidate = format!("{}z", "a".repeat(200));
        let m = fuzzy_match("z", &candidate).expect("z is a subsequence");
        assert_eq!(m.indices, vec![200]);
        assert!(
            m.score < 0,
            "leading-gap penalty should dominate: {}",
            m.score
        );
        assert_eq!(fuzzy_score("z", &candidate), Some(0));
        assert_eq!(
            fuzzy_batch_scores("z", &[candidate.as_str()]),
            vec![Some(m.score)]
        );
    }

    #[test]
    fn combining_query_uses_char_indices_not_graphemes() {
        // Matching is per scalar: a decomposed query matches the same
        // decomposed candidate char-for-char, and neither form matches
        // the precomposed scalar.
        assert_eq!(indices("e\u{301}", "e\u{301}"), vec![0, 1]);
        assert!(fuzzy_match("e\u{301}", "\u{e9}").is_none());
        assert!(fuzzy_match("\u{e9}", "e\u{301}").is_none());
        assert_eq!(indices("\u{e9}", "x\u{e9}y"), vec![1]);
    }

    #[test]
    fn top_k_with_max_k_returns_all_matches() {
        let candidates = ["src/main.rs", "src/lib.rs", "src/models.rs", "README.md"];
        let hits = fuzzy_top_k("mrs", &candidates, usize::MAX);
        assert_eq!(hits.len(), 2); // main.rs and models.rs only
        assert_eq!(hits[0].candidate, "src/main.rs");
        assert!(hits.windows(2).all(|w| w[0].score >= w[1].score));
        assert!(hits.iter().all(|h| h.candidate != "README.md"));
    }

    /// Independent recomputation of an alignment's score from its indices,
    /// used to check the DP backtracking is honest.
    fn alignment_score(query: &[char], candidate: &[char], positions: &[usize]) -> i32 {
        let start = filename_start(candidate);
        let mut total = 0;
        let mut prev: Option<usize> = None;
        for (i, &pos) in positions.iter().enumerate() {
            total += SCORE_MATCH + exact_bonus(candidate[pos], query[i]);
            let bonus = position_bonus(candidate, pos, start);
            match prev {
                None => {
                    total += bonus + PENALTY_LEADING_PER_CHAR * pos as i32;
                }
                Some(p) if p + 1 == pos => {
                    total += bonus.max(BONUS_CONSECUTIVE);
                }
                Some(p) => {
                    total += bonus + gap_penalty(pos - p - 1);
                }
            }
            prev = Some(pos);
        }
        if let Some(last) = positions.last() {
            total += PENALTY_TRAILING_PER_CHAR * (candidate.len() - 1 - last) as i32;
        }
        total
    }

    fn brute_best(query: &str, candidate: &str) -> Option<i32> {
        let q: Vec<char> = query.chars().collect();
        let c: Vec<char> = candidate.chars().collect();
        if q.is_empty() {
            return Some(0);
        }
        let case_sensitive = is_case_sensitive(query);
        // Enumerate increasing positions over chars directly.
        fn enumerate(
            q: &[char],
            c: &[char],
            case_sensitive: bool,
            from: usize,
            chosen: &mut Vec<usize>,
            best: &mut Option<i32>,
        ) {
            if chosen.len() == q.len() {
                let s = alignment_score(q, c, chosen);
                *best = Some(best.map_or(s, |b| b.max(s)));
                return;
            }
            for pos in from..c.len() {
                if c[pos].fuzzy_eq(q[chosen.len()], case_sensitive) {
                    chosen.push(pos);
                    enumerate(q, c, case_sensitive, pos + 1, chosen, best);
                    chosen.pop();
                }
            }
        }
        let mut best = None;
        let mut chosen = Vec::new();
        enumerate(&q, &c, case_sensitive, 0, &mut chosen, &mut best);
        best
    }

    fn small_string() -> Gen<String> {
        gens::vec(
            gens::constant_from(vec!['a', 'b', 'm', 'r', 's', 'A', 'M', '/', '_', '.', ' ']),
            0..=9,
        )
        .map(|chars| chars.into_iter().collect())
    }

    fn selected_chars(candidate: &str, indices: &[u32]) -> String {
        candidate
            .chars()
            .enumerate()
            .filter(|(i, _)| indices.contains(&(*i as u32)))
            .map(|(_, c)| c)
            .collect()
    }

    /// Invariants of any returned match: one increasing, in-bounds
    /// index per query character, selecting a smart-case-equal char.
    #[test]
    fn match_indices_form_subsequence() {
        property(
            gens::tuple((small_string(), small_string())),
            |_cx, (query, candidate): (String, String)| {
                let case_sensitive = is_case_sensitive(&query);
                if let Some(m) = fuzzy_match(&query, &candidate) {
                    prop_assert_eq!(m.indices.len(), query.chars().count());
                    prop_assert!(m.indices.windows(2).all(|w| w[0] < w[1]));
                    let cand_chars: Vec<char> = candidate.chars().collect();
                    prop_assert!(m.indices.iter().all(|&i| (i as usize) < cand_chars.len()));
                    for (qi, &ci) in query.chars().zip(&m.indices) {
                        let cc = cand_chars[ci as usize];
                        prop_assert!(
                            cc.fuzzy_eq(qi, case_sensitive),
                            "selected {:?} does not match query {:?}",
                            cc,
                            qi
                        );
                    }
                    // Reported indices really achieve the reported score.
                    let positions: Vec<usize> = m.indices.iter().map(|&i| i as usize).collect();
                    let q_chars: Vec<char> = query.chars().collect();
                    if !query.is_empty() {
                        prop_assert_eq!(
                            alignment_score(&q_chars, &cand_chars, &positions),
                            m.score
                        );
                    }
                }
            },
        )
        .runs(256)
        .failure_dir("none")
        .check();
    }

    /// A match exists iff the query is a smart-case subsequence.
    #[test]
    fn match_iff_subsequence() {
        property(
            gens::tuple((small_string(), small_string())),
            |_cx, (query, candidate): (String, String)| {
                let case_sensitive = is_case_sensitive(&query);
                let q: Vec<char> = query.chars().collect();
                let c: Vec<char> = candidate.chars().collect();
                prop_assert_eq!(
                    fuzzy_match(&query, &candidate).is_some(),
                    is_subsequence(&q, &c, case_sensitive)
                );
                prop_assert_eq!(
                    score_only(&query, &candidate),
                    fuzzy_match(&query, &candidate).map(|m| m.score)
                );
            },
        )
        .runs(256)
        .failure_dir("none")
        .check();
    }

    /// The DP alignment is optimal: it scores at least every other
    /// alignment, checked by brute force over all alignments.
    #[test]
    fn match_is_optimal() {
        property(
            gens::tuple((small_string(), small_string())),
            |_cx, (query, candidate): (String, String)| {
                prop_assert_eq!(
                    fuzzy_match(&query, &candidate).map(|m| m.score),
                    brute_best(&query, &candidate)
                );
            },
        )
        .runs(256)
        .failure_dir("none")
        .check();
    }

    /// Top-k results are sorted, bounded, and only contain matches.
    #[test]
    fn top_k_invariants() {
        property(
            gens::tuple((
                small_string(),
                gens::vec(small_string(), 0..=8),
                gens::usize_range(0..=4),
            )),
            |_cx, (query, candidates, k): (String, Vec<String>, usize)| {
                let refs: Vec<&str> = candidates.iter().map(String::as_str).collect();
                let hits = fuzzy_top_k(&query, &refs, k);
                prop_assert!(hits.len() <= k);
                let ordered = hits.windows(2).all(|w| {
                    w[0].score > w[1].score || (w[0].score == w[1].score && w[0].index < w[1].index)
                });
                prop_assert!(ordered);
                for hit in &hits {
                    prop_assert_eq!(hit.candidate, candidates[hit.index].as_str());
                    prop_assert_eq!(
                        Some(hit.score),
                        fuzzy_match(&query, hit.candidate).map(|m| m.score)
                    );
                    prop_assert_eq!(
                        selected_chars(hit.candidate, &hit.indices).chars().count(),
                        query.chars().count()
                    );
                }
                // Every non-returned match scores no better than the worst hit.
                if hits.len() == k && k > 0 {
                    let worst = hits.last().expect("k > 0").score;
                    let returned: std::collections::HashSet<usize> =
                        hits.iter().map(|h| h.index).collect();
                    let worst_index = hits.last().expect("k > 0").index;
                    for (i, cand) in candidates.iter().enumerate() {
                        if !returned.contains(&i) {
                            if let Some(m) = fuzzy_match(&query, cand) {
                                // A strictly better non-returned candidate
                                // would have displaced the worst hit.
                                prop_assert!(
                                    m.score < worst || (m.score == worst && i > worst_index),
                                    "non-returned {cand:?} score {} beats worst hit",
                                    m.score
                                );
                            }
                        }
                    }
                }
            },
        )
        .runs(256)
        .failure_dir("none")
        .check();
    }
}
