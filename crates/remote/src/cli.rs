//! Command-line parsing for the `kestrel-remote` daemon binary.
//!
//! Hand-rolled on purpose (the daemon has no CLI-framework dependency):
//! the surface is three modes — `--version`, `--help`, and `--stdio`
//! with zero or more `--root <dir>` restrictions. Parsing is total:
//! unknown flags, missing values, and contradictory combinations are
//! [`CliError`]s the binary reports on stderr with exit code 2 before
//! serving anything.

use std::fmt;
use std::path::PathBuf;

/// One-line usage shown on stderr for bad invocations.
pub const USAGE: &str =
    "usage: kestrel-remote --version | --stdio [--root <dir>]... [--require-token] | --help";

/// Full `--help` text (stdout, exit 0).
pub const HELP: &str = "\
kestrel-remote — Kestrel remote daemon (builds, runs, terminals on this host)

USAGE:
    kestrel-remote --version
    kestrel-remote --stdio [--root <dir>]... [--require-token]
    kestrel-remote --help

OPTIONS:
    --version        Print `kestrel-remote <version>` and exit. The iPad
                     client compares this against the version shipped in
                     the app (the XCFramework engine build) before
                     uploading or reusing the binary on this host.
    --stdio          Serve framed protocol-v1 requests on stdin/stdout
                     until EOF. This is the mode the SSH client launches;
                     stdout carries the wire protocol, diagnostics go to
                     stderr.
    --root <dir>     Restrict the daemon to a project root (repeatable).
                     Exec/PtyOpen cwd and Fs/Search paths must resolve
                     inside a root or the request is refused with Error
                     code `forbidden` and nothing runs. Relative paths
                     resolve against the first root; a missing cwd means
                     the first root. Roots must exist and be directories
                     at startup (a leading ~/ expands to $HOME); symlinks
                     are resolved before the check. With no --root,
                     process cwds are unrestricted (the daemon runs as
                     the SSH user) and Fs/Search are confined to the
                     working directory; a warning says so at startup.
    --root=<dir>     Same as --root <dir>.
    --require-token  Require the shared-secret daemon token in the
                     client's Hello handshake before any capability
                     is granted; a missing or wrong token is refused
                     with `forbidden` and the session closes. The
                     token is read from the KESTREL_REMOTE_TOKEN
                     environment variable (never from argv, which is
                     world-visible in `ps`). Startup fails with exit
                     code 2 when the variable is missing, empty, or
                     shorter than 16 characters, and warns when it is
                     shorter than 32. The token is a bearer secret,
                     not encryption: over a plaintext carrier it
                     stops unauthenticated access but can be read
                     and replayed by anyone on the path.
    -h, --help       Print this help and exit 0.

EXIT CODES:
    0   --version/--help printed, or --stdio reached EOF cleanly.
    2   Usage or configuration error (bad flags, missing/invalid roots);
        the reason is printed on stderr.
";

/// What the daemon binary should do, as decided by [`parse_args`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliMode {
    /// Print `kestrel-remote <VERSION>` and exit.
    Version,
    /// Print [`HELP`] and exit.
    Help,
    /// Serve `--stdio`, restricted to `roots` (empty = unrestricted
    /// legacy mode; see the [`HELP`] text).
    Serve {
        /// `--root` directories in command-line order.
        roots: Vec<PathBuf>,
        /// Require the `KESTREL_REMOTE_TOKEN` shared secret in the
        /// `Hello` handshake before granting any capability.
        require_token: bool,
    },
}

/// A bad command line. `Display` is the stderr diagnostic (the binary
/// appends [`USAGE`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliError {
    message: String,
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CliError {}

fn err(message: impl Into<String>) -> CliError {
    CliError {
        message: message.into(),
    }
}

