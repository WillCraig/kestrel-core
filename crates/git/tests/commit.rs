//! Behaviour tests for committing and amending.
//!
//! Fixture repositories are built with the `git` CLI **in tests only**
//! (same rationale as `tests/status.rs`/`tests/stage.rs`); assertions
//! read commits back both through `kestrel-git` (`head_commit` /
//! `commit_info`, which decode with gix) and through the CLI
//! (`git log --format=...`, `git ls-tree`), so a commit object, tree,
//! or ref update that disagrees with real git cannot pass unnoticed.
//!
//! The fixture `HOME` is an empty sibling directory and
//! `GIT_AUTHOR_*`/`GIT_COMMITTER_*` are stripped from the CLI
//! environment, so identity resolution in fixtures depends only on
//! the repository-local config each test sets up.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use kestrel_git::{
    clean_commit_message, default_commit_template, CommitOptions, GitError, Identity, Repository,
};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "kestrel-git-commit-test-{}-{label}-{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

struct TestRepo {
    dir: PathBuf,
    home: PathBuf,
}

impl TestRepo {
    fn new() -> Self {
        let dir = temp_dir("repo");
        let home = PathBuf::from(format!("{}-home", dir.display()));
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(&home).expect("create fixture home");
        let repo = TestRepo { dir, home };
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
        let output = Command::new("git")
            .args(args)
            .current_dir(&self.dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("HOME", &self.home)
            .env("GIT_CONFIG_GLOBAL", self.home.join(".gitconfig"))
            .env_remove("GIT_AUTHOR_NAME")
            .env_remove("GIT_AUTHOR_EMAIL")
            .env_remove("GIT_AUTHOR_DATE")
            .env_remove("GIT_COMMITTER_NAME")
            .env_remove("GIT_COMMITTER_EMAIL")
            .env_remove("GIT_COMMITTER_DATE")
            .env_remove("GIT_CONFIG_COUNT")
            .output()
            .unwrap_or_else(|_| {
                panic!("failed to spawn `git` — integration tests require the git CLI")
            });
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        (output.status.success(), format!("{stdout}{stderr}"))
    }

    fn git_ok(&self, args: &[&str]) {
        let (ok, out) = self.git_status(args);
        assert!(ok, "git {args:?} failed in {:?}:\n{out}", self.dir);
    }

    fn git_out(&self, args: &[&str]) -> String {
        let (ok, out) = self.git_status(args);
        assert!(ok, "git {args:?} failed:\n{out}");
        out.trim_end_matches('\n').to_string()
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

    fn head_oid(&self) -> Option<String> {
        self.open().head_oid()
    }

    /// `git log -1 --format=<fmt>` trimmed.
    fn log1(&self, fmt: &str) -> String {
        self.git_out(&["log", "-1", &format!("--format={fmt}")])
    }
}

impl Drop for TestRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
        let _ = fs::remove_dir_all(&self.home);
    }
}

fn options_with_message(message: &str) -> CommitOptions {
    CommitOptions {
        message: Some(message.to_string()),
        ..Default::default()
    }
}

fn seeded_repo() -> TestRepo {
    let repo = TestRepo::new();
    repo.write("tracked.txt", "one\n");
    repo.commit_all("seed");
    repo
}

#[test]
fn commit_staged_file_with_config_identity() {
    let repo = seeded_repo();
    let seed_oid = repo.head_oid().unwrap();
    repo.write("tracked.txt", "two\n");
    let handle = repo.open();
    handle.stage_file("tracked.txt").unwrap();

    let oid = handle
        .commit(&options_with_message("second commit"))
        .unwrap();
    assert_eq!(repo.head_oid().as_deref(), Some(oid.as_str()));
    assert_eq!(repo.log1("%an"), "Kestrel Test");
    assert_eq!(repo.log1("%ae"), "kestrel-test@example.com");
    assert_eq!(repo.log1("%cn"), "Kestrel Test");
    assert_eq!(repo.log1("%s"), "second commit");
    assert_eq!(repo.log1("%P"), seed_oid);
    assert!(
        repo.open().status().unwrap().is_empty(),
        "clean after commit"
    );

    // Read back through gix.
    let info = handle.head_commit().unwrap().expect("head commit");
    assert_eq!(info.oid, oid);
    assert_eq!(info.parents, vec![seed_oid]);
    assert_eq!(info.tree_oid, repo.log1("%T"));
    assert_eq!(
        info.author,
        Identity::new("Kestrel Test", "kestrel-test@example.com")
    );
    assert_eq!(info.message, "second commit\n");
    let author_secs = info.author_time.split_whitespace().next().unwrap();
    assert_eq!(
        author_secs,
        repo.log1("%at"),
        "author timestamp round-trips"
    );
    let by_oid = handle.commit_info(&oid).unwrap();
    assert_eq!(by_oid, info);
}

