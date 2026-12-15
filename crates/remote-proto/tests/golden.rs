//! Golden JSON fixtures: the protocol-stability contract.
//!
//! Each file in `tests/fixtures/` is the exact pretty-printed JSON payload
//! (no length prefix) of one message. Changing a field name, variant tag or
//! default breaks these tests on purpose — protocol changes must be
//! deliberate. Run with `KESTREL_UPDATE_GOLDEN=1` to regenerate fixtures
//! after an intentional change, then review the diff.

use kestrel_remote_proto::{
    Capabilities, EnvEntry, ErrorCode, FsEntry, FsKind, FsStat, Request, Response, SearchHit,
    Stream, WatchEvent,
};
use std::path::PathBuf;

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn caps() -> Capabilities {
    Capabilities {
        exec: true,
        pty: true,
        lsp: true,
        fs_read: true,
        fs_write: true,
        fs_watch: true,
        search: true,
        fs_mutate: true,
    }
}

fn requests() -> Vec<(&'static str, Request)> {
    vec![
        (
            "hello",
            Request::Hello {
                id: 1,
                protocol: 1,
                version: "0.1.0".into(),
                capabilities: caps(),
                auth_token: None,
            },
        ),
        (
            "hello_auth_token",
            Request::Hello {
                id: 1,
                protocol: 1,
                version: "0.1.0".into(),
                capabilities: caps(),
                auth_token: Some("test-token-0123456789".into()),
            },
        ),
        (
            "exec",
            Request::Exec {
                id: 7,
                program: "cargo".into(),
                args: vec!["build".into(), "--release".into()],
                cwd: Some("/work/app".into()),
                env: vec![EnvEntry {
                    key: "CARGO_TERM_COLOR".into(),
                    value: "never".into(),
                }],
                stdin: None,
                timeout_ms: None,
            },
        ),
        (
            "exec_stdin_timeout",
            Request::Exec {
                id: 8,
                program: "python3".into(),
                args: vec!["-u".into(), "day01.py".into()],
                cwd: Some("/work/aoc".into()),
                env: vec![],
                stdin: Some("1,2,3\n".into()),
                timeout_ms: Some(30_000),
            },
        ),
        ("cancel", Request::Cancel { id: 9, target: 7 }),
        (
            "pty_open",
            Request::PtyOpen {
                id: 11,
                command: Some("/bin/zsh".into()),
                args: vec!["-l".into()],
                cwd: Some("/work/app".into()),
                env: vec![],
                cols: 120,
                rows: 40,
            },
        ),
        (
            "pty_input",
            Request::PtyInput {
                id: 11,
                data: "ls -la\n".into(),
            },
        ),
        (
            "pty_resize",
            Request::PtyResize {
                id: 11,
                cols: 80,
                rows: 24,
            },
        ),
        ("pty_close", Request::PtyClose { id: 11 }),
        (
            "lsp_spawn",
            Request::LspSpawn {
                id: 21,
                program: "rust-analyzer".into(),
                args: vec![],
                cwd: Some("/work/app".into()),
                env: vec![],
            },
        ),
        (
            "lsp_data_req",
            Request::LspData {
                id: 21,
                data: "Content-Length: 2\r\n\r\n{}".into(),
            },
        ),
        ("lsp_close", Request::LspClose { id: 21 }),
        (
            "fs_read",
            Request::FsRead {
                id: 31,
                path: "/work/app/src/main.rs".into(),
                offset: Some(4096),
                max_bytes: Some(8192),
            },
        ),
        (
            "fs_write",
            Request::FsWrite {
                id: 32,
                path: "/work/app/src/main.rs".into(),
                data: "fn main() {}\n".into(),
                atomic: true,
            },
        ),
        (
            "fs_list",
            Request::FsList {
                id: 33,
                path: "/work/app/src".into(),
                include_hidden: false,
            },
        ),
        (
            "fs_stat",
            Request::FsStat {
                id: 34,
                path: "/work/app/Cargo.toml".into(),
            },
        ),
        (
            "fs_watch",
            Request::FsWatch {
                id: 35,
                path: "/work/app/src".into(),
                recursive: true,
            },
        ),
        // Protocol v2 filesystem mutations (issue #515).
        (
            "fs_copy",
            Request::FsCopy {
                id: 36,
                path: "/work/app/src/Day14.java".into(),
                to: "/work/app/src/Day15.java".into(),
                overwrite: false,
            },
        ),
        (
            "fs_rename",
            Request::FsRename {
                id: 37,
                path: "/work/app/src/Day15.java".into(),
                to: "/work/app/src/Day15b.java".into(),
                overwrite: true,
            },
        ),
        (
            "fs_create_dir",
            Request::FsCreateDir {
                id: 38,
                path: "/work/app/inputs".into(),
                all: true,
            },
        ),
        (
            "fs_remove",
            Request::FsRemove {
                id: 39,
                path: "/work/app/src/Old.java".into(),
            },
        ),
        (
            "search",
            Request::Search {
                id: 41,
                root: "/work/app".into(),
                pattern: "fn main".into(),
                regex: false,
                case_sensitive: true,
                glob: Some("*.rs".into()),
                max_results: Some(100),
            },
        ),
    ]
}

