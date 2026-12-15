//! Project: worktrees, file watching, ignore rules and the file tree.
//!
//! The worktree scanner lives in [`scan`]: a parallel walk honouring
//! `.gitignore`/`.ignore` and the default ignored dirs, producing a
//! [`scan::FileTree`] with stable entry ids that supports incremental
//! single-directory rescans.
//!
//! The [`fs`] module holds the rooted async filesystem abstraction
//! ([`fs::Fs`], [`fs::LocalFs`], [`fs::FakeFs`]) shared by local and
//! remote project code.

pub mod fs;
pub mod scan;

pub use scan::{EntryId, EntryKind, FileEntry, FileTree, RescanReport, ScanError, ScanOptions};

use std::path::Path;

/// Directory names skipped by default when scanning a worktree.
pub const DEFAULT_IGNORED_DIRS: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    ".build",
    "DerivedData",
    "__pycache__",
];

/// Whether any component of "path" is a default-ignored directory.
pub fn is_default_ignored(path: &Path) -> bool {
    path.components().any(|c| {
        c.as_os_str()
            .to_str()
            .is_some_and(|s| DEFAULT_IGNORED_DIRS.contains(&s))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignores_build_dirs() {
        assert!(is_default_ignored(Path::new("app/node_modules/x.js")));
        assert!(is_default_ignored(Path::new("target/debug/a")));
        assert!(!is_default_ignored(Path::new("src/main.rs")));
    }
}
