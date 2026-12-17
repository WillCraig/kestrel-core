//! Behaviour tests for staging/unstaging files and hunks and for
//! discarding hunks.
//!
//! Fixture repositories are built with the `git` CLI **in tests only**
//! (same rationale as `tests/status.rs`): the shipped code is
//! gix-only, but fixtures must reach real git states, and assertions
//! cross-check the index through the CLI (`git show :path`,
//! `git ls-files -s`) as well as through `kestrel-git`'s own status, so
//! a subtly corrupt index cannot pass by agreeing with itself.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use kestrel_git::{
    diff_texts, CancelToken, FileIndexStatus, FileStatusEntry, FileWorktreeStatus, GitError, Hunk,
    Repository, StatusOptions, UntrackedFiles,
};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "kestrel-git-stage-test-{}-{label}-{n}",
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

struct TestRepo {
    dir: PathBuf,
}

impl TestRepo {
    fn new() -> Self {
        let dir = temp_dir("repo");
        let repo = TestRepo { dir };
        repo.git_ok(&["init", "-b", "main"]);
        repo.git_ok(&["config", "user.email", "kestrel-test@example.com"]);
        repo.git_ok(&["config", "user.name", "Kestrel Test"]);
        repo.git_ok(&["config", "commit.gpgsign", "false"]);
        repo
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

    fn git_out(&self, args: &[&str]) -> String {
        let (ok, out) = self.git_status(args);
        assert!(ok, "git {args:?} failed:\n{out}");
        out
    }

    fn write(&self, rel: &str, contents: &str) {
        self.write_bytes(rel, contents.as_bytes());
    }

    fn write_bytes(&self, rel: &str, contents: &[u8]) {
        let path = self.dir.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent dirs");
        }
        fs::write(&path, contents).unwrap_or_else(|e| panic!("write {path:?}: {e}"));
    }