#[test]
fn commit_with_identity_overrides() {
    let repo = seeded_repo();
    repo.write("tracked.txt", "two\n");
    let handle = repo.open();
    handle.stage_file("tracked.txt").unwrap();

    let options = CommitOptions {
        message: Some("custom identities".to_string()),
        author: Some(Identity::new("Ada Author", "ada@example.com")),
        committer: Some(Identity::new("Carl Committer", "carl@example.com")),
        ..Default::default()
    };
    handle.commit(&options).unwrap();
    assert_eq!(repo.log1("%an"), "Ada Author");
    assert_eq!(repo.log1("%ae"), "ada@example.com");
    assert_eq!(repo.log1("%cn"), "Carl Committer");
    assert_eq!(repo.log1("%ce"), "carl@example.com");
}

#[test]
fn commit_with_nothing_staged_is_an_error() {
    let repo = seeded_repo();
    let before = repo.head_oid();
    // Clean tree.
    let result = repo.open().commit(&options_with_message("empty"));
    assert!(
        matches!(result, Err(GitError::NothingToCommit)),
        "{result:?}"
    );
    // Unstaged modification only: index still equals HEAD.
    repo.write("tracked.txt", "unstaged\n");
    let result = repo.open().commit(&options_with_message("empty"));
    assert!(
        matches!(result, Err(GitError::NothingToCommit)),
        "{result:?}"
    );
    assert_eq!(repo.head_oid(), before, "HEAD must not move on failure");
}

#[test]
fn allow_empty_commits_the_same_tree() {
    let repo = seeded_repo();
    let before = repo.head_oid().unwrap();
    let tree = repo.log1("%T");
    let options = CommitOptions {
        allow_empty: true,
        ..options_with_message("empty commit")
    };
    let oid = repo.open().commit(&options).unwrap();
    assert_ne!(oid, before);
    assert_eq!(repo.log1("%T"), tree);
    assert_eq!(repo.log1("%P"), before);
}

#[test]
fn first_commit_on_unborn_branch() {
    let repo = TestRepo::new();
    repo.write("new.txt", "hello\n");
    let handle = repo.open();
    handle.stage_file("new.txt").unwrap();
    let oid = handle.commit(&options_with_message("initial")).unwrap();

    let info = handle.head_commit().unwrap().expect("born now");
    assert_eq!(info.oid, oid);
    assert!(info.parents.is_empty(), "root commit has no parents");
    assert_eq!(repo.git_out(&["rev-list", "--count", "HEAD"]), "1");
    assert_eq!(repo.open().branch_name().as_deref(), Some("main"));
}

#[test]
fn empty_index_on_unborn_branch_needs_allow_empty() {
    let repo = TestRepo::new();
    let result = repo.open().commit(&options_with_message("nothing"));
    assert!(
        matches!(result, Err(GitError::NothingToCommit)),
        "{result:?}"
    );

    let options = CommitOptions {
        allow_empty: true,
        ..options_with_message("empty root")
    };
    let oid = repo.open().commit(&options).unwrap();
    let info = repo.open().commit_info(&oid).unwrap();
    assert!(info.parents.is_empty());
    assert_eq!(repo.git_out(&["ls-tree", "-r", "--name-only", "HEAD"]), "");
}

#[test]
fn empty_messages_are_rejected() {
    let repo = seeded_repo();
    repo.write("tracked.txt", "two\n");
    let handle = repo.open();
    handle.stage_file("tracked.txt").unwrap();
    let before = repo.head_oid();

    let blank = options_with_message("   \n  ");
    assert!(matches!(
        handle.commit(&blank),
        Err(GitError::EmptyCommitMessage)
    ));
    let comments_only = CommitOptions {
        template: Some("# just a comment\n# another\n".to_string()),
        ..Default::default()
    };
    assert!(matches!(
        handle.commit(&comments_only),
        Err(GitError::EmptyCommitMessage)
    ));
    let neither = CommitOptions::default();
    assert!(matches!(
        handle.commit(&neither),
        Err(GitError::EmptyCommitMessage)
    ));
    assert_eq!(repo.head_oid(), before);
}

