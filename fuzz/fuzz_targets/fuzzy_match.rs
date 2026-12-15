//! Fuzz target for the fuzzy matcher (`kestrel-search::fuzzy`).
//!
//! The input splits into a derived query and candidate at a derived
//! byte boundary. Any match must satisfy the documented alignment
//! contract (one strictly-increasing char index per query char, in
//! range, equal under the smart-case rule), `fuzzy_score` must agree,
//! and `fuzzy_top_k` over a small derived candidate list must return a
//! score-ordered prefix with consistent indices.
//!
//! Run: `cargo fuzz run fuzzy_match` (requires nightly + cargo-fuzz).

#![no_main]

use kestrel_search::{fuzzy_match, fuzzy_score, fuzzy_top_k};
use libfuzzer_sys::fuzz_target;

const MAX_CHARS: usize = 256;

fn cap(s: &str) -> String {
    s.chars().take(MAX_CHARS).collect()
}

fn chars_equal(query: &str, a: char, b: char) -> bool {
    let case_sensitive = query.chars().any(char::is_uppercase);
    if case_sensitive {
        a == b
    } else {
        a == b || a.to_lowercase().eq(b.to_lowercase())
    }
}

fn check_match(query: &str, candidate: &str, matched: &kestrel_search::FuzzyMatch) {
    let q: Vec<char> = query.chars().collect();
    let c: Vec<char> = candidate.chars().collect();
    assert_eq!(matched.indices.len(), q.len(), "one index per query char");
    let mut prev: Option<usize> = None;
    for (i, &idx) in matched.indices.iter().enumerate() {
        let idx = usize::try_from(idx).unwrap_or(usize::MAX);
        assert!(idx < c.len(), "index in range");
        assert!(prev.is_none_or(|p| idx > p), "indices strictly increase");
        assert!(
            chars_equal(query, q[i], c[idx]),
            "matched chars equal (smart case): {:?} vs {:?}",
            q[i],
            c[idx]
        );
        prev = Some(idx);
    }
}

fuzz_target!(|data: &[u8]| {
    if data.len() < 3 {
        return;
    }
    let split = usize::from(data[0]) % (data.len() + 1);
    let query = cap(&String::from_utf8_lossy(&data[1..split.max(1)]));
    let candidate = cap(&String::from_utf8_lossy(&data[split..]));
    let query = if split == 0 { String::new() } else { query };

    if let Some(matched) = fuzzy_match(&query, &candidate) {
        check_match(&query, &candidate, &matched);
        assert_eq!(
            fuzzy_score(&query, &candidate),
            Some(u32::try_from(matched.score.max(0)).unwrap_or(u32::MAX)),
            "score wrapper agrees"
        );
    } else {
        assert_eq!(fuzzy_score(&query, &candidate), None);
        assert!(!query.is_empty(), "empty query always matches");
    }

    // Top-k over a handful of derived candidates.
    let pieces: Vec<String> = candidate.split('/').take(8).map(cap).collect();
    let k = usize::from(data[1]) % 6;
    let top = fuzzy_top_k(&query, &pieces, k);
    assert!(top.len() <= k.min(pieces.len()));
    for pair in top.windows(2) {
        assert!(pair[0].score >= pair[1].score, "results score-ordered");
    }
    for entry in &top {
        assert!(entry.index < pieces.len());
        assert_eq!(entry.indices.len(), query.chars().count());
        let via_match = fuzzy_match(&query, &pieces[entry.index]);
        assert!(via_match.is_some(), "top-k candidate matches");
    }
});
