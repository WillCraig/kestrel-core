//! Behaviour tests for the remote filesystem through the real
//! `kestrel-remote --stdio --root <dir>` binary: the client half
//! (`RemoteFs` over a `PipeLink`) speaks framed protocol v1 through
//! the daemon's stdin/stdout pipes, exactly as it will through SSH.
//!
//! Covered end to end: handshake capability negotiation, atomic
//! write/read/list/stat, host-side search streaming, `notify`-backed
//! watching, root confinement on the daemon, and the capability gate
//! for unnegotiated `Fs`/`Search` requests.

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
        let response = self
            .link()
            .call(&Request::Hello {
                id,
                protocol: 1,
                version: "fs-integration-test".to_string(),
                capabilities,
            })
            .expect("hello call");
        match response {
            Response::Pong { capabilities, .. } => capabilities,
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
