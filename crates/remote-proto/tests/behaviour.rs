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
    assert_eq!(negotiate_protocol(1), Ok(1));
    for bad in [0u32, 2, 99] {
        assert_eq!(
            negotiate_protocol(bad),
            Err(NegotiationError::UnsupportedProtocol {
                client_protocol: bad,
                min_supported: 1,
                max_supported: 1,
            })
        );
    }
    assert_eq!(
        NegotiationError::UnsupportedProtocol {
            client_protocol: 2,
            min_supported: 1,
            max_supported: 1,
        }
        .error_code(),
        ErrorCode::UnsupportedProtocol
    );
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