#[test]
fn template_is_cleaned_before_commit() {
    let repo = seeded_repo();
    repo.write("tracked.txt", "two\n");
    let handle = repo.open();
    handle.stage_file("tracked.txt").unwrap();

    let options = CommitOptions {
        template: Some(
            "# heading\nreal subject\n\n\nbody line  \n# trailing comment\n".to_string(),
        ),
        ..Default::default()
    };
    handle.commit(&options).unwrap();
    let info = handle.head_commit().unwrap().unwrap();
    assert_eq!(info.message, "real subject\n\nbody line\n");
    assert_eq!(repo.log1("%s"), "real subject");
    // The pure helper agrees with what was stored.
    assert_eq!(
        clean_commit_message(&options.template.unwrap()),
        info.message
    );
}

#[test]
fn default_template_cleans_to_empty_until_edited() {
    assert_eq!(clean_commit_message(default_commit_template()), "");
}

#[test]
fn missing_identity_is_an_error_and_creates_no_commit() {
    // Point the in-process gix config discovery at empty global/system
    // configs and strip identity env vars; the repository-local
    // identity is then removed below, leaving nothing to fall back on.
    // Other tests are unaffected: they all set a repo-local identity,
    // which outranks the (now empty) global layer.
    std::env::set_var("GIT_CONFIG_GLOBAL", "/dev/null");
    std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
    for key in [
        "GIT_AUTHOR_NAME",
        "GIT_AUTHOR_EMAIL",
        "GIT_AUTHOR_DATE",
        "GIT_COMMITTER_NAME",
        "GIT_COMMITTER_EMAIL",
        "GIT_COMMITTER_DATE",
    ] {
        std::env::remove_var(key);
    }

    let repo = TestRepo::new();
    repo.git_ok(&["config", "--unset", "user.name"]);
    repo.git_ok(&["config", "--unset", "user.email"]);
    repo.write("new.txt", "hello\n");
    let handle = repo.open();
    handle.stage_file("new.txt").unwrap();

    let result = handle.commit(&options_with_message("who am i"));
    assert!(
        matches!(result, Err(GitError::MissingIdentity(_))),
        "{result:?}"
    );
    assert_eq!(repo.head_oid(), None, "no commit may be created");
}

#[test]
fn invalid_identity_overrides_are_rejected() {
    let repo = seeded_repo();
    repo.write("tracked.txt", "two\n");
    let handle = repo.open();
    handle.stage_file("tracked.txt").unwrap();
    let before = repo.head_oid();

    for bad in [
        Identity::new("", "a@example.com"),
        Identity::new("Nobody", ""),
        Identity::new("Bad <actor>", "a@example.com"),
        Identity::new("Nobody", "a<@example.com"),
        Identity::new("Two\nLines", "a@example.com"),
    ] {
        let options = CommitOptions {
            message: Some("x".to_string()),
            author: Some(bad.clone()),
            ..Default::default()
        };
        let result = handle.commit(&options);
        assert!(
            matches!(result, Err(GitError::InvalidIdentity(_))),
            "{bad:?} must be rejected, got {result:?}"
        );
    }
    assert_eq!(repo.head_oid(), before);
}

#[test]
fn amend_rewords_preserving_author_parents_and_tree() {
    let repo = seeded_repo();
    let seed_oid = repo.head_oid().unwrap();
    repo.write("tracked.txt", "two\n");
    let handle = repo.open();
    handle.stage_file("tracked.txt").unwrap();
    let original = handle.commit(&options_with_message("second")).unwrap();
    let before_info = handle.head_commit().unwrap().unwrap();
    assert_eq!(before_info.oid, original);

    let amended = handle
        .amend(&options_with_message("second (reworded)"))
        .unwrap();
    assert_ne!(amended, original);
    let info = handle.head_commit().unwrap().unwrap();
    assert_eq!(info.oid, amended);
    assert_eq!(info.parents, vec![seed_oid], "amend keeps the same parents");
    assert_eq!(info.author, before_info.author);
    assert_eq!(
        info.author_time, before_info.author_time,
        "author timestamp preserved"
    );
    assert_eq!(
        info.tree_oid, before_info.tree_oid,
        "reword-only amend keeps the tree"
    );
    assert_eq!(info.message, "second (reworded)\n");
    assert_eq!(repo.git_out(&["rev-list", "--count", "HEAD"]), "2");
    assert_eq!(repo.log1("%s"), "second (reworded)");
}

