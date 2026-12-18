//! One filesystem abstraction for local iPad storage, security-scoped
//! folders and remote hosts.
//!
//! Every backend is **rooted**: paths are resolved relative to the backend's
//! root and `..` escapes are rejected, which is what lets the same project
//! code run against a local folder, a security-scoped iPad folder or a
//! remote daemon configured with a root. Absolute paths are accepted only
//! when they fall under the root.
//!
//! Saves go through [`Fs::write_atomic`]: bytes are written exactly as given
//! (line endings are never normalised), existing permissions survive the
//! save, and concurrent readers see either the complete old file or the
//! complete new file — never a torn write.
//!
//! ```
//! use kestrel_project::fs::{block_on, FakeFs, Fs};
//! use std::path::Path;
//!
//! let fs = FakeFs::new();
//! block_on(fs.create_dir_all(Path::new("src"))).unwrap();
//! block_on(fs.write_atomic(Path::new("src/main.rs"), b"fn main() {}\r\n")).unwrap();
//! assert_eq!(
//!     block_on(fs.read(Path::new("src/main.rs"))).unwrap(),
//!     b"fn main() {}\r\n"
//! );
//! ```

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::future::Future;
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, SystemTime};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

/// Boxed future returned by every [`Fs`] method.
///
/// The trait is hand-rolled with boxed futures instead of `async fn` in
/// trait or an async-trait-style macro so it stays object-safe
/// (`Box<dyn Fs>` selects local vs remote at runtime), needs no async
/// runtime dependency, and implementors write
/// `Box::pin(async move { ... })`. One allocation per filesystem operation
/// is irrelevant above the frame-path hot loop.
pub type FsFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Poll interval for [`LocalFs`] watches. See [`Fs::watch`].
const WATCH_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Mode given to new files by [`FakeFs`] (typical `0o666 & !umask 022`).
const NEW_FILE_MODE: u32 = 0o644;
/// Mode given to new directories by [`FakeFs`].
const NEW_DIR_MODE: u32 = 0o755;

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Machine-readable classification of an [`FsError`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FsErrorKind {
    /// The path (or a parent of it) does not exist.
    NotFound,
    /// The OS denied access.
    PermissionDenied,
    /// Something already exists where creation was requested.
    AlreadyExists,
    /// The path itself is malformed for the requested operation
    /// (for example, removing the backend root).
    InvalidPath,
    /// The path escapes the backend root, lexically or via a symlink.
    OutsideRoot,
    /// A directory was expected to be a file, or vice versa.
    IsDirectory,
    /// A path component that must be a directory is a file.
    NotADirectory,
    /// A directory removal was attempted on a non-empty directory.
    DirectoryNotEmpty,
    /// Bytes read from a file were not valid UTF-8 where text was required.
    InvalidData,
    /// Anything else, including unclassified I/O errors.
    Other,
}

impl FsErrorKind {
    fn from_io(kind: std::io::ErrorKind) -> Self {
        match kind {
            std::io::ErrorKind::NotFound => Self::NotFound,
            std::io::ErrorKind::PermissionDenied => Self::PermissionDenied,
            std::io::ErrorKind::AlreadyExists => Self::AlreadyExists,
            std::io::ErrorKind::IsADirectory => Self::IsDirectory,
            std::io::ErrorKind::NotADirectory => Self::NotADirectory,
            std::io::ErrorKind::DirectoryNotEmpty => Self::DirectoryNotEmpty,
            std::io::ErrorKind::InvalidData => Self::InvalidData,
            _ => Self::Other,
        }
    }
}

/// An error returned by every [`Fs`] operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FsError {
    kind: FsErrorKind,
    path: Option<PathBuf>,
    message: String,
}

impl FsError {
    /// Creates an error with the given kind, path and message.
    pub fn new(kind: FsErrorKind, path: impl Into<PathBuf>, message: impl Into<String>) -> Self {
        Self {
            kind,
            path: Some(path.into()),
            message: message.into(),
        }
    }

    fn with_path(cause: std::io::Error, path: &Path) -> Self {
        let kind = FsErrorKind::from_io(cause.kind());
        Self {
            kind,
            path: Some(path.to_path_buf()),
            message: cause.to_string(),
        }
    }

    /// The machine-readable classification.
    pub fn kind(&self) -> FsErrorKind {
        self.kind
    }

    /// The path the failed operation was acting on, if known.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Human-readable detail (usually the underlying OS error text).
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for FsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.path {
            Some(path) => write!(f, "{}: {} ({:?})", path.display(), self.message, self.kind),
            None => write!(f, "{} ({:?})", self.message, self.kind),
        }
    }
}

impl std::error::Error for FsError {}

impl From<std::io::Error> for FsError {
    fn from(cause: std::io::Error) -> Self {
        Self {
            kind: FsErrorKind::from_io(cause.kind()),
            path: None,
            message: cause.to_string(),
        }
    }
}

// ---------------------------------------------------------------------------
// Metadata / entries / events
// ---------------------------------------------------------------------------

/// Metadata for one path, modelled on `std::fs::Metadata`.
///
/// `permissions` holds Unix mode permission bits (`0o7777` mask) when the
/// platform exposes them; on other platforms it is synthesised from the
/// read-only flag (files `0o644`/`0o444`, directories `0o755`/`0o555`).
/// [`FakeFs`] stores whatever mode it was given verbatim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Metadata {
    /// Size in bytes (0 for directories).
    pub len: u64,
    /// Whether the path is a directory (symlinks followed).
    pub is_dir: bool,
    /// Whether the path is a regular file (symlinks followed).
    pub is_file: bool,
    /// Last modification time, if the platform reports one.
    pub modified: Option<SystemTime>,
    /// Unix mode permission bits; see the type docs.
    pub permissions: u32,
}

/// One entry of a directory listing.
///
/// `is_dir` comes from the directory entry itself without following
/// symlinks, so a symlink to a directory reports `false`; call
/// [`Fs::metadata`] on [`DirEntry::path`] if you need it followed.
/// Entries are sorted by name on both backends for deterministic output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    /// Path usable as input to the same [`Fs`] backend.
    pub path: PathBuf,
    /// Final path component.
    pub name: OsString,
    /// Whether this entry is a directory (not symlink-followed).
    pub is_dir: bool,
}

/// What happened at a watched path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WatchEventKind {
    /// A path appeared, including the destination of a rename.
    Created,
    /// Content or metadata of an existing path changed.
    Modified,
    /// A path disappeared, including the source of a rename.
    Removed,
}

/// A single filesystem change delivered by [`WatchStream::next`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchEvent {
    /// What happened.
    pub kind: WatchEventKind,
    /// The path that changed, in the backend's own path space.
    pub path: PathBuf,
}

// ---------------------------------------------------------------------------
// Line endings
// ---------------------------------------------------------------------------

/// The dominant line ending of a byte buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LineEnding {
    /// `\n` only.
    Lf,
    /// `\r\n` only.
    Crlf,
    /// `\r` only.
    Cr,
    /// More than one kind present.
    Mixed,
    /// No line ending present.
    None,
}

fn line_ending_bytes(target: LineEnding) -> Option<&'static [u8]> {
    match target {
        LineEnding::Lf => Some(b"\n"),
        LineEnding::Crlf => Some(b"\r\n"),
        LineEnding::Cr => Some(b"\r"),
        LineEnding::Mixed | LineEnding::None => None,
    }
}

