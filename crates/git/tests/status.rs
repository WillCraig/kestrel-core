//! Behaviour tests for repository opening and working-tree status.
//!
//! Fixture repositories are built with the `git` CLI **in tests only**:
//! the shipped code is gix-only (iPadOS cannot spawn processes), but test
//! fixtures need to reach every git state (conflicts, renames, upstream
//! tracking refs, …) and the CLI is the dependable way to construct them
//! exactly as a user's repository would look. CI runners (ubuntu/macos)
//! always have `git`; the tests fail loudly if it is missing rather than
//! silently skipping.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use kestrel_git::{
    CancelToken, FileIndexStatus, FileStatusEntry, FileWorktreeStatus, GitError, Repository,
    StatusOptions, UntrackedFiles,
};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "kestrel-git-test-{}-{label}-{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn run_git(dir: &Path, args: &[&str]) -> (bool, String) {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap_or_else(|_| {
            panic!("failed to spawn `git` — integration tests require the git CLI")
        });
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    (output.status.success(), format!("{stdout}{stderr}"))
}

/// A fixture repository in a fresh temp dir, cleaned up on drop.
struct TestRepo {
    dir: PathBuf,
}

impl TestRepo {
    /// `git init -b main` with a deterministic identity configured.
    fn new() -> Self {
        let dir = temp_dir("repo");
        let repo = TestRepo { dir };
        repo.git_ok(&["init", "-b", "main"]);
        repo.configure_identity();
        repo
    }

    fn configure_identity(&self) {
        self.git_ok(&["config", "user.email", "kestrel-test@example.com"]);
        self.git_ok(&["config", "user.name", "Kestrel Test"]);
        self.git_ok(&["config", "commit.gpgsign", "false"]);
    }

    fn path(&self) -> &Path {
        &self.dir
    }

    fn git_status(&self, args: &[&str]) -> (bool, String) {
        run_git(&self.dir, args)
    }

    fn git_ok(&self, args: &[&str]) {
        let (ok, out) = self.git_status(args);
        assert!(ok, "git {args:?} failed in {:?}:\n{out}", self.dir);
    }

    fn write(&self, rel: &str, contents: &str) {
        let path = self.dir.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent dirs");
        }
        fs::write(&path, contents).unwrap_or_else(|e| panic!("write {path:?}: {e}"));
    }

    fn commit_all(&self, message: &str) {
        self.git_ok(&["add", "-A"]);
        self.git_ok(&["commit", "-m", message]);
    }

    fn open(&self) -> Repository {
        Repository::open(&self.dir).expect("open fixture repo")
    }

    fn status(&self) -> Vec<FileStatusEntry> {
        self.open().status().expect("status of fixture repo")
    }

    /// Status with untracked files reported individually (exact paths).
    fn status_files(&self) -> Vec<FileStatusEntry> {
        self.open()
            .status_with_options(
                &StatusOptions {
                    untracked: UntrackedFiles::Files,
                    include_ignored: false,
                },
                &CancelToken::default(),
            )
            .expect("status of fixture repo")
    }
}

impl Drop for TestRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn find<'a>(entries: &'a [FileStatusEntry], path: &str) -> Option<&'a FileStatusEntry> {
    entries.iter().find(|e| e.path == Path::new(path))
}

fn seeded_repo() -> TestRepo {
    let repo = TestRepo::new();
    repo.write("tracked.txt", "one\n");
    repo.commit_all("seed");
    repo
}

#[test]
fn clean_repo_has_empty_status_branch_and_head() {
    let repo = seeded_repo();
    assert!(repo.status().is_empty());
    let repo = repo.open();
    assert_eq!(repo.branch_name().as_deref(), Some("main"));
    assert_eq!(repo.ahead_behind().unwrap(), None, "no upstream configured");
    assert_eq!(repo.head_oid().map(|s| s.len()), Some(40));
    assert!(!repo.is_bare());
    assert_eq!(repo.work_dir(), Some(repo.path().parent().unwrap()));
}

#[test]
fn modified_unstaged() {
    let repo = seeded_repo();
    repo.write("tracked.txt", "two (longer)\n");
    let entries = repo.status();
    let entry = find(&entries, "tracked.txt").expect("modified entry");
    assert_eq!(entry.index_status, FileIndexStatus::Unmodified);
    assert_eq!(entry.worktree_status, FileWorktreeStatus::Modified);
}