#[test]
fn amend_with_staged_changes_updates_tree_and_keeps_message() {
    let repo = seeded_repo();
    let seed_oid = repo.head_oid().unwrap();
    repo.write("tracked.txt", "two\n");
    let handle = repo.open();
    handle.stage_file("tracked.txt").unwrap();
    handle.commit(&options_with_message("second")).unwrap();

    repo.write("tracked.txt", "three\n");
    handle.stage_file("tracked.txt").unwrap();
    let amended = handle.amend(&CommitOptions::default()).unwrap();

    let info = handle.commit_info(&amended).unwrap();
    assert_eq!(info.parents, vec![seed_oid]);
    assert_eq!(
        info.message, "second\n",
        "no message option keeps the old message"
    );
    assert_eq!(repo.git_out(&["show", "HEAD:tracked.txt"]), "three");
    assert!(
        handle.status().unwrap().is_empty(),
        "amended tree matches index and worktree"
    );
}

#[test]
fn amend_root_commit_works() {
    // Regression-prone case: commit_as-style parent checks cannot
    // express replacing a root commit; amend must still succeed.
    let repo = TestRepo::new();
    repo.write("tracked.txt", "one\n");
    repo.commit_all("root");
    let root_oid = repo.head_oid().unwrap();

    repo.write("tracked.txt", "one v2\n");
    let handle = repo.open();
    handle.stage_file("tracked.txt").unwrap();
    let amended = handle
        .amend(&options_with_message("root (amended)"))
        .unwrap();

    assert_ne!(amended, root_oid);
    let info = handle.head_commit().unwrap().unwrap();
    assert!(info.parents.is_empty());
    assert_eq!(repo.git_out(&["rev-list", "--count", "HEAD"]), "1");
    assert_eq!(repo.git_out(&["show", "HEAD:tracked.txt"]), "one v2");
}

#[test]
fn amend_preserves_original_author_when_config_changed() {
    let repo = seeded_repo();
    repo.write("tracked.txt", "two\n");
    let handle = repo.open();
    handle.stage_file("tracked.txt").unwrap();
    handle.commit(&options_with_message("second")).unwrap();
    let before = handle.head_commit().unwrap().unwrap();

    repo.git_ok(&["config", "user.name", "Someone Else"]);
    repo.git_ok(&["config", "user.email", "else@example.com"]);
    // gix caches config personas when a repository is opened, so a
    // fresh handle is needed to observe the config change (the
    // editor likewise reopens/refreshes when settings change).
    let handle = repo.open();
    handle.amend(&options_with_message("second v2")).unwrap();

    let info = handle.head_commit().unwrap().unwrap();
    assert_eq!(
        info.author, before.author,
        "author is the original commit's"
    );
    assert_eq!(info.author_time, before.author_time);
    assert_eq!(
        info.committer,
        Identity::new("Someone Else", "else@example.com")
    );
}

#[test]
fn amend_author_override_keeps_author_timestamp() {
    let repo = seeded_repo();
    repo.write("tracked.txt", "two\n");
    let handle = repo.open();
    handle.stage_file("tracked.txt").unwrap();
    handle.commit(&options_with_message("second")).unwrap();
    let before = handle.head_commit().unwrap().unwrap();

    let options = CommitOptions {
        author: Some(Identity::new("New Author", "new@example.com")),
        ..Default::default()
    };
    handle.amend(&options).unwrap();
    let info = handle.head_commit().unwrap().unwrap();
    assert_eq!(info.author, Identity::new("New Author", "new@example.com"));
    assert_eq!(info.author_time, before.author_time);
    assert_eq!(info.message, before.message);
}

