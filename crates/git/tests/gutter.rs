//! Behaviour tests for the live diff gutter (`gutter.rs`): base
//! loading from index/HEAD, debounced background updates with version
//! tagging, and base reload on save/stage. Temp repos are built with
//! the `git` CLI in tests only (see `tests/status.rs`).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use kestrel_git::{BaseSource, BufferGutter, Repository};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "kestrel-git-gutter-{}-{label}-{n}",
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
        repo.git_ok(&["config", "user.email", "kestrel-test@example.com"]);
        repo.git_ok(&["config", "user.name", "Kestrel Test"]);
        repo.git_ok(&["config", "commit.gpgsign", "false"]);
        repo
    }

    fn git_ok(&self, args: &[&str]) {
        let (ok, out) = run_git(&self.dir, args);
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
}

impl Drop for TestRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn seeded() -> TestRepo {
    let repo = TestRepo::new();
    repo.write("src.txt", "one\ntwo\nthree\n");
    repo.commit_all("seed");
    repo
}

#[test]
fn base_text_from_index_and_head() {
    let repo = seeded();
    let handle = repo.open();
    assert_eq!(
        handle
            .load_base_text(Path::new("src.txt"), BaseSource::Head)
            .unwrap()
            .as_deref(),
        Some("one\ntwo\nthree\n")
    );
    assert_eq!(
        handle
            .load_base_text(Path::new("src.txt"), BaseSource::Index)
            .unwrap()
            .as_deref(),
        Some("one\ntwo\nthree\n")
    );
    // Stage a change: Index base moves, Head base stays.
    repo.write("src.txt", "one\nSTAGED\nthree\n");
    repo.git_ok(&["add", "src.txt"]);
    assert_eq!(
        handle
            .load_base_text(Path::new("src.txt"), BaseSource::Index)
            .unwrap()
            .as_deref(),
        Some("one\nSTAGED\nthree\n")
    );
    assert_eq!(
        handle
            .load_base_text(Path::new("src.txt"), BaseSource::Head)
            .unwrap()
            .as_deref(),
        Some("one\ntwo\nthree\n")
    );
    // Untracked and missing paths have no base.
    repo.write("new.txt", "untracked\n");
    assert_eq!(
        handle
            .load_base_text(Path::new("new.txt"), BaseSource::Index)
            .unwrap(),
        None
    );
    assert_eq!(
        handle
            .load_base_text(Path::new("missing.txt"), BaseSource::Head)
            .unwrap(),
        None
    );
}

#[test]
fn gutter_for_open_buffer_and_reload_on_stage() {
    let repo = seeded();
    let handle = repo.open();
    let mut gutter = handle
        .gutter_for(Path::new("src.txt"), BaseSource::Index)
        .expect("gutter");
    gutter.update_immediate("one\nTWO\nthree\n", 1);
    assert_eq!(gutter.hunks().len(), 1);
    assert_eq!(gutter.hunks()[0].new_range, 1..2);

    // Save + stage the buffer text; base reload clears the hunk.
    repo.write("src.txt", "one\nTWO\nthree\n");
    repo.git_ok(&["add", "src.txt"]);
    let base = handle
        .load_base_text(Path::new("src.txt"), BaseSource::Index)
        .unwrap()
        .unwrap();
    let update = gutter.reload_base(&base).expect("reload update");
    assert!(update.hunks.is_empty());
    assert!(gutter.hunks().is_empty());
}

#[test]
fn untracked_buffer_diffs_against_empty_base() {
    let repo = seeded();
    let mut gutter = repo
        .open()
        .gutter_for(Path::new("brand-new.txt"), BaseSource::Index)
        .expect("gutter for untracked");
    assert_eq!(gutter.base_text(), "");
    gutter.update_immediate("hello\nworld\n", 1);
    assert_eq!(gutter.hunks().len(), 1);
    assert_eq!(gutter.hunks()[0].mark(), kestrel_git::GutterMark::Added);
    assert_eq!(gutter.mark_at(0, 2), Some(kestrel_git::GutterMark::Added));
}

fn wait_for_update(
    task: &mut kestrel_git::GutterTask,
    want_version: u64,
) -> kestrel_git::GutterUpdate {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(update) = task.poll() {
            if update.version >= want_version {
                return update;
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for v{want_version}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn background_gutter_is_debounced_and_versioned() {
    let repo = seeded();
    let handle = repo.open();
    let mut task = handle
        .spawn_gutter(
            Path::new("src.txt"),
            BaseSource::Index,
            Duration::from_millis(30),
        )
        .expect("spawn gutter");

    assert!(task.submit("one\nTWO\nthree\n".to_string(), 1));
    // Rapid-fire follow-up edits coalesce; stale versions never win.
    assert!(task.submit("one\nTWO!\nthree\n".to_string(), 2));
    let update = wait_for_update(&mut task, 2);
    assert_eq!(update.hunks.len(), 1);
    assert_eq!(update.hunks[0].new_range, 1..2);

    // Stage the newest text and reload the base in the worker: the
    // rediff against the new base is clean at the same version.
    repo.write("src.txt", "one\nTWO!\nthree\n");
    repo.git_ok(&["add", "src.txt"]);
    assert!(task.request_base_reload());
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(update) = task.poll() {
            if update.hunks.is_empty() {
                break;
            }
        }
        assert!(Instant::now() < deadline, "reload rediff never arrived");
        std::thread::sleep(Duration::from_millis(5));
    }
    task.join();
}

#[test]
fn pure_buffer_gutter_needs_no_repo() {
    // The debounce/version machine is usable standalone (tests,
    // benches, non-worktree buffers).
    let mut gutter = BufferGutter::new("mem.txt", BaseSource::Index, "x\ny\n");
    gutter.update_immediate("x\nY\n", 1);
    assert_eq!(gutter.hunks().len(), 1);
    assert_eq!(
        gutter.mark_at(1, 2),
        Some(kestrel_git::GutterMark::Modified)
    );
}
