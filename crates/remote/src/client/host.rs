//! Remote host detection and daemon-binary selection.
//!
//! Everything in this module is a pure function over strings coming back
//! from the host (`uname -sm`, `kestrel-remote --version`, `$HOME`), which
//! makes the parsing fuzzable: those bytes are untrusted input from the
//! client's point of view.

use super::error::{Error, Result};

/// Operating system of the remote host (only daemon-supported hosts).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HostOs {
    /// Linux (`uname -s` → `Linux`).
    Linux,
    /// macOS (`uname -s` → `Darwin`).
    Macos,
}

impl HostOs {
    /// Lowercase name used in target triples and error messages.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            HostOs::Linux => "linux",
            HostOs::Macos => "macos",
        }
    }
}

/// CPU architecture of the remote host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HostArch {
    /// `x86_64` / `amd64`.
    X86_64,
    /// `aarch64` / `arm64` (Apple Silicon, ARM Linux, …).
    Aarch64,
}

impl HostArch {
    /// Lowercase name used in target triples and error messages.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            HostArch::X86_64 => "x86_64",
            HostArch::Aarch64 => "aarch64",
        }
    }
}

/// A detected remote host: OS + architecture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HostInfo {
    /// Host operating system.
    pub os: HostOs,
    /// Host CPU architecture.
    pub arch: HostArch,
}

impl HostInfo {
    /// Parses the output of `uname -sm`, e.g. `"Linux x86_64\n"` or
    /// `"Darwin arm64\n"`.
    ///
    /// # Errors
    ///
    /// [`Error::UnsupportedHost`] for any other OS/arch token, including
    /// empty or single-token output.
    pub fn parse_uname_sm(output: &str) -> Result<Self> {
        let mut tokens = output.split_whitespace();
        let (Some(os_raw), Some(arch_raw)) = (tokens.next(), tokens.next()) else {
            return Err(Error::UnsupportedHost(format!(
                "cannot parse uname output {output:?}"
            )));
        };
        let os = match os_raw {
            "Linux" => HostOs::Linux,
            "Darwin" => HostOs::Macos,
            other => {
                return Err(Error::UnsupportedHost(format!(
                    "OS {other:?} (uname: {output:?})"
                )))
            }
        };
        let arch = match arch_raw {
            "x86_64" | "amd64" => HostArch::X86_64,
            "aarch64" | "arm64" => HostArch::Aarch64,
            other => {
                return Err(Error::UnsupportedHost(format!(
                    "architecture {other:?} (uname: {output:?})"
                )))
            }
        };
        Ok(HostInfo { os, arch })
    }

    /// Rust target triple for this host, e.g. `"aarch64-apple-darwin"`.
    #[must_use]
    pub fn target_triple(&self) -> String {
        match (self.os, self.arch) {
            (HostOs::Linux, HostArch::X86_64) => "x86_64-unknown-linux-gnu".to_string(),
            (HostOs::Linux, HostArch::Aarch64) => "aarch64-unknown-linux-gnu".to_string(),
            (HostOs::Macos, HostArch::X86_64) => "x86_64-apple-darwin".to_string(),
            (HostOs::Macos, HostArch::Aarch64) => "aarch64-apple-darwin".to_string(),
        }
    }
}

/// Parses `kestrel-remote --version` output (`"kestrel-remote 0.1.0\n"`).
///
/// Returns the version token, or `None` if the output does not have the
/// expected shape.
#[must_use]
pub fn parse_daemon_version(output: &str) -> Option<String> {
    let first_line = output.lines().next()?;
    let version = first_line.strip_prefix("kestrel-remote ")?.trim();
    if version.is_empty() || version.contains(char::is_whitespace) {
        return None;
    }
    Some(version.to_string())
}

/// Whether the daemon binary on the host must be (re)uploaded: it is
/// missing (`installed == None`) or its version differs from `desired`.
#[must_use]
pub fn needs_upgrade(installed: Option<&str>, desired: &str) -> bool {
    installed != Some(desired)
}

