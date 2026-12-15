//! Behaviour tests for the remote filesystem through the real
//! `kestrel-remote --stdio --root <dir>` binary: the client half
//! (`RemoteFs` over a `PipeLink`) speaks framed protocol v1 through
//! the daemon's stdin/stdout pipes, exactly as it will through SSH.
//!
//! Covered end to end: handshake capability negotiation, atomic
//! write/read/list/stat, host-side search streaming, `notify`-backed
//! watching, root confinement on the daemon, the capability gate
//! for unnegotiated `Fs`/`Search` requests, and (issue #515) the
//! protocol-v2 filesystem mutations with their version/capability
//! gates: a v1-negotiated session is refused `unsupported_protocol`
//! while its v1 operations keep working, a v2 session without
//! `fs_mutate` is refused `forbidden`, and a v2 session with it can
//! copy/rename/mkdir/remove server-side.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use kestrel_project::fs::{block_on, Fs, FsErrorKind, WatchEventKind};
use kestrel_remote::{PipeLink, RemoteFs, RemoteLink};
use kestrel_remote_proto::{decode, try_encode, Capabilities, ErrorCode, Request, Response};

const TIMEOUT: Duration = Duration::from_secs(20);

/// A unique temp directory, removed on drop.
struct TempRoot(PathBuf);

impl TempRoot {
    fn new() -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "kestrel-daemon-fs-test-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        TempRoot(path)
    }

    fn write(&self, relative: &str, data: &[u8]) {
        let path = self.0.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&path, data).unwrap();
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A spawned daemon plus a `PipeLink` over its stdio pipes.
struct Daemon {
    child: Child,
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    link: Option<Arc<PipeLink>>,
}

