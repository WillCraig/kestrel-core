//! Visual-block → multi-cursor mapping (issue #52 acceptance:
//! "Visual block maps to multi-cursor").
//!
//! The editor maps each [`VisualState::selections`] range onto one
//! multi-cursor selection; applying a delete to those ranges (highest
//! offset first, as multi-cursor edit transactions do) must reproduce
//! the blockwise operator result exactly.

use kestrel_vim::operator::Operator;
use kestrel_vim::visual::{apply_visual_operator, VisualKind, VisualState};

fn apply_ranges_bottom_up(
    text: &str,
    ranges: &[std::ops::Range<usize>],
    replacement: &str,
) -> String {
    let mut chars: Vec<char> = text.chars().collect();
    let mut sorted: Vec<std::ops::Range<usize>> = ranges.to_vec();
    sorted.sort_by_key(|r| r.start);
    for r in sorted.iter().rev() {
        let repl: Vec<char> = replacement.chars().collect();
        let tail: Vec<char> = chars[r.end..].to_vec();
        chars.truncate(r.start);
        chars.extend(repl);
        chars.extend(tail);
    }
    chars.iter().collect()
}

#[test]
fn block_selections_delete_like_multi_cursor() {
    let text = "abcd\nefgh\nijkl\nmnop";
    let state = VisualState::new(VisualKind::Block, 1); // anchor 'b' col 1
                                                        // Head on line 3 col 2 ('k'; line 3 is offsets 10..14).
    let sel = state.selection(text, 12);
    let via_ranges = apply_ranges_bottom_up(text, &sel.ranges, "");
    let via_op = apply_visual_operator(text, &sel, Operator::Delete, 4);
    assert_eq!(via_ranges, via_op.text);
    assert_eq!(via_ranges, "ad\neh\nil\nmnop");
    // The editor-facing ranges are sorted, non-overlapping, in bounds.
    let ranges = state.selections(text, 12);
    assert_eq!(ranges.len(), 3);
    for w in ranges.windows(2) {
        assert!(w[0].end <= w[1].start);
    }
    assert!(ranges.iter().all(|r| r.end <= text.chars().count()));
}

#[test]
fn block_selections_with_dollar_cover_line_tails() {
    let text = "a\nabcd\nab";
    let mut state = VisualState::new(VisualKind::Block, 0);
    state.to_eol = true;
    let sel = state.selection(text, 0);
    assert_eq!(sel.ranges, vec![0..1]);
    let sel = state.selection(text, 4); // line 2 'd' col 3, stretched by $
                                        // A block change deletes the segments; typed text is replicated
                                        // per line by the state layer on <Esc> (insert-at-block-edge).
    let via_ranges = apply_ranges_bottom_up(text, &sel.ranges, "");
    let via_op = apply_visual_operator(text, &sel, Operator::Change, 4);
    assert_eq!(via_ranges, via_op.text);
    assert_eq!(via_ranges, "\n\nab");
    assert_eq!(via_op.content.as_ref().unwrap().text, "a\nabcd");
}