/// Detects the line-ending convention of `data`.
///
/// `\r\n` counts as one CRLF; a lone `\r` or `\n` counts as CR or LF.
/// Returns [`LineEnding::Mixed`] when more than one kind appears and
/// [`LineEnding::None`] when there is no line ending at all. Never panics
/// on arbitrary input.
pub fn detect_line_ending(data: &[u8]) -> LineEnding {
    let (mut lf, mut crlf, mut cr) = (0u32, 0u32, 0u32);
    let mut i = 0;
    while i < data.len() {
        match data[i] {
            b'\r' if data.get(i + 1) == Some(&b'\n') => {
                crlf += 1;
                i += 2;
            }
            b'\r' => {
                cr += 1;
                i += 1;
            }
            b'\n' => {
                lf += 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    match (lf > 0, crlf > 0, cr > 0) {
        (false, false, false) => LineEnding::None,
        (true, false, false) => LineEnding::Lf,
        (false, true, false) => LineEnding::Crlf,
        (false, false, true) => LineEnding::Cr,
        _ => LineEnding::Mixed,
    }
}

/// Rewrites every line ending in `data` to `target`.
///
/// [`LineEnding::Mixed`] and [`LineEnding::None`] targets return an
/// unchanged clone: there is nothing sensible to normalise *to*. All
/// non-line-ending bytes pass through untouched, so converting is
/// idempotent and preserves the text's characters exactly.
pub fn convert_line_endings(data: &[u8], target: LineEnding) -> Vec<u8> {
    let Some(bytes) = line_ending_bytes(target) else {
        return data.to_vec();
    };
    let mut out = Vec::with_capacity(data.len());
    let mut i = 0;
    while i < data.len() {
        match data[i] {
            b'\r' if data.get(i + 1) == Some(&b'\n') => {
                out.extend_from_slice(bytes);
                i += 2;
            }
            b'\r' | b'\n' => {
                out.extend_from_slice(bytes);
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Watching
// ---------------------------------------------------------------------------

/// Shared waker registry behind a [`WatchStream`]'s channel.
///
/// Producers push events through the paired `mpsc` channel and then call
/// [`WakeHub::wake_all`]; consumers register their waker before re-checking
/// the channel so no wakeup is lost between the check and the poll.
struct WakeHub {
    wakers: Mutex<Vec<Waker>>,
}

impl WakeHub {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            wakers: Mutex::new(Vec::new()),
        })
    }

    fn register(&self, waker: &Waker) {
        let mut wakers = self.wakers.lock().unwrap_or_else(|e| e.into_inner());
        if !wakers.iter().any(|w| w.will_wake(waker)) {
            wakers.push(waker.clone());
        }
    }

    fn wake_all(&self) {
        let drained: Vec<Waker> = {
            let mut wakers = self.wakers.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *wakers)
        };
        for waker in drained {
            waker.wake();
        }
    }
}

/// Producer half of a watch channel (backend-internal).
#[derive(Clone)]
struct WatchSender {
    tx: mpsc::Sender<WatchEvent>,
    hub: Arc<WakeHub>,
}

impl WatchSender {
    fn send(&self, event: WatchEvent) {
        if self.tx.send(event).is_ok() {
            self.hub.wake_all();
        }
    }
}

fn watch_channel() -> (WatchSender, mpsc::Receiver<WatchEvent>, Arc<WakeHub>) {
    let (tx, rx) = mpsc::channel();
    let hub = WakeHub::new();
    (
        WatchSender {
            tx,
            hub: Arc::clone(&hub),
        },
        rx,
        hub,
    )
}

/// Producer half of a watch channel, handed out by [`WatchStream::pair`]
/// and [`WatchStream::pair_with_on_drop`] for backends that live outside
/// this crate (the remote filesystem in `kestrel-remote` is the first):
/// the backend pushes events with [`WatchProducer::send`] and the paired
/// [`WatchStream`] yields them to the consumer. Once every producer is
/// dropped the stream reports closure (`next()` returns `None`), exactly
/// as for a dropped bundled-backend watcher.
#[derive(Clone)]
pub struct WatchProducer {
    sender: WatchSender,
}

impl WatchProducer {
    /// Queues `event` for the paired [`WatchStream`] and wakes any task
    /// parked in [`WatchStream::next`]. Sending after the stream was
    /// dropped is a silent no-op.
    pub fn send(&self, event: WatchEvent) {
        self.sender.send(event);
    }
}

/// A live watch on a path; created by [`Fs::watch`].
///
/// Dropping it ends the watch: the backend stops generating events and any
/// resources (watcher thread, registration) are released.
pub struct WatchStream {
    rx: mpsc::Receiver<WatchEvent>,
    hub: Arc<WakeHub>,
    on_drop: Option<Box<dyn FnOnce() + Send>>,
}

impl WatchStream {
    fn new(
        rx: mpsc::Receiver<WatchEvent>,
        hub: Arc<WakeHub>,
        on_drop: Option<Box<dyn FnOnce() + Send>>,
    ) -> Self {
        Self { rx, hub, on_drop }
    }

    /// Creates a connected (producer, stream) pair for backends outside
    /// this crate, e.g. [`WatchProducer::send`] feeding a remote watch
    /// forwarded over the wire. Dropping the stream runs no teardown
    /// (there is no backend registration to undo); see
    /// [`WatchStream::pair_with_on_drop`] for the variant that releases
    /// one.
    ///
    /// ```
    /// use kestrel_project::fs::{WatchEvent, WatchEventKind, WatchStream};
    /// use std::path::PathBuf;
    ///
    /// let (producer, mut stream) = WatchStream::pair();
    /// producer.send(WatchEvent {
    ///     kind: WatchEventKind::Created,
    ///     path: PathBuf::from("src/main.rs"),
    /// });
    /// assert_eq!(stream.try_next().unwrap().kind, WatchEventKind::Created);
    /// ```
    pub fn pair() -> (WatchProducer, Self) {
        Self::pair_with_on_drop(None)
    }

    /// Like [`WatchStream::pair`], but `on_drop` runs when the returned
    /// stream is dropped — the remote backend uses it to send the daemon
    /// a `Cancel` for its watch subscription instead of leaking it.
    pub fn pair_with_on_drop(on_drop: Option<Box<dyn FnOnce() + Send>>) -> (WatchProducer, Self) {
        let (sender, rx, hub) = watch_channel();
        (WatchProducer { sender }, Self::new(rx, hub, on_drop))
    }

    /// Waits for the next event, returning `None` once the backend closes
    /// the stream (which happens when the backend itself is dropped).
    pub async fn next(&mut self) -> Option<WatchEvent> {
        let rx = &self.rx;
        let hub = &self.hub;
        std::future::poll_fn(|cx| match rx.try_recv() {
            Ok(event) => Poll::Ready(Some(event)),
            Err(mpsc::TryRecvError::Disconnected) => Poll::Ready(None),
            Err(mpsc::TryRecvError::Empty) => {
                hub.register(cx.waker());
                // Re-check after registering: an event that landed between
                // the first check and registration must not be slept on.
                match rx.try_recv() {
                    Ok(event) => Poll::Ready(Some(event)),
                    Err(mpsc::TryRecvError::Disconnected) => Poll::Ready(None),
                    Err(mpsc::TryRecvError::Empty) => Poll::Pending,
                }
            }
        })
        .await
    }

    /// Returns the next queued event without waiting, or `None` when no
    /// event is ready (which is *not* the same as a closed stream: use
    /// [`WatchStream::next`] to wait for one or observe closure).
    pub fn try_next(&mut self) -> Option<WatchEvent> {
        self.rx.try_recv().ok()
    }
}

impl Drop for WatchStream {
    fn drop(&mut self) {
        if let Some(on_drop) = self.on_drop.take() {
            on_drop();
        }
    }
}

// ---------------------------------------------------------------------------
// block_on
// ---------------------------------------------------------------------------

struct ParkWaker(std::thread::Thread);

impl Wake for ParkWaker {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

/// Drives a future to completion on the current thread, without any async
/// runtime. Intended for tests, tooling and the synchronous FFI layers that
/// cannot assume an executor; hot paths should use a real executor.
///
/// Blocks until the future wakes itself. A future that never wakes (for
/// example [`WatchStream::next`] on a quiet watch) blocks forever, so only
/// use this where completion is guaranteed.
pub fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = Box::pin(future);
    let waker = Waker::from(Arc::new(ParkWaker(std::thread::current())));
    let mut cx = Context::from_waker(&waker);
    loop {
        match future.as_mut().poll(&mut cx) {
            Poll::Ready(output) => return output,
            Poll::Pending => std::thread::park(),
        }
    }
}

// ---------------------------------------------------------------------------
// The Fs trait
// ---------------------------------------------------------------------------

/// A rooted filesystem: the one abstraction editor code is written against.
///
/// Implementations: [`LocalFs`] for on-device storage and [`FakeFs`] for
/// deterministic tests. A remote implementation has the same shape over
/// the wire. Paths may be relative to the backend root or absolute under
/// it; escapes (`..` past the root, absolute paths outside it, symlinks
/// pointing out of it) fail with [`FsErrorKind::OutsideRoot`].
///
/// All operations are futures but both bundled backends complete them
/// synchronously against std I/O / memory; a runtime may still need to run
/// them off the UI thread, which is the caller's executor's business. Use
/// [`block_on`] to drive them from synchronous code.
pub trait Fs: Send + Sync {
    /// Reads the whole file at `path` into memory.
    ///
    /// Fails with [`FsErrorKind::IsDirectory`] for directories,
    /// [`FsErrorKind::NotFound`] when the file is missing, and
    /// [`FsErrorKind::InvalidPath`] for non-regular files (FIFO,
    /// socket, device), whose `open` could block indefinitely
    /// (issue #651).
    fn read<'a>(&'a self, path: &'a Path) -> FsFuture<'a, Result<Vec<u8>, FsError>>;

    /// Reads the whole file and decodes it as UTF-8.
    ///
    /// Fails with [`FsErrorKind::InvalidData`] on invalid UTF-8.
    fn read_string<'a>(&'a self, path: &'a Path) -> FsFuture<'a, Result<String, FsError>> {
        Box::pin(async move {
            let bytes = self.read(path).await?;
            String::from_utf8(bytes).map_err(|e| FsError {
                kind: FsErrorKind::InvalidData,
                path: Some(path.to_path_buf()),
                message: e.to_string(),
            })
        })
    }

    /// Atomically replaces the file at `path` with `data`.
    ///
    /// * Bytes are written **exactly** as given: line endings are never
    ///   converted, so a CRLF file stays CRLF.
    /// * The parent directory must already exist.
    /// * Existing permissions are preserved across the save; a new file
    ///   gets the backend's default mode. An existing file with no
    ///   write permission bit (`0o444`-style read-only files) refuses
    ///   the save with [`FsErrorKind::PermissionDenied`] and is left
    ///   untouched — `chmod -w` is the user's "do not touch" signal,
    ///   so a rename over it must not silently clobber it (issue #504).
    /// * Readers observe either the complete old contents or the complete
    ///   new contents, never a mixture.
    /// * Fails with [`FsErrorKind::IsDirectory`] when `path` is a directory.
    fn write_atomic<'a>(
        &'a self,
        path: &'a Path,
        data: &'a [u8],
    ) -> FsFuture<'a, Result<(), FsError>>;

    /// Metadata for `path` (symlinks followed).
    fn metadata<'a>(&'a self, path: &'a Path) -> FsFuture<'a, Result<Metadata, FsError>>;

    /// Whether `path` exists on this backend.
    fn exists<'a>(&'a self, path: &'a Path) -> FsFuture<'a, bool> {
        Box::pin(async move { self.metadata(path).await.is_ok() })
    }

    /// Lists the directory at `path`, sorted by entry name.
    ///
    /// Fails with [`FsErrorKind::NotADirectory`] when `path` is a file.
    fn read_dir<'a>(&'a self, path: &'a Path) -> FsFuture<'a, Result<Vec<DirEntry>, FsError>>;

    /// Creates `path` and any missing parents; idempotent.
    ///
    /// Fails with [`FsErrorKind::NotADirectory`] when a component of
    /// `path` already exists as a file.
    fn create_dir_all<'a>(&'a self, path: &'a Path) -> FsFuture<'a, Result<(), FsError>>;

    /// Moves `path` to `to`, replacing an existing file at `to`.
    ///
    /// Parent directories of both paths must exist; they are not created
    /// implicitly. Moving a directory into its own subtree fails with
    /// [`FsErrorKind::InvalidPath`]. Content and permissions travel with
    /// the moved node. A symlink on either side is moved/replaced
    /// itself, never followed to its target (issue #567).
    fn rename<'a>(&'a self, from: &'a Path, to: &'a Path) -> FsFuture<'a, Result<(), FsError>>;

    /// Removes the file, or empty directory, at `path`. A symlink at
    /// `path` is removed itself; its target is untouched (issue #567).
    ///
    /// Fails with [`FsErrorKind::DirectoryNotEmpty`] for a non-empty
    /// directory, [`FsErrorKind::NotFound`] when missing, and
    /// [`FsErrorKind::InvalidPath`] for the backend root itself.
    fn remove<'a>(&'a self, path: &'a Path) -> FsFuture<'a, Result<(), FsError>>;

    /// Watches `path` and, for a directory, everything under it.
    ///
    /// The watched path need not exist yet: its later creation is reported
    /// as [`WatchEventKind::Created`]. Events are queued in backend order;
    /// a rename surfaces as [`WatchEventKind::Removed`] for the source
    /// followed by [`WatchEventKind::Created`] for the destination.
    ///
    /// [`LocalFs`] implements watching by polling snapshots about every
    /// 25 ms (a real FSEvents/inotify watcher can replace it behind this
    /// same API), so bursts within one poll window coalesce into a single
    /// event per path. A directory's own mtime/size moving because a
    /// child changed is not reported — the child's event says it — and
    /// neither is the watched directory itself, nor [`LocalFs`]'s own
    /// atomic-save temp files, even when a poll lands mid-save.
    /// [`FakeFs`]
    /// events are queued synchronously during the mutating call, which
    /// makes tests fully deterministic.
    fn watch<'a>(&'a self, path: &'a Path) -> FsFuture<'a, Result<WatchStream, FsError>>;
}

// ---------------------------------------------------------------------------
// Shared path helpers
// ---------------------------------------------------------------------------

/// Splits `path` into components under a virtual root, resolving `.` and
/// `..` lexically. A `..` that would escape the root is
/// [`FsErrorKind::OutsideRoot`]; leading `/` is ignored (the root *is* `/`).
fn rooted_components(path: &Path) -> Result<Vec<OsString>, FsError> {
    let mut comps: Vec<OsString> = Vec::new();
    for component in path.components() {
        match component {
            Component::RootDir | Component::Prefix(_) | Component::CurDir => {}
            Component::ParentDir => {
                if comps.pop().is_none() {
                    return Err(FsError::new(
                        FsErrorKind::OutsideRoot,
                        path,
                        "path escapes the filesystem root",
                    ));
                }
            }
            Component::Normal(name) => comps.push(name.to_os_string()),
        }
    }
    Ok(comps)
}

/// Builds the virtual absolute path for a component list (FakeFs space).
fn virtual_path(comps: &[OsString]) -> PathBuf {
    let mut path = PathBuf::from("/");
    for comp in comps {
        path.push(comp);
    }
    path
}

/// Unix mode bits for a real file, synthesised on other platforms.
fn mode_of(metadata: &std::fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        metadata.permissions().mode() & 0o7777
    }
    #[cfg(not(unix))]
    {
        let writable = !metadata.permissions().readonly();
        match (metadata.is_dir(), writable) {
            (true, true) => 0o755,
            (true, false) => 0o555,
            (false, true) => 0o644,
            (false, false) => 0o444,
        }
    }
}

/// Best-effort fsync of a directory (issue #648): makes a namespace
/// change (a created/removed/renamed entry) durable against power
/// loss, matching `write_atomic`'s post-rename directory sync.
/// Errors are ignored, exactly like `write_atomic`: some
/// filesystems refuse directory fsync, and the namespace operation
/// itself has already succeeded — durability must never turn a
/// successful operation into a reported failure.
#[cfg(unix)]
fn sync_dir(path: &Path) {
    if let Ok(dir) = std::fs::File::open(path) {
        let _ = dir.sync_all();
    }
}

#[cfg(not(unix))]
fn sync_dir(_path: &Path) {}

/// Fsyncs the directory at `path` and every not-yet-existing
/// ancestor of `path` that `create_dir_all` is about to create, in
/// deepest-first order plus the pre-existing ancestor (issue #648).
/// Returns the directories to sync after creation (empty when
/// `path` already exists as a directory).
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

fn metadata_of(metadata: &std::fs::Metadata) -> Metadata {
    Metadata {
        len: metadata.len(),
        is_dir: metadata.is_dir(),
        is_file: metadata.is_file(),
        modified: metadata.modified().ok(),
        permissions: mode_of(metadata),
    }
}

// ---------------------------------------------------------------------------
// FakeFs: deterministic in-memory backend
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum NodeKind {
    File(Vec<u8>),
    Dir(BTreeMap<OsString, Node>),
}

#[derive(Debug)]
struct Node {
    kind: NodeKind,
    mode: u32,
    /// Logical clock tick, mapped to `UNIX_EPOCH + tick seconds`.
    mtime: u64,
}

struct FakeWatcherReg {
    comps: Vec<OsString>,
    sender: WatchSender,
}

struct FakeInner {
    root: Node,
    tick: u64,
    next_watcher: u64,
    watchers: BTreeMap<u64, FakeWatcherReg>,
}

/// In-memory [`Fs`] for tests: deterministic and side-effect free.
///
/// * Time is a logical counter advanced once per mutation, so two
///   `FakeFs` instances driven through the same operations report
///   identical metadata (including `modified`) — no wall clock involved.
/// * Watch events are queued synchronously during the mutating call, so a
///   test can assert on them with [`WatchStream::try_next`] immediately.
/// * `write_atomic` is a single locked swap: readers never observe a torn
///   file, permissions of an existing file survive, and new files get
///   mode `0o644` (directories `0o755`).
///
/// All paths live under a virtual `/` root; `..` escapes are rejected.
pub struct FakeFs {
    inner: Arc<Mutex<FakeInner>>,
}

impl Default for FakeFs {
    fn default() -> Self {
        Self::new()
    }
}

fn node_at<'a>(root: &'a Node, comps: &[OsString]) -> Option<&'a Node> {
    let mut node = root;
    for comp in comps {
        match &node.kind {
            NodeKind::Dir(children) => node = children.get(comp)?,
            NodeKind::File(_) => return None,
        }
    }
    Some(node)
}

/// Whether resolving `comps` traverses a regular file as an
/// intermediate component (issue #791): the OS answers ENOTDIR for
/// such paths, so FakeFs must distinguish them from genuinely
/// missing paths (`node_at` returns `None` for both). A missing
/// component is not traversal — the walk stops at `false`.
fn traverses_file(root: &Node, comps: &[OsString]) -> bool {
    let mut node = root;
    for comp in comps {
        match &node.kind {
            NodeKind::Dir(children) => match children.get(comp) {
                Some(child) => node = child,
                None => return false,
            },
            NodeKind::File(_) => return true,
        }
    }
    false
}

fn node_at_mut<'a>(root: &'a mut Node, comps: &[OsString]) -> Option<&'a mut Node> {
    let mut node = root;
    for comp in comps {
        match &mut node.kind {
            NodeKind::Dir(children) => node = children.get_mut(comp)?,
            NodeKind::File(_) => return None,
        }
    }
    Some(node)
}

/// Whether one component list is a prefix of (or equal to) the other:
/// a watcher and an event path are related when either contains the other.
fn comps_related(a: &[OsString], b: &[OsString]) -> bool {
    a.iter().zip(b.iter()).all(|(x, y)| x == y)
}

fn fake_emit(inner: &FakeInner, kind: WatchEventKind, comps: &[OsString]) {
    let event = WatchEvent {
        kind,
        path: virtual_path(comps),
    };
    for reg in inner.watchers.values() {
        if comps_related(&reg.comps, comps) {
            reg.sender.send(event.clone());
        }
    }
}

fn fake_metadata(node: &Node) -> Metadata {
    let (len, is_dir) = match &node.kind {
        NodeKind::File(data) => (data.len() as u64, false),
        NodeKind::Dir(_) => (0, true),
    };
    Metadata {
        len,
        is_dir,
        is_file: !is_dir,
        modified: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(node.mtime)),
        permissions: node.mode,
    }
}

fn ensure_dir(
    node: &mut Node,
    comps: &[OsString],
    tick: &mut u64,
    prefix: &mut Vec<OsString>,
    created: &mut Vec<Vec<OsString>>,
) -> Result<(), FsError> {
    let Some((name, rest)) = comps.split_first() else {
        return Ok(());
    };
    prefix.push(name.clone());
    let result = (|| {
        let NodeKind::Dir(children) = &mut node.kind else {
            return Err(FsError::new(
                FsErrorKind::NotADirectory,
                virtual_path(prefix),
                "a path component is a file",
            ));
        };
        if !children.contains_key(name) {
            *tick += 1;
            children.insert(
                name.clone(),
                Node {
                    kind: NodeKind::Dir(BTreeMap::new()),
                    mode: NEW_DIR_MODE,
                    mtime: *tick,
                },
            );
            created.push(prefix.clone());
        }
        // The final component naming an existing FILE fails exactly
        // like `LocalFs` (std `create_dir_all` → AlreadyExists,
        // issue #735): recursing would hit the empty-rest base case
        // below and report Ok for a path that is not a directory.
        // Intermediate files keep the NotADirectory from the
        // recursive call's kind check.
        if rest.is_empty()
            && matches!(
                children.get(name).expect("just inserted").kind,
                NodeKind::File(_)
            )
        {
            return Err(FsError::new(
                FsErrorKind::AlreadyExists,
                virtual_path(prefix),
                "path already exists and is not a directory",
            ));
        }
        let child = children.get_mut(name).expect("just inserted");
        ensure_dir(child, rest, tick, prefix, created)
    })();
    prefix.pop();
    result
}

