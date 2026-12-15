//! Integration tests for `transport` (#46): fetch/pull/push over local
//! remotes, plus SSH fetch/push against an in-process russh server that
//! spawns real `git-upload-pack` / `git-receive-pack` subprocesses.
//!
//! The local fixtures are built with the `git` CLI (test-only dependency
//! on a system git, like the other test suites in this crate).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use kestrel_git::{
    CancelToken, PullOutcome, RemoteOptions, RemoteRef, Repository, SshAuthProvider,
};
use russh::server::Server as _;

fn temp_dir(tag: &str) -> PathBuf {
    static COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "kestrel-git-transport-{tag}-{}-{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(["-C", dir.to_str().unwrap()])
        .args([
            "-c",
            "user.email=transport-tests@kestrel.invalid",
            "-c",
            "user.name=Kestrel Transport Tests",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("git binary available");
    assert!(
        output.status.success(),
        "git {:?} failed in {}: {}",
        args,
        dir.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn write_file(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, contents).unwrap();
}

/// A bare origin with one commit, a local clone of it, and a second clone
/// used to advance the origin.
struct Fixture {
    _root: PathBuf,
    bare: PathBuf,
    local_path: PathBuf,
}

fn make_fixture(tag: &str) -> (Fixture, String) {
    let root = temp_dir(tag);
    let seed = root.join("seed");
    std::fs::create_dir_all(&seed).unwrap();
    git(&seed, &["init", "-b", "main"]);
    write_file(&seed.join("a.txt"), "one\n");
    // Repo-local identity: gix needs a committer identity for reflog
    // entries when updating refs during fetch/pull, and CI runners
    // have no global git config.
    git(
        &seed,
        &["config", "user.email", "transport-tests@kestrel.invalid"],
    );
    git(&seed, &["config", "user.name", "Kestrel Transport Tests"]);
    git(&seed, &["add", "."]);
    git(&seed, &["commit", "-m", "first"]);
    let first = git(&seed, &["rev-parse", "HEAD"]);

    let bare = root.join("origin.git");
    let output = Command::new("git")
        .args([
            "clone",
            "--bare",
            seed.to_str().unwrap(),
            bare.to_str().unwrap(),
        ])
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("git clone");
    assert!(output.status.success(), "bare clone failed");

    let local_path = root.join("local");
    let output = Command::new("git")
        .args([
            "clone",
            bare.to_str().unwrap(),
            local_path.to_str().unwrap(),
        ])
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("git clone");
    assert!(output.status.success(), "local clone failed");
    git(
        &local_path,
        &["config", "user.email", "transport-tests@kestrel.invalid"],
    );
    git(
        &local_path,
        &["config", "user.name", "Kestrel Transport Tests"],
    );

    (
        Fixture {
            _root: root.clone(),
            bare,
            local_path,
        },
        first,
    )
}

/// Adds a commit on top of the bare origin via a scratch clone; returns
/// the new tip sha.
fn advance_origin(fixture: &Fixture, file: &str, contents: &str, message: &str) -> String {
    let other = fixture._root.join("other");
    if !other.exists() {
        let output = Command::new("git")
            .args([
                "clone",
                fixture.bare.to_str().unwrap(),
                other.to_str().unwrap(),
            ])
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("git clone other");
        assert!(output.status.success(), "other clone failed");
    }
    write_file(&other.join(file), contents);
    git(&other, &["add", "."]);
    git(&other, &["commit", "-m", message]);
    let tip = git(&other, &["rev-parse", "HEAD"]);
    git(&other, &["push", "origin", "main"]);
    tip
}

fn url_ref(path: &Path) -> RemoteRef<'_> {
    // Leak-free convenience: callers pass paths we own for the test.
    RemoteRef::Url(path.to_string_lossy().into_owned().leak())
}

#[test]
fn fetch_local_url_updates_remote_tracking_ref() {
    let (fixture, first) = make_fixture("fetch");
    let repo = Repository::open(&fixture.local_path).unwrap();
    let cancel = CancelToken::new();
    let options = RemoteOptions::new(&cancel);

    // Up to date: no ref changes, no pack.
    let outcome = repo
        .fetch(url_ref(&fixture.bare), &options)
        .expect("initial fetch");
    assert!(outcome.refs.is_empty(), "unexpected refs: {outcome:?}");
    assert!(!outcome.received_pack);

    let second = advance_origin(&fixture, "b.txt", "two\n", "second");

    let outcome = repo
        .fetch(url_ref(&fixture.bare), &options)
        .expect("fetch after advance");
    let update = outcome
        .refs
        .iter()
        .find(|r| r.local_ref == "refs/remotes/origin/main")
        .unwrap_or_else(|| panic!("no origin/main update in {:?}", outcome.refs));
    assert_eq!(update.old_oid.as_deref(), Some(first.as_str()));
    assert_eq!(update.new_oid, second);
    assert!(outcome.received_pack, "a pack should have been received");
}

#[test]
fn pull_fast_forwards_then_reports_up_to_date() {
    let (fixture, first) = make_fixture("pull-ff");
    let second = advance_origin(&fixture, "b.txt", "two\n", "second");

    let repo = Repository::open(&fixture.local_path).unwrap();
    let cancel = CancelToken::new();
    let options = RemoteOptions::new(&cancel);

    let outcome = repo.pull(url_ref(&fixture.bare), &options).unwrap();
    match outcome {
        PullOutcome::FastForwarded { branch, from, to } => {
            assert_eq!(branch, "main");
            assert_eq!(from, first);
            assert_eq!(to, second);
        }
        other => panic!("expected FastForwarded, got {other:?}"),
    }
    assert_eq!(
        std::fs::read_to_string(fixture.local_path.join("b.txt")).unwrap(),
        "two\n"
    );
    assert_eq!(git(&fixture.local_path, &["rev-parse", "HEAD"]), second);

    let outcome = repo.pull(url_ref(&fixture.bare), &options).unwrap();
    assert_eq!(outcome, PullOutcome::UpToDate);
}

#[test]
fn pull_diverged_is_reported_without_moving() {
    let (fixture, _first) = make_fixture("pull-diverged");
    advance_origin(&fixture, "b.txt", "two\n", "second");

    // Local-only commit on top of the shared base.
    write_file(&fixture.local_path.join("local.txt"), "mine\n");
    git(&fixture.local_path, &["add", "."]);
    git(&fixture.local_path, &["commit", "-m", "local only"]);
    let local_tip = git(&fixture.local_path, &["rev-parse", "HEAD"]);

    let repo = Repository::open(&fixture.local_path).unwrap();
    let cancel = CancelToken::new();
    let options = RemoteOptions::new(&cancel);
    let outcome = repo.pull(url_ref(&fixture.bare), &options).unwrap();
    match outcome {
        PullOutcome::Diverged { ahead, behind } => {
            assert_eq!(ahead, 1);
            assert_eq!(behind, 1);
        }
        other => panic!("expected Diverged, got {other:?}"),
    }
    assert_eq!(git(&fixture.local_path, &["rev-parse", "HEAD"]), local_tip);
}

#[test]
fn push_local_url_creates_missing_objects_on_server() {
    let (fixture, _first) = make_fixture("push");

    write_file(&fixture.local_path.join("c.txt"), "three\n");
    git(&fixture.local_path, &["add", "."]);
    git(&fixture.local_path, &["commit", "-m", "third"]);
    let tip = git(&fixture.local_path, &["rev-parse", "HEAD"]);

    let repo = Repository::open(&fixture.local_path).unwrap();
    let cancel = CancelToken::new();
    let options = RemoteOptions::new(&cancel);
    let outcome = repo
        .push(url_ref(&fixture.bare), &["main:main"], &options)
        .expect("push");
    assert!(outcome.unpack_ok, "server failed to unpack: {outcome:?}");
    let reference = outcome
        .refs
        .iter()
        .find(|r| r.ref_name == "refs/heads/main")
        .expect("main ref outcome");
    assert!(reference.accepted, "push rejected: {reference:?}");
    assert_eq!(
        git(&fixture.bare, &["rev-parse", "refs/heads/main"]),
        tip,
        "bare tip did not advance to the pushed commit"
    );
}

#[test]
fn push_non_fast_forward_is_rejected_with_message() {
    let (fixture, _first) = make_fixture("push-non-ff");
    advance_origin(&fixture, "b.txt", "two\n", "second");

    // Local commit diverges from the new origin tip.
    write_file(&fixture.local_path.join("local.txt"), "mine\n");
    git(&fixture.local_path, &["add", "."]);
    git(&fixture.local_path, &["commit", "-m", "local only"]);

    let repo = Repository::open(&fixture.local_path).unwrap();
    let cancel = CancelToken::new();
    let options = RemoteOptions::new(&cancel);
    let outcome = repo
        .push(url_ref(&fixture.bare), &["main:main"], &options)
        .expect("push call itself succeeds");
    let reference = outcome
        .refs
        .iter()
        .find(|r| r.ref_name == "refs/heads/main")
        .expect("main ref outcome");
    assert!(!reference.accepted, "non-ff push must be rejected");
    let message = reference.message.clone().unwrap_or_default();
    assert!(
        message.contains("non-fast-forward") || message.contains("rejected"),
        "unexpected rejection message: {message:?}"
    );
}

// ---------------------------------------------------------------------
// SSH: in-process russh server fronting git-upload-pack/receive-pack.

struct TestAuth {
    pem: Vec<u8>,
    host_checks: Arc<Mutex<Vec<String>>>,
}

impl SshAuthProvider for TestAuth {
    fn private_key(&self, _user: &str, _host: &str) -> Option<Vec<u8>> {
        Some(self.pem.clone())
    }

    fn check_host_key(&self, host: &str, port: u16, fingerprint_sha256_b64: &str) -> bool {
        self.host_checks
            .lock()
            .unwrap()
            .push(format!("{host}:{port}:{fingerprint_sha256_b64}"));
        true
    }
}

struct GitHandler {
    stdins: HashMap<russh::ChannelId, tokio::process::ChildStdin>,
}

impl russh::server::Handler for GitHandler {
    type Error = russh::Error;

    async fn auth_publickey(
        &mut self,
        _user: &str,
        _key: russh::server::VerifiedPublicKey<'_>,
    ) -> Result<russh::server::Auth, Self::Error> {
        Ok(russh::server::Auth::Accept)
    }

    async fn channel_open_session(
        &mut self,
        _channel: russh::Channel<russh::server::Msg>,
        reply: russh::server::ChannelOpenHandle,
        _session: &mut russh::server::Session,
    ) -> Result<(), Self::Error> {
        reply.accept().await;
        Ok(())
    }

    async fn exec_request(
        &mut self,
        channel: russh::ChannelId,
        data: &[u8],
        session: &mut russh::server::Session,
    ) -> Result<(), Self::Error> {
        use tokio::io::AsyncReadExt;
        let command = String::from_utf8_lossy(data).into_owned();
        let (program, path) = command.split_once(' ').unwrap_or(("", ""));
        let path = path.trim().trim_matches('\'');
        let mut child = match tokio::process::Command::new(program)
            .arg(path)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            Ok(child) => child,
            Err(_) => {
                let _ = session.exit_status_request(channel, 127);
                let _ = session.close(channel);
                return Ok(());
            }
        };
        let stdin = child.stdin.take().unwrap();
        let mut stdout = child.stdout.take().unwrap();
        self.stdins.insert(channel, stdin);
        let _ = session.channel_success(channel);
        let handle = session.handle();
        tokio::spawn(async move {
            let mut buf = [0u8; 16384];
            loop {
                match stdout.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let bytes: russh::keys::ssh_encoding::bytes::Bytes =
                            buf[..n].to_vec().into();
                        if handle.data(channel, bytes).await.is_err() {
                            break;
                        }
                    }
                }
            }
            let status = child.wait().await.ok().and_then(|s| s.code()).unwrap_or(1);
            let _ = handle.exit_status_request(channel, status as u32).await;
            let _ = handle.eof(channel).await;
            let _ = handle.close(channel).await;
        });
        Ok(())
    }

    async fn data(
        &mut self,
        channel: russh::ChannelId,
        data: &[u8],
        _session: &mut russh::server::Session,
    ) -> Result<(), Self::Error> {
        use tokio::io::AsyncWriteExt;
        if let Some(stdin) = self.stdins.get_mut(&channel) {
            let _ = stdin.write_all(data).await;
            let _ = stdin.flush().await;
        }
        Ok(())
    }

    async fn channel_eof(
        &mut self,
        channel: russh::ChannelId,
        _session: &mut russh::server::Session,
    ) -> Result<(), Self::Error> {
        // Dropping stdin gives upload-pack/receive-pack their EOF.
        self.stdins.remove(&channel);
        Ok(())
    }
}

