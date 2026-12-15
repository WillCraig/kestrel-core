//! Git: status, diff gutter, staging, commits, branches and push/pull.
//!
//! Repository access and working-tree status are implemented on gitoxide
//! (`gix`) only — no libgit2 and no `git` binary, since iPadOS cannot
//! spawn processes. See the [`repo`] module for opening repositories and
//! branch/upstream queries, and the [`status`] module for per-file
//! staged/unstaged status. The line-diff engine for the gutter lives in
//! [`diff`]; the rest of this module holds pure types.

pub mod branch;
pub mod commit;
pub mod diff;
pub mod gutter;
pub mod log;
pub mod repo;
pub mod stage;
pub mod status;
pub mod transport;

pub use branch::BranchInfo;
pub use commit::{
    clean_commit_message, default_commit_template, CommitDetails, CommitOptions, Identity,
};
pub use diff::{diff_lines, diff_texts, diff_window, EditWindow, Hunk, LineDiffer};
pub use gutter::{BaseSource, BufferGutter, GutterTask, GutterUpdate, HunkPreview};
pub use log::{CommitInfo, LogOptions};
pub use repo::{AheadBehind, GitError, Repository};
pub use stage::{apply_hunks_to, discard_hunk_text, stage_hunk_text, unstage_hunk_text};
pub use status::{
    CancelToken, FileIndexStatus, FileStatusEntry, FileWorktreeStatus, StatusOptions, StatusTask,
    UntrackedFiles,
};
pub use transport::{
    Credential, CredentialProvider, CredentialRequest, FetchOutcome, FetchedRefUpdate,
    ProgressEvent, ProgressSink, PullOutcome, PushOutcome, PushRefOutcome, RemoteOptions,
    RemoteRef, SshAuthProvider, SshTarget,
};

/// Gutter marker for a diff hunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GutterMark {
    Added,
    Modified,
    Deleted,
}

/// Classifies a hunk by its old and new line counts.
///
/// A degenerate empty hunk (`0` old, `0` new) classifies as
/// [`GutterMark::Modified`]: real diffs never emit one, and "modified"
/// is the least surprising bucket for a no-op hunk.
pub fn gutter_for_hunk(old_lines: u32, new_lines: u32) -> GutterMark {
    match (old_lines, new_lines) {
        (0, 0) => GutterMark::Modified,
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
///
/// Scheme matching is case-insensitive (URL schemes are). Scp-like
/// syntax requires an `@` and a `:` with no `/` before the colon, and
/// never matches local paths: strings starting with `/`, `.`, or `~`,
/// or a Windows drive prefix (`C:`), are always local. A bare
/// `user@host` without a colon is not scp-like (git requires the
/// colon) and reports as local, matching git's own parsing.
pub fn transport_for_url(url: &str) -> Transport {
    if has_scheme_prefix(url, "https://") || has_scheme_prefix(url, "http://") {
        Transport::Https
    } else if has_scheme_prefix(url, "ssh://") || is_scp_like(url) {
        Transport::Ssh
    } else {
        Transport::Local
    }
}

/// Case-insensitive ASCII prefix check (URL schemes are case-insensitive).
fn has_scheme_prefix(url: &str, prefix: &str) -> bool {
    let bytes = url.as_bytes();
    bytes.len() >= prefix.len() && bytes[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

/// Whether `url` looks like scp-style `[user@]host:path` SSH syntax
/// (with the `@` required, matching prior intent) rather than a local
/// path that merely contains `@` and `:`.
fn is_scp_like(url: &str) -> bool {
    if url.starts_with(['/', '.', '~']) {
        return false;
    }
    let bytes = url.as_bytes();
    // Windows drive prefix, e.g. `C:\repos\...` or `C:repos\...`.
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return false;
    }
    let Some(colon) = url.find(':') else {
        return false;
    };
    let host_part = &url[..colon];
    !host_part.contains('/') && host_part.contains('@')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_hunks_and_transports() {
        assert_eq!(gutter_for_hunk(0, 3), GutterMark::Added);
        assert_eq!(gutter_for_hunk(2, 0), GutterMark::Deleted);
        assert_eq!(gutter_for_hunk(2, 5), GutterMark::Modified);
        assert_eq!(gutter_for_hunk(0, 0), GutterMark::Modified);
        assert_eq!(
            transport_for_url("git@github.com:WillCraig/kestrel.git"),
            Transport::Ssh
        );
        assert_eq!(
            transport_for_url("https://github.com/WillCraig/kestrel"),
            Transport::Https
        );
        assert_eq!(transport_for_url("/tmp/repo"), Transport::Local);
        // Schemes are case-insensitive.
        assert_eq!(
            transport_for_url("HTTPS://github.com/x/y"),
            Transport::Https
        );
        assert_eq!(
            transport_for_url("SSH://git@github.com/x/y"),
            Transport::Ssh
        );
        // Local paths containing `@`/`:` are not scp-like.
        assert_eq!(transport_for_url("/tmp/foo@bar:baz"), Transport::Local);
        assert_eq!(transport_for_url("./foo@bar:baz"), Transport::Local);
        assert_eq!(transport_for_url("~/foo@bar:baz"), Transport::Local);
        assert_eq!(transport_for_url(r"C:\repos\@foo:bar"), Transport::Local);
        // No colon: not scp-like (git requires it).
        assert_eq!(transport_for_url("git@github.com"), Transport::Local);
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
        const ALPHABET: &[u8] = b"abcCHPS:@/.httpsgit-01239~\\";
        // Independently re-encoded spec (not a call into the impl):
        // case-insensitive schemes; scp-like needs `@` before a `:`
        // with no preceding `/`, and excludes local-path prefixes.
        fn spec_transport(s: &str) -> Transport {
            let lower = s.to_ascii_lowercase();
            if lower.starts_with("https://") || lower.starts_with("http://") {
                return Transport::Https;
            }
            if lower.starts_with("ssh://") {
                return Transport::Ssh;
            }
            if s.starts_with(['/', '.', '~']) {
                return Transport::Local;
            }
            let b = s.as_bytes();
            if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
                return Transport::Local;
            }
            match s.find(':') {
                Some(colon) => {
                    let host = &s[..colon];
                    if !host.contains('/') && host.contains('@') {
                        Transport::Ssh
                    } else {
                        Transport::Local
                    }
                }
                None => Transport::Local,
            }
        }
        for _ in 0..4096 {
            let len = (next() % 24) as usize;
            let s: String = (0..len)
                .map(|_| ALPHABET[(next() as usize) % ALPHABET.len()] as char)
                .collect();
            assert_eq!(transport_for_url(&s), spec_transport(&s), "url={s:?}");

            let old = (next() % 4) as u32;
            let new = (next() % 4) as u32;
            let expected_gutter = match (old, new) {
                (0, 0) => GutterMark::Modified,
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