impl FakeFs {
    /// Creates an empty filesystem containing only the root directory.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(FakeInner {
                root: Node {
                    kind: NodeKind::Dir(BTreeMap::new()),
                    mode: NEW_DIR_MODE,
                    mtime: 0,
                },
                tick: 0,
                next_watcher: 0,
                watchers: BTreeMap::new(),
            })),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, FakeInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn read_inner(&self, path: &Path) -> Result<Vec<u8>, FsError> {
        let comps = rooted_components(path)?;
        let inner = self.lock();
        match node_at(&inner.root, &comps) {
            Some(Node {
                kind: NodeKind::File(data),
                ..
            }) => Ok(data.clone()),
            Some(_) => Err(FsError::new(
                FsErrorKind::IsDirectory,
                path,
                "path is a directory",
            )),
            None if traverses_file(&inner.root, &comps) => Err(FsError::new(
                FsErrorKind::NotADirectory,
                path,
                "a path component is a file",
            )),
            None => Err(FsError::new(FsErrorKind::NotFound, path, "path not found")),
        }
    }

    fn write_atomic_inner(&self, path: &Path, data: &[u8]) -> Result<(), FsError> {
        let comps = rooted_components(path)?;
        if comps.is_empty() {
            return Err(FsError::new(
                FsErrorKind::IsDirectory,
                path,
                "path is the root directory",
            ));
        }
        let mut inner = self.lock();
        let (parent_comps, name) = comps.split_at(comps.len() - 1);
        let name = &name[0];
        let created = {
            let FakeInner { root, tick, .. } = &mut *inner;
            let parent_traverses = traverses_file(root, parent_comps);
            match node_at_mut(root, parent_comps) {
                Some(parent) => {
                    let NodeKind::Dir(children) = &mut parent.kind else {
                        return Err(FsError::new(
                            FsErrorKind::NotADirectory,
                            path,
                            "parent is not a directory",
                        ));
                    };
                    match children.get(name) {
                        Some(Node {
                            kind: NodeKind::Dir(_),
                            ..
                        }) => {
                            return Err(FsError::new(
                                FsErrorKind::IsDirectory,
                                path,
                                "path is a directory",
                            ));
                        }
                        Some(existing) => {
                            // A read-only file (no write bit anywhere)
                            // refuses the save untouched (issue #504):
                            // the in-memory twin of the rename-over-a-
                            // 0o444-file clobber LocalFs must not do.
                            if existing.mode & 0o222 == 0 {
                                return Err(FsError::new(
                                    FsErrorKind::PermissionDenied,
                                    path,
                                    "path is a read-only file",
                                ));
                            }
                            let mode = existing.mode;
                            *tick += 1;
                            children.insert(
                                name.clone(),
                                Node {
                                    kind: NodeKind::File(data.to_vec()),
                                    mode,
                                    mtime: *tick,
                                },
                            );
                            false
                        }
                        None => {
                            *tick += 1;
                            children.insert(
                                name.clone(),
                                Node {
                                    kind: NodeKind::File(data.to_vec()),
                                    mode: NEW_FILE_MODE,
                                    mtime: *tick,
                                },
                            );
                            true
                        }
                    }
                }
                None if parent_traverses => {
                    return Err(FsError::new(
                        FsErrorKind::NotADirectory,
                        path,
                        "a path component is a file",
                    ));
                }
                None => {
                    return Err(FsError::new(
                        FsErrorKind::NotFound,
                        path,
                        "parent directory does not exist",
                    ));
                }
            }
        };
        fake_emit(
            &inner,
            if created {
                WatchEventKind::Created
            } else {
                WatchEventKind::Modified
            },
            &comps,
        );
        Ok(())
    }

    fn metadata_inner(&self, path: &Path) -> Result<Metadata, FsError> {
        let comps = rooted_components(path)?;
        let inner = self.lock();
        match node_at(&inner.root, &comps) {
            Some(node) => Ok(fake_metadata(node)),
            None if traverses_file(&inner.root, &comps) => Err(FsError::new(
                FsErrorKind::NotADirectory,
                path,
                "a path component is a file",
            )),
            None => Err(FsError::new(FsErrorKind::NotFound, path, "path not found")),
        }
    }

    fn read_dir_inner(&self, path: &Path) -> Result<Vec<DirEntry>, FsError> {
        let comps = rooted_components(path)?;
        let inner = self.lock();
        match node_at(&inner.root, &comps) {
            Some(Node {
                kind: NodeKind::Dir(children),
                ..
            }) => Ok(children
                .iter()
                .map(|(name, child)| {
                    let mut entry_comps = comps.clone();
                    entry_comps.push(name.clone());
                    DirEntry {
                        path: virtual_path(&entry_comps),
                        name: name.clone(),
                        is_dir: matches!(child.kind, NodeKind::Dir(_)),
                    }
                })
                .collect()),
            Some(_) => Err(FsError::new(
                FsErrorKind::NotADirectory,
                path,
                "path is not a directory",
            )),
            None if traverses_file(&inner.root, &comps) => Err(FsError::new(
                FsErrorKind::NotADirectory,
                path,
                "a path component is a file",
            )),
            None => Err(FsError::new(FsErrorKind::NotFound, path, "path not found")),
        }
    }

    fn create_dir_all_inner(&self, path: &Path) -> Result<(), FsError> {
        let comps = rooted_components(path)?;
        let mut inner = self.lock();
        let mut created = Vec::new();
        {
            let FakeInner { root, tick, .. } = &mut *inner;
            ensure_dir(root, &comps, tick, &mut Vec::new(), &mut created)?;
        }
        for comps in &created {
            fake_emit(&inner, WatchEventKind::Created, comps);
        }
        Ok(())
    }

    fn rename_inner(&self, from: &Path, to: &Path) -> Result<(), FsError> {
        let from_comps = rooted_components(from)?;
        let to_comps = rooted_components(to)?;
        if from_comps.is_empty() || to_comps.is_empty() {
            return Err(FsError::new(
                FsErrorKind::InvalidPath,
                from,
                "cannot rename the root directory",
            ));
        }
        if from_comps == to_comps {
            // Missing and through-a-file sources keep the metadata
            // error kind (NotFound vs NotADirectory, issue #791).
            return self.metadata_inner(from).map(|_| ());
        }
        let mut inner = self.lock();
        // Validate the destination before detaching the source.
        let (to_parent, to_name) = to_comps.split_at(to_comps.len() - 1);
        let to_name = to_name[0].clone();
        match node_at(&inner.root, to_parent) {
            Some(Node {
                kind: NodeKind::Dir(_),
                ..
            }) => {}
            Some(_) => {
                return Err(FsError::new(
                    FsErrorKind::NotADirectory,
                    to,
                    "destination parent is not a directory",
                ));
            }
            None if traverses_file(&inner.root, to_parent) => {
                return Err(FsError::new(
                    FsErrorKind::NotADirectory,
                    to,
                    "destination parent is not a directory",
                ));
            }
            None => {
                return Err(FsError::new(
                    FsErrorKind::NotFound,
                    to,
                    "destination parent does not exist",
                ));
            }
        }
        let moving_is_dir = match node_at(&inner.root, &from_comps) {
            Some(node) => matches!(node.kind, NodeKind::Dir(_)),
            None if traverses_file(&inner.root, &from_comps) => {
                return Err(FsError::new(
                    FsErrorKind::NotADirectory,
                    from,
                    "a path component is a file",
                ));
            }
            None => {
                return Err(FsError::new(FsErrorKind::NotFound, from, "path not found"));
            }
        };
        // A directory moved into itself is EINVAL on the OS; a file
        // source with a destination under itself already failed the
        // destination-parent validation above as ENOTDIR (issue
        // #791), matching LocalFs/os rename error ordering.
        if moving_is_dir
            && to_comps.len() > from_comps.len()
            && to_comps[..from_comps.len()] == from_comps[..]
        {
            return Err(FsError::new(
                FsErrorKind::InvalidPath,
                to,
                "cannot move a directory into itself",
            ));
        }
        if let Some(existing) = node_at(&inner.root, &to_comps) {
            let existing_is_dir = matches!(existing.kind, NodeKind::Dir(_));
            let existing_empty = match &existing.kind {
                NodeKind::Dir(children) => children.is_empty(),
                NodeKind::File(_) => false,
            };
            let dest_error = match (moving_is_dir, existing_is_dir, existing_empty) {
                (false, true, _) => Some(FsError::new(
                    FsErrorKind::IsDirectory,
                    to,
                    "destination is a directory",
                )),
                (true, false, _) => Some(FsError::new(
                    FsErrorKind::NotADirectory,
                    to,
                    "destination is a file",
                )),
                (true, true, false) => Some(FsError::new(
                    FsErrorKind::DirectoryNotEmpty,
                    to,
                    "destination directory is not empty",
                )),
                // File over file, or directory over an empty directory:
                // the destination is replaced by the insert below.
                _ => None,
            };
            if let Some(error) = dest_error {
                return Err(error);
            }
        }
        let (from_parent, from_name) = from_comps.split_at(from_comps.len() - 1);
        let from_name = from_name[0].clone();
        let mut node = node_at_mut(&mut inner.root, from_parent)
            .and_then(|parent| match &mut parent.kind {
                NodeKind::Dir(children) => children.remove(&from_name),
                NodeKind::File(_) => None,
            })
            .expect("source validated above");
        inner.tick += 1;
        node.mtime = inner.tick;
        let dest = node_at_mut(&mut inner.root, to_parent).expect("validated above");
        match &mut dest.kind {
            NodeKind::Dir(children) => {
                children.insert(to_name, node);
            }
            NodeKind::File(_) => unreachable!("validated above"),
        }
        fake_emit(&inner, WatchEventKind::Removed, &from_comps);
        fake_emit(&inner, WatchEventKind::Created, &to_comps);
        Ok(())
    }

    fn remove_inner(&self, path: &Path) -> Result<(), FsError> {
        let comps = rooted_components(path)?;
        if comps.is_empty() {
            return Err(FsError::new(
                FsErrorKind::InvalidPath,
                path,
                "cannot remove the root directory",
            ));
        }
        let mut inner = self.lock();
        let (parent_comps, name) = comps.split_at(comps.len() - 1);
        let name = name[0].clone();
        let traverses = traverses_file(&inner.root, parent_comps);
        let parent = match node_at_mut(&mut inner.root, parent_comps) {
            Some(parent) => parent,
            None if traverses => {
                return Err(FsError::new(
                    FsErrorKind::NotADirectory,
                    path,
                    "a path component is a file",
                ));
            }
            None => {
                return Err(FsError::new(FsErrorKind::NotFound, path, "path not found"));
            }
        };
        let NodeKind::Dir(children) = &mut parent.kind else {
            return Err(FsError::new(
                FsErrorKind::NotADirectory,
                path,
                "a path component is a file",
            ));
        };
        match children.get(&name) {
            Some(Node {
                kind: NodeKind::Dir(children),
                ..
            }) if !children.is_empty() => {
                return Err(FsError::new(
                    FsErrorKind::DirectoryNotEmpty,
                    path,
                    "directory is not empty",
                ));
            }
            Some(_) => {}
            None => {
                return Err(FsError::new(FsErrorKind::NotFound, path, "path not found"));
            }
        }
        children.remove(&name);
        inner.tick += 1;
        fake_emit(&inner, WatchEventKind::Removed, &comps);
        Ok(())
    }

    fn watch_inner(&self, path: &Path) -> Result<WatchStream, FsError> {
        let comps = rooted_components(path)?;
        let (sender, rx, hub) = watch_channel();
        let mut inner = self.lock();
        let id = inner.next_watcher;
        inner.next_watcher += 1;
        inner.watchers.insert(id, FakeWatcherReg { comps, sender });
        drop(inner);
        let shared = Arc::clone(&self.inner);
        let on_drop = Box::new(move || {
            let mut inner = shared.lock().unwrap_or_else(|e| e.into_inner());
            inner.watchers.remove(&id);
        });
        Ok(WatchStream::new(rx, hub, Some(on_drop)))
    }
}

impl Fs for FakeFs {
    fn read<'a>(&'a self, path: &'a Path) -> FsFuture<'a, Result<Vec<u8>, FsError>> {
        Box::pin(async move { self.read_inner(path) })
    }

