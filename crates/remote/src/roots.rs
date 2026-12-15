//! Daemon project roots: the `--root` containment check for the
//! `kestrel-remote` daemon (issue #102).
//!
//! A [`RootSet`] is the daemon's configured set of project directories.
//! Every path a client asks the daemon to touch — an `Exec`/`PtyOpen`
//! working directory, an `Fs*` path, a `Search` root — is resolved by
//! [`RootSet::resolve`] and refused with [`ErrorCode::Forbidden`] when it
//! lands outside every root (ARCHITECTURE.md: "restricts `Fs` to
//! configured roots").
//!
//! # Resolution rules
//!
//! - **Relative paths resolve against the first root.** `cwd: "sub/dir"`
//!   means `<first-root>/sub/dir`; a missing cwd (`None`) means the first
//!   root itself (protocol v1 already documented `None` as "the daemon's
//!   project root").
//! - **Absolute paths must be inside some root** — the first or any later
//!   `--root`.
//! - **`..` and `.` are normalized lexically first**, so
//!   `<root>/../etc` resolves to `/etc` and is refused.
//! - **Symlinks are resolved before the check**: the deepest existing
//!   ancestor is canonicalized and the (normalized) remainder appended,
//!   so a symlink inside a root that points outside is refused, while a
//!   symlink to another root passes. This also makes the check
//!   transparent on macOS, where canonical roots and candidates both
//!   lose their `/tmp` → `/private/tmp` alias.
//! - **Nonexistent tails are allowed** (an `FsWrite` creating a new file
//!   in a not-yet-created subdirectory): only the existing ancestor is
//!   canonicalized; the remainder is appended lexically.
//! - A leading `~` (alone or as `~/...`) expands to `$HOME`. `~user`
//!   forms are left untouched.
//!
//! # What this is not
//!
//! Root containment is a *routing* boundary, not a sandbox: `Exec`
//! program and arguments are arbitrary and run as the SSH user, so a
//! client that can `Exec` can `cd` anywhere itself. The check stops a
//! misrouted or confused client from running a build in (or an `Fs`
//! operation against) a directory that is not one of the configured
//! projects, and it is the containment `#49`'s `Fs` handlers will rely
//! on. A symlink swapped in between the check and the use (TOCTOU) is
//! out of scope for v1: the daemon already runs with the SSH user's
//! full privileges.
//!
//! # Example
//!
//! ```rust
//! use kestrel_remote::roots::RootSet;
//! use std::path::Path;
//!
//! let set = RootSet::new([std::env::temp_dir()]).unwrap();
//! let inside = set.resolve("sub/dir").unwrap();
//! assert!(inside.starts_with(set.first_root()));
//! assert!(set.resolve("/definitely/outside").is_err());
//! ```

use std::fmt;
use std::io;
use std::path::{Component, Path, PathBuf};

/// The daemon's configured project roots: canonicalized absolute
/// directories, deduplicated, in `--root` order. The first root is the
/// base for relative paths and for a missing cwd.
///
/// See the [module docs](self) for the resolution rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootSet {
    roots: Vec<PathBuf>,
}

/// Why a [`RootSet`] could not be built from the configured `--root`
/// values. Reported on stderr at daemon startup (exit code 2) so a
/// typo'd root fails loudly instead of serving an empty tree.
#[derive(Debug)]
pub enum RootError {
    /// No `--root` was given; a `RootSet` is meaningless without at
    /// least one root. (The daemon's unrestricted legacy mode is
    /// represented by the *absence* of a `RootSet`, not an empty one.)
    Empty,
    /// A root does not exist on this host.
    Missing(PathBuf),
    /// A root exists but is not a directory.
    NotADirectory(PathBuf),
    /// Canonicalizing a root, or locating the working directory,
    /// failed for another reason.
    Io {
        /// The root (or `.` for the working directory) that failed.
        path: PathBuf,
        /// The underlying I/O error.
        source: io::Error,
    },
}

