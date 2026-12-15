//! kestrel-remote: the daemon that runs on a Mac or Linux host and executes
//! builds, runs code, hosts language servers and streams terminal output.
//!
//! This crate also contains the client side of that connection (`client`):
//! an `russh`-based SSH transport used by the iPad app (and tests) to reach
//! the daemon. The daemon binary itself is in `main.rs`.

pub mod client;
pub mod exec;
pub mod fs;
pub mod lsp;
pub mod pty;

pub use exec::ExecManager;
pub use fs::{in_process_link, DaemonFs, LinkError, PipeLink, RemoteFs, RemoteLink};
pub use lsp::{LspConfig, LspError, LspManager};
pub use pty::{OutputBatcher, PtyConfig, PtyError, PtyManager};

use kestrel_remote_proto::{
    negotiate_capabilities, negotiate_protocol, Capabilities, ErrorCode, Request, Response,
};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Handles one request. Scaffold: the `Hello` handshake is implemented
/// (protocol negotiation + capability intersection); every other operation
/// answers `NotImplemented` until its daemon issue lands. `Cancel` is
/// acked (no in-flight table exists yet to abort from). PTY, `Exec`,
/// LSP and `Fs*`/`Search` requests are the exception: the binary
/// intercepts them for [`pty::PtyManager`], [`exec::ExecManager`],
/// [`lsp::LspManager`] and [`fs::DaemonFs`] (issue #49, stateful
/// streaming) before this stateless fallback, so they never reach the
/// `NotImplemented` arm below in the running daemon.
pub fn handle(req: &Request) -> Vec<Response> {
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
}
