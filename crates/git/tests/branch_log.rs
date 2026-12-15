//! Behaviour tests for branch management and log (`branch.rs`,
//! `log.rs`) on temp repositories built with the `git` CLI in tests
//! only (shipped code is gix-only; see `tests/status.rs`).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use kestrel_git::{GitError, LogOptions, Repository};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "kestrel-git-branchlog-{}-{label}-{n}",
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
        .unwrap_or_else(|_| panic!("failed to spawn `git` — tests require the git CLI"));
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

    fn read(&self, rel: &str) -> String {
        fs::read_to_string(self.dir.join(rel)).expect("read file")
    }

    fn commit_all(&self, message: &str) {
        self.git_ok(&["add", "-A"]);
        self.git_ok(&["commit", "-m", message]);
    }

    fn open(&self) -> Repository {
        Repository::open(&self.dir).expect("open fixture repo")
    }
}

impl Drop for TestRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// main has `shared.txt = main`, `only_main.txt`; feature changes
/// `shared.txt`, adds `only_feature.txt`, deletes nothing.
fn two_branch_repo() -> TestRepo {
    let repo = TestRepo::new();
    repo.write("shared.txt", "main\n");
    repo.write("only_main.txt", "main only\n");
    repo.commit_all("seed on main");

    repo.git_ok(&["checkout", "-b", "feature"]);
    repo.write("shared.txt", "feature\n");
    repo.write("only_feature.txt", "feature only\n");
    repo.commit_all("feature work");

    repo.git_ok(&["checkout", "main"]);
    repo
}

#[test]
fn branches_list_local_remote_and_upstream() {
    let repo = two_branch_repo();
    let branches = repo.open().branches().expect("branches");
    let names: Vec<&str> = branches.iter().map(|b| b.name.as_str()).collect();
    assert_eq!(
        names,
        vec!["feature", "main"],
        "locals sorted: {branches:?}"
    );
    let main = branches.iter().find(|b| b.name == "main").unwrap();
    assert!(!main.is_remote);
    assert!(main.is_current);
    assert_eq!(main.full_name, "refs/heads/main");
    assert_eq!(main.tip_oid.as_ref().map(|s| s.len()), Some(40));
    assert_eq!(main.upstream, None);
    let feature = branches.iter().find(|b| b.name == "feature").unwrap();
    assert!(!feature.is_current);
}

#[test]
fn branches_report_upstream_and_remote_tracking() {
    // Bare origin + clone with one seed commit (mirrors tests/status.rs).
    let seed = TestRepo::new();
    seed.write("tracked.txt", "seed\n");
    seed.commit_all("seed");
    let bare = TestRepo {
        dir: temp_dir("bare"),
    };
    bare.git_ok(&["init", "--bare", "-b", "main"]);
    seed.git_ok(&["remote", "add", "origin", bare.path().to_str().unwrap()]);
    seed.git_ok(&["push", "origin", "main"]);

    let clone = TestRepo {
        dir: temp_dir("clone"),
    };
    clone.git_ok(&[
        "-c",
        "protocol.file.allow=always",
        "clone",
        bare.path().to_str().unwrap(),
        clone.path().to_str().unwrap(),
    ]);
    clone.configure_identity();
    clone.write("tracked.txt", "ahead\n");
    clone.git_ok(&["commit", "-am", "local commit"]);

    let branches = clone.open().branches().expect("branches");
    let main = branches
        .iter()
        .find(|b| b.name == "main")
        .expect("local main");
    assert_eq!(main.upstream.as_deref(), Some("origin/main"));
    assert_eq!(main.upstream_remote.as_deref(), Some("origin"));
    assert_eq!(
        main.ahead_behind.map(|ab| (ab.ahead, ab.behind)),
        Some((1, 0))
    );
    let remote = branches
        .iter()
        .find(|b| b.name == "origin/main")
        .expect("remote-tracking branch listed");
    assert!(remote.is_remote);
    assert!(!remote.is_current);
}

