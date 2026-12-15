//! kestrel-remote binary. Usage: `kestrel-remote --version`,
//! `kestrel-remote --help`, or
//! `kestrel-remote --stdio [--root <dir>]...` (see `--help`).
//!
//! `--stdio` serves framed requests on stdin/stdout until EOF. PTY and
//! `Exec` requests are handed to a [`PtyManager`] / [`ExecManager`], whose
//! output frames arrive on a bounded channel drained by a forwarder thread
//! — the only other writer to stdout, under the same lock as the
//! synchronous replies — so interactive output streams as it happens and
//! a slow client exercises the PTY backpressure chain instead of
//! unbounded buffering. EOF on stdin (the SSH session going away) shuts
//! every session down and waits (bounded) for their terminal frames to
//! flush before exiting, so no child is orphaned.
//!
//! With `--root`, both managers and the stateless fallback restrict
//! client paths to the configured roots (issue #102; see
//! [`kestrel_remote::roots`]). Diagnostics go to stderr — stdout is the
//! wire. Usage/configuration errors exit 2 before anything is served.

use std::io::{self, Read, Write};
use std::sync::mpsc::{channel, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use kestrel_remote::cli::{parse_args, CliMode, HELP, USAGE};
use kestrel_remote::exec::ExecManager;
use kestrel_remote::pty::PtyManager;
use kestrel_remote::roots::RootSet;
use kestrel_remote::{handle_with_roots, VERSION};
use kestrel_remote_proto::{decode, encode, try_encode, ErrorCode, Request, Response};

/// Frames the PTY output channel holds before session threads block
/// (backpressure; see `pty` module docs).
const PTY_OUTPUT_QUEUE_CAPACITY: usize = 64;

/// Frames one response for stdout. Payloads like file contents and
/// streamed output (including PTY output) are unbounded; never emit a
/// frame the client cannot decode. An oversized response fails here as
/// a terminal `Error` for its request instead.
fn frame_response(resp: &Response) -> Vec<u8> {
    match try_encode(resp) {
        Ok(frame) => frame,
        Err(e) => encode(&Response::Error {
            id: resp.id(),
            code: ErrorCode::Internal,
            message: format!("response too large to frame: {e}"),
        }),
    }
}
/// How long shutdown waits for session threads to report their terminal
/// frames and the forwarder to flush before exiting anyway (a grandchild
/// holding a PTY slave open must not hang the daemon forever).
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match parse_args(&args) {
        Ok(CliMode::Version) => {
            println!("kestrel-remote {VERSION}");
        }
        Ok(CliMode::Help) => {
            print!("{HELP}");
        }
        Ok(CliMode::Serve { roots }) => {
            let root_set = if roots.is_empty() {
                None
            } else {
                match RootSet::new(roots) {
                    Ok(set) => Some(Arc::new(set)),
                    Err(e) => {
                        eprintln!("kestrel-remote: {e}");
                        std::process::exit(2);
                    }
                }
            };
            if let Err(e) = serve_stdio(root_set) {
                eprintln!("kestrel-remote: {e}");
                std::process::exit(1);
            }
        }
        Err(e) => {
            eprintln!("kestrel-remote: {e}\n{USAGE}");
            std::process::exit(2);
        }
    }
}

/// Serves framed requests on stdin/stdout until EOF, a framing error, or
/// a stdout write failure; then terminates every PTY session and exits.
/// `roots` restricts client paths (see the module docs); `None` is the
/// legacy unrestricted mode.
fn serve_stdio(roots: Option<Arc<RootSet>>) -> io::Result<()> {
    match &roots {
        Some(set) => {
            let dirs: Vec<String> = set
                .roots()
                .iter()
                .map(|r| r.display().to_string())
                .collect();
            eprintln!("kestrel-remote: serving (roots: {})", dirs.join(", "));
        }
        None => {
            eprintln!(
                "kestrel-remote: warning: no --root configured; \
                 Exec/Fs paths are unrestricted (runs as the SSH user)"
            );
        }
    }
    let stdout = Arc::new(Mutex::new(io::stdout()));
    let (pty_tx, pty_rx) = sync_channel::<Response>(PTY_OUTPUT_QUEUE_CAPACITY);
    let (done_tx, done_rx) = channel::<()>();
    let forwarder_stdout = Arc::clone(&stdout);
    thread::spawn(move || {
        // Lock per frame (never while waiting on the channel), so the
        // main loop's synchronous replies are never starved by an idle
        // forwarder.
        while let Ok(resp) = pty_rx.recv() {
            let mut out = forwarder_stdout.lock().unwrap();
            if out.write_all(&frame_response(&resp)).is_err() || out.flush().is_err() {
                break;
            }
        }
        let _ = done_tx.send(());
    });
    let exec = match &roots {
        Some(set) => ExecManager::with_roots(pty_tx.clone(), Arc::clone(set)),
        None => ExecManager::new(pty_tx.clone()),
    };
    let manager = match &roots {
        Some(set) => PtyManager::with_config_and_roots(
            pty_tx,
            kestrel_remote::pty::PtyConfig::default(),
            Arc::clone(set),
        ),
        None => PtyManager::new(pty_tx),
    };

    let mut stdin = io::stdin().lock();
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut broken = false;
    while !broken {
        match stdin.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                loop {
                    match decode::<Request>(&buf) {
                        Ok(Some((req, used))) => {
                            buf.drain(..used);
                            // Abort a PTY target first, then ack under
                            // Cancel's own id (via `handle` below).
                            if let Request::Cancel { target, .. } = &req {
                                manager.cancel(*target);
                                exec.kill(*target);
                            }
                            if manager.handle(&req) || exec.handle(&req) {
                                continue;
                            }
                            let mut out = stdout.lock().unwrap();
                            let mut write_failed = false;
                            for resp in handle_with_roots(&req, roots.as_deref()) {
                                if out.write_all(&frame_response(&resp)).is_err() {
                                    write_failed = true;
                                    break;
                                }
                            }
                            if !write_failed && out.flush().is_err() {
                                write_failed = true;
                            }
                            drop(out);
                            if write_failed {
                                broken = true;
                                break;
                            }
                        }
                        Ok(None) => break,
                        Err(e) => {
                            eprintln!("kestrel-remote: {e}");
                            broken = true;
                            break;
                        }
                    }
                }
            }
            Err(_) => break,
        }
    }

    // Stop every session, then wait (bounded) for the forwarder to flush
    // their terminal frames: the forwarder ends once every sender — the
    // manager's (dropped here) and each session thread's — is gone.
    manager.shutdown();
    exec.shutdown();
    drop(manager);
    drop(exec);
    let _ = done_rx.recv_timeout(SHUTDOWN_GRACE);
    Ok(())
}
