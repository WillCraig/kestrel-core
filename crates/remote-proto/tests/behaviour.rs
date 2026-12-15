//! Behaviour tests: streaming/termination, cancellation and negotiation
//! contracts from the protocol docs, exercised over full message sequences.

use kestrel_remote_proto::{
    decode, encode, negotiate_capabilities, negotiate_protocol, Capabilities, Capability,
    ErrorCode, NegotiationError, Request, Response, SearchHit, Stream,
};

fn assert_stream_terminates_once(msgs: &[Response], id: u64) {
    assert!(!msgs.is_empty());
    for (i, m) in msgs.iter().enumerate() {
        assert_eq!(m.id(), id, "message {i} must carry the operation id");
        if i + 1 < msgs.len() {
            assert!(!m.is_terminal(), "message {i} terminated the stream early");
        } else {
            assert!(m.is_terminal(), "stream must end with a terminal message");
        }
    }
}

#[test]
fn exec_stream_ends_with_exit() {
    let stream = vec![
        Response::Output {
            id: 7,
            stream: Stream::Stdout,
            data: "Compiling app\n".into(),
        },
        Response::Output {
            id: 7,
            stream: Stream::Stderr,
            data: "warning: unused\n".into(),
        },
        Response::Exit { id: 7, code: 0 },
    ];
    assert_stream_terminates_once(&stream, 7);
}

#[test]
fn search_stream_ends_with_error() {
    let stream = vec![
        Response::SearchResult {
            id: 41,
            hit: SearchHit {
                path: "/w/a.rs".into(),
                line: 1,
                column: None,
                text: "fn main() {}".into(),
            },
        },
        Response::Error {
            id: 41,
            code: ErrorCode::Io,
            message: "permission denied".into(),
        },
    ];
    assert_stream_terminates_once(&stream, 41);
}

#[test]
fn pty_lifecycle_open_output_close_exit() {
    let stream = vec![
        Response::PtyOpened { id: 11 },
        Response::PtyOutput {
            id: 11,
            data: "hello\r\n".into(),
        },
        Response::Exit { id: 11, code: 0 },
    ];
    assert_stream_terminates_once(&stream, 11);
    // Session follow-ups reuse the session id.
    assert_eq!(
        Request::PtyInput {
            id: 11,
            data: "x".into()
        }
        .id(),
        11
    );
    assert_eq!(Request::PtyClose { id: 11 }.id(), 11);
}

#[test]
fn cancel_acknowledges_own_id_and_target_ends_cancelled() {
    let cancel = Request::Cancel { id: 9, target: 7 };
    assert_eq!(cancel.id(), 9, "Ack correlates to Cancel's own id");
    let replies = [
        Response::Ack { id: 9 },
        Response::Error {
            id: 7,
            code: ErrorCode::Cancelled,
            message: "cancelled by client".into(),
        },
    ];
    assert_eq!(replies[0].id(), cancel.id());
    assert!(replies.iter().all(Response::is_terminal));
}

#[test]
fn negotiation_accepts_current_major_only() {
    // Protocol v2 (issue #515): majors 1 and 2 are both accepted and
    // used as-is — a v1 client keeps working against a v2 daemon,
    // negotiated at major 1 — while anything outside the supported
    // range fails loudly (no silent downgrade or upgrade).
    assert_eq!(negotiate_protocol(1), Ok(1));
    assert_eq!(negotiate_protocol(2), Ok(2));
    assert_eq!(kestrel_remote_proto::PROTOCOL_VERSION, 2);
    for bad in [0u32, 3, 99] {
        assert_eq!(
            negotiate_protocol(bad),
            Err(NegotiationError::UnsupportedProtocol {
                client_protocol: bad,
                min_supported: 1,
                max_supported: 2,
            })
        );
    }
    assert_eq!(
        NegotiationError::UnsupportedProtocol {
            client_protocol: 3,
            min_supported: 1,
            max_supported: 2,
        }
        .error_code(),
        ErrorCode::UnsupportedProtocol
    );
}

#[test]
fn v1_capabilities_json_without_fs_mutate_decodes_as_false() {
    // A protocol-v1 peer's Hello/Pong capabilities carry no `fs_mutate`
    // field; the v2 field must read as false rather than failing the
    // decode (additive-within-the-wire evolution), and a v2 peer's
    // `Capabilities::all()` gains the field without breaking v1 JSON.
    let v1: Capabilities = serde_json::from_str(
        r#"{"exec":true,"pty":false,"lsp":false,"fs_read":true,"fs_write":false,"fs_watch":false,"search":true}"#,
    )
    .unwrap();
    assert!(v1.exec && v1.fs_read && v1.search);
    assert!(!v1.fs_mutate && !Capability::FsMutate.enabled_in(&v1));
    let v2 = Capabilities::all();
    assert!(Capability::FsMutate.enabled_in(&v2));
    let wire = serde_json::to_string(&v2).unwrap();
    assert!(wire.contains("\"fs_mutate\":true"), "{wire}");
    let back: Capabilities = serde_json::from_str(&wire).unwrap();
    assert_eq!(back, v2);
}