fn responses() -> Vec<(&'static str, Response)> {
    vec![
        (
            "pong",
            Response::Pong {
                id: 1,
                protocol: 1,
                version: "0.1.0".into(),
                capabilities: caps(),
            },
        ),
        ("ack", Response::Ack { id: 32 }),
        (
            "output",
            Response::Output {
                id: 7,
                stream: Stream::Stderr,
                data: "error: boom\n".into(),
            },
        ),
        ("exit", Response::Exit { id: 7, code: 101 }),
        (
            "error",
            Response::Error {
                id: 41,
                code: ErrorCode::NotFound,
                message: "no such file".into(),
            },
        ),
        ("pty_opened", Response::PtyOpened { id: 11 }),
        (
            "pty_output",
            Response::PtyOutput {
                id: 11,
                data: "$ ls\r\n".into(),
            },
        ),
        ("lsp_spawned", Response::LspSpawned { id: 21 }),
        (
            "lsp_data_resp",
            Response::LspData {
                id: 21,
                data: "Content-Length: 2\r\n\r\n{}".into(),
            },
        ),
        (
            "fs_read_result",
            Response::FsReadResult {
                id: 31,
                path: "/work/app/src/main.rs".into(),
                data: "fn main() {}\n".into(),
                eof: true,
            },
        ),
        (
            "fs_list_result",
            Response::FsListResult {
                id: 33,
                path: "/work/app/src".into(),
                entries: vec![
                    FsEntry {
                        name: "main.rs".into(),
                        path: "/work/app/src/main.rs".into(),
                        kind: FsKind::File,
                        size: Some(128),
                        modified_unix_secs: Some(1_700_000_000),
                    },
                    FsEntry {
                        name: "nested".into(),
                        path: "/work/app/src/nested".into(),
                        kind: FsKind::Directory,
                        size: None,
                        modified_unix_secs: None,
                    },
                ],
            },
        ),
        (
            "fs_stat_result",
            Response::FsStatResult {
                id: 34,
                stat: FsStat {
                    path: "/work/app/Cargo.toml".into(),
                    kind: FsKind::File,
                    size: Some(512),
                    modified_unix_secs: Some(1_700_000_100),
                    readonly: false,
                },
            },
        ),
        (
            "fs_watch_event",
            Response::FsWatchEvent {
                id: 35,
                event: WatchEvent::Renamed {
                    from: "/work/app/src/a.rs".into(),
                    to: "/work/app/src/b.rs".into(),
                },
            },
        ),
        (
            "search_result",
            Response::SearchResult {
                id: 41,
                hit: SearchHit {
                    path: "/work/app/src/main.rs".into(),
                    line: 3,
                    column: Some(1),
                    text: "fn main() {}".into(),
                },
            },
        ),
    ]
}

fn check<T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug>(
    name: &str,
    value: &T,
) {
    let pretty = serde_json::to_string_pretty(value).unwrap();
    let path = fixtures_dir().join(format!("{name}.json"));
    if std::env::var_os("KESTREL_UPDATE_GOLDEN").is_some() {
        std::fs::write(&path, format!("{pretty}\n")).unwrap();
        return;
    }
    let fixture = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("missing fixture {}: {e}", path.display()));
    assert_eq!(
        pretty.trim_end(),
        fixture.trim_end(),
        "golden fixture {name} drifted; regenerate with KESTREL_UPDATE_GOLDEN=1 if intentional"
    );
    let decoded: T = serde_json::from_str(&fixture).unwrap();
    assert_eq!(
        &decoded, value,
        "fixture {name} must decode to the typed value"
    );
}

#[test]
fn golden_request_fixtures() {
    for (name, req) in requests() {
        check(name, &req);
    }
}

#[test]
fn golden_response_fixtures() {
    for (name, resp) in responses() {
        check(name, &resp);
    }
}

#[test]
fn every_v1_message_has_a_golden_fixture() {
    // Guard against adding a variant without a fixture: the fixture set must
    // cover exactly the names exercised above.
    let mut on_disk: Vec<String> = std::fs::read_dir(fixtures_dir())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    on_disk.sort();
    let mut expected: Vec<String> = requests()
        .iter()
        .map(|(n, _)| format!("{n}.json"))
        .chain(responses().iter().map(|(n, _)| format!("{n}.json")))
        .collect();
    expected.sort();
    assert_eq!(on_disk, expected);
}
