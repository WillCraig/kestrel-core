//! Sneak-style two-character jump (issue #209): a pure search over
//! `&str` + char offsets, like [`crate::motion`].
//!
//! `s{aa}` jumps forward to the next occurrence of the two
//! characters, `S{aa}` backward; the cursor lands on the first
//! character of the match. A count jumps to the nth match. Matches
//! may overlap. This is the documented vim-sneak / IdeaVim `sneak`
//! gesture re-derived from its behaviour — no plugin source used.
//! The motion is only bound when sneak is enabled on the state
//! (it rebinds `s`/`S`); see [`crate::state::VimState::set_sneak`].
//!
//! # Example
//!
//! ```
//! use kestrel_vim::sneak::sneak_target;
//!
//! assert_eq!(sneak_target("hello world hello", 0, "lo", false, 1), Some(3));
//! assert_eq!(sneak_target("hello world hello", 0, "lo", false, 2), Some(15));
//! assert_eq!(sneak_target("hello world hello", 16, "lo", true, 1), Some(15));
//! ```

/// The char offset where the `count`-th occurrence of `needle`
/// starts, searching forward from `cursor` (matches starting after
/// `cursor`) or backward (matches starting before `cursor`).
/// `needle` is a two-character string; a needle of any other length
/// is searched as-is. Returns `None` when fewer than `count`
/// matches exist in that direction.
pub fn sneak_target(
    text: &str,
    cursor: usize,
    needle: &str,
    backward: bool,
    count: usize,
) -> Option<usize> {
    let chars: Vec<char> = text.chars().collect();
    let pat: Vec<char> = needle.chars().collect();
    if pat.is_empty() || count == 0 || chars.is_empty() {
        return None;
    }
    let cursor = cursor.min(chars.len());
    let mut found = 0usize;
    if backward {
        // Match starts are `< cursor`, highest first; overlapping
        // matches count (the start steps by one char).
        let mut start = cursor.saturating_sub(1);
        loop {
            if start + pat.len() <= chars.len() && chars[start..start + pat.len()] == pat[..] {
                found += 1;
                if found == count {
                    return Some(start);
                }
            }
            if start == 0 {
                return None;
            }
            start -= 1;
        }
    } else {
        let mut start = cursor + 1;
        while start + pat.len() <= chars.len() {
            if chars[start..start + pat.len()] == pat[..] {
                found += 1;
                if found == count {
                    return Some(start);
                }
            }
            start += 1;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forward_and_backward_counts() {
        let text = "hello world hello";
        assert_eq!(sneak_target(text, 0, "lo", false, 1), Some(3));
        assert_eq!(sneak_target(text, 0, "lo", false, 2), Some(15));
        assert_eq!(sneak_target(text, 0, "lo", false, 3), None);
        assert_eq!(sneak_target(text, 16, "lo", true, 1), Some(15));
        assert_eq!(sneak_target(text, 16, "lo", true, 2), Some(3));
        assert_eq!(sneak_target(text, 16, "zz", true, 1), None);
    }

    #[test]
    fn overlapping_and_cursor_edges() {
        // Overlapping matches step by one char.
        assert_eq!(sneak_target("aaaa", 0, "aa", false, 2), Some(2));
        assert_eq!(sneak_target("aaaa", 4, "aa", true, 2), Some(1));
        // A match starting at the cursor itself is skipped both ways.
        assert_eq!(sneak_target("lo lo", 0, "lo", false, 1), Some(3));
        assert_eq!(sneak_target("lo lo", 3, "lo", true, 1), Some(0));
        // Empty inputs never match.
        assert_eq!(sneak_target("", 0, "aa", false, 1), None);
        assert_eq!(sneak_target("aa", 0, "", false, 1), None);
        assert_eq!(sneak_target("aa", 0, "aa", false, 0), None);
        // Cursor past the end clamps instead of panicking.
        assert_eq!(sneak_target("aa", 99, "aa", true, 1), Some(0));
    }
}
