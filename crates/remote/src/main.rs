//! kestrel-remote binary. Usage: kestrel-remote --version | --stdio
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

use std::io::{self, Read, Write};
use std::sync::mpsc::{channel, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use kestrel_remote::exec::ExecManager;
use kestrel_remote::lsp::LspManager;
use kestrel_remote::pty::PtyManager;
use kestrel_remote::{handle, VERSION};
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

fn main() -> io::Result<()> {
    let arg = std::env::args().nth(1).unwrap_or_default();
    match arg.as_str() {
        "--version" => {
            println!("kestrel-remote {VERSION}");
            Ok(())
        }
        "--stdio" => serve_stdio(),
        _ => {
            eprintln!("usage: kestrel-remote --version | --stdio");
            std::process::exit(2);
        }
    }
}

/// Serves framed requests on stdin/stdout until EOF, a framing error, or
/// a stdout write failure; then terminates every PTY session and exits.
fn serve_stdio() -> io::Result<()> {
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
    let lsp_manager = LspManager::new(pty_tx);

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
                            let mut out = stdout.lock().unwrap();
                            let mut write_failed = false;
                            for resp in handle(&req) {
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
    lsp_manager.shutdown();
    drop(lsp_manager);
    drop(exec);
    let _ = done_rx.recv_timeout(SHUTDOWN_GRACE);
    Ok(())
}
