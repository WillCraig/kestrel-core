//! Remote filesystem, watching and search (issue #49).
//!
//! Two halves share the one protocol message set from
//! `kestrel-remote-proto` (the v1 operations plus, since protocol v2 /
//! issue #515, the filesystem mutations below):
//!
//! * **Daemon side** — [`DaemonFs`] answers the `Fs*` and `Search`
//!   requests. Every path is resolved against the daemon's configured
//!   roots and anything escaping them (lexically, or through a symlink)
//!   is refused with [`ErrorCode::Forbidden`], so a compromised or buggy
//!   client can never read, write, watch or search outside the roots
//!   the operator configured (ARCHITECTURE.md, "Security"). Watching is
//!   delegated to the `notify` crate (inotify/FSEvents/…); its events
//!   are translated to protocol `FsWatchEvent`s and forwarded as they
//!   arrive. Search runs the `kestrel-search` engine on the host and
//!   streams hits back, one `SearchResult` per matched line.
//! * **Client side** — [`RemoteFs`] implements
//!   `kestrel_project::fs::Fs` over a blocking [`RemoteLink`], so editor
//!   code written against the local filesystem works unchanged for a
//!   remote project. [`PipeLink`] is the demultiplexing link: one
//!   inbound stream is routed by request id to the caller waiting on it
//!   (unary calls and long-lived streams share the channel, exactly as
//!   the protocol intends). [`in_process_link`] wires a [`DaemonFs`] to
//!   a [`PipeLink`] over in-memory pipes for tests and embedding; the
//!   daemon binary uses the same [`DaemonFs`] over real stdio pipes.
//!
//! Protocol-v1 limits, by design of the merged protocol (new message
//! variants are not additive within a major — see the
//! `kestrel-remote-proto` versioning rules):
//!
//! * File contents are text: a read of non-UTF-8 bytes and a write of
//!   non-UTF-8 bytes fail rather than corrupting data silently.
//! * `create_dir_all` / `rename` / `remove` (and the client-only
//!   [`RemoteFs::copy`]) ride the protocol-v2 mutations `FsCreateDir` /
//!   `FsRename` / `FsRemove` / `FsCopy` (issue #515): they require a
//!   session negotiated at protocol ≥ 2 with the `FsMutate` capability,
//!   both of which the daemon enforces before dispatch. Against a
//!   protocol-v1 daemon/session they fail instead of pretending over a
//!   channel that cannot express them — a v1 client simply never sends
//!   them, and keeps working unchanged. `FsCopy` is the one genuinely
//!   new capability beyond the [`Fs`] trait: it duplicates a file
//!   host-side (byte-exact, binary-safe) so the "new day" template
//!   gesture never ships the file to the iPad and back.
//! * `FsStat` does not follow symlinks (per the protocol), so
//!   [`RemoteFs::metadata`] resolves a symlink with one follow-up list
//!   probe to honour the [`Fs`] trait's "symlinks followed" contract.
//! * A watch must name a path that exists when it is registered
//!   (`notify` cannot watch a nonexistent path); [`LocalFs`] tolerates
//!   watching a not-yet-created path and reports its creation.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fmt;
use std::io::{self, Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, UNIX_EPOCH};

use crate::exec::ExecManager;
use kestrel_project::fs::{
    DirEntry as ProjectDirEntry, Fs, FsError, FsErrorKind, FsFuture, Metadata as ProjectMetadata,
    WatchEvent as ProjectWatchEvent, WatchEventKind, WatchStream,
};
use kestrel_remote_proto::{
    ErrorCode, FsEntry, FsKind, FsStat as ProtoFsStat, Request, Response, SearchHit,
    WatchEvent as ProtoWatchEvent,
};
use kestrel_search::project::{
    search_with_sink, CancellationToken, CaseSensitivity, PatternKind, SearchError, SearchMatch,
    SearchOptions,
};
use notify::event::{ModifyKind, RenameMode};
use notify::{Event as NotifyEvent, EventKind as NotifyEventKind, RecursiveMode, Watcher};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

/// One in-flight daemon error: the wire code plus the human message.
type DaemonResult<T> = Result<T, (ErrorCode, String)>;

/// Largest single read slice a daemon will frame for one `FsRead`.
/// Bigger asks are refused so a single request can never build a frame
/// the peer's decoder rejects; [`RemoteFs`] chunks reads well under it.
const MAX_READ_SLICE: usize = 8 * 1024 * 1024;

/// Chunk size [`RemoteFs`] reads remote files in.
const READ_CHUNK: usize = 1024 * 1024;

/// File-name prefix of the daemon's atomic-write temp files. Watch
/// translation drops events for these names, mirroring `LocalFs`:
/// a poll (or OS event) landing mid-save must not surface the temp file
/// as a spurious creation; the rename onto the target is the event.
const ATOMIC_TEMP_PREFIX: &str = ".kestrel-tmp-";

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Builds a unique sibling temp file name for the daemon's atomic
/// writes, truncated so the whole name stays within 200 bytes
/// (issue #505, mirroring `LocalFs`): appending a long filename
/// verbatim pushed past the 255-byte `NAME_MAX` and made such files
/// unwritable. Uniqueness comes from pid+counter; the filename
/// component is diagnostic (and watch translation keys on the
/// prefix, which truncation never touches).
fn atomic_temp_name(file_name: &OsString) -> String {
    let mut name = format!(
        "{ATOMIC_TEMP_PREFIX}{}-{}-{}",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed),
        file_name.to_string_lossy()
    );
    if name.len() > 200 {
        let mut end = 200;
        while !name.is_char_boundary(end) {
            end -= 1;
        }
        name.truncate(end);
    }
    name
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

/// Sends one frame on the daemon's bounded output channel, polling while
/// it is full (backpressure) and giving up only once the receiver is
/// gone. Returns `false` in that case. Polling `try_send` is the stable
/// std equivalent of a timed blocking send.
fn send_response(tx: &SyncSender<Response>, mut resp: Response) -> bool {
    loop {
        match tx.try_send(resp) {
            Ok(()) => return true,
            Err(TrySendError::Full(back)) => {
                resp = back;
                thread::sleep(Duration::from_millis(1));
            }
            Err(TrySendError::Disconnected(_)) => return false,
        }
    }
}

/// The terminal `Error` response for a failed request.
fn error_response(id: u64, code: ErrorCode, message: impl Into<String>) -> Response {
    Response::Error {
        id,
        code,
        message: message.into(),
    }
}

/// Maps an I/O error kind onto the closest protocol code.
fn io_error_code(error: &io::Error) -> ErrorCode {
    match error.kind() {
        io::ErrorKind::NotFound => ErrorCode::NotFound,
        io::ErrorKind::PermissionDenied => ErrorCode::Forbidden,
        io::ErrorKind::InvalidInput => ErrorCode::InvalidInput,
        _ => ErrorCode::Io,
    }
}

/// Maps an I/O error from a protocol-v2 mutation (`FsCopy`/`FsRename`/
/// `FsCreateDir`/`FsRemove`) onto its `(code, message)` pair.
///
/// Unlike [`io_error_code`], permission failures keep their precise
/// v2 [`ErrorCode::PermissionDenied`] (v1 keeps reporting them as
/// `Forbidden`, its only such code), and the directory-shaped kinds
/// become `InvalidInput` with the same lowercase phrasing the client
/// mapper already recognises ("path is a directory", …) instead of
/// depending on the host OS's error text, which differs in capitalisation
/// and wording between Linux and macOS.
fn io_error_parts_v2(error: &io::Error) -> (ErrorCode, String) {
    match error.kind() {
        io::ErrorKind::NotFound => (ErrorCode::NotFound, error.to_string()),
        io::ErrorKind::PermissionDenied => (
            ErrorCode::PermissionDenied,
            format!("permission denied: {error}"),
        ),
        io::ErrorKind::AlreadyExists => {
            (ErrorCode::AlreadyExists, format!("already exists: {error}"))
        }
        io::ErrorKind::IsADirectory => (ErrorCode::InvalidInput, "path is a directory".to_string()),
        io::ErrorKind::NotADirectory => (
            ErrorCode::InvalidInput,
            "path is not a directory".to_string(),
        ),
        io::ErrorKind::DirectoryNotEmpty => (
            ErrorCode::InvalidInput,
            "directory is not empty".to_string(),
        ),
        io::ErrorKind::InvalidInput => (ErrorCode::InvalidInput, error.to_string()),
        _ => (ErrorCode::Io, error.to_string()),
    }
}

fn io_error_response_v2(id: u64, error: &io::Error) -> Response {
    let (code, message) = io_error_parts_v2(error);
    error_response(id, code, message)
}

/// Lexically normalises a path: `.` dropped, `..` pops one component
/// (clamped at the filesystem root). No filesystem access.
fn normalize_absolute(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::RootDir => out.push("/"),
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(name) => out.push(name),
        }
    }
    if out.as_os_str().is_empty() {
        out.push("/");
    }
    out
}

/// Last-modification time as Unix seconds, when the platform reports one.
fn modified_unix_secs(metadata: &std::fs::Metadata) -> Option<i64> {
    let seconds = metadata.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    i64::try_from(seconds.as_secs()).ok()
}

/// Unix permission bits of `metadata`, where the platform exposes them.
#[cfg(unix)]
fn mode_of(metadata: &std::fs::Metadata) -> u32 {
    metadata.permissions().mode() & 0o7777
}

/// Best-effort fsync of a directory (issue #648, mirroring
/// `LocalFs`): makes a namespace change (created/removed/renamed
/// entry) durable against power loss. Errors are ignored, exactly
/// like `write_atomic`'s post-rename sync — the operation itself
/// has already succeeded and durability must not flip it to a
/// reported failure.
#[cfg(unix)]
fn sync_dir(path: &Path) {
    if let Ok(dir) = std::fs::File::open(path) {
        let _ = dir.sync_all();
    }
}

#[cfg(not(unix))]
fn sync_dir(_path: &Path) {}

/// Best-effort fsync of a regular file's contents (issue #733):
/// the copy path Acks after `fs::copy`, and without this a power
/// loss could bring back an empty/torn destination — only its
/// directory entry was synced (#648). Errors ignored, like
/// `sync_dir`.
fn sync_file(path: &Path) {
    if let Ok(file) = std::fs::File::open(path) {
        let _ = file.sync_all();
    }
}

/// Directories a `create_dir_all` of `path` would create, deepest
/// first, plus the pre-existing ancestor that will name them
/// (issue #648). Empty-ish (just `path` itself) when `path`
/// already exists as a directory.
fn created_dirs_to_sync(path: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut cursor = path.to_path_buf();
    loop {
        if cursor.is_dir() {
            dirs.push(cursor);
            return dirs;
        }
        match cursor.parent() {
            Some(parent) => {
                dirs.push(cursor.clone());
                cursor = parent.to_path_buf();
            }
            None => return dirs,
        }
    }
}

/// Whether `path`'s final component is one of the daemon's own
/// atomic-save temp files (see [`ATOMIC_TEMP_PREFIX`]).
fn is_temp_name(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name.to_string_lossy().starts_with(ATOMIC_TEMP_PREFIX))
}

// ---------------------------------------------------------------------------
// Daemon side: DaemonFs
// ---------------------------------------------------------------------------

/// A live `notify` watch registered with a [`DaemonFs`]. Dropping it
/// (removing it from the registry) ends the OS watch.
struct WatchHandle {
    // Held only to keep the OS watch alive; dropping the handle (on
    // cancel/shutdown/replace) is what ends the watch.
    _watcher: notify::RecommendedWatcher,
}

/// The daemon-side filesystem service: rooted `Fs*` handlers, `notify`
/// watching and host-side search.
///
/// One `DaemonFs` serves one daemon process. Unary requests
/// (`FsRead`/`FsWrite`/`FsList`/`FsStat`) are answered synchronously on
/// the caller's thread; `FsWatch` subscriptions and `Search` streams
/// run on their own threads and report through the same bounded output
/// channel the PTY manager uses. [`DaemonFs::handle`] returns whether
/// the request was consumed; anything else (exec, PTY, LSP, …) is left
/// for the caller's other dispatch, exactly like `PtyManager::handle`.
pub struct DaemonFs {
    roots: Vec<PathBuf>,
    searches: Arc<Mutex<HashMap<u64, CancellationToken>>>,
    watches: Arc<Mutex<HashMap<u64, WatchHandle>>>,
}

