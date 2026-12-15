#![no_main]

//! Fuzz target: arbitrary bytes as the finder query + path list through
//! the incremental file-finder index (issue #56).
//!
//! The input is lossy-decoded and split on newlines: line 0 is the query
//! (capped), the rest are candidate paths (capped in count and length).
//! Paths reach the index exactly as a hostile filesystem could present
//! them — `..` escapes, duplicate separators, non-ASCII text, huge
//! components — because the scanner hands the finder whatever the disk
//! contains.
//!
//! Invariants asserted on every run:
//! * no operation panics, whatever the paths/query bytes are;
//! * every hit's indices are strictly increasing, in bounds for the
//!   display string, one per query character, and select smart-case
//!   equal characters;
//! * hits are in non-increasing combined-score order and every hit is
//!   actually indexed;
//! * the empty query returns the whole (capped) index.

use kestrel_search::finder::{FinderConfig, FinderEvent, FinderIndex};
use libfuzzer_sys::fuzz_target;
use std::path::PathBuf;

fuzz_target!(|data: &[u8]| {
    let text = String::from_utf8_lossy(data);
    let mut lines = text.lines();
    let Some(query_line) = lines.next() else {
        return;
    };
    let query: String = query_line.chars().take(48).collect();
    let paths: Vec<PathBuf> = lines
        .take(32)
        .map(|line| PathBuf::from(line.chars().take(240).collect::<String>()))
        .collect();
    if paths.is_empty() {
        return;
    }

    let config = FinderConfig {
        history_capacity: 8,
        ..FinderConfig::default()
    };
    let mut index = FinderIndex::from_paths(&paths, config);

    // Deterministic pseudo-random op stream derived from the input, so
    // crashes replay byte-for-byte.
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15 ^ u64::from(data.len() as u32);
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    for _ in 0..16 {
        let pick = (next() as usize) % paths.len();
        let other = (next() as usize) % paths.len();
        let at = next() % 1_000_000;
        match next() % 6 {
            0 => {
                index.record_access_at(&paths[pick], at);
            }
            1 => {
                index.set_open_at(&paths[pick], next() % 2 == 0, at);
            }
            2 => {
                index.apply(FinderEvent::Renamed {
                    from: paths[pick].clone(),
                    to: paths[other].clone(),
                });
            }
            3 => {
                index.apply(FinderEvent::Removed(paths[pick].clone()));
            }
            4 => {
                index.remove_under(&paths[pick]);
            }
            _ => {
                index.rename_under(&paths[pick], &paths[other]);
            }
        }
    }

    let now = 2_000_000u64;
    let case_sensitive = query.chars().any(char::is_uppercase);
    let query_len = query.chars().count();
    let hits = index.query_at(&query, 16, now);
    assert!(hits.len() <= 16);
    let mut previous_score = i32::MAX;
    for hit in &hits {
        assert!(index.contains(hit.path), "hit path must be indexed");
        assert!(hit.score <= previous_score, "hits must be score-ordered");
        previous_score = hit.score;
        assert_eq!(hit.score, hit.fuzzy_score.saturating_add(hit.boost));
        if query_len == 0 {
            assert!(hit.indices.is_empty());
            continue;
        }
        assert_eq!(hit.indices.len(), query_len);
        let display_chars: Vec<char> = hit.display.chars().collect();
        let mut previous: Option<u32> = None;
        for (qi, &ci) in query.chars().zip(&hit.indices) {
            assert!(
                previous.is_none_or(|prev| ci > prev),
                "indices strictly increasing"
            );
            previous = Some(ci);
            let selected = display_chars[ci as usize];
            let equal = if case_sensitive {
                selected == qi
            } else {
                selected.to_lowercase().eq(qi.to_lowercase())
            };
            assert!(equal, "selected {selected:?} must match query {qi:?}");
        }
    }

    if query.is_empty() {
        assert_eq!(hits.len(), index.len().min(16));
    }
});
