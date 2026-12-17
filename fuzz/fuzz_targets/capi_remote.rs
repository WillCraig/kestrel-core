#![no_main]
//! Fuzz target for the remote-workspace C ABI
//! (`kestrel_remote_workspace_*` / `kestrel_remote_*`, issue #202/#315).
//!
//! Drives the frame bridge in `crates/capi/src/remote.rs` — which
//! the wire-codec targets (`remote_decode`, `decode_request`, …)
//! never touch — with derived builder inputs and feed inputs:
//!
//! - Builders: `hello` / `fs_read` / `fs_write` / `fs_list` /
//!   `fs_stat` / `fs_watch` / `search` / `cancel` / `lsp_spawn` /
//!   `lsp_data` / `lsp_close` with derived strings, derived
//!   bool-as-i32 pools (0/1 plus outliers), derived i64 pools
//!   (-2/-1/0/huge), and capabilities/args/env JSON that is valid,
//!   mutated, or garbage. Every `Ok` frame must decode to a
//!   `Request` carrying the reported id; every error must zero the
//!   frame out and the id out.
//! - `kestrel_remote_feed_frame`: arbitrary bytes, truncated and
//!   trailing-byte variants of valid frames, and valid encoded
//!   `Response` frames addressed to pending, stale, and foreign
//!   ids. The harness mirrors pending state itself (builders
//!   insert, terminal consumed replies remove) and asserts the
//!   routing outcome (`consumed`/`ignored`), the effects JSON,
//!   the event-callback count, and the `kestrel_remote_status`
//!   id arrays against that model after every step.
//! - `kestrel_remote_next_event` draining, `..._last_error`, the
//!   synchronous event callback, and both LSP launch-plan exports
//!   over derived paths/settings.
//!
//! Run with: `cargo +nightly fuzz run capi_remote` from the repo
//! root (cargo-fuzz: https://github.com/rust-fuzz/cargo-fuzz).

use std::collections::HashMap;
use std::ffi::{c_char, c_void, CString};

use kestrel_capi::remote::*;
use kestrel_capi::{kestrel_string_free, KestrelStatus, KestrelString};
use kestrel_remote_proto::{
    decode, encode, Capabilities, ErrorCode, FsEntry, FsKind, FsStat, Request, Response, SearchHit,
    Stream, WatchEvent,
};
use libfuzzer_sys::fuzz_target;

fn take(out: &KestrelString) -> Vec<u8> {
    let bytes = if out.len == 0 {
        Vec::new()
    } else {
        assert!(!out.ptr.is_null(), "non-empty out with null ptr");
        // SAFETY: `out` came from a core export and is freed below.
        unsafe { std::slice::from_raw_parts(out.ptr.cast::<u8>(), out.len) }.to_vec()
    };
    assert_eq!(
        unsafe { kestrel_string_free(out) },
        KestrelStatus::Ok,
        "freeing a core-owned out-string must succeed"
    );
    bytes
}

fn take_json(out: &KestrelString, ctx: &str) -> serde_json::Value {
    let bytes = take(out);
    serde_json::from_slice(&bytes)
        .unwrap_or_else(|e| panic!("{ctx}: out is not JSON ({e}): {bytes:?}"))
}

fn check_not_panic(status: KestrelStatus, ctx: &str) {
    assert_ne!(
        status,
        KestrelStatus::Panic,
        "{ctx}: panic crossed the C boundary"
    );
}

fn check_zeroed(status: KestrelStatus, out: &KestrelString, ctx: &str) {
    check_not_panic(status, ctx);
    if status != KestrelStatus::Ok {
        assert!(
            out.ptr.is_null() && out.len == 0,
            "{ctx}: error {status:?} left a non-zeroed out (ptr={:p}, len={})",
            out.ptr,
            out.len
        );
        let _ = unsafe { kestrel_string_free(out) };
    }
}

fn text_cstring(text: &str) -> CString {
    // A C caller cannot pass interior NULs; truncate like one.
    CString::new(text.split('\0').next().unwrap_or("")).expect("NUL-free by construction")
}

#[derive(Default)]
struct CallbackCounter {
    calls: usize,
    bad_calls: usize,
}

