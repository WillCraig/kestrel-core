//! Fuzz target for cursor movement (`kestrel-editor::movement`).
//!
//! Arbitrary text and probe positions (including past-the-end and
//! mid-grapheme offsets): every motion must land inside the text on a
//! grapheme boundary (or exactly at the clamp), grapheme steps must be
//! inverse at boundaries, word-forward iteration must strictly increase
//! to the end, and vertical moves must stay in range. The first bytes
//! select the motion; the rest is lossily-decoded text (capped).
//!
//! Run: `cargo fuzz run movement` (requires nightly + cargo-fuzz).

#![no_main]

use kestrel_editor::movement::{
    apply_motion, is_grapheme_boundary, next_grapheme, next_word_start, prev_grapheme, Motion,
    WordKind,
};
use libfuzzer_sys::fuzz_target;

const MAX_CHARS: usize = 1024;

fn motions() -> [Motion; 18] {
    [
        Motion::GraphemeLeft,
        Motion::GraphemeRight,
        Motion::WordForward(WordKind::Word),
        Motion::WordForward(WordKind::Subword),
        Motion::WordBackward(WordKind::Word),
        Motion::WordBackward(WordKind::Subword),
        Motion::WordEnd(WordKind::Word),
        Motion::WordEnd(WordKind::Subword),
        Motion::LineStart,
        Motion::SmartLineStart,
        Motion::LineEnd,
        Motion::ParagraphForward,
        Motion::ParagraphBackward,
        Motion::DocumentStart,
        Motion::DocumentEnd,
        Motion::Up,
        Motion::Down,
        Motion::GraphemeLeft,
    ]
}

fuzz_target!(|data: &[u8]| {
    if data.len() < 6 {
        return;
    }
    let text: String = String::from_utf8_lossy(&data[6..])
        .chars()
        .take(MAX_CHARS)
        .collect();
    let len = text.chars().count();
    let probe_raw = usize::from(data[0]) * 257 + usize::from(data[1]);
    let probes = [
        0usize,
        1,
        probe_raw,
        probe_raw % (len + 2),
        len,
        len + 1,
        usize::MAX,
    ];

    for motion in motions() {
        for &pos in &probes {
            let (next, goal) = apply_motion(&text, pos, motion, None);
            assert!(next <= len, "{motion:?} from {pos} lands in range");
            match motion {
                Motion::Up | Motion::Down => {}
                _ => assert_eq!(goal, None, "{motion:?} resets goal column"),
            }
            if !matches!(motion, Motion::Up | Motion::Down) {
                assert!(
                    is_grapheme_boundary(&text, next),
                    "{motion:?} from {pos} lands on a grapheme boundary (got {next})"
                );
            }
            let (next_goal, _) = apply_motion(&text, pos, motion, Some(usize::MAX));
            assert!(next_goal <= len);
        }
    }

    // Grapheme steps: monotone, in range, and inverse at boundaries.
    let mut pos = 0;
    let mut steps = 0;
    while pos < len {
        let next = next_grapheme(&text, pos);
        assert!(next > pos && next <= len, "next_grapheme advances");
        assert!(is_grapheme_boundary(&text, next));
        assert_eq!(prev_grapheme(&text, next), pos, "grapheme steps invert");
        pos = next;
        steps += 1;
        assert!(steps <= len, "grapheme walk terminates");
    }
    assert_eq!(next_grapheme(&text, usize::MAX), len);
    assert_eq!(prev_grapheme(&text, usize::MAX), prev_grapheme(&text, len));

    // Word-forward iteration strictly increases and reaches the end.
    for kind in [WordKind::Word, WordKind::Subword] {
        let mut pos = 0;
        let mut steps = 0;
        while pos < len {
            let next = next_word_start(&text, pos, kind);
            assert!(next > pos && next <= len, "next_word_start advances");
            pos = next;
            steps += 1;
            assert!(steps <= len + 1, "word walk terminates");
        }
        assert_eq!(next_word_start(&text, usize::MAX, kind), len);
    }
});