impl DaemonFs {
    /// Creates the service rooted at `roots`. Each root must exist
    /// (it is canonicalised, so symlinked prefixes and macOS alias
    /// paths all compare equal afterwards); at least one root is
    /// required — a daemon with no roots serves no filesystem at all.
    ///
    /// ```
    /// use kestrel_remote::DaemonFs;
    /// use std::path::Path;
    ///
    /// let fs = DaemonFs::new([std::env::temp_dir()]).unwrap();
    /// assert!(fs.roots().len() == 1);
    /// let inside = fs.resolve(&std::env::temp_dir().to_string_lossy()).unwrap();
    /// assert!(inside.starts_with(&fs.roots()[0]));
    /// let _ = Path::new("/definitely/outside/the/root");
    /// assert!(fs.resolve("/definitely/outside/the/root").is_err());
    /// ```
    pub fn new<I, S>(roots: I) -> io::Result<Self>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<Path>,
    {
        let mut canonical_roots: Vec<PathBuf> = Vec::new();
        for root in roots {
            let canonical = root.as_ref().canonicalize()?;
            if !canonical_roots.contains(&canonical) {
                canonical_roots.push(canonical);
            }
        }
        if canonical_roots.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "at least one filesystem root is required",
            ));
        }
        Ok(DaemonFs {
            roots: canonical_roots,
            searches: Arc::new(Mutex::new(HashMap::new())),
            watches: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    /// The canonical roots every served path is confined to.
    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    /// Resolves a client-supplied path against the configured roots.
    ///
    /// Absolute paths must fall under a root; relative paths are taken
    /// relative to the first root that contains them. `.`/`..` are
    /// normalised lexically first, then containment is decided on the
    /// canonical form of its longest existing ancestor, so a symlink
    /// inside a root cannot smuggle a path outside it (while alias
    /// prefixes like macOS `/var` still resolve under their canonical
    /// root). The lexically normalised candidate is returned. Anything
    /// that lands outside every root fails with
    /// [`ErrorCode::Forbidden`].
    pub fn resolve(&self, raw_path: &str) -> DaemonResult<PathBuf> {
        resolve_in_roots(&self.roots, raw_path)
    }

    /// Handles one request if it is an `Fs*`/`Search`/`Cancel`-for-ours
    /// message, sending responses on `tx`; returns whether it was
    /// consumed. `Cancel` is the exception: a watch/search target is
    /// cancelled here but `false` is still returned so the caller sends
    /// the `Ack` under Cancel's own id (the cancelled stream ends with
    /// its own terminal `Error`, per the protocol).
    pub fn handle(&self, req: &Request, tx: &SyncSender<Response>) -> bool {
        match req {
            Request::FsRead {
                id,
                path,
                offset,
                max_bytes,
            } => {
                send_response(tx, self.read_response(*id, path, *offset, *max_bytes));
                true
            }
            Request::FsWrite {
                id,
                path,
                data,
                atomic,
            } => {
                send_response(tx, self.write_response(*id, path, data, *atomic));
                true
            }
            Request::FsList {
                id,
                path,
                include_hidden,
            } => {
                send_response(tx, self.list_response(*id, path, *include_hidden));
                true
            }
            Request::FsStat { id, path } => {
                send_response(tx, self.stat_response(*id, path));
                true
            }
            // Protocol-v2 mutations (issue #515). The binary's dispatch
            // loop refuses these on a session negotiated below protocol
            // 2 or without `FsMutate` before they reach here; direct
            // `DaemonFs::handle` callers (tests, embedding) get the
            // operations themselves.
            Request::FsCopy {
                id,
                path,
                to,
                overwrite,
            } => {
                send_response(tx, self.copy_response(*id, path, to, *overwrite));
                true
            }
            Request::FsRename {
                id,
                path,
                to,
                overwrite,
            } => {
                send_response(tx, self.rename_response(*id, path, to, *overwrite));
                true
            }
            Request::FsCreateDir { id, path, all } => {
                send_response(tx, self.create_dir_response(*id, path, *all));
                true
            }
            Request::FsRemove { id, path } => {
                send_response(tx, self.remove_response(*id, path));
                true
            }
            Request::FsWatch {
                id,
                path,
                recursive,
            } => {
                let resp = match self.start_watch(*id, path, *recursive, tx) {
                    Ok(()) => return true,
                    Err((code, message)) => error_response(*id, code, message),
                };
                send_response(tx, resp);
                true
            }
            Request::Search {
                id,
                root,
                pattern,
                regex,
                case_sensitive,
                glob,
                max_results,
            } => {
                let resp = match self.start_search(
                    *id,
                    root,
                    pattern,
                    *regex,
                    *case_sensitive,
                    glob.as_deref(),
                    *max_results,
                    tx,
                ) {
                    Ok(()) => return true,
                    Err((code, message)) => error_response(*id, code, message),
                };
                send_response(tx, resp);
                true
            }
            Request::Cancel { target, .. } => {
                self.cancel(*target, tx);
                false
            }
            _ => false,
        }
    }

    /// Cancels a watch or search this service owns: the stream then ends
    /// with `Error { code: cancelled }`. Returns whether `target` was
    /// one of ours. Unknown or finished ids are a no-op (the caller
    /// still acks the `Cancel`).
    pub fn cancel(&self, target: u64, tx: &SyncSender<Response>) -> bool {
        if let Some(token) = lock_map(&self.searches).remove(&target) {
            token.cancel();
            return true;
        }
        if lock_map(&self.watches).remove(&target).is_some() {
            // The watcher was dropped with the handle above, so no more
            // events can race the terminal frame.
            send_response(
                tx,
                error_response(target, ErrorCode::Cancelled, "watch cancelled"),
            );
            return true;
        }
        false
    }

    /// Ends every watch (with `Exit { code: 0 }`) and cancels every
    /// search (its thread sends the `Cancelled` terminal). Called by
    /// the binary as stdin reaches EOF, alongside PTY shutdown.
    pub fn shutdown(&self, tx: &SyncSender<Response>) {
        let searches = std::mem::take(&mut *lock_map(&self.searches));
        for token in searches.values() {
            token.cancel();
        }
        let watches = std::mem::take(&mut *lock_map(&self.watches));
        for id in watches.keys() {
            send_response(tx, Response::Exit { id: *id, code: 0 });
        }
        // `watches` (and its watchers) drop here, ending the OS watches.
    }

    fn read_response(
        &self,
        id: u64,
        raw_path: &str,
        offset: Option<u64>,
        max_bytes: Option<usize>,
    ) -> Response {
        let resolved = match self.resolve(raw_path) {
            Ok(resolved) => resolved,
            Err((code, message)) => return error_response(id, code, message),
        };
        let metadata = match std::fs::metadata(&resolved) {
            Ok(metadata) => metadata,
            Err(error) => {
                return error_response(id, io_error_code(&error), error.to_string());
            }
        };
        if metadata.is_dir() {
            return error_response(
                id,
                ErrorCode::InvalidInput,
                format!("path is a directory: {raw_path}"),
            );
        }
        if !metadata.is_file() {
            // Refuse before `File::open` (issue #653): opening a
            // FIFO blocks until a writer appears, wedging this
            // handler thread; `LocalFs::read` refuses the same way
            // (issue #651).
            return error_response(
                id,
                ErrorCode::InvalidInput,
                format!("path is not a regular file: {raw_path}"),
            );
        }
        // Serve only the requested slice (seek + read_exact) rather
        // than loading the whole file to slice it — and check the
        // slice bound BEFORE allocating. Edges are then moved to
        // UTF-8 char boundaries: protocol v1 carries text only, and
        // a chunk edge landing mid-character would make the slice
        // undecodable even for a valid UTF-8 file. Shrinking the
        // end is safe for chunked readers (their next offset is
        // start + data.len(), the boundary just served); a leading
        // partial char is skipped over its continuation bytes.
        let file_len = metadata.len() as usize;
        let requested_start = usize::try_from(offset.unwrap_or(0))
            .unwrap_or(usize::MAX)
            .min(file_len);
        let requested_end = match max_bytes {
            Some(max) => requested_start.saturating_add(max).min(file_len),
            None => file_len,
        };
        if requested_end - requested_start > MAX_READ_SLICE {
            return error_response(
                id,
                ErrorCode::InvalidInput,
                format!(
                    "read slice of {} bytes is too large; chunk with offset/max_bytes",
                    requested_end - requested_start
                ),
            );
        }
        let mut file = match std::fs::File::open(&resolved) {
            Ok(file) => file,
            Err(error) => {
                return error_response(id, io_error_code(&error), error.to_string());
            }
        };
        let mut bytes = vec![0u8; requested_end - requested_start];
        if !bytes.is_empty() {
            if let Err(error) = file.seek(SeekFrom::Start(requested_start as u64)) {
                return error_response(id, io_error_code(&error), error.to_string());
            }
            if let Err(error) = file.read_exact(&mut bytes) {
                return error_response(id, io_error_code(&error), error.to_string());
            }
        }
        // Skip a leading partial character (requested offset landed
        // mid-char): continuation bytes have no leading bits set
        // pattern 10xx_xxxx.
        let leading_skip = bytes.iter().take_while(|b| **b & 0xC0 == 0x80).count();
        let slice = &bytes[leading_skip..];
        let data = match std::str::from_utf8(slice) {
            Ok(text) => text.to_string(),
            Err(error) if error.error_len().is_none() => {
                // Incomplete trailing char (chunk edge cut it):
                // serve up to the last complete char; the next
                // chunk starts at its first byte.
                std::str::from_utf8(&slice[..error.valid_up_to()])
                    .expect("valid_up_to is a char boundary")
                    .to_string()
            }
            Err(_) => {
                return error_response(
                    id,
                    ErrorCode::InvalidInput,
                    format!("file is not valid UTF-8 (protocol v1 carries text only): {raw_path}"),
                );
            }
        };
        let served_end = requested_start + leading_skip + data.len();
        if data.is_empty() && served_end < file_len {
            // The whole window was one partial character (tiny
            // max_bytes mid-char): report it instead of looping a
            // chunked reader on empty non-EOF reads.
            return error_response(
                id,
                ErrorCode::InvalidInput,
                format!(
                    "read window at offset {requested_start} contains no complete character; increase max_bytes: {raw_path}"
                ),
            );
        }
        Response::FsReadResult {
            id,
            path: raw_path.to_string(),
            eof: served_end == file_len,
            data,
        }
    }

    fn write_response(&self, id: u64, raw_path: &str, data: &str, atomic: bool) -> Response {
        let resolved = match self.resolve(raw_path) {
            Ok(resolved) => resolved,
            Err((code, message)) => return error_response(id, code, message),
        };
        if let Ok(metadata) = std::fs::metadata(&resolved) {
            if metadata.is_dir() {
                return error_response(
                    id,
                    ErrorCode::InvalidInput,
                    format!("path is a directory: {raw_path}"),
                );
            }
            if !metadata.is_file() {
                // Refuse FIFO/socket/device targets for both write
                // flavours (issue #653): the atomic path would
                // rename-replace the node, the plain `fs::write`
                // path would block opening it.
                return error_response(
                    id,
                    ErrorCode::InvalidInput,
                    format!("path is not a regular file: {raw_path}"),
                );
            }
        }
        let parent = match resolved.parent() {
            Some(parent) => parent.to_path_buf(),
            None => {
                return error_response(
                    id,
                    ErrorCode::InvalidInput,
                    format!("path has no parent directory: {raw_path}"),
                );
            }
        };
        match std::fs::metadata(&parent) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                return error_response(
                    id,
                    ErrorCode::InvalidInput,
                    format!("parent is not a directory: {raw_path}"),
                );
            }
            Err(error) => {
                return error_response(id, io_error_code(&error), error.to_string());
            }
        }
        let result = if atomic {
            // Parity with LocalFs (issue #568): a live symlink is
            // written *through* (the rename lands on its contained
            // target, link preserved), and a dangling symlink is
            // refused instead of being replaced by a regular file.
            match atomic_write_target(&self.roots, &resolved, raw_path) {
                Ok(target) => write_atomic(&target, data.as_bytes()),
                Err((code, message)) => return error_response(id, code, message),
            }
        } else {
            // Same target resolution as the atomic path (issue
            // #717): write through a live in-root symlink to its
            // canonical target (re-checked against the roots, so a
            // link swapped in after `resolve` cannot smuggle the
            // write outside), but refuse a dangling final symlink
            // instead of following it and creating its (possibly
            // outside-root) target. Same read-only refusal as the
            // atomic path (issue #562): as root, std::fs::write
            // would happily truncate a chmod-w file.
            match atomic_write_target(&self.roots, &resolved, raw_path) {
                Ok(target) => refuse_if_readonly(&target)
                    .and_then(|()| std::fs::write(&target, data.as_bytes())),
                Err((code, message)) => return error_response(id, code, message),
            }
        };
        match result {
            Ok(()) => Response::Ack { id },
            Err(error) => error_response(id, io_error_code(&error), error.to_string()),
        }
    }

    fn list_response(&self, id: u64, raw_path: &str, include_hidden: bool) -> Response {
        let resolved = match self.resolve(raw_path) {
            Ok(resolved) => resolved,
            Err((code, message)) => return error_response(id, code, message),
        };
        match std::fs::metadata(&resolved) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                return error_response(
                    id,
                    ErrorCode::InvalidInput,
                    format!("path is not a directory: {raw_path}"),
                );
            }
            Err(error) => {
                return error_response(id, io_error_code(&error), error.to_string());
            }
        }
        let reader = match std::fs::read_dir(&resolved) {
            Ok(reader) => reader,
            Err(error) => {
                return error_response(id, io_error_code(&error), error.to_string());
            }
        };
        let mut entries = Vec::new();
        for entry in reader {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    return error_response(id, io_error_code(&error), error.to_string());
                }
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            if !include_hidden && name.starts_with('.') {
                continue;
            }
            let file_type = match entry.file_type() {
                Ok(file_type) => file_type,
                Err(error) => {
                    return error_response(id, io_error_code(&error), error.to_string());
                }
            };
            let kind = if file_type.is_symlink() {
                FsKind::Symlink
            } else if file_type.is_dir() {
                FsKind::Directory
            } else if file_type.is_file() {
                FsKind::File
            } else {
                FsKind::Other
            };
            let metadata = entry.metadata().ok();
            let size = match kind {
                FsKind::File | FsKind::Symlink => metadata.as_ref().map(|md| md.len()),
                FsKind::Directory | FsKind::Other => None,
            };
            entries.push(FsEntry {
                path: entry.path().to_string_lossy().into_owned(),
                modified_unix_secs: metadata.as_ref().and_then(modified_unix_secs),
                name,
                kind,
                size,
            });
        }
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        Response::FsListResult {
            id,
            path: raw_path.to_string(),
            entries,
        }
    }

    fn stat_response(&self, id: u64, raw_path: &str) -> Response {
        let resolved = match self.resolve(raw_path) {
            Ok(resolved) => resolved,
            Err((code, message)) => return error_response(id, code, message),
        };
        // symlink_metadata: the protocol stats without following links.
        let metadata = match std::fs::symlink_metadata(&resolved) {
            Ok(metadata) => metadata,
            Err(error) => {
                return error_response(id, io_error_code(&error), error.to_string());
            }
        };
        let file_type = metadata.file_type();
        let kind = if file_type.is_symlink() {
            FsKind::Symlink
        } else if file_type.is_dir() {
            FsKind::Directory
        } else if file_type.is_file() {
            FsKind::File
        } else {
            FsKind::Other
        };
        let size = match kind {
            FsKind::File | FsKind::Symlink => Some(metadata.len()),
            FsKind::Directory | FsKind::Other => None,
        };
        #[cfg(unix)]
        let readonly = metadata.permissions().mode() & 0o222 == 0;
        #[cfg(not(unix))]
        let readonly = metadata.permissions().readonly();
        Response::FsStatResult {
            id,
            stat: ProtoFsStat {
                path: raw_path.to_string(),
                kind,
                size,
                modified_unix_secs: modified_unix_secs(&metadata),
                readonly,
            },
        }
    }

    /// Whether `resolved` is one of the served roots itself (compared
    /// on canonical forms so alias spellings of a root also count).
    fn is_root(&self, resolved: &Path) -> bool {
        match canonical_form(resolved) {
            Some(canonical) => self.roots.contains(&canonical),
            None => self.roots.contains(&resolved.to_path_buf()),
        }
    }

    /// Shared destination-parent check for the v2 mutations: the parent
    /// must exist and be a directory (mutations never create parents
    /// implicitly — `FsCreateDir` is the explicit operation for that).
    fn parent_error(&self, id: u64, resolved: &Path, raw_path: &str) -> Option<Response> {
        let parent = resolved.parent()?;
        match std::fs::metadata(parent) {
            Ok(metadata) if metadata.is_dir() => None,
            Ok(_) => Some(error_response(
                id,
                ErrorCode::InvalidInput,
                format!("parent is not a directory: {raw_path}"),
            )),
            Err(error) => Some(io_error_response_v2(id, &error)),
        }
    }

    fn copy_response(&self, id: u64, raw_from: &str, raw_to: &str, overwrite: bool) -> Response {
        let from = match self.resolve(raw_from) {
            Ok(resolved) => resolved,
            Err((code, message)) => return error_response(id, code, message),
        };
        let to = match self.resolve(raw_to) {
            Ok(resolved) => resolved,
            Err((code, message)) => return error_response(id, code, message),
        };
        if from == to {
            return error_response(
                id,
                ErrorCode::InvalidInput,
                format!("source and destination are the same path: {raw_from}"),
            );
        }
        // The source must be an existing regular file. `metadata`
        // follows a symlink source (its target's bytes are copied);
        // directories are refused: moving a tree is `FsRename`'s job.
        let source = match std::fs::metadata(&from) {
            Ok(metadata) => metadata,
            Err(error) => return io_error_response_v2(id, &error),
        };
        if source.is_dir() {
            return error_response(
                id,
                ErrorCode::InvalidInput,
                format!("copy source is a directory: {raw_from}"),
            );
        }
        if !source.is_file() {
            return error_response(
                id,
                ErrorCode::InvalidInput,
                format!("copy source is not a regular file: {raw_from}"),
            );
        }
        match std::fs::symlink_metadata(&to) {
            Ok(_) => {
                if std::fs::metadata(&to).is_ok_and(|md| md.is_dir()) {
                    return error_response(
                        id,
                        ErrorCode::InvalidInput,
                        format!("destination is a directory: {raw_to}"),
                    );
                }
                if !overwrite {
                    return error_response(
                        id,
                        ErrorCode::AlreadyExists,
                        format!("destination already exists: {raw_to}"),
                    );
                }
                // Refuse an alias of the source as destination
                // (issue #733): the lexical `from == to` check above
                // misses a destination that is a symlink to — or a
                // hardlink of — the source, and `fs::copy` would
                // truncate the shared inode before reading it,
                // emptying the source and still Acking. Checked
                // before the dangling/non-regular/read-only refusals
                // below so an alias is named as such (a dangling
                // link's followed metadata fails, so it falls
                // through to its own refusal; a distinct
                // non-regular or read-only destination likewise).
                if same_existing_file(&source, &from, &to) {
                    return error_response(
                        id,
                        ErrorCode::InvalidInput,
                        format!("source and destination are the same file: {raw_from}"),
                    );
                }
                // Overwriting a dangling symlink must refuse
                // (issue #717): std::fs::copy would follow the
                // link and create its target, possibly outside
                // the roots — the plain-write analogue of the
                // atomic path's #568 refusal.
                if refuse_dangling_symlink(&to).is_err() {
                    return error_response(
                        id,
                        ErrorCode::InvalidInput,
                        format!("destination is a dangling symlink: {raw_to}"),
                    );
                }
                // A non-regular destination (FIFO/socket/device)
                // refuses instead of blocking in fs::copy's open,
                // and a read-only destination gets the write
                // paths' #562 refusal (fs::copy would truncate it
                // when the daemon runs as root).
                if std::fs::metadata(&to).is_ok_and(|md| !md.is_file()) {
                    return error_response(
                        id,
                        ErrorCode::InvalidInput,
                        format!("destination is not a regular file: {raw_to}"),
                    );
                }
                if let Err(error) = refuse_if_readonly(&to) {
                    return io_error_response_v2(id, &error);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return io_error_response_v2(id, &error),
        }
        if let Some(error) = self.parent_error(id, &to, raw_to) {
            return error;
        }
        // `fs::copy` is byte-exact (binary-safe) and truncates an
        // existing destination, keeping its permissions; a read-only
        // destination fails with PermissionDenied for non-root users.
        match std::fs::copy(&from, &to) {
            Ok(_) => {
                // Issues #648/#733: sync the destination file, then
                // its parent directory, so an Acked copy is
                // crash-durable (contents and entry alike).
                sync_file(&to);
                if let Some(parent) = to.parent() {
                    sync_dir(parent);
                }
                Response::Ack { id }
            }
            Err(error) => io_error_response_v2(id, &error),
        }
    }

    fn rename_response(&self, id: u64, raw_from: &str, raw_to: &str, overwrite: bool) -> Response {
        let from = match self.resolve(raw_from) {
            Ok(resolved) => resolved,
            Err((code, message)) => return error_response(id, code, message),
        };
        let to = match self.resolve(raw_to) {
            Ok(resolved) => resolved,
            Err((code, message)) => return error_response(id, code, message),
        };
        if self.is_root(&from) || self.is_root(&to) {
            return error_response(
                id,
                ErrorCode::InvalidInput,
                "cannot rename the root directory".to_string(),
            );
        }
        // Renaming a path onto itself is a no-op success when it
        // exists (mirroring `LocalFs::rename`), NotFound otherwise.
        if from == to {
            return match std::fs::symlink_metadata(&from) {
                Ok(_) => Response::Ack { id },
                Err(error) => io_error_response_v2(id, &error),
            };
        }
        let source = match std::fs::symlink_metadata(&from) {
            Ok(metadata) => metadata,
            Err(error) => return io_error_response_v2(id, &error),
        };
        let source_is_dir = source.is_dir();
        if source_is_dir && to.starts_with(&from) {
            return error_response(
                id,
                ErrorCode::InvalidInput,
                format!("cannot move a directory into itself: {raw_to}"),
            );
        }
        if let Some(error) = self.parent_error(id, &to, raw_to) {
            return error;
        }
        match std::fs::symlink_metadata(&to) {
            Ok(dest) => {
                if !overwrite {
                    return error_response(
                        id,
                        ErrorCode::AlreadyExists,
                        format!("destination already exists: {raw_to}"),
                    );
                }
                // Overwrite follows the usual rename kind rules,
                // decided lstat-wise here so the outcome does not
                // depend on platform `rename(2)` error texts.
                let dest_is_dir = dest.is_dir();
                match (source_is_dir, dest_is_dir) {
                    (false, true) => {
                        return error_response(
                            id,
                            ErrorCode::InvalidInput,
                            format!("destination is a directory: {raw_to}"),
                        );
                    }
                    (true, false) => {
                        return error_response(
                            id,
                            ErrorCode::InvalidInput,
                            format!("destination is not a directory: {raw_to}"),
                        );
                    }
                    (true, true) => {
                        let non_empty = std::fs::read_dir(&to)
                            .map(|mut entries| {
                                entries.next().transpose().is_ok_and(|e| e.is_some())
                            })
                            .unwrap_or(false);
                        if non_empty {
                            return error_response(
                                id,
                                ErrorCode::InvalidInput,
                                format!("destination directory is not empty: {raw_to}"),
                            );
                        }
                    }
                    _ => {}
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return io_error_response_v2(id, &error),
        }
        match std::fs::rename(&from, &to) {
            Ok(()) => {
                // Issue #648: sync both parents so the move itself
                // (both entries) is crash-durable.
                if let Some(parent) = from.parent() {
                    sync_dir(parent);
                }
                if let Some(parent) = to.parent() {
                    if Some(parent) != from.parent() {
                        sync_dir(parent);
                    }
                }
                Response::Ack { id }
            }
            Err(error) => io_error_response_v2(id, &error),
        }
    }

    fn create_dir_response(&self, id: u64, raw_path: &str, all: bool) -> Response {
        let resolved = match self.resolve(raw_path) {
            Ok(resolved) => resolved,
            Err((code, message)) => return error_response(id, code, message),
        };
        if all {
            // `mkdir -p`: an existing directory is success, an existing
            // non-directory is the failure worth naming precisely.
            if let Ok(metadata) = std::fs::metadata(&resolved) {
                if metadata.is_dir() {
                    return Response::Ack { id };
                }
                return error_response(
                    id,
                    ErrorCode::InvalidInput,
                    format!("path is not a directory: {raw_path}"),
                );
            }
            let to_sync = created_dirs_to_sync(&resolved);
            return match std::fs::create_dir_all(&resolved) {
                Ok(()) => {
                    // Issue #648: sync created dirs + their ancestor.
                    if to_sync.len() > 1 || to_sync.first().is_some_and(|d| d != &resolved) {
                        for dir in &to_sync {
                            sync_dir(dir);
                        }
                    }
                    Response::Ack { id }
                }
                Err(error) => io_error_response_v2(id, &error),
            };
        }
        if std::fs::symlink_metadata(&resolved).is_ok() {
            return error_response(
                id,
                ErrorCode::AlreadyExists,
                format!("path already exists: {raw_path}"),
            );
        }
        if let Some(error) = self.parent_error(id, &resolved, raw_path) {
            return error;
        }
        match std::fs::create_dir(&resolved) {
            Ok(()) => {
                if let Some(parent) = resolved.parent() {
                    sync_dir(parent);
                }
                Response::Ack { id }
            }
            Err(error) => io_error_response_v2(id, &error),
        }
    }

    fn remove_response(&self, id: u64, raw_path: &str) -> Response {
        let resolved = match self.resolve(raw_path) {
            Ok(resolved) => resolved,
            Err((code, message)) => return error_response(id, code, message),
        };
        if self.is_root(&resolved) {
            return error_response(
                id,
                ErrorCode::InvalidInput,
                "cannot remove the root directory".to_string(),
            );
        }
        let metadata = match std::fs::symlink_metadata(&resolved) {
            Ok(metadata) => metadata,
            Err(error) => return io_error_response_v2(id, &error),
        };
        let result = if metadata.is_dir() {
            // Only the empty directory: check before `remove_dir` so
            // the failure message is ours, not the OS's.
            let non_empty = std::fs::read_dir(&resolved)
                .map(|mut entries| entries.next().transpose().is_ok_and(|e| e.is_some()))
                .unwrap_or(false);
            if non_empty {
                return error_response(
                    id,
                    ErrorCode::InvalidInput,
                    format!("directory is not empty: {raw_path}"),
                );
            }
            std::fs::remove_dir(&resolved)
        } else {
            std::fs::remove_file(&resolved)
        };
        match result {
            Ok(()) => {
                // Issue #648: sync the parent so the removal is
                // crash-durable and cannot resurrect.
                if let Some(parent) = resolved.parent() {
                    sync_dir(parent);
                }
                Response::Ack { id }
            }
            Err(error) => io_error_response_v2(id, &error),
        }
    }

    fn start_watch(
        &self,
        id: u64,
        raw_path: &str,
        recursive: bool,
        tx: &SyncSender<Response>,
    ) -> DaemonResult<()> {
        let resolved = self.resolve(raw_path)?;
        std::fs::symlink_metadata(&resolved).map_err(|error| {
            (
                io_error_code(&error),
                format!("cannot watch {raw_path}: {error}"),
            )
        })?;
        let watch_path = resolved.clone();
        let out = tx.clone();
        let mut watcher = notify::recommended_watcher(move |res| {
            // Watcher errors carry no path to report; the subscription
            // simply goes quiet until cancelled. (The recommended
            // backends surface per-path failures through watch() itself.)
            let Ok(event) = res else { return };
            for response in translate_notify_event(&event, id, &watch_path, recursive) {
                if !send_response(&out, response) {
                    return;
                }
            }
        })
        .map_err(|error| (ErrorCode::Io, format!("cannot create watcher: {error}")))?;
        watcher
            .watch(
                &resolved,
                if recursive {
                    RecursiveMode::Recursive
                } else {
                    RecursiveMode::NonRecursive
                },
            )
            .map_err(|error| (ErrorCode::Io, format!("cannot watch {raw_path}: {error}")))?;
        // Replacing an existing id drops the old watcher (and its watch).
        lock_map(&self.watches).insert(id, WatchHandle { _watcher: watcher });
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn start_search(
        &self,
        id: u64,
        raw_root: &str,
        pattern: &str,
        regex: bool,
        case_sensitive: bool,
        glob: Option<&str>,
        max_results: Option<usize>,
        tx: &SyncSender<Response>,
    ) -> DaemonResult<()> {
        let resolved = self.resolve(raw_root)?;
        std::fs::symlink_metadata(&resolved).map_err(|error| {
            (
                io_error_code(&error),
                format!("search root {raw_root}: {error}"),
            )
        })?;
        if pattern.is_empty() {
            return Err((
                ErrorCode::InvalidInput,
                "search pattern is empty".to_string(),
            ));
        }
        let mut options = if regex {
            SearchOptions::regex(pattern)
        } else {
            SearchOptions::literal(pattern)
        };
        options.case = if case_sensitive {
            CaseSensitivity::Sensitive
        } else {
            CaseSensitivity::Insensitive
        };
        if let Some(glob) = glob {
            options.include_globs.push(glob.to_string());
        }
        options.kind = if regex {
            PatternKind::Regex
        } else {
            PatternKind::Literal
        };
        options.max_results = max_results;

        let token = CancellationToken::new();
        lock_map(&self.searches).insert(id, token.clone());
        let searches = Arc::clone(&self.searches);
        let out = tx.clone();
        thread::spawn(move || {
            let sink_token = token.clone();
            let sink_out = out.clone();
            let mut sink = move |matched: &SearchMatch| {
                if sink_token.is_cancelled() {
                    return false;
                }
                send_response(
                    &sink_out,
                    Response::SearchResult {
                        id,
                        hit: search_hit(matched),
                    },
                )
            };
            let result = search_with_sink(&resolved, &options, &token, &mut sink);
            lock_map(&searches).remove(&id);
            let terminal = if token.is_cancelled() {
                error_response(id, ErrorCode::Cancelled, "search cancelled")
            } else {
                match result {
                    // Hit counts are not reported by the protocol; the
                    // stream simply ends. Truncation by max_results is
                    // still a clean Exit, not an error.
                    Ok(_) => Response::Exit { id, code: 0 },
                    Err(error) => {
                        let (code, message) = search_error_parts(&error);
                        error_response(id, code, message)
                    }
                }
            };
            send_response(&out, terminal);
        });
        Ok(())
    }
}

/// Locks a registry map, recovering the guard if a thread panicked
/// while holding it (a poisoned daemon registry must stay usable).
fn lock_map<K, V>(map: &Mutex<HashMap<K, V>>) -> std::sync::MutexGuard<'_, HashMap<K, V>> {
    map.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Canonical form of `path`: its longest existing ancestor
/// canonicalised, with the nonexistent suffix re-appended. `None` only
/// if no ancestor canonicalises at all.
fn canonical_form(path: &Path) -> Option<PathBuf> {
    let mut ancestor = path.to_path_buf();
    let mut suffix: Vec<OsString> = Vec::new();
    loop {
        match ancestor.canonicalize() {
            Ok(canonical) => {
                let mut resolved = canonical;
                for part in suffix.iter().rev() {
                    resolved.push(part);
                }
                return Some(resolved);
            }
            Err(_) => {
                let name = ancestor.file_name()?;
                suffix.push(name.to_os_string());
                ancestor = ancestor.parent()?.to_path_buf();
            }
        }
    }
}

/// One component-walked resolution: the lexical spelling (what the
/// client asked for, component-popped) alongside the real path
/// (each existing symlink prefix canonicalised as it was walked).
/// They denote the same file until a `..` pops a symlink component
/// itself — then the lexical pop lands in the wrong directory and
/// only the real path names the file the OS would open (issue
/// #569, the daemon analogue of #511).
struct WalkedPath {
    lexical: PathBuf,
    real: PathBuf,
    diverged: bool,
    /// A further component was consumed through a *dangling*
    /// symlink (canonicalise failed because its target is
    /// missing): the OS would ENOENT, so resolution must refuse
    /// rather than keep the lexical path (issue #670, the daemon
    /// analogue of `LocalFs` #587/#608). A path that merely ends
    /// at the link leaves this false.
    through_dangling_symlink: bool,
    /// A further component was consumed through a symlink to a
    /// *non-directory* (canonicalise succeeded, target is a file):
    /// the OS refuses traversal through it outright (ENOTDIR), so
    /// resolution must refuse rather than popping the link name
    /// lexically and serving the sibling file (issue #704). A
    /// path that merely ends at the link leaves this false.
    through_non_dir_symlink: bool,
}

impl WalkedPath {
    /// The path to hand to filesystem operations: the lexical
    /// spelling whenever it still denotes the walked file (the
    /// common case, preserving alias prefixes like `/var`), the
    /// real path once a `..` popped a symlink.
    fn return_path(&self) -> PathBuf {
        if self.diverged {
            self.real.clone()
        } else {
            self.lexical.clone()
        }
    }
}

/// Walks `raw`'s components from `start` (a root, or `/` for
/// absolute paths), tracking lexical and real paths in parallel.
/// A symlinked *directory* prefix canonicalises the real path (and
/// arms divergence for a following `..`); a symlinked *file*
/// prefix arms `through_non_dir_symlink` for any further
/// component — the OS would refuse the traversal (ENOTDIR), and
/// keeping the lexical path would let a following `..` pop the
/// link name and serve/write the lexical sibling (issue #704).
/// A *dangling* symlink prefix (canonicalise fails precisely
/// because its target is missing) likewise arms
/// `through_dangling_symlink` (issue #670, mirroring `LocalFs`
/// #608).
fn walk_components(start: &Path, raw: &Path) -> WalkedPath {
    use std::path::Component;
    let mut walked = WalkedPath {
        lexical: start.to_path_buf(),
        real: start.canonicalize().unwrap_or_else(|_| start.to_path_buf()),
        diverged: false,
        through_dangling_symlink: false,
        through_non_dir_symlink: false,
    };
    let mut last_was_dir_symlink = false;
    let mut last_was_file_symlink = false;
    let mut through_dangling_symlink = false;
    for component in raw.components() {
        if through_dangling_symlink {
            walked.through_dangling_symlink = true;
            break;
        }
        if last_was_file_symlink {
            walked.through_non_dir_symlink = true;
            break;
        }
        match component {
            Component::RootDir | Component::Prefix(_) => {
                last_was_dir_symlink = false;
                last_was_file_symlink = false;
            }
            // A `.` pops nothing on the OS, so it must not disarm
            // divergence/refusal armed by the preceding symlink
            // component (issue #831): leave both flags untouched,
            // only RootDir/Prefix restart the walk. (Today
            // `Path::components` normalises interior `.` away, so
            // this is latent — the walk must not depend on that
            // normalisation to keep `./` spellings honest.)
            Component::CurDir => {}
            Component::ParentDir => {
                if last_was_dir_symlink {
                    walked.diverged = true;
                }
                last_was_dir_symlink = false;
                last_was_file_symlink = false;
                walked.lexical.pop();
                walked.real.pop();
            }
            Component::Normal(name) => {
                walked.lexical.push(name);
                walked.real.push(name);
                last_was_dir_symlink = false;
                last_was_file_symlink = false;
                if let Ok(md) = std::fs::symlink_metadata(&walked.real) {
                    if md.file_type().is_symlink() {
                        match walked.real.canonicalize() {
                            Ok(canonical) => {
                                if canonical.is_dir() {
                                    walked.real = canonical;
                                    last_was_dir_symlink = true;
                                } else {
                                    last_was_file_symlink = true;
                                }
                            }
                            Err(_) => through_dangling_symlink = true,
                        }
                    }
                }
            }
        }
    }
    walked
}

/// Resolves `raw_path` against canonical `roots` (see
/// [`DaemonFs::resolve`]).
///
/// Containment is decided on the canonical form, but the *lexical*
/// candidate is returned whenever it still denotes the same file:
/// canonicalising first would rewrite alias prefixes (macOS
/// `/var` → `/private/var`) in every path the daemon hands back
/// (listing entries, watch events), and those paths must
/// round-trip through the client's own lexical root check. The
/// exception is a `..` that pops a symlink component (issue
/// #569): there the real walked path is returned, because the
/// lexical spelling would open a different file than the OS
/// resolves the client's path to. A component past a *dangling*
/// symlink refuses with [`ErrorCode::NotFound`] instead (issue
/// #670, mirroring `LocalFs` #608); traversal through a symlink
/// to a non-directory refuses `NotFound` likewise (issue #704);
/// a path ending at the link still resolves.
fn resolve_in_roots(roots: &[PathBuf], raw_path: &str) -> DaemonResult<PathBuf> {
    if raw_path.is_empty() {
        return Err((ErrorCode::InvalidInput, "path is empty".to_string()));
    }
    let raw = Path::new(raw_path);
    let mut candidates: Vec<PathBuf> = Vec::new();
    let mut lexically_inside = false;
    let dangling_error = || {
        (
            ErrorCode::NotFound,
            format!("path traverses a dangling symlink: {raw_path}"),
        )
    };
    let non_dir_error = || {
        (
            ErrorCode::NotFound,
            format!("path traverses a symlinked file: {raw_path}"),
        )
    };
    if raw.is_absolute() {
        let walked = walk_components(Path::new("/"), raw);
        if walked.through_dangling_symlink {
            return Err(dangling_error());
        }
        if walked.through_non_dir_symlink {
            return Err(non_dir_error());
        }
        lexically_inside = roots.iter().any(|root| walked.lexical.starts_with(root));
        candidates.push(walked.return_path());
    } else {
        let mut traversed_dangling = false;
        let mut traversed_non_dir = false;
        for root in roots {
            let walked = walk_components(root, raw);
            if walked.through_dangling_symlink {
                traversed_dangling = true;
                continue;
            }
            if walked.through_non_dir_symlink {
                traversed_non_dir = true;
                continue;
            }
            if walked.lexical.starts_with(root) {
                lexically_inside = true;
            }
            let candidate = walked.return_path();
            if candidate.starts_with(root) || walked.lexical.starts_with(root) {
                candidates.push(candidate);
            }
        }
        if candidates.is_empty() {
            if traversed_dangling {
                return Err(dangling_error());
            }
            if traversed_non_dir {
                return Err(non_dir_error());
            }
            return Err((
                ErrorCode::Forbidden,
                format!("path is outside the configured roots: {raw_path}"),
            ));
        }
    }
    let mut fallback: Option<PathBuf> = None;
    for candidate in candidates {
        let inside = canonical_form(&candidate)
            .is_some_and(|canonical| roots.iter().any(|root| canonical.starts_with(root)));
        if !inside {
            continue;
        }
        if candidate.symlink_metadata().is_ok() {
            return Ok(candidate);
        }
        if fallback.is_none() {
            fallback = Some(candidate);
        }
    }
    if let Some(fallback) = fallback {
        return Ok(fallback);
    }
    if lexically_inside {
        Err((
            ErrorCode::Forbidden,
            format!("path escapes the configured roots via a symlink: {raw_path}"),
        ))
    } else {
        Err((
            ErrorCode::Forbidden,
            format!("path is outside the configured roots: {raw_path}"),
        ))
    }
}

/// The effective path a daemon atomic write renames onto (issue
/// #568): `resolved` itself, unless its final component is a
/// symlink. A live symlink resolves to its canonical target —
/// re-checked against the roots, since a link swapped in after
/// `resolve` must not smuggle the write outside — so the save
/// writes through the link like `LocalFs` instead of replacing the
/// link with a regular file. A dangling symlink is refused
/// (`InvalidInput`), exactly like `LocalFs` (#507), so the link is
/// never destroyed by a save.
fn atomic_write_target(
    roots: &[PathBuf],
    resolved: &Path,
    raw_path: &str,
) -> Result<PathBuf, (ErrorCode, String)> {
    let is_symlink = std::fs::symlink_metadata(resolved)
        .map(|md| md.file_type().is_symlink())
        .unwrap_or(false);
    if !is_symlink {
        return Ok(resolved.to_path_buf());
    }
    match std::fs::metadata(resolved) {
        Ok(md) if md.is_dir() => Err((
            ErrorCode::InvalidInput,
            format!("path is a directory: {raw_path}"),
        )),
        Ok(_) => {
            let canonical = resolved
                .canonicalize()
                .map_err(|e| (io_error_code(&e), e.to_string()))?;
            if roots.iter().any(|root| canonical.starts_with(root)) {
                Ok(canonical)
            } else {
                Err((
                    ErrorCode::Forbidden,
                    format!("path escapes the configured roots via a symlink: {raw_path}"),
                ))
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Err((
            ErrorCode::InvalidInput,
            format!("path is a dangling symlink: {raw_path}"),
        )),
        Err(e) => Err((io_error_code(&e), e.to_string())),
    }
}

/// Refuses a dangling final-component symlink (issue #717),
/// mirroring `atomic_write_target`'s refusal on the atomic write
/// path (issue #568) and `LocalFs` (#507): following operations
/// (`std::fs::write`, `std::fs::copy`) would otherwise create the
/// link's target wherever it points, outside the roots included.
/// A live symlink passes — writes through it stay contained
/// because resolution already canonical-checked the target.
fn refuse_dangling_symlink(resolved: &Path) -> io::Result<()> {
    let is_dangling = std::fs::symlink_metadata(resolved)
        .map(|md| md.file_type().is_symlink())
        .unwrap_or(false)
        && std::fs::metadata(resolved).is_err();
    if is_dangling {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path is a dangling symlink",
        ));
    }
    Ok(())
}

/// Refuses to overwrite an existing regular file with no write bit
/// (issue #562), mirroring `LocalFs` (issue #504): `chmod -w` is the
/// user's "do not touch" signal, and a rename (or root's `open`)
/// would otherwise sail past it. Missing paths and non-files pass.
fn refuse_if_readonly(resolved: &Path) -> io::Result<()> {
    if let Ok(md) = std::fs::metadata(resolved) {
        if md.is_file() {
            #[cfg(unix)]
            let readonly = mode_of(&md) & 0o222 == 0;
            #[cfg(not(unix))]
            let readonly = md.permissions().readonly();
            if readonly {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "path is a read-only file",
                ));
            }
        }
    }
    Ok(())
}

/// Whether the existing destination is the same file as the copy
/// source (issue #733): `source` is the followed metadata of `from`,
/// and the destination's followed metadata decides — a symlink to
/// the source or a hardlink of it compares equal, distinct files do
/// not. Unix compares device+inode; canonical-path equality is the
/// portable floor beneath it. A missing destination is never the
/// same file (a dangling destination symlink's target is refused by
/// the caller-side dangling rules, issue #717, not here). This is a
/// check-then-copy guard, not a race proof — swapping the
/// destination between the check and `fs::copy` could still alias
/// it (issue #733).
fn same_existing_file(source: &std::fs::Metadata, from: &Path, to: &Path) -> bool {
    let Ok(dest) = std::fs::metadata(to) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if source.dev() == dest.dev() && source.ino() == dest.ino() {
            return true;
        }
    }
    match (from.canonicalize(), to.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// How many candidate temp names one daemon atomic write tries
/// before giving up (issue #653, mirroring `LocalFs` issue #586):
/// a stale temp from a previous daemon process with the same pid —
/// left behind when the daemon was killed mid-save — collides with
/// the replayed counter sequence; the write skips to the next free
/// name instead of failing, and never deletes the stale file.
const MAX_TEMP_ATTEMPTS: usize = 4096;

/// Writes `data` to `resolved` through a sibling temp file + rename,
/// preserving an existing file's permissions exactly like `LocalFs`.
fn write_atomic(resolved: &Path, data: &[u8]) -> io::Result<()> {
    refuse_if_readonly(resolved)?;
    // Refuse non-regular targets untouched (issue #653, mirroring
    // `LocalFs` issue #590): temp+rename would silently replace a
    // FIFO/socket/device node with a regular file.
    if let Ok(md) = std::fs::metadata(resolved) {
        if !md.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "path is not a regular file",
            ));
        }
    }
    let parent = resolved
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no parent"))?;
    #[cfg(unix)]
    let existing_mode = std::fs::metadata(resolved).ok().map(|md| mode_of(&md));
    let file_name = resolved
        .file_name()
        .map_or_else(|| OsString::from("file"), ToOwned::to_owned);
    let mut created: Option<(PathBuf, std::fs::File)> = None;
    for _ in 0..MAX_TEMP_ATTEMPTS {
        let candidate = parent.join(atomic_temp_name(&file_name));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => {
                created = Some((candidate, file));
                break;
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    let Some((temp, mut file)) = created else {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "no free atomic temp name",
        ));
    };
    let write_result: io::Result<()> = (|| {
        // Apply preserved permissions before writing content
        // (issue #506), like `LocalFs`: chmodding after write+fsync
        // briefly left the new contents at the default umask mode.
        #[cfg(unix)]
        if let Some(mode) = existing_mode {
            file.set_permissions(std::fs::Permissions::from_mode(mode))?;
        }
        file.write_all(data)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temp, resolved)?;
        Ok(())
    })();
    match write_result {
        Ok(()) => {
            sync_dir(parent);
            Ok(())
        }
        Err(error) => {
            let _ = std::fs::remove_file(&temp);
            Err(error)
        }
    }
}

