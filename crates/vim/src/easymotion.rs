//! Easymotion-style jump labels (issue #473): a pure computation
//! over `&str` + char offsets, like [`crate::sneak`].
//!
//! `(easymotion-s)` types a two-character target and
//! `(easymotion-f)` a one-character target; instead of landing on
//! the first match (sneak/`f` semantics), every match ahead of the
//! cursor is assigned a short label and the jump lands on the
//! candidate whose label the user types next. The shell draws the
//! labels at the candidate offsets (the C API carries them in the
//! vim status JSON, like the which-key hints); the *choice* of
//! gesture and key pool here is re-derived from the documented
//! easymotion behaviour — no plugin source used.
//!
//! Scope: forward jumps only (the `s`/`f` plugs). Backward plugs
//! (`(easymotion-b)`/`(easymotion-t)`) are a follow-up.
//!
//! # Example
//!
//! ```
//! use kestrel_vim::easymotion::{EasymotionKind, candidates};
//!
//! let hits = candidates("one two one two one", 0, "on", EasymotionKind::TwoChar);
//! assert_eq!(hits.len(), 2);
//! assert_eq!(hits[0].offset, 8);
//! assert_eq!(hits[0].label, "a");
//! assert_eq!(hits[1].label, "s");
//! ```

/// Which easymotion gesture produced the target: `(easymotion-s)`
/// (two characters) or `(easymotion-f)` (one character).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EasymotionKind {
    /// Two-character target (`(easymotion-s)`), sneak scan semantics.
    TwoChar,
    /// One-character target (`(easymotion-f)`), find scan semantics.
    OneChar,
}

impl EasymotionKind {
    /// The stable code crossing the C boundary (append-only):
    /// `0` = two-char (`s`), `1` = one-char (`f`).
    pub fn from_code(code: i32) -> Option<Self> {
        match code {
            0 => Some(Self::TwoChar),
            1 => Some(Self::OneChar),
            _ => None,
        }
    }
}

/// The outcome of beginning an easymotion label session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EasymotionBegin {
    /// Several candidates: a label session is pending and the next
    /// keypresses pick one (see `VimState::easymotion_labels`).
    Pending,
    /// Exactly one candidate: the jump (or operator) already ran,
    /// no label was needed.
    Jumped,
    /// No candidate (or an invalid target for the kind): nothing
    /// moved, mirroring a sneak/find miss.
    NoMatch,
}

/// One labelled jump target: land (or operate to) `offset`, a char
/// offset into the buffer, when the user types `label`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EasymotionCandidate {
    /// Char offset of the match start (the landing position).
    pub offset: usize,
    /// The keypress label for this candidate (1 or 2 chars).
    pub label: String,
}

/// Label keys, best first: the home row, then the row above, then
/// the row below (the easymotion default order). Every key is a
/// plain printable character so labels type as `Key::Char`.
pub const LABEL_KEYS: &str = "asdfghjkl;qwertyuiopzxcvbnm";

/// Whether `target` is a legal target for `kind`: exactly two
/// chars for [`EasymotionKind::TwoChar`], exactly one for
/// [`EasymotionKind::OneChar`] (counted in chars, not bytes).
pub fn valid_target(kind: EasymotionKind, target: &str) -> bool {
    let n = target.chars().count();
    match kind {
        EasymotionKind::TwoChar => n == 2,
        EasymotionKind::OneChar => n == 1,
    }
}

/// Labels for `n` candidates in proximity order (index 0 is the
/// nearest candidate and gets the best key). Up to the pool size
/// the labels are single characters; past it they are two
/// characters (`aa`, `as`, …) so typing the first character
/// narrows the field to one pool-sized group. Labels are unique
/// and prefix-free (no label is a prefix of another when the
/// scheme is uniform), which the resolver relies on.
fn assign_labels(n: usize) -> Vec<String> {
    let pool: Vec<char> = LABEL_KEYS.chars().collect();
    let p = pool.len();
    (0..n)
        .map(|i| {
            if n <= p {
                pool[i].to_string()
            } else {
                let mut s = String::with_capacity(2);
                s.push(pool[i / p]);
                s.push(pool[i % p]);
                s
            }
        })
        .collect()
}

/// The maximum number of candidates labelled at once: the full
/// two-character label space. Matches past the nearest ones are
/// simply not offered (the user can jump, then jump again).
pub const MAX_CANDIDATES: usize = LABEL_KEYS.len() * LABEL_KEYS.len();

