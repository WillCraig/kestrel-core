//! Property tests: encode/decode round-trips for the whole v1 message set,
//! truncation safety, garbage-input safety, and negotiation invariants.

use kestrel_remote_proto::{
    decode, encode, negotiate_capabilities, Capabilities, Capability, EnvEntry, ErrorCode, FsEntry,
    FsKind, FsStat, Request, Response, SearchHit, Stream, WatchEvent,
};
use tear_pbt::prelude::*;

const TEXT_CHARS: &[char] = &[
    'a', 'b', 'c', 'd', 'e', 'f', 'g', 'h', 'i', 'j', 'k', 'l', 'm', 'n', 'o', 'p', 'q', 'r', 's',
    't', 'u', 'v', 'w', 'x', 'y', 'z', 'A', 'B', 'C', 'D', 'E', 'F', 'G', 'H', 'I', 'J', 'K', 'L',
    'M', 'N', 'O', 'P', 'Q', 'R', 'S', 'T', 'U', 'V', 'W', 'X', 'Y', 'Z', '0', '1', '2', '3', '4',
    '5', '6', '7', '8', '9', '_', '.', '/', ' ', '-',
];

fn text() -> Gen<String> {
    gens::string_of(gens::constant_from(TEXT_CHARS.iter().copied()), 0..=24)
}
fn opt_text() -> Gen<Option<String>> {
    gens::option(text())
}
fn any_u64() -> Gen<u64> {
    gens::u64_range(u64::MIN..=u64::MAX)
}
fn any_i32() -> Gen<i32> {
    gens::i32_range(i32::MIN..=i32::MAX)
}
fn any_bool() -> Gen<bool> {
    gens::bool()
}
fn envs() -> Gen<Vec<EnvEntry>> {
    gens::vec(
        gens::tuple((text(), text())).map(|(key, value)| EnvEntry { key, value }),
        0..3,
    )
}
fn caps() -> Gen<Capabilities> {
    gens::tuple((
        any_bool(),
        any_bool(),
        any_bool(),
        any_bool(),
        any_bool(),
        any_bool(),
        any_bool(),
        any_bool(),
    ))
    .map(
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
fn fs_kind() -> Gen<FsKind> {
    gens::one_of(vec![
        gens::constant(FsKind::File),
        gens::constant(FsKind::Directory),
        gens::constant(FsKind::Symlink),
        gens::constant(FsKind::Other),
    ])
}
fn fs_entry() -> Gen<FsEntry> {
    gens::tuple((
        text(),
        text(),
        fs_kind(),
        gens::option(any_u64()),
        gens::option(any_i64()),
    ))
    .map(|(name, path, kind, size, modified_unix_secs)| FsEntry {
        name,
        path,
        kind,
        size,
        modified_unix_secs,
    })
}
fn fs_stat() -> Gen<FsStat> {
    gens::tuple((
        text(),
        fs_kind(),
        gens::option(any_u64()),
        gens::option(any_i64()),
        any_bool(),
    ))
    .map(|(path, kind, size, modified_unix_secs, readonly)| FsStat {
        path,
        kind,
        size,
        modified_unix_secs,
        readonly,
    })
}
fn watch_event() -> Gen<WatchEvent> {
    gens::one_of(vec![
        text().map(|path| WatchEvent::Created { path }),
        text().map(|path| WatchEvent::Modified { path }),
        text().map(|path| WatchEvent::Removed { path }),
        gens::tuple((text(), text())).map(|(from, to)| WatchEvent::Renamed { from, to }),
    ])
}
fn search_hit() -> Gen<SearchHit> {
    gens::tuple((
        text(),
        gens::u64_range(0..=99_999),
        gens::option(gens::u64_range(0..=199)),
        text(),
    ))
    .map(|(path, line, column, text)| SearchHit {
        path,
        line,
        column,
        text,
    })
}
fn error_code() -> Gen<ErrorCode> {
    gens::constant_from(vec![
        ErrorCode::UnsupportedProtocol,
        ErrorCode::Forbidden,
        ErrorCode::NotFound,
        ErrorCode::InvalidInput,
        ErrorCode::Cancelled,
        ErrorCode::Timeout,
        ErrorCode::Io,
        ErrorCode::Internal,
        ErrorCode::NotImplemented,
        ErrorCode::AlreadyExists,
        ErrorCode::PermissionDenied,
    ])
}

fn arb_request() -> Gen<Request> {
    gens::one_of(vec![
        gens::tuple((any_u64(), text(), caps(), opt_text())).map(
            |(id, version, capabilities, auth_token)| Request::Hello {
                id,
                protocol: 1,
                version,
                capabilities,
                auth_token,
            },
        ),
        gens::tuple((
            any_u64(),
            text(),
            gens::vec(text(), 0..4),
            opt_text(),
            envs(),
            opt_text(),
            gens::option(any_u64()),
        ))
        .map(
            |(id, program, args, cwd, env, stdin, timeout_ms)| Request::Exec {
                id,
                program,
                args,
                cwd,
                env,
                stdin,
                timeout_ms,
            },
        ),
        gens::tuple((any_u64(), any_u64())).map(|(id, target)| Request::Cancel { id, target }),
        gens::tuple((
            any_u64(),
            opt_text(),
            gens::vec(text(), 0..3),
            opt_text(),
            envs(),
            gens::u16_range(1..=499),
            gens::u16_range(1..=499),
        ))
        .map(
            |(id, command, args, cwd, env, cols, rows)| Request::PtyOpen {
                id,
                command,
                args,
                cwd,
                env,
                cols,
                rows,
            },
        ),
        gens::tuple((any_u64(), text())).map(|(id, data)| Request::PtyInput { id, data }),
        gens::tuple((
            any_u64(),
            gens::u16_range(1..=499),
            gens::u16_range(1..=499),
        ))
        .map(|(id, cols, rows)| Request::PtyResize { id, cols, rows }),
        any_u64().map(|id| Request::PtyClose { id }),
        gens::tuple((
            any_u64(),
            text(),
            gens::vec(text(), 0..3),
            opt_text(),
            envs(),
        ))
        .map(|(id, program, args, cwd, env)| Request::LspSpawn {
            id,
            program,
            args,
            cwd,
            env,
        }),
        gens::tuple((any_u64(), text())).map(|(id, data)| Request::LspData { id, data }),
        any_u64().map(|id| Request::LspClose { id }),
        gens::tuple((
            any_u64(),
            text(),
            gens::option(any_u64()),
            gens::option(gens::usize_range(0..=999_999)),
        ))
        .map(|(id, path, offset, max_bytes)| Request::FsRead {
            id,
            path,
            offset,
            max_bytes,
        }),
        gens::tuple((any_u64(), text(), text(), any_bool())).map(|(id, path, data, atomic)| {
            Request::FsWrite {
                id,
                path,
                data,
                atomic,
            }
        }),
        gens::tuple((any_u64(), text(), any_bool())).map(|(id, path, include_hidden)| {
            Request::FsList {
                id,
                path,
                include_hidden,
            }
        }),
        gens::tuple((any_u64(), text())).map(|(id, path)| Request::FsStat { id, path }),
        gens::tuple((any_u64(), text(), any_bool())).map(|(id, path, recursive)| {
            Request::FsWatch {
                id,
                path,
                recursive,
            }
        }),
        // Protocol v2 filesystem mutations (issue #515).
        gens::tuple((any_u64(), text(), text(), any_bool())).map(|(id, path, to, overwrite)| {
            Request::FsCopy {
                id,
                path,
                to,
                overwrite,
            }
        }),
        gens::tuple((any_u64(), text(), text(), any_bool())).map(|(id, path, to, overwrite)| {
            Request::FsRename {
                id,
                path,
                to,
                overwrite,
            }
        }),
        gens::tuple((any_u64(), text(), any_bool())).map(|(id, path, all)| Request::FsCreateDir {
            id,
            path,
            all,
        }),
        gens::tuple((any_u64(), text())).map(|(id, path)| Request::FsRemove { id, path }),
        gens::tuple((
            any_u64(),
            text(),
            text(),
            any_bool(),
            any_bool(),
            gens::option(text()),
            gens::option(gens::usize_range(0..=9_999)),
        ))
        .map(
            |(id, root, pattern, regex, case_sensitive, glob, max_results)| Request::Search {
                id,
                root,
                pattern,
                regex,
                case_sensitive,
                glob,
                max_results,
            },
        ),
    ])
}

fn arb_response() -> Gen<Response> {
    gens::one_of(vec![
        gens::tuple((any_u64(), text(), caps())).map(|(id, version, capabilities)| {
            Response::Pong {
                id,
                protocol: 1,
                version,
                capabilities,
            }
        }),
        any_u64().map(|id| Response::Ack { id }),
        gens::tuple((
            any_u64(),
            gens::constant_from(vec![Stream::Stdout, Stream::Stderr]),
            text(),
        ))
        .map(|(id, stream, data)| Response::Output { id, stream, data }),
        gens::tuple((any_u64(), any_i32())).map(|(id, code)| Response::Exit { id, code }),
        gens::tuple((any_u64(), error_code(), text())).map(|(id, code, message)| Response::Error {
            id,
            code,
            message,
        }),
        any_u64().map(|id| Response::PtyOpened { id }),
        gens::tuple((any_u64(), text())).map(|(id, data)| Response::PtyOutput { id, data }),
        any_u64().map(|id| Response::LspSpawned { id }),
        gens::tuple((any_u64(), text())).map(|(id, data)| Response::LspData { id, data }),
        gens::tuple((any_u64(), text(), text(), any_bool())).map(|(id, path, data, eof)| {
            Response::FsReadResult {
                id,
                path,
                data,
                eof,
            }
        }),
        gens::tuple((any_u64(), text(), gens::vec(fs_entry(), 0..4)))
            .map(|(id, path, entries)| Response::FsListResult { id, path, entries }),
        gens::tuple((any_u64(), fs_stat())).map(|(id, stat)| Response::FsStatResult { id, stat }),
        gens::tuple((any_u64(), watch_event()))
            .map(|(id, event)| Response::FsWatchEvent { id, event }),
        gens::tuple((any_u64(), search_hit())).map(|(id, hit)| Response::SearchResult { id, hit }),
    ])
}

fn any_i64() -> Gen<i64> {
    gens::i64_range(i64::MIN..=i64::MAX)
}

#[test]
fn request_roundtrips() {
    property(arb_request(), |_cx, req: Request| {
        let frame = encode(&req);
        let (back, used) = decode::<Request>(&frame).unwrap().unwrap();
        prop_assert_eq!(back, req);
        prop_assert_eq!(used, frame.len());
    })
    .runs(256)
    .failure_dir("none")
    .check();
}

#[test]
fn response_roundtrips() {
    property(arb_response(), |_cx, resp: Response| {
        let frame = encode(&resp);
        let (back, used) = decode::<Response>(&frame).unwrap().unwrap();
        prop_assert_eq!(back, resp);
        prop_assert_eq!(used, frame.len());
    })
    .runs(256)
    .failure_dir("none")
    .check();
}

#[test]
fn any_bytes_never_panic() {
    property(gens::bytes_len(0..256), |_cx, data: Vec<u8>| {
        // The decode boundary must be total: Ok/Err, never a panic, and any
        // consumed count must stay within the buffer.
        if let Ok(Some((_, used))) = decode::<Request>(&data) {
            prop_assert!(used >= 4 && used <= data.len());
        }
        if let Ok(Some((_, used))) = decode::<Response>(&data) {
            prop_assert!(used >= 4 && used <= data.len());
        }
    })
    .runs(256)
    .failure_dir("none")
    .check();
}

#[test]
fn every_proper_prefix_needs_more_bytes() {
    property(
        gens::tuple((arb_request(), gens::usize_range(0..=199))),
        |_cx, (req, cut): (Request, usize)| {
            let frame = encode(&req);
            let cut = cut.min(frame.len().saturating_sub(1));
            prop_assert!(decode::<Request>(&frame[..cut]).unwrap().is_none());
        },
    )
    .runs(256)
    .failure_dir("none")
    .check();
}

#[test]
fn negotiation_is_the_intersection() {
    property(
        gens::tuple((caps(), caps())),
        |_cx, (a, b): (Capabilities, Capabilities)| {
            let n = negotiate_capabilities(&a, &b);
            for cap in Capability::ALL {
                prop_assert_eq!(cap.enabled_in(&n), cap.enabled_in(&a) && cap.enabled_in(&b));
            }
            prop_assert_eq!(negotiate_capabilities(&b, &a), n);
        },
    )
    .runs(256)
    .failure_dir("none")
    .check();
}