impl Daemon {
    fn spawn(root: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_kestrel-remote"))
            .args(["--stdio", "--root"])
            .arg(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn kestrel-remote");
        let mut stdout = child.stdout.take().expect("stdout piped");
        let (inbound_tx, inbound_rx) = mpsc::channel::<Response>();
        thread::spawn(move || {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 8192];
            loop {
                match stdout.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&chunk[..n]);
                        loop {
                            match decode::<Response>(&buf) {
                                Ok(Some((resp, used))) => {
                                    buf.drain(..used);
                                    if inbound_tx.send(resp).is_err() {
                                        return;
                                    }
                                }
                                Ok(None) => break,
                                Err(_) => return,
                            }
                        }
                    }
                }
            }
        });
        let stdin = Arc::new(Mutex::new(Some(child.stdin.take().expect("stdin piped"))));
        let writer = Arc::clone(&stdin);
        let link = PipeLink::new(
            move |req: &Request| {
                let frame = try_encode(req).map_err(|error| error.to_string())?;
                let mut stdin = writer.lock().unwrap();
                let stdin = stdin.as_mut().ok_or_else(|| "stdin closed".to_string())?;
                stdin
                    .write_all(&frame)
                    .and_then(|()| stdin.flush())
                    .map_err(|error| error.to_string())
            },
            inbound_rx,
        );
        Daemon {
            child,
            stdin,
            link: Some(Arc::new(link)),
        }
    }

    fn link(&self) -> Arc<PipeLink> {
        Arc::clone(self.link.as_ref().expect("link present"))
    }

    fn hello(&self, id: u64, capabilities: Capabilities) -> Capabilities {
        self.hello_protocol(id, 1, capabilities).1
    }

    /// Hello at an explicit protocol major; returns the negotiated
    /// `(protocol, capabilities)` from the Pong.
    fn hello_protocol(
        &self,
        id: u64,
        protocol: u32,
        capabilities: Capabilities,
    ) -> (u32, Capabilities) {
        let response = self
            .link()
            .call(&Request::Hello {
                id,
                protocol,
                version: "fs-integration-test".to_string(),
                capabilities,
                auth_token: None,
            })
            .expect("hello call");
        match response {
            Response::Pong {
                protocol,
                capabilities,
                ..
            } => (protocol, capabilities),
            other => panic!("expected Pong, got {other:?}"),
        }
    }

    /// Drops the link and stdin (EOF), then waits for the daemon to
    /// exit, panicking past `timeout`.
    fn close_and_wait(&mut self, timeout: Duration) -> ExitStatus {
        // Dropping the link releases its writer clone; closing our own
        // handle then gives the daemon its EOF.
        self.link.take();
        let taken = self.stdin.lock().unwrap().take();
        drop(taken);
        let deadline = Instant::now() + timeout;
        loop {
            match self.child.try_wait().expect("try_wait") {
                Some(status) => return status,
                None => {
                    assert!(Instant::now() < deadline, "daemon did not exit");
                    thread::sleep(Duration::from_millis(20));
                }
            }
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn remote_fs_search_and_watch_over_stdio_pipes() {
    let root = TempRoot::new();
    let mut daemon = Daemon::spawn(&root.0);
    let caps = daemon.hello(9001, Capabilities::all());
    assert!(caps.fs_read && caps.fs_write && caps.fs_watch && caps.search);

    let fs = RemoteFs::new(daemon.link(), root.0.clone());
    std::fs::create_dir_all(root.0.join("src")).unwrap();

    // Atomic write + read back with exact bytes (CRLF preserved).
    block_on(fs.write_atomic(Path::new("src/main.rs"), b"fn main() {}\r\n")).expect("remote write");
    assert_eq!(
        block_on(fs.read(Path::new("src/main.rs"))).unwrap(),
        b"fn main() {}\r\n"
    );
    let metadata = block_on(fs.metadata(Path::new("src/main.rs"))).unwrap();
    assert!(metadata.is_file);
    assert_eq!(metadata.len, 14);

    let entries = block_on(fs.read_dir(Path::new("src"))).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "main.rs");
    assert_eq!(
        block_on(fs.read(&entries[0].path)).unwrap(),
        b"fn main() {}\r\n"
    );

    // Host-side search streams hits back over the same pipes.
    block_on(fs.write_atomic(Path::new("src/lib.rs"), b"// needle here\n")).expect("remote write");
    let mut hits = fs
        .search_all(Path::new("."), "needle", false, true, None, None)
        .unwrap();
    hits.sort_by(|a, b| a.path.cmp(&b.path));
    assert_eq!(hits.len(), 1);
    assert!(hits[0].path.ends_with("lib.rs"));
    assert_eq!(hits[0].line, 1);

    // The daemon refuses paths outside its --root even when the
    // request bypasses the client's own lexical check.
    let outside = root.0.join("../outside-secret.txt");
    let response = daemon
        .link()
        .call(&Request::FsRead {
            id: 9100,
            path: outside.to_string_lossy().into_owned(),
            offset: None,
            max_bytes: None,
        })
        .expect("raw read call");
    assert!(
        matches!(
            response,
            Response::Error {
                code: ErrorCode::Forbidden,
                ..
            }
        ),
        "expected daemon Forbidden, got {response:?}"
    );
    // ...and the typed client refuses escapes on its side too.
    assert_eq!(
        block_on(fs.read(Path::new("../outside-secret.txt")))
            .unwrap_err()
            .kind(),
        FsErrorKind::OutsideRoot
    );

    // Watching: registration is complete when watch() returns (the
    // barrier round trip), so a subsequent create is reported.
    let mut stream = block_on(fs.watch(Path::new("src"))).unwrap();
    root.write("src/live.rs", b"// live\n");
    let target = root.0.join("src/live.rs");
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if let Some(event) = stream.try_next() {
            if event.kind == WatchEventKind::Created
                && (event.path == target || event.path.ends_with("live.rs"))
            {
                break;
            }
        }
        assert!(Instant::now() < deadline, "timed out waiting for Created");
        thread::sleep(Duration::from_millis(10));
    }
    drop(stream);

    // Watching a nonexistent path fails promptly, not by hanging.
    let error = match block_on(fs.watch(Path::new("missing-dir"))) {
        Ok(_) => panic!("watching a missing path must fail"),
        Err(error) => error,
    };
    assert_eq!(error.kind(), FsErrorKind::NotFound);

    let status = daemon.close_and_wait(Duration::from_secs(10));
    assert!(status.success(), "daemon exit status: {status}");
}

#[test]
fn unnegotiated_capabilities_are_forbidden_and_daemon_survives() {
    let root = TempRoot::new();
    root.write("a.txt", b"needle\n");
    let mut daemon = Daemon::spawn(&root.0);

    // Hello negotiating nothing: Fs/Search must be refused.
    let caps = daemon.hello(9201, Capabilities::empty());
    assert_eq!(caps, Capabilities::empty());

    let search = daemon
        .link()
        .call(&Request::Search {
            id: 9202,
            root: root.0.to_string_lossy().into_owned(),
            pattern: "needle".to_string(),
            regex: false,
            case_sensitive: true,
            glob: None,
            max_results: None,
        })
        .expect("search call");
    assert!(
        matches!(
            search,
            Response::Error {
                code: ErrorCode::Forbidden,
                ..
            }
        ),
        "expected Forbidden for unnegotiated Search, got {search:?}"
    );

    let read = daemon
        .link()
        .call(&Request::FsRead {
            id: 9203,
            path: root.0.join("a.txt").to_string_lossy().into_owned(),
            offset: None,
            max_bytes: None,
        })
        .expect("read call");
    assert!(matches!(
        read,
        Response::Error {
            code: ErrorCode::Forbidden,
            ..
        }
    ));

    // A second Hello that negotiates the capabilities opens the gate;
    // the daemon was unharmed by the refusals.
    let caps = daemon.hello(9204, Capabilities::all());
    assert!(caps.fs_read && caps.search);
    let fs = RemoteFs::new(daemon.link(), root.0.clone());
    assert_eq!(block_on(fs.read(Path::new("a.txt"))).unwrap(), b"needle\n");

    let status = daemon.close_and_wait(Duration::from_secs(10));
    assert!(status.success(), "daemon exit status: {status}");
}

