//! Fuzzes the client-side parsers of remote-host output.
//!
//! `uname -sm`, `kestrel-remote --version` and `$HOME` output come from
//! the remote host and must never panic the client, however malformed.
//! Shell quoting of remote paths is also exercised here (its output is
//! embedded in remote shell commands).
//!
//! Run: `cargo fuzz run host_info`

#![no_main]

use kestrel_remote::client::{
    parse_daemon_version, remote_parent_dir, shell_quote, HostInfo,
};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let text = String::from_utf8_lossy(data);

    let _ = HostInfo::parse_uname_sm(&text);
    let _ = parse_daemon_version(&text);

    let quoted = shell_quote(&text);
    debug_assert!(quoted.starts_with('\'') && quoted.ends_with('\''));
    let _ = remote_parent_dir(&text);

    // needs_upgrade over arbitrary version strings.
    let _ = kestrel_remote::client::needs_upgrade(Some(&text), &text);
});