    fn write_atomic<'a>(
        &'a self,
        path: &'a Path,
        data: &'a [u8],
    ) -> FsFuture<'a, Result<(), FsError>> {
        Box::pin(async move { self.write_atomic_inner(path, data) })
    }

    fn metadata<'a>(&'a self, path: &'a Path) -> FsFuture<'a, Result<Metadata, FsError>> {
        Box::pin(async move { self.metadata_inner(path) })
    }

    fn read_dir<'a>(&'a self, path: &'a Path) -> FsFuture<'a, Result<Vec<DirEntry>, FsError>> {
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

// ---------------------------------------------------------------------------
// LocalFs: rooted on-device backend
// ---------------------------------------------------------------------------

/// [`Fs`] over the real filesystem, rooted at a directory.
///
/// The root is canonicalised at construction and must already exist as a
/// directory. Relative paths resolve under it; absolute paths must fall
/// under it. Resolution walks components left to right,
/// canonicalising each existing prefix (so `..` after a symlink
/// component pops the real parent, matching OS semantics — issue
/// #511), and the result must stay under the canonical root, so a
/// symlink planted inside the root cannot smuggle reads or writes
/// outside it.
///
/// Atomic saves write a uniquely named sibling temp file
/// (`.kestrel-tmp-<pid>-<counter>-<name>`), fsync it, copy the existing
/// file's permissions onto it (Unix), then rename over the target and
/// fsync the directory. A failed save removes the temp file. Each save
/// also best-effort sweeps stale crash leftovers from the destination's
/// parent directory (issue #688; see `sweep_stale_atomic_temps`).
///
/// Watching polls a recursive snapshot every 25 ms (see [`Fs::watch`]);
/// the initial snapshot is taken synchronously before `watch` returns, so
/// changes made after subscribing are never missed.
pub struct LocalFs {
    root: PathBuf,
}

impl LocalFs {
    /// Opens the directory at `root` (must exist) as the filesystem root.
    pub fn new(root: &Path) -> Result<Self, FsError> {
        let root = root
            .canonicalize()
            .map_err(|e| FsError::with_path(e, root))?;
        if !root.is_dir() {
            return Err(FsError::new(
                FsErrorKind::NotADirectory,
                root,
                "root is not a directory",
            ));
        }
        Ok(Self { root })
    }

    /// The canonical root every path is confined to.
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn resolve(&self, path: &Path) -> Result<PathBuf, FsError> {
        let joined = if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.root.join(path)
        };
        // Walk components left to right, canonicalising each
        // existing prefix as we go (issue #511). Lexically
        // normalising first (the previous approach) pops `..`
        // against the *spelled* component before it, but the OS
        // pops against the symlink *target's* parent:
        // `sub/linkout/../secret` with linkout -> root/outside
        // resolves to root/secret, not root/sub/secret — a
        // different file than every other program sees. Eager
        // canonicalisation also maps aliases (`/var/...` for
        // `/private/var/...` on macOS/iPadOS, any symlinked
        // prefix) back under the canonical root, so containment
        // is a plain prefix check once the walk finishes.
        // Nonexistent *plain* tail components stay lexical: the
        // OS would ENOENT on a `..` through them, and the lexical
        // sibling is the lenient, write-friendly reading. A
        // *dangling symlink* component is different (issue #587):
        // canonicalise fails precisely because its target is
        // missing, so the walk would stay lexical and a following
        // `..` would pop the link name itself — writing the
        // lexical sibling instead of failing like the OS. Any
        // further component through a dangling link therefore
        // fails resolution with `NotFound`; a path that merely
        // *ends* at the link is unaffected (the #507 save refusal
        // and #567 remove/rename-on-the-link behaviours apply).
        let mut cur = PathBuf::new();
        let mut through_dangling_symlink = false;
        for component in joined.components() {
            if through_dangling_symlink {
                return Err(FsError::new(
                    FsErrorKind::NotFound,
                    path,
                    "path traverses a dangling symlink",
                ));
            }
            match component {
                Component::RootDir => cur.push("/"),
                Component::Prefix(prefix) => cur.push(prefix.as_os_str()),
                Component::CurDir => {}
                Component::ParentDir => {
                    cur.pop();
                }
                Component::Normal(name) => {
                    cur.push(name);
                    if let Ok(canonical) = cur.canonicalize() {
                        cur = canonical;
                    } else if std::fs::symlink_metadata(&cur)
                        .map(|md| md.file_type().is_symlink())
                        .unwrap_or(false)
                    {
                        through_dangling_symlink = true;
                    }
                }
            }
        }
        if cur.as_os_str().is_empty() {
            cur.push("/");
        }
        if !cur.starts_with(&self.root) {
            return Err(FsError::new(
                FsErrorKind::OutsideRoot,
                path,
                "path escapes the filesystem root",
            ));
        }
        Ok(cur)
    }

    /// Like [`Self::resolve`], but a symlink in the final component
    /// is **not** followed: the parent resolves canonically (so
    /// containment and `..` handling are identical) and the final
    /// name is appended lexically. `remove`/`rename` use this so
    /// they act on the link itself, like POSIX `unlink`/`rename` —
    /// with plain `resolve` they deleted/moved the link's target
    /// and left the link dangling (issue #567). Paths with no final
    /// file name (the root, trailing `..`) fall back to `resolve`;
    /// the root guards in the callers reject those.
    fn resolve_no_follow_final(&self, path: &Path) -> Result<PathBuf, FsError> {
        let Some(file_name) = path.file_name() else {
            return self.resolve(path);
        };
        let parent = path.parent().unwrap_or_else(|| Path::new(""));
        Ok(self.resolve(parent)?.join(file_name))
    }

    fn read_inner(&self, path: &Path) -> Result<Vec<u8>, FsError> {
        let resolved = self.resolve(path)?;
        // Refuse non-regular files before opening (issue #651,
        // mirroring the write side's #590 refusal): `open(2)` on a
        // FIFO blocks until a writer appears, so `read` there would
        // hang the calling thread forever instead of failing.
        // `metadata` follows symlinks, matching `resolve`, so a link
        // to a FIFO is refused the same way. The check-then-open
        // race (node swapped between stat and read) remains, as it
        // does on the write side; directories keep falling through
        // to `fs::read`'s own `IsDirectory` error.
        if let Ok(md) = std::fs::metadata(&resolved) {
            if !md.is_file() && !md.is_dir() {
                return Err(FsError::new(
                    FsErrorKind::InvalidPath,
                    path,
                    "path is not a regular file",
                ));
            }
        }
        std::fs::read(&resolved).map_err(|e| FsError::with_path(e, path))
    }

    fn write_atomic_inner(&self, path: &Path, data: &[u8]) -> Result<(), FsError> {
        let resolved = self.resolve(path)?;
        if resolved == self.root {
            return Err(FsError::new(
                FsErrorKind::IsDirectory,
                path,
                "path is the root directory",
            ));
        }
        let parent = resolved
            .parent()
            .ok_or_else(|| FsError::new(FsErrorKind::InvalidPath, path, "path has no parent"))?
            .to_path_buf();
        match std::fs::metadata(&parent) {
            Ok(md) if md.is_dir() => {}
            Ok(_) => {
                return Err(FsError::new(
                    FsErrorKind::NotADirectory,
                    path,
                    "parent is not a directory",
                ));
            }
            Err(e) => return Err(FsError::with_path(e, path)),
        }
        // A dangling symlink at the target (issue #507): resolve()
        // canonicalises existing targets away, so the resolved path
        // can only still *be* a symlink when its target is missing.
        // Renaming over it would destroy the link and leave the
        // target nonexistent; refuse and let the shell offer
        // Save-As elsewhere instead.
        if let Ok(md) = std::fs::symlink_metadata(&resolved) {
            if md.file_type().is_symlink() {
                return Err(FsError::new(
                    FsErrorKind::InvalidPath,
                    path,
                    "path is a dangling symlink",
                ));
            }
        }
        let existing_mode = match std::fs::metadata(&resolved) {
            Ok(md) if md.is_dir() => {
                return Err(FsError::new(
                    FsErrorKind::IsDirectory,
                    path,
                    "path is a directory",
                ));
            }
            Ok(md) if !md.is_file() => {
                // A FIFO/socket/device at the target refuses the
                // save untouched (issue #590): temp+rename would
                // silently replace the node itself with a regular
                // file, destroying the pipe and whatever peer is
                // attached to it.
                return Err(FsError::new(
                    FsErrorKind::InvalidPath,
                    path,
                    "path is not a regular file",
                ));
            }
            Ok(md) => {
                let mode = mode_of(&md);
                // A read-only file refuses the save untouched
                // (issue #504). Without this check the rename below
                // would happily replace a 0o444 file (rename needs
                // only a writable directory) while preserving its
                // read-only mode on the clobbered content.
                if mode & 0o222 == 0 {
                    return Err(FsError::new(
                        FsErrorKind::PermissionDenied,
                        path,
                        "path is a read-only file",
                    ));
                }
                Some(mode)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(FsError::with_path(e, path)),
        };
        let file_name = resolved
            .file_name()
            .map_or_else(|| OsString::from("file"), ToOwned::to_owned);
        // Sweep crash-leftover temps from the destination's parent
        // directory before creating this save's temp (issue #688).
        // Best-effort only: it never fails the save, and the sync
        // after a successful rename also makes any sweep deletions
        // durable.
        sweep_stale_atomic_temps(&parent);
        // Create the temp file, skipping names a crashed earlier
        // process with this pid left behind (issue #586): the
        // counter restarts at 0 per process, so pid reuse after a
        // reboot replays the same names. A collision is never
        // fatal and never deletes the other file — the next
        // counter value names a fresh temp.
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
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(FsError::with_path(e, path)),
            }
        }
        let Some((temp, mut file)) = created else {
            return Err(FsError::with_path(
                std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "no free atomic-save temp name",
                ),
                path,
            ));
        };
        let write_result: Result<(), std::io::Error> = (|| {
            // Apply the preserved permissions *before* writing any
            // content (issue #506): chmodding after write+fsync left
            // the new contents of a possibly 0o600 file sitting
            // world-readable (default umask mode) in between.
            #[cfg(unix)]
            if let Some(mode) = existing_mode {
                file.set_permissions(std::fs::Permissions::from_mode(mode))?;
            }
            file.write_all(data)?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&temp, &resolved)?;
            Ok(())
        })();
        match write_result {
            Ok(()) => {
                sync_dir(&parent);
                Ok(())
            }
            Err(e) => {
                let _ = std::fs::remove_file(&temp);
                Err(FsError::with_path(e, path))
            }
        }
    }

    fn metadata_inner(&self, path: &Path) -> Result<Metadata, FsError> {
        let resolved = self.resolve(path)?;
        let md = std::fs::metadata(&resolved).map_err(|e| FsError::with_path(e, path))?;
        Ok(metadata_of(&md))
    }

    fn read_dir_inner(&self, path: &Path) -> Result<Vec<DirEntry>, FsError> {
        let resolved = self.resolve(path)?;
        let reader = std::fs::read_dir(&resolved).map_err(|e| FsError::with_path(e, path))?;
        let mut entries = Vec::new();
        for entry in reader {
            let entry = entry.map_err(|e| FsError::with_path(e, path))?;
            entries.push(DirEntry {
                path: entry.path(),
                name: entry.file_name(),
                is_dir: entry.file_type().map(|t| t.is_dir()).unwrap_or(false),
            });
        }
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(entries)
    }

    fn create_dir_all_inner(&self, path: &Path) -> Result<(), FsError> {
        let resolved = self.resolve(path)?;
        // Issue #648: a bare create_dir_all leaves the new entries
        // unsynced, so a power loss can lose the directory (and a
        // recovery dir created this way) despite synced contents.
        // Sync every directory created here plus the pre-existing
        // ancestor that now names them.
        let to_sync = created_dirs_to_sync(&resolved);
        std::fs::create_dir_all(&resolved).map_err(|e| FsError::with_path(e, path))?;
        if to_sync.len() > 1 || to_sync.first().is_some_and(|d| d != &resolved) {
            for dir in &to_sync {
                sync_dir(dir);
            }
        }
        Ok(())
    }

    fn rename_inner(&self, from: &Path, to: &Path) -> Result<(), FsError> {
        // Final components stay lexical (issue #567): renaming a
        // symlink moves the link, and renaming onto a symlink
        // replaces the link — never the target on either side.
        let from_resolved = self.resolve_no_follow_final(from)?;
        let to_resolved = self.resolve_no_follow_final(to)?;
        if from_resolved == self.root || to_resolved == self.root {
            return Err(FsError::new(
                FsErrorKind::InvalidPath,
                from,
                "cannot rename the root directory",
            ));
        }
        if from_resolved == to_resolved {
            // Existence check without following the final link, so
            // renaming a dangling symlink onto itself is a no-op.
            return std::fs::symlink_metadata(&from_resolved)
                .map(|_| ())
                .map_err(|e| FsError::with_path(e, from));
        }
        std::fs::rename(&from_resolved, &to_resolved).map_err(|e| FsError::with_path(e, from))?;
        // Issue #648: sync both parents so the move (not merely the
        // bytes) survives a crash; a discarded recovery entry must
        // not resurrect. Same-parent renames sync once.
        if let Some(parent) = from_resolved.parent() {
            sync_dir(parent);
        }
        if let Some(parent) = to_resolved.parent() {
            if Some(parent) != from_resolved.parent() {
                sync_dir(parent);
            }
        }
        Ok(())
    }

    fn remove_inner(&self, path: &Path) -> Result<(), FsError> {
        // Final component stays lexical (issue #567): removing a
        // symlink removes the link, not its target.
        let resolved = self.resolve_no_follow_final(path)?;
        if resolved == self.root {
            return Err(FsError::new(
                FsErrorKind::InvalidPath,
                path,
                "cannot remove the root directory",
            ));
        }
        let md = std::fs::symlink_metadata(&resolved).map_err(|e| FsError::with_path(e, path))?;
        if md.is_dir() {
            std::fs::remove_dir(&resolved)
        } else {
            std::fs::remove_file(&resolved)
        }
        .map_err(|e| FsError::with_path(e, path))?;
        // Issue #648: sync the parent so the removal itself is
        // durable (a pruned/discarded entry must not resurrect).
        if let Some(parent) = resolved.parent() {
            sync_dir(parent);
        }
        Ok(())
    }

    fn watch_inner(&self, path: &Path) -> Result<WatchStream, FsError> {
        let resolved = self.resolve(path)?;
        let (sender, rx, hub) = watch_channel();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let mut snapshot = snapshot_tree(&resolved);
        std::thread::spawn(move || {
            while !thread_stop.load(Ordering::SeqCst) {
                std::thread::sleep(WATCH_POLL_INTERVAL);
                if thread_stop.load(Ordering::SeqCst) {
                    break;
                }
                let current = snapshot_tree(&resolved);
                for event in diff_snapshots(&snapshot, &current, &resolved) {
                    sender.send(event);
                }
                snapshot = current;
            }
        });
        let on_drop = Box::new(move || stop.store(true, Ordering::SeqCst));
        Ok(WatchStream::new(rx, hub, Some(on_drop)))
    }
}

impl Fs for LocalFs {
    fn read<'a>(&'a self, path: &'a Path) -> FsFuture<'a, Result<Vec<u8>, FsError>> {
        Box::pin(async move { self.read_inner(path) })
    }

    fn write_atomic<'a>(
        &'a self,
        path: &'a Path,
        data: &'a [u8],
    ) -> FsFuture<'a, Result<(), FsError>> {
        Box::pin(async move { self.write_atomic_inner(path, data) })
    }

    fn metadata<'a>(&'a self, path: &'a Path) -> FsFuture<'a, Result<Metadata, FsError>> {
        Box::pin(async move { self.metadata_inner(path) })
    }

    fn read_dir<'a>(&'a self, path: &'a Path) -> FsFuture<'a, Result<Vec<DirEntry>, FsError>> {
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

/// One node of a polling watcher's snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Snap {
    is_dir: bool,
    len: u64,
    modified: Option<SystemTime>,
    permissions: u32,
}

/// File-name prefix of [`LocalFs`] atomic-save temp files, followed by
/// `<pid>-`. Watchers in this process recognise (and never report) their
/// own temp files: a poll landing between temp creation and the rename
/// would otherwise surface the temp file as a spurious creation.
const ATOMIC_TEMP_PREFIX: &str = ".kestrel-tmp-";

