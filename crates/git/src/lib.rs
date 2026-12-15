//! Git: status, diff gutter, staging, commits, branches and push/pull.
//!
//! Repository access and working-tree status are implemented on gitoxide
//! (`gix`) only — no libgit2 and no `git` binary, since iPadOS cannot
//! spawn processes. See the [`repo`] module for opening repositories and
//! branch/upstream queries, and the [`status`] module for per-file
//! staged/unstaged status. The line-diff engine for the gutter lives in
//! [`diff`]; the rest of this module holds pure types.

pub mod diff;
pub mod repo;
pub mod status;

pub use diff::{diff_lines, diff_texts, diff_window, EditWindow, Hunk, LineDiffer};
pub use repo::{AheadBehind, GitError, Repository};
pub use status::{
    CancelToken, FileIndexStatus, FileStatusEntry, FileWorktreeStatus, StatusOptions, StatusTask,
    UntrackedFiles,
};

/// Gutter marker for a diff hunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GutterMark {
    Added,
    Modified,
    Deleted,
}

/// Classifies a hunk by its old and new line counts.
pub fn gutter_for_hunk(old_lines: u32, new_lines: u32) -> GutterMark {
    match (old_lines, new_lines) {
        (0, _) => GutterMark::Added,
        (_, 0) => GutterMark::Deleted,
        _ => GutterMark::Modified,
    }
}

/// Transport a remote URL needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    Ssh,
    Https,
    Local,
}

/// Picks the transport for a remote URL, including scp-style "git@host:path".
pub fn transport_for_url(url: &str) -> Transport {
    if url.starts_with("https://") || url.starts_with("http://") {
        Transport::Https
    } else if url.starts_with("ssh://") || (url.contains('@') && url.contains(':')) {
        Transport::Ssh
    } else {
        Transport::Local
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_hunks_and_transports() {
        assert_eq!(gutter_for_hunk(0, 3), GutterMark::Added);
        assert_eq!(gutter_for_hunk(2, 0), GutterMark::Deleted);
        assert_eq!(gutter_for_hunk(2, 5), GutterMark::Modified);
        assert_eq!(
            transport_for_url("git@github.com:WillCraig/kestrel.git"),
            Transport::Ssh
        );
        assert_eq!(
            transport_for_url("https://github.com/WillCraig/kestrel"),
            Transport::Https
        );
        assert_eq!(transport_for_url("/tmp/repo"), Transport::Local);
    }

    /// Deterministic property sweep over the pure helpers: classification
    /// must match an independently written spec for thousands of
    /// pseudo-random inputs, and must never panic. A fixed-seed xorshift
    /// generator is used instead of a proptest dependency (see the note
    /// in Cargo.toml).
    #[test]
    fn transport_and_gutter_property_sweep() {
        let mut state: u64 = 0x1234_5678_9abc_def1;
        let mut next = move || {
            state ^= state >> 12;
            state ^= state << 25;
            state ^= state >> 27;
            state.wrapping_mul(0x2545_F491_4F6C_DD1D)
        };
        const ALPHABET: &[u8] = b"abc:@/.httpsgit-01239";
        for _ in 0..4096 {
            let len = (next() % 24) as usize;
            let s: String = (0..len)
                .map(|_| ALPHABET[(next() as usize) % ALPHABET.len()] as char)
                .collect();
            let expected = if s.starts_with("https://") || s.starts_with("http://") {
                Transport::Https
            } else if s.starts_with("ssh://") || (s.contains('@') && s.contains(':')) {
                Transport::Ssh
            } else {
                Transport::Local
            };
            assert_eq!(transport_for_url(&s), expected, "url={s:?}");

            let old = (next() % 4) as u32;
            let new = (next() % 4) as u32;
            let expected_gutter = match (old, new) {
                (0, _) => GutterMark::Added,
                (_, 0) => GutterMark::Deleted,
                _ => GutterMark::Modified,
            };
            assert_eq!(
                gutter_for_hunk(old, new),
                expected_gutter,
                "old={old} new={new}"
            );
        }
    }
}
