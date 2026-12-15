//! kestrel-remote binary. Usage: `kestrel-remote --version`,
//! `kestrel-remote --help`, or
//! `kestrel-remote --stdio [--root <dir>]...` (see `--help`).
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
//! given): every `Fs*`/`Search` path is confined to those roots. Every
//! request — `Fs*`/`Search` and `Exec`/PTY/LSP alike — whose capability
//! the `Hello` handshake did not negotiate is refused with `Forbidden`
//! before dispatch. Watch events and search hits stream over
//! the same bounded channel as PTY output.
//!
//! Root restriction (issue #102): with `--root`, the same roots also
//! confine `Exec`/`PtyOpen` cwds (inside their managers) and
//! `LspSpawn` cwd (gated in the loop below) — a cwd outside every root
//! ends the request with `Forbidden` and spawns nothing. Without
//! `--root`, process cwds stay unrestricted (the startup warning says
//! so) while `Fs`/`Search` keep the current-directory confinement
//! above. Diagnostics go to stderr — stdout is the wire.

use std::io::{self, Read, Write};
use std::sync::mpsc::{channel, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use kestrel_remote::cli::{parse_args, CliMode, HELP, USAGE};
use kestrel_remote::exec::ExecManager;
use kestrel_remote::lsp::LspManager;
use kestrel_remote::pty::PtyManager;
use kestrel_remote::roots::RootSet;
use kestrel_remote::{handle_with_roots, DaemonFs, VERSION};
use kestrel_remote_proto::{
    decode, encode, try_encode, Capabilities, ErrorCode, Request, Response,
};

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
        Ok(CliMode::Serve {
            roots,
            require_token,
        }) => {
            // `--require-token`: resolve and validate the shared
            // secret before serving anything. A missing/empty/short
            // `KESTREL_REMOTE_TOKEN` is a startup configuration
            // error (exit 2), like a bad `--root`.
            let required_token = match kestrel_remote::check_required_token(
                require_token,
                kestrel_remote::token_from_env(),
            ) {
                Ok(token) => token,
                Err(e) => {
                    eprintln!("kestrel-remote: {e}");
                    std::process::exit(2);
                }
            };
            if let Some(token) = &required_token {
                if token.len() < kestrel_remote::RECOMMENDED_TOKEN_LEN {
                    eprintln!(
                        "kestrel-remote: warning: {} is {} characters; \
                         32 or more are recommended",
                        kestrel_remote::REMOTE_TOKEN_ENV,
                        token.len()
                    );
                }
            }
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
            if let Err(e) = serve_stdio(root_set, required_token.as_deref()) {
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
/// a stdout write failure; then terminates every session and exits.
/// `roots` restricts process cwds and `Fs`/`Search` paths (see the
/// module docs); `None` leaves cwds unrestricted and confines
/// `Fs`/`Search` to the working directory. When `required_token`
/// is `Some`, the opening `Hello` must present it (constant-time
/// comparison) before protocol negotiation or any capability is
/// granted; a missing/wrong token answers terminal `Forbidden`
/// and closes the session.
fn serve_stdio(roots: Option<Arc<RootSet>>, required_token: Option<&str>) -> io::Result<()> {
    let fs_roots = match &roots {
        Some(set) => set.roots().to_vec(),
        None => vec![std::env::current_dir()?],
    };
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
                 Exec/Pty/LSP cwds are unrestricted, Fs/Search confined to {}",
                fs_roots[0].display()
            );
        }
    }
    if required_token.is_some() {
        eprintln!("kestrel-remote: daemon token required (--require-token)");
    }
    let fs = Arc::new(DaemonFs::new(fs_roots)?);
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
            pty_tx.clone(),
            kestrel_remote::pty::PtyConfig::default(),
            Arc::clone(set),
        ),
        None => PtyManager::new(pty_tx.clone()),
    };
    // Language-server sessions share the same bounded output channel
    // and forwarder thread: their frames multiplex by id exactly like
    // PTY frames.
    let lsp_manager = match &roots {
        Some(set) => LspManager::with_config_and_roots(
            pty_tx.clone(),
            kestrel_remote::lsp::LspConfig::default(),
            Arc::clone(set),
        ),
        None => LspManager::new(pty_tx.clone()),
    };
    // Capabilities the Hello handshake negotiated for this session;
    // empty until a Pong is sent, so pre-Hello requests are refused.
    let mut negotiated = Capabilities::empty();
    // Protocol major the handshake negotiated (0 until a Pong is sent).
    // Requests needing a higher major (the protocol-v2 filesystem
    // mutations) are refused below, so a v1-negotiated session never
    // carries a frame its peer cannot decode — and a v2 client against
    // this daemon simply negotiates 2 and uses them.
    let mut negotiated_protocol: u32 = 0;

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
                            // Auth-token gate (`--require-token`):
                            // checked on the `Hello`, before protocol
                            // negotiation, the capability gate, or any
                            // manager/Fs dispatch — a missing or wrong
                            // token is refused with the existing
                            // `Forbidden` code and the session closes
                            // (no further frames are served). Every
                            // `Hello` is checked, so a token cannot be
                            // swapped in late on a re-hello. Non-Hello
                            // frames before a successful handshake
                            // keep today's refusal (empty negotiated
                            // set below); `Cancel` stays ack-only.
                            if let Some(expected) = required_token {
                                if let Request::Hello {
                                    id: hello_id,
                                    auth_token,
                                    ..
                                } = &req
                                {
                                    if !kestrel_remote::token_matches(
                                        auth_token.as_deref(),
                                        expected,
                                    ) {
                                        eprintln!(
                                            "kestrel-remote: rejected session: \
                                             authentication failed (missing or incorrect daemon token)"
                                        );
                                        let resp = Response::Error {
                                            id: *hello_id,
                                            code: ErrorCode::Forbidden,
                                            message: "authentication required: \
                                                      missing or incorrect daemon token"
                                                .to_string(),
                                        };
                                        let mut out = stdout.lock().unwrap();
                                        let _ = out.write_all(&frame_response(&resp));
                                        let _ = out.flush();
                                        drop(out);
                                        broken = true;
                                        break;
                                    }
                                }
                            }
                            // Abort a PTY target first, then ack under
                            // Cancel's own id (via `handle` below).
                            if let Request::Cancel { target, .. } = &req {
                                manager.cancel(*target);
                                exec.kill(*target);
                                lsp_manager.cancel(*target);
                            }
                            // Protocol-major gate: a request whose
                            // minimum protocol exceeds the negotiated
                            // major (the v2 Fs mutations on a
                            // v1-negotiated session) is refused before
                            // anything sees it — the peer could not
                            // decode the variant, and this daemon must
                            // not serve operations outside the
                            // negotiated major.
                            // Hello/Cancel are exempt: Hello is what
                            // establishes the negotiated major (its own
                            // minimum of 1 would otherwise race the
                            // not-yet-negotiated 0), and Cancel must
                            // always be able to drain a session.
                            // Only once a major HAS been negotiated
                            // does it bind: pre-Hello requests keep
                            // their existing capability-gate refusal
                            // (Forbidden, naming the capability) below.
                            let minimum = req.minimum_protocol();
                            let handshake_or_cancel =
                                matches!(req, Request::Hello { .. } | Request::Cancel { .. });
                            if !handshake_or_cancel
                                && negotiated_protocol >= 1
                                && minimum > negotiated_protocol
                            {
                                let message = format!(
                                    "request requires protocol {minimum}; this session negotiated protocol {negotiated_protocol} (reconnect with a protocol {minimum} client or use the protocol {negotiated_protocol} operations)"
                                );
                                let resp = Response::Error {
                                    id: req.id(),
                                    code: ErrorCode::UnsupportedProtocol,
                                    message,
                                };
                                let mut out = stdout.lock().unwrap();
                                let failed = out.write_all(&frame_response(&resp)).is_err()
                                    || out.flush().is_err();
                                drop(out);
                                if failed {
                                    broken = true;
                                    break;
                                }
                                continue;
                            }
                            // Capability gate for EVERY family: a
                            // request whose capability the Hello
                            // handshake did not negotiate is refused
                            // before any manager sees it. `negotiated`
                            // is empty until Pong, so pre-Hello
                            // process/fs requests are refused too
                            // (Hello/Cancel require no capability).
                            if let Some(capability) = req.required_capability() {
                                if !capability.enabled_in(&negotiated) {
                                    let resp = Response::Error {
                                        id: req.id(),
                                        code: ErrorCode::Forbidden,
                                        message: format!(
                                            "{capability:?} capability was not negotiated in the Hello handshake"
                                        ),
                                    };
                                    let mut out = stdout.lock().unwrap();
                                    let failed = out.write_all(&frame_response(&resp)).is_err()
                                        || out.flush().is_err();
                                    drop(out);
                                    if failed {
                                        broken = true;
                                        break;
                                    }
                                    continue;
                                }
                            }
                            if manager.handle(&req) || exec.handle(&req) {
                                continue;
                            }
                            // LspSpawn cwd confinement is the
                            // manager's own job (roots are a
                            // constructor argument, like Exec/PTY):
                            // it resolves the cwd and spawns in the
                            // resolved path, so no gate is needed here.
                            if lsp_manager.handle(&req) {
                                continue;
                            }
                            // DaemonFs owns Fs/Search (its Cancel
                            // handling cancels, then falls through so
                            // the Ack below still goes out). The
                            // capability gate above already refused
                            // unnegotiated Fs/Search.
                            if fs.handle(&req, &pty_tx) {
                                continue;
                            }
                            let replies = handle_with_roots(&req, roots.as_deref());
                            for resp in &replies {
                                if let Response::Pong {
                                    protocol,
                                    capabilities,
                                    ..
                                } = resp
                                {
                                    negotiated = *capabilities;
                                    negotiated_protocol = *protocol;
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