fn own_temp_prefix() -> String {
    format!("{ATOMIC_TEMP_PREFIX}{}-", std::process::id())
}

/// Builds a unique sibling temp file name for an atomic save:
/// `{prefix}<pid>-<counter>-<name>`, with the filename component
/// truncated so the whole name stays within 200 bytes (issue #505).
/// Appending pid+counter+name verbatim pushed a 240-char filename
/// past the 255-byte `NAME_MAX`, making such files unsavable
/// (`ENAMETOOLONG` on every save). The name component is purely
/// diagnostic — uniqueness comes from pid+counter — so truncation
/// loses nothing.
/// Counter making atomic-save temp names unique within the process
/// (the pid component covers cross-process collisions).
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// How many candidate temp names one save tries before giving up
/// (issue #586): a stale temp from a previous process with the same
/// pid — left behind when the app was killed mid-save — collides
/// with the replayed counter sequence, and the save skips to the
/// next free name instead of failing.
const MAX_TEMP_ATTEMPTS: usize = 4096;

fn atomic_temp_name(file_name: &std::ffi::OsStr) -> String {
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

/// Minimum age before a foreign-pid atomic-save temp counts as a
/// crash leftover eligible for the sweep (issue #688): a temp this
/// fresh might still belong to another live process mid-save.
const STALE_TEMP_MIN_AGE: Duration = Duration::from_secs(10 * 60);

/// Parses the pid embedded in an [`atomic_temp_name`] file name
/// (`.kestrel-tmp-<pid>-<counter>-<name>`). Returns `None` for any
/// name that does not match the scheme exactly — prefix, numeric
/// pid, numeric counter, and a non-empty name component — so
/// lookalike files a user happens to own are never swept.
fn atomic_temp_pid(file_name: &std::ffi::OsStr) -> Option<u32> {
    let rest = file_name.to_str()?.strip_prefix(ATOMIC_TEMP_PREFIX)?;
    let (pid, rest) = rest.split_once('-')?;
    if pid.is_empty() || !pid.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (counter, name) = rest.split_once('-')?;
    if counter.is_empty() || !counter.bytes().all(|b| b.is_ascii_digit()) || name.is_empty() {
        return None;
    }
    pid.parse().ok()
}

/// Best-effort sweep of crash-leftover atomic-save temps in
/// `parent` — the destination directory of one `write_atomic`
/// save — and nowhere else (issue #688): no recursive walk, and
/// nothing at `LocalFs::new` time. A jetsam-killed save used to
/// leave its `.kestrel-tmp-<pid>-<counter>-<name>` temp behind
/// forever; later saves in the same directory now reclaim it.
///
/// Only regular files matching the [`atomic_temp_name`] scheme
/// whose embedded pid differs from this process's pid *and* whose
/// mtime is older than [`STALE_TEMP_MIN_AGE`] are removed. The pid
/// check keeps this process's own in-flight temps (including ones
/// from concurrent saves) safe regardless of age; the age check
/// keeps another live process's in-flight temp safe even though
/// its pid is foreign — at the accepted cost of trusting the
/// filesystem's mtimes (a skewed clock could make a live temp look
/// old; no pid-liveness probing is attempted). Every error —
/// unreadable directory, vanished entry, failed removal — is
/// ignored: the sweep must never fail the save that triggered it.
fn sweep_stale_atomic_temps(parent: &Path) {
    let current_pid = std::process::id();
    let Ok(reader) = std::fs::read_dir(parent) else {
        return;
    };
    let now = SystemTime::now();
    for entry in reader.flatten() {
        let Some(pid) = atomic_temp_pid(&entry.file_name()) else {
            continue;
        };
        if pid == current_pid {
            continue;
        }
        let path = entry.path();
        // `symlink_metadata` so a symlink named like a temp never
        // counts as a regular file (and its target is untouched).
        let Ok(md) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !md.is_file() {
            continue;
        }
        let Ok(modified) = md.modified() else {
            continue;
        };
        // A future mtime (clock skew) fails `duration_since` and is
        // kept, exactly like a fresh one.
        match now.duration_since(modified) {
            Ok(age) if age > STALE_TEMP_MIN_AGE => {}
            _ => continue,
        }
        let _ = std::fs::remove_file(&path);
    }
}

/// Snapshots `root` keyed by path *relative* to it. The root directory
/// itself is excluded (its own metadata churn — above all a directory's
/// size/mtime moving as children come and go, which APFS reports eagerly)
/// must never surface as an event; a watched *file* root is kept under
/// the empty relative key so its own changes are still reported.
fn snapshot_tree(root: &Path) -> BTreeMap<PathBuf, Snap> {
    let mut map = BTreeMap::new();
    snapshot_into(root, root, &own_temp_prefix(), true, &mut map);
    map
}

fn snapshot_into(
    path: &Path,
    root: &Path,
    temp_prefix: &str,
    is_root: bool,
    map: &mut BTreeMap<PathBuf, Snap>,
) {
    if !is_root
        && path
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with(temp_prefix))
    {
        return;
    }
    let Ok(md) = std::fs::symlink_metadata(path) else {
        return;
    };
    // Symlinks are recorded but never descended, which also makes cycles
    // impossible for the polling watcher. Directory size and mtime are
    // dropped from the snapshot: both change whenever a child is created
    // or removed (APFS quite eagerly), and reporting them would bury the
    // child's own event under parent-directory noise.
    let is_dir = md.file_type().is_dir();
    if !is_root || !is_dir {
        let relative = path.strip_prefix(root).unwrap_or(path).to_path_buf();
        map.insert(
            relative,
            Snap {
                is_dir,
                len: if is_dir { 0 } else { md.len() },
                modified: if is_dir { None } else { md.modified().ok() },
                permissions: mode_of(&md),
            },
        );
    }
    if is_dir {
        if let Ok(reader) = std::fs::read_dir(path) {
            for entry in reader.flatten() {
                snapshot_into(&entry.path(), root, temp_prefix, false, map);
            }
        }
    }
}