#[test]
fn v2_fs_mutations_are_gated_by_protocol_and_capability() {
    // Every v2 mutation requires protocol >= 2 and FsMutate; the v1
    // message set stays at minimum protocol 1 with its old gates.
    let v2_cases: Vec<Request> = vec![
        Request::FsCopy {
            id: 51,
            path: "/w/Day14.java".into(),
            to: "/w/Day15.java".into(),
            overwrite: false,
        },
        Request::FsRename {
            id: 52,
            path: "/w/a".into(),
            to: "/w/b".into(),
            overwrite: true,
        },
        Request::FsCreateDir {
            id: 53,
            path: "/w/inputs".into(),
            all: true,
        },
        Request::FsRemove {
            id: 54,
            path: "/w/a".into(),
        },
    ];
    for req in &v2_cases {
        assert_eq!(req.minimum_protocol(), 2, "{req:?}");
        assert_eq!(
            req.required_capability(),
            Some(Capability::FsMutate),
            "{req:?}"
        );
        // Wire round-trip: the tags a v1 decoder would reject are
        // exactly these (snake_case of the variant names).
        let json = serde_json::to_value(req).unwrap();
        let want_tag = match req {
            Request::FsCopy { .. } => "fs_copy",
            Request::FsRename { .. } => "fs_rename",
            Request::FsCreateDir { .. } => "fs_create_dir",
            Request::FsRemove { .. } => "fs_remove",
            other => panic!("expected a v2 mutation, got {other:?}"),
        };
        assert_eq!(json["type"], want_tag, "{req:?}");
        let frame = encode(req);
        let (back, _): (Request, usize) = decode(&frame).unwrap().unwrap();
        assert_eq!(&back, req);
    }
    // Untouched v1 requests still report protocol 1.
    assert_eq!(
        Request::FsWrite {
            id: 55,
            path: "/w/a".into(),
            data: "x".into(),
            atomic: false,
        }
        .minimum_protocol(),
        1
    );
    assert_eq!(
        Request::Hello {
            id: 56,
            protocol: 1,
            version: "v1-client".into(),
            capabilities: Default::default(),
            auth_token: None,
        }
        .minimum_protocol(),
        1
    );
    // The v2-only error codes have stable wire spellings.
    assert_eq!(ErrorCode::AlreadyExists.as_str(), "already_exists");
    assert_eq!(ErrorCode::PermissionDenied.as_str(), "permission_denied");
}

#[test]
fn capability_intersection_gates_features() {
    let client = Capabilities {
        exec: true,
        search: true,
        ..Default::default()
    };
    let server = Capabilities {
        exec: true,
        pty: true,
        ..Default::default()
    };
    let negotiated = negotiate_capabilities(&client, &server);
    assert!(Capability::Exec.enabled_in(&negotiated));
    assert!(!Capability::Search.enabled_in(&negotiated));
    assert!(!Capability::Pty.enabled_in(&negotiated));

    // Every request names the capability a daemon must have negotiated.
    let cases: Vec<(Request, Option<Capability>)> = vec![
        (
            Request::Hello {
                id: 1,
                protocol: 1,
                version: "x".into(),
                capabilities: negotiated,
                auth_token: None,
            },
            None,
        ),
        (Request::Cancel { id: 2, target: 1 }, None),
        (
            Request::Exec {
                id: 3,
                program: "ls".into(),
                args: vec![],
                cwd: None,
                env: vec![],
                stdin: None,
                timeout_ms: None,
            },
            Some(Capability::Exec),
        ),
        (
            Request::FsWrite {
                id: 4,
                path: "/w/a".into(),
                data: String::new(),
                atomic: false,
            },
            Some(Capability::FsWrite),
        ),
        (
            Request::Search {
                id: 5,
                root: "/w".into(),
                pattern: "x".into(),
                regex: false,
                case_sensitive: false,
                glob: None,
                max_results: None,
            },
            Some(Capability::Search),
        ),
        (
            Request::FsCopy {
                id: 6,
                path: "/w/Day14.java".into(),
                to: "/w/Day15.java".into(),
                overwrite: false,
            },
            Some(Capability::FsMutate),
        ),
    ];
    for (req, want) in cases {
        assert_eq!(req.required_capability(), want, "{req:?}");
    }
}

#[test]
fn full_session_over_framed_bytes() {
    // Hello -> Pong, Exec -> Output* -> Exit, as a daemon would emit them.
    let hello = Request::Hello {
        id: 1,
        protocol: 1,
        version: "0.1.0".into(),
        capabilities: Capabilities::all(),
        auth_token: None,
    };
    let mut wire = encode(&hello);
    let pong = Response::Pong {
        id: 1,
        protocol: negotiate_protocol(hello_protocol(&wire)).unwrap(),
        version: "0.1.0".into(),
        capabilities: negotiate_capabilities(&caps_of(&wire), &Capabilities::all()),
    };
    wire.extend_from_slice(&encode(&pong));
    wire.extend_from_slice(&encode(&Response::Output {
        id: 7,
        stream: Stream::Stdout,
        data: "ok\n".into(),
    }));
    wire.extend_from_slice(&encode(&Response::Exit { id: 7, code: 0 }));

    let mut rest: &[u8] = &wire;
    let (first, used) = decode::<Request>(rest).unwrap().unwrap();
    assert_eq!(first, hello);
    rest = &rest[used..];
    let mut seen = Vec::new();
    while !rest.is_empty() {
        let (msg, used) = decode::<Response>(rest).unwrap().unwrap();
        seen.push(msg);
        rest = &rest[used..];
    }
    assert_eq!(seen[0], pong);
    assert_stream_terminates_once(&seen[1..], 7);
}

fn hello_protocol(wire: &[u8]) -> u32 {
    match decode::<Request>(wire).unwrap().unwrap().0 {
        Request::Hello { protocol, .. } => protocol,
        _ => unreachable!(),
    }
}

fn caps_of(wire: &[u8]) -> Capabilities {
    match decode::<Request>(wire).unwrap().unwrap().0 {
        Request::Hello { capabilities, .. } => capabilities,
        _ => unreachable!(),
    }
}