struct GitServer;

impl russh::server::Server for GitServer {
    type Handler = GitHandler;

    fn new_client(&mut self, _peer: Option<std::net::SocketAddr>) -> Self::Handler {
        GitHandler {
            stdins: HashMap::new(),
        }
    }
}

fn test_keypair(seed: u8) -> russh::keys::ssh_key::PrivateKey {
    let keypair = russh::keys::ssh_key::private::Ed25519Keypair::from_seed(&[seed; 32]);
    russh::keys::ssh_key::PrivateKey::from(keypair)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ssh_fetch_and_push_roundtrip() {
    let (fixture, first) = make_fixture("ssh");
    let second = advance_origin(&fixture, "b.txt", "two\n", "second");

    // Server: host key + listener on an ephemeral port.
    let host_key = test_keypair(11);
    let config = Arc::new(russh::server::Config {
        keys: vec![host_key],
        auth_rejection_time: std::time::Duration::from_millis(5),
        auth_rejection_time_initial: Some(std::time::Duration::ZERO),
        ..Default::default()
    });
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let mut server = GitServer;
        let _ = server.run_on_socket(config, &listener).await;
    });

    // Client identity.
    let client_key = test_keypair(22);
    let pem = client_key
        .to_openssh(russh::keys::ssh_key::LineEnding::LF)
        .unwrap()
        .as_bytes()
        .to_vec();
    let host_checks = Arc::new(Mutex::new(Vec::new()));
    let auth: Arc<dyn SshAuthProvider> = Arc::new(TestAuth {
        pem,
        host_checks: Arc::clone(&host_checks),
    });

    let url = format!("ssh://git@127.0.0.1:{port}{}", fixture.bare.display());

    // The fetch/push API is synchronous (blocking); drive it off the
    // async runtime via spawn_blocking, as production callers on iOS
    // call it from a background queue, never from a runtime thread.
    let local_for_fetch = fixture.local_path.clone();
    let url_for_fetch = url.clone();
    let auth_for_fetch = Arc::clone(&auth);
    let outcome = tokio::task::spawn_blocking(move || -> Result<_, kestrel_git::GitError> {
        let repo = Repository::open(&local_for_fetch)?;
        let cancel = CancelToken::new();
        let mut options = RemoteOptions::new(&cancel);
        options.ssh = Some(auth_for_fetch);
        repo.fetch(RemoteRef::Url(&url_for_fetch), &options)
    })
    .await
    .expect("fetch task")
    .expect("ssh fetch");
    let update = outcome
        .refs
        .iter()
        .find(|r| r.local_ref == "refs/remotes/origin/main")
        .unwrap_or_else(|| panic!("no origin/main update over ssh: {:?}", outcome.refs));
    assert_eq!(update.old_oid.as_deref(), Some(first.as_str()));
    assert_eq!(update.new_oid, second);
    assert!(outcome.received_pack);

    let checks = host_checks.lock().unwrap().clone();
    assert!(
        checks.iter().any(|c| c.starts_with("127.0.0.1:")),
        "host key check should have been consulted: {checks:?}"
    );

    // Fast-forward the local branch to the fetched tip, then push a
    // fresh commit on top over the same SSH endpoint.
    let local_for_pull = fixture.local_path.clone();
    let url_for_pull = url.clone();
    let auth_for_pull = Arc::clone(&auth);
    let pull_outcome = tokio::task::spawn_blocking(move || -> Result<_, kestrel_git::GitError> {
        let repo = Repository::open(&local_for_pull)?;
        let cancel = CancelToken::new();
        let mut options = RemoteOptions::new(&cancel);
        options.ssh = Some(auth_for_pull);
        repo.pull(RemoteRef::Url(&url_for_pull), &options)
    })
    .await
    .expect("pull task")
    .expect("ssh pull");
    assert!(
        matches!(pull_outcome, PullOutcome::FastForwarded { .. }),
        "expected fast-forward pull over ssh, got {pull_outcome:?}"
    );
    write_file(&fixture.local_path.join("c.txt"), "three\n");
    git(&fixture.local_path, &["add", "."]);
    git(&fixture.local_path, &["commit", "-m", "third"]);
    let tip = git(&fixture.local_path, &["rev-parse", "HEAD"]);

    let local_for_push = fixture.local_path.clone();
    let auth_for_push = Arc::clone(&auth);
    let outcome = tokio::task::spawn_blocking(move || -> Result<_, kestrel_git::GitError> {
        let repo = Repository::open(&local_for_push)?;
        let cancel = CancelToken::new();
        let mut options = RemoteOptions::new(&cancel);
        options.ssh = Some(auth_for_push);
        repo.push(RemoteRef::Url(&url), &["main:main"], &options)
    })
    .await
    .expect("push task")
    .expect("ssh push");
    assert!(outcome.unpack_ok, "ssh push unpack failed: {outcome:?}");
    let reference = outcome
        .refs
        .iter()
        .find(|r| r.ref_name == "refs/heads/main")
        .expect("main ref outcome");
    assert!(reference.accepted, "ssh push rejected: {reference:?}");
    assert_eq!(git(&fixture.bare, &["rev-parse", "refs/heads/main"]), tip);
}

