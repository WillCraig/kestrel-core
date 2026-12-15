//! kestrel-remote: the daemon that runs on a Mac or Linux host and executes
//! builds, runs code, hosts language servers and streams terminal output.
//!
//! This crate also contains the client side of that connection (`client`):
//! an `russh`-based SSH transport used by the iPad app (and tests) to reach
//! the daemon. The daemon binary itself is in `main.rs`.

pub mod cli;
pub mod client;
pub mod exec;
pub mod fs;
pub mod lsp;
pub mod pty;
pub mod roots;

pub use exec::ExecManager;
pub use fs::{in_process_link, DaemonFs, LinkError, PipeLink, RemoteFs, RemoteLink};
pub use lsp::{LspConfig, LspError, LspManager};
pub use pty::{OutputBatcher, PtyConfig, PtyError, PtyManager};
pub use roots::{ForbiddenPath, RootError, RootSet};

use kestrel_remote_proto::{
    negotiate_capabilities, negotiate_protocol, Capabilities, ErrorCode, Request, Response,
};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Handles one request without root restriction. Equivalent to
/// `handle_with_roots(req, None)`; see it for the full contract.
pub fn handle(req: &Request) -> Vec<Response> {
    handle_with_roots(req, None)
}

/// Handles one request, optionally restricted to daemon `roots`.
///
/// Scaffold: the `Hello` handshake is implemented (protocol negotiation
/// and capability intersection); every other operation answers
/// `NotImplemented` until its daemon issue lands. `Cancel` is acked
/// (no in-flight table exists yet to abort from). PTY, `Exec`, LSP and
/// `Fs*`/`Search` requests are the exception: the binary intercepts
/// them for [`pty::PtyManager`], [`exec::ExecManager`],
/// [`lsp::LspManager`] and [`fs::DaemonFs`] (issues #76/#48/#42/#49,
/// stateful streaming) before this stateless fallback, so they never
/// reach the `NotImplemented` arm below in the running daemon.
///
/// Root restriction (issue #102): when `roots` is `Some`, the path a
/// request would touch — `FsRead`/`FsWrite`/`FsList`/`FsStat`/`FsWatch`
/// `path`, `Search` `root`, and the `cwd` of `Exec`/`PtyOpen`/
/// `LspSpawn` — is resolved by [`RootSet::resolve`] first (a missing
/// cwd is the first root and always passes). A path outside every root
/// answers terminal [`ErrorCode::Forbidden`] immediately; an inside
/// path falls through to the arms below. In the running daemon the
/// managers/`DaemonFs` enforce the same roots on their own paths (and
/// `DaemonFs` confines `Fs`/`Search` to its roots even with no
/// `--root`, defaulting to the working directory), so this gate is
/// the contract for direct callers of this fallback.
pub fn handle_with_roots(req: &Request, roots: Option<&RootSet>) -> Vec<Response> {
    if let Some(roots) = roots {
        if let Some(resp) = forbidden_response(req, roots) {
            return vec![resp];
        }
    }
    match req {
        Request::Hello {
            id,
            protocol,
            capabilities,
            ..
        } => match negotiate_protocol(*protocol) {
            Ok(negotiated) => vec![Response::Pong {
                id: *id,
                protocol: negotiated,
                version: VERSION.to_string(),
                capabilities: negotiate_capabilities(capabilities, &Capabilities::all()),
            }],
            Err(e) => vec![Response::Error {
                id: *id,
                code: e.error_code(),
                message: e.to_string(),
            }],
        },
        Request::Cancel { id, .. } => vec![Response::Ack { id: *id }],
        Request::Exec { id, .. }
        | Request::PtyOpen { id, .. }
        | Request::PtyInput { id, .. }
        | Request::PtyResize { id, .. }
        | Request::PtyClose { id }
        | Request::LspSpawn { id, .. }
        | Request::LspData { id, .. }
        | Request::LspClose { id }
        | Request::FsRead { id, .. }
        | Request::FsWrite { id, .. }
        | Request::FsList { id, .. }
        | Request::FsStat { id, .. }
        | Request::FsWatch { id, .. }
        | Request::Search { id, .. } => vec![Response::Error {
            id: *id,
            code: ErrorCode::NotImplemented,
            message: "not implemented yet".to_string(),
        }],
    }
}

/// The terminal [`ErrorCode::Forbidden`] response for `req` when the
/// path it would touch resolves outside `roots` (see
/// [`handle_with_roots`]), or `None` when the request may proceed.
/// The daemon binary uses this to gate `LspSpawn` cwds, which no
/// manager constructor takes roots for; `Exec`/`PtyOpen` cwds are
/// gated by their managers and `Fs`/`Search` by `DaemonFs` itself.
#[must_use]
pub fn forbidden_response(req: &Request, roots: &RootSet) -> Option<Response> {
    gated_path_forbidden(req, roots).map(|forbidden| Response::Error {
        id: req.id(),
        code: ErrorCode::Forbidden,
        message: forbidden.to_string(),
    })
}