impl fmt::Display for RootError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RootError::Empty => write!(f, "no --root configured"),
            RootError::Missing(path) => {
                write!(f, "--root {}: no such directory", path.display())
            }
            RootError::NotADirectory(path) => {
                write!(f, "--root {}: not a directory", path.display())
            }
            RootError::Io { path, source } => {
                write!(f, "--root {}: {source}", path.display())
            }
        }
    }
}

impl std::error::Error for RootError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            RootError::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// A client path that resolved outside every daemon root. Carried into
/// the wire [`ErrorCode::Forbidden`](kestrel_remote_proto::ErrorCode::Forbidden)
/// error response by the daemon; the `Display` text is the response
/// message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForbiddenPath {
    /// The path exactly as the client sent it.
    pub requested: String,
    /// The symlink-resolved absolute path the check refused.
    pub resolved: PathBuf,
    /// The roots it fell outside (canonicalized).
    pub roots: Vec<PathBuf>,
}

impl fmt::Display for ForbiddenPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let roots: Vec<String> = self.roots.iter().map(|r| r.display().to_string()).collect();
        write!(
            f,
            "path {:?} (resolved: {}) is outside the daemon roots [{}]",
            self.requested,
            self.resolved.display(),
            roots.join(", ")
        )
    }
}

impl std::error::Error for ForbiddenPath {}

impl RootSet {
    /// Builds a root set from `--root` values: `~` is expanded, relative
    /// values resolve against the daemon's working directory, every root
    /// must exist and be a directory, and roots are canonicalized
    /// (symlinks resolved) and deduplicated in order.
    ///
    /// # Errors
    ///
    /// [`RootError::Empty`] for no roots, [`RootError::Missing`] /
    /// [`RootError::NotADirectory`] for a bad root, [`RootError::Io`] if a
    /// root cannot be canonicalized.
    pub fn new(roots: impl IntoIterator<Item = impl AsRef<Path>>) -> Result<Self, RootError> {
        let mut out: Vec<PathBuf> = Vec::new();
        for root in roots {
            let expanded = expand_tilde_home(root.as_ref());
            let absolute = if expanded.is_absolute() {
                expanded
            } else {
                let cwd = std::env::current_dir().map_err(|source| RootError::Io {
                    path: PathBuf::from("."),
                    source,
                })?;
                cwd.join(expanded)
            };
            let canonical = std::fs::canonicalize(&absolute).map_err(|source| {
                if source.kind() == io::ErrorKind::NotFound {
                    RootError::Missing(absolute.clone())
                } else {
                    RootError::Io {
                        path: absolute.clone(),
                        source,
                    }
                }
            })?;
            if !canonical.is_dir() {
                return Err(RootError::NotADirectory(canonical));
            }
            if !out.contains(&canonical) {
                out.push(canonical);
            }
        }
        if out.is_empty() {
            return Err(RootError::Empty);
        }
        Ok(Self { roots: out })
    }

    /// The canonicalized roots, in `--root` order.
    #[must_use]
    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    /// The first root: base for relative paths and a missing cwd.
    #[must_use]
    pub fn first_root(&self) -> &Path {
        // `new` rejects the empty set, so a root always exists.
        &self.roots[0]
    }

    /// Resolves a client path (see the [module docs](self)) and checks
    /// it against every root. On success returns the canonicalized /
    /// normalized absolute path to actually use — for a nonexistent
    /// tail, the canonicalized deepest existing ancestor plus the
    /// remainder.
    ///
    /// # Errors
    ///
    /// [`ForbiddenPath`] when the resolved path is inside no root.
    pub fn resolve(&self, path: &str) -> Result<PathBuf, ForbiddenPath> {
        let expanded = expand_tilde_home(Path::new(path));
        let joined = if expanded.is_absolute() {
            expanded
        } else {
            self.first_root().join(expanded)
        };
        let normalized = lexical_normalize(&joined);
        let resolved = resolve_existing_ancestor(&normalized);
        if self.roots.iter().any(|root| resolved.starts_with(root)) {
            Ok(resolved)
        } else {
            Err(ForbiddenPath {
                requested: path.to_string(),
                resolved,
                roots: self.roots.clone(),
            })
        }
    }