fn diff_snapshots(
    before: &BTreeMap<PathBuf, Snap>,
    after: &BTreeMap<PathBuf, Snap>,
    root: &Path,
) -> Vec<WatchEvent> {
    let event_path = |relative: &Path| {
        if relative.as_os_str().is_empty() {
            root.to_path_buf()
        } else {
            root.join(relative)
        }
    };
    let mut events = Vec::new();
    for (relative, snap) in after {
        match before.get(relative) {
            // Absent in the previous snapshot is always Created, never
            // Modified.
            None => events.push(WatchEvent {
                kind: WatchEventKind::Created,
                path: event_path(relative),
            }),
            Some(old) if old != snap => events.push(WatchEvent {
                kind: WatchEventKind::Modified,
                path: event_path(relative),
            }),
            Some(_) => {}
        }
    }
    for relative in before.keys() {
        if !after.contains_key(relative) {
            events.push(WatchEvent {
                kind: WatchEventKind::Removed,
                path: event_path(relative),
            });
        }
    }
    events
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    use std::os::unix::fs::{symlink, PermissionsExt};

    fn err_kind<T>(result: Result<T, FsError>, what: &str) -> FsErrorKind {
        match result {
            Ok(_) => panic!("{what} should have failed"),
            Err(e) => e.kind(),
        }
    }

    fn entry_names(fs: &dyn Fs, path: &Path) -> Vec<String> {
        block_on(fs.read_dir(path))
            .unwrap()
            .iter()
            .map(|e| e.name.to_string_lossy().into_owned())
            .collect()
    }

    fn file_name_of(path: &Path) -> String {
        path.file_name()
            .expect("event path has a file name")
            .to_string_lossy()
            .into_owned()
    }

    /// Every behaviour in the acceptance criteria, run against both
    /// backends. `set_mode` chmods where the backend supports it and
    /// reports whether it did, so permission preservation is asserted
    /// exactly where it is meaningful.
    fn suite(fs: &dyn Fs, set_mode: &dyn Fn(&Path, u32) -> bool) {
        let p = Path::new;

        // Missing paths.
        assert_eq!(
            err_kind(block_on(fs.metadata(p("nope"))), "metadata missing"),
            FsErrorKind::NotFound
        );
        assert_eq!(
            err_kind(block_on(fs.read(p("nope"))), "read missing"),
            FsErrorKind::NotFound
        );
        assert!(!block_on(fs.exists(p("nope"))));

        // Writes require an existing parent; create_dir_all is idempotent.
        assert_eq!(
            err_kind(
                block_on(fs.write_atomic(p("a/b.txt"), b"x")),
                "write without parent"
            ),
            FsErrorKind::NotFound
        );
        block_on(fs.create_dir_all(p("a/b"))).unwrap();
        block_on(fs.create_dir_all(p("a/b"))).unwrap();
        assert!(block_on(fs.metadata(p("a/b"))).unwrap().is_dir);

        // A file in the way of create_dir_all fails.
        block_on(fs.write_atomic(p("a/file.txt"), b"f")).unwrap();
        assert_eq!(
            err_kind(
                block_on(fs.create_dir_all(p("a/file.txt/sub"))),
                "create_dir_all through file"
            ),
            FsErrorKind::NotADirectory
        );
        // Regression (issue #735): create_dir_all AT an existing file
        // fails too, matching LocalFs (AlreadyExists) — it used to
        // return Ok, claiming a directory where a file sits.
        assert_eq!(
            err_kind(
                block_on(fs.create_dir_all(p("a/file.txt"))),
                "create_dir_all on existing file"
            ),
            FsErrorKind::AlreadyExists
        );

        // Issue #791: a path traversing a regular file as an
        // intermediate component is NotADirectory on both backends
        // (the OS answers ENOTDIR) — never NotFound. A genuinely
        // missing intermediate stays NotFound.
        assert_eq!(
            err_kind(
                block_on(fs.metadata(p("a/file.txt/sub"))),
                "metadata through file"
            ),
            FsErrorKind::NotADirectory
        );
        assert_eq!(
            err_kind(block_on(fs.read(p("a/file.txt/sub"))), "read through file"),
            FsErrorKind::NotADirectory
        );
        assert_eq!(
            err_kind(
                block_on(fs.read_dir(p("a/file.txt/sub"))),
                "read_dir through file"
            ),
            FsErrorKind::NotADirectory
        );
        assert_eq!(
            err_kind(
                block_on(fs.remove(p("a/file.txt/sub"))),
                "remove through file"
            ),
            FsErrorKind::NotADirectory
        );
        assert_eq!(
            err_kind(
                block_on(fs.rename(p("a/file.txt/sub"), p("a/b/moved"))),
                "rename source through file"
            ),
            FsErrorKind::NotADirectory
        );
        assert_eq!(
            err_kind(
                block_on(fs.rename(p("a/file.txt"), p("a/file.txt/sub"))),
                "rename destination through file"
            ),
            FsErrorKind::NotADirectory
        );
        assert_eq!(
            err_kind(
                block_on(fs.write_atomic(p("a/file.txt/sub"), b"x")),
                "write through file"
            ),
            FsErrorKind::NotADirectory
        );
        assert_eq!(
            err_kind(
                block_on(fs.read(p("a/nope/sub"))),
                "read through missing directory"
            ),
            FsErrorKind::NotFound
        );

        // CRLF bytes survive a save byte-for-byte (no normalisation).
        let crlf = b"one\r\ntwo\r\n";
        block_on(fs.write_atomic(p("a/b/hello.txt"), crlf)).unwrap();
        assert_eq!(block_on(fs.read(p("a/b/hello.txt"))).unwrap(), crlf);
        assert_eq!(
            block_on(fs.read_string(p("a/b/hello.txt"))).unwrap(),
            "one\r\ntwo\r\n"
        );
        let md = block_on(fs.metadata(p("a/b/hello.txt"))).unwrap();
        assert!(md.is_file && !md.is_dir && md.len == crlf.len() as u64);
        assert!(block_on(fs.exists(p("a/b/hello.txt"))));

        // A shorter overwrite replaces exactly — no trailing stale bytes.
        block_on(fs.write_atomic(p("a/b/hello.txt"), b"x")).unwrap();
        assert_eq!(block_on(fs.read(p("a/b/hello.txt"))).unwrap(), b"x");

        // Permissions survive an atomic save where chmod is supported.
        let mut expected: &[u8] = b"x";
        if set_mode(p("a/b/hello.txt"), 0o600) {
            block_on(fs.write_atomic(p("a/b/hello.txt"), b"yz")).unwrap();
            expected = b"yz";
            let md = block_on(fs.metadata(p("a/b/hello.txt"))).unwrap();
            assert_eq!(md.permissions & 0o777, 0o600);
        }

        // A read-only file refuses the save and keeps its bytes
        // (issue #504): rename-over-a-0o444-file must not clobber it.
        if set_mode(p("a/b/hello.txt"), 0o444) {
            assert_eq!(
                err_kind(
                    block_on(fs.write_atomic(p("a/b/hello.txt"), b"clobber")),
                    "write read-only file"
                ),
                FsErrorKind::PermissionDenied
            );
            assert_eq!(
                block_on(fs.read(p("a/b/hello.txt"))).unwrap(),
                expected,
                "read-only file must be untouched by the refused save"
            );
            // Restore a writable mode for the steps below.
            assert!(set_mode(p("a/b/hello.txt"), 0o644));
        }

        // Binary data round-trips; invalid UTF-8 is an InvalidData error
        // for read_string but plain bytes for read.
        let all_bytes: Vec<u8> = (0..=255u8).collect();
        block_on(fs.write_atomic(p("a/b/bin.dat"), &all_bytes)).unwrap();
        assert_eq!(block_on(fs.read(p("a/b/bin.dat"))).unwrap(), all_bytes);
        assert_eq!(
            err_kind(
                block_on(fs.read_string(p("a/b/bin.dat"))),
                "read_string binary"
            ),
            FsErrorKind::InvalidData
        );

        // Directory listings are sorted and kind-correct.
        assert_eq!(entry_names(fs, p("a/b")), ["bin.dat", "hello.txt"]);
        assert_eq!(entry_names(fs, p(".")), ["a"]);
        assert_eq!(
            err_kind(block_on(fs.read_dir(p("missing"))), "read_dir missing"),
            FsErrorKind::NotFound
        );
        assert_eq!(
            err_kind(block_on(fs.read_dir(p("a/b/hello.txt"))), "read_dir file"),
            FsErrorKind::NotADirectory
        );
        assert_eq!(
            err_kind(block_on(fs.read(p("a/b"))), "read directory"),
            FsErrorKind::IsDirectory
        );

        // Rename carries content (and permissions) and frees the source.
        block_on(fs.rename(p("a/b/hello.txt"), p("a/b/renamed.txt"))).unwrap();
        assert_eq!(
            err_kind(block_on(fs.read(p("a/b/hello.txt"))), "renamed source"),
            FsErrorKind::NotFound
        );
        assert_eq!(block_on(fs.read(p("a/b/renamed.txt"))).unwrap(), expected);

        // Rename onto an existing file replaces it.
        block_on(fs.write_atomic(p("a/b/other.txt"), b"other-data")).unwrap();
        block_on(fs.rename(p("a/b/renamed.txt"), p("a/b/other.txt"))).unwrap();
        assert_eq!(block_on(fs.read(p("a/b/other.txt"))).unwrap(), expected);
        assert_eq!(
            err_kind(
                block_on(fs.rename(p("a/b/nope.txt"), p("a/b/x.txt"))),
                "rename missing"
            ),
            FsErrorKind::NotFound
        );

        // Rename onto the wrong kind fails on both backends.
        block_on(fs.create_dir_all(p("a/renamedir"))).unwrap();
        assert_eq!(
            err_kind(
                block_on(fs.rename(p("a/b/other.txt"), p("a/renamedir"))),
                "rename file onto dir"
            ),
            FsErrorKind::IsDirectory
        );
        assert_eq!(
            err_kind(
                block_on(fs.rename(p("a/renamedir"), p("a/b/other.txt"))),
                "rename dir onto file"
            ),
            FsErrorKind::NotADirectory
        );

        // Writing over a directory fails and leaves the directory intact.
        block_on(fs.create_dir_all(p("d"))).unwrap();
        assert_eq!(
            err_kind(block_on(fs.write_atomic(p("d"), b"x")), "write over dir"),
            FsErrorKind::IsDirectory
        );
        assert!(entry_names(fs, p("d")).is_empty());

        // Remove: file yes, empty dir yes, non-empty dir no, root no.
        block_on(fs.remove(p("a/file.txt"))).unwrap();
        assert_eq!(
            err_kind(block_on(fs.remove(p("a/file.txt"))), "remove missing"),
            FsErrorKind::NotFound
        );
        assert_eq!(
            err_kind(block_on(fs.remove(p("a"))), "remove non-empty dir"),
            FsErrorKind::DirectoryNotEmpty
        );
        assert_eq!(
            err_kind(block_on(fs.remove(p("."))), "remove root"),
            FsErrorKind::InvalidPath
        );
        block_on(fs.remove(p("d"))).unwrap();

        // Root escapes are rejected; internal `..` is fine.
        assert_eq!(
            err_kind(
                block_on(fs.write_atomic(p("../escape.txt"), b"x")),
                "write escaping root"
            ),
            FsErrorKind::OutsideRoot
        );
        assert_eq!(
            err_kind(
                block_on(fs.metadata(p("../../etc/passwd"))),
                "metadata escaping root"
            ),
            FsErrorKind::OutsideRoot
        );
        block_on(fs.create_dir_all(p("x/../y"))).unwrap();
        assert!(block_on(fs.metadata(p("y"))).unwrap().is_dir);

        // Watching reports create / modify / remove / rename in order.
        block_on(fs.create_dir_all(p("watched"))).unwrap();
        let mut stream = block_on(fs.watch(p("watched"))).unwrap();
        block_on(fs.write_atomic(p("watched/one.txt"), b"1")).unwrap();
        let event = block_on(stream.next()).expect("create event");
        assert_eq!(event.kind, WatchEventKind::Created);
        assert_eq!(file_name_of(&event.path), "one.txt");

        block_on(fs.write_atomic(p("watched/one.txt"), b"22")).unwrap();
        let event = block_on(stream.next()).expect("modify event");
        assert_eq!(event.kind, WatchEventKind::Modified);
        assert_eq!(file_name_of(&event.path), "one.txt");

        block_on(fs.create_dir_all(p("watched/sub"))).unwrap();
        let event = block_on(stream.next()).expect("mkdir event");
        assert_eq!(event.kind, WatchEventKind::Created);
        assert_eq!(file_name_of(&event.path), "sub");

        block_on(fs.remove(p("watched/one.txt"))).unwrap();
        let event = block_on(stream.next()).expect("remove event");
        assert_eq!(event.kind, WatchEventKind::Removed);
        assert_eq!(file_name_of(&event.path), "one.txt");

        block_on(fs.rename(p("watched/sub"), p("watched/sub2"))).unwrap();
        let first = block_on(stream.next()).expect("rename event 1");
        let second = block_on(stream.next()).expect("rename event 2");
        let mut names = [file_name_of(&first.path), file_name_of(&second.path)];
        names.sort();
        assert_eq!(names, ["sub", "sub2"]);
        let mut kinds = [first.kind, second.kind];
        kinds.sort_by_key(|k| match k {
            WatchEventKind::Created => 0,
            WatchEventKind::Modified => 1,
            WatchEventKind::Removed => 2,
        });
        assert_eq!(kinds, [WatchEventKind::Created, WatchEventKind::Removed]);
        drop(stream);
    }

    #[test]
    fn fakefs_passes_suite() {
        let fs = FakeFs::new();
        let set_mode = |path: &Path, mode: u32| {
            let Ok(comps) = rooted_components(path) else {
                return false;
            };
            let mut inner = fs.lock();
            match node_at_mut(&mut inner.root, &comps) {
                Some(node) => {
                    node.mode = mode;
                    true
                }
                None => false,
            }
        };
        suite(&fs, &set_mode);
    }

    /// Minimal unique tempdir for LocalFs tests (std-only, removed on drop).
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            loop {
                let candidate = std::env::temp_dir().join(format!(
                    "kestrel-fs-test-{}-{}",
                    std::process::id(),
                    COUNTER.fetch_add(1, Ordering::Relaxed)
                ));
                match std::fs::create_dir(&candidate) {
                    Ok(()) => return Self(candidate),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(e) => panic!("cannot create tempdir: {e}"),
                }
            }
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn localfs_passes_suite() {
        let temp = TempDir::new();
        let fs = LocalFs::new(temp.path()).unwrap();
        #[cfg(unix)]
        let set_mode = |path: &Path, mode: u32| {
            std::fs::set_permissions(
                temp.path().join(path),
                std::fs::Permissions::from_mode(mode),
            )
            .is_ok()
        };
        #[cfg(not(unix))]
        let set_mode = |_: &Path, _: u32| false;
        suite(&fs, &set_mode);
    }

    #[test]
    fn localfs_absolute_paths_must_stay_under_root() {
        let temp = TempDir::new();
        let fs = LocalFs::new(temp.path()).unwrap();
        let inside = temp.path().join("abs.txt");
        block_on(fs.write_atomic(&inside, b"abs")).unwrap();
        assert_eq!(block_on(fs.read(Path::new("abs.txt"))).unwrap(), b"abs");

        let outside = TempDir::new();
        let outside_file = outside.path().join("secret.txt");
        std::fs::write(&outside_file, b"secret").unwrap();
        assert_eq!(
            err_kind(block_on(fs.read(&outside_file)), "absolute outside root"),
            FsErrorKind::OutsideRoot
        );
        assert_eq!(
            err_kind(block_on(fs.metadata(Path::new("/etc"))), "absolute /etc"),
            FsErrorKind::OutsideRoot
        );
        assert_eq!(
            err_kind(LocalFs::new(&outside_file), "root that is a file"),
            FsErrorKind::NotADirectory
        );
    }

    /// Regression (macOS/iPadOS): the root is canonicalised at
    /// construction (`/var/...` becomes `/private/var/...`), so a
    /// caller's absolute path spelled through the non-canonical alias
    /// must still resolve under the root instead of being rejected as
    /// escaping it. Reproduced portably with a symlink to the tempdir.
    #[cfg(unix)]
    #[test]
    fn localfs_absolute_paths_under_symlinked_root_alias() {
        let temp = TempDir::new();
        let holder = TempDir::new();
        let alias = holder.path().join("root-alias");
        symlink(temp.path(), &alias).unwrap();

        let fs = LocalFs::new(temp.path()).unwrap();

        // File at the root, spelled through the alias.
        let aliased = alias.join("abs.txt");
        block_on(fs.write_atomic(&aliased, b"via-alias")).unwrap();
        assert_eq!(
            block_on(fs.read(Path::new("abs.txt"))).unwrap(),
            b"via-alias"
        );
        assert_eq!(block_on(fs.read(&aliased)).unwrap(), b"via-alias");

        // Nested file whose tail does not exist yet: containment is
        // decided by canonicalising the existing `alias/sub` ancestor.
        block_on(fs.create_dir_all(Path::new("sub"))).unwrap();
        let deep = alias.join("sub").join("deep.txt");
        block_on(fs.write_atomic(&deep, b"deep")).unwrap();
        assert_eq!(
            block_on(fs.read(Path::new("sub/deep.txt"))).unwrap(),
            b"deep"
        );

        // The alias must not become a way out of the root either.
        assert_eq!(
            err_kind(
                block_on(fs.read(&alias.join("../escape.txt"))),
                "alias escape"
            ),
            FsErrorKind::OutsideRoot
        );
    }

    #[cfg(unix)]
    #[test]
    fn localfs_symlink_escape_is_rejected() {
        let temp = TempDir::new();
        let outside = TempDir::new();
        std::fs::write(outside.path().join("secret.txt"), b"secret").unwrap();
        symlink(
            outside.path().join("secret.txt"),
            temp.path().join("link.txt"),
        )
        .unwrap();
        symlink(outside.path(), temp.path().join("linkdir")).unwrap();

        let fs = LocalFs::new(temp.path()).unwrap();
        assert_eq!(
            err_kind(block_on(fs.read(Path::new("link.txt"))), "symlink file"),
            FsErrorKind::OutsideRoot
        );
        assert_eq!(
            err_kind(
                block_on(fs.read(Path::new("linkdir/secret.txt"))),
                "symlink dir"
            ),
            FsErrorKind::OutsideRoot
        );
        assert_eq!(
            err_kind(
                block_on(fs.write_atomic(Path::new("link.txt"), b"pwned")),
                "symlink write"
            ),
            FsErrorKind::OutsideRoot
        );
        // The outside file is untouched.
        assert_eq!(
            std::fs::read(outside.path().join("secret.txt")).unwrap(),
            b"secret"
        );
    }

    /// Regression (issue #511): `..` following a symlink component
    /// must pop the symlink *target's* parent (OS semantics), not
    /// the spelled component's — the lexical walk used to read and
    /// write a different file than the OS path denotes.
    #[cfg(unix)]
    #[test]
    fn localfs_dotdot_after_symlink_uses_os_semantics() {
        let temp = TempDir::new();
        let fs = LocalFs::new(temp.path()).unwrap();
        block_on(fs.create_dir_all(Path::new("sub"))).unwrap();
        block_on(fs.create_dir_all(Path::new("outside"))).unwrap();
        std::fs::write(temp.path().join("secret.txt"), b"ROOT-SECRET").unwrap();
        std::fs::write(temp.path().join("sub/secret.txt"), b"SUB-SECRET").unwrap();
        symlink(temp.path().join("outside"), temp.path().join("sub/linkout")).unwrap();

        // OS: sub/linkout/../secret.txt == root/secret.txt.
        assert_eq!(
            block_on(fs.read(Path::new("sub/linkout/../secret.txt"))).unwrap(),
            b"ROOT-SECRET"
        );
        // Writes land on the same file, not the lexical sibling.
        block_on(fs.write_atomic(Path::new("sub/linkout/../written.txt"), b"w")).unwrap();
        assert_eq!(
            std::fs::read(temp.path().join("written.txt")).unwrap(),
            b"w"
        );
        assert!(!temp.path().join("sub/written.txt").exists());
    }

    #[cfg(unix)]
    #[test]
    fn localfs_dotdot_after_escaping_symlink_is_outside_root() {
        // The same walk must still refuse escapes: linkout points
        // outside the root, so linkout/../secret.txt really lands
        // beside the root and is rejected.
        let temp = TempDir::new();
        let outside = TempDir::new();
        let fs = LocalFs::new(temp.path()).unwrap();
        block_on(fs.create_dir_all(Path::new("sub"))).unwrap();
        symlink(outside.path(), temp.path().join("sub/linkout")).unwrap();
        assert_eq!(
            err_kind(
                block_on(fs.read(Path::new("sub/linkout/../secret.txt"))),
                "dotdot after escaping symlink"
            ),
            FsErrorKind::OutsideRoot
        );
        assert_eq!(
            err_kind(
                block_on(fs.write_atomic(Path::new("sub/linkout/../secret.txt"), b"x")),
                "write dotdot after escaping symlink"
            ),
            FsErrorKind::OutsideRoot
        );
    }

    /// Regression (issue #587): `..` (or any further component)
    /// after a *dangling* symlink must fail like the OS (ENOENT)
    /// instead of lexically popping the link name and reading or
    /// writing the sibling file. Paths that merely *end* at a
    /// dangling symlink keep their existing behaviour (#507 save
    /// refusal, #567 remove acting on the link itself).
    #[cfg(unix)]
    #[test]
    fn localfs_dotdot_after_dangling_symlink_is_not_found() {
        let temp = TempDir::new();
        let fs = LocalFs::new(temp.path()).unwrap();
        let root = temp.path();
        std::fs::write(root.join("secret.txt"), b"ROOT-SECRET").unwrap();
        symlink("missing-target", root.join("link")).unwrap();

        // Reads through `link/..` refuse; the lexical sibling is
        // never served.
        assert_eq!(
            err_kind(
                block_on(fs.read(Path::new("link/../secret.txt"))),
                "read dotdot after dangling symlink"
            ),
            FsErrorKind::NotFound
        );
        assert_eq!(
            err_kind(
                block_on(fs.metadata(Path::new("link/../secret.txt"))),
                "metadata dotdot after dangling symlink"
            ),
            FsErrorKind::NotFound
        );
        // Writes through `link/..` refuse and create nothing at
        // the lexical sibling.
        assert_eq!(
            err_kind(
                block_on(fs.write_atomic(Path::new("link/../evil.txt"), b"pwned")),
                "write dotdot after dangling symlink"
            ),
            FsErrorKind::NotFound
        );
        assert!(!root.join("evil.txt").exists());
        assert_eq!(
            err_kind(
                block_on(fs.create_dir_all(Path::new("link/../newdir"))),
                "create_dir_all dotdot after dangling symlink"
            ),
            FsErrorKind::NotFound
        );
        assert!(!root.join("newdir").exists());
        // Any further component resolved through the dangling
        // link refuses the same way.
        assert_eq!(
            err_kind(
                block_on(fs.write_atomic(Path::new("link/written.txt"), b"pwned")),
                "write through dangling symlink"
            ),
            FsErrorKind::NotFound
        );
        assert!(!root.join("written.txt").exists());
        assert!(!root.join("missing-target").exists());
        // Remove through `link/..` refuses too (its parent resolves
        // through the dangling link).
        assert_eq!(
            err_kind(
                block_on(fs.remove(Path::new("link/../secret.txt"))),
                "remove dotdot after dangling symlink"
            ),
            FsErrorKind::NotFound
        );
        assert_eq!(
            std::fs::read(root.join("secret.txt")).unwrap(),
            b"ROOT-SECRET"
        );

        // Ending at the dangling symlink keeps today's behaviour:
        // the save refuses (#507) and the link survives, and
        // removing the path removes the link itself (#567).
        assert_eq!(
            err_kind(
                block_on(fs.write_atomic(Path::new("link"), b"data")),
                "save through dangling symlink at target"
            ),
            FsErrorKind::InvalidPath
        );
        assert!(
            root.join("link")
                .symlink_metadata()
                .unwrap()
                .file_type()
                .is_symlink(),
            "link must survive the refused save"
        );
        block_on(fs.remove(Path::new("link"))).unwrap();
        assert!(root.join("link").symlink_metadata().is_err());
    }

    #[test]
    fn localfs_save_long_filename_at_name_max() {
        // Regression (issue #505): the temp name used to append the
        // full filename past NAME_MAX, so a 255-byte filename could
        // never be saved. The temp name is now truncated to fit.
        let temp = TempDir::new();
        let fs = LocalFs::new(temp.path()).unwrap();
        let name = format!("{}.txt", "a".repeat(251));
        assert_eq!(name.len(), 255);
        block_on(fs.write_atomic(Path::new(&name), b"data")).unwrap();
        assert_eq!(block_on(fs.read(Path::new(&name))).unwrap(), b"data");
        // Shorter overwrite replaces exactly; no temp litter remains.
        block_on(fs.write_atomic(Path::new(&name), b"x")).unwrap();
        assert_eq!(block_on(fs.read(Path::new(&name))).unwrap(), b"x");
        let names = entry_names(&fs, Path::new("."));
        assert_eq!(names, [name]);
    }

    #[cfg(unix)]
    #[test]
    fn localfs_read_fifo_refuses_promptly_and_preserves_it() {
        // Regression (issue #651): reading a FIFO used to block in
        // `open(2)` until a writer appeared — forever, for a stray
        // pipe in a project folder. Non-regular paths must refuse
        // with `InvalidPath` (mirroring the #590 write refusal),
        // including via a symlink; the FIFO itself is untouched.
        use std::os::unix::fs::FileTypeExt;
        let temp = TempDir::new();
        let fs = LocalFs::new(temp.path()).unwrap();
        let fifo = temp.path().join("pipe");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("spawn mkfifo");
        assert!(status.success(), "mkfifo failed");
        std::os::unix::fs::symlink("pipe", temp.path().join("pipelink")).unwrap();
        assert_eq!(
            err_kind(block_on(fs.read(Path::new("pipe"))), "read fifo"),
            FsErrorKind::InvalidPath
        );
        assert_eq!(
            err_kind(
                block_on(fs.read(Path::new("pipelink"))),
                "read fifo via symlink"
            ),
            FsErrorKind::InvalidPath
        );
        let md = std::fs::symlink_metadata(&fifo).unwrap();
        assert!(
            md.file_type().is_fifo(),
            "the FIFO must survive the refused read"
        );
        // Directories still report IsDirectory, missing files NotFound.
        assert_eq!(
            err_kind(block_on(fs.read(Path::new("."))), "read dir"),
            FsErrorKind::IsDirectory
        );
        assert_eq!(
            err_kind(block_on(fs.read(Path::new("missing.txt"))), "read missing"),
            FsErrorKind::NotFound
        );
    }

    #[cfg(unix)]
    #[test]
    fn localfs_save_to_fifo_refuses_and_preserves_it() {
        // Regression (issue #590): saving onto a FIFO used to
        // replace the node itself with a regular file via
        // temp+rename, destroying the pipe. Non-regular targets
        // (FIFO/socket/device) must refuse untouched, like
        // directories and dangling symlinks.
        use std::os::unix::fs::FileTypeExt;
        let temp = TempDir::new();
        let fs = LocalFs::new(temp.path()).unwrap();
        let fifo = temp.path().join("pipe");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("spawn mkfifo");
        assert!(status.success(), "mkfifo failed");
        assert_eq!(
            err_kind(
                block_on(fs.write_atomic(Path::new("pipe"), b"data")),
                "save onto fifo"
            ),
            FsErrorKind::InvalidPath
        );
        let md = std::fs::symlink_metadata(&fifo).unwrap();
        assert!(
            md.file_type().is_fifo(),
            "the FIFO must survive the refused save"
        );
        // No temp litter from the refused save.
        assert_eq!(entry_names(&fs, Path::new(".")), ["pipe"]);
    }

    #[cfg(unix)]
    #[test]
    fn localfs_save_dangling_symlink_refuses_and_preserves_link() {
        // Regression (issue #507): saving through a dangling symlink
        // used to replace the link itself with a regular file.
        let temp = TempDir::new();
        let fs = LocalFs::new(temp.path()).unwrap();
        std::os::unix::fs::symlink("missing-target.txt", temp.path().join("link.txt")).unwrap();
        assert_eq!(
            err_kind(
                block_on(fs.write_atomic(Path::new("link.txt"), b"data")),
                "save through dangling symlink"
            ),
            FsErrorKind::InvalidPath
        );
        let md = std::fs::symlink_metadata(temp.path().join("link.txt")).unwrap();
        assert!(
            md.file_type().is_symlink(),
            "link must survive the refused save"
        );
        assert!(
            !temp.path().join("missing-target.txt").exists(),
            "no target file may be created"
        );
        assert_eq!(entry_names(&fs, Path::new(".")), ["link.txt"]);
    }

    /// Issue #648: namespace operations fsync their directories.
    /// The fsync itself is not observable without power-loss or
    /// strace fault injection; this pins that the sync hooks keep
    /// the operations exact (nested create, cross-directory
    /// rename, removal) and never turn a success into a failure.
    #[test]
    fn localfs_namespace_ops_exact_after_dir_sync() {
        let temp = TempDir::new();
        let fs = LocalFs::new(temp.path()).unwrap();
        let p = |s: &'static str| Path::new(s);

        // Multi-level create_dir_all, then idempotent re-create.
        block_on(fs.create_dir_all(p("a/b/c"))).unwrap();
        block_on(fs.create_dir_all(p("a/b/c"))).unwrap();
        assert!(temp.path().join("a/b/c").is_dir());

        // Cross-directory rename lands exactly once.
        block_on(fs.write_atomic(p("a/b/f.txt"), b"data")).unwrap();
        block_on(fs.rename(p("a/b/f.txt"), p("a/moved.txt"))).unwrap();
        assert!(!temp.path().join("a/b/f.txt").exists());
        assert_eq!(
            std::fs::read(temp.path().join("a/moved.txt")).unwrap(),
            b"data"
        );

        // Removal of a file and of an (empty) directory.
        block_on(fs.remove(p("a/moved.txt"))).unwrap();
        assert!(!temp.path().join("a/moved.txt").exists());
        block_on(fs.remove(p("a/b/c"))).unwrap();
        assert!(!temp.path().join("a/b/c").exists());
        assert!(temp.path().join("a/b").is_dir());
    }

    /// Regression (issue #567): `remove`/`rename` resolve that follows
    /// the final symlink used to delete/move the link's *target* and
    /// leave the link dangling. They now act on the link itself, like
    /// POSIX `unlink`/`rename`, on both sides of a rename.
    #[cfg(unix)]
    #[test]
    fn localfs_remove_and_rename_act_on_symlink_itself() {
        let temp = TempDir::new();
        let fs = LocalFs::new(temp.path()).unwrap();
        let root = temp.path();
        std::fs::write(root.join("real.txt"), b"real").unwrap();
        symlink(root.join("real.txt"), root.join("link.txt")).unwrap();
        std::fs::create_dir(root.join("realdir")).unwrap();
        symlink(root.join("realdir"), root.join("linkdir")).unwrap();
        symlink("missing.txt", root.join("dangling.txt")).unwrap();

        // Renaming a symlink moves the link; the target stays put.
        block_on(fs.rename(Path::new("link.txt"), Path::new("moved.txt"))).unwrap();
        assert_eq!(std::fs::read(root.join("real.txt")).unwrap(), b"real");
        assert!(
            root.join("moved.txt")
                .symlink_metadata()
                .unwrap()
                .file_type()
                .is_symlink(),
            "the moved node is still the link"
        );
        assert!(root.join("link.txt").symlink_metadata().is_err());

        // Renaming onto a symlink replaces the link, not the target.
        std::fs::write(root.join("src.txt"), b"src-data").unwrap();
        symlink(root.join("real.txt"), root.join("dest.txt")).unwrap();
        block_on(fs.rename(Path::new("src.txt"), Path::new("dest.txt"))).unwrap();
        assert_eq!(std::fs::read(root.join("real.txt")).unwrap(), b"real");
        assert_eq!(std::fs::read(root.join("dest.txt")).unwrap(), b"src-data");
        assert!(
            !root
                .join("dest.txt")
                .symlink_metadata()
                .unwrap()
                .file_type()
                .is_symlink(),
            "destination link was replaced by the moved file"
        );

        // Removing a symlink-to-directory removes the link; the
        // (empty) target directory survives.
        block_on(fs.remove(Path::new("linkdir"))).unwrap();
        assert!(root.join("realdir").is_dir());
        assert!(root.join("linkdir").symlink_metadata().is_err());

        // Removing a dangling symlink removes the link.
        block_on(fs.remove(Path::new("dangling.txt"))).unwrap();
        assert!(root.join("dangling.txt").symlink_metadata().is_err());
        assert!(!root.join("missing.txt").exists());

        // Renaming a dangling symlink onto itself is a no-op.
        symlink("missing.txt", root.join("self.txt")).unwrap();
        block_on(fs.rename(Path::new("self.txt"), Path::new("self.txt"))).unwrap();
        assert!(root
            .join("self.txt")
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink());

        // Removing a symlink that points *outside* the root removes
        // only the link; the outside file is untouched.
        let outside = TempDir::new();
        std::fs::write(outside.path().join("secret.txt"), b"secret").unwrap();
        symlink(outside.path().join("secret.txt"), root.join("outlink.txt")).unwrap();
        block_on(fs.remove(Path::new("outlink.txt"))).unwrap();
        assert_eq!(
            std::fs::read(outside.path().join("secret.txt")).unwrap(),
            b"secret"
        );
        assert!(root.join("outlink.txt").symlink_metadata().is_err());
    }

    #[test]
    fn localfs_atomic_save_leaves_no_temp_files() {
        let temp = TempDir::new();
        let fs = LocalFs::new(temp.path()).unwrap();
        block_on(fs.write_atomic(Path::new("f.txt"), b"data")).unwrap();
        block_on(fs.create_dir_all(Path::new("dir"))).unwrap();
        // A failing save must clean up after itself too.
        assert!(block_on(fs.write_atomic(Path::new("dir"), b"x")).is_err());
        let names = entry_names(&fs, Path::new("."));
        assert!(
            names.iter().all(|n| !n.starts_with(".kestrel-tmp-")),
            "temp leftovers: {names:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn localfs_permissions_survive_atomic_save() {
        let temp = TempDir::new();
        let fs = LocalFs::new(temp.path()).unwrap();
        block_on(fs.write_atomic(Path::new("script.sh"), b"#!/bin/sh\n")).unwrap();
        std::fs::set_permissions(
            temp.path().join("script.sh"),
            std::fs::Permissions::from_mode(0o750),
        )
        .unwrap();
        block_on(fs.write_atomic(Path::new("script.sh"), b"#!/bin/sh\nexit 0\n")).unwrap();
        let md = block_on(fs.metadata(Path::new("script.sh"))).unwrap();
        assert_eq!(md.permissions & 0o777, 0o750);
    }

    #[test]
    fn localfs_watch_never_reports_atomic_temp_files() {
        // Regression: a poll landing between an atomic save's temp-file
        // creation and its rename used to surface the temp file as the
        // first watch event for the target.
        let temp = TempDir::new();
        let fs = LocalFs::new(temp.path()).unwrap();
        let mut stream = block_on(fs.watch(Path::new("."))).unwrap();
        for i in 0..20u8 {
            block_on(fs.write_atomic(Path::new("target.txt"), &[i; 64])).unwrap();
            let event = block_on(stream.next()).expect("event per atomic save");
            assert_eq!(file_name_of(&event.path), "target.txt");
            assert_eq!(
                event.kind,
                if i == 0 {
                    WatchEventKind::Created
                } else {
                    WatchEventKind::Modified
                }
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn localfs_save_skips_stale_temp_from_crashed_process() {
        // Regression (issue #586): a temp left by a process that died
        // mid-save (jetsam) blocks the save whose replayed counter
        // reaches the same name after pid reuse. The save must skip
        // to a free name instead of failing AlreadyExists, and must
        // not delete the stale file it collided with.
        let temp = TempDir::new();
        let fs = LocalFs::new(temp.path()).unwrap();
        block_on(fs.write_atomic(Path::new("f.txt"), b"old")).unwrap();
        let next = TEMP_COUNTER.load(Ordering::Relaxed);
        let mut planted = Vec::new();
        for c in next..next + 8 {
            let name = format!(".kestrel-tmp-{}-{c}-f.txt", std::process::id());
            std::fs::write(temp.path().join(&name), b"stale").unwrap();
            planted.push(name);
        }
        block_on(fs.write_atomic(Path::new("f.txt"), b"new content")).unwrap();
        assert_eq!(
            block_on(fs.read(Path::new("f.txt"))).unwrap(),
            b"new content"
        );
        for name in &planted {
            assert_eq!(
                std::fs::read(temp.path().join(name)).unwrap(),
                b"stale",
                "stale temp {name} must be left untouched"
            );
        }
    }

    /// Issue #688: a save sweeps stale crash-leftover temps from
    /// the destination's parent directory only — a foreign-pid temp
    /// older than the threshold goes, while a fresh foreign temp, an
    /// own-pid temp (however old), lookalike names, non-temp files,
    /// and leftovers in other directories all stay, and the save
    /// itself succeeds.
    #[test]
    fn localfs_write_atomic_sweeps_stale_foreign_temps_in_parent_only() {
        fn backdate(path: &Path, when: SystemTime) {
            let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
            file.set_times(std::fs::FileTimes::new().set_modified(when))
                .unwrap();
        }

        let temp = TempDir::new();
        let fs = LocalFs::new(temp.path()).unwrap();
        let root = temp.path().to_path_buf();
        let own_pid = std::process::id();
        let foreign_pid = own_pid.wrapping_add(123_456);
        assert_ne!(foreign_pid, own_pid);
        let old = SystemTime::now() - Duration::from_secs(3600);

        // The one file the sweep must delete: foreign pid, backdated.
        let stale = root.join(format!(".kestrel-tmp-{foreign_pid}-0-f.txt"));
        std::fs::write(&stale, b"crash leftover").unwrap();
        backdate(&stale, old);

        // Kept: a fresh foreign-pid temp (possibly live mid-save).
        let fresh = root.join(format!(".kestrel-tmp-{foreign_pid}-1-f.txt"));
        std::fs::write(&fresh, b"in flight").unwrap();

        // Kept: an own-pid temp, even backdated (this process's own
        // temps are never swept, whatever their age).
        let own_stale = root.join(format!(".kestrel-tmp-{own_pid}-0-f.txt"));
        std::fs::write(&own_stale, b"own stale").unwrap();
        backdate(&own_stale, old);

        // Kept: names that only look like temps (no counter segment,
        // non-numeric pid) — the sweep matches the exact scheme.
        let no_counter = root.join(format!(".kestrel-tmp-{foreign_pid}-f.txt"));
        std::fs::write(&no_counter, b"not a temp").unwrap();
        backdate(&no_counter, old);
        let bad_pid = root.join(".kestrel-tmp-abc-0-f.txt");
        std::fs::write(&bad_pid, b"not a temp").unwrap();
        backdate(&bad_pid, old);

        // Kept: an ordinary file in the same directory, however old.
        let keep = root.join("keep.txt");
        std::fs::write(&keep, b"keep me").unwrap();
        backdate(&keep, old);

        // Kept: a stale foreign temp in a *different* directory —
        // the sweep is the destination's parent only, never a walk.
        block_on(fs.create_dir_all(Path::new("sub"))).unwrap();
        let elsewhere = root.join(format!("sub/.kestrel-tmp-{foreign_pid}-0-g.txt"));
        std::fs::write(&elsewhere, b"other dir").unwrap();
        backdate(&elsewhere, old);

        // The save succeeds despite the sweep running first.
        block_on(fs.write_atomic(Path::new("f.txt"), b"saved")).unwrap();
        assert_eq!(block_on(fs.read(Path::new("f.txt"))).unwrap(), b"saved");

        assert!(!stale.exists(), "stale foreign temp must be swept");
        for kept in [&fresh, &own_stale, &no_counter, &bad_pid, &keep, &elsewhere] {
            assert!(kept.exists(), "{} must be kept", kept.display());
        }
        assert_eq!(std::fs::read(&own_stale).unwrap(), b"own stale");
        assert_eq!(std::fs::read(&keep).unwrap(), b"keep me");
    }

    #[test]
    fn localfs_large_file_roundtrip() {
        let temp = TempDir::new();
        let fs = LocalFs::new(temp.path()).unwrap();
        let data: Vec<u8> = (0..(1024 * 1024u32))
            .map(|i| (i * 31 % 251) as u8)
            .collect();
        block_on(fs.write_atomic(Path::new("big.bin"), &data)).unwrap();
        assert_eq!(block_on(fs.read(Path::new("big.bin"))).unwrap(), data);
        let md = block_on(fs.metadata(Path::new("big.bin"))).unwrap();
        assert_eq!(md.len, data.len() as u64);
    }

    #[test]
    fn fakefs_is_deterministic() {
        fn drive(fs: &FakeFs) -> Metadata {
            let p = Path::new;
            block_on(fs.create_dir_all(p("a/b"))).unwrap();
            block_on(fs.write_atomic(p("a/b/f.txt"), b"one")).unwrap();
            block_on(fs.write_atomic(p("a/b/f.txt"), b"two!")).unwrap();
            block_on(fs.rename(p("a/b/f.txt"), p("a/b/g.txt"))).unwrap();
            block_on(fs.metadata(p("a/b/g.txt"))).unwrap()
        }
        assert_eq!(drive(&FakeFs::new()), drive(&FakeFs::new()));
    }

    #[test]
    fn fakefs_watch_try_next_and_unregistration() {
        let fs = FakeFs::new();
        let p = Path::new;
        block_on(fs.create_dir_all(p("sub"))).unwrap();
        let mut stream = block_on(fs.watch(p("sub"))).unwrap();
        assert_eq!(stream.try_next(), None);

        block_on(fs.write_atomic(p("unrelated.txt"), b"x")).unwrap();
        assert_eq!(stream.try_next(), None);

        block_on(fs.write_atomic(p("sub/f.txt"), b"x")).unwrap();
        let event = stream.try_next().expect("created event queued");
        assert_eq!(event.kind, WatchEventKind::Created);
        assert_eq!(file_name_of(&event.path), "f.txt");

        assert_eq!(fs.lock().watchers.len(), 1);
        drop(stream);
        assert_eq!(fs.lock().watchers.len(), 0);
    }

    #[test]
    fn diff_snapshots_relative_keys_and_created_only_for_absent() {
        fn snap(is_dir: bool, len: u64) -> Snap {
            Snap {
                is_dir,
                len,
                modified: None,
                permissions: 0o644,
            }
        }
        fn pb(s: &str) -> PathBuf {
            PathBuf::from(s)
        }
        let root = Path::new("/root");
        let before = BTreeMap::from([(pb("sub"), snap(true, 0)), (pb("a.txt"), snap(false, 1))]);
        let mut after = before.clone();
        // New path: Created (never Modified), reported under the root.
        after.insert(pb("sub/new.txt"), snap(false, 3));
        // Changed existing file: Modified.
        after.insert(pb("a.txt"), snap(false, 2));
        assert_eq!(
            diff_snapshots(&before, &after, root),
            [
                WatchEvent {
                    kind: WatchEventKind::Modified,
                    path: pb("/root/a.txt"),
                },
                WatchEvent {
                    kind: WatchEventKind::Created,
                    path: pb("/root/sub/new.txt"),
                },
            ]
        );

        // A watched file root lives under the empty relative key and its
        // changes report against the root path itself.
        let before = BTreeMap::from([(pb(""), snap(false, 1))]);
        let after = BTreeMap::from([(pb(""), snap(false, 2))]);
        assert_eq!(
            diff_snapshots(&before, &after, root),
            [WatchEvent {
                kind: WatchEventKind::Modified,
                path: pb("/root"),
            }]
        );
    }

    #[test]
    fn detect_line_ending_kinds() {
        assert_eq!(detect_line_ending(b""), LineEnding::None);
        assert_eq!(detect_line_ending(b"no newlines"), LineEnding::None);
        assert_eq!(detect_line_ending(b"a\nb\n"), LineEnding::Lf);
        assert_eq!(detect_line_ending(b"a\r\nb\r\n"), LineEnding::Crlf);
        assert_eq!(detect_line_ending(b"a\rb\r"), LineEnding::Cr);
        assert_eq!(detect_line_ending(b"a\nb\r\n"), LineEnding::Mixed);
        assert_eq!(detect_line_ending(b"a\rb\n"), LineEnding::Mixed);
        // Trailing lone CR at end of buffer is CR, not half of CRLF.
        assert_eq!(detect_line_ending(b"a\r"), LineEnding::Cr);
        assert_eq!(detect_line_ending(b"\r\n"), LineEnding::Crlf);
    }

    #[test]
    fn convert_line_endings_cases() {
        assert_eq!(
            convert_line_endings(b"a\r\nb\nc\rd", LineEnding::Lf),
            b"a\nb\nc\nd"
        );
        assert_eq!(
            convert_line_endings(b"a\r\nb\nc\rd", LineEnding::Crlf),
            b"a\r\nb\r\nc\r\nd"
        );
        assert_eq!(convert_line_endings(b"a\nb", LineEnding::Cr), b"a\rb");
        // Mixed/None targets are the identity.
        assert_eq!(
            convert_line_endings(b"a\r\nb", LineEnding::Mixed),
            b"a\r\nb"
        );
        assert_eq!(convert_line_endings(b"a\r\nb", LineEnding::None), b"a\r\nb");
        assert_eq!(convert_line_endings(b"", LineEnding::Lf), b"");
    }

    #[test]
    fn crlf_detection_roundtrips_through_convert() {
        let data = b"one\r\ntwo\r\nthree\r\n";
        assert_eq!(detect_line_ending(data), LineEnding::Crlf);
        let lf = convert_line_endings(data, LineEnding::Lf);
        assert_eq!(detect_line_ending(&lf), LineEnding::Lf);
        assert_eq!(convert_line_endings(&lf, LineEnding::Crlf), data);
    }

    #[test]
    fn fs_error_maps_io_kinds_and_displays_path() {
        let error = FsError::from(std::io::Error::from(std::io::ErrorKind::NotFound));
        assert_eq!(error.kind(), FsErrorKind::NotFound);
        assert_eq!(error.path(), None);

        let error = FsError::new(FsErrorKind::OutsideRoot, "a/../..", "escapes");
        assert_eq!(error.kind(), FsErrorKind::OutsideRoot);
        assert_eq!(error.path(), Some(Path::new("a/../..")));
        assert!(error.to_string().contains("escapes"));
    }

    #[test]
    fn block_on_drives_pending_then_ready_futures() {
        assert_eq!(block_on(async { 42 }), 42);

        // A future that is pending until another thread wakes it.
        let woken = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&woken);
        let output = block_on(std::future::poll_fn(move |cx| {
            if flag.load(Ordering::SeqCst) {
                Poll::Ready("done")
            } else {
                let waker = cx.waker().clone();
                let flag = Arc::clone(&flag);
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(1));
                    flag.store(true, Ordering::SeqCst);
                    waker.wake();
                });
                Poll::Pending
            }
        }));
        assert_eq!(output, "done");
    }

    #[test]
    fn trait_is_dyn_safe() {
        let boxed: Box<dyn Fs> = Box::new(FakeFs::new());
        assert!(!block_on(boxed.exists(Path::new("anything"))));
    }
}