/// Regression (issue #774): a pull fast-forward must not write
/// through a symlinked parent directory out of the worktree.
/// The origin advances `linkdir/file.txt`; locally `linkdir` is a
/// symlink to an outside directory holding a same-named file.
#[cfg(unix)]
#[test]
fn pull_fast_forward_refuses_symlinked_parent() {
    let (fixture, first) = make_fixture("pull-symlink-parent");
    let _second = advance_origin(&fixture, "linkdir/file.txt", "from origin\n", "second");

    let outside = temp_dir("pull-outside");
    write_file(&outside.join("file.txt"), "outside secret\n");
    std::os::unix::fs::symlink(&outside, fixture.local_path.join("linkdir")).unwrap();

    let repo = Repository::open(&fixture.local_path).unwrap();
    let cancel = CancelToken::new();
    let options = RemoteOptions::new(&cancel);
    let result = repo.pull(url_ref(&fixture.bare), &options);
    assert!(result.is_err(), "pull through symlinked parent: {result:?}");
    assert_eq!(
        std::fs::read_to_string(outside.join("file.txt")).unwrap(),
        "outside secret\n",
        "outside file must not be overwritten"
    );
    assert_eq!(
        git(&fixture.local_path, &["rev-parse", "HEAD"]),
        first,
        "HEAD must not move when the checkout is refused"
    );
    let _ = std::fs::remove_dir_all(&outside);
}