    /// Resolves an `Exec`/`PtyOpen`/`LspSpawn` cwd: `None` is the first
    /// root, `Some` goes through [`resolve`](RootSet::resolve).
    ///
    /// # Errors
    ///
    /// [`ForbiddenPath`] when `cwd` resolves outside every root.
    pub fn resolve_cwd(&self, cwd: Option<&str>) -> Result<PathBuf, ForbiddenPath> {
        match cwd {
            None => Ok(self.first_root().to_path_buf()),
            Some(path) => self.resolve(path),
        }
    }
}

/// Expands a leading `~` (alone or followed by `/...`) against `HOME`
/// ([`std::env::home_dir`] semantics via `$HOME`/`%USERPROFILE%`).
/// `~user` forms and paths without a leading `~` are returned unchanged.
fn expand_tilde_home(path: &Path) -> PathBuf {
    expand_tilde(path, home_dir().as_deref())
}

fn expand_tilde(path: &Path, home: Option<&Path>) -> PathBuf {
    let Some(home) = home else {
        return path.to_path_buf();
    };
    let mut components = path.components();
    match components.next() {
        Some(Component::Normal(first)) if first == "~" => {
            let mut out = home.to_path_buf();
            out.extend(components);
            out
        }
        _ => path.to_path_buf(),
    }
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from))
}

/// Lexical `.`/`..` normalization (no filesystem access): `.` drops,
/// `..` pops the previous normal component (clamped at the root), so
/// `a/b/../c` becomes `a/c` and `/../x` becomes `/x`.
fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::RootDir => out.push(Path::new("/")),
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(part) => out.push(part),
        }
    }
    out
}