#[cfg(test)]
mod property_tests {
    use super::*;
    use tear_pbt::prelude::*;

    fn strip_line_endings(data: &[u8]) -> Vec<u8> {
        data.iter()
            .filter(|&&b| b != b'\r' && b != b'\n')
            .copied()
            .collect()
    }

    /// Converting line endings never alters the non-newline bytes, is
    /// idempotent, and lands on the target convention whenever the
    /// input had any line ending at all.
    #[test]
    fn convert_line_endings_invariants() {
        property(
            gens::tuple((
                gens::bytes_len(0..256),
                gens::constant_from(vec![LineEnding::Lf, LineEnding::Crlf, LineEnding::Cr]),
            )),
            |_cx, (data, target): (Vec<u8>, LineEnding)| {
                let once = convert_line_endings(&data, target);
                let twice = convert_line_endings(&once, target);
                prop_assert_eq!(once.clone(), twice);
                prop_assert_eq!(strip_line_endings(&data), strip_line_endings(&once));
                if detect_line_ending(&data) != LineEnding::None {
                    prop_assert_eq!(detect_line_ending(&once), target);
                }
            },
        )
        .runs(256)
        .failure_dir("none")
        .check();
    }

    /// Detection and conversion are total functions: arbitrary bytes
    /// (including invalid UTF-8 and truncated CRLF pairs) never panic.
    #[test]
    fn detect_and_convert_are_total() {
        property(gens::bytes_len(0..256), |_cx, data: Vec<u8>| {
            let detected = detect_line_ending(&data);
            prop_assert_eq!(detected, detect_line_ending(&data));
            for target in [LineEnding::Lf, LineEnding::Crlf, LineEnding::Cr] {
                let converted = convert_line_endings(&data, target);
                prop_assert_eq!(strip_line_endings(&data), strip_line_endings(&converted));
            }
            prop_assert_eq!(convert_line_endings(&data, LineEnding::Mixed), data.clone());
        })
        .runs(256)
        .failure_dir("none")
        .check();
    }