#[test]
fn create_branch_from_head_and_from_commit() {
    let repo = TestRepo::new();
    repo.write("a.txt", "one\n");
    repo.commit_all("first");
    let first = repo.open().head_oid().unwrap();
    repo.write("a.txt", "two\n");
    repo.commit_all("second");

    let handle = repo.open();
    let at_head = handle
        .create_branch("from-head", None)
        .expect("create at HEAD");
    assert_eq!(at_head.name, "from-head");
    assert_eq!(at_head.tip_oid, handle.head_oid());

    let at_first = handle
        .create_branch("from-first", Some(&first))
        .expect("create at older commit");
    assert_eq!(at_first.tip_oid.as_deref(), Some(first.as_str()));

    let branches = handle.branches().unwrap();
    assert!(branches.iter().any(|b| b.name == "from-head"));
    assert!(branches.iter().any(|b| b.name == "from-first"));
}

#[test]
fn create_branch_validates_names_and_duplicates() {
    let repo = two_branch_repo();
    let handle = repo.open();
    for bad in [
        "",
        "bad..name",
        "has space",
        ".hidden",
        "trailing/",
        "a.lock",
    ] {
        let err = handle.create_branch(bad, None).unwrap_err();
        assert!(
            matches!(err, GitError::InvalidRefName(_)),
            "name {bad:?} must be invalid, got {err:?}"
        );
    }
    handle.create_branch("feature2", None).unwrap();
    let err = handle.create_branch("feature2", None).unwrap_err();
    assert!(
        matches!(err, GitError::RefEdit(ref m) if m.contains("already exists")),
        "duplicate must report existence: {err:?}"
    );
    let err = handle
        .create_branch("ok-name", Some("no-such-rev"))
        .unwrap_err();
    assert!(
        matches!(err, GitError::BranchNotFound(_)),
        "missing start rev: {err:?}"
    );
}

#[test]
fn checkout_branch_switches_worktree_and_head() {
    let repo = two_branch_repo();
    let handle = repo.open();
    handle.checkout_branch("feature").expect("checkout feature");
    assert_eq!(handle.branch_name().as_deref(), Some("feature"));
    assert_eq!(repo.read("shared.txt"), "feature\n");
    assert_eq!(repo.read("only_feature.txt"), "feature only\n");
    assert_eq!(repo.read("only_main.txt"), "main only\n");
    assert!(handle.status().unwrap().is_empty(), "clean after checkout");

    handle.checkout_branch("main").expect("checkout back");
    assert_eq!(handle.branch_name().as_deref(), Some("main"));
    assert_eq!(repo.read("shared.txt"), "main\n");
    assert!(
        !repo.path().join("only_feature.txt").exists(),
        "feature-only file removed on switch back"
    );
    assert!(handle.status().unwrap().is_empty());
}

#[test]
fn checkout_refuses_dirty_conflict_and_keeps_head() {
    let repo = two_branch_repo();
    repo.write("shared.txt", "local edits\n");
    let handle = repo.open();
    let err = handle.checkout_branch("feature").unwrap_err();
    match err {
        GitError::CheckoutConflict(paths) => {
            assert_eq!(paths, vec![PathBuf::from("shared.txt")]);
        }
        other => panic!("expected CheckoutConflict, got {other:?}"),
    }
    assert_eq!(handle.branch_name().as_deref(), Some("main"));
    assert_eq!(repo.read("shared.txt"), "local edits\n");
}

#[test]
fn checkout_carries_over_dirty_file_unchanged_between_branches() {
    let repo = two_branch_repo();
    // only_main.txt is identical on both branches.
    repo.write("only_main.txt", "dirty but portable\n");
    let handle = repo.open();
    handle
        .checkout_branch("feature")
        .expect("checkout carries clean-per-diff file");
    assert_eq!(repo.read("only_main.txt"), "dirty but portable\n");
    assert_eq!(repo.read("shared.txt"), "feature\n");
}