/// Canonicalizes the deepest existing ancestor of `path` (symlinks
/// resolved) and appends the remaining — necessarily nonexistent —
/// tail. Falls back to `path` itself if no ancestor canonicalizes
/// (only possible when even `/` is unreadable).
fn resolve_existing_ancestor(path: &Path) -> PathBuf {
    let mut ancestor = path;
    loop {
        match std::fs::canonicalize(ancestor) {
            Ok(canonical) => match path.strip_prefix(ancestor) {
                Ok(rest) => return canonical.join(rest),
                // `ancestor` came from `path` itself, so this cannot
                // fail; keep the function total regardless.
                Err(_) => return path.to_path_buf(),
            },
            Err(_) => match ancestor.parent() {
                Some(parent) => ancestor = parent,
                None => return path.to_path_buf(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(label: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "kestrel-roots-test-{label}-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A base temp dir with `a/` and `b/` roots and an `outside/` sibling.
    fn fixture() -> (PathBuf, RootSet) {
        let base = unique_temp_dir("fixture");
        let a = base.join("a");
        let b = base.join("b");
        let outside = base.join("outside");
        for dir in [&a, &b, &outside] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let set = RootSet::new([a.clone(), b.clone()]).unwrap();
        (base, set)
    }

    #[test]
    fn relative_paths_resolve_against_first_root() {
        let (base, set) = fixture();
        let resolved = set.resolve("sub/dir").unwrap();
        let expected = set.first_root().join("sub/dir");
        assert_eq!(resolved, expected);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn absolute_path_inside_second_root_is_allowed() {
        let (base, set) = fixture();
        let second = set.roots()[1].clone();
        assert_eq!(set.resolve(second.to_str().unwrap()).unwrap(), second);
        let deep = second.join("x/y.rs");
        assert_eq!(set.resolve(deep.to_str().unwrap()).unwrap(), deep);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn the_root_itself_is_allowed() {
        let (base, set) = fixture();
        assert_eq!(
            set.resolve(set.first_root().to_str().unwrap()).unwrap(),
            set.first_root()
        );
        assert_eq!(set.resolve(".").unwrap(), set.first_root());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn outside_absolute_path_is_forbidden() {
        let (base, set) = fixture();
        let outside = base.join("outside");
        let err = set.resolve(outside.to_str().unwrap()).unwrap_err();
        assert_eq!(err.requested, outside.to_str().unwrap());
        assert!(err.to_string().contains("outside the daemon roots"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn dot_dot_escape_is_forbidden() {
        let (base, set) = fixture();
        assert!(set.resolve("../outside").is_err());
        assert!(set.resolve("sub/../../outside").is_err());
        // …while a `..` that stays inside is just normalization.
        let resolved = set.resolve("sub/../other").unwrap();
        assert_eq!(resolved, set.first_root().join("other"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn sibling_prefix_is_not_inside() {
        // Component-wise containment: root `…/a` must not admit `…/a2`.
        let (base, set) = fixture();
        let sibling = base.join("a2");
        std::fs::create_dir_all(&sibling).unwrap();
        assert!(set.resolve(sibling.to_str().unwrap()).is_err());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn nonexistent_tail_inside_root_is_allowed() {
        let (base, set) = fixture();
        let resolved = set.resolve("new/deep/file.rs").unwrap();
        assert_eq!(resolved, set.first_root().join("new/deep/file.rs"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn resolve_cwd_none_is_first_root() {
        let (base, set) = fixture();
        assert_eq!(set.resolve_cwd(None).unwrap(), set.first_root());
        assert_eq!(
            set.resolve_cwd(Some("sub")).unwrap(),
            set.first_root().join("sub")
        );
        assert!(set.resolve_cwd(Some("/etc")).is_err());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn tilde_expands_to_home() {
        let home = Path::new("/home/tester");
        assert_eq!(expand_tilde(Path::new("~"), Some(home)), home);
        assert_eq!(
            expand_tilde(Path::new("~/work/x"), Some(home)),
            home.join("work/x")
        );
        // `~user` and non-leading tildes are left alone.
        assert_eq!(
            expand_tilde(Path::new("~other/x"), Some(home)),
            Path::new("~other/x")
        );
        assert_eq!(expand_tilde(Path::new("a/~"), Some(home)), Path::new("a/~"));
        assert_eq!(expand_tilde(Path::new("~/x"), None), Path::new("~/x"));
    }

    #[test]
    fn new_rejects_missing_and_file_roots() {
        let (base, _set) = fixture();
        let missing = base.join("nope");
        match RootSet::new([missing.clone()]) {
            Err(RootError::Missing(path)) => assert!(path.ends_with("nope")),
            other => panic!("expected Missing, got {other:?}"),
        }
        let file = base.join("a/file.txt");
        std::fs::write(&file, "x").unwrap();
        match RootSet::new([file.clone()]) {
            Err(RootError::NotADirectory(path)) => assert!(path.ends_with("file.txt")),
            other => panic!("expected NotADirectory, got {other:?}"),
        }
        assert!(matches!(
            RootSet::new(std::iter::empty::<PathBuf>()),
            Err(RootError::Empty)
        ));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn new_canonicalizes_and_deduplicates() {
        let (base, set) = fixture();
        // Trailing slash and `/./` spellings of the same directory.
        let again = RootSet::new([
            set.first_root().join("."),
            PathBuf::from(format!("{}/", set.first_root().display())),
            set.roots()[1].clone(),
        ])
        .unwrap();
        assert_eq!(again.roots().len(), 2);
        assert_eq!(again.first_root(), set.first_root());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn symlink_escape_is_forbidden_but_internal_symlink_is_allowed() {
        let (base, set) = fixture();
        let outside = base.join("outside");
        std::fs::write(outside.join("secret.txt"), "s").unwrap();
        let a = set.first_root().to_path_buf();
        std::os::unix::fs::symlink(&outside, a.join("escape")).unwrap();
        assert!(set.resolve("escape").is_err());
        assert!(set.resolve("escape/secret.txt").is_err());

        // A symlink to the second root resolves inside the set.
        let b = set.roots()[1].clone();
        std::os::unix::fs::symlink(&b, a.join("to-b")).unwrap();
        assert_eq!(set.resolve("to-b").unwrap(), b);
        assert_eq!(set.resolve("to-b/deep.rs").unwrap(), b.join("deep.rs"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn lexical_normalize_clamps_at_root() {
        assert_eq!(
            lexical_normalize(Path::new("/a/b/../../c")),
            Path::new("/c")
        );
        assert_eq!(lexical_normalize(Path::new("/../x")), Path::new("/x"));
        assert_eq!(lexical_normalize(Path::new("/a/./b/")), Path::new("/a/b"));
    }
}