#[test]
fn v2_fs_mutations_over_stdio_with_version_and_capability_gates() {
    // Issue #515 end to end over the real binary's pipes, in three
    // sessions against one daemon (each Hello re-negotiates):
    //   1. protocol 1: mutations refused unsupported_protocol, v1 ops fine;
    //   2. protocol 2 without fs_mutate: mutations refused forbidden;
    //   3. protocol 2 with fs_mutate: copy/rename/mkdir/remove succeed.
    let root = TempRoot::new();
    root.write("src/Day14.java", b"class Day14 {}\n");
    let mut daemon = Daemon::spawn(&root.0);
    let link = daemon.link();
    let abs = |rel: &str| root.0.join(rel).to_string_lossy().into_owned();

    // Session 1: a protocol-v1 client (advertising everything).
    let (protocol, caps) = daemon.hello_protocol(9301, 1, Capabilities::all());
    assert_eq!(protocol, 1);
    assert!(caps.fs_read && caps.fs_write);
    assert!(!caps.fs_mutate, "v1 negotiation must not promise FsMutate");

    let refused = link
        .call(&Request::FsCreateDir {
            id: 9302,
            path: abs("inputs"),
            all: true,
        })
        .expect("create-dir call");
    assert!(
        matches!(
            refused,
            Response::Error {
                code: ErrorCode::UnsupportedProtocol,
                ..
            }
        ),
        "expected UnsupportedProtocol on a v1 session, got {refused:?}"
    );
    assert!(!root.0.join("inputs").exists(), "nothing may be created");

    // The v1 message set still works on that same session.
    let fs = RemoteFs::new(daemon.link(), root.0.clone());
    assert_eq!(
        block_on(fs.read(Path::new("src/Day14.java"))).unwrap(),
        b"class Day14 {}\n"
    );

    // Session 2: protocol 2, but fs_mutate not advertised.
    let (protocol, caps) = daemon.hello_protocol(
        9303,
        2,
        Capabilities {
            fs_read: true,
            ..Default::default()
        },
    );
    assert_eq!(protocol, 2);
    assert!(!caps.fs_mutate);
    let refused = link
        .call(&Request::FsCopy {
            id: 9304,
            path: abs("src/Day14.java"),
            to: abs("src/Day15.java"),
            overwrite: false,
        })
        .expect("copy call");
    assert!(
        matches!(
            refused,
            Response::Error {
                code: ErrorCode::Forbidden,
                ..
            }
        ),
        "expected Forbidden without fs_mutate, got {refused:?}"
    );
    assert!(!root.0.join("src/Day15.java").exists());

    // Session 3: protocol 2 with fs_mutate — the full new-day flow.
    let (protocol, caps) = daemon.hello_protocol(9305, 2, Capabilities::all());
    assert_eq!(protocol, 2);
    assert!(caps.fs_mutate);

    let resp = link
        .call(&Request::FsCopy {
            id: 9306,
            path: abs("src/Day14.java"),
            to: abs("src/Day15.java"),
            overwrite: false,
        })
        .expect("copy call");
    assert_eq!(resp, Response::Ack { id: 9306 });
    assert_eq!(
        std::fs::read(root.0.join("src/Day15.java")).unwrap(),
        b"class Day14 {}\n"
    );

    let resp = link
        .call(&Request::FsCreateDir {
            id: 9307,
            path: abs("inputs/day15"),
            all: true,
        })
        .expect("create-dir call");
    assert_eq!(resp, Response::Ack { id: 9307 });
    assert!(root.0.join("inputs/day15").is_dir());

    let resp = link
        .call(&Request::FsRename {
            id: 9308,
            path: abs("src/Day15.java"),
            to: abs("inputs/day15/Day15.java"),
            overwrite: false,
        })
        .expect("rename call");
    assert_eq!(resp, Response::Ack { id: 9308 });
    assert!(root.0.join("inputs/day15/Day15.java").exists());

    // Existing destination without overwrite: AlreadyExists, untouched.
    let resp = link
        .call(&Request::FsCopy {
            id: 9309,
            path: abs("src/Day14.java"),
            to: abs("inputs/day15/Day15.java"),
            overwrite: false,
        })
        .expect("copy call");
    assert!(matches!(
        resp,
        Response::Error {
            code: ErrorCode::AlreadyExists,
            ..
        }
    ));

    let resp = link
        .call(&Request::FsRemove {
            id: 9310,
            path: abs("inputs/day15/Day15.java"),
        })
        .expect("remove call");
    assert_eq!(resp, Response::Ack { id: 9310 });
    assert!(!root.0.join("inputs/day15/Day15.java").exists());

    let status = daemon.close_and_wait(Duration::from_secs(10));
    assert!(status.success(), "daemon exit status: {status}");
}