/// A `kestrel-remote` binary available for upload to a matching host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DaemonBinary<'a> {
    /// OS this binary was built for.
    pub os: HostOs,
    /// Architecture this binary was built for.
    pub arch: HostArch,
    /// Version string the binary reports for `--version`.
    pub version: &'a str,
    /// Raw executable bytes.
    pub bytes: &'a [u8],
}

/// Picks the candidate binary matching `host` exactly (OS and arch).
///
/// # Errors
///
/// [`Error::NoMatchingDaemon`] if no candidate matches.
pub fn select_daemon_binary<'a>(
    host: &HostInfo,
    candidates: &'a [DaemonBinary<'a>],
) -> Result<&'a DaemonBinary<'a>> {
    candidates
        .iter()
        .find(|b| b.os == host.os && b.arch == host.arch)
        .ok_or_else(|| Error::NoMatchingDaemon {
            os: host.os.as_str().to_string(),
            arch: host.arch.as_str().to_string(),
        })
}

/// Single-quotes `s` for a POSIX shell.
///
/// The result is always safe to embed in a remote command string:
/// embedded single quotes are emitted as `'\''`.
#[must_use]
pub fn shell_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".to_string();
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// Parent directory of a `/`-separated remote path (`"/a/b/c"` → `"/a/b"`,
/// `"c"` → `"."`, `"/c"` → `"/"`).
#[must_use]
pub fn remote_parent_dir(path: &str) -> &str {
    match path.rfind('/') {
        Some(0) => "/",
        Some(i) => path.get(..i).unwrap_or("."),
        None => ".",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_linux_x86_64() {
        let h = HostInfo::parse_uname_sm("Linux x86_64\n").unwrap();
        assert_eq!(
            h,
            HostInfo {
                os: HostOs::Linux,
                arch: HostArch::X86_64
            }
        );
        assert_eq!(h.target_triple(), "x86_64-unknown-linux-gnu");
    }

    #[test]
    fn parses_darwin_arm64() {
        let h = HostInfo::parse_uname_sm("Darwin arm64").unwrap();
        assert_eq!(h.os, HostOs::Macos);
        assert_eq!(h.arch, HostArch::Aarch64);
        assert_eq!(h.target_triple(), "aarch64-apple-darwin");
    }

    #[test]
    fn parses_arch_aliases() {
        assert_eq!(
            HostInfo::parse_uname_sm("Linux amd64").unwrap().arch,
            HostArch::X86_64
        );
        assert_eq!(
            HostInfo::parse_uname_sm("Linux aarch64\n").unwrap().arch,
            HostArch::Aarch64
        );
        assert_eq!(
            HostInfo::parse_uname_sm("Darwin x86_64")
                .unwrap()
                .target_triple(),
            "x86_64-apple-darwin"
        );
        assert_eq!(
            HostInfo::parse_uname_sm("Linux aarch64")
                .unwrap()
                .target_triple(),
            "aarch64-unknown-linux-gnu"
        );
    }

    #[test]
    fn rejects_unsupported_and_garbage() {
        for bad in [
            "",
            "Linux",
            "FreeBSD amd64",
            "Linux riscv64",
            "Plan9 arm64",
            "\n\n",
            "   ",
        ] {
            assert!(
                HostInfo::parse_uname_sm(bad).is_err(),
                "expected Err for {bad:?}"
            );
        }
    }

    #[test]
    fn daemon_version_parsing() {
        assert_eq!(
            parse_daemon_version("kestrel-remote 0.1.0\n"),
            Some("0.1.0".to_string())
        );
        assert_eq!(
            parse_daemon_version("kestrel-remote 1.2.3"),
            Some("1.2.3".to_string())
        );
        assert_eq!(parse_daemon_version(""), None);
        assert_eq!(parse_daemon_version("kestrel-remote"), None);
        assert_eq!(parse_daemon_version("kestrel-remote \n"), None);
        assert_eq!(parse_daemon_version("other-tool 0.1.0\n"), None);
        assert_eq!(parse_daemon_version("kestrel-remote 0.1.0 extra\n"), None);
        // Only the first line matters.
        assert_eq!(
            parse_daemon_version("kestrel-remote 0.2.0\nsecond line\n"),
            Some("0.2.0".to_string())
        );
    }

    #[test]
    fn upgrade_matrix() {
        assert!(needs_upgrade(None, "0.2.0"));
        assert!(needs_upgrade(Some("0.1.0"), "0.2.0"));
        assert!(!needs_upgrade(Some("0.2.0"), "0.2.0"));
        assert!(needs_upgrade(Some("0.2.0"), "0.1.0"));
    }

    #[test]
    fn selects_exact_match_only() {
        let host = HostInfo {
            os: HostOs::Macos,
            arch: HostArch::Aarch64,
        };
        let candidates = [
            DaemonBinary {
                os: HostOs::Linux,
                arch: HostArch::Aarch64,
                version: "0.2.0",
                bytes: b"linux",
            },
            DaemonBinary {
                os: HostOs::Macos,
                arch: HostArch::Aarch64,
                version: "0.2.0",
                bytes: b"mac",
            },
        ];
        let picked = select_daemon_binary(&host, &candidates).unwrap();
        assert_eq!(picked.bytes, b"mac");
        let missing = HostInfo {
            os: HostOs::Linux,
            arch: HostArch::X86_64,
        };
        match select_daemon_binary(&missing, &candidates) {
            Err(Error::NoMatchingDaemon { os, arch }) => {
                assert_eq!(os, "linux");
                assert_eq!(arch, "x86_64");
            }
            other => panic!("expected NoMatchingDaemon, got {other:?}"),
        }
    }

    #[test]
    fn shell_quoting() {
        assert_eq!(shell_quote("plain"), "'plain'");
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("/a b/c"), "'/a b/c'");
        assert_eq!(shell_quote("a'b"), "'a'\\''b'");
        assert_eq!(shell_quote("'"), "''\\'''");
        assert_eq!(shell_quote("$HOME/x"), "'$HOME/x'");
        assert_eq!(shell_quote("a;rm -rf /"), "'a;rm -rf /'");
    }

    #[test]
    fn parent_dir() {
        assert_eq!(remote_parent_dir("/a/b/c"), "/a/b");
        assert_eq!(remote_parent_dir("/c"), "/");
        assert_eq!(remote_parent_dir("c"), ".");
        assert_eq!(remote_parent_dir("/a/"), "/a");
        assert_eq!(remote_parent_dir(""), ".");
    }

    mod prop_tests {
        use super::*;
        use tear_pbt::prelude::*;

        fn any_string() -> Gen<String> {
            gens::string().max_len(128)
        }

        #[test]
        fn uname_parse_never_panics() {
            property(any_string(), |_cx, s: String| {
                let _ = HostInfo::parse_uname_sm(&s);
            })
            .runs(256)
            .failure_dir("none")
            .check();
        }

        #[test]
        fn version_parse_never_panics() {
            property(any_string(), |_cx, s: String| {
                let _ = parse_daemon_version(&s);
            })
            .runs(256)
            .failure_dir("none")
            .check();
        }

        #[test]
        fn shell_quote_roundtrips_through_unquote() {
            property(any_string(), |_cx, s: String| {
                // Stripping the POSIX quoting we emit must yield s.
                let q = shell_quote(&s);
                prop_assert!(q.starts_with('\'') && q.ends_with('\''));
                let inner = &q[1..q.len() - 1];
                let unquoted = inner.replace("'\\''", "'");
                prop_assert_eq!(unquoted.as_str(), s.as_str());
            })
            .runs(256)
            .failure_dir("none")
            .check();
        }

        #[test]
        fn parent_dir_never_panics() {
            property(any_string(), |_cx, s: String| {
                let _ = remote_parent_dir(&s);
            })
            .runs(256)
            .failure_dir("none")
            .check();
        }
    }
}