/// Issue #589: a dirty file on an unaffected (identical-in-both-trees)
/// path that cannot be read at snapshot time (mode 0o000) must abort
/// the checkout before anything is mutated — HEAD stays put and the
/// file's bytes and mode are untouched — instead of snapshotting as
/// empty and truncating the user's file during restore.
#[cfg(unix)]
#[test]
fn checkout_refuses_unreadable_dirty_file_and_leaves_it_untouched() {
    use std::os::unix::fs::PermissionsExt;
    let repo = two_branch_repo();
    // only_main.txt is identical on both branches, so its dirty
    // contents would normally carry over via snapshot/restore.
    repo.write("only_main.txt", "dirty but unreadable\n");
    let abs = repo.path().join("only_main.txt");
    fs::set_permissions(&abs, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read(&abs).is_ok() {
        // Running as root: 0o000 does not block reads, so the
        // unreadable scenario cannot be reproduced here.
        let _ = fs::set_permissions(&abs, fs::Permissions::from_mode(0o644));
        return;
    }
    let handle = repo.open();
    let result = handle.checkout_branch("feature");
    let err = result.expect_err("unreadable dirty file must abort checkout");
    assert!(
        matches!(err, GitError::Io(ref m) if m.contains("only_main.txt")),
        "expected typed Io snapshot error naming the path, got {err:?}"
    );
    assert_eq!(
        handle.branch_name().as_deref(),
        Some("main"),
        "HEAD must not move when snapshot capture fails"
    );
    assert!(
        !repo.path().join("only_feature.txt").exists(),
        "checkout must not have mutated the worktree"
    );
    let mode = fs::symlink_metadata(&abs).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0, "file mode must be untouched");
    fs::set_permissions(&abs, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(
        fs::read_to_string(&abs).unwrap(),
        "dirty but unreadable\n",
        "file bytes must be untouched (never truncated to empty)"
    );
}

/// Issue #589: a dirty symlink on an unaffected path carries over a
/// branch switch as a symlink with its dirty target, even when the
/// checkout removes a sibling in the same directory.
#[cfg(unix)]
#[test]
fn checkout_carries_over_dirty_symlink() {
    let repo = TestRepo::new();
    repo.write("dir/only_main.txt", "main only\n");
    let link = repo.path().join("dir/link");
    std::os::unix::fs::symlink("target-a", &link).unwrap();
    repo.commit_all("seed on main");

    repo.git_ok(&["checkout", "-b", "feature"]);
    repo.git_ok(&["rm", "-q", "dir/only_main.txt"]);
    repo.git_ok(&["commit", "-m", "drop only_main"]);
    repo.git_ok(&["checkout", "main"]);

    // dir/link is identical in both trees; retarget it dirty in the
    // worktree. The sibling removal on checkout exercises parent
    // pruning around the carried-over symlink.
    fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink("target-dirty", &link).unwrap();

    let handle = repo.open();
    handle
        .checkout_branch("feature")
        .expect("checkout carries dirty symlink over");
    assert_eq!(handle.branch_name().as_deref(), Some("feature"));
    assert!(
        !repo.path().join("dir/only_main.txt").exists(),
        "feature branch really dropped the sibling"
    );
    let meta = fs::symlink_metadata(&link).expect("dir/link after checkout");
    assert!(
        meta.file_type().is_symlink(),
        "carried-over path must remain a symlink"
    );
    assert_eq!(
        fs::read_link(&link).unwrap(),
        PathBuf::from("target-dirty"),
        "dirty symlink target must survive the branch switch"
    );
}

#[test]
fn checkout_refuses_untracked_collision() {
    let repo = two_branch_repo();
    repo.write("only_feature.txt", "untracked impostor\n");
    let handle = repo.open();
    let err = handle.checkout_branch("feature").unwrap_err();
    assert!(
        matches!(err, GitError::CheckoutConflict(ref p) if p.contains(&PathBuf::from("only_feature.txt"))),
        "untracked collision must conflict: {err:?}"
    );
    assert_eq!(handle.branch_name().as_deref(), Some("main"));
}

#[test]
fn checkout_commit_detaches_head() {
    let repo = two_branch_repo();
    let handle = repo.open();
    let main_tip = handle.head_oid().unwrap();
    handle
        .checkout_commit(&main_tip)
        .expect("detach at main tip");
    assert_eq!(handle.branch_name(), None);
    assert_eq!(handle.head_oid().as_deref(), Some(main_tip.as_str()));
    handle.checkout_branch("feature").expect("reattach");
    assert_eq!(handle.branch_name().as_deref(), Some("feature"));
}

/// Issue #787: retargeting a tracked final-component symlink on
/// branch switch must actually rewrite the link (pre-fix gix
/// checkout left the old target in place while HEAD moved).
#[cfg(unix)]
#[test]
fn checkout_retargets_tracked_final_symlink() {
    let repo = TestRepo::new();
    repo.write("target-a.txt", "a\n");
    repo.write("target-b.txt", "b\n");
    std::os::unix::fs::symlink("target-a.txt", repo.path().join("link")).unwrap();
    repo.commit_all("seed on main");
    repo.git_ok(&["checkout", "-b", "feature"]);
    fs::remove_file(repo.path().join("link")).unwrap();
    std::os::unix::fs::symlink("target-b.txt", repo.path().join("link")).unwrap();
    repo.commit_all("feature retargets link");
    repo.git_ok(&["checkout", "main"]);

    let handle = repo.open();
    handle
        .checkout_branch("feature")
        .expect("switch to feature");
    assert_eq!(
        fs::read_link(repo.path().join("link")).unwrap(),
        PathBuf::from("target-b.txt"),
        "link must be retargeted at the feature blob"
    );
    handle.checkout_branch("main").expect("switch back to main");
    assert_eq!(
        fs::read_link(repo.path().join("link")).unwrap(),
        PathBuf::from("target-a.txt"),
        "link must retarget back at the main blob"
    );
}

/// Issue #787: a symlink→regular-file type change on branch switch
/// replaces the link itself with the blob's file content — and
/// must not write through the link into its old target.
#[cfg(unix)]
#[test]
fn checkout_symlink_to_regular_replaces_link_not_target() {
    let repo = TestRepo::new();
    repo.write("target-a.txt", "a precious\n");
    std::os::unix::fs::symlink("target-a.txt", repo.path().join("link")).unwrap();
    repo.commit_all("seed on main");
    repo.git_ok(&["checkout", "-b", "feature"]);
    fs::remove_file(repo.path().join("link")).unwrap();
    repo.write("link", "now a regular file\n");
    repo.commit_all("feature makes link a file");
    repo.git_ok(&["checkout", "main"]);

    let handle = repo.open();
    handle
        .checkout_branch("feature")
        .expect("switch to feature");
    let meta = fs::symlink_metadata(repo.path().join("link")).unwrap();
    assert!(
        meta.is_file() && !meta.file_type().is_symlink(),
        "path must now be a regular file, not the old symlink"
    );
    assert_eq!(
        fs::read_to_string(repo.path().join("link")).unwrap(),
        "now a regular file\n"
    );
    assert_eq!(
        repo.read("target-a.txt"),
        "a precious\n",
        "the old link target must be untouched"
    );
}

/// Issue #787: a regular-file→symlink type change on branch switch
/// replaces the file with a link to the blob's target.
#[cfg(unix)]
#[test]
fn checkout_regular_to_symlink_replaces_file() {
    let repo = TestRepo::new();
    repo.write("target-a.txt", "a\n");
    repo.write("link", "was a regular file\n");
    repo.commit_all("seed on main");
    repo.git_ok(&["checkout", "-b", "feature"]);
    fs::remove_file(repo.path().join("link")).unwrap();
    std::os::unix::fs::symlink("target-a.txt", repo.path().join("link")).unwrap();
    repo.commit_all("feature makes link a symlink");
    repo.git_ok(&["checkout", "main"]);

    let handle = repo.open();
    handle
        .checkout_branch("feature")
        .expect("switch to feature");
    let meta = fs::symlink_metadata(repo.path().join("link")).unwrap();
    assert!(
        meta.file_type().is_symlink(),
        "path must now be a symlink, not the old regular file"
    );
    assert_eq!(
        fs::read_link(repo.path().join("link")).unwrap(),
        PathBuf::from("target-a.txt")
    );
}

#[test]
fn checkout_missing_branch_errors() {
    let repo = two_branch_repo();
    let err = repo.open().checkout_branch("nope").unwrap_err();
    assert!(matches!(err, GitError::BranchNotFound(_)), "{err:?}");
}

#[test]
fn delete_branch_rules() {
    let repo = two_branch_repo();
    let handle = repo.open();
    // Current branch cannot be deleted.
    let err = handle.delete_branch("main", true).unwrap_err();
    assert!(
        matches!(err, GitError::RefEdit(ref m) if m.contains("checked out")),
        "{err:?}"
    );
    // feature is not merged into main: refused without force.
    let err = handle.delete_branch("feature", false).unwrap_err();
    assert!(
        matches!(err, GitError::RefEdit(ref m) if m.contains("not fully merged")),
        "{err:?}"
    );
    // A merged branch deletes cleanly without force.
    handle.create_branch("merged-topic", None).unwrap();
    handle
        .delete_branch("merged-topic", false)
        .expect("merged deletes");
    // Force deletes the unmerged branch.
    handle
        .delete_branch("feature", true)
        .expect("force deletes");
    let err = handle.delete_branch("feature", true).unwrap_err();
    assert!(matches!(err, GitError::BranchNotFound(_)), "{err:?}");
}

fn three_commit_repo() -> TestRepo {
    let repo = TestRepo::new();
    repo.write("a.txt", "a1\n");
    repo.write("b.txt", "b1\n");
    repo.commit_all("first commit");
    repo.write("a.txt", "a2\n");
    repo.git_ok(&[
        "commit",
        "-am",
        "second commit\n\nbody line one\nbody line two",
    ]);
    repo.write("a.txt", "a3\n");
    repo.write("b.txt", "b2\n");
    repo.commit_all("third commit");
    repo
}

#[test]
fn log_pages_newest_first_with_details() {
    let repo = three_commit_repo();
    let handle = repo.open();
    let all = handle.log(&LogOptions::default()).expect("log");
    let summaries: Vec<&str> = all.iter().map(|c| c.summary.as_str()).collect();
    assert_eq!(
        summaries,
        vec!["third commit", "second commit", "first commit"]
    );
    let second = &all[1];
    assert!(
        second.body.contains("body line one"),
        "body: {:?}",
        second.body
    );
    assert_eq!(second.author_name, "Kestrel Test");
    assert_eq!(second.author_email, "kestrel-test@example.com");
    assert!(second.author_time > 0);
    assert_eq!(second.short_id.len(), 7);
    assert_eq!(second.id.len(), 40);
    assert_eq!(second.parents.len(), 1);
    assert_eq!(second.parents[0], all[2].id);
    assert!(all[2].parents.is_empty(), "root has no parents");

    let page = handle.log(&LogOptions { limit: 1, skip: 1 }).expect("page");
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].summary, "second commit");
    let tail = handle
        .log(&LogOptions { limit: 10, skip: 3 })
        .expect("past end");
    assert!(tail.is_empty());
}

