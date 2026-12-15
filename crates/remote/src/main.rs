//! kestrel-remote binary. Usage:
//! `kestrel-remote --version | --stdio [--root <path>]...`
//!
//! `--stdio` serves framed requests on stdin/stdout until EOF. PTY, `Exec` and
//! LSP requests are handed to a [`PtyManager`], [`ExecManager`] and
//! [`LspManager`], whose output frames arrive on
//! a bounded channel drained by a forwarder thread — the only other
//! writer to stdout, under the same lock as the synchronous replies — so
//! interactive output streams as it happens and a slow client exercises
//! the PTY backpressure chain instead of unbounded buffering. EOF on
//! stdin (the SSH session going away) shuts every session down and waits
//! (bounded) for their terminal frames to flush before exiting, so no
//! child is orphaned.
//!
//! Filesystem and search requests go to a [`DaemonFs`] rooted at the
//! `--root` paths (repeatable; the current directory when none is
//! given): every `Fs*`/`Search` path is confined to those roots, and a
//! request whose capability the `Hello` handshake did not negotiate is
//! refused with `Forbidden`. Watch events and search hits stream over
//! the same bounded channel as PTY output.

use std::io::{self, Read, Write};
use std::sync::mpsc::{channel, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use kestrel_remote::exec::ExecManager;
use kestrel_remote::lsp::LspManager;
use kestrel_remote::pty::PtyManager;
use kestrel_remote::{handle, DaemonFs, VERSION};
use kestrel_remote_proto::{
    decode, encode, try_encode, Capabilities, Capability, ErrorCode, Request, Response,
};

use std::path::PathBuf;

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

fn main() -> io::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let stdio = args.iter().any(|arg| arg == "--stdio");
    if args.iter().any(|arg| arg == "--version") && !stdio {
        println!("kestrel-remote {VERSION}");
        return Ok(());
    }
    if !stdio {
        eprintln!("usage: kestrel-remote --version | --stdio [--root <path>]...");
        std::process::exit(2);
    }
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--stdio" => {}
            "--root" => match iter.next() {
                Some(path) => roots.push(PathBuf::from(path)),
                None => {
                    eprintln!("--root requires a path argument");
                    std::process::exit(2);
                }
            },
            _ if arg.starts_with("--root=") => {
                roots.push(PathBuf::from(&arg["--root=".len()..]));
            }
            _ => {
                eprintln!("usage: kestrel-remote --version | --stdio [--root <path>]...");
                std::process::exit(2);
            }
        }
    }
    if roots.is_empty() {
        roots.push(std::env::current_dir()?);
    }
    serve_stdio(roots)
}

/// Serves framed requests on stdin/stdout until EOF, a framing error, or
/// a stdout write failure; then terminates every PTY session and exits.
fn serve_stdio(roots: Vec<PathBuf>) -> io::Result<()> {
    let fs = Arc::new(DaemonFs::new(roots)?);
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
    let exec = ExecManager::new(pty_tx.clone());
    let manager = PtyManager::new(pty_tx.clone());
    // Language-server sessions share the same bounded output channel
    // and forwarder thread: their frames multiplex by id exactly like
    // PTY frames.
    let lsp_manager = LspManager::new(pty_tx.clone());
    // Capabilities the Hello handshake negotiated for this session;
    // empty until a Pong is sent, so pre-Hello Fs/Search is refused.
    let mut negotiated = Capabilities::empty();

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
                                lsp_manager.cancel(*target);
                            }
                            if manager.handle(&req) || exec.handle(&req) {
                                continue;
                            }
                            if lsp_manager.handle(&req) {
                                continue;
                            }
                            // Fs/Search requests need their capability
                            // negotiated; DaemonFs otherwise owns them
                            // (its Cancel handling cancels, then falls
                            // through so the Ack below still goes out).
                            let fs_capability = req.required_capability().filter(|capability| {
                                matches!(
                                    capability,
                                    Capability::FsRead
                                        | Capability::FsWrite
                                        | Capability::FsWatch
                                        | Capability::Search
                                )
                            });
                            let permitted = fs_capability
                                .is_none_or(|capability| capability.enabled_in(&negotiated));
                            if permitted && fs.handle(&req, &pty_tx) {
                                continue;
                            }
                            let replies = match fs_capability {
                                Some(capability) if !permitted => vec![Response::Error {
                                    id: req.id(),
                                    code: ErrorCode::Forbidden,
                                    message: format!(
                                        "{capability:?} capability was not negotiated in the Hello handshake"
                                    ),
                                }],
                                _ => handle(&req),
                            };
                            for resp in &replies {
                                if let Response::Pong { capabilities, .. } = resp {
                                    negotiated = *capabilities;
                                }
                            }
                            let mut out = stdout.lock().unwrap();
                            let mut write_failed = false;
                            for resp in &replies {
                                if out.write_all(&frame_response(resp)).is_err() {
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
    fs.shutdown(&pty_tx);
    manager.shutdown();
    exec.shutdown();
    drop(manager);
    lsp_manager.shutdown();
    drop(lsp_manager);
    drop(exec);
    drop(fs);
    // The forwarder ends only once every sender is gone; this loop's
    // own handle must go too, or shutdown always burns the full grace.
    drop(pty_tx);
    let _ = done_rx.recv_timeout(SHUTDOWN_GRACE);
    Ok(())
}