unsafe extern "C" fn count_event(data: *mut c_void, bytes: *const u8, len: usize) {
    // SAFETY: the harness owns this box for the whole install, and
    // the bridge passes JSON bytes valid for the call.
    let counter = unsafe { &mut *(data as *mut CallbackCounter) };
    counter.calls += 1;
    if bytes.is_null() || len == 0 {
        counter.bad_calls += 1;
        return;
    }
    let slice = unsafe { std::slice::from_raw_parts(bytes, len) };
    if serde_json::from_slice::<serde_json::Value>(slice).is_err() {
        counter.bad_calls += 1;
    }
}

/// Which pending bucket a builder puts its id in (status arrays).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Bucket {
    Unary,
    Watch,
    Search,
    Lsp,
}

struct Model {
    pending: HashMap<u64, Bucket>,
    consumed_events: usize,
}

impl Model {
    fn insert(&mut self, id: u64, bucket: Bucket) {
        assert!(id != 0, "builder allocated id 0");
        assert!(
            self.pending.insert(id, bucket).is_none(),
            "builder reused pending id {id}"
        );
    }

    fn check_status(&self, ws: *mut KestrelRemoteWorkspace) {
        let mut out = KestrelString::EMPTY;
        let status = unsafe { kestrel_remote_status(ws, &mut out) };
        check_not_panic(status, "remote_status");
        assert_eq!(status, KestrelStatus::Ok, "remote_status -> {status:?}");
        let json = take_json(&out, "remote_status");
        assert_eq!(
            json["pending_count"].as_u64().expect("pending_count") as usize,
            self.pending.len(),
            "status pending_count diverged from model: {json}"
        );
        let ids_of = |bucket: Bucket| -> Vec<u64> {
            let mut ids: Vec<u64> = self
                .pending
                .iter()
                .filter(|(_, b)| **b == bucket)
                .map(|(id, _)| *id)
                .collect();
            ids.sort_unstable();
            ids
        };
        let as_ids = |value: &serde_json::Value| -> Vec<u64> {
            value
                .as_array()
                .expect("id array")
                .iter()
                .map(|v| v.as_u64().expect("id entry"))
                .collect()
        };
        assert_eq!(
            as_ids(&json["watch_ids"]),
            ids_of(Bucket::Watch),
            "watch_ids: {json}"
        );
        assert_eq!(
            as_ids(&json["search_ids"]),
            ids_of(Bucket::Search),
            "search_ids: {json}"
        );
        assert_eq!(
            as_ids(&json["lsp_ids"]),
            ids_of(Bucket::Lsp),
            "lsp_ids: {json}"
        );
        assert!(
            json["queued_events"].as_u64().is_some_and(|n| n <= 1024),
            "queued_events out of range: {json}"
        );
        assert!(
            json["next_id"].as_u64().is_some_and(|n| n >= 1),
            "next_id: {json}"
        );
    }

    /// Feeds one frame and checks the full routing contract
    /// against the model, mirroring the pending set.
    fn feed(&mut self, ws: *mut KestrelRemoteWorkspace, frame: &[u8], ctx: &str) {
        // The harness-side oracle: the same wire decode the bridge
        // uses, so malformed/trailing/incomplete expectations are
        // computed independently of the capi routing code.
        let oracle = decode::<Response>(frame);
        let mut out = KestrelString::EMPTY;
        let status =
            unsafe { kestrel_remote_feed_frame(ws, frame.as_ptr(), frame.len(), &mut out) };
        check_not_panic(status, ctx);
        match oracle {
            Ok(Some((response, used))) if used == frame.len() => {
                assert_eq!(
                    status,
                    KestrelStatus::Ok,
                    "{ctx}: valid frame -> {status:?}"
                );
                let effects = take_json(&out, ctx);
                let id = response.id();
                let was_pending = self.pending.contains_key(&id);
                let expected = if was_pending { "consumed" } else { "ignored" };
                assert_eq!(
                    effects["outcome"].as_str(),
                    Some(expected),
                    "{ctx}: {effects}"
                );
                assert_eq!(effects["id"].as_u64(), Some(id), "{ctx}: {effects}");
                if was_pending {
                    self.consumed_events += 1;
                    if response.is_terminal() {
                        self.pending.remove(&id);
                    }
                }
            }
            _ => {
                assert_eq!(
                    status,
                    KestrelStatus::InvalidArgument,
                    "{ctx}: malformed frame must be InvalidArgument, got {status:?}"
                );
                check_zeroed(status, &out, ctx);
            }
        }
    }
}

