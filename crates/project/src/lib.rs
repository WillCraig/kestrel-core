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
//!
//! The [`recovery`] module is the crash-recovery swap store
//! ([`recovery::RecoveryStore`], issue #451): durable per-buffer
//! autosave entries over any [`fs::Fs`] backend, so an app crash or
//! jetsam cannot take unsaved edits with it.

pub mod fs;
pub mod recovery;
pub mod scan;

pub use recovery::{
    content_hash, id_for_key, RecoveryConfig, RecoveryEntry, RecoveryError, RecoveryStore,
};

pub use scan::{EntryId, EntryKind, FileEntry, FileTree, RescanReport, ScanError, ScanOptions};

use std::path::Path;

/// Directory names skipped by default when scanning a worktree.
///
/// `build` and `.gradle` cover Gradle output/cache trees (the AoC
/// Java projects): without them a scan walks generated sources,
/// classes and test reports. The prune applies to directories only,
/// and `ScanOptions { use_default_ignores: false, .. }` opts out for
/// projects that keep real sources in a folder named `build`.
pub const DEFAULT_IGNORED_DIRS: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    ".build",
    ".gradle",
    "build",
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

    #[test]
    fn ignores_gradle_output_dirs() {
        assert!(is_default_ignored(Path::new(
            "build/classes/java/main/Day01.class"
        )));
        assert!(is_default_ignored(Path::new(".gradle/8.5/checksums.bin")));
        // Lookalike names are not pruned (whole-component match).
        assert!(!is_default_ignored(Path::new(
            "buildSrc/src/main/java/Build.java"
        )));
        // The prune is name-based at any depth, like `target/`; a
        // project with real sources under a `build/` folder opts out
        // via `ScanOptions::use_default_ignores: false`.
        assert!(is_default_ignored(Path::new("src/build/Day01.java")));
    }
}