    fn read(&self, rel: &str) -> String {
        fs::read_to_string(self.dir.join(rel)).expect("read fixture file")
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

    fn entry(&self, path: &str) -> FileStatusEntry {
        find(&self.status(), path)
            .cloned()
            .unwrap_or_else(|| panic!("no status entry for {path}"))
    }

    /// Content of `path` in the index, via the git CLI.
    fn index_content(&self, path: &str) -> String {
        self.git_out(&["show", &format!(":{path}")])
            .trim_end_matches('\n')
            .to_string()
    }

    fn index_bytes(&self) -> Vec<u8> {
        fs::read(self.dir.join(".git/index")).expect("read .git/index")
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

const EIGHT_LINES: &str = "line1\nline2\nline3\nline4\nline5\nline6\nline7\nline8\n";
/// Two edits with four unchanged lines between them: two hunks.
const EIGHT_LINES_EDITED: &str = "line1\nLINE2\nline3\nline4\nline5\nline6\nLINE7\nline8\n";
const ONLY_FIRST_EDIT: &str = "line1\nLINE2\nline3\nline4\nline5\nline6\nline7\nline8\n";
const ONLY_SECOND_EDIT: &str = "line1\nline2\nline3\nline4\nline5\nline6\nLINE7\nline8\n";

fn seeded_repo() -> TestRepo {
    let repo = TestRepo::new();
    repo.write("tracked.txt", "one\n");
    repo.commit_all("seed");
    repo
}

fn seeded_eight_line_repo() -> TestRepo {
    let repo = TestRepo::new();
    repo.write("tracked.txt", EIGHT_LINES);
    repo.commit_all("seed");
    repo
}

#[test]
fn stage_modified_file() {
    let repo = seeded_repo();
    repo.write("tracked.txt", "two (longer)\n");
    repo.open().stage_file("tracked.txt").unwrap();

    let entry = repo.entry("tracked.txt");
    assert_eq!(entry.index_status, FileIndexStatus::Modified);
    assert_eq!(entry.worktree_status, FileWorktreeStatus::Unmodified);
    assert_eq!(repo.index_content("tracked.txt"), "two (longer)");
    assert!(
        !repo.path().join(".git/index.lock").exists(),
        "index lock must not be left behind"
    );
}

#[test]
fn stage_untracked_and_deleted_files() {
    let repo = seeded_repo();
    repo.write("new.txt", "brand new\n");
    fs::remove_file(repo.path().join("tracked.txt")).unwrap();

    let repo_handle = repo.open();
    repo_handle
        .stage_files([Path::new("new.txt"), Path::new("tracked.txt")])
        .unwrap();

    let entries = repo.status();
    let added = find(&entries, "new.txt").expect("added entry");
    assert_eq!(added.index_status, FileIndexStatus::Added);
    assert_eq!(added.worktree_status, FileWorktreeStatus::Unmodified);
    let deleted = find(&entries, "tracked.txt").expect("deleted entry");
    assert_eq!(deleted.index_status, FileIndexStatus::Deleted);
    assert_eq!(repo.index_content("new.txt"), "brand new");
    assert!(
        !repo.git_status(&["show", ":tracked.txt"]).0,
        "deleted path must be gone from the index"
    );
}

#[test]
fn stage_files_invalid_path_aborts_whole_batch_atomically() {
    let repo = seeded_repo();
    repo.write("tracked.txt", "changed\n");
    repo.write("other.txt", "other\n");
    repo.git_ok(&["add", "other.txt"]);
    repo.git_ok(&["commit", "-m", "add other"]);
    repo.write("other.txt", "other changed\n");

    let before = repo.index_bytes();
    let result = repo
        .open()
        .stage_files([Path::new("tracked.txt"), Path::new("../evil.txt")]);
    assert!(
        matches!(result, Err(GitError::InvalidPath(_))),
        "{result:?}"
    );
    assert_eq!(
        repo.index_bytes(),
        before,
        "a rejected batch must not touch the index at all"
    );

    // The valid batch then stages both files in one go.
    repo.open()
        .stage_files([Path::new("tracked.txt"), Path::new("other.txt")])
        .unwrap();
    let entries = repo.status();
    for path in ["tracked.txt", "other.txt"] {
        assert_eq!(
            find(&entries, path).map(|e| e.index_status),
            Some(FileIndexStatus::Modified),
            "{path} staged: {entries:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn stage_exec_bit_and_symlink() {
    use std::os::unix::fs::PermissionsExt;
    let repo = seeded_repo();
    let tracked = repo.path().join("tracked.txt");
    let mut perms = fs::metadata(&tracked).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&tracked, perms).unwrap();
    repo.open().stage_file("tracked.txt").unwrap();
    let ls = repo.git_out(&["ls-files", "-s", "tracked.txt"]);
    assert!(ls.starts_with("100755 "), "exec bit staged: {ls}");

    // Replace with a symlink and stage the type change.
    fs::remove_file(&tracked).unwrap();
    std::os::unix::fs::symlink("some-target", &tracked).unwrap();
    repo.open().stage_file("tracked.txt").unwrap();
    let ls = repo.git_out(&["ls-files", "-s", "tracked.txt"]);
    assert!(ls.starts_with("120000 "), "symlink staged: {ls}");
    assert_eq!(repo.index_content("tracked.txt"), "some-target");
}

#[test]
fn unstage_modified_added_and_deleted_files() {
    let repo = seeded_repo();
    repo.write("tracked.txt", "two\n");
    repo.write("added.txt", "added\n");
    let handle = repo.open();
    handle
        .stage_files([Path::new("tracked.txt"), Path::new("added.txt")])
        .unwrap();

    handle
        .unstage_files([Path::new("tracked.txt"), Path::new("added.txt")])
        .unwrap();
    let entries = repo.status_files();
    let modified = find(&entries, "tracked.txt").expect("modified entry");
    assert_eq!(modified.index_status, FileIndexStatus::Unmodified);
    assert_eq!(modified.worktree_status, FileWorktreeStatus::Modified);
    assert_eq!(repo.index_content("tracked.txt"), "one");
    let added = find(&entries, "added.txt").expect("untracked again");
    assert_eq!(added.worktree_status, FileWorktreeStatus::Untracked);

    // Staged deletion unstages back to the HEAD entry.
    fs::remove_file(repo.path().join("tracked.txt")).unwrap();
    handle.stage_file("tracked.txt").unwrap();
    assert_eq!(
        find(&repo.status(), "tracked.txt").map(|e| e.index_status),
        Some(FileIndexStatus::Deleted)
    );
    repo.write("tracked.txt", "one\n");
    handle.unstage_file("tracked.txt").unwrap();
    assert!(
        find(&repo.status(), "tracked.txt").is_none(),
        "restored tracked.txt is clean again: {:?}",
        repo.status()
    );
}

#[test]
fn stage_one_hunk_of_two() {
    let repo = seeded_eight_line_repo();
    repo.write("tracked.txt", EIGHT_LINES_EDITED);
    let hunks = diff_texts(EIGHT_LINES, EIGHT_LINES_EDITED);
    assert_eq!(hunks.len(), 2, "fixture must produce two hunks: {hunks:?}");

    repo.open().stage_hunk("tracked.txt", &hunks[0]).unwrap();
    assert_eq!(
        repo.index_content("tracked.txt"),
        ONLY_FIRST_EDIT.trim_end_matches('\n'),
        "only the first hunk is staged"
    );
    let entry = repo.entry("tracked.txt");
    assert_eq!(entry.index_status, FileIndexStatus::Modified);
    assert_eq!(
        entry.worktree_status,
        FileWorktreeStatus::Modified,
        "second hunk still unstaged"
    );
}

#[test]
fn stage_multiple_hunks_then_unstage_one() {
    let repo = seeded_eight_line_repo();
    repo.write("tracked.txt", EIGHT_LINES_EDITED);
    let hunks = diff_texts(EIGHT_LINES, EIGHT_LINES_EDITED);
    assert_eq!(hunks.len(), 2);

    let handle = repo.open();
    handle.stage_hunks("tracked.txt", &hunks).unwrap();
    assert_eq!(
        repo.index_content("tracked.txt"),
        EIGHT_LINES_EDITED.trim_end_matches('\n')
    );
    let entry = repo.entry("tracked.txt");
    assert_eq!(entry.worktree_status, FileWorktreeStatus::Unmodified);

    // Unstage the first hunk: the index keeps only the second edit.
    handle.unstage_hunk("tracked.txt", &hunks[0]).unwrap();
    assert_eq!(
        repo.index_content("tracked.txt"),
        ONLY_SECOND_EDIT.trim_end_matches('\n')
    );
    let entry = repo.entry("tracked.txt");
    assert_eq!(entry.worktree_status, FileWorktreeStatus::Modified);
}

#[test]
fn unstage_hunks_all_the_way_restores_head_content() {
    let repo = seeded_eight_line_repo();
    repo.write("tracked.txt", EIGHT_LINES_EDITED);
    let hunks = diff_texts(EIGHT_LINES, EIGHT_LINES_EDITED);
    let handle = repo.open();
    handle.stage_hunks("tracked.txt", &hunks).unwrap();
    // Hunks between HEAD and the (now fully staged) index are the same.
    handle.unstage_hunks("tracked.txt", &hunks).unwrap();
    assert_eq!(
        repo.index_content("tracked.txt"),
        EIGHT_LINES.trim_end_matches('\n')
    );
    let entry = repo.entry("tracked.txt");
    assert_eq!(entry.index_status, FileIndexStatus::Unmodified);
    assert_eq!(entry.worktree_status, FileWorktreeStatus::Modified);
}

#[test]
fn discard_hunk_requires_confirmation_and_leaves_file_untouched() {
    let repo = seeded_eight_line_repo();
    repo.write("tracked.txt", EIGHT_LINES_EDITED);
    let hunks = diff_texts(EIGHT_LINES, EIGHT_LINES_EDITED);

    let result = repo.open().discard_hunk("tracked.txt", &hunks[1], false);
    assert!(
        matches!(result, Err(GitError::ConfirmationRequired)),
        "{result:?}"
    );
    assert_eq!(repo.read("tracked.txt"), EIGHT_LINES_EDITED);
}

#[test]
fn discard_one_hunk_keeps_other_changes_and_index() {
    let repo = seeded_eight_line_repo();
    repo.write("tracked.txt", EIGHT_LINES_EDITED);
    let hunks = diff_texts(EIGHT_LINES, EIGHT_LINES_EDITED);
    assert_eq!(hunks.len(), 2);

    repo.open()
        .discard_hunk("tracked.txt", &hunks[1], true)
        .unwrap();
    assert_eq!(
        repo.read("tracked.txt"),
        ONLY_FIRST_EDIT,
        "second edit discarded, first kept"
    );
    assert_eq!(
        repo.index_content("tracked.txt"),
        EIGHT_LINES.trim_end_matches('\n'),
        "discard must not touch the index"
    );
    let entry = repo.entry("tracked.txt");
    assert_eq!(entry.index_status, FileIndexStatus::Unmodified);
    assert_eq!(entry.worktree_status, FileWorktreeStatus::Modified);
}

#[test]
fn discard_file_requires_confirmation_and_reverts_tracked_edit() {
    let repo = seeded_repo();
    repo.write("tracked.txt", "changed\n");
    let handle = repo.open();

    // Without confirmation nothing changes.
    let result = handle.discard_file("tracked.txt", false);
    assert!(
        matches!(result, Err(GitError::ConfirmationRequired)),
        "{result:?}"
    );
    assert_eq!(repo.read("tracked.txt"), "changed\n");

    // Confirmed: worktree reverts to the index (= HEAD) content.
    handle.discard_file("tracked.txt", true).unwrap();
    assert_eq!(repo.read("tracked.txt"), "one\n");
    assert_eq!(
        repo.index_content("tracked.txt"),
        "one",
        "discard must not touch the index"
    );
    assert!(
        find(&repo.status(), "tracked.txt").is_none(),
        "reverted file is clean again: {:?}",
        repo.status()
    );
}

#[test]
fn discard_file_restores_deleted_tracked_file_and_removes_untracked() {
    let repo = seeded_repo();
    let handle = repo.open();

    // A tracked file deleted from the worktree is restored.
    fs::remove_file(repo.path().join("tracked.txt")).unwrap();
    handle.discard_file("tracked.txt", true).unwrap();
    assert_eq!(repo.read("tracked.txt"), "one\n");

    // An untracked file is removed entirely.
    repo.write("scratch.txt", "throwaway\n");
    handle.discard_file("scratch.txt", true).unwrap();
    assert!(
        !repo.path().join("scratch.txt").exists(),
        "untracked file must be deleted"
    );
    // Discarding an already-absent untracked file is a no-op.
    handle.discard_file("scratch.txt", true).unwrap();
}

#[test]
fn discard_file_reverts_edit_after_staging_to_staged_content() {
    let repo = seeded_repo();
    repo.write("tracked.txt", "staged\n");
    let handle = repo.open();
    handle.stage_file("tracked.txt").unwrap();
    // Edit further after staging; discarding reverts to the staged
    // content, not HEAD.
    repo.write("tracked.txt", "staged then more\n");
    handle.discard_file("tracked.txt", true).unwrap();
    assert_eq!(repo.read("tracked.txt"), "staged\n");
    let entry = repo.entry("tracked.txt");
    assert_eq!(entry.index_status, FileIndexStatus::Modified);
    assert_eq!(entry.worktree_status, FileWorktreeStatus::Unmodified);
}

/// Issue #453: the discard rewrite goes through write_atomic, so the
/// file's permissions survive and no temp files litter the worktree.
#[cfg(unix)]
#[test]
fn discard_rewrite_preserves_mode_and_leaves_no_temp_files() {
    use std::os::unix::fs::PermissionsExt;
    let repo = seeded_eight_line_repo();
    repo.write("tracked.txt", EIGHT_LINES_EDITED);
    let path = repo.path().join("tracked.txt");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
    let hunks = diff_texts(EIGHT_LINES, EIGHT_LINES_EDITED);

    repo.open()
        .discard_hunk("tracked.txt", &hunks[1], true)
        .unwrap();

    assert_eq!(repo.read("tracked.txt"), ONLY_FIRST_EDIT);
    let mode = fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(
        mode & 0o777,
        0o640,
        "discard rewrite must preserve permissions"
    );
    let litter: Vec<String> = fs::read_dir(repo.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(".kestrel-git-tmp-"))
        .collect();
    assert!(litter.is_empty(), "temp litter after discard: {litter:?}");
}

#[test]
fn out_of_bounds_hunk_is_rejected_without_touching_index() {
    let repo = seeded_eight_line_repo();
    repo.write("tracked.txt", EIGHT_LINES_EDITED);
    let before = repo.index_bytes();
    let bogus = Hunk {
        old_range: 0..99,
        new_range: 0..99,
    };
    let result = repo.open().stage_hunk("tracked.txt", &bogus);
    assert!(
        matches!(result, Err(GitError::InvalidHunk(_))),
        "{result:?}"
    );
    assert_eq!(repo.index_bytes(), before);
}

#[test]
fn stage_hunk_on_untracked_file_stages_the_whole_file_hunk() {
    let repo = seeded_repo();
    repo.write("new.txt", "a\nb\nc\nd\ne\n");
    // Against the empty index content the whole file is one added
    // hunk (the change-only range diff_file reports); staging it must
    // index the full file.
    let hunk = Hunk {
        old_range: 0..0,
        new_range: 0..5,
    };
    repo.open().stage_hunk("new.txt", &hunk).unwrap();
    assert_eq!(repo.index_content("new.txt"), "a\nb\nc\nd\ne");
    let entries = repo.status_files();
    let entry = find(&entries, "new.txt").expect("entry");
    assert_eq!(entry.index_status, FileIndexStatus::Added);
    assert_eq!(entry.worktree_status, FileWorktreeStatus::Unmodified);
}

#[test]
fn stale_hunk_is_rejected_without_touching_index() {
    // A hunk whose ranges are in-bounds but no longer present in the
    // current diff (e.g. addressed from a diff the user saw before the
    // file changed) must be rejected, not spliced: `0..1` is the
    // unchanged first line, which is not a hunk of this diff.
    let repo = seeded_eight_line_repo();
    repo.write("tracked.txt", EIGHT_LINES_EDITED);
    let before = repo.index_bytes();
    let stale = Hunk {
        old_range: 0..1,
        new_range: 0..1,
    };
    let result = repo.open().stage_hunk("tracked.txt", &stale);
    assert!(
        matches!(result, Err(GitError::InvalidHunk(_))),
        "{result:?}"
    );
    assert_eq!(repo.index_bytes(), before, "rejected hunk leaves the index");

    // A shifted hunk (the file gained a line at the top) is likewise
    // stale even though its old 1..2 range is still within bounds.
    repo.write(
        "tracked.txt",
        "line0\nline1\nLINE2\nline3\nline4\nline5\nline6\nLINE7\nline8\n",
    );
    let shifted = Hunk {
        old_range: 1..2,
        new_range: 1..2,
    };
    let result = repo.open().stage_hunk("tracked.txt", &shifted);
    assert!(
        matches!(result, Err(GitError::InvalidHunk(_))),
        "{result:?}"
    );
    assert_eq!(repo.index_bytes(), before, "rejected hunk leaves the index");
}

#[test]
fn binary_file_stages_wholesale_but_rejects_hunks() {
    let repo = TestRepo::new();
    repo.write_bytes("bin.dat", &[0xff, 0x00, 0xfe, b'\n']);
    repo.commit_all("binary seed");
    repo.write_bytes("bin.dat", &[0xff, 0x00, 0xfd, b'\n', b'x']);

    let handle = repo.open();
    handle.stage_file("bin.dat").unwrap();
    let entry = repo.entry("bin.dat");
    assert_eq!(entry.index_status, FileIndexStatus::Modified);

    let hunk = Hunk {
        old_range: 0..1,
        new_range: 0..1,
    };
    let result = handle.stage_hunk("bin.dat", &hunk);
    assert!(matches!(result, Err(GitError::BinaryFile(_))), "{result:?}");
}

#[test]
fn unborn_repo_stage_then_unstage() {
    let repo = TestRepo::new();
    repo.write("new.txt", "x\n");
    let handle = repo.open();
    handle.stage_file("new.txt").unwrap();
    let entry = repo.entry("new.txt");
    assert_eq!(entry.index_status, FileIndexStatus::Added);

    handle.unstage_file("new.txt").unwrap();
    let entries = repo.status_files();
    let entry = find(&entries, "new.txt").expect("untracked again");
    assert_eq!(entry.worktree_status, FileWorktreeStatus::Untracked);
}

#[test]
fn invalid_paths_are_rejected() {
    let repo = seeded_repo();
    let handle = repo.open();
    for bad in ["../evil", "a/../b", "/abs/path", "", ".", ".git/index"] {
        let result = handle.stage_file(bad);
        assert!(
            matches!(result, Err(GitError::InvalidPath(_))),
            "{bad:?} must be rejected, got {result:?}"
        );
    }
    // A directory is not a stageable file.
    repo.write("subdir/file.txt", "nested\n");
    let result = handle.stage_file("subdir");
    assert!(
        matches!(result, Err(GitError::InvalidPath(_))),
        "{result:?}"
    );
}

#[test]
fn bare_repository_stage_errors() {
    let bare_dir = temp_dir("bare");
    let bare = TestRepo { dir: bare_dir };
    bare.git_ok(&["init", "--bare", "-b", "main"]);
    let result = bare.open().stage_file("anything.txt");
    assert!(
        matches!(result, Err(GitError::BareRepository)),
        "{result:?}"
    );
}

#[cfg(unix)]
#[test]
fn discard_hunk_in_symlink_is_refused() {
    let repo = seeded_repo();
    let tracked = repo.path().join("tracked.txt");
    fs::remove_file(&tracked).unwrap();
    std::os::unix::fs::symlink("some-target", &tracked).unwrap();
    let hunk = Hunk {
        old_range: 0..1,
        new_range: 0..1,
    };
    let result = repo.open().discard_hunk("tracked.txt", &hunk, true);
    assert!(
        matches!(result, Err(GitError::InvalidPath(_))),
        "{result:?}"
    );
}

#[cfg(unix)]
#[test]
fn symlinked_parent_directory_is_refused_for_stage_and_discard() {
    // Regression (issue #718): a symlinked parent component must not
    // smuggle stage/discard reads+writes outside the worktree.
    let repo = TestRepo::new();
    repo.write("linkdir/file.txt", "committed\n");
    repo.commit_all("seed");

    let outside = temp_dir("outside");
    fs::write(outside.join("file.txt"), "outside secret\n").unwrap();
    fs::remove_dir_all(repo.path().join("linkdir")).unwrap();
    std::os::unix::fs::symlink(&outside, repo.path().join("linkdir")).unwrap();

    let handle = repo.open();
    let hunk = Hunk {
        old_range: 0..1,
        new_range: 0..1,
    };

    let result = handle.stage_file("linkdir/file.txt");
    assert!(
        matches!(result, Err(GitError::InvalidPath(_))),
        "stage_file: {result:?}"
    );
    assert_eq!(
        repo.index_content("linkdir/file.txt"),
        "committed",
        "index must not gain the outside file's bytes"
    );

    let result = handle.stage_hunk("linkdir/file.txt", &hunk);
    assert!(
        matches!(result, Err(GitError::InvalidPath(_))),
        "stage_hunk: {result:?}"
    );

    let result = handle.discard_hunk("linkdir/file.txt", &hunk, true);
    assert!(
        matches!(result, Err(GitError::InvalidPath(_))),
        "discard_hunk: {result:?}"
    );
    assert_eq!(
        fs::read_to_string(outside.join("file.txt")).unwrap(),
        "outside secret\n",
        "discard must not rewrite the outside file"
    );
    let _ = fs::remove_dir_all(&outside);
}

#[cfg(unix)]
#[test]
fn discard_hunk_in_readonly_file_is_refused_untouched() {
    // Regression (issue #756): the temp+rename discard rewrite
    // replaced a chmod-w file (with its mode preserved), sailing
    // past the do-not-touch signal every other atomic writer
    // honours (`LocalFs` #504 parity).
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let repo = seeded_repo();
    let tracked = repo.path().join("tracked.txt");
    repo.write("tracked.txt", "changed\n");
    std::fs::set_permissions(&tracked, std::fs::Permissions::from_mode(0o444)).unwrap();
    let hunk = Hunk {
        old_range: 0..1,
        new_range: 0..1,
    };
    let result = repo.open().discard_hunk("tracked.txt", &hunk, true);
    let bytes = repo.read("tracked.txt");
    let mode = fs::metadata(&tracked).unwrap().mode();
    let mut names: Vec<String> = fs::read_dir(repo.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    // Restore writability before asserting (and before `TestRepo`'s
    // drop removes the temp dir), so cleanup can delete the file
    // even when an assertion below fails.
    std::fs::set_permissions(&tracked, std::fs::Permissions::from_mode(0o644)).unwrap();
    match &result {
        Err(GitError::Io(message)) => {
            assert!(message.contains("read-only"), "{message}");
        }
        other => panic!("expected read-only refusal, got {other:?}"),
    }
    assert_eq!(bytes, "changed\n", "bytes untouched");
    assert_eq!(mode & 0o777, 0o444, "mode untouched");
    assert_eq!(names, [".git", "tracked.txt"], "no temp litter");
}

#[test]
fn sequential_operations_on_one_handle_see_each_others_writes() {
    // Regression: loading the index through gix's shared snapshot
    // could resurrect the pre-write index for the next operation on
    // the same handle when the atomic rewrite landed within the
    // same mtime tick at the same file size. Every operation must
    // observe the previous operation's write.
    let repo = seeded_eight_line_repo();
    repo.write("tracked.txt", EIGHT_LINES_EDITED);
    let hunks = diff_texts(EIGHT_LINES, EIGHT_LINES_EDITED);
    assert_eq!(hunks.len(), 2);

    let handle = repo.open();
    handle.stage_hunk("tracked.txt", &hunks[0]).unwrap();
    handle.stage_hunk("tracked.txt", &hunks[1]).unwrap();
    assert_eq!(
        repo.index_content("tracked.txt"),
        EIGHT_LINES_EDITED.trim_end_matches('\n'),
        "second hunk staging must build on the first, not replace it"
    );

    handle.unstage_hunk("tracked.txt", &hunks[0]).unwrap();
    assert_eq!(
        repo.index_content("tracked.txt"),
        ONLY_SECOND_EDIT.trim_end_matches('\n')
    );
}

#[test]
fn empty_hunk_selection_is_a_noop() {
    let repo = seeded_repo();
    repo.write("tracked.txt", "changed\n");
    let handle = repo.open();
    handle.stage_hunks("tracked.txt", &[]).unwrap();
    handle.unstage_hunks("tracked.txt", &[]).unwrap();
    handle.discard_hunks("tracked.txt", &[], true).unwrap();
    assert_eq!(repo.read("tracked.txt"), "changed\n");
    let entry = repo.entry("tracked.txt");
    assert_eq!(entry.index_status, FileIndexStatus::Unmodified);
    assert_eq!(entry.worktree_status, FileWorktreeStatus::Modified);
}