/// Whether `path` is inside the watched tree: the watched path itself,
/// any descendant (recursive), or an immediate child (non-recursive).
fn event_inside(path: &Path, watch_path: &Path, recursive: bool) -> bool {
    if is_temp_name(path) {
        return false;
    }
    if path == watch_path {
        return true;
    }
    if recursive {
        path.starts_with(watch_path)
    } else {
        path.parent() == Some(watch_path)
    }
}

/// Translates one `notify` event into zero or more protocol frames for
/// watch `id`. Pure (no I/O), so the mapping is unit-testable without a
/// live watcher:
///
/// * create → `Created`, modify-data/metadata → `Modified`,
///   remove → `Removed`, rename-both → `Renamed` (a rename crossing the
///   watched tree's edge degrades to `Removed`/`Created` for the side
///   inside it);
/// * access events carry no edit information and are dropped;
/// * the daemon's own atomic-save temp files are dropped, as are paths
///   outside the watched tree.
fn translate_notify_event(
    event: &NotifyEvent,
    id: u64,
    watch_path: &Path,
    recursive: bool,
) -> Vec<Response> {
    let path_string = |path: &Path| path.to_string_lossy().into_owned();
    let inside = |path: &Path| event_inside(path, watch_path, recursive);

    if let NotifyEventKind::Modify(ModifyKind::Name(RenameMode::Both)) = event.kind {
        if event.paths.len() >= 2 {
            let (from, to) = (&event.paths[0], &event.paths[1]);
            return match (inside(from), inside(to)) {
                (true, true) => vec![Response::FsWatchEvent {
                    id,
                    event: ProtoWatchEvent::Renamed {
                        from: path_string(from),
                        to: path_string(to),
                    },
                }],
                (true, false) => vec![Response::FsWatchEvent {
                    id,
                    event: ProtoWatchEvent::Removed {
                        path: path_string(from),
                    },
                }],
                (false, true) => vec![Response::FsWatchEvent {
                    id,
                    event: ProtoWatchEvent::Created {
                        path: path_string(to),
                    },
                }],
                (false, false) => Vec::new(),
            };
        }
    }

    let mapped: Vec<ProtoWatchEvent> = match &event.kind {
        NotifyEventKind::Create(_) => event
            .paths
            .iter()
            .filter(|path| inside(path))
            .map(|path| ProtoWatchEvent::Created {
                path: path_string(path),
            })
            .collect(),
        NotifyEventKind::Remove(_) => event
            .paths
            .iter()
            .filter(|path| inside(path))
            .map(|path| ProtoWatchEvent::Removed {
                path: path_string(path),
            })
            .collect(),
        NotifyEventKind::Modify(ModifyKind::Name(RenameMode::To)) => event
            .paths
            .iter()
            .filter(|path| inside(path))
            .map(|path| ProtoWatchEvent::Created {
                path: path_string(path),
            })
            .collect(),
        NotifyEventKind::Modify(ModifyKind::Name(RenameMode::From)) => event
            .paths
            .iter()
            .filter(|path| inside(path))
            .map(|path| ProtoWatchEvent::Removed {
                path: path_string(path),
            })
            .collect(),
        NotifyEventKind::Modify(_) | NotifyEventKind::Any => event
            .paths
            .iter()
            .filter(|path| inside(path))
            .map(|path| ProtoWatchEvent::Modified {
                path: path_string(path),
            })
            .collect(),
        // Access (reads/opens without a change) and anything a future
        // notify adds: nothing actionable for an editor.
        _ => Vec::new(),
    };
    mapped
        .into_iter()
        .map(|event| Response::FsWatchEvent { id, event })
        .collect()
}

/// Converts one engine match into the wire hit, computing the 1-based
/// character column of the first match range.
fn search_hit(matched: &SearchMatch) -> SearchHit {
    let column = matched.first_range().map(|range| {
        let mut upto = range.start.min(matched.line.len());
        while upto > 0 && !matched.line.is_char_boundary(upto) {
            upto -= 1;
        }
        matched.line[..upto].chars().count() as u64 + 1
    });
    SearchHit {
        path: matched.path.to_string_lossy().into_owned(),
        line: matched.line_number,
        column,
        text: matched.line.clone(),
    }
}

/// Splits a search-engine error into its wire code and message.
fn search_error_parts(error: &SearchError) -> (ErrorCode, String) {
    let code = match error {
        SearchError::EmptyPattern
        | SearchError::InvalidRegex(_)
        | SearchError::InvalidGlob { .. } => ErrorCode::InvalidInput,
        SearchError::RootNotFound(_) => ErrorCode::NotFound,
        SearchError::Io(io_error) => io_error_code(io_error),
    };
    (code, error.to_string())
}

// ---------------------------------------------------------------------------
// Client side: link, PipeLink, RemoteFs
// ---------------------------------------------------------------------------

/// Why a blocking remote call could not complete. Carried into
/// [`FsError`] by [`RemoteFs`]; the two cases are "the peer went away"
/// and "the request could not be written".
#[derive(Debug)]
pub enum LinkError {
    /// The inbound stream closed before a terminal response arrived.
    Closed(String),
    /// The outbound side refused the request bytes.
    Send(String),
}

impl fmt::Display for LinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LinkError::Closed(message) => write!(f, "remote link closed: {message}"),
            LinkError::Send(message) => write!(f, "remote link send failed: {message}"),
        }
    }
}

impl std::error::Error for LinkError {}