/// Every forward match of `target` after `cursor`, nearest first,
/// with easymotion labels assigned.
///
/// Match semantics mirror the existing scans: a match must start
/// strictly after `cursor` (a match at the cursor itself is not
/// offered) and overlapping matches both count (the start steps
/// by one char), exactly like [`crate::sneak::sneak_target`]. An
/// invalid target for `kind` (see [`valid_target`]) yields no
/// candidates. At most [`MAX_CANDIDATES`] nearest candidates are
/// returned.
pub fn candidates(
    text: &str,
    cursor: usize,
    target: &str,
    kind: EasymotionKind,
) -> Vec<EasymotionCandidate> {
    if !valid_target(kind, target) {
        return Vec::new();
    }
    let pat: Vec<char> = target.chars().collect();
    let chars: Vec<char> = text.chars().collect();
    let cursor = cursor.min(chars.len());
    let mut offsets: Vec<usize> = Vec::new();
    let mut start = cursor + 1;
    while start + pat.len() <= chars.len() && offsets.len() < MAX_CANDIDATES {
        if chars[start..start + pat.len()] == pat[..] {
            offsets.push(start);
        }
        start += 1;
    }
    assign_labels(offsets.len())
        .into_iter()
        .zip(offsets)
        .map(|(label, offset)| EasymotionCandidate { offset, label })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_char_matches_are_labelled_nearest_first() {
        let hits = candidates("one two one two one", 0, "on", EasymotionKind::TwoChar);
        assert_eq!(
            hits,
            vec![
                EasymotionCandidate {
                    offset: 8,
                    label: "a".into()
                },
                EasymotionCandidate {
                    offset: 16,
                    label: "s".into()
                },
            ]
        );
    }

    #[test]
    fn one_char_matches_skip_the_cursor_char() {
        // `f`-style: the char under the cursor is never offered.
        let hits = candidates("axaxax", 0, "a", EasymotionKind::OneChar);
        assert_eq!(
            hits.iter().map(|h| h.offset).collect::<Vec<_>>(),
            vec![2, 4]
        );
        assert_eq!(hits[0].label, "a");
    }

    #[test]
    fn overlapping_matches_both_count() {
        let hits = candidates("aaaa", 0, "aa", EasymotionKind::TwoChar);
        assert_eq!(
            hits.iter().map(|h| h.offset).collect::<Vec<_>>(),
            vec![1, 2]
        );
    }

    #[test]
    fn offsets_are_char_offsets_not_bytes() {
        // `é` is one char (two bytes); offsets must count chars so
        // the shell/bridge can land without byte translation.
        // Byte offset of `a` here is 4; char offset is 2.
        let hits = candidates("ééazé", 0, "az", EasymotionKind::TwoChar);
        assert_eq!(hits.iter().map(|h| h.offset).collect::<Vec<_>>(), vec![2]);
    }

    #[test]
    fn invalid_targets_yield_no_candidates() {
        assert!(candidates("hello", 0, "l", EasymotionKind::TwoChar).is_empty());
        assert!(candidates("hello", 0, "llo", EasymotionKind::TwoChar).is_empty());
        assert!(candidates("hello", 0, "ll", EasymotionKind::OneChar).is_empty());
        assert!(candidates("hello", 0, "", EasymotionKind::OneChar).is_empty());
        assert!(candidates("", 0, "a", EasymotionKind::OneChar).is_empty());
        // Cursor past the end clamps instead of panicking.
        assert!(candidates("hello", 99, "l", EasymotionKind::OneChar).is_empty());
    }

    #[test]
    fn labels_expand_to_two_chars_past_the_pool() {
        // 40 overlapping `aa` matches in a run of `a`s: past the
        // 27-key pool every label is two chars, unique, and the
        // first char groups them (typing it narrows to <= pool).
        let text = "a".repeat(50);
        let hits = candidates(&text, 0, "aa", EasymotionKind::TwoChar);
        assert_eq!(hits.len(), 48);
        assert!(hits.iter().all(|h| h.label.chars().count() == 2));
        let unique: std::collections::HashSet<&str> =
            hits.iter().map(|h| h.label.as_str()).collect();
        assert_eq!(unique.len(), hits.len());
        assert_eq!(hits[0].label, "aa");
        assert_eq!(hits[1].label, "as");
        assert_eq!(hits[27].label, "sa");
        // Offsets stay in proximity order with labels.
        assert_eq!(hits[0].offset, 1);
        assert_eq!(hits[47].offset, 48);
    }

    #[test]
    fn candidate_count_is_capped_at_the_label_space() {
        let text = "a".repeat(2000);
        let hits = candidates(&text, 0, "aa", EasymotionKind::TwoChar);
        assert_eq!(hits.len(), MAX_CANDIDATES);
        assert_eq!(hits[0].offset, 1);
        assert_eq!(hits[MAX_CANDIDATES - 1].offset, MAX_CANDIDATES);
    }

    #[test]
    fn kind_codes_round_trip() {
        assert_eq!(EasymotionKind::from_code(0), Some(EasymotionKind::TwoChar));
        assert_eq!(EasymotionKind::from_code(1), Some(EasymotionKind::OneChar));
        assert_eq!(EasymotionKind::from_code(2), None);
        assert_eq!(EasymotionKind::from_code(-1), None);
    }
}