/// The root-containment check for one request: `Some(forbidden)` when
/// the request names a path (or cwd) that resolves outside `roots`.
/// Requests without a path, and a missing cwd (the first root), are
/// never forbidden here.
fn gated_path_forbidden(req: &Request, roots: &RootSet) -> Option<ForbiddenPath> {
    let path: Option<&str> = match req {
        Request::FsRead { path, .. }
        | Request::FsWrite { path, .. }
        | Request::FsList { path, .. }
        | Request::FsStat { path, .. }
        | Request::FsWatch { path, .. } => Some(path.as_str()),
        Request::Search { root, .. } => Some(root.as_str()),
        Request::Exec { cwd, .. }
        | Request::PtyOpen { cwd, .. }
        | Request::LspSpawn { cwd, .. } => cwd.as_deref(),
        _ => None,
    };
    path.and_then(|path| roots.resolve(path).err())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hello_returns_pong_with_negotiated_capabilities() {
        let req = Request::Hello {
            id: 3,
            protocol: 1,
            version: "client-0.1".into(),
            capabilities: Capabilities {
                exec: true,
                ..Default::default()
            },
        };
        assert_eq!(
            handle(&req),
            vec![Response::Pong {
                id: 3,
                protocol: 1,
                version: VERSION.to_string(),
                capabilities: Capabilities {
                    exec: true,
                    ..Default::default()
                },
            }]
        );
    }

    #[test]
    fn hello_with_unsupported_protocol_is_rejected() {
        let req = Request::Hello {
            id: 4,
            protocol: 99,
            version: "client-9".into(),
            capabilities: Capabilities::all(),
        };
        let out = handle(&req);
        assert_eq!(out.len(), 1);
        assert!(matches!(
            &out[0],
            Response::Error {
                id: 4,
                code: ErrorCode::UnsupportedProtocol,
                ..
            }
        ));
    }

    #[test]
    fn unimplemented_operations_answer_not_implemented() {
        let req = Request::Exec {
            id: 7,
            program: "cargo".into(),
            args: vec!["build".into()],
            cwd: None,
            env: vec![],
            stdin: None,
            timeout_ms: None,
        };
        assert!(matches!(
            &handle(&req)[..],
            [Response::Error {
                code: ErrorCode::NotImplemented,
                id: 7,
                ..
            }]
        ));
        assert_eq!(
            handle(&Request::Cancel { id: 8, target: 7 }),
            vec![Response::Ack { id: 8 }]
        );
    }

    #[test]
    fn roots_gate_fs_and_search_paths_before_not_implemented() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!(
            "kestrel-remote-lib-roots-{}-{unique}",
            std::process::id()
        ));
        let root = base.join("proj");
        std::fs::create_dir_all(&root).unwrap();
        let roots = RootSet::new([root]).unwrap();

        // Outside: Forbidden, even though Fs is not implemented yet.
        let outside = Request::FsRead {
            id: 10,
            path: "/etc/passwd".to_string(),
            offset: None,
            max_bytes: None,
        };
        assert!(matches!(
            &handle_with_roots(&outside, Some(&roots))[..],
            [Response::Error {
                id: 10,
                code: ErrorCode::Forbidden,
                ..
            }]
        ));
        // Relative escape from the first root is likewise refused.
        let escape = Request::FsWrite {
            id: 11,
            path: "../evil.txt".to_string(),
            data: "x".to_string(),
            atomic: false,
        };
        assert!(matches!(
            &handle_with_roots(&escape, Some(&roots))[..],
            [Response::Error {
                id: 11,
                code: ErrorCode::Forbidden,
                ..
            }]
        ));
        let search_outside = Request::Search {
            id: 12,
            root: "/etc".to_string(),
            pattern: "x".to_string(),
            regex: false,
            case_sensitive: false,
            glob: None,
            max_results: None,
        };
        assert!(matches!(
            &handle_with_roots(&search_outside, Some(&roots))[..],
            [Response::Error {
                id: 12,
                code: ErrorCode::Forbidden,
                ..
            }]
        ));
        // Inside (absolute, and relative to the first root): the gate
        // passes and the scaffold's NotImplemented stands until #49.
        let inside_abs = Request::FsRead {
            id: 13,
            path: roots
                .first_root()
                .join("a.rs")
                .to_str()
                .unwrap()
                .to_string(),
            offset: None,
            max_bytes: None,
        };
        assert!(matches!(
            &handle_with_roots(&inside_abs, Some(&roots))[..],
            [Response::Error {
                id: 13,
                code: ErrorCode::NotImplemented,
                ..
            }]
        ));
        let inside_rel = Request::FsStat {
            id: 14,
            path: "src/main.rs".to_string(),
        };
        assert!(matches!(
            &handle_with_roots(&inside_rel, Some(&roots))[..],
            [Response::Error {
                id: 14,
                code: ErrorCode::NotImplemented,
                ..
            }]
        ));
        // Without roots, everything keeps the legacy behaviour.
        assert!(matches!(
            &handle(&outside)[..],
            [Response::Error {
                id: 10,
                code: ErrorCode::NotImplemented,
                ..
            }]
        ));
        let _ = std::fs::remove_dir_all(&base);
    }
}