/// A blocking, framed transport to the daemon.
///
/// [`Fs`] operations are synchronous futures (driven by `block_on` or a
/// background executor), so the remote backend cannot sit on an async
/// SSH channel directly: a link implementation owns whatever runtime or
/// thread the real transport needs and presents plain blocking calls.
/// Requests multiplex by protocol id — implementations must deliver
/// each response to the caller that sent its request, and must not
/// reuse an id while it is in flight.
pub trait RemoteLink: Send + Sync + 'static {
    /// Sends `req` and waits for its terminal response. Streamed chunks
    /// for the id (none for the unary `Fs*` requests) are consumed and
    /// discarded on the way to the terminal frame.
    ///
    /// # Errors
    ///
    /// [`LinkError`] if the request cannot be written or the connection
    /// closes before the terminal response.
    fn call(&self, req: &Request) -> Result<Response, LinkError>;

    /// Sends `req` and returns the response stream for its id: chunks
    /// in arrival order, ending after the terminal frame (or when the
    /// connection closes, whichever comes first).
    ///
    /// # Errors
    ///
    /// [`LinkError`] if the request cannot be written.
    fn stream(&self, req: &Request) -> Result<mpsc::Receiver<Response>, LinkError>;

    /// Sends `req` without registering a waiter (for `Cancel`, whose
    /// `Ack` nobody is blocked on).
    ///
    /// # Errors
    ///
    /// [`LinkError`] if the request cannot be written.
    fn send_only(&self, req: &Request) -> Result<(), LinkError>;
}

/// A [`RemoteLink`] over any framed byte pipe: `out` writes one encoded
/// request per call, and a demultiplexing thread routes inbound
/// [`Response`]s by id to their callers.
///
/// ```
/// use std::sync::mpsc;
/// use kestrel_remote::PipeLink;
///
/// let (_responses_tx, responses_rx) = mpsc::channel();
/// let link = PipeLink::new(|_req| Ok(()), responses_rx);
/// let _ = link; // a real transport wires `out` and the sender to the socket
/// ```
/// The outbound half of a [`PipeLink`]: writes one encoded request.
type OutFn = Arc<dyn Fn(&Request) -> Result<(), String> + Send + Sync>;

pub struct PipeLink {
    out: OutFn,
    pending: Arc<Mutex<HashMap<u64, mpsc::Sender<Response>>>>,
}

impl PipeLink {
    /// Creates a link writing through `out` and demultiplexing
    /// `inbound`. The demultiplexer runs on its own thread for the
    /// life of `inbound`; when `inbound` closes, every pending caller
    /// fails with [`LinkError::Closed`].
    pub fn new<F>(out: F, inbound: mpsc::Receiver<Response>) -> Self
    where
        F: Fn(&Request) -> Result<(), String> + Send + Sync + 'static,
    {
        let pending: Arc<Mutex<HashMap<u64, mpsc::Sender<Response>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let demux_pending = Arc::clone(&pending);
        thread::spawn(move || {
            while let Ok(response) = inbound.recv() {
                let id = response.id();
                let terminal = response.is_terminal();
                let sender = lock_map(&demux_pending).get(&id).cloned();
                if terminal {
                    lock_map(&demux_pending).remove(&id);
                }
                if let Some(sender) = sender {
                    // A dropped receiver just means the caller stopped
                    // listening (e.g. a dropped watch); the terminal
                    // removal above already cleaned the registry.
                    let _ = sender.send(response);
                }
            }
            lock_map(&demux_pending).clear();
        });
        PipeLink {
            out: Arc::new(out),
            pending,
        }
    }

    fn register(&self, id: u64) -> mpsc::Receiver<Response> {
        let (tx, rx) = mpsc::channel();
        lock_map(&self.pending).insert(id, tx);
        rx
    }

    fn unregister(&self, id: u64) {
        lock_map(&self.pending).remove(&id);
    }

    fn dispatch(&self, req: &Request) -> Result<(), LinkError> {
        (self.out)(req).map_err(LinkError::Send)
    }
}

impl RemoteLink for PipeLink {
    fn call(&self, req: &Request) -> Result<Response, LinkError> {
        let rx = self.register(req.id());
        if let Err(error) = self.dispatch(req) {
            self.unregister(req.id());
            return Err(error);
        }
        loop {
            match rx.recv() {
                Ok(response) if response.is_terminal() => return Ok(response),
                Ok(_) => continue,
                Err(_) => {
                    return Err(LinkError::Closed(format!(
                        "daemon closed the connection awaiting request {}",
                        req.id()
                    )));
                }
            }
        }
    }

    fn stream(&self, req: &Request) -> Result<mpsc::Receiver<Response>, LinkError> {
        let rx = self.register(req.id());
        if let Err(error) = self.dispatch(req) {
            self.unregister(req.id());
            return Err(error);
        }
        Ok(rx)
    }

    fn send_only(&self, req: &Request) -> Result<(), LinkError> {
        self.dispatch(req)
    }
}

/// Wires `fs` to a [`PipeLink`] over in-memory pipes: requests are
/// handed to a daemon thread running [`DaemonFs::handle`] (with the
/// crate-root stateless `handle` as fallback, mirroring the binary),
/// and responses flow back through the demultiplexer. This is the
/// transport tests and embedded uses drive; the binary substitutes
/// real stdio pipes for the two channels.
pub fn in_process_link(fs: Arc<DaemonFs>) -> PipeLink {
    let (request_tx, request_rx) = mpsc::channel::<Request>();
    let (response_tx, response_rx) = mpsc::channel::<Response>();
    let (out_tx, out_rx) = mpsc::sync_channel::<Response>(64);

    thread::spawn(move || {
        while let Ok(response) = out_rx.recv() {
            if response_tx.send(response).is_err() {
                break;
            }
        }
    });
    thread::spawn(move || {
        // Mirror the binary's dispatch order for the stateless-to-
        // stateful handoffs this link covers: Exec first, then Fs,
        // then the crate-root fallback (Hello/Cancel acks).
        let exec = ExecManager::new(out_tx.clone());
        while let Ok(req) = request_rx.recv() {
            if let Request::Cancel { target, .. } = &req {
                exec.kill(*target);
            }
            if exec.handle(&req) {
                continue;
            }
            if !fs.handle(&req, &out_tx) {
                for response in crate::handle(&req) {
                    if !send_response(&out_tx, response) {
                        return;
                    }
                }
            }
        }
    });

    PipeLink::new(
        move |req| {
            request_tx
                .send(req.clone())
                .map_err(|_| "daemon loop closed".to_string())
        },
        response_rx,
    )
}

/// Maps a daemon `Error` response onto the [`Fs`] error taxonomy.
/// `Forbidden` from the daemon means the path left the configured
/// roots (client-side lexical escapes are refused before sending);
/// `InvalidInput` messages are ours, so the directory/not-directory/
/// UTF-8 cases map back to their precise [`FsErrorKind`]s.
fn map_daemon_error(code: ErrorCode, message: &str, path: &Path) -> FsError {
    let kind = match code {
        ErrorCode::NotFound => FsErrorKind::NotFound,
        // The daemon refuses saves to read-only files with an io
        // PermissionDenied, which protocol v1 carries as Forbidden
        // (the closed code set has no permission code, #562): tell
        // it apart from a genuine root escape by the daemon's
        // message, like the InvalidInput cases below.
        ErrorCode::Forbidden if message.contains("read-only") => FsErrorKind::PermissionDenied,
        ErrorCode::Forbidden => FsErrorKind::OutsideRoot,
        // Protocol v2 (issue #515): the mutation operations report
        // these precisely instead of folding them into Forbidden/Other.
        ErrorCode::AlreadyExists => FsErrorKind::AlreadyExists,
        ErrorCode::PermissionDenied => FsErrorKind::PermissionDenied,
        ErrorCode::InvalidInput => {
            if message.contains("not empty") {
                FsErrorKind::DirectoryNotEmpty
            } else if message.contains("is a directory") {
                FsErrorKind::IsDirectory
            } else if message.contains("not a directory") {
                FsErrorKind::NotADirectory
            } else if message.contains("UTF-8") {
                FsErrorKind::InvalidData
            } else {
                FsErrorKind::InvalidPath
            }
        }
        _ => FsErrorKind::Other,
    };
    FsError::new(kind, path.to_path_buf(), message.to_string())
}

/// Translates one protocol watch event into the [`Fs`] trait's event
/// vocabulary. A rename surfaces as `Removed` + `Created` (the trait
/// has no rename kind; see [`Fs::watch`]).
fn project_watch_events(event: &ProtoWatchEvent) -> Vec<ProjectWatchEvent> {
    let one = |kind: WatchEventKind, path: &str| ProjectWatchEvent {
        kind,
        path: PathBuf::from(path),
    };
    match event {
        ProtoWatchEvent::Created { path } => vec![one(WatchEventKind::Created, path)],
        ProtoWatchEvent::Modified { path } => vec![one(WatchEventKind::Modified, path)],
        ProtoWatchEvent::Removed { path } => vec![one(WatchEventKind::Removed, path)],
        ProtoWatchEvent::Renamed { from, to } => vec![
            one(WatchEventKind::Removed, from),
            one(WatchEventKind::Created, to),
        ],
    }
}

/// The client-side remote filesystem: [`Fs`] over a [`RemoteLink`], with
/// every path resolved under a daemon-side root prefix.
///
/// `root` is the path *as the daemon sees it* (absolute on the host,
/// e.g. `/work/app`) — the same string spaces the protocol speaks.
/// Caller paths follow the [`Fs`] contract: relative paths resolve under
/// `root`, absolute paths must fall under it, and escapes fail with
/// [`FsErrorKind::OutsideRoot`] before anything is sent.
///
/// ```
/// use std::sync::Arc;
/// use kestrel_project::fs::{block_on, Fs};
/// use kestrel_remote::{in_process_link, DaemonFs, RemoteFs};
/// use std::path::Path;
///
/// # let root = std::env::temp_dir().join(format!("kestrel-remote-fs-doc-{}", std::process::id()));
/// # std::fs::create_dir_all(&root).unwrap();
/// let daemon = Arc::new(DaemonFs::new([&root]).unwrap());
/// let fs = RemoteFs::new(Arc::new(in_process_link(daemon)), &root);
/// block_on(fs.write_atomic(Path::new("hello.txt"), b"hi\n")).unwrap();
/// assert_eq!(block_on(fs.read(Path::new("hello.txt"))).unwrap(), b"hi\n");
/// # let _ = std::fs::remove_dir_all(&root);
/// ```
pub struct RemoteFs<L: RemoteLink> {
    link: Arc<L>,
    root: PathBuf,
    next_id: Arc<AtomicU64>,
}

impl<L: RemoteLink> RemoteFs<L> {
    /// Creates the backend over `link`, rooted at the daemon-side path
    /// `root` (see the type docs).
    pub fn new(link: Arc<L>, root: impl Into<PathBuf>) -> Self {
        RemoteFs {
            link,
            root: root.into(),
            next_id: Arc::new(AtomicU64::new(1)),
        }
    }

    /// The daemon-side root prefix every path resolves under.
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn alloc_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Lexically checks a caller path against the root confinement
    /// the trait promises, then sends it to the daemon
    /// **unnormalised** (issue #569): a `..` after a symlink
    /// component must reach the daemon intact so it resolves
    /// against the post-symlink parent, like the OS/LocalFs parity
    /// fix (#511). Normalising here first would silently retarget
    /// the path at the lexical parent's file. The daemon re-checks
    /// containment on the real resolved path regardless.
    fn remote_path(&self, path: &Path) -> Result<String, FsError> {
        if path.as_os_str().is_empty() {
            return Err(FsError::new(
                FsErrorKind::InvalidPath,
                path.to_path_buf(),
                "path is empty",
            ));
        }
        let joined = if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.root.join(path)
        };
        let normalized = normalize_absolute(&joined);
        if !normalized.starts_with(&self.root) {
            return Err(FsError::new(
                FsErrorKind::OutsideRoot,
                path.to_path_buf(),
                "path escapes the remote root",
            ));
        }
        match joined.to_str() {
            Some(path) => Ok(path.to_string()),
            None => Err(FsError::new(
                FsErrorKind::InvalidPath,
                path.to_path_buf(),
                "path is not valid UTF-8 for the remote protocol",
            )),
        }
    }

    /// One unary round trip, turning a daemon `Error` (or a link
    /// failure) into an [`FsError`] anchored at `path`.
    fn call(&self, req: &Request, path: &Path) -> Result<Response, FsError> {
        let response = self.link.call(req).map_err(|error| {
            FsError::new(
                FsErrorKind::Other,
                path.to_path_buf(),
                format!("remote link: {error}"),
            )
        })?;
        match response {
            Response::Error { code, message, .. } => Err(map_daemon_error(code, &message, path)),
            other => Ok(other),
        }
    }

    /// One unary mutation round trip answered by `Ack` (the protocol-v2
    /// `FsCopy`/`FsRename`/`FsCreateDir`/`FsRemove` operations),
    /// turning the reply into the trait's `Result`, anchored at `path`
    /// for errors. A daemon that answered `UnsupportedProtocol` (a
    /// v1-negotiated session asked for a v2 mutation) surfaces through
    /// [`map_daemon_error`] as [`FsErrorKind::Other`] carrying the
    /// daemon's own explanation.
    fn ack_call(&self, req: &Request, path: &Path, operation: &str) -> Result<(), FsError> {
        match self.call(req, path)? {
            Response::Ack { .. } => Ok(()),
            other => Err(FsError::new(
                FsErrorKind::Other,
                path.to_path_buf(),
                format!("unexpected response to {operation}: {other:?}"),
            )),
        }
    }

    fn read_inner(&self, path: &Path) -> Result<Vec<u8>, FsError> {
        let remote = self.remote_path(path)?;
        let mut contents = Vec::new();
        let mut offset: u64 = 0;
        loop {
            let response = self.call(
                &Request::FsRead {
                    id: self.alloc_id(),
                    path: remote.clone(),
                    offset: Some(offset),
                    max_bytes: Some(READ_CHUNK),
                },
                path,
            )?;
            match response {
                Response::FsReadResult { data, eof, .. } => {
                    let read = data.len() as u64;
                    contents.extend_from_slice(data.as_bytes());
                    if eof {
                        return Ok(contents);
                    }
                    if read == 0 {
                        return Err(FsError::new(
                            FsErrorKind::Other,
                            path.to_path_buf(),
                            "daemon returned an empty non-EOF read",
                        ));
                    }
                    offset += read;
                }
                other => {
                    return Err(FsError::new(
                        FsErrorKind::Other,
                        path.to_path_buf(),
                        format!("unexpected response to FsRead: {other:?}"),
                    ));
                }
            }
        }
    }

    fn write_inner(&self, path: &Path, data: &[u8]) -> Result<(), FsError> {
        let text = std::str::from_utf8(data).map_err(|error| {
            FsError::new(
                FsErrorKind::InvalidData,
                path.to_path_buf(),
                format!("remote protocol v1 carries text only: {error}"),
            )
        })?;
        let remote = self.remote_path(path)?;
        match self.call(
            &Request::FsWrite {
                id: self.alloc_id(),
                path: remote,
                data: text.to_string(),
                atomic: true,
            },
            path,
        )? {
            Response::Ack { .. } => Ok(()),
            other => Err(FsError::new(
                FsErrorKind::Other,
                path.to_path_buf(),
                format!("unexpected response to FsWrite: {other:?}"),
            )),
        }
    }

    fn metadata_inner(&self, path: &Path) -> Result<ProjectMetadata, FsError> {
        let remote = self.remote_path(path)?;
        let stat = match self.call(
            &Request::FsStat {
                id: self.alloc_id(),
                path: remote,
            },
            path,
        )? {
            Response::FsStatResult { stat, .. } => stat,
            other => {
                return Err(FsError::new(
                    FsErrorKind::Other,
                    path.to_path_buf(),
                    format!("unexpected response to FsStat: {other:?}"),
                ));
            }
        };
        let modified = stat.modified_unix_secs.and_then(|secs| {
            u64::try_from(secs)
                .ok()
                .map(|secs| UNIX_EPOCH + Duration::from_secs(secs))
        });
        let permissions = |is_dir: bool| {
            if stat.readonly {
                if is_dir {
                    0o555
                } else {
                    0o444
                }
            } else if is_dir {
                0o755
            } else {
                0o644
            }
        };
        Ok(match stat.kind {
            FsKind::File => ProjectMetadata {
                len: stat.size.unwrap_or(0),
                is_dir: false,
                is_file: true,
                modified,
                permissions: permissions(false),
            },
            FsKind::Directory => ProjectMetadata {
                len: 0,
                is_dir: true,
                is_file: false,
                modified,
                permissions: permissions(true),
            },
            FsKind::Symlink => {
                // FsStat does not follow links; the trait's metadata
                // does. One list probe: a directory target lists, a
                // file target refuses as not-a-directory, a dangling
                // link reports NotFound (propagated, as LocalFs would).
                match self.read_dir_inner(path) {
                    Ok(_) => ProjectMetadata {
                        len: 0,
                        is_dir: true,
                        is_file: false,
                        modified,
                        permissions: permissions(true),
                    },
                    Err(error) if error.kind() == FsErrorKind::NotFound => {
                        return Err(error);
                    }
                    Err(_) => ProjectMetadata {
                        len: 0,
                        is_dir: false,
                        is_file: true,
                        modified,
                        permissions: permissions(false),
                    },
                }
            }
            FsKind::Other => ProjectMetadata {
                len: stat.size.unwrap_or(0),
                is_dir: false,
                is_file: false,
                modified,
                permissions: permissions(false),
            },
        })
    }

    fn read_dir_inner(&self, path: &Path) -> Result<Vec<ProjectDirEntry>, FsError> {
        let remote = self.remote_path(path)?;
        let entries = match self.call(
            &Request::FsList {
                id: self.alloc_id(),
                path: remote,
                include_hidden: true,
            },
            path,
        )? {
            Response::FsListResult { entries, .. } => entries,
            other => {
                return Err(FsError::new(
                    FsErrorKind::Other,
                    path.to_path_buf(),
                    format!("unexpected response to FsList: {other:?}"),
                ));
            }
        };
        let mut entries: Vec<ProjectDirEntry> = entries
            .into_iter()
            .map(|entry: FsEntry| ProjectDirEntry {
                path: PathBuf::from(entry.path),
                name: OsString::from(entry.name),
                is_dir: entry.kind == FsKind::Directory,
            })
            .collect();
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(entries)
    }

    fn create_dir_all_inner(&self, path: &Path) -> Result<(), FsError> {
        let remote = self.remote_path(path)?;
        self.ack_call(
            &Request::FsCreateDir {
                id: self.alloc_id(),
                path: remote,
                all: true,
            },
            path,
            "FsCreateDir",
        )
    }

    fn rename_inner(&self, from: &Path, to: &Path) -> Result<(), FsError> {
        let remote_from = self.remote_path(from)?;
        let remote_to = self.remote_path(to)?;
        // The [`Fs::rename`] contract replaces an existing destination
        // (subject to the daemon's kind rules), hence `overwrite`.
        self.ack_call(
            &Request::FsRename {
                id: self.alloc_id(),
                path: remote_from,
                to: remote_to,
                overwrite: true,
            },
            from,
            "FsRename",
        )
    }

    fn remove_inner(&self, path: &Path) -> Result<(), FsError> {
        let remote = self.remote_path(path)?;
        self.ack_call(
            &Request::FsRemove {
                id: self.alloc_id(),
                path: remote,
            },
            path,
            "FsRemove",
        )
    }

    /// Duplicates the regular file at `from` to `to` on the host
    /// (protocol v2 `FsCopy`, issue #515) — byte-exact and server-side,
    /// so the bytes never cross the wire. This is *not* part of the
    /// [`Fs`] trait (which has no copy operation); it exists for
    /// gestures like duplicating yesterday's Advent of Code solution as
    /// today's template.
    ///
    /// The source must be an existing regular file (a symlink source
    /// is followed); a directory source fails with
    /// [`FsErrorKind::IsDirectory`]. The destination's parent must
    /// already exist. With `overwrite: false` an existing destination
    /// fails with [`FsErrorKind::AlreadyExists`] and is left untouched;
    /// with `true` an existing file is replaced.
    ///
    /// Requires a daemon session negotiated at protocol ≥ 2 with the
    /// `FsMutate` capability (see the module docs); against a
    /// protocol-v1 session the daemon refuses the operation.
    pub fn copy(&self, from: &Path, to: &Path, overwrite: bool) -> Result<(), FsError> {
        let remote_from = self.remote_path(from)?;
        let remote_to = self.remote_path(to)?;
        self.ack_call(
            &Request::FsCopy {
                id: self.alloc_id(),
                path: remote_from,
                to: remote_to,
                overwrite,
            },
            from,
            "FsCopy",
        )
    }

    fn watch_inner(&self, path: &Path) -> Result<WatchStream, FsError> {
        let remote = self.remote_path(path)?;
        let id = self.alloc_id();
        let responses = self
            .link
            .stream(&Request::FsWatch {
                id,
                path: remote.clone(),
                recursive: true,
            })
            .map_err(|error| {
                FsError::new(
                    FsErrorKind::Other,
                    path.to_path_buf(),
                    format!("remote link: {error}"),
                )
            })?;
        // Protocol v1 has no watch acknowledgement, so `stream()` returning
        // only means the request was written. A barrier round trip closes
        // the race: the daemon registers watches synchronously in its
        // dispatch loop, so once this later request is answered the
        // subscription exists (and any registration failure, queued ahead
        // of the barrier reply on the same ordered channel, is already
        // waiting in `responses`).
        self.call(
            &Request::FsStat {
                id: self.alloc_id(),
                path: remote,
            },
            path,
        )?;
        let mut buffered: Vec<Response> = Vec::new();
        loop {
            match responses.try_recv() {
                Ok(response) => {
                    let terminal = response.is_terminal();
                    buffered.push(response);
                    if terminal {
                        break;
                    }
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    return Err(FsError::new(
                        FsErrorKind::Other,
                        path.to_path_buf(),
                        "remote link closed during watch setup",
                    ));
                }
            }
        }
        for response in &buffered {
            match response {
                Response::Error { code, message, .. } => {
                    return Err(map_daemon_error(*code, message, path));
                }
                Response::Exit { .. } => {
                    return Err(FsError::new(
                        FsErrorKind::Other,
                        path.to_path_buf(),
                        "daemon ended the watch during setup",
                    ));
                }
                _ => {}
            }
        }
        // Dropping the WatchStream cancels the daemon subscription
        // instead of leaking the OS watch until the connection ends.
        let link = Arc::clone(&self.link);
        let next_id = Arc::clone(&self.next_id);
        let on_drop = Box::new(move || {
            let cancel_id = next_id.fetch_add(1, Ordering::Relaxed);
            let _ = link.send_only(&Request::Cancel {
                id: cancel_id,
                target: id,
            });
        });
        let (producer, stream) = WatchStream::pair_with_on_drop(Some(on_drop));
        thread::spawn(move || {
            for response in buffered.into_iter().chain(responses) {
                match response {
                    Response::FsWatchEvent { event, .. } => {
                        for project_event in project_watch_events(&event) {
                            producer.send(project_event);
                        }
                    }
                    Response::Exit { .. } | Response::Error { .. } => break,
                    _ => {}
                }
            }
        });
        Ok(stream)
    }

    /// Starts a host-side search under `root` (resolved like every other
    /// path), streaming hits as they are found. Returns the search id
    /// (for [`RemoteFs::cancel_search`]) and a receiver yielding one
    /// `Result` per hit; a daemon-side failure arrives as the final
    /// `Err`. Dropping the receiver stops the daemon's sink, which ends
    /// the search early; cancellation is the explicit alternative.
    pub fn search_stream(
        &self,
        root: &Path,
        pattern: &str,
        regex: bool,
        case_sensitive: bool,
        glob: Option<String>,
        max_results: Option<usize>,
    ) -> Result<(u64, mpsc::Receiver<Result<SearchHit, FsError>>), FsError> {
        let remote = self.remote_path(root)?;
        let id = self.alloc_id();
        let responses = self
            .link
            .stream(&Request::Search {
                id,
                root: remote,
                pattern: pattern.to_string(),
                regex,
                case_sensitive,
                glob,
                max_results,
            })
            .map_err(|error| {
                FsError::new(
                    FsErrorKind::Other,
                    root.to_path_buf(),
                    format!("remote link: {error}"),
                )
            })?;
        let (hits_tx, hits_rx) = mpsc::channel();
        let error_path = root.to_path_buf();
        thread::spawn(move || {
            for response in responses {
                match response {
                    Response::SearchResult { hit, .. } => {
                        if hits_tx.send(Ok(hit)).is_err() {
                            break;
                        }
                    }
                    Response::Exit { .. } => break,
                    Response::Error { code, message, .. } => {
                        let _ = hits_tx.send(Err(map_daemon_error(code, &message, &error_path)));
                        break;
                    }
                    _ => {}
                }
            }
        });
        Ok((id, hits_rx))
    }

    /// Cancels a running search started with [`RemoteFs::search_stream`];
    /// its receiver ends after the daemon's terminal frame. Cancelling
    /// a finished id is harmless.
    pub fn cancel_search(&self, id: u64) {
        let _ = self.link.send_only(&Request::Cancel {
            id: self.alloc_id(),
            target: id,
        });
    }

    /// Collects a whole host-side search into a `Vec`. Prefer
    /// [`RemoteFs::search_stream`] for large trees, where holding every
    /// hit in memory is the wrong default.
    pub fn search_all(
        &self,
        root: &Path,
        pattern: &str,
        regex: bool,
        case_sensitive: bool,
        glob: Option<String>,
        max_results: Option<usize>,
    ) -> Result<Vec<SearchHit>, FsError> {
        let (_id, hits) =
            self.search_stream(root, pattern, regex, case_sensitive, glob, max_results)?;
        hits.into_iter().collect()
    }
}