#[test]
fn modified_staged() {
    let repo = seeded_repo();
    repo.write("tracked.txt", "two\n");
    repo.git_ok(&["add", "tracked.txt"]);
    let entries = repo.status();
    let entry = find(&entries, "tracked.txt").expect("staged entry");
    assert_eq!(entry.index_status, FileIndexStatus::Modified);
    assert_eq!(entry.worktree_status, FileWorktreeStatus::Unmodified);
}

#[test]
fn modified_both_axes() {
    let repo = seeded_repo();
    repo.write("tracked.txt", "two\n");
    repo.git_ok(&["add", "tracked.txt"]);
    repo.write("tracked.txt", "three\n");
    let entries = repo.status();
    let entry = find(&entries, "tracked.txt").expect("both-axes entry");
    assert_eq!(entry.index_status, FileIndexStatus::Modified);
    assert_eq!(entry.worktree_status, FileWorktreeStatus::Modified);
}

#[test]
fn added_staged() {
    let repo = seeded_repo();
    repo.write("new.txt", "brand new\n");
    repo.git_ok(&["add", "new.txt"]);
    let entries = repo.status();
    let entry = find(&entries, "new.txt").expect("added entry");
    assert_eq!(entry.index_status, FileIndexStatus::Added);
    assert_eq!(entry.worktree_status, FileWorktreeStatus::Unmodified);
}

#[test]
fn deleted_unstaged() {
    let repo = seeded_repo();
    fs::remove_file(repo.path().join("tracked.txt")).unwrap();
    let entries = repo.status();
    let entry = find(&entries, "tracked.txt").expect("deleted entry");
    assert_eq!(entry.index_status, FileIndexStatus::Unmodified);
    assert_eq!(entry.worktree_status, FileWorktreeStatus::Deleted);
}

#[test]
fn deleted_staged() {
    let repo = seeded_repo();
    repo.git_ok(&["rm", "-q", "tracked.txt"]);
    let entries = repo.status();
    let entry = find(&entries, "tracked.txt").expect("staged-deleted entry");
    assert_eq!(entry.index_status, FileIndexStatus::Deleted);
    assert_eq!(entry.worktree_status, FileWorktreeStatus::Unmodified);
}

#[test]
fn untracked_file() {
    let repo = seeded_repo();
    repo.write("new.txt", "untracked\n");
    let entries = repo.status_files();
    let entry = find(&entries, "new.txt").expect("untracked entry");
    assert_eq!(entry.index_status, FileIndexStatus::Unmodified);
    assert_eq!(entry.worktree_status, FileWorktreeStatus::Untracked);
}

#[test]
fn untracked_directory_collapsed_vs_files() {
    let repo = seeded_repo();
    repo.write("sub/a.txt", "a\n");
    repo.write("sub/b.txt", "b\n");

    let collapsed = repo.status();
    let collapsed_entries: Vec<&FileStatusEntry> = collapsed
        .iter()
        .filter(|e| e.worktree_status == FileWorktreeStatus::Untracked)
        .collect();
    assert_eq!(
        collapsed_entries.len(),
        1,
        "collapsed mode reports the directory once: {collapsed:?}"
    );
    assert_eq!(collapsed_entries[0].path, Path::new("sub"));

    let files = repo.status_files();
    assert!(find(&files, "sub/a.txt").is_some(), "files mode: {files:?}");
    assert!(find(&files, "sub/b.txt").is_some(), "files mode: {files:?}");
    assert!(find(&files, "sub").is_none(), "files mode has no dir entry");
}

#[test]
fn ignored_excluded_by_default_included_on_request() {
    let repo = TestRepo::new();
    repo.write(".gitignore", "*.log\n");
    repo.write("tracked.txt", "one\n");
    repo.commit_all("seed");
    repo.write("debug.log", "noise\n");

    let default = repo.status_files();
    assert!(
        find(&default, "debug.log").is_none(),
        "ignored files are hidden by default: {default:?}"
    );
    assert!(default.is_empty(), "nothing else changed: {default:?}");

    let with_ignored = repo
        .open()
        .status_with_options(
            &StatusOptions {
                untracked: UntrackedFiles::Files,
                include_ignored: true,
            },
            &CancelToken::default(),
        )
        .expect("status with ignored");
    let entry = find(&with_ignored, "debug.log").expect("ignored entry present");
    assert_eq!(entry.worktree_status, FileWorktreeStatus::Ignored);
    assert!(!entry.has_uncommitted_changes());
}