/// Parses daemon arguments (excluding argv[0]) into a [`CliMode`].
///
/// `--help`/`-h` wins when reached; `--version`/`-V` must stand alone;
/// `--root` requires `--stdio`; anything unrecognized is an error.
pub fn parse_args(args: &[String]) -> Result<CliMode, CliError> {
    let mut version = false;
    let mut stdio = false;
    let mut require_token = false;
    let mut roots: Vec<PathBuf> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        match arg.as_str() {
            "--help" | "-h" => return Ok(CliMode::Help),
            "--version" | "-V" => version = true,
            "--stdio" => stdio = true,
            "--require-token" => require_token = true,
            "--root" => {
                let value = args.get(i + 1).filter(|v| !v.starts_with("--"));
                match value {
                    Some(value) => {
                        roots.push(PathBuf::from(value));
                        i += 1;
                    }
                    None => {
                        return Err(err("missing value for --root (expected a directory)"));
                    }
                }
            }
            _ => {
                if let Some(value) = arg.strip_prefix("--root=") {
                    if value.is_empty() {
                        return Err(err("missing value for --root= (expected a directory)"));
                    }
                    roots.push(PathBuf::from(value));
                } else if arg.starts_with('-') {
                    return Err(err(format!("unknown flag {arg:?}")));
                } else {
                    return Err(err(format!("unexpected argument {arg:?}")));
                }
            }
        }
        i += 1;
    }

    if version && (stdio || !roots.is_empty() || require_token) {
        return Err(err(
            "--version cannot be combined with --stdio/--root/--require-token",
        ));
    }
    if version {
        return Ok(CliMode::Version);
    }
    if !stdio {
        if !roots.is_empty() {
            return Err(err("--root requires --stdio"));
        }
        if require_token {
            return Err(err("--require-token requires --stdio"));
        }
        return Err(err("no mode given (expected --version or --stdio)"));
    }
    Ok(CliMode::Serve {
        roots,
        require_token,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parses_version_and_help() {
        assert_eq!(parse_args(&args(&["--version"])), Ok(CliMode::Version));
        assert_eq!(parse_args(&args(&["-V"])), Ok(CliMode::Version));
        assert_eq!(parse_args(&args(&["--help"])), Ok(CliMode::Help));
        assert_eq!(parse_args(&args(&["-h"])), Ok(CliMode::Help));
    }

    #[test]
    fn parses_stdio_with_repeated_roots() {
        assert_eq!(
            parse_args(&args(&["--stdio"])),
            Ok(CliMode::Serve {
                roots: vec![],
                require_token: false,
            })
        );
        assert_eq!(
            parse_args(&args(&[
                "--stdio",
                "--root",
                "/a",
                "--root=/b c",
                "--root",
                "rel"
            ])),
            Ok(CliMode::Serve {
                roots: vec![
                    PathBuf::from("/a"),
                    PathBuf::from("/b c"),
                    PathBuf::from("rel"),
                ],
                require_token: false,
            })
        );
        // Flag order does not matter.
        assert_eq!(
            parse_args(&args(&["--root", "/a", "--stdio"])),
            Ok(CliMode::Serve {
                roots: vec![PathBuf::from("/a")],
                require_token: false,
            })
        );
    }

    #[test]
    fn parses_require_token_with_stdio() {
        let serve = |require_token: bool, roots: Vec<PathBuf>| CliMode::Serve {
            roots,
            require_token,
        };
        assert_eq!(
            parse_args(&args(&["--stdio", "--require-token"])),
            Ok(serve(true, vec![]))
        );
        assert_eq!(
            parse_args(&args(&["--require-token", "--stdio", "--root", "/a"])),
            Ok(serve(true, vec![PathBuf::from("/a")]))
        );
        assert_eq!(parse_args(&args(&["--stdio"])), Ok(serve(false, vec![])));
    }

    #[test]
    fn rejects_bad_invocations() {
        for (input, needle) in [
            (&["--bogus"][..], "unknown flag"),
            (&["-x"][..], "unknown flag"),
            (&["serve"][..], "unexpected argument"),
            (&["--root"][..], "missing value for --root"),
            (&["--stdio", "--root"][..], "missing value for --root"),
            (
                &["--stdio", "--root", "--stdio"][..],
                "missing value for --root",
            ),
            (&["--stdio", "--root="][..], "missing value for --root="),
            (&["--version", "--stdio"][..], "cannot be combined"),
            (&["--version", "--root", "/a"][..], "cannot be combined"),
            (&["--version", "--require-token"][..], "cannot be combined"),
            (&["--root", "/a"][..], "--root requires --stdio"),
            (&["--require-token"][..], "--require-token requires --stdio"),
            (&[][..], "no mode given"),
        ] {
            match parse_args(&args(input)) {
                Err(e) => assert!(
                    e.to_string().contains(needle),
                    "{input:?}: expected {needle:?} in {e}"
                ),
                Ok(mode) => panic!("{input:?}: expected Err, got {mode:?}"),
            }
        }
    }

    #[test]
    fn help_documents_roots_and_version_pairing() {
        assert!(HELP.contains("--root <dir>"));
        assert!(HELP.contains("--version"));
        assert!(HELP.contains("forbidden"));
        assert!(HELP.contains(EXIT_CODE_2));
    }

    #[test]
    fn help_documents_require_token() {
        assert!(HELP.contains("--require-token"));
        assert!(HELP.contains("KESTREL_REMOTE_TOKEN"));
        assert!(USAGE.contains("--require-token"));
    }

    const EXIT_CODE_2: &str = "2   Usage";
}