#[test]
fn log_from_branch_and_empty_repo() {
    let repo = three_commit_repo();
    let handle = repo.open();
    handle.create_branch("topic", None).unwrap();
    let from_topic = handle
        .log_from("topic", &LogOptions { limit: 1, skip: 0 })
        .expect("log from topic");
    assert_eq!(from_topic[0].summary, "third commit");

    let empty = TestRepo::new();
    assert!(
        empty.open().log(&LogOptions::default()).unwrap().is_empty(),
        "unborn HEAD logs empty"
    );
    assert!(empty.open().branches().unwrap().is_empty());
}

#[test]
fn file_history_only_commits_touching_path() {
    let repo = three_commit_repo();
    let handle = repo.open();
    let a_history = handle
        .file_history(Path::new("a.txt"), "HEAD", &LogOptions::default())
        .expect("a history");
    let summaries: Vec<&str> = a_history.iter().map(|c| c.summary.as_str()).collect();
    assert_eq!(
        summaries,
        vec!["third commit", "second commit", "first commit"],
        "a.txt changed in every commit"
    );
    let b_history = handle
        .file_history(Path::new("b.txt"), "HEAD", &LogOptions::default())
        .expect("b history");
    let summaries: Vec<&str> = b_history.iter().map(|c| c.summary.as_str()).collect();
    assert_eq!(
        summaries,
        vec!["third commit", "first commit"],
        "b.txt skipped the second commit"
    );
    // Paging counts emitted commits.
    let page = handle
        .file_history(
            Path::new("a.txt"),
            "HEAD",
            &LogOptions { limit: 1, skip: 1 },
        )
        .unwrap();
    assert_eq!(page[0].summary, "second commit");
}

#[test]
fn file_history_includes_creation_and_deletion() {
    let repo = TestRepo::new();
    repo.write("keep.txt", "k\n");
    repo.commit_all("seed");
    repo.write("gone.txt", "here\n");
    repo.commit_all("add gone");
    repo.git_ok(&["rm", "-q", "gone.txt"]);
    repo.git_ok(&["commit", "-m", "remove gone"]);

    let history = repo
        .open()
        .file_history(Path::new("gone.txt"), "HEAD", &LogOptions::default())
        .expect("history");
    let summaries: Vec<&str> = history.iter().map(|c| c.summary.as_str()).collect();
    assert_eq!(summaries, vec!["remove gone", "add gone"]);
}