/// Validates a builder out-frame: on `Ok` it must decode to a
/// request with the reported id (inserted into the model); on
/// error both outs must be zeroed and nothing becomes pending.
fn check_builder(
    model: &mut Model,
    status: KestrelStatus,
    frame: &KestrelString,
    id: u64,
    bucket: Bucket,
    ctx: &str,
) {
    check_not_panic(status, ctx);
    if status == KestrelStatus::Ok {
        assert!(id != 0, "{ctx}: Ok builder reported id 0");
        let bytes = take(frame);
        let (request, used) = decode::<Request>(&bytes)
            .expect("builder frame must decode")
            .expect("builder frame must be complete");
        assert_eq!(used, bytes.len(), "{ctx}: trailing bytes in builder frame");
        assert_eq!(request.id(), id, "{ctx}: frame id != reported id");
        model.insert(id, bucket);
    } else {
        assert_eq!(
            status,
            KestrelStatus::InvalidArgument,
            "{ctx}: unexpected {status:?}"
        );
        assert_eq!(id, 0, "{ctx}: error must zero id_out, got {id}");
        check_zeroed(status, frame, ctx);
    }
}

const EVENT_KINDS: &[&str] = &[
    "pong",
    "ack",
    "output",
    "exit",
    "error",
    "pty_opened",
    "pty_output",
    "lsp_spawned",
    "lsp_data",
    "fs_read",
    "fs_list",
    "fs_stat",
    "fs_watch",
    "search_hit",
];

fn drain_events(ws: *mut KestrelRemoteWorkspace, expected_at_least: usize) {
    let mut seen = 0usize;
    loop {
        let mut out = KestrelString::EMPTY;
        let status = unsafe { kestrel_remote_next_event(ws, &mut out) };
        check_not_panic(status, "next_event");
        match status {
            KestrelStatus::Ok => {
                seen += 1;
                assert!(seen <= 1100, "event queue never drains");
                let event = take_json(&out, "next_event");
                let kind = event["kind"].as_str().expect("event kind");
                assert!(
                    EVENT_KINDS.contains(&kind),
                    "unknown event kind {kind:?}: {event}"
                );
                assert!(event["id"].as_u64().is_some(), "event without id: {event}");
            }
            KestrelStatus::NoEvent => {
                assert!(
                    out.ptr.is_null() && out.len == 0,
                    "NoEvent must zero the out"
                );
                break;
            }
            other => panic!("next_event -> {other:?}, expected Ok/NoEvent"),
        }
    }
    assert!(
        seen <= expected_at_least,
        "drained {seen} events but only {expected_at_least} were consumed"
    );
}