#[test]
fn staged_rename_exact() {
    let repo = seeded_repo();
    repo.git_ok(&["mv", "tracked.txt", "renamed.txt"]);
    let entries = repo.status();
    let entry = find(&entries, "renamed.txt").expect("rename destination");
    assert_eq!(entry.index_status, FileIndexStatus::Renamed);
    assert_eq!(entry.rename_from, Some(PathBuf::from("tracked.txt")));
    assert!(
        find(&entries, "tracked.txt").is_none(),
        "rename source must not appear separately: {entries:?}"
    );
}

#[test]
fn staged_rename_with_edit_is_add_plus_delete() {
    // Documented limitation (exact object-id rename detection): a
    // renamed-and-modified file is Deleted + Added until similarity-based
    // detection lands.
    let repo = seeded_repo();
    repo.git_ok(&["mv", "tracked.txt", "renamed.txt"]);
    repo.write("renamed.txt", "completely different content\n");
    repo.git_ok(&["add", "renamed.txt"]);

    let entries = repo.status();
    assert_eq!(
        find(&entries, "tracked.txt").map(|e| e.index_status),
        Some(FileIndexStatus::Deleted)
    );
    let added = find(&entries, "renamed.txt").expect("added entry");
    assert_eq!(added.index_status, FileIndexStatus::Added);
    assert_eq!(added.rename_from, None);
}

#[cfg(unix)]
#[test]
fn typechange_symlink_unstaged() {
    let repo = seeded_repo();
    let tracked = repo.path().join("tracked.txt");
    fs::remove_file(&tracked).unwrap();
    std::os::unix::fs::symlink("missing-target", &tracked).unwrap();

    let entries = repo.status();
    let entry = find(&entries, "tracked.txt").expect("typechange entry");
    assert_eq!(entry.worktree_status, FileWorktreeStatus::TypeChanged);
}

#[cfg(unix)]
#[test]
fn exec_bit_change_is_modified() {
    use std::os::unix::fs::PermissionsExt;
    let repo = seeded_repo();
    let tracked = repo.path().join("tracked.txt");
    let mut perms = fs::metadata(&tracked).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&tracked, perms).unwrap();

    let entries = repo.status();
    let entry = find(&entries, "tracked.txt").expect("exec-bit entry");
    assert_eq!(entry.worktree_status, FileWorktreeStatus::Modified);
    assert_eq!(entry.index_status, FileIndexStatus::Unmodified);
}

#[test]
fn merge_conflict_is_conflicted() {
    let repo = TestRepo::new();
    repo.write("tracked.txt", "base\n");
    repo.commit_all("base");

    repo.git_ok(&["checkout", "-b", "feature"]);
    repo.write("tracked.txt", "feature\n");
    repo.git_ok(&["commit", "-am", "feature change"]);

    repo.git_ok(&["checkout", "main"]);
    repo.write("tracked.txt", "main\n");
    repo.git_ok(&["commit", "-am", "main change"]);

    let (merged, _out) = repo.git_status(&["merge", "feature"]);
    assert!(!merged, "merge must conflict");

    let entries = repo.status();
    let entry = find(&entries, "tracked.txt").expect("conflicted entry");
    assert!(entry.is_conflicted(), "entry: {entry:?}");
    assert_eq!(entry.index_status, FileIndexStatus::Conflicted);
}

#[test]
fn intent_to_add() {
    let repo = seeded_repo();
    repo.write("new.txt", "about to be added\n");
    repo.git_ok(&["add", "-N", "new.txt"]);

    let entries = repo.status();
    let entry = find(&entries, "new.txt").expect("intent-to-add entry");
    assert_eq!(entry.worktree_status, FileWorktreeStatus::IntentToAdd);
}

