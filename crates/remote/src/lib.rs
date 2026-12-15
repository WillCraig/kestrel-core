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

/// Environment variable carrying the shared-secret daemon token for
/// `--require-token` (window 2A interim auth floor). The secret
/// comes from the environment, never argv: argv is world-visible
/// in `ps`.
pub const REMOTE_TOKEN_ENV: &str = "KESTREL_REMOTE_TOKEN";

/// Shortest token `--require-token` accepts at startup; shorter
/// values are a configuration error (exit 2).
pub const MIN_TOKEN_LEN: usize = 16;

/// Token length below which startup warns (but still serves).
pub const RECOMMENDED_TOKEN_LEN: usize = 32;

/// Reads the daemon token from [`REMOTE_TOKEN_ENV`] (`None` when the
/// variable is unset or not valid UTF-8).
pub fn token_from_env() -> Option<String> {
    std::env::var(REMOTE_TOKEN_ENV).ok()
}

/// Resolves the effective required token for a `--require-token`
/// startup: `Ok(None)` when the flag is off (the env var is then
/// ignored entirely), `Ok(Some(token))` when required and valid,
/// and `Err(reason)` — never echoing the token — when required but
/// the env value is missing, empty, or shorter than
/// [`MIN_TOKEN_LEN`]. The binary reports `Err` on stderr and exits
/// 2 before serving anything.
pub fn check_required_token(
    require_token: bool,
    env_token: Option<String>,
) -> Result<Option<String>, String> {
    if !require_token {
        return Ok(None);
    }
    match env_token {
        None => Err(format!(
            "--require-token given but {REMOTE_TOKEN_ENV} is not set \
             (set it to the shared-secret daemon token first)"
        )),
        Some(token) if token.is_empty() => Err(format!(
            "--require-token given but {REMOTE_TOKEN_ENV} is empty \
             (set it to the shared-secret daemon token)"
        )),
        Some(token) if token.len() < MIN_TOKEN_LEN => Err(format!(
            "--require-token given but {REMOTE_TOKEN_ENV} is {} characters; \
             at least {MIN_TOKEN_LEN} are required",
            token.len()
        )),
        Some(token) => Ok(Some(token)),
    }
}

/// Constant-time token comparison: true iff `provided` is `Some`
/// and byte-identical to `expected`. The loop always runs over the
/// longer input and folds the length difference into the
/// accumulator, so neither a matching prefix nor the length leaks
/// through an early exit. (Length itself is not secret here —
/// startup enforces a floor — but the loop does not depend on it.)
pub fn token_matches(provided: Option<&str>, expected: &str) -> bool {
    let Some(provided) = provided else {
        return false;
    };
    let a = provided.as_bytes();
    let b = expected.as_bytes();
    let mut diff = a.len() ^ b.len();
    for i in 0..a.len().max(b.len()) {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= usize::from(x ^ y);
    }
    diff == 0
}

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
            Ok(negotiated) => {
                let mut caps = negotiate_capabilities(capabilities, &Capabilities::all());
                // The v2 mutations are not part of a protocol-1
                // session: never advertise `FsMutate` there, even if
                // both peers' builds support it. The Pong must only
                // promise what the negotiated major can carry (the
                // binary also refuses the frames themselves).
                if negotiated < 2 {
                    caps.fs_mutate = false;
                }
                vec![Response::Pong {
                    id: *id,
                    protocol: negotiated,
                    version: VERSION.to_string(),
                    capabilities: caps,
                }]
            }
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
        | Request::FsCopy { id, .. }
        | Request::FsRename { id, .. }
        | Request::FsCreateDir { id, .. }
        | Request::FsRemove { id, .. }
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
/// `Exec`/`PtyOpen`/`LspSpawn` cwds are gated by their managers
/// (which spawn in the resolved path); `Fs`/`Search` by `DaemonFs`
/// itself. This helper backs the `handle_with_roots` fallback.
#[must_use]
pub fn forbidden_response(req: &Request, roots: &RootSet) -> Option<Response> {
    gated_path_forbidden(req, roots).map(|forbidden| Response::Error {
        id: req.id(),
        code: ErrorCode::Forbidden,
        message: forbidden.to_string(),
    })
}

