//! Property tests: encode/decode round-trips for the whole v1 message set,
//! truncation safety, garbage-input safety, and negotiation invariants.

use kestrel_remote_proto::{
    decode, encode, negotiate_capabilities, Capabilities, Capability, EnvEntry, ErrorCode, FsEntry,
    FsKind, FsStat, Request, Response, SearchHit, Stream, WatchEvent,
};
use proptest::prelude::*;

fn text() -> impl Strategy<Value = String> {
    "[a-zA-Z0-9_./ -]{0,24}"
}
fn opt_text() -> impl Strategy<Value = Option<String>> {
    proptest::option::of(text())
}
fn envs() -> impl Strategy<Value = Vec<EnvEntry>> {
    proptest::collection::vec(
        (text(), text()).prop_map(|(key, value)| EnvEntry { key, value }),
        0..3,
    )
}
fn caps() -> impl Strategy<Value = Capabilities> {
    (
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
    )
        .prop_map(
            |(exec, pty, lsp, fs_read, fs_write, fs_watch, search, fs_mutate)| Capabilities {
                exec,
                pty,
                lsp,
                fs_read,
                fs_write,
                fs_watch,
                search,
                fs_mutate,
            },
        )
}
fn fs_kind() -> impl Strategy<Value = FsKind> {
    prop_oneof![
        Just(FsKind::File),
        Just(FsKind::Directory),
        Just(FsKind::Symlink),
        Just(FsKind::Other)
    ]
}
fn fs_entry() -> impl Strategy<Value = FsEntry> {
    (
        text(),
        text(),
        fs_kind(),
        proptest::option::of(any::<u64>()),
        proptest::option::of(any::<i64>()),
    )
        .prop_map(|(name, path, kind, size, modified_unix_secs)| FsEntry {
            name,
            path,
            kind,
            size,
            modified_unix_secs,
        })
}
fn fs_stat() -> impl Strategy<Value = FsStat> {
    (
        text(),
        fs_kind(),
        proptest::option::of(any::<u64>()),
        proptest::option::of(any::<i64>()),
        any::<bool>(),
    )
        .prop_map(|(path, kind, size, modified_unix_secs, readonly)| FsStat {
            path,
            kind,
            size,
            modified_unix_secs,
            readonly,
        })
}
fn watch_event() -> impl Strategy<Value = WatchEvent> {
    prop_oneof![
        text().prop_map(|path| WatchEvent::Created { path }),
        text().prop_map(|path| WatchEvent::Modified { path }),
        text().prop_map(|path| WatchEvent::Removed { path }),
        (text(), text()).prop_map(|(from, to)| WatchEvent::Renamed { from, to }),
    ]
}
fn search_hit() -> impl Strategy<Value = SearchHit> {
    (
        text(),
        0..100_000u64,
        proptest::option::of(0..200u64),
        text(),
    )
        .prop_map(|(path, line, column, text)| SearchHit {
            path,
            line,
            column,
            text,
        })
}
fn error_code() -> impl Strategy<Value = ErrorCode> {
    prop_oneof![
        Just(ErrorCode::UnsupportedProtocol),
        Just(ErrorCode::Forbidden),
        Just(ErrorCode::NotFound),
        Just(ErrorCode::InvalidInput),
        Just(ErrorCode::Cancelled),
        Just(ErrorCode::Timeout),
        Just(ErrorCode::Io),
        Just(ErrorCode::Internal),
        Just(ErrorCode::NotImplemented),
        Just(ErrorCode::AlreadyExists),
        Just(ErrorCode::PermissionDenied),
    ]
}

fn arb_request() -> impl Strategy<Value = Request> {
    prop_oneof![
        (any::<u64>(), text(), caps(), opt_text()).prop_map(
            |(id, version, capabilities, auth_token)| Request::Hello {
                id,
                protocol: 1,
                version,
                capabilities,
                auth_token,
            },
        ),
        (
            any::<u64>(),
            text(),
            proptest::collection::vec(text(), 0..4),
            opt_text(),
            envs(),
            opt_text(),
            proptest::option::of(any::<u64>())
        )
            .prop_map(
                |(id, program, args, cwd, env, stdin, timeout_ms)| Request::Exec {
                    id,
                    program,
                    args,
                    cwd,
                    env,
                    stdin,
                    timeout_ms,
                }
            ),
        (any::<u64>(), any::<u64>()).prop_map(|(id, target)| Request::Cancel { id, target }),
        (
            any::<u64>(),
            opt_text(),
            proptest::collection::vec(text(), 0..3),
            opt_text(),
            envs(),
            1..500u16,
            1..500u16
        )
            .prop_map(
                |(id, command, args, cwd, env, cols, rows)| Request::PtyOpen {
                    id,
                    command,
                    args,
                    cwd,
                    env,
                    cols,
                    rows,
                }
            ),
        (any::<u64>(), text()).prop_map(|(id, data)| Request::PtyInput { id, data }),
        (any::<u64>(), 1..500u16, 1..500u16).prop_map(|(id, cols, rows)| Request::PtyResize {
            id,
            cols,
            rows
        }),
        any::<u64>().prop_map(|id| Request::PtyClose { id }),
        (
            any::<u64>(),
            text(),
            proptest::collection::vec(text(), 0..3),
            opt_text(),
            envs()
        )
            .prop_map(|(id, program, args, cwd, env)| Request::LspSpawn {
                id,
                program,
                args,
                cwd,
                env,
            }),
        (any::<u64>(), text()).prop_map(|(id, data)| Request::LspData { id, data }),
        any::<u64>().prop_map(|id| Request::LspClose { id }),
        (
            any::<u64>(),
            text(),
            proptest::option::of(any::<u64>()),
            proptest::option::of(0..1_000_000usize)
        )
            .prop_map(|(id, path, offset, max_bytes)| Request::FsRead {
                id,
                path,
                offset,
                max_bytes,
            }),
        (any::<u64>(), text(), text(), any::<bool>()).prop_map(|(id, path, data, atomic)| {
            Request::FsWrite {
                id,
                path,
                data,
                atomic,
            }
        }),
        (any::<u64>(), text(), any::<bool>()).prop_map(|(id, path, include_hidden)| {
            Request::FsList {
                id,
                path,
                include_hidden,
            }
        }),
        (any::<u64>(), text()).prop_map(|(id, path)| Request::FsStat { id, path }),
        (any::<u64>(), text(), any::<bool>()).prop_map(|(id, path, recursive)| Request::FsWatch {
            id,
            path,
            recursive,
        }),
        // Protocol v2 filesystem mutations (issue #515).
        (any::<u64>(), text(), text(), any::<bool>()).prop_map(|(id, path, to, overwrite)| {
            Request::FsCopy {
                id,
                path,
                to,
                overwrite,
            }
        }),
        (any::<u64>(), text(), text(), any::<bool>()).prop_map(|(id, path, to, overwrite)| {
            Request::FsRename {
                id,
                path,
                to,
                overwrite,
            }
        }),
        (any::<u64>(), text(), any::<bool>()).prop_map(|(id, path, all)| Request::FsCreateDir {
            id,
            path,
            all,
        }),
        (any::<u64>(), text()).prop_map(|(id, path)| Request::FsRemove { id, path }),
        (
            any::<u64>(),
            text(),
            text(),
            any::<bool>(),
            any::<bool>(),
            proptest::option::of(text()),
            proptest::option::of(0..10_000usize)
        )
            .prop_map(
                |(id, root, pattern, regex, case_sensitive, glob, max_results)| {
                    Request::Search {
                        id,
                        root,
                        pattern,
                        regex,
                        case_sensitive,
                        glob,
                        max_results,
                    }
                }
            ),
    ]
}