#[test]
fn empty_repo_unborn_branch() {
    let repo = TestRepo::new();
    let repo_handle = repo.open();
    assert_eq!(repo_handle.branch_name().as_deref(), Some("main"));
    assert_eq!(repo_handle.head_oid(), None);
    assert_eq!(repo_handle.ahead_behind().unwrap(), None);

    repo.write("new.txt", "x\n");
    let entries = repo.status_files();
    let entry = find(&entries, "new.txt").expect("untracked in empty repo");
    assert_eq!(entry.worktree_status, FileWorktreeStatus::Untracked);

    repo.git_ok(&["add", "new.txt"]);
    let entries = repo.status();
    let entry = find(&entries, "new.txt").expect("staged in empty repo");
    assert_eq!(entry.index_status, FileIndexStatus::Added);
}

/// Build (bare remote, clone of it) with one seed commit on `main`.
/// The clone is ready for ahead/behind experiments.
fn upstream_and_clone() -> (TestRepo, TestRepo) {
    let seed = TestRepo::new();
    seed.write("tracked.txt", "seed\n");
    seed.commit_all("seed");

    let bare_dir = temp_dir("bare");
    let bare = TestRepo { dir: bare_dir };
    bare.git_ok(&["init", "--bare", "-b", "main"]);
    seed.git_ok(&["remote", "add", "origin", bare.path().to_str().unwrap()]);
    seed.git_ok(&["push", "origin", "main"]);

    let clone_dir = temp_dir("clone");
    let clone = TestRepo { dir: clone_dir };
    clone.git_ok(&[
        "-c",
        "protocol.file.allow=always",
        "clone",
        bare.path().to_str().unwrap(),
        clone.path().to_str().unwrap(),
    ]);
    clone.configure_identity();
    (bare, clone)
}

fn second_clone(bare: &TestRepo, label: &str) -> TestRepo {
    let dir = temp_dir(label);
    let clone = TestRepo { dir };
    clone.git_ok(&[
        "-c",
        "protocol.file.allow=always",
        "clone",
        bare.path().to_str().unwrap(),
        clone.path().to_str().unwrap(),
    ]);
    clone.configure_identity();
    clone
}

#[test]
fn ahead_of_upstream() {
    let (_bare, work) = upstream_and_clone();
    work.write("tracked.txt", "ahead\n");
    work.git_ok(&["commit", "-am", "local commit"]);

    let ab = work
        .open()
        .ahead_behind()
        .expect("ahead/behind")
        .expect("upstream exists");
    assert_eq!((ab.ahead, ab.behind), (1, 0));
}

#[test]
fn behind_after_fetch() {
    let (bare, work) = upstream_and_clone();
    let other = second_clone(&bare, "other");
    other.write("tracked.txt", "remote\n");
    other.git_ok(&["commit", "-am", "remote commit"]);
    other.git_ok(&["push", "origin", "main"]);

    work.git_ok(&["fetch", "origin"]);
    let ab = work
        .open()
        .ahead_behind()
        .expect("ahead/behind")
        .expect("upstream exists");
    assert_eq!((ab.ahead, ab.behind), (0, 1));
}

#[test]
fn ahead_and_behind_diverged() {
    let (bare, work) = upstream_and_clone();
    let other = second_clone(&bare, "other");
    other.write("tracked.txt", "remote\n");
    other.git_ok(&["commit", "-am", "remote commit"]);
    other.git_ok(&["push", "origin", "main"]);

    work.write("tracked.txt", "local\n");
    work.git_ok(&["commit", "-am", "local commit"]);
    work.git_ok(&["fetch", "origin"]);

    let ab = work
        .open()
        .ahead_behind()
        .expect("ahead/behind")
        .expect("upstream exists");
    assert_eq!((ab.ahead, ab.behind), (1, 1));
}

#[test]
fn discover_from_subdir_and_open_errors() {
    let repo = seeded_repo();
    let deep = repo.path().join("src/deep/nested");
    fs::create_dir_all(&deep).unwrap();

    let discovered = Repository::discover(&deep).expect("discover from subdir");
    assert_eq!(discovered.branch_name().as_deref(), Some("main"));
    assert_eq!(discovered.work_dir(), Some(repo.path()));

    assert!(Repository::open(repo.path().join("does-not-exist")).is_err());
    let plain = temp_dir("plain");
    assert!(
        Repository::open(&plain).is_err(),
        "a plain directory is not a repository"
    );
    let _ = fs::remove_dir_all(&plain);
}