fuzz_target!(|data: &[u8]| {
    if data.len() < 9 {
        return;
    }
    let selector = data[0];
    let seed = u64::from_le_bytes(data[1..9].try_into().expect("seed"));
    let bounded = &data[..data.len().min(1 << 14)];
    let lossy = String::from_utf8_lossy(bounded).into_owned();
    let derived = lossy.split('\0').next().unwrap_or("").to_string();

    let pick_usize = |salt: u64| ((seed >> (salt % 56)) as usize).wrapping_add(selector as usize);
    let bool_pool: [i32; 6] = [0, 1, 2, -1, i32::MAX, i32::MIN];
    let i64_pool: [i64; 8] = [
        -2,
        -1,
        0,
        1,
        17,
        i64::MAX,
        i64::MIN,
        (seed as i64).rem_euclid(4096),
    ];
    let bool_arg = bool_pool[pick_usize(3) % bool_pool.len()];
    let i64_arg = |salt: u64| i64_pool[pick_usize(salt) % i64_pool.len()];

    let ws = unsafe { kestrel_remote_workspace_new() };
    assert!(!ws.is_null(), "workspace_new must succeed");

    // Null-handle contract, pinned once.
    unsafe {
        let mut out = KestrelString::EMPTY;
        assert_eq!(
            kestrel_remote_status(std::ptr::null(), &mut out),
            KestrelStatus::NullHandle
        );
        assert!(out.ptr.is_null() && out.len == 0);
        assert_eq!(
            kestrel_remote_workspace_last_error(std::ptr::null(), &mut out),
            KestrelStatus::NullHandle
        );
        assert_eq!(
            kestrel_remote_fs_stat(std::ptr::null_mut(), c"/x".as_ptr(), &mut out, &mut 0u64),
            KestrelStatus::NullHandle
        );
        assert_eq!(
            kestrel_remote_workspace_close(std::ptr::null_mut()),
            KestrelStatus::Ok
        );
    }

    let mut model = Model {
        pending: HashMap::new(),
        consumed_events: 0,
    };
    let mut counter = CallbackCounter::default();
    unsafe {
        let status = kestrel_remote_set_event_callback(
            ws,
            Some(count_event),
            &mut counter as *mut CallbackCounter as *mut c_void,
        );
        check_not_panic(status, "set_event_callback");
        assert_eq!(status, KestrelStatus::Ok);
    }

    // Arbitrary-bytes feed first (nothing pending yet, model-safe
    // via the oracle), plus empty/truncated/trailing variants.
    model.feed(ws, bounded, "feed arbitrary bytes");
    model.feed(ws, &bounded[..bounded.len() / 2], "feed truncated bytes");
    unsafe {
        let mut out = KestrelString::EMPTY;
        let status = kestrel_remote_feed_frame(ws, std::ptr::null(), 0, &mut out);
        assert_eq!(status, KestrelStatus::InvalidArgument, "null/empty frame");
        check_zeroed(status, &out, "null/empty frame");
        let status = kestrel_remote_feed_frame(ws, bounded.as_ptr(), 0, &mut out);
        assert_eq!(status, KestrelStatus::InvalidArgument, "zero-length frame");
        check_zeroed(status, &out, "zero-length frame");
        // Null effects out is rejected before the frame is consumed.
        assert_eq!(
            kestrel_remote_feed_frame(ws, bounded.as_ptr(), bounded.len(), std::ptr::null_mut()),
            KestrelStatus::InvalidArgument
        );
    }
    model.check_status(ws);

    // ---- Builders -------------------------------------------------
    let path = text_cstring(if selector % 5 == 0 {
        "/work/app/main.rs"
    } else {
        &derived
    });
    let path2 = text_cstring(&derived);
    let mut frame = KestrelString::EMPTY;
    let mut id: u64 = u64::MAX;

    // hello: capabilities null / valid template / raw derived text.
    unsafe {
        let version = text_cstring(&derived);
        let (caps_ptr, caps_holder): (Option<*const c_char>, Option<CString>) = match selector % 3 {
            0 => (None, None),
            1 => {
                let caps = serde_json::json!({
                    "exec": selector % 2 == 0,
                    "lsp": true,
                    "fs_read": pick_usize(5) % 2 == 0,
                    "bogus": [1, 2],
                })
                .to_string();
                let holder = CString::new(caps).unwrap();
                (Some(holder.as_ptr()), Some(holder))
            }
            _ => {
                let holder = text_cstring(&derived);
                (Some(holder.as_ptr()), Some(holder))
            }
        };
        let status = kestrel_remote_hello(
            ws,
            version.as_ptr(),
            caps_ptr.map_or(std::ptr::null(), |p| p),
            &mut frame,
            &mut id,
        );
        let _ = &caps_holder;
        check_builder(&mut model, status, &frame, id, Bucket::Unary, "hello");
    }

    unsafe {
        let status = kestrel_remote_fs_read(
            ws,
            path.as_ptr(),
            i64_arg(7),
            i64_arg(11),
            &mut frame,
            &mut id,
        );
        check_builder(&mut model, status, &frame, id, Bucket::Unary, "fs_read");
        let status = kestrel_remote_fs_write(
            ws,
            path.as_ptr(),
            path2.as_ptr(),
            bool_arg,
            &mut frame,
            &mut id,
        );
        check_builder(&mut model, status, &frame, id, Bucket::Unary, "fs_write");
        let status = kestrel_remote_fs_list(ws, path.as_ptr(), bool_arg, &mut frame, &mut id);
        check_builder(&mut model, status, &frame, id, Bucket::Unary, "fs_list");
        let status = kestrel_remote_fs_stat(ws, path.as_ptr(), &mut frame, &mut id);
        check_builder(&mut model, status, &frame, id, Bucket::Unary, "fs_stat");
        let status = kestrel_remote_fs_watch(ws, path.as_ptr(), bool_arg, &mut frame, &mut id);
        check_builder(&mut model, status, &frame, id, Bucket::Watch, "fs_watch");
        let glob = text_cstring("*.rs");
        let glob_ptr = if selector % 4 == 0 {
            std::ptr::null()
        } else {
            glob.as_ptr()
        };
        let status = kestrel_remote_search(
            ws,
            path.as_ptr(),
            path2.as_ptr(),
            bool_arg,
            bool_pool[pick_usize(13) % bool_pool.len()],
            glob_ptr,
            i64_arg(17),
            &mut frame,
            &mut id,
        );
        check_builder(&mut model, status, &frame, id, Bucket::Search, "search");
        let target_pool: Vec<u64> = model
            .pending
            .keys()
            .copied()
            .chain([0, u64::MAX, pick_usize(19) as u64])
            .collect();
        let target = target_pool[pick_usize(23) % target_pool.len()];
        let status = kestrel_remote_cancel(ws, target, &mut frame, &mut id);
        check_builder(&mut model, status, &frame, id, Bucket::Unary, "cancel");
    }

    // LSP spawn: program sometimes empty/whitespace, args/env JSON
    // valid, mutated, or garbage.
    let lsp_id: Option<u64>;
    unsafe {
        let program_text: &str = match selector % 6 {
            0 => "",
            1 => "   ",
            2 => "rust-analyzer",
            _ => &derived,
        };
        let program = text_cstring(program_text);
        let args_holder = match selector % 3 {
            0 => CString::new(serde_json::json!(["--stdio", derived]).to_string()).unwrap(),
            1 => text_cstring(&derived),
            _ => CString::new("[\"--stdio\"]").unwrap(),
        };
        let env_holder: Option<CString> = match selector % 4 {
            0 => None,
            1 => Some(CString::new(serde_json::json!({"RUST_LOG": derived}).to_string()).unwrap()),
            2 => Some(text_cstring(&derived)),
            _ => Some(CString::new("{\"A\":\"1\",\"B\":\"2\"}").unwrap()),
        };
        let cwd = text_cstring("/work");
        let status = kestrel_remote_lsp_spawn(
            ws,
            program.as_ptr(),
            args_holder.as_ptr(),
            if selector % 5 == 0 {
                std::ptr::null()
            } else {
                cwd.as_ptr()
            },
            env_holder.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
            &mut frame,
            &mut id,
        );
        check_builder(&mut model, status, &frame, id, Bucket::Lsp, "lsp_spawn");
        lsp_id = (status == KestrelStatus::Ok).then_some(id);
    }

    // LSP data/close against the real session and unknown ids.
    unsafe {
        let session = lsp_id.unwrap_or(0);
        let payload = text_cstring(&derived);
        let status = kestrel_remote_lsp_data(ws, session, payload.as_ptr(), &mut frame);
        check_not_panic(status, "lsp_data");
        if lsp_id.is_some() {
            assert_eq!(
                status,
                KestrelStatus::Ok,
                "lsp_data on live session -> {status:?}"
            );
            let bytes = take(&frame);
            let (req, used) = decode::<Request>(&bytes)
                .expect("lsp_data frame decodes")
                .expect("complete");
            assert_eq!(used, bytes.len());
            assert_eq!(req.id(), session);
        } else {
            assert_eq!(
                status,
                KestrelStatus::InvalidArgument,
                "lsp_data unknown session"
            );
            check_zeroed(status, &frame, "lsp_data");
        }
        for unknown in [0u64, u64::MAX] {
            let status = kestrel_remote_lsp_data(ws, unknown, payload.as_ptr(), &mut frame);
            assert_eq!(
                status,
                KestrelStatus::InvalidArgument,
                "lsp_data({unknown})"
            );
            check_zeroed(status, &frame, "lsp_data unknown");
            let status = kestrel_remote_lsp_close(ws, unknown, &mut frame);
            assert_eq!(
                status,
                KestrelStatus::InvalidArgument,
                "lsp_close({unknown})"
            );
            check_zeroed(status, &frame, "lsp_close unknown");
        }
        if lsp_id.is_some() {
            let status = kestrel_remote_lsp_close(ws, session, &mut frame);
            check_not_panic(status, "lsp_close");
            assert_eq!(
                status,
                KestrelStatus::Ok,
                "lsp_close live session -> {status:?}"
            );
            let bytes = take(&frame);
            let (req, _) = decode::<Request>(&bytes)
                .expect("lsp_close frame decodes")
                .expect("complete");
            assert_eq!(req.id(), session);
        }
    }
    model.check_status(ws);

    // ---- Valid Response feeds ------------------------------------
    let pending_ids: Vec<u64> = model.pending.keys().copied().collect();
    let pick_id = |salt: u64| -> u64 {
        match pick_usize(salt) % 4 {
            0 if !pending_ids.is_empty() => pending_ids[pick_usize(salt + 1) % pending_ids.len()],
            1 => 0,
            2 => u64::MAX,
            _ => pick_usize(salt + 2) as u64,
        }
    };
    let text = derived.clone();
    let responses: Vec<Response> = vec![
        Response::Pong {
            id: pick_id(29),
            protocol: (pick_usize(31) % 3) as u32,
            version: text.clone(),
            capabilities: Capabilities {
                exec: selector % 2 == 0,
                pty: selector % 3 == 0,
                lsp: true,
                fs_read: true,
                fs_write: false,
                fs_watch: selector % 5 == 0,
                search: true,
                fs_mutate: selector % 7 == 0,
            },
        },
        Response::Ack { id: pick_id(37) },
        Response::Output {
            id: pick_id(41),
            stream: if selector % 2 == 0 {
                Stream::Stdout
            } else {
                Stream::Stderr
            },
            data: text.clone(),
        },
        Response::Exit {
            id: pick_id(43),
            code: (pick_usize(47) % 512) as i32 - 128,
        },
        Response::Error {
            id: pick_id(53),
            code: [
                ErrorCode::Internal,
                ErrorCode::Cancelled,
                ErrorCode::NotFound,
            ][pick_usize(59) % 3],
            message: text.clone(),
        },
        Response::PtyOpened { id: pick_id(61) },
        Response::PtyOutput {
            id: pick_id(67),
            data: text.clone(),
        },
        Response::LspSpawned { id: pick_id(71) },
        Response::LspData {
            id: pick_id(73),
            data: text.clone(),
        },
        Response::FsReadResult {
            id: pick_id(79),
            path: text.clone(),
            data: text.clone(),
            eof: selector % 2 == 0,
        },
        Response::FsListResult {
            id: pick_id(83),
            path: text.clone(),
            entries: vec![
                FsEntry {
                    name: "main.rs".into(),
                    path: text.clone(),
                    kind: FsKind::File,
                    size: Some(pick_usize(89) as u64),
                    modified_unix_secs: Some((pick_usize(97) % 2_000_000_000) as i64),
                },
                FsEntry {
                    name: "sub".into(),
                    path: text.clone(),
                    kind: FsKind::Symlink,
                    size: None,
                    modified_unix_secs: None,
                },
            ],
        },
        Response::FsStatResult {
            id: pick_id(101),
            stat: FsStat {
                path: text.clone(),
                kind: FsKind::Directory,
                size: None,
                modified_unix_secs: Some(-1),
                readonly: selector % 2 == 0,
            },
        },
        Response::FsWatchEvent {
            id: pick_id(103),
            event: WatchEvent::Renamed {
                from: text.clone(),
                to: text.clone(),
            },
        },
        Response::FsWatchEvent {
            id: pick_id(107),
            event: WatchEvent::Modified { path: text.clone() },
        },
        Response::SearchResult {
            id: pick_id(109),
            hit: SearchHit {
                path: text.clone(),
                line: (pick_usize(113) % 100_000) as u64,
                column: Some((pick_usize(127) % 100_000) as u64),
                text: text.clone(),
            },
        },
    ];
    for (i, response) in responses.iter().enumerate() {
        let framed = encode(response);
        model.feed(ws, &framed, &format!("feed response[{i}]"));
        // Truncated and trailing-byte variants must be rejected
        // untouched (the oracle inside feed asserts exactly that).
        if i % 5 == 0 {
            model.feed(
                ws,
                &framed[..framed.len() - 1],
                &format!("feed truncated[{i}]"),
            );
            let mut trailed = framed.clone();
            trailed.push(0xAB);
            model.feed(ws, &trailed, &format!("feed trailing[{i}]"));
        }
    }

    // A hand-built frame with a derived (possibly unknown) error
    // code string, addressed to a foreign id.
    {
        let code = derived
            .chars()
            .take(12)
            .collect::<String>()
            .replace(['"', '\\'], "");
        let payload = format!(
            "{{\"type\":\"error\",\"id\":{},\"code\":\"{}\",\"message\":\"x\"}}",
            u64::MAX,
            code
        );
        let mut framed = (payload.len() as u32).to_be_bytes().to_vec();
        framed.extend_from_slice(payload.as_bytes());
        model.feed(ws, &framed, "feed raw unknown-code error");
    }

    model.check_status(ws);

    // Drain events; the callback must have seen exactly the
    // consumed stream, each time with well-formed JSON bytes.
    drain_events(ws, model.consumed_events + 1);
    assert_eq!(
        counter.calls, model.consumed_events,
        "event callback calls {} != consumed events {}",
        counter.calls, model.consumed_events
    );
    assert_eq!(
        counter.bad_calls, 0,
        "event callback received malformed bytes"
    );
    unsafe {
        let status = kestrel_remote_set_event_callback(ws, None, std::ptr::null_mut());
        assert_eq!(status, KestrelStatus::Ok);
    }

    // Last error reads back as UTF-8 (content is sticky, only the
    // shape is pinned here).
    unsafe {
        let mut out = KestrelString::EMPTY;
        let status = kestrel_remote_workspace_last_error(ws, &mut out);
        check_not_panic(status, "last_error");
        if status == KestrelStatus::Ok {
            let bytes = take(&out);
            assert!(std::str::from_utf8(&bytes).is_ok(), "last_error not UTF-8");
        } else {
            check_zeroed(status, &out, "last_error");
        }
    }

    // LSP launch plans over derived paths/settings.
    unsafe {
        let mut out = KestrelString::EMPTY;
        let plan_path_text: String = if selector % 4 == 0 {
            "/work/app/src/main.rs".to_string()
        } else if selector % 4 == 1 {
            format!("{}.java", derived)
        } else if selector % 4 == 2 {
            derived.clone()
        } else {
            "x.unknown-ext".to_string()
        };
        let plan_path = text_cstring(&plan_path_text);
        let root = text_cstring("/work");
        let root_ptr = if selector % 3 == 0 {
            std::ptr::null()
        } else {
            root.as_ptr()
        };
        let status = kestrel_lsp_launch_plan(plan_path.as_ptr(), root_ptr, &mut out);
        check_not_panic(status, "launch_plan");
        if status == KestrelStatus::Ok {
            let plan = take_json(&out, "launch_plan");
            assert!(
                plan.is_null() || plan["server_id"].is_string(),
                "launch plan shape: {plan}"
            );
        } else {
            check_zeroed(status, &out, "launch_plan");
        }
        let settings = text_cstring(&derived);
        let status = kestrel_lsp_launch_plan_with_settings(
            plan_path.as_ptr(),
            root_ptr,
            settings.as_ptr(),
            &mut out,
        );
        check_not_panic(status, "launch_plan_with_settings");
        if status == KestrelStatus::Ok {
            let plan = take_json(&out, "launch_plan_with_settings");
            assert!(
                plan.is_null() || plan["server_id"].is_string(),
                "plan shape: {plan}"
            );
        } else {
            assert_eq!(
                status,
                KestrelStatus::InvalidArgument,
                "bad settings -> {status:?}"
            );
            check_zeroed(status, &out, "launch_plan_with_settings");
        }
        assert_eq!(
            kestrel_lsp_launch_plan(plan_path.as_ptr(), root_ptr, std::ptr::null_mut()),
            KestrelStatus::InvalidArgument
        );
    }

    assert_eq!(
        unsafe { kestrel_remote_workspace_close(ws) },
        KestrelStatus::Ok
    );
});
