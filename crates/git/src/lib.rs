//! Git: status, diff gutter, staging, commits, branches and push/pull.
//!
//! Will be implemented on gitoxide (gix). The line-diff engine for the
//! gutter lives in [`diff`]; the rest of this module holds pure types.

pub mod diff;

pub use diff::{diff_lines, diff_texts, diff_window, EditWindow, Hunk, LineDiffer};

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
}