#[test]
fn amend_without_head_commit_errors() {
    let repo = TestRepo::new();
    repo.write("new.txt", "x\n");
    let handle = repo.open();
    handle.stage_file("new.txt").unwrap();
    let result = handle.amend(&options_with_message("nope"));
    assert!(matches!(result, Err(GitError::NoHeadCommit)), "{result:?}");
}

#[test]
fn commit_with_unmerged_entries_errors() {
    let repo = seeded_repo();
    repo.git_ok(&["checkout", "-b", "feature"]);
    repo.write("tracked.txt", "feature\n");
    repo.git_ok(&["commit", "-am", "feature change"]);
    repo.git_ok(&["checkout", "main"]);
    repo.write("tracked.txt", "main\n");
    repo.git_ok(&["commit", "-am", "main change"]);
    let (merged, _out) = repo.git_status(&["merge", "feature"]);
    assert!(!merged, "merge must conflict");

    let result = repo.open().commit(&options_with_message("resolve later"));
    assert!(
        matches!(result, Err(GitError::UnmergedEntries(_))),
        "got {result:?}"
    );
}

#[test]
fn nested_paths_produce_the_correct_tree() {
    let repo = TestRepo::new();
    repo.write("a/b/c.txt", "deep\n");
    repo.write("a/d.txt", "mid\n");
    repo.write("top.txt", "top\n");
    let handle = repo.open();
    handle
        .stage_files([
            Path::new("a/b/c.txt"),
            Path::new("a/d.txt"),
            Path::new("top.txt"),
        ])
        .unwrap();
    handle.commit(&options_with_message("nested")).unwrap();

    assert_eq!(
        repo.git_out(&["ls-tree", "-r", "--name-only", "HEAD"]),
        "a/b/c.txt\na/d.txt\ntop.txt"
    );
    assert_eq!(repo.git_out(&["show", "HEAD:a/b/c.txt"]), "deep");

    repo.write("a/b/c.txt", "deeper\n");
    handle.stage_file("a/b/c.txt").unwrap();
    handle.commit(&options_with_message("nested v2")).unwrap();
    assert_eq!(repo.git_out(&["show", "HEAD:a/b/c.txt"]), "deeper");
    assert_eq!(repo.git_out(&["show", "HEAD:a/d.txt"]), "mid");
    assert_eq!(repo.git_out(&["show", "HEAD:top.txt"]), "top");
}

#[test]
fn detached_head_commit_advances_head_not_branch() {
    let repo = seeded_repo();
    let seed_oid = repo.head_oid().unwrap();
    repo.write("tracked.txt", "two\n");
    repo.commit_all("second");
    let branch_tip = repo.head_oid().unwrap();
    repo.git_ok(&["checkout", "--detach", &seed_oid]);

    repo.write("tracked.txt", "detached work\n");
    let handle = repo.open();
    handle.stage_file("tracked.txt").unwrap();
    let oid = handle
        .commit(&options_with_message("detached commit"))
        .unwrap();

    assert_eq!(repo.head_oid().as_deref(), Some(oid.as_str()));
    assert_eq!(
        repo.git_out(&["rev-parse", "main"]),
        branch_tip,
        "branch untouched"
    );
    let info = handle.commit_info(&oid).unwrap();
    assert_eq!(info.parents, vec![seed_oid]);
}

#[cfg(unix)]
#[test]
fn hooks_are_documented_unsupported_and_not_run() {
    use std::os::unix::fs::PermissionsExt;
    let repo = seeded_repo();
    let hook = repo.path().join(".git/hooks/pre-commit");
    fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
    let mut perms = fs::metadata(&hook).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&hook, perms).unwrap();

    repo.write("tracked.txt", "two\n");
    let handle = repo.open();
    handle.stage_file("tracked.txt").unwrap();
    // The failing pre-commit hook must NOT block the commit: Kestrel
    // documents hooks as unsupported on iOS (see commit.rs docs).
    let oid = handle
        .commit(&options_with_message("hook would fail"))
        .unwrap();
    assert_eq!(repo.head_oid().as_deref(), Some(oid.as_str()));
}

#[test]
fn commit_info_rejects_bad_oids() {
    let repo = seeded_repo();
    let handle = repo.open();
    assert!(handle.commit_info("not-hex").is_err());
    assert!(handle.commit_info("zzzz").is_err());
}