impl<L: RemoteLink> Fs for RemoteFs<L> {
    fn read<'a>(&'a self, path: &'a Path) -> FsFuture<'a, Result<Vec<u8>, FsError>> {
        Box::pin(async move { self.read_inner(path) })
    }

    fn write_atomic<'a>(
        &'a self,
        path: &'a Path,
        data: &'a [u8],
    ) -> FsFuture<'a, Result<(), FsError>> {
        Box::pin(async move { self.write_inner(path, data) })
    }

    fn metadata<'a>(&'a self, path: &'a Path) -> FsFuture<'a, Result<ProjectMetadata, FsError>> {
        Box::pin(async move { self.metadata_inner(path) })
    }

    fn read_dir<'a>(
        &'a self,
        path: &'a Path,
    ) -> FsFuture<'a, Result<Vec<ProjectDirEntry>, FsError>> {
        Box::pin(async move { self.read_dir_inner(path) })
    }

    fn create_dir_all<'a>(&'a self, path: &'a Path) -> FsFuture<'a, Result<(), FsError>> {
        Box::pin(async move { self.create_dir_all_inner(path) })
    }

    fn rename<'a>(&'a self, from: &'a Path, to: &'a Path) -> FsFuture<'a, Result<(), FsError>> {
        Box::pin(async move { self.rename_inner(from, to) })
    }

    fn remove<'a>(&'a self, path: &'a Path) -> FsFuture<'a, Result<(), FsError>> {
        Box::pin(async move { self.remove_inner(path) })
    }

    fn watch<'a>(&'a self, path: &'a Path) -> FsFuture<'a, Result<WatchStream, FsError>> {
        Box::pin(async move { self.watch_inner(path) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kestrel_project::fs::block_on;
    use notify::event::{AccessKind, CreateKind, DataChange, RemoveKind};

    use std::time::Instant;

    /// A unique temp directory, removed on drop.
    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new() -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "kestrel-remote-fs-test-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            TempRoot(path)
        }

        fn write(&self, relative: &str, data: &[u8]) -> PathBuf {
            let path = self.0.join(relative);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(&path, data).unwrap();
            path
        }

        fn path_string(&self) -> String {
            self.0.to_string_lossy().into_owned()
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn write_atomic_long_filename_at_name_max() {
        // Regression (issue #505): temp-name overflow made 255-byte
        // filenames unwritable through the daemon writer; the temp
        // name is truncated to fit.
        let root = TempRoot::new();
        let name = format!("{}.txt", "a".repeat(251));
        assert_eq!(name.len(), 255);
        let file = root.0.join(&name);
        write_atomic(&file, b"data").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"data");
        write_atomic(&file, b"x").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"x");
        let names: Vec<String> = std::fs::read_dir(&root.0)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, [name]);
    }

    #[cfg(unix)]
    #[test]
    fn write_atomic_refuses_readonly_file() {
        // Regression (issue #562): the daemon writer renamed over a
        // 0o444 file happily, where LocalFs/FakeFs refuse the save
        // untouched (issue #504) — the Fs trait contract diverged
        // per backend.
        use std::os::unix::fs::PermissionsExt;
        let root = TempRoot::new();
        let file = root.write("ro.txt", b"original");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o444)).unwrap();
        let err = write_atomic(&file, b"clobber").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(std::fs::read(&file).unwrap(), b"original");
        let names: Vec<String> = std::fs::read_dir(&root.0)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["ro.txt"], "no temp litter from the refused save");
    }

    #[test]
    fn write_atomic_skips_stale_temp_names_from_crashed_daemon() {
        // Regression (issue #653, mirroring #586): a temp left by a
        // daemon that died mid-write collides with the replayed
        // counter sequence after a pid-reusing restart. The write
        // must skip to a free name instead of failing AlreadyExists,
        // and must not delete the stale file it collided with.
        let root = TempRoot::new();
        let file = root.write("f.txt", b"old");
        let next = TEMP_COUNTER.load(Ordering::Relaxed);
        let mut planted = Vec::new();
        for c in next..next + 8 {
            let name = format!(
                "{ATOMIC_TEMP_PREFIX}{}-{}-{}",
                std::process::id(),
                c,
                "f.txt"
            );
            std::fs::write(root.0.join(&name), b"stale").unwrap();
            planted.push(name);
        }
        write_atomic(&file, b"new content").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"new content");
        for name in &planted {
            assert_eq!(
                std::fs::read(root.0.join(name)).unwrap(),
                b"stale",
                "stale temp {name} must be left untouched"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn daemon_read_and_write_refuse_fifo_paths() {
        // Regression (issue #653, mirroring #590/#651): an FsRead on
        // a FIFO blocked the handler in `open(2)`, an atomic FsWrite
        // rename-replaced the node, and a plain FsWrite blocked
        // opening it. All three must refuse promptly with
        // InvalidInput and leave the FIFO intact.
        use std::os::unix::fs::FileTypeExt;
        let root = TempRoot::new();
        let fifo = root.0.join("pipe");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("spawn mkfifo");
        assert!(status.success(), "mkfifo failed");
        let err = write_atomic(&fifo, b"data").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        let fs = daemon(&root);
        let (tx, rx) = collector();
        let base = root.path_string();
        let pipe = format!("{base}/pipe");
        for request in [
            Request::FsRead {
                id: 1,
                path: pipe.clone(),
                offset: None,
                max_bytes: None,
            },
            Request::FsWrite {
                id: 2,
                path: pipe.clone(),
                data: "data".to_string(),
                atomic: true,
            },
            Request::FsWrite {
                id: 3,
                path: pipe,
                data: "data".to_string(),
                atomic: false,
            },
        ] {
            assert!(fs.handle(&request, &tx));
            let (code, message) = error_parts(&next_response(&rx));
            assert_eq!(code, ErrorCode::InvalidInput, "{message}");
        }
        let md = std::fs::symlink_metadata(&fifo).unwrap();
        assert!(md.file_type().is_fifo(), "the FIFO must survive");
        let names: Vec<String> = std::fs::read_dir(&root.0)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["pipe"], "no temp litter from refused writes");
    }

    /// Regression (issue #717): a plain (non-atomic) FsWrite
    /// through a dangling final symlink used to follow the link
    /// and create its target — outside the roots when the link
    /// pointed there — because only the atomic flavour refused
    /// dangling links (#568). FsCopy overwrite onto a dangling
    /// destination had the same escape via std::fs::copy.
    #[cfg(unix)]
    #[test]
    fn plain_write_and_copy_refuse_dangling_symlinks() {
        use std::os::unix::fs::symlink;
        let root = TempRoot::new();
        let outside = TempRoot::new();
        let outside_target = outside.0.join("escaped.txt");
        symlink(&outside_target, root.0.join("dangle.txt")).unwrap();
        root.write("src.txt", b"copy-me");
        symlink(outside.0.join("escaped2.txt"), root.0.join("dangle2.txt")).unwrap();
        // A dangling link whose target would land *inside* the
        // root refuses too (atomic-flavour parity, #568/#507).
        symlink(root.0.join("missing.txt"), root.0.join("dangle3.txt")).unwrap();

        let fs = daemon(&root);
        let (tx, rx) = collector();
        let base = root.path_string();
        for (id, name, atomic) in [
            (1, "dangle.txt", false),
            (2, "dangle.txt", true),
            (3, "dangle3.txt", false),
        ] {
            let req = Request::FsWrite {
                id,
                path: format!("{base}/{name}"),
                data: "pwned".to_string(),
                atomic,
            };
            assert!(fs.handle(&req, &tx));
            let (code, message) = error_parts(&next_response(&rx));
            assert_eq!(code, ErrorCode::InvalidInput, "{message}");
        }
        assert!(
            !outside_target.exists(),
            "outside target must not be created"
        );
        assert!(!root.0.join("missing.txt").exists());

        // FsCopy overwrite onto a dangling destination refuses
        // and creates nothing on either side of the link.
        let resp = daemon_call(
            &fs,
            &Request::FsCopy {
                id: 4,
                path: format!("{base}/src.txt"),
                to: format!("{base}/dangle2.txt"),
                overwrite: true,
            },
        );
        let (code, message) = error_parts(&resp);
        assert_eq!(code, ErrorCode::InvalidInput, "{message}");
        assert!(!outside.0.join("escaped2.txt").exists());

        // A *live* symlink still works on the plain flavour: the
        // write lands on the (contained) target and the link is
        // preserved.
        root.write("real.txt", b"old");
        symlink(root.0.join("real.txt"), root.0.join("live.txt")).unwrap();
        let req = Request::FsWrite {
            id: 5,
            path: format!("{base}/live.txt"),
            data: "through".to_string(),
            atomic: false,
        };
        assert!(fs.handle(&req, &tx));
        assert!(matches!(next_response(&rx), Response::Ack { id: 5 }));
        assert_eq!(std::fs::read(root.0.join("real.txt")).unwrap(), b"through");
        assert!(root
            .0
            .join("live.txt")
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink());
    }

    /// Regression (issue #717): FsCopy overwrite applies the
    /// write paths' destination refusals — a read-only regular
    /// destination (#562 parity; fs::copy truncates it when the
    /// daemon runs as root) and a non-regular destination (a
    /// FIFO would block fs::copy's open forever).
    #[cfg(unix)]
    #[test]
    fn copy_overwrite_refuses_readonly_and_nonregular_destinations() {
        use std::os::unix::fs::{FileTypeExt, PermissionsExt};
        let root = TempRoot::new();
        root.write("src.txt", b"copy-me");
        root.write("readonly.txt", b"keep me");
        std::fs::set_permissions(
            root.0.join("readonly.txt"),
            std::fs::Permissions::from_mode(0o444),
        )
        .unwrap();
        let status = std::process::Command::new("mkfifo")
            .arg(root.0.join("pipe"))
            .status()
            .expect("spawn mkfifo");
        assert!(status.success(), "mkfifo failed");

        let fs = daemon(&root);
        let base = root.path_string();
        let copy_to = |id: u64, name: &str| {
            daemon_call(
                &fs,
                &Request::FsCopy {
                    id,
                    path: format!("{base}/src.txt"),
                    to: format!("{base}/{name}"),
                    overwrite: true,
                },
            )
        };

        let (code, message) = error_parts(&copy_to(1, "readonly.txt"));
        assert_eq!(code, ErrorCode::PermissionDenied, "{message}");
        assert_eq!(
            std::fs::read(root.0.join("readonly.txt")).unwrap(),
            b"keep me"
        );

        let (code, message) = error_parts(&copy_to(2, "pipe"));
        assert_eq!(code, ErrorCode::InvalidInput, "{message}");
        assert!(root
            .0
            .join("pipe")
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_fifo());

        // Restore writability so TempRoot cleanup cannot fail.
        let _ = std::fs::set_permissions(
            root.0.join("readonly.txt"),
            std::fs::Permissions::from_mode(0o644),
        );
    }

    /// Regression (issue #704): `..` (or any further component)
    /// after a symlink to a *file* must refuse NotFound like the
    /// OS (ENOTDIR) instead of popping the link name lexically
    /// and serving/writing the sibling at root/secret.txt. A
    /// path that merely ends at the link still resolves.
    #[cfg(unix)]
    #[test]
    fn resolve_through_symlinked_file_refuses() {
        use std::os::unix::fs::symlink;
        let root = TempRoot::new();
        root.write("secret.txt", b"ROOT-SECRET");
        root.write("sub/real.txt", b"real");
        symlink(root.0.join("sub/real.txt"), root.0.join("link.txt")).unwrap();
        let fs = daemon(&root);
        let base = root.path_string();

        // Absolute `..` spelling and a further normal component.
        for spelling in [
            format!("{base}/link.txt/../secret.txt"),
            format!("{base}/link.txt/child.txt"),
        ] {
            let (code, _) = fs.resolve(&spelling).unwrap_err();
            assert_eq!(code, ErrorCode::NotFound, "{spelling}");
        }
        // Relative spelling refuses too.
        let (code, _) = fs.resolve("link.txt/../secret.txt").unwrap_err();
        assert_eq!(code, ErrorCode::NotFound);

        // Ending at the link itself still resolves (downstream
        // read/stat follow it deliberately).
        assert_eq!(
            fs.resolve(&format!("{base}/link.txt")).unwrap(),
            root.0.join("link.txt")
        );

        // The client refuses read and write through the link as
        // well, and the decoy sibling is never served or touched.
        let remote_fs = remote(&root);
        assert_eq!(
            block_on(remote_fs.read(Path::new("link.txt/../secret.txt")))
                .unwrap_err()
                .kind(),
            FsErrorKind::NotFound
        );
        assert_eq!(
            block_on(remote_fs.write_atomic(Path::new("link.txt/../evil.txt"), b"pwned"))
                .unwrap_err()
                .kind(),
            FsErrorKind::NotFound
        );
        assert!(!root.0.join("evil.txt").exists());
        assert!(!root.0.join("sub/evil.txt").exists());
        assert_eq!(
            std::fs::read(root.0.join("secret.txt")).unwrap(),
            b"ROOT-SECRET"
        );
    }

    fn daemon(root: &TempRoot) -> Arc<DaemonFs> {
        Arc::new(DaemonFs::new([root.0.clone()]).unwrap())
    }

    fn remote(root: &TempRoot) -> RemoteFs<PipeLink> {
        RemoteFs::new(Arc::new(in_process_link(daemon(root))), root.0.clone())
    }

    /// Drains a bounded daemon channel onto an unbounded one so tests
    /// can receive with timeouts without the daemon ever blocking.
    fn collector() -> (SyncSender<Response>, mpsc::Receiver<Response>) {
        let (tx, rx) = std::sync::mpsc::sync_channel(64);
        let (forward_tx, forward_rx) = mpsc::channel();
        thread::spawn(move || {
            while let Ok(response) = rx.recv() {
                if forward_tx.send(response).is_err() {
                    break;
                }
            }
        });
        (tx, forward_rx)
    }

    fn next_response(rx: &mpsc::Receiver<Response>) -> Response {
        rx.recv_timeout(Duration::from_secs(15))
            .expect("timed out waiting for a daemon response")
    }

    /// Waits until a response for `id` satisfies `predicate`, returning
    /// every response seen for that id meanwhile.
    fn until(
        rx: &mpsc::Receiver<Response>,
        id: u64,
        mut predicate: impl FnMut(&[Response]) -> bool,
    ) -> Vec<Response> {
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut seen = Vec::new();
        while !predicate(&seen) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "timed out; seen: {seen:?}");
            match rx.recv_timeout(remaining) {
                Ok(response) if response.id() == id => seen.push(response),
                Ok(_) => {}
                Err(error) => panic!("waiting for id {id}: {error}; seen: {seen:?}"),
            }
        }
        seen
    }

    fn error_parts(response: &Response) -> (ErrorCode, String) {
        match response {
            Response::Error { code, message, .. } => (*code, message.clone()),
            other => panic!("expected Error, got {other:?}"),
        }
    }

    #[test]
    fn resolve_accepts_paths_inside_the_root() {
        let root = TempRoot::new();
        root.write("src/main.rs", b"fn main() {}\n");
        let fs = daemon(&root);
        let base = root.path_string();
        assert!(fs.resolve(&format!("{base}/src/main.rs")).is_ok());
        assert!(fs.resolve(&format!("{base}/src/../src/main.rs")).is_ok());
        assert!(fs.resolve(&format!("{base}/new/file.rs")).is_ok());
        assert!(fs.resolve(&base).is_ok());
        assert!(fs.resolve("src/main.rs").is_ok());
        assert!(fs.resolve("./src/main.rs").is_ok());
    }

    #[test]
    fn resolve_rejects_escapes_and_sibling_prefixes() {
        let root = TempRoot::new();
        let fs = daemon(&root);
        let base = root.path_string();
        for raw in [
            format!("{base}-evil/main.rs"),
            format!("{base}/../outside.rs"),
            "/etc/passwd".to_string(),
            "../outside.rs".to_string(),
            "src/../../outside.rs".to_string(),
            String::new(),
        ] {
            let (code, _) = fs.resolve(&raw).unwrap_err();
            assert!(
                matches!(code, ErrorCode::Forbidden | ErrorCode::InvalidInput),
                "{raw:?} resolved unexpectedly or with {code:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn resolve_rejects_symlink_escapes_but_allows_alias_prefixes() {
        use std::os::unix::fs::symlink;
        let root = TempRoot::new();
        let outside = TempRoot::new();
        outside.write("secret.txt", b"secret\n");
        root.write("real/file.txt", b"hi\n");
        symlink(outside.0.join("secret.txt"), root.0.join("escape.txt")).unwrap();
        symlink(&outside.0, root.0.join("escape-dir")).unwrap();
        symlink(root.0.join("real"), root.0.join("alias")).unwrap();

        let fs = daemon(&root);
        let base = root.path_string();
        let (code, message) = fs.resolve(&format!("{base}/escape.txt")).unwrap_err();
        assert_eq!(code, ErrorCode::Forbidden);
        assert!(message.contains("symlink"), "{message}");
        assert_eq!(
            fs.resolve(&format!("{base}/escape-dir/secret.txt"))
                .unwrap_err()
                .0,
            ErrorCode::Forbidden
        );
        // An alias that lands back inside the root resolves, and the
        // lexical form is preserved for the client.
        assert_eq!(
            fs.resolve(&format!("{base}/alias/file.txt")).unwrap(),
            root.0.join("alias/file.txt")
        );
    }

    /// Regression (issue #569): `..` after a symlink component
    /// resolves against the post-symlink parent (OS semantics, like
    /// LocalFs #511), on both the daemon resolve and the client
    /// wire path. The escaping variant refuses instead of serving
    /// the lexical decoy file.
    #[cfg(unix)]
    #[test]
    fn resolve_dotdot_after_symlink_uses_os_semantics() {
        use std::os::unix::fs::symlink;
        let root = TempRoot::new();
        root.write("secret.txt", b"ROOT-SECRET");
        root.write("sub/secret.txt", b"SUB-SECRET");
        root.write("outside/keep.txt", b"keep");
        symlink(root.0.join("outside"), root.0.join("sub/linkout")).unwrap();

        // Daemon resolve: the returned path denotes the OS file.
        let fs = daemon(&root);
        let base = root.path_string();
        let resolved = fs
            .resolve(&format!("{base}/sub/linkout/../secret.txt"))
            .unwrap();
        assert_eq!(std::fs::read(&resolved).unwrap(), b"ROOT-SECRET");
        assert_eq!(
            std::fs::read(root.0.join("sub/linkout/../secret.txt")).unwrap(),
            b"ROOT-SECRET",
            "daemon resolution matches std::fs on the identical path"
        );

        // Client read + write through the same spelling: the
        // unnormalised wire path must land on root/secret.txt and
        // create root/new.txt (not the sub/ decoys).
        let remote_fs = remote(&root);
        assert_eq!(
            block_on(remote_fs.read(Path::new("sub/linkout/../secret.txt"))).unwrap(),
            b"ROOT-SECRET"
        );
        block_on(remote_fs.write_atomic(Path::new("sub/linkout/../new.txt"), b"new")).unwrap();
        assert_eq!(std::fs::read(root.0.join("new.txt")).unwrap(), b"new");
        assert!(!root.0.join("sub/new.txt").exists());

        // Escape variant: escapelink points at a directory outside
        // the roots, so the real target of
        // `sub/escapelink/../secret.txt` (the holder dir's
        // secret.txt) is outside — refuse rather than serving the
        // lexical sub/secret.txt decoy.
        let holder = TempRoot::new();
        holder.write("inner/secret.txt", b"HOLDER-SECRET");
        symlink(holder.0.join("inner"), root.0.join("sub/escapelink")).unwrap();
        let (code, _) = fs
            .resolve(&format!("{base}/sub/escapelink/../secret.txt"))
            .unwrap_err();
        assert_eq!(code, ErrorCode::Forbidden);
        assert!(block_on(remote_fs.read(Path::new("sub/escapelink/../secret.txt"))).is_err());
        // The decoy was never served or touched.
        assert_eq!(
            std::fs::read(root.0.join("sub/secret.txt")).unwrap(),
            b"SUB-SECRET"
        );
    }

    /// Regression (issue #831): the `./` spelling of the #569
    /// case — `sub/dirlink/./../secret.txt` must still resolve
    /// against the symlink target's parent (OS semantics), not
    /// lexically to `sub/secret.txt`. A `.` component pops nothing
    /// on the OS, so it must not disarm the walk's divergence.
    #[cfg(unix)]
    #[test]
    fn resolve_dotdot_after_symlink_with_dot_uses_os_semantics() {
        use std::os::unix::fs::symlink;
        let root = TempRoot::new();
        root.write("secret.txt", b"ROOT-SECRET");
        root.write("sub/secret.txt", b"SUB-SECRET");
        root.write("outside/keep.txt", b"keep");
        symlink(root.0.join("outside"), root.0.join("sub/dirlink")).unwrap();

        // Daemon resolve: the returned path denotes the OS file.
        // (Compare contents, not the exact path: a diverged
        // resolution returns the canonical real path, which on
        // macOS spells alias prefixes like `/var` as `/private/var`.)
        let fs = daemon(&root);
        let base = root.path_string();
        let resolved = fs
            .resolve(&format!("{base}/sub/dirlink/./../secret.txt"))
            .unwrap();
        assert_eq!(std::fs::read(&resolved).unwrap(), b"ROOT-SECRET");
        assert_eq!(
            std::fs::read(root.0.join("sub/dirlink/./../secret.txt")).unwrap(),
            b"ROOT-SECRET",
            "daemon resolution matches std::fs on the identical path"
        );
        // A plain `./` traversal through the directory link (no
        // `..`) still resolves to the target's child.
        let resolved = fs
            .resolve(&format!("{base}/sub/dirlink/./keep.txt"))
            .unwrap();
        assert_eq!(std::fs::read(&resolved).unwrap(), b"keep");

        // Client read + write through the same spelling: land on
        // root/secret.txt and create root/new.txt (not sub/ decoys).
        let remote_fs = remote(&root);
        assert_eq!(
            block_on(remote_fs.read(Path::new("sub/dirlink/./../secret.txt"))).unwrap(),
            b"ROOT-SECRET"
        );
        block_on(remote_fs.write_atomic(Path::new("sub/dirlink/./../new.txt"), b"new")).unwrap();
        assert_eq!(std::fs::read(root.0.join("new.txt")).unwrap(), b"new");
        assert!(!root.0.join("sub/new.txt").exists());

        // Escape variant with `./`: refuse rather than serving the
        // lexical sub/secret.txt decoy.
        let holder = TempRoot::new();
        holder.write("inner/secret.txt", b"HOLDER-SECRET");
        symlink(holder.0.join("inner"), root.0.join("sub/escapelink")).unwrap();
        let (code, _) = fs
            .resolve(&format!("{base}/sub/escapelink/./../secret.txt"))
            .unwrap_err();
        assert_eq!(code, ErrorCode::Forbidden);
        assert!(block_on(remote_fs.read(Path::new("sub/escapelink/./../secret.txt"))).is_err());
        assert_eq!(
            std::fs::read(root.0.join("sub/secret.txt")).unwrap(),
            b"SUB-SECRET"
        );
    }

    /// Regression (issue #831): the `./` spelling of the #704
    /// case — a further component after a symlink to a *file*
    /// through a `.` (`sub/link.txt/./../secret.txt`,
    /// `sub/link.txt/./child`) must still refuse NotFound like
    /// the OS (ENOTDIR) instead of popping the link name
    /// lexically and serving/writing the sibling. The #704/#804
    /// refuse stance stands. A path that merely ends at the link
    /// still resolves.
    #[cfg(unix)]
    #[test]
    fn resolve_through_symlinked_file_with_dot_refuses() {
        use std::os::unix::fs::symlink;
        let root = TempRoot::new();
        root.write("secret.txt", b"ROOT-SECRET");
        root.write("sub/secret.txt", b"SUB-SECRET");
        root.write("sub/real.txt", b"real");
        symlink(root.0.join("sub/real.txt"), root.0.join("sub/link.txt")).unwrap();
        let fs = daemon(&root);
        let base = root.path_string();

        // Absolute `./..` and `./child` spellings, plus relative.
        for spelling in [
            format!("{base}/sub/link.txt/./../secret.txt"),
            format!("{base}/sub/link.txt/./child.txt"),
        ] {
            let (code, _) = fs.resolve(&spelling).unwrap_err();
            assert_eq!(code, ErrorCode::NotFound, "{spelling}");
        }
        let (code, _) = fs.resolve("sub/link.txt/./../secret.txt").unwrap_err();
        assert_eq!(code, ErrorCode::NotFound);
        let (code, _) = fs.resolve("sub/link.txt/./child.txt").unwrap_err();
        assert_eq!(code, ErrorCode::NotFound);

        // Ending at the link itself still resolves (downstream
        // read/stat follow it deliberately).
        assert_eq!(
            fs.resolve(&format!("{base}/sub/link.txt")).unwrap(),
            root.0.join("sub/link.txt")
        );

        // The client refuses read and write through the `./`
        // spelling as well, and the decoy siblings are never
        // served or touched.
        let remote_fs = remote(&root);
        assert_eq!(
            block_on(remote_fs.read(Path::new("sub/link.txt/./../secret.txt")))
                .unwrap_err()
                .kind(),
            FsErrorKind::NotFound
        );
        assert_eq!(
            block_on(remote_fs.write_atomic(Path::new("sub/link.txt/./../evil.txt"), b"pwned"))
                .unwrap_err()
                .kind(),
            FsErrorKind::NotFound
        );
        assert!(!root.0.join("evil.txt").exists());
        assert!(!root.0.join("sub/evil.txt").exists());
        assert_eq!(
            std::fs::read(root.0.join("sub/secret.txt")).unwrap(),
            b"SUB-SECRET"
        );
        assert_eq!(
            std::fs::read(root.0.join("secret.txt")).unwrap(),
            b"ROOT-SECRET"
        );
    }

    /// Regression (issue #670; `LocalFs` parity with #587/#608):
    /// `..` (or any further component) after a *dangling* symlink
    /// must refuse NotFound
    /// like the OS and like `LocalFs` (#608), instead of the
    /// daemon walk keeping the lexical path when canonicalise
    /// fails and popping the link name to serve/write the
    /// lexical sibling. A path that merely *ends* at the dangling
    /// link keeps resolving (the #507 save refusal / #567
    /// remove-on-the-link behaviours apply downstream).
    #[cfg(unix)]
    #[test]
    fn resolve_through_dangling_symlink_is_not_found() {
        use std::os::unix::fs::symlink;
        let root = TempRoot::new();
        root.write("secret.txt", b"ROOT-SECRET");
        symlink("missing-target", root.0.join("link")).unwrap();

        let fs = daemon(&root);
        let base = root.path_string();

        // Daemon resolve: `link/../secret.txt` traverses the
        // dangling link, so it refuses rather than resolving to
        // the lexical sibling `root/secret.txt`.
        for raw in [
            format!("{base}/link/../secret.txt"),
            format!("{base}/link/written.txt"),
        ] {
            let (code, message) = fs.resolve(&raw).unwrap_err();
            assert_eq!(code, ErrorCode::NotFound, "{raw:?} ({message})");
            assert!(message.contains("dangling"), "{raw:?}: {message}");
        }
        // Ending at the dangling link still resolves.
        assert_eq!(
            fs.resolve(&format!("{base}/link")).unwrap(),
            root.0.join("link")
        );

        // Client parity: reads and writes through the dangling
        // link refuse NotFound and create nothing at the lexical
        // sibling (or at the link's missing target).
        let remote_fs = remote(&root);
        assert_eq!(
            block_on(remote_fs.read(Path::new("link/../secret.txt")))
                .unwrap_err()
                .kind(),
            FsErrorKind::NotFound
        );
        assert_eq!(
            block_on(remote_fs.write_atomic(Path::new("link/../evil.txt"), b"pwned"))
                .unwrap_err()
                .kind(),
            FsErrorKind::NotFound
        );
        assert!(!root.0.join("evil.txt").exists());
        assert_eq!(
            block_on(remote_fs.write_atomic(Path::new("link/written.txt"), b"pwned"))
                .unwrap_err()
                .kind(),
            FsErrorKind::NotFound
        );
        assert!(!root.0.join("written.txt").exists());
        assert!(!root.0.join("missing-target").exists());
        assert_eq!(
            std::fs::read(root.0.join("secret.txt")).unwrap(),
            b"ROOT-SECRET"
        );
    }

    #[test]
    fn daemon_stat_list_read_write_roundtrip() {
        let root = TempRoot::new();
        root.write("src/main.rs", b"fn main() {}\n");
        root.write(".hidden", b"h");
        let fs = daemon(&root);
        let (tx, rx) = collector();
        let base = root.path_string();

        assert!(fs.handle(
            &Request::FsStat {
                id: 1,
                path: format!("{base}/src/main.rs"),
            },
            &tx
        ));
        match next_response(&rx) {
            Response::FsStatResult { stat, .. } => {
                assert_eq!(stat.kind, FsKind::File);
                assert_eq!(stat.size, Some(13));
                assert!(!stat.readonly);
                assert!(stat.modified_unix_secs.is_some());
            }
            other => panic!("expected FsStatResult, got {other:?}"),
        }

        // Offset + max_bytes slicing, eof only at the true end.
        assert!(fs.handle(
            &Request::FsRead {
                id: 2,
                path: format!("{base}/src/main.rs"),
                offset: Some(3),
                max_bytes: Some(4),
            },
            &tx
        ));
        match next_response(&rx) {
            Response::FsReadResult { data, eof, .. } => {
                assert_eq!(data, "main");
                assert!(!eof);
            }
            other => panic!("expected FsReadResult, got {other:?}"),
        }

        // Atomic write creates the file with exact bytes (CRLF kept).
        assert!(fs.handle(
            &Request::FsWrite {
                id: 3,
                path: format!("{base}/src/other.rs"),
                data: "a\r\nb\r\n".to_string(),
                atomic: true,
            },
            &tx
        ));
        assert!(matches!(next_response(&rx), Response::Ack { id: 3 }));
        assert_eq!(
            std::fs::read(root.0.join("src/other.rs")).unwrap(),
            b"a\r\nb\r\n"
        );

        // Listings are sorted and honour the hidden filter.
        assert!(fs.handle(
            &Request::FsList {
                id: 4,
                path: format!("{base}/src"),
                include_hidden: false,
            },
            &tx
        ));
        match next_response(&rx) {
            Response::FsListResult { entries, .. } => {
                let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
                assert_eq!(names, ["main.rs", "other.rs"]);
                assert!(entries.iter().all(|entry| entry.kind == FsKind::File));
            }
            other => panic!("expected FsListResult, got {other:?}"),
        }
        assert!(fs.handle(
            &Request::FsList {
                id: 5,
                path: base.clone(),
                include_hidden: true,
            },
            &tx
        ));
        match next_response(&rx) {
            Response::FsListResult { entries, .. } => {
                assert!(entries.iter().any(|entry| entry.name == ".hidden"));
                assert!(entries.iter().any(|entry| entry.name == "src"));
            }
            other => panic!("expected FsListResult, got {other:?}"),
        }
    }

    #[test]
    fn daemon_read_rejects_binary_directories_and_missing_paths() {
        let root = TempRoot::new();
        root.write("bin.dat", &[0xff, 0xfe, 0x00, 0x01]);
        let fs = daemon(&root);
        let (tx, rx) = collector();
        let base = root.path_string();

        for (id, path, expect) in [
            (1_u64, format!("{base}/bin.dat"), ErrorCode::InvalidInput),
            (2, base.clone(), ErrorCode::InvalidInput),
            (3, format!("{base}/missing.rs"), ErrorCode::NotFound),
        ] {
            assert!(fs.handle(
                &Request::FsRead {
                    id,
                    path,
                    offset: None,
                    max_bytes: None,
                },
                &tx
            ));
            let response = next_response(&rx);
            let (code, message) = error_parts(&response);
            assert_eq!(code, expect, "{message}");
            assert_eq!(response.id(), id);
        }
    }

    #[test]
    fn daemon_write_outside_the_root_is_forbidden_and_not_created() {
        let root = TempRoot::new();
        let outside = TempRoot::new();
        let fs = daemon(&root);
        let (tx, rx) = collector();
        let target = outside.0.join("pwned.txt");
        assert!(fs.handle(
            &Request::FsWrite {
                id: 9,
                path: target.to_string_lossy().into_owned(),
                data: "pwned\n".to_string(),
                atomic: true,
            },
            &tx
        ));
        let (code, _) = error_parts(&next_response(&rx));
        assert_eq!(code, ErrorCode::Forbidden);
        assert!(!target.exists());
    }

    #[test]
    fn daemon_search_streams_hits_then_one_terminal_exit() {
        let root = TempRoot::new();
        root.write("a.rs", b"let needle = 1;\nlet other = 2;\nNEEDLE\n");
        root.write("b.txt", b"needle in a text file\n");
        let fs = daemon(&root);
        let (tx, rx) = collector();

        assert!(fs.handle(
            &Request::Search {
                id: 41,
                root: root.path_string(),
                pattern: "needle".to_string(),
                regex: false,
                case_sensitive: false,
                glob: None,
                max_results: None,
            },
            &tx
        ));
        let frames = until(&rx, 41, |frames| {
            frames.last().is_some_and(Response::is_terminal)
        });
        let terminals: Vec<&Response> = frames.iter().filter(|r| r.is_terminal()).collect();
        assert_eq!(terminals.len(), 1);
        assert!(matches!(terminals[0], Response::Exit { code: 0, .. }));
        let mut hits: Vec<(String, u64, String)> = Vec::new();
        for frame in &frames {
            if let Response::SearchResult { hit, .. } = frame {
                hits.push((
                    Path::new(&hit.path)
                        .file_name()
                        .unwrap()
                        .to_string_lossy()
                        .into_owned(),
                    hit.line,
                    hit.text.clone(),
                ));
            }
        }
        hits.sort();
        assert_eq!(
            hits,
            [
                ("a.rs".to_string(), 1, "let needle = 1;".to_string()),
                ("a.rs".to_string(), 3, "NEEDLE".to_string()),
                ("b.txt".to_string(), 1, "needle in a text file".to_string()),
            ]
        );

        // The glob filter narrows the same search to Rust files.
        assert!(fs.handle(
            &Request::Search {
                id: 42,
                root: root.path_string(),
                pattern: "needle".to_string(),
                regex: false,
                case_sensitive: true,
                glob: Some("*.rs".to_string()),
                max_results: Some(1),
            },
            &tx
        ));
        let frames = until(&rx, 42, |frames| {
            frames.last().is_some_and(Response::is_terminal)
        });
        let hit_count = frames
            .iter()
            .filter(|r| matches!(r, Response::SearchResult { .. }))
            .count();
        assert_eq!(hit_count, 1);
        assert!(matches!(
            frames.last(),
            Some(Response::Exit { code: 0, .. })
        ));
    }

    #[test]
    fn daemon_search_errors_are_terminal_and_typed() {
        let root = TempRoot::new();
        root.write("a.rs", b"needle\n");
        let fs = daemon(&root);
        let (tx, rx) = collector();

        // A malformed regex fails in the search thread, as one Error.
        assert!(fs.handle(
            &Request::Search {
                id: 51,
                root: root.path_string(),
                pattern: "(".to_string(),
                regex: true,
                case_sensitive: true,
                glob: None,
                max_results: None,
            },
            &tx
        ));
        let frames = until(&rx, 51, |frames| {
            frames.last().is_some_and(Response::is_terminal)
        });
        assert_eq!(frames.len(), 1);
        assert_eq!(error_parts(&frames[0]).0, ErrorCode::InvalidInput);

        // A root outside the configured roots is refused up front.
        let outside = TempRoot::new();
        assert!(fs.handle(
            &Request::Search {
                id: 52,
                root: outside.path_string(),
                pattern: "needle".to_string(),
                regex: false,
                case_sensitive: true,
                glob: None,
                max_results: None,
            },
            &tx
        ));
        let (code, _) = error_parts(&next_response(&rx));
        assert_eq!(code, ErrorCode::Forbidden);
    }

    #[test]
    fn notify_translation_maps_kinds_and_filters_noise() {
        let watch = Path::new("/work/src");
        let created = |path: &str| Response::FsWatchEvent {
            id: 7,
            event: ProtoWatchEvent::Created {
                path: path.to_string(),
            },
        };
        let event = |kind: NotifyEventKind, paths: &[&str]| {
            let mut event = NotifyEvent::new(kind);
            for path in paths {
                event = event.add_path(PathBuf::from(path));
            }
            translate_notify_event(&event, 7, watch, true)
        };

        assert_eq!(
            event(
                NotifyEventKind::Create(CreateKind::File),
                &["/work/src/new.rs"]
            ),
            [created("/work/src/new.rs")]
        );
        assert_eq!(
            event(
                NotifyEventKind::Modify(ModifyKind::Data(DataChange::Content)),
                &["/work/src/new.rs"]
            ),
            [Response::FsWatchEvent {
                id: 7,
                event: ProtoWatchEvent::Modified {
                    path: "/work/src/new.rs".to_string(),
                },
            }]
        );
        assert_eq!(
            event(
                NotifyEventKind::Remove(RemoveKind::File),
                &["/work/src/new.rs"]
            ),
            [Response::FsWatchEvent {
                id: 7,
                event: ProtoWatchEvent::Removed {
                    path: "/work/src/new.rs".to_string(),
                },
            }]
        );
        assert_eq!(
            event(
                NotifyEventKind::Modify(ModifyKind::Name(RenameMode::Both)),
                &["/work/src/a.rs", "/work/src/b.rs"]
            ),
            [Response::FsWatchEvent {
                id: 7,
                event: ProtoWatchEvent::Renamed {
                    from: "/work/src/a.rs".to_string(),
                    to: "/work/src/b.rs".to_string(),
                },
            }]
        );
        // A rename out of the tree degrades to a removal inside it.
        assert_eq!(
            event(
                NotifyEventKind::Modify(ModifyKind::Name(RenameMode::Both)),
                &["/work/src/a.rs", "/elsewhere/b.rs"]
            ),
            [Response::FsWatchEvent {
                id: 7,
                event: ProtoWatchEvent::Removed {
                    path: "/work/src/a.rs".to_string(),
                },
            }]
        );
        // Access noise, own temp files and foreign paths are dropped.
        assert!(event(
            NotifyEventKind::Access(AccessKind::Read),
            &["/work/src/new.rs"]
        )
        .is_empty());
        assert!(event(
            NotifyEventKind::Create(CreateKind::File),
            &["/work/src/.kestrel-tmp-1-2-new.rs"]
        )
        .is_empty());
        assert!(event(
            NotifyEventKind::Create(CreateKind::File),
            &["/elsewhere/new.rs"]
        )
        .is_empty());

        // Non-recursive watches see immediate children only.
        let shallow = {
            let ev = NotifyEvent::new(NotifyEventKind::Create(CreateKind::File))
                .add_path(PathBuf::from("/work/src/sub/deep.rs"));
            translate_notify_event(&ev, 7, watch, false)
        };
        assert!(shallow.is_empty());
    }

    #[test]
    fn daemon_watch_forwards_events_and_cancel_ends_the_stream() {
        let root = TempRoot::new();
        let fs = daemon(&root);
        let (tx, rx) = collector();

        assert!(fs.handle(
            &Request::FsWatch {
                id: 31,
                path: root.path_string(),
                recursive: true,
            },
            &tx
        ));
        root.write("watched.txt", b"hello\n");
        let frames = until(&rx, 31, |frames| {
            frames.iter().any(|r| {
                matches!(
                    r,
                    Response::FsWatchEvent {
                        event: ProtoWatchEvent::Created { path },
                        ..
                    } if path.ends_with("watched.txt")
                )
            })
        });
        assert!(frames.iter().any(|r| matches!(
            r,
            Response::FsWatchEvent {
                event: ProtoWatchEvent::Created { path },
                ..
            } if path.ends_with("watched.txt")
        )));

        // Cancel returns false (the caller sends the Ack) but ends our
        // stream with a Cancelled terminal under the watch id.
        assert!(!fs.handle(&Request::Cancel { id: 99, target: 31 }, &tx));
        let frames = until(&rx, 31, |frames| {
            frames.last().is_some_and(Response::is_terminal)
        });
        assert_eq!(error_parts(frames.last().unwrap()).0, ErrorCode::Cancelled);
    }

    #[test]
    fn daemon_read_slice_edges_land_on_char_boundaries() {
        // Bytes: a a a é(0xC3 0xA9) b b b — chunk edges at offsets
        // 4 (mid-é) and 4-as-start (mid-é) must not make a valid
        // UTF-8 file unreadable.
        let root = TempRoot::new();
        root.write("u.txt", "aaaébbb".as_bytes());
        let fs = daemon(&root);
        let (tx, rx) = collector();
        let path = format!("{}/u.txt", root.path_string());
        let read = |id: u64, offset: u64, max_bytes: usize| {
            assert!(fs.handle(
                &Request::FsRead {
                    id,
                    path: path.clone(),
                    offset: Some(offset),
                    max_bytes: Some(max_bytes),
                },
                &tx
            ));
            match next_response(&rx) {
                Response::FsReadResult { data, eof, .. } => (data, eof),
                other => panic!("expected FsReadResult, got {other:?}"),
            }
        };
        // Window [0,4) ends inside é: serve the complete prefix.
        let (data, eof) = read(1, 0, 4);
        assert_eq!((data.as_str(), eof), ("aaa", false));
        // Starting exactly at é reads it whole.
        let (data, eof) = read(2, 3, 2);
        assert_eq!((data.as_str(), eof), ("é", false));
        // Starting mid-é skips the partial char's continuation byte.
        let (data, eof) = read(3, 4, 4);
        assert_eq!((data.as_str(), eof), ("bbb", true));
        // At EOF: empty, eof.
        let (data, eof) = read(4, 8, 4);
        assert_eq!((data.as_str(), eof), ("", true));
    }

    #[test]
    fn daemon_read_serves_offset_slice_of_large_file() {
        let root = TempRoot::new();
        let mut content = Vec::with_capacity(2 * 1024 * 1024);
        while content.len() < 2 * 1024 * 1024 {
            content.extend_from_slice(b"0123456789");
        }
        root.write("big.txt", &content);
        let fs = daemon(&root);
        let (tx, rx) = collector();
        let offset: usize = 1024 * 1024 + 3;
        assert!(fs.handle(
            &Request::FsRead {
                id: 9,
                path: format!("{}/big.txt", root.path_string()),
                offset: Some(offset as u64),
                max_bytes: Some(10),
            },
            &tx
        ));
        match next_response(&rx) {
            Response::FsReadResult { data, eof, .. } => {
                assert_eq!(data.as_bytes(), &content[offset..offset + 10]);
                assert!(!eof);
            }
            other => panic!("expected FsReadResult, got {other:?}"),
        }
    }

    #[test]
    fn remote_read_spans_chunk_boundary_inside_character() {
        // The 1 MiB client chunk edge lands inside é's two bytes:
        // the daemon must shrink the first slice to the boundary
        // so the second read starts at é's first byte.
        let root = TempRoot::new();
        let mut content = vec![b'a'; READ_CHUNK - 1];
        content.extend_from_slice("é".as_bytes());
        content.extend_from_slice(b"tail");
        root.write("big.txt", &content);
        let fs = remote(&root);
        let read = block_on(fs.read(Path::new("big.txt"))).unwrap();
        assert_eq!(read, content);
    }

    #[test]
    fn remote_fs_roundtrip_over_pipes() {
        let root = TempRoot::new();
        std::fs::create_dir_all(root.0.join("src")).unwrap();
        let fs = remote(&root);

        block_on(fs.write_atomic(Path::new("src/main.rs"), b"fn main() {}\r\n")).unwrap();
        assert_eq!(
            block_on(fs.read(Path::new("src/main.rs"))).unwrap(),
            b"fn main() {}\r\n"
        );
        assert_eq!(
            block_on(fs.read_string(Path::new("src/main.rs"))).unwrap(),
            "fn main() {}\r\n"
        );
        assert!(block_on(fs.exists(Path::new("src/main.rs"))));
        assert!(!block_on(fs.exists(Path::new("src/missing.rs"))));

        let metadata = block_on(fs.metadata(Path::new("src/main.rs"))).unwrap();
        assert!(metadata.is_file && !metadata.is_dir);
        assert_eq!(metadata.len, 14);
        let dir = block_on(fs.metadata(Path::new("src"))).unwrap();
        assert!(dir.is_dir && !dir.is_file);

        // Directory entries are sorted and their paths feed straight
        // back into the same backend.
        block_on(fs.write_atomic(Path::new("src/lib.rs"), b"// lib\n")).unwrap();
        let entries = block_on(fs.read_dir(Path::new("src"))).unwrap();
        let names: Vec<String> = entries
            .iter()
            .map(|entry| entry.name.to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["lib.rs", "main.rs"]);
        assert_eq!(block_on(fs.read(&entries[0].path)).unwrap(), b"// lib\n");

        // Non-UTF-8 writes are refused client-side (protocol v1 text).
        let error = block_on(fs.write_atomic(Path::new("src/bin.rs"), &[0xff, 0x00])).unwrap_err();
        assert_eq!(error.kind(), FsErrorKind::InvalidData);

        // A write whose parent does not exist is NotFound, like LocalFs.
        let error = block_on(fs.write_atomic(Path::new("nope/x.txt"), b"x")).unwrap_err();
        assert_eq!(error.kind(), FsErrorKind::NotFound);

        // Protocol v2 (issue #515): the operations protocol v1 could
        // not express now ride the FsMutate mutations end to end.
        block_on(fs.create_dir_all(Path::new("new-dir/sub"))).unwrap();
        assert!(
            block_on(fs.metadata(Path::new("new-dir/sub")))
                .unwrap()
                .is_dir
        );
        block_on(fs.rename(Path::new("src/main.rs"), Path::new("src/other.rs"))).unwrap();
        assert!(!block_on(fs.exists(Path::new("src/main.rs"))));
        assert_eq!(
            block_on(fs.read(Path::new("src/other.rs"))).unwrap(),
            b"fn main() {}\r\n"
        );
        block_on(fs.remove(Path::new("src/other.rs"))).unwrap();
        assert!(!block_on(fs.exists(Path::new("src/other.rs"))));
    }

    /// Regression (issue #568): a daemon atomic save through a
    /// symlink used to replace the link with a regular file and
    /// leave the target stale. It now writes through the link like
    /// LocalFs: target updated (mode preserved), link intact. A
    /// dangling symlink is refused InvalidPath and survives; a
    /// symlink out of the roots is refused untouched.
    #[cfg(unix)]
    #[test]
    fn remote_atomic_write_symlink_semantics_match_localfs() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let root = TempRoot::new();
        let fs = remote(&root);
        root.write("real.txt", b"real");
        std::fs::set_permissions(
            root.0.join("real.txt"),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        symlink(root.0.join("real.txt"), root.0.join("link.txt")).unwrap();

        block_on(fs.write_atomic(Path::new("link.txt"), b"saved")).unwrap();
        assert_eq!(std::fs::read(root.0.join("real.txt")).unwrap(), b"saved");
        assert!(
            root.0
                .join("link.txt")
                .symlink_metadata()
                .unwrap()
                .file_type()
                .is_symlink(),
            "the link survives a through-save"
        );
        let mode = std::fs::metadata(root.0.join("real.txt"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "target mode preserved");

        // Dangling: refused, link intact, no target created.
        symlink(root.0.join("missing.txt"), root.0.join("dangling.txt")).unwrap();
        let error = block_on(fs.write_atomic(Path::new("dangling.txt"), b"saved")).unwrap_err();
        assert_eq!(error.kind(), FsErrorKind::InvalidPath);
        assert!(root
            .0
            .join("dangling.txt")
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(!root.0.join("missing.txt").exists());

        // Read-only target through a link: refused (#562 applies to
        // the target the write would land on), bytes untouched.
        root.write("ro.txt", b"generated");
        std::fs::set_permissions(
            root.0.join("ro.txt"),
            std::fs::Permissions::from_mode(0o444),
        )
        .unwrap();
        symlink(root.0.join("ro.txt"), root.0.join("rolink.txt")).unwrap();
        assert!(block_on(fs.write_atomic(Path::new("rolink.txt"), b"CLOBBER")).is_err());
        assert_eq!(std::fs::read(root.0.join("ro.txt")).unwrap(), b"generated");

        // Symlink out of the roots: refused, outside file untouched.
        let outside = TempRoot::new();
        outside.write("secret.txt", b"secret");
        symlink(outside.0.join("secret.txt"), root.0.join("outlink.txt")).unwrap();
        assert!(block_on(fs.write_atomic(Path::new("outlink.txt"), b"pwned")).is_err());
        assert_eq!(
            std::fs::read(outside.0.join("secret.txt")).unwrap(),
            b"secret"
        );
        assert!(root
            .0
            .join("outlink.txt")
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink());
    }

    #[test]
    fn remote_fs_error_kinds_match_the_local_contract() {
        let root = TempRoot::new();
        root.write("file.txt", b"contents\n");
        let fs = remote(&root);

        assert_eq!(
            block_on(fs.read(Path::new("missing.txt")))
                .unwrap_err()
                .kind(),
            FsErrorKind::NotFound
        );
        assert_eq!(
            block_on(fs.read(Path::new("."))).unwrap_err().kind(),
            FsErrorKind::IsDirectory
        );
        assert_eq!(
            block_on(fs.read_dir(Path::new("file.txt")))
                .unwrap_err()
                .kind(),
            FsErrorKind::NotADirectory
        );
        assert_eq!(
            block_on(fs.metadata(Path::new("missing.txt")))
                .unwrap_err()
                .kind(),
            FsErrorKind::NotFound
        );
        assert_eq!(
            block_on(fs.read(Path::new("../outside.txt")))
                .unwrap_err()
                .kind(),
            FsErrorKind::OutsideRoot
        );
        assert_eq!(
            block_on(fs.read(Path::new("/etc/passwd")))
                .unwrap_err()
                .kind(),
            FsErrorKind::OutsideRoot
        );
    }

    /// One daemon request over a fresh collector channel.
    fn daemon_call(fs: &Arc<DaemonFs>, req: &Request) -> Response {
        let (tx, rx) = collector();
        assert!(fs.handle(req, &tx), "daemon did not consume {req:?}");
        next_response(&rx)
    }

    fn abs(root: &TempRoot, relative: &str) -> String {
        format!("{}/{}", root.path_string(), relative)
    }

    #[test]
    fn daemon_fs_copy_v2_is_byte_exact_and_server_side() {
        let root = TempRoot::new();
        // Binary bytes included: unlike FsRead/FsWrite (text only), a
        // server-side copy must not care about encoding.
        let bytes: Vec<u8> = (0..=255u8).collect();
        root.write("inputs/day14.txt", &bytes);
        let fs = daemon(&root);
        let resp = daemon_call(
            &fs,
            &Request::FsCopy {
                id: 61,
                path: abs(&root, "inputs/day14.txt"),
                to: abs(&root, "inputs/day15.txt"),
                overwrite: false,
            },
        );
        assert_eq!(resp, Response::Ack { id: 61 });
        assert_eq!(
            std::fs::read(root.0.join("inputs/day15.txt")).unwrap(),
            bytes
        );
        // The source is untouched (copy, not rename).
        assert_eq!(
            std::fs::read(root.0.join("inputs/day14.txt")).unwrap(),
            bytes
        );
    }

    #[test]
    fn daemon_fs_copy_v2_error_paths() {
        let root = TempRoot::new();
        root.write("src/Day14.java", b"day14\n");
        root.write("src/Day15.java", b"existing day15\n");
        std::fs::create_dir_all(root.0.join("inputs")).unwrap();
        let fs = daemon(&root);

        // Missing source.
        let (code, _) = error_parts(&daemon_call(
            &fs,
            &Request::FsCopy {
                id: 62,
                path: abs(&root, "src/Nope.java"),
                to: abs(&root, "src/X.java"),
                overwrite: false,
            },
        ));
        assert_eq!(code, ErrorCode::NotFound);

        // Existing destination without overwrite: refused, untouched.
        let (code, message) = error_parts(&daemon_call(
            &fs,
            &Request::FsCopy {
                id: 63,
                path: abs(&root, "src/Day14.java"),
                to: abs(&root, "src/Day15.java"),
                overwrite: false,
            },
        ));
        assert_eq!(code, ErrorCode::AlreadyExists);
        assert!(message.contains("already exists"), "{message}");
        assert_eq!(
            std::fs::read(root.0.join("src/Day15.java")).unwrap(),
            b"existing day15\n"
        );

        // With overwrite the destination is replaced.
        let resp = daemon_call(
            &fs,
            &Request::FsCopy {
                id: 64,
                path: abs(&root, "src/Day14.java"),
                to: abs(&root, "src/Day15.java"),
                overwrite: true,
            },
        );
        assert_eq!(resp, Response::Ack { id: 64 });
        assert_eq!(
            std::fs::read(root.0.join("src/Day15.java")).unwrap(),
            b"day14\n"
        );

        // Destination is a directory.
        let (code, message) = error_parts(&daemon_call(
            &fs,
            &Request::FsCopy {
                id: 65,
                path: abs(&root, "src/Day14.java"),
                to: abs(&root, "inputs"),
                overwrite: true,
            },
        ));
        assert_eq!(code, ErrorCode::InvalidInput);
        assert!(message.contains("is a directory"), "{message}");

        // Source is a directory: copy is files-only.
        let (code, message) = error_parts(&daemon_call(
            &fs,
            &Request::FsCopy {
                id: 66,
                path: abs(&root, "inputs"),
                to: abs(&root, "src/copy-of-inputs"),
                overwrite: false,
            },
        ));
        assert_eq!(code, ErrorCode::InvalidInput);
        assert!(message.contains("is a directory"), "{message}");

        // Missing destination parent (no implicit mkdir).
        let (code, _) = error_parts(&daemon_call(
            &fs,
            &Request::FsCopy {
                id: 67,
                path: abs(&root, "src/Day14.java"),
                to: abs(&root, "newdir/Day15.java"),
                overwrite: false,
            },
        ));
        assert_eq!(code, ErrorCode::NotFound);
        assert!(!root.0.join("newdir").exists());

        // Outside the root on either side.
        for to in ["/etc/passwd".to_string(), abs(&root, "../escape.txt")] {
            let (code, _) = error_parts(&daemon_call(
                &fs,
                &Request::FsCopy {
                    id: 68,
                    path: abs(&root, "src/Day14.java"),
                    to,
                    overwrite: false,
                },
            ));
            assert_eq!(code, ErrorCode::Forbidden);
        }
        let (code, _) = error_parts(&daemon_call(
            &fs,
            &Request::FsCopy {
                id: 69,
                path: "/etc/../etc/passwd".to_string(),
                to: abs(&root, "src/X.java"),
                overwrite: false,
            },
        ));
        assert_eq!(code, ErrorCode::Forbidden);

        // Same source and destination.
        let (code, message) = error_parts(&daemon_call(
            &fs,
            &Request::FsCopy {
                id: 70,
                path: abs(&root, "src/Day14.java"),
                to: abs(&root, "src/Day14.java"),
                overwrite: true,
            },
        ));
        assert_eq!(code, ErrorCode::InvalidInput);
        assert!(message.contains("same path"), "{message}");
    }

    /// Issue #733: `FsCopy` with overwrite onto a destination that
    /// aliases the source (symlink to it, or hardlink of it) must be
    /// refused — `fs::copy` truncating the shared inode first would
    /// empty the source and still Ack. The source stays byte-exact
    /// in both shapes, and a distinct destination still copies.
    #[cfg(unix)]
    #[test]
    fn daemon_fs_copy_onto_source_alias_is_refused() {
        let root = TempRoot::new();
        root.write("precious.txt", b"precious bytes\n");
        let fs = daemon(&root);
        let copy = |id: u64, to: &str| {
            daemon_call(
                &fs,
                &Request::FsCopy {
                    id,
                    path: abs(&root, "precious.txt"),
                    to: abs(&root, to),
                    overwrite: true,
                },
            )
        };

        // Symlink alias: link -> precious.txt.
        std::os::unix::fs::symlink("precious.txt", root.0.join("link.txt")).unwrap();
        let (code, message) = error_parts(&copy(80, "link.txt"));
        assert_eq!(code, ErrorCode::InvalidInput);
        assert!(message.contains("same file"), "{message}");
        assert_eq!(
            std::fs::read(root.0.join("precious.txt")).unwrap(),
            b"precious bytes\n",
            "symlink-alias copy must not empty the source"
        );

        // Hardlink alias: second name for the same inode.
        std::fs::hard_link(root.0.join("precious.txt"), root.0.join("hard.txt")).unwrap();
        let (code, message) = error_parts(&copy(81, "hard.txt"));
        assert_eq!(code, ErrorCode::InvalidInput);
        assert!(message.contains("same file"), "{message}");
        assert_eq!(
            std::fs::read(root.0.join("precious.txt")).unwrap(),
            b"precious bytes\n",
            "hardlink-alias copy must not empty the source"
        );
        assert_eq!(
            std::fs::read(root.0.join("hard.txt")).unwrap(),
            b"precious bytes\n",
            "hardlink alias shares the inode and must be untouched"
        );

        // A distinct destination still copies byte-exact.
        assert_eq!(copy(82, "copy.txt"), Response::Ack { id: 82 });
        assert_eq!(
            std::fs::read(root.0.join("copy.txt")).unwrap(),
            b"precious bytes\n"
        );
    }

    #[test]
    fn daemon_fs_rename_v2() {
        let root = TempRoot::new();
        root.write("src/a.txt", b"a\n");
        root.write("src/b.txt", b"b\n");
        root.write("dir/inner.txt", b"inner\n");
        std::fs::create_dir_all(root.0.join("empty")).unwrap();
        std::fs::create_dir_all(root.0.join("nonempty")).unwrap();
        root.write("nonempty/keep.txt", b"keep\n");
        let fs = daemon(&root);
        let rename = |id: u64, from: String, to: String, overwrite: bool| {
            daemon_call(
                &fs,
                &Request::FsRename {
                    id,
                    path: from,
                    to,
                    overwrite,
                },
            )
        };

        // File rename: source gone, content moved.
        assert_eq!(
            rename(71, abs(&root, "src/a.txt"), abs(&root, "src/a2.txt"), false),
            Response::Ack { id: 71 }
        );
        assert!(!root.0.join("src/a.txt").exists());
        assert_eq!(std::fs::read(root.0.join("src/a2.txt")).unwrap(), b"a\n");

        // Existing destination without overwrite: refused, untouched.
        let (code, _) = error_parts(&rename(
            72,
            abs(&root, "src/a2.txt"),
            abs(&root, "src/b.txt"),
            false,
        ));
        assert_eq!(code, ErrorCode::AlreadyExists);
        assert_eq!(std::fs::read(root.0.join("src/b.txt")).unwrap(), b"b\n");

        // With overwrite a file replaces a file.
        assert_eq!(
            rename(73, abs(&root, "src/a2.txt"), abs(&root, "src/b.txt"), true),
            Response::Ack { id: 73 }
        );
        assert_eq!(std::fs::read(root.0.join("src/b.txt")).unwrap(), b"a\n");

        // Directory rename carries its contents.
        assert_eq!(
            rename(74, abs(&root, "dir"), abs(&root, "dir2"), false),
            Response::Ack { id: 74 }
        );
        assert_eq!(
            std::fs::read(root.0.join("dir2/inner.txt")).unwrap(),
            b"inner\n"
        );

        // Kind mismatches under overwrite.
        let (code, message) = error_parts(&rename(
            75,
            abs(&root, "src/b.txt"),
            abs(&root, "dir2"),
            true,
        ));
        assert_eq!(code, ErrorCode::InvalidInput);
        assert!(message.contains("is a directory"), "{message}");
        let (code, message) = error_parts(&rename(
            76,
            abs(&root, "dir2"),
            abs(&root, "src/b.txt"),
            true,
        ));
        assert_eq!(code, ErrorCode::InvalidInput);
        assert!(message.contains("not a directory"), "{message}");

        // Directory onto a non-empty directory; onto an empty one is ok.
        let (code, message) = error_parts(&rename(
            77,
            abs(&root, "dir2"),
            abs(&root, "nonempty"),
            true,
        ));
        assert_eq!(code, ErrorCode::InvalidInput);
        assert!(message.contains("not empty"), "{message}");
        assert_eq!(
            rename(78, abs(&root, "dir2"), abs(&root, "empty"), true),
            Response::Ack { id: 78 }
        );
        assert_eq!(
            std::fs::read(root.0.join("empty/inner.txt")).unwrap(),
            b"inner\n"
        );

        // Missing source / missing destination parent.
        let (code, _) = error_parts(&rename(
            79,
            abs(&root, "src/nope.txt"),
            abs(&root, "src/x.txt"),
            false,
        ));
        assert_eq!(code, ErrorCode::NotFound);
        let (code, _) = error_parts(&rename(
            80,
            abs(&root, "src/b.txt"),
            abs(&root, "nodir/x.txt"),
            false,
        ));
        assert_eq!(code, ErrorCode::NotFound);

        // Into its own subtree, and renaming the root itself.
        std::fs::create_dir_all(root.0.join("empty/sub")).unwrap();
        let (code, message) = error_parts(&rename(
            81,
            abs(&root, "empty"),
            abs(&root, "empty/sub/moved"),
            false,
        ));
        assert_eq!(code, ErrorCode::InvalidInput);
        assert!(message.contains("into itself"), "{message}");
        let (code, message) = error_parts(&rename(
            82,
            root.path_string(),
            abs(&root, "moved-root"),
            true,
        ));
        assert_eq!(code, ErrorCode::InvalidInput);
        assert!(message.contains("root"), "{message}");

        // Outside the root on either side.
        let (code, _) = error_parts(&rename(83, abs(&root, "src/b.txt"), "/tmp/x".into(), false));
        assert_eq!(code, ErrorCode::Forbidden);
        let (code, _) = error_parts(&rename(
            84,
            "/etc/passwd".into(),
            abs(&root, "src/x.txt"),
            false,
        ));
        assert_eq!(code, ErrorCode::Forbidden);
    }

    #[test]
    fn daemon_fs_create_dir_v2() {
        let root = TempRoot::new();
        root.write("file.txt", b"x\n");
        let fs = daemon(&root);
        let create = |id: u64, path: String, all: bool| {
            daemon_call(&fs, &Request::FsCreateDir { id, path, all })
        };

        // Single mkdir with an existing parent.
        assert_eq!(
            create(90, abs(&root, "inputs"), false),
            Response::Ack { id: 90 }
        );
        assert!(root.0.join("inputs").is_dir());

        // Single mkdir onto an existing path: AlreadyExists (dir or file).
        let (code, _) = error_parts(&create(91, abs(&root, "inputs"), false));
        assert_eq!(code, ErrorCode::AlreadyExists);
        let (code, _) = error_parts(&create(92, abs(&root, "file.txt"), false));
        assert_eq!(code, ErrorCode::AlreadyExists);

        // Single mkdir with a missing parent: NotFound, nothing created.
        let (code, _) = error_parts(&create(93, abs(&root, "a/b/c"), false));
        assert_eq!(code, ErrorCode::NotFound);
        assert!(!root.0.join("a").exists());

        // mkdir -p creates the chain and is idempotent on directories.
        assert_eq!(
            create(94, abs(&root, "a/b/c"), true),
            Response::Ack { id: 94 }
        );
        assert!(root.0.join("a/b/c").is_dir());
        assert_eq!(
            create(95, abs(&root, "a/b/c"), true),
            Response::Ack { id: 95 }
        );
        assert_eq!(create(96, abs(&root, "a"), true), Response::Ack { id: 96 });

        // mkdir -p through (or onto) a file fails as not-a-directory.
        let (code, message) = error_parts(&create(97, abs(&root, "file.txt/sub"), true));
        assert_eq!(code, ErrorCode::InvalidInput);
        assert!(message.contains("not a directory"), "{message}");

        // Outside the root.
        let (code, _) = error_parts(&create(98, "/tmp/kestrel-escape".into(), true));
        assert_eq!(code, ErrorCode::Forbidden);
        let (code, _) = error_parts(&create(99, abs(&root, "../escape"), true));
        assert_eq!(code, ErrorCode::Forbidden);
    }

    #[test]
    fn daemon_fs_remove_v2() {
        let root = TempRoot::new();
        root.write("src/a.txt", b"a\n");
        root.write("src/b.txt", b"b\n");
        root.write("full/inner.txt", b"inner\n");
        std::fs::create_dir_all(root.0.join("empty")).unwrap();
        let fs = daemon(&root);
        let remove = |id: u64, path: String| daemon_call(&fs, &Request::FsRemove { id, path });

        // File and empty directory.
        assert_eq!(
            remove(100, abs(&root, "src/a.txt")),
            Response::Ack { id: 100 }
        );
        assert!(!root.0.join("src/a.txt").exists());
        assert_eq!(remove(101, abs(&root, "empty")), Response::Ack { id: 101 });
        assert!(!root.0.join("empty").exists());

        // Non-empty directory: refused, contents survive.
        let (code, message) = error_parts(&remove(102, abs(&root, "full")));
        assert_eq!(code, ErrorCode::InvalidInput);
        assert!(message.contains("not empty"), "{message}");
        assert!(root.0.join("full/inner.txt").exists());

        // Missing path, the root itself, and escapes.
        let (code, _) = error_parts(&remove(103, abs(&root, "src/a.txt")));
        assert_eq!(code, ErrorCode::NotFound);
        let (code, message) = error_parts(&remove(104, root.path_string()));
        assert_eq!(code, ErrorCode::InvalidInput);
        assert!(message.contains("root"), "{message}");
        let (code, _) = error_parts(&remove(105, "/etc/passwd".into()));
        assert_eq!(code, ErrorCode::Forbidden);
    }

    #[test]
    fn io_error_parts_v2_maps_kinds_precisely() {
        // Deterministic permission/exists coverage independent of the
        // test runner's privileges (the live permission tests below
        // probe-and-skip when running as root).
        let mk = |kind: io::ErrorKind| io::Error::from(kind);
        assert_eq!(
            io_error_parts_v2(&mk(io::ErrorKind::NotFound)).0,
            ErrorCode::NotFound
        );
        assert_eq!(
            io_error_parts_v2(&mk(io::ErrorKind::PermissionDenied)).0,
            ErrorCode::PermissionDenied
        );
        assert_eq!(
            io_error_parts_v2(&mk(io::ErrorKind::AlreadyExists)).0,
            ErrorCode::AlreadyExists
        );
        assert_eq!(
            io_error_parts_v2(&mk(io::ErrorKind::IsADirectory)),
            (ErrorCode::InvalidInput, "path is a directory".to_string())
        );
        assert_eq!(
            io_error_parts_v2(&mk(io::ErrorKind::NotADirectory)),
            (
                ErrorCode::InvalidInput,
                "path is not a directory".to_string()
            )
        );
        assert_eq!(
            io_error_parts_v2(&mk(io::ErrorKind::DirectoryNotEmpty)),
            (
                ErrorCode::InvalidInput,
                "directory is not empty".to_string()
            )
        );
    }

    #[cfg(unix)]
    #[test]
    fn daemon_fs_v2_permission_denied_paths() {
        use std::os::unix::fs::PermissionsExt;
        let root = TempRoot::new();
        root.write("src/a.txt", b"a\n");
        root.write("ro.txt", b"read only\n");
        let fs = daemon(&root);

        // Copying over a read-only destination (overwrite) is denied.
        // Root bypasses mode bits, so a successful Ack means this
        // runner cannot exercise the denial — probe and stop rather
        // than fail spuriously.
        std::fs::set_permissions(
            root.0.join("ro.txt"),
            std::fs::Permissions::from_mode(0o444),
        )
        .unwrap();
        let resp = daemon_call(
            &fs,
            &Request::FsCopy {
                id: 110,
                path: abs(&root, "src/a.txt"),
                to: abs(&root, "ro.txt"),
                overwrite: true,
            },
        );
        std::fs::set_permissions(
            root.0.join("ro.txt"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        match resp {
            Response::Ack { .. } => return,
            Response::Error { code, .. } => assert_eq!(code, ErrorCode::PermissionDenied),
            other => panic!("expected PermissionDenied error, got {other:?}"),
        }
        assert_eq!(
            std::fs::read(root.0.join("ro.txt")).unwrap(),
            b"read only\n"
        );

        // Creating inside a read-only directory is denied too.
        std::fs::create_dir_all(root.0.join("locked")).unwrap();
        std::fs::set_permissions(
            root.0.join("locked"),
            std::fs::Permissions::from_mode(0o555),
        )
        .unwrap();
        let resp = daemon_call(
            &fs,
            &Request::FsCreateDir {
                id: 111,
                path: abs(&root, "locked/sub"),
                all: false,
            },
        );
        std::fs::set_permissions(
            root.0.join("locked"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        match resp {
            // Root runners bypass mode bits: nothing left to assert.
            Response::Ack { .. } => {}
            Response::Error { code, .. } => assert_eq!(code, ErrorCode::PermissionDenied),
            other => panic!("expected PermissionDenied error, got {other:?}"),
        }
    }

    #[test]
    fn remote_fs_v2_mutations_roundtrip_and_error_kinds() {
        let root = TempRoot::new();
        root.write("src/Day14.java", b"class Day14 {}\n");
        let fs = remote(&root);
        let p = Path::new;

        // create_dir_all (mkdir -p) over the wire, idempotent.
        block_on(fs.create_dir_all(p("inputs/2026"))).unwrap();
        block_on(fs.create_dir_all(p("inputs/2026"))).unwrap();
        assert!(block_on(fs.metadata(p("inputs/2026"))).unwrap().is_dir);
        // Through a file: NotADirectory, like the local backends.
        assert_eq!(
            block_on(fs.create_dir_all(p("src/Day14.java/sub")))
                .unwrap_err()
                .kind(),
            FsErrorKind::NotADirectory
        );

        // Server-side copy: the Day15 template without shipping bytes.
        fs.copy(p("src/Day14.java"), p("src/Day15.java"), false)
            .unwrap();
        assert_eq!(
            block_on(fs.read(p("src/Day15.java"))).unwrap(),
            b"class Day14 {}\n"
        );
        // Existing destination without overwrite.
        assert_eq!(
            fs.copy(p("src/Day14.java"), p("src/Day15.java"), false)
                .unwrap_err()
                .kind(),
            FsErrorKind::AlreadyExists
        );
        // Overwrite replaces.
        block_on(fs.write_atomic(p("src/Day14.java"), b"class Day14 { int x; }\n")).unwrap();
        fs.copy(p("src/Day14.java"), p("src/Day15.java"), true)
            .unwrap();
        assert_eq!(
            block_on(fs.read(p("src/Day15.java"))).unwrap(),
            b"class Day14 { int x; }\n"
        );
        // Missing source / missing destination parent / directory source.
        assert_eq!(
            fs.copy(p("src/Nope.java"), p("src/X.java"), false)
                .unwrap_err()
                .kind(),
            FsErrorKind::NotFound
        );
        assert_eq!(
            fs.copy(p("src/Day14.java"), p("nodir/X.java"), false)
                .unwrap_err()
                .kind(),
            FsErrorKind::NotFound
        );
        assert_eq!(
            fs.copy(p("inputs"), p("src/X.java"), false)
                .unwrap_err()
                .kind(),
            FsErrorKind::IsDirectory
        );
        // Escapes are refused client-side before anything is sent.
        assert_eq!(
            fs.copy(p("src/Day14.java"), p("../escape.java"), false)
                .unwrap_err()
                .kind(),
            FsErrorKind::OutsideRoot
        );

        // Trait rename replaces an existing file (its contract).
        block_on(fs.rename(p("src/Day15.java"), p("src/Day14.java"))).unwrap();
        assert!(!block_on(fs.exists(p("src/Day15.java"))));
        assert_eq!(
            block_on(fs.rename(p("src/missing.java"), p("src/Y.java")))
                .unwrap_err()
                .kind(),
            FsErrorKind::NotFound
        );
        assert_eq!(
            block_on(fs.rename(p("../outside"), p("src/Y.java")))
                .unwrap_err()
                .kind(),
            FsErrorKind::OutsideRoot
        );

        // Trait remove: file and empty dir; non-empty and missing fail.
        assert_eq!(
            block_on(fs.remove(p("inputs"))).unwrap_err().kind(),
            FsErrorKind::DirectoryNotEmpty
        );
        block_on(fs.remove(p("inputs/2026"))).unwrap();
        block_on(fs.remove(p("inputs"))).unwrap();
        block_on(fs.remove(p("src/Day14.java"))).unwrap();
        assert!(!block_on(fs.exists(p("src/Day14.java"))));
        assert_eq!(
            block_on(fs.remove(p("src/Day14.java"))).unwrap_err().kind(),
            FsErrorKind::NotFound
        );
    }

    #[cfg(unix)]
    #[test]
    fn remote_fs_v2_permission_denied_maps_to_kind() {
        use std::os::unix::fs::PermissionsExt;
        let root = TempRoot::new();
        root.write("src/a.txt", b"a\n");
        root.write("ro.txt", b"read only\n");
        std::fs::set_permissions(
            root.0.join("ro.txt"),
            std::fs::Permissions::from_mode(0o444),
        )
        .unwrap();
        let fs = remote(&root);
        let result = fs.copy(Path::new("src/a.txt"), Path::new("ro.txt"), true);
        std::fs::set_permissions(
            root.0.join("ro.txt"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        match result {
            // Root runners bypass mode bits and cannot exercise this.
            Ok(()) => return,
            Err(error) => assert_eq!(error.kind(), FsErrorKind::PermissionDenied),
        }
        assert_eq!(
            std::fs::read(root.0.join("ro.txt")).unwrap(),
            b"read only\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn remote_write_atomic_refuses_readonly_file() {
        // Regression (issue #562) at the Fs-trait surface: a remote
        // save to a read-only file refuses with PermissionDenied
        // (like LocalFs) and leaves the bytes untouched, instead of
        // silently clobbering them.
        use kestrel_project::fs::FsErrorKind;
        use std::os::unix::fs::PermissionsExt;
        let root = TempRoot::new();
        let file = root.write("ro.txt", b"original");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o444)).unwrap();
        let fs = remote(&root);
        let err = block_on(fs.write_atomic(Path::new("ro.txt"), b"clobber")).unwrap_err();
        assert_eq!(err.kind(), FsErrorKind::PermissionDenied);
        assert_eq!(std::fs::read(&file).unwrap(), b"original");
    }

    #[cfg(unix)]
    #[test]
    fn remote_fs_metadata_follows_symlinks() {
        use std::os::unix::fs::symlink;
        let root = TempRoot::new();
        root.write("real/file.txt", b"hi\n");
        symlink(root.0.join("real/file.txt"), root.0.join("file-link")).unwrap();
        symlink(root.0.join("real"), root.0.join("dir-link")).unwrap();
        symlink(root.0.join("gone"), root.0.join("dangling")).unwrap();
        let fs = remote(&root);

        let file = block_on(fs.metadata(Path::new("file-link"))).unwrap();
        assert!(file.is_file && !file.is_dir);
        let dir = block_on(fs.metadata(Path::new("dir-link"))).unwrap();
        assert!(dir.is_dir && !dir.is_file);
        assert_eq!(
            block_on(fs.metadata(Path::new("dangling")))
                .unwrap_err()
                .kind(),
            FsErrorKind::NotFound
        );
        // Reading through links works too (targets are inside the root).
        assert_eq!(block_on(fs.read(Path::new("file-link"))).unwrap(), b"hi\n");
    }

    #[test]
    fn remote_fs_search_streams_and_collects() {
        let root = TempRoot::new();
        root.write("a.rs", b"needle one\nsecond line\n");
        root.write("sub/b.rs", b"another needle\n");
        let fs = remote(&root);

        let mut hits = fs
            .search_all(Path::new("."), "needle", false, true, None, None)
            .unwrap();
        hits.sort_by_key(|hit| (hit.path.clone(), hit.line));
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].text, "needle one");
        assert_eq!(hits[0].column, Some(1));
        assert!(hits[0].path.ends_with("a.rs"));
        assert!(hits[1].path.ends_with("b.rs"));

        // max_results caps the stream; the receiver then closes.
        let (_id, hits_rx) = fs
            .search_stream(Path::new("."), "needle", false, true, None, Some(1))
            .unwrap();
        let collected: Vec<_> = hits_rx.into_iter().collect();
        assert_eq!(collected.len(), 1);
        assert!(collected[0].is_ok());

        // Cancellation ends a stream promptly (the tree is small, so
        // this also covers "cancel after finish" harmlessness).
        let (id, hits_rx) = fs
            .search_stream(Path::new("."), "needle", false, true, None, None)
            .unwrap();
        fs.cancel_search(id);
        for _ in hits_rx {
            // Drain to the terminal frame.
        }
    }

    #[test]
    fn remote_fs_watch_reports_create_modify_remove() {
        let root = TempRoot::new();
        let fs = remote(&root);
        let mut stream = block_on(fs.watch(Path::new("."))).unwrap();

        let wait_for = |stream: &mut WatchStream, kind: WatchEventKind| {
            let target = root.0.join("live.txt");
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                if let Some(event) = stream.try_next() {
                    if event.kind == kind && event.path == target {
                        return;
                    }
                }
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for {kind:?} on {target:?}"
                );
                thread::sleep(Duration::from_millis(10));
            }
        };

        root.write("live.txt", b"first\n");
        wait_for(&mut stream, WatchEventKind::Created);
        root.write("live.txt", b"second, longer\n");
        wait_for(&mut stream, WatchEventKind::Modified);
        std::fs::remove_file(root.0.join("live.txt")).unwrap();
        wait_for(&mut stream, WatchEventKind::Removed);
        // Dropping the stream cancels the daemon subscription.
    }

    #[test]
    fn remote_fs_concurrent_reads_demultiplex_by_id() {
        let root = TempRoot::new();
        for i in 0..8 {
            root.write(&format!("f{i}.txt"), format!("contents {i}\n").as_bytes());
        }
        let fs = Arc::new(remote(&root));
        let mut handles = Vec::new();
        for i in 0..8 {
            let fs = Arc::clone(&fs);
            handles.push(thread::spawn(move || {
                let path = Path::new(&format!("f{i}.txt")).to_path_buf();
                // Leak-free path handling: rebuild as relative PathBuf
                // owned by this thread.
                let data = block_on(fs.read(&path)).unwrap();
                assert_eq!(data, format!("contents {i}\n").into_bytes());
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
    }

    mod prop_tests {
        use super::*;
        use proptest::prelude::*;

        proptest! {
            /// Whatever garbage a client sends as a path, resolution
            /// either refuses it or lands canonically inside a root —
            /// never a panic, never an escape.
            #[test]
            fn daemon_resolve_never_escapes_or_panics(raw in any::<String>()) {
                let canon_root = std::env::temp_dir().canonicalize().unwrap();
                let fs = DaemonFs::new([std::env::temp_dir()]).unwrap();
                match fs.resolve(&raw) {
                    Ok(path) => {
                        let canonical = canonical_form(&path).unwrap();
                        prop_assert!(
                            canonical.starts_with(&canon_root),
                            "{raw:?} resolved to {path:?} (canonical {canonical:?})"
                        );
                    }
                    Err((code, _)) => {
                        prop_assert!(
                            matches!(
                                code,
                                ErrorCode::Forbidden
                                    | ErrorCode::InvalidInput
                                    | ErrorCode::NotFound
                            ),
                            "{raw:?} failed with unexpected code {code:?}"
                        );
                    }
                }
            }

            /// The client's lexical confinement has the same invariant
            /// before anything reaches the wire.
            #[test]
            fn client_remote_path_never_escapes(raw in any::<String>()) {
                let (_tx, rx) = mpsc::channel::<Response>();
                let link = PipeLink::new(|_req| Ok(()), rx);
                let root = PathBuf::from("/work/project");
                let fs = RemoteFs::new(Arc::new(link), root.clone());
                match fs.remote_path(Path::new(&raw)) {
                    Ok(wire) => {
                        prop_assert!(
                            Path::new(&wire).starts_with(&root),
                            "{raw:?} became {wire:?} outside {root:?}"
                        );
                    }
                    Err(error) => {
                        prop_assert!(
                            matches!(
                                error.kind(),
                                FsErrorKind::OutsideRoot | FsErrorKind::InvalidPath
                            ),
                            "{raw:?} failed with unexpected kind {:?}",
                            error.kind()
                        );
                    }
                }
            }
        }
    }
}
