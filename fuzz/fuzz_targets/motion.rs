#![no_main]
//! Fuzz target for `kestrel-vim` motions and the motion key parser.
//!
//! Input layout: `[cursor_seed, count_seed, target_seed, ..text_and_keys]`.
//! The text is arbitrary (possibly invalid UTF-8, lossily decoded) file
//! content; every motion variant is applied to it with a derived cursor,
//! count and find target, and the key parser is run over the same bytes.
//! Any panic, or a result outside `0..=len_chars`, is a finding.

use kestrel_vim::motion::{apply_motion, parse_motion, GoalColumn, Motion, MotionContext, MotionSpec};
use libfuzzer_sys::fuzz_target;
use std::num::NonZeroUsize;

fuzz_target!(|data: &[u8]| {
    if data.len() < 3 {
        return;
    }
    let (cursor_seed, count_seed, target_seed) = (data[0], data[1], data[2]);
    let text_owned = String::from_utf8_lossy(&data[3..]).into_owned();
    let text = text_owned.as_str();
    let len_chars = text.chars().count();
    // Deliberately allow cursor == len_chars + 1 to exercise clamping.
    let cursor = (cursor_seed as usize) % (len_chars + 2);
    let count = NonZeroUsize::new((count_seed as usize) % 20);
    let target = char::from(target_seed);

    let motions = [
        Motion::Left,
        Motion::Down,
        Motion::Up,
        Motion::Right,
        Motion::WordForward,
        Motion::WordForwardBig,
        Motion::WordBackward,
        Motion::WordBackwardBig,
        Motion::WordEndForward,
        Motion::WordEndForwardBig,
        Motion::WordEndBackward,
        Motion::WordEndBackwardBig,
        Motion::LineStart,
        Motion::FirstNonBlank,
        Motion::LineEnd,
        Motion::FirstLine,
        Motion::LastLine,
        Motion::FindChar(target),
        Motion::FindCharBackward(target),
        Motion::TillChar(target),
        Motion::TillCharBackward(target),
        Motion::RepeatFind,
        Motion::RepeatFindReverse,
        Motion::Percent,
        Motion::ParagraphForward,
        Motion::ParagraphBackward,
    ];

    for motion in motions {
        for with_count in [None, count] {
            let spec = MotionSpec::new(motion, with_count);
            let mut ctx = MotionContext::new(GoalColumn::Column((cursor_seed % 8) as usize));
            ctx.last_find = Some(kestrel_vim::motion::LastFind {
                ch: target,
                kind: kestrel_vim::motion::FindKind::Till,
                backward: cursor_seed % 2 == 0,
            });
            if let Some(next) = apply_motion(text, cursor, spec, &mut ctx) {
                assert!(
                    next <= len_chars,
                    "motion {motion:?} with count {with_count:?} from {cursor} \
                     on {text:?} produced out-of-bounds offset {next} (len {len_chars})"
                );
            }
            let _ = spec.effect(&ctx);
        }
    }

    // The key parser must never panic on arbitrary bytes.
    let keys = String::from_utf8_lossy(&data[3..]);
    if let Some(spec) = parse_motion(&keys) {
        let mut ctx = MotionContext::default();
        if let Some(next) = apply_motion(text, cursor, spec, &mut ctx) {
            assert!(next <= len_chars);
        }
    }
});