    /// Model-based property: a random sequence of writes and removes
    /// against FakeFs always agrees with a BTreeMap model of the flat
    /// files in the root.
    #[test]
    fn fakefs_matches_flat_file_model() {
        property(
            gens::vec(
                gens::tuple((gens::u8_range(0..=2), gens::bytes_len(0..32), gens::bool())),
                0..24,
            ),
            |_cx, ops: Vec<(u8, Vec<u8>, bool)>| {
                let fs = FakeFs::new();
                let mut model: BTreeMap<String, Vec<u8>> = BTreeMap::new();
                for (idx, bytes, remove) in ops {
                    let name = format!("f{idx}.txt");
                    let path = PathBuf::from(&name);
                    if remove {
                        let was_present = model.remove(&name).is_some();
                        let result = block_on(fs.remove(&path));
                        if was_present {
                            prop_assert!(result.is_ok(), "remove of present file failed");
                        } else {
                            prop_assert_eq!(
                                result.err().map(|e| e.kind()),
                                Some(FsErrorKind::NotFound)
                            );
                        }
                    } else {
                        prop_assert!(block_on(fs.write_atomic(&path, &bytes)).is_ok());
                        model.insert(name.clone(), bytes);
                    }
                    match model.get(&name) {
                        Some(expected) => {
                            prop_assert_eq!(block_on(fs.read(&path)).ok(), Some(expected.clone()));
                        }
                        None => {
                            prop_assert_eq!(
                                block_on(fs.read(&path)).err().map(|e| e.kind()),
                                Some(FsErrorKind::NotFound)
                            );
                        }
                    }
                }
                let listed: Vec<String> = block_on(fs.read_dir(Path::new(".")))
                    .expect("root listing")
                    .iter()
                    .map(|e| e.name.to_string_lossy().into_owned())
                    .collect();
                let expected: Vec<String> = model.keys().cloned().collect();
                prop_assert_eq!(listed, expected);
            },
        )
        .runs(256)
        .failure_dir("none")
        .check();
    }
}