/// The root-containment check for one request: `Some(forbidden)` when
/// the request names a path (or cwd) that resolves outside `roots`. The
/// two-path v2 mutations (`FsCopy`/`FsRename`) check both ends.
/// Requests without a path, and a missing cwd (the first root), are
/// never forbidden here.
fn gated_path_forbidden(req: &Request, roots: &RootSet) -> Option<ForbiddenPath> {
    // Every path the request would touch: the two-path v2 mutations
    // (`FsCopy`/`FsRename`) gate BOTH ends, so neither side of a copy
    // or rename can escape the roots.
    let mut paths: Vec<&str> = Vec::new();
    match req {
        Request::FsRead { path, .. }
        | Request::FsWrite { path, .. }
        | Request::FsList { path, .. }
        | Request::FsStat { path, .. }
        | Request::FsWatch { path, .. }
        | Request::FsCreateDir { path, .. }
        | Request::FsRemove { path, .. } => paths.push(path.as_str()),
        Request::FsCopy { path, to, .. } | Request::FsRename { path, to, .. } => {
            paths.push(path.as_str());
            paths.push(to.as_str());
        }
        Request::Search { root, .. } => paths.push(root.as_str()),
        Request::Exec { cwd, .. }
        | Request::PtyOpen { cwd, .. }
        | Request::LspSpawn { cwd, .. } => {
            if let Some(cwd) = cwd.as_deref() {
                paths.push(cwd);
            }
        }
        _ => {}
    }
    paths.into_iter().find_map(|path| roots.resolve(path).err())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_matches_requires_exact_bytes() {
        let expected = "correct-horse-battery-staple";
        assert!(token_matches(Some(expected), expected));
        assert!(!token_matches(None, expected));
        assert!(!token_matches(Some(""), expected));
        // Same length, last byte differs.
        assert!(!token_matches(
            Some("correct-horse-battery-staplf"),
            expected
        ));
        // Shared prefix, then divergence / truncation / extension.
        assert!(!token_matches(Some("correct-horse"), expected));
        assert!(!token_matches(
            Some("correct-horse-battery-staple!"),
            expected
        ));
        assert!(!token_matches(
            Some("correct-horse-battery-staple\0"),
            expected
        ));
        assert!(!token_matches(
            Some(expected),
            "correct-horse-battery-staplf"
        ));
    }

    #[test]
    fn check_required_token_validates_env_value() {
        // Flag off: the env value is ignored entirely.
        assert_eq!(check_required_token(false, None), Ok(None));
        assert_eq!(
            check_required_token(false, Some("short".to_string())),
            Ok(None)
        );
        // Flag on: missing/empty/short are errors naming the variable
        // but never echoing the (too-short) secret back.
        for (value, needle) in [
            (None, "is not set"),
            (Some(String::new()), "is empty"),
            (Some("too-short".to_string()), "at least 16"),
        ] {
            let err = check_required_token(true, value.clone())
                .expect_err("token-required startup must refuse this env value");
            assert!(err.contains(REMOTE_TOKEN_ENV), "{err}");
            assert!(err.contains(needle), "{err}");
            if let Some(secret) = &value {
                if !secret.is_empty() {
                    assert!(
                        !err.contains(secret.as_str()),
                        "error echoes the secret: {err}"
                    );
                }
            }
        }
        // Exactly the floor is accepted; so is a long generated token.
        let floor = "a".repeat(MIN_TOKEN_LEN);
        assert_eq!(
            check_required_token(true, Some(floor.clone())),
            Ok(Some(floor))
        );
        let long = "b".repeat(RECOMMENDED_TOKEN_LEN);
        assert_eq!(
            check_required_token(true, Some(long.clone())),
            Ok(Some(long))
        );
    }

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
            auth_token: None,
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
            auth_token: None,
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

    #[test]
    fn v2_mutations_gate_both_paths_and_fall_back_to_not_implemented() {
        // The stateless fallback does not implement the protocol-v2
        // mutations (DaemonFs does), but the roots gate must still
        // refuse either end outside the roots before that answer.
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!(
            "kestrel-remote-lib-v2-{unique}-{}",
            std::process::id()
        ));
        let root = base.join("proj");
        std::fs::create_dir_all(&root).unwrap();
        let roots = RootSet::new([root.clone()]).unwrap();
        let inside = |rel: &str| root.join(rel).to_string_lossy().into_owned();

        // Both ends inside: the scaffold's NotImplemented stands.
        let copy_inside = Request::FsCopy {
            id: 20,
            path: inside("src/Day14.java"),
            to: inside("src/Day15.java"),
            overwrite: false,
        };
        assert!(matches!(
            &handle_with_roots(&copy_inside, Some(&roots))[..],
            [Response::Error {
                id: 20,
                code: ErrorCode::NotImplemented,
                ..
            }]
        ));

        // Either end outside: Forbidden (destination, then source).
        for req in [
            Request::FsCopy {
                id: 21,
                path: inside("src/Day14.java"),
                to: "/etc/Day15.java".into(),
                overwrite: false,
            },
            Request::FsRename {
                id: 22,
                path: "/etc/passwd".into(),
                to: inside("src/x.txt"),
                overwrite: false,
            },
            Request::FsRename {
                id: 23,
                path: inside("src/x.txt"),
                to: "../escape.txt".into(),
                overwrite: false,
            },
            Request::FsCreateDir {
                id: 24,
                path: "/tmp/kestrel-escape-dir".into(),
                all: true,
            },
            Request::FsRemove {
                id: 25,
                path: "/etc/passwd".into(),
            },
        ] {
            let id = req.id();
            assert!(
                matches!(
                    &handle_with_roots(&req, Some(&roots))[..],
                    [Response::Error {
                        id: got,
                        code: ErrorCode::Forbidden,
                        ..
                    }] if *got == id
                ),
                "{req:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn hello_v1_client_negotiates_protocol_1_without_fs_mutate() {
        // Version negotiation compat (issue #515): a protocol-v1
        // client's Hello (its speaks-1 major, capabilities without
        // `fs_mutate`) is accepted and negotiated at major 1, with the
        // v2 capability off — the session then carries only v1 frames.
        // Even a client advertising every capability (including the
        // v2-only fs_mutate) is negotiated down to a v1-usable set.
        let req = Request::Hello {
            id: 30,
            protocol: 1,
            version: "v1-client".into(),
            capabilities: Capabilities::all(),
            auth_token: None,
        };
        let out = handle(&req);
        assert_eq!(out.len(), 1);
        match &out[0] {
            Response::Pong {
                id,
                protocol,
                capabilities,
                ..
            } => {
                assert_eq!(*id, 30);
                assert_eq!(*protocol, 1);
                assert!(capabilities.exec && capabilities.fs_read);
                assert!(!capabilities.fs_mutate);
            }
            other => panic!("expected Pong, got {other:?}"),
        }
        // And a major-2 Hello negotiates 2 with FsMutate available.
        let req2 = Request::Hello {
            id: 31,
            protocol: 2,
            version: "v2-client".into(),
            capabilities: Capabilities::all(),
            auth_token: None,
        };
        match &handle(&req2)[0] {
            Response::Pong {
                protocol,
                capabilities,
                ..
            } => {
                assert_eq!(*protocol, 2);
                assert!(capabilities.fs_mutate);
            }
            other => panic!("expected Pong, got {other:?}"),
        }
    }
}
