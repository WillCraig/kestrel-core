#![no_main]

//! Fuzz target: untrusted pattern bytes (literal and regex) over
//! untrusted buffer contents through the editor find/replace engine
//! (`kestrel-editor::find`, issue #55).
//!
//! Input layout: `data[0]` packs the find options (bit 0:
//! case-sensitive, bit 1: whole-word, bit 2: regex); the rest is split
//! in half into pattern bytes and haystack bytes, both lossily decoded
//! and size-bounded so one iteration stays cheap.
//!
//! Invariants asserted on every run:
//! * compiling/searching never panics, whatever the pattern bytes are
//!   (invalid regexes and empty patterns are errors, not panics);
//! * matches are ascending, non-overlapping, and within the buffer;
//! * `find_all` agrees with lazy iteration;
//! * `replace_all` reports exactly the matches `find_all` found and
//!   its single transaction undoes back to the original text;
//! * repeated `add_next_occurrence` reaches `None` within a bounded
//!   number of steps (no re-adding covered occurrences forever).

use kestrel_buffer::Buffer;
use kestrel_editor::{
    add_next_occurrence, find_all, find_iter, replace_all, select_all_occurrences, FindOptions,
    SelectionSet,
};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if data.len() < 2 {
        return;
    }
    let options = FindOptions::default()
        .with_case_sensitive(data[0] & 1 != 0)
        .with_whole_word(data[0] & 2 != 0)
        .with_regex(data[0] & 4 != 0);

    let split = 1 + (data.len() - 1) / 2;
    let pattern: String = String::from_utf8_lossy(&data[1..split])
        .chars()
        .take(64)
        .collect();
    if pattern.is_empty() {
        return;
    }
    let text: String = String::from_utf8_lossy(&data[split..])
        .chars()
        .take(4096)
        .collect();
    let len_chars = text.chars().count();
    let buffer = Buffer::from_text(&text);

    // Lazy iteration with invariant checks (bounded count).
    let mut iterated = Vec::new();
    if let Ok(mut iter) = find_iter(&buffer, &pattern, &options) {
        let mut previous_end = 0usize;
        while iterated.len() < 200 {
            let Some(found) = iter.next_match() else {
                break;
            };
            assert!(found.start() >= previous_end, "matches must not overlap");
            assert!(found.end() <= len_chars, "match end past buffer");
            previous_end = found.end();
            iterated.push(found);
        }
    }

    // find_all must agree with iteration when the count is bounded.
    let Ok(all) = find_all(&buffer, &pattern, &options) else {
        return; // invalid regex (empty pattern handled above)
    };
    if all.len() <= 200 {
        assert_eq!(all, iterated, "find_all must equal lazy iteration");
    } else {
        assert_eq!(all[..200], iterated[..], "iterator prefix must match");
    }

    // Select-all yields a properly merged, sorted selection set.
    if let Ok(selections) = select_all_occurrences(&buffer, &pattern, &options) {
        let mut previous_end: Option<usize> = None;
        for sel in selections.as_slice() {
            assert!(sel.end() <= len_chars);
            if let Some(end) = previous_end {
                assert!(sel.start() > end, "selections must be merged");
            }
            previous_end = Some(sel.end());
        }
    }

    // Repeated add-next must terminate promptly.
    let mut current = SelectionSet::default();
    let mut steps = 0usize;
    while let Some(set) = add_next_occurrence(&buffer, &pattern, &options, &current)
        .expect("add_next must not error after find_all succeeded")
    {
        current = set;
        steps += 1;
        assert!(
            steps <= all.len() + 1,
            "add_next must reach None within the match count"
        );
    }

    // Replace-all round-trips through its inverse transaction.
    let mut replaced = Buffer::from_text(&text);
    let outcome = replace_all(&mut replaced, &pattern, &options, "X$1Y")
        .expect("replace_all must not error after find_all succeeded");
    assert_eq!(
        outcome.replacements,
        all.len(),
        "replace_all must replace every match"
    );
    let mut undone = Buffer::from_text(&replaced.text());
    outcome.outcome.transaction.apply_inverse(&mut undone);
    assert_eq!(undone.text(), text, "undo must restore the original text");
});