fn arb_response() -> impl Strategy<Value = Response> {
    prop_oneof![
        (any::<u64>(), text(), caps()).prop_map(|(id, version, capabilities)| Response::Pong {
            id,
            protocol: 1,
            version,
            capabilities,
        }),
        any::<u64>().prop_map(|id| Response::Ack { id }),
        (
            any::<u64>(),
            prop_oneof![Just(Stream::Stdout), Just(Stream::Stderr)],
            text()
        )
            .prop_map(|(id, stream, data)| Response::Output { id, stream, data }),
        (any::<u64>(), any::<i32>()).prop_map(|(id, code)| Response::Exit { id, code }),
        (any::<u64>(), error_code(), text()).prop_map(|(id, code, message)| Response::Error {
            id,
            code,
            message
        }),
        any::<u64>().prop_map(|id| Response::PtyOpened { id }),
        (any::<u64>(), text()).prop_map(|(id, data)| Response::PtyOutput { id, data }),
        any::<u64>().prop_map(|id| Response::LspSpawned { id }),
        (any::<u64>(), text()).prop_map(|(id, data)| Response::LspData { id, data }),
        (any::<u64>(), text(), text(), any::<bool>()).prop_map(|(id, path, data, eof)| {
            Response::FsReadResult {
                id,
                path,
                data,
                eof,
            }
        }),
        (
            any::<u64>(),
            text(),
            proptest::collection::vec(fs_entry(), 0..4)
        )
            .prop_map(|(id, path, entries)| Response::FsListResult { id, path, entries }),
        (any::<u64>(), fs_stat()).prop_map(|(id, stat)| Response::FsStatResult { id, stat }),
        (any::<u64>(), watch_event()).prop_map(|(id, event)| Response::FsWatchEvent { id, event }),
        (any::<u64>(), search_hit()).prop_map(|(id, hit)| Response::SearchResult { id, hit }),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn request_roundtrips(req in arb_request()) {
        let frame = encode(&req);
        let (back, used) = decode::<Request>(&frame).unwrap().unwrap();
        prop_assert_eq!(back, req);
        prop_assert_eq!(used, frame.len());
    }

    #[test]
    fn response_roundtrips(resp in arb_response()) {
        let frame = encode(&resp);
        let (back, used) = decode::<Response>(&frame).unwrap().unwrap();
        prop_assert_eq!(back, resp);
        prop_assert_eq!(used, frame.len());
    }

    #[test]
    fn any_bytes_never_panic(data in proptest::collection::vec(any::<u8>(), 0..256)) {
        // The decode boundary must be total: Ok/Err, never a panic, and any
        // consumed count must stay within the buffer.
        if let Ok(Some((_, used))) = decode::<Request>(&data) {
            prop_assert!(used >= 4 && used <= data.len());
        }
        if let Ok(Some((_, used))) = decode::<Response>(&data) {
            prop_assert!(used >= 4 && used <= data.len());
        }
    }

    #[test]
    fn every_proper_prefix_needs_more_bytes(
        req in arb_request(),
        cut in 0..200usize,
    ) {
        let frame = encode(&req);
        let cut = cut.min(frame.len().saturating_sub(1));
        prop_assert!(decode::<Request>(&frame[..cut]).unwrap().is_none());
    }

    #[test]
    fn negotiation_is_the_intersection(a in caps(), b in caps()) {
        let n = negotiate_capabilities(&a, &b);
        for cap in Capability::ALL {
            prop_assert_eq!(cap.enabled_in(&n), cap.enabled_in(&a) && cap.enabled_in(&b));
        }
        prop_assert_eq!(negotiate_capabilities(&b, &a), n);
    }
}