#[test]
fn bare_repository_status_errors_but_branch_works() {
    let bare_dir = temp_dir("bareonly");
    let bare = TestRepo { dir: bare_dir };
    bare.git_ok(&["init", "--bare", "-b", "main"]);

    let repo = bare.open();
    assert!(repo.is_bare());
    assert_eq!(repo.work_dir(), None);
    assert_eq!(repo.branch_name().as_deref(), Some("main"));
    let result = repo.status();
    assert!(
        result.is_err(),
        "bare repositories have no worktree status: {result:?}"
    );
}

#[test]
fn status_is_sorted_by_path() {
    let repo = seeded_repo();
    repo.write("zeta.txt", "z\n");
    repo.write("alpha.txt", "a\n");
    repo.write("mid/beta.txt", "b\n");

    let entries = repo.status_files();
    let paths: Vec<&Path> = entries.iter().map(|e| e.path.as_path()).collect();
    let mut sorted = paths.clone();
    sorted.sort();
    assert_eq!(paths, sorted);
    assert_eq!(entries.len(), 3);
}

#[test]
fn pre_cancelled_status_aborts() {
    let repo = seeded_repo();
    let token = CancelToken::new();
    token.cancel();
    let result = repo
        .open()
        .status_with_options(&StatusOptions::default(), &token);
    assert!(
        matches!(result, Err(GitError::Cancelled)),
        "pre-cancelled status must abort: {result:?}"
    );
}

#[test]
fn spawn_status_matches_status() {
    let repo = seeded_repo();
    repo.write("tracked.txt", "changed\n");
    repo.write("new.txt", "untracked\n");

    let synchronous = repo.status();
    let spawned = repo
        .open()
        .spawn_status(StatusOptions::default())
        .expect("spawn status thread")
        .join()
        .expect("spawned status");
    assert_eq!(spawned, synchronous);
}

#[test]
fn same_handle_status_reflects_own_stage_immediately() {
    // Regression: status used to read gix's mtime-validated index
    // snapshot, so a stage (index rewrite by this very handle)
    // landing in the same mtime tick was invisible to the next
    // status on the same handle. Status must read the index fresh.
    let repo = TestRepo::new();
    repo.write("tracked.txt", "one\n");
    repo.commit_all("seed");

    let handle = repo.open();
    assert!(handle.status().expect("clean status").is_empty());

    // Loop: a single pass can accidentally cross an mtime tick
    // between snapshot and rewrite and pass even with the stale
    // snapshot bug; repeated passes make that implausible while
    // remaining deterministic once status reads the index fresh.
    for i in 0..25 {
        repo.write("tracked.txt", &format!("content {i}\n"));
        let entries = handle.status().expect("modified status");
        assert_eq!(entries.len(), 1, "iteration {i}");
        // Index axis intentionally not asserted here: from iteration
        // 1 on, the index holds the previous iteration's staged
        // content, which legitimately differs from HEAD.
        assert_eq!(entries[0].worktree_status, FileWorktreeStatus::Modified);

        handle.stage_file("tracked.txt").expect("stage file");
        let entries = handle.status().expect("staged status");
        assert_eq!(
            entries.len(),
            1,
            "iteration {i}: same-handle status after stage: {entries:?}"
        );
        assert_eq!(entries[0].index_status, FileIndexStatus::Modified);
        assert_eq!(entries[0].worktree_status, FileWorktreeStatus::Unmodified);
    }
}

#[test]
fn spawn_status_can_be_cancelled() {
    // A repo with enough files that the worker cannot plausibly finish
    // before the immediately-following cancel lands.
    let repo = TestRepo::new();
    for i in 0..2000 {
        repo.write(&format!("dir/file_{i}.txt"), "content\n");
    }
    repo.commit_all("many files");

    let task = repo
        .open()
        .spawn_status(StatusOptions::default())
        .expect("spawn");
    task.cancel();
    let result = task.join();
    assert!(
        matches!(result, Err(GitError::Cancelled)),
        "cancelled spawn must abort: {result:?}"
    );
}
