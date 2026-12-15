#![no_main]
//! Fuzz target for `kestrel-vim` visual selections and operators.
//!
//! Input layout: `[anchor_seed, head_seed, op_seed, ..text]`.
//! Arbitrary (lossy UTF-8) text with derived anchor/head offsets runs
//! through every visual kind and operator; any panic or out-of-bounds
//! range/cursor is a finding.

use kestrel_vim::operator::Operator;
use kestrel_vim::visual::{apply_visual_operator, selection_range, VisualKind};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if data.len() < 3 {
        return;
    }
    let (a_seed, h_seed, op_seed) = (data[0], data[1], data[2]);
    let text_owned = String::from_utf8_lossy(&data[3..]).into_owned();
    let text = text_owned.as_str();
    let len_chars = text.chars().count();
    // Deliberately allow offsets past the end to exercise clamping.
    let anchor = (a_seed as usize) % (len_chars + 2);
    let head = (h_seed as usize) % (len_chars + 2);
    let ops = [
        Operator::Delete,
        Operator::Change,
        Operator::Yank,
        Operator::IndentRight,
        Operator::IndentLeft,
        Operator::Equal,
        Operator::ToggleCase,
        Operator::Lowercase,
        Operator::Uppercase,
    ];
    let op = ops[(op_seed as usize) % ops.len()];
    let sw = 1 + (op_seed as usize % 8);

    for kind in [VisualKind::Char, VisualKind::Line, VisualKind::Block] {
        for to_eol in [false, true] {
            let sel = selection_range(text, anchor, head, kind, to_eol);
            let mut prev_end = 0;
            for r in &sel.ranges {
                assert!(r.start >= prev_end && r.start <= r.end && r.end <= len_chars.max(1),
                    "bad range {r:?} kind={kind:?} text={text:?}");
                prev_end = r.end;
            }
            let out = apply_visual_operator(text, &sel, op, sw);
            assert!(out.cursor <= out.text.chars().count(),
                "cursor out of bounds: op={op:?} kind={kind:?} text={text:?}");
            let _ = sel.content(text);
            let _ = sel.op_range(&text.chars().collect::<Vec<_>>());
        }
    }
});
