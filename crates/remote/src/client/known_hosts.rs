//! Host-key verification against an OpenSSH `known_hosts` file.
//!
//! Verification semantics (matching OpenSSH):
//!
//! * recorded key matches the presented key → accept;
//! * recorded key for the same host+algorithm differs →
//!   [`Error::HostKeyChanged`], never auto-trusted;
//! * no recorded key for this host → ask the [`HostKeyCallback`]
//!   (trust-on-first-use prompt in the app); if it accepts and
//!   `learn_on_trust` is set, the key is appended to known_hosts.

use std::path::PathBuf;
use std::sync::Arc;

use russh::keys::{HashAlg, PublicKey};

use super::error::{Error, Result};

/// SHA-256 fingerprint of `key`: unpadded base64, no `SHA256:` prefix
/// (the format `ssh-keygen -lf` prints after the prefix).
#[must_use]
pub(crate) fn fingerprint_of(key: &PublicKey) -> String {
    let rendered = key.fingerprint(HashAlg::Sha256).to_string();
    rendered
        .strip_prefix("SHA256:")
        .unwrap_or(&rendered)
        .to_string()
}

/// Canonical form for known_hosts matching.
///
/// SSH negotiates RSA host-key algorithms by hash (`rsa-sha2-256` /
/// `rsa-sha2-512`) while known_hosts records `ssh-rsa`. Rebuilding the
/// public key from its key data yields the canonical `ssh-rsa` algorithm
/// so recorded entries match regardless of the negotiated hash.
fn canonical_key(key: &PublicKey) -> PublicKey {
    if key.algorithm().is_rsa() {
        PublicKey::new(key.key_data().clone(), "")
    } else {
        key.clone()
    }
}

/// Decides whether a server's host key is trusted.
///
/// Implementations must be `Send + Sync`: the verifier is shared with the
/// russh handler, which may run on the connection task.
pub trait HostKeyVerifier: Send + Sync {
    /// Returns `Ok(true)` if the key is accepted, `Ok(false)` if it is
    /// rejected, and `Err` for a changed key or a known_hosts failure.
    ///
    /// # Errors
    ///
    /// [`Error::HostKeyChanged`] when a *different* key is recorded for
    /// this host, [`Error::KnownHosts`] when the file cannot be read or
    /// parsed.
    fn verify(&self, host: &str, port: u16, key: &PublicKey) -> Result<bool>;
}

/// Called when a host key is not present in known_hosts.
///
/// In the iPad app this is where the "connect to this Mac?" confirmation
/// dialog lives. Returning `true` trusts the key (for
/// [`KnownHostsVerifier`] with `learn_on_trust`, the key is then recorded).
pub trait HostKeyCallback: Send + Sync {
    /// Asks whether an unseen host key should be trusted.
    ///
    /// `fingerprint` is the SHA-256 fingerprint (base64, no padding) of the
    /// presented key — display it in the prompt so the user can compare it
    /// with the host's `ssh-keygen -lf` output.
    fn confirm_unknown_host(&self, host: &str, port: u16, fingerprint: &str) -> bool;
}

/// Callback that rejects every unknown host key (strict mode).
#[derive(Debug, Clone, Copy)]
pub struct RejectUnknownHost;

impl HostKeyCallback for RejectUnknownHost {
    fn confirm_unknown_host(&self, _host: &str, _port: u16, _fingerprint: &str) -> bool {
        false
    }
}

/// Callback that trusts every unknown host (trust on first use, no prompt).
///
/// Convenient for automation and tests; an interactive build should prefer
/// a prompting callback so a first-connection MITM is at least visible.
#[derive(Debug, Clone, Copy)]
pub struct AcceptNewHost;

impl HostKeyCallback for AcceptNewHost {
    fn confirm_unknown_host(&self, _host: &str, _port: u16, _fingerprint: &str) -> bool {
        true
    }
}

/// Adapts a closure into a [`HostKeyCallback`].
pub struct FnHostKeyCallback<F> {
    f: F,
}

impl<F> FnHostKeyCallback<F> {
    /// Wraps `f` as a host-key callback.
    #[must_use]
    pub fn new(f: F) -> Self {
        FnHostKeyCallback { f }
    }
}

impl<F: Fn(&str, u16, &str) -> bool + Send + Sync> HostKeyCallback for FnHostKeyCallback<F> {
    fn confirm_unknown_host(&self, host: &str, port: u16, fingerprint: &str) -> bool {
        (self.f)(host, port, fingerprint)
    }
}

/// [`HostKeyVerifier`] backed by a `known_hosts` file.
///
/// Parsing (including hashed `|1|` host entries) is delegated to
/// `russh::keys`, which implements the OpenSSH format. The default file in
/// the app is `~/.ssh/known_hosts`; tests pass a temporary path.
pub struct KnownHostsVerifier {
    path: PathBuf,
    callback: Option<Arc<dyn HostKeyCallback>>,
    learn_on_trust: bool,
}

impl KnownHostsVerifier {
    /// Strict verifier: unknown hosts are rejected, nothing is learned.
    #[must_use]
    pub fn strict(path: PathBuf) -> Self {
        KnownHostsVerifier {
            path,
            callback: None,
            learn_on_trust: false,
        }
    }

    /// Verifier that consults `callback` for unknown hosts and, on trust,
    /// appends the key to the file at `path`.
    #[must_use]
    pub fn with_callback(path: PathBuf, callback: Arc<dyn HostKeyCallback>) -> Self {
        KnownHostsVerifier {
            path,
            callback: Some(callback),
            learn_on_trust: true,
        }
    }

    /// Like [`KnownHostsVerifier::with_callback`] but never writes the file:
    /// first-use trust is not persisted (every connect re-prompts).
    #[must_use]
    pub fn with_callback_no_learn(path: PathBuf, callback: Arc<dyn HostKeyCallback>) -> Self {
        KnownHostsVerifier {
            path,
            callback: Some(callback),
            learn_on_trust: false,
        }
    }

    /// The known_hosts file this verifier reads (and possibly writes).
    #[must_use]
    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    /// `~/.ssh/known_hosts` for the current user.
    ///
    /// # Errors
    ///
    /// [`Error::KnownHosts`] if no home directory can be determined.
    pub fn default_path() -> Result<PathBuf> {
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or_else(|| Error::KnownHosts(russh::keys::Error::NoHomeDir))?;
        Ok(home.join(".ssh").join("known_hosts"))
    }
}

impl HostKeyVerifier for KnownHostsVerifier {
    fn verify(&self, host: &str, port: u16, key: &PublicKey) -> Result<bool> {
        let key = canonical_key(key);
        match russh::keys::check_known_hosts_path(host, port, &key, &self.path) {
            Ok(true) => Ok(true),
            Ok(false) => {
                let Some(callback) = &self.callback else {
                    return Ok(false);
                };
                if !callback.confirm_unknown_host(host, port, &fingerprint_of(&key)) {
                    return Ok(false);
                }
                if self.learn_on_trust {
                    russh::keys::known_hosts::learn_known_hosts_path(host, port, &key, &self.path)
                        .map_err(Error::KnownHosts)?;
                }
                Ok(true)
            }
            Err(russh::keys::Error::KeyChanged { line }) => Err(Error::HostKeyChanged {
                fingerprint: fingerprint_of(&key),
                line,
            }),
            Err(e) => Err(Error::KnownHosts(e)),
        }
    }
}

/// Verifier that pins exactly one host key by fingerprint.
///
/// Useful for provisioned deployments ("this iPad only ever talks to this
/// Mac") and for tests. The fingerprint is the SHA-256 base64 form produced
/// by [`PublicKey::fingerprint`].
pub struct FixedHostKeyVerifier {
    fingerprint: String,
}

impl FixedHostKeyVerifier {
    /// Pins the verifier to `fingerprint` (with or without a `SHA256:`
    /// prefix, which is stripped).
    #[must_use]
    pub fn new(fingerprint: impl Into<String>) -> Self {
        let raw = fingerprint.into();
        let stripped = raw.strip_prefix("SHA256:").unwrap_or(&raw);
        FixedHostKeyVerifier {
            fingerprint: stripped.trim_end_matches('=').to_string(),
        }
    }

    /// The pinned fingerprint (normalized: no prefix, no padding).
    #[must_use]
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }
}

impl HostKeyVerifier for FixedHostKeyVerifier {
    fn verify(&self, _host: &str, _port: u16, key: &PublicKey) -> Result<bool> {
        Ok(fingerprint_of(key) == self.fingerprint)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::Identity;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempKnownHosts {
        path: PathBuf,
    }

    impl TempKnownHosts {
        fn new() -> Self {
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir()
                .join(format!("kestrel-known-hosts-{}-{n}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            TempKnownHosts {
                path: dir.join("known_hosts"),
            }
        }
    }

    impl Drop for TempKnownHosts {
        fn drop(&mut self) {
            if let Some(dir) = self.path.parent() {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    fn fresh_key() -> PublicKey {
        Identity::generate_ed25519().unwrap().public_key()
    }

    #[test]
    fn strict_rejects_unknown_host() {
        let tmp = TempKnownHosts::new();
        let v = KnownHostsVerifier::strict(tmp.path.clone());
        assert!(!v.verify("host.local", 22, &fresh_key()).unwrap());
    }

    #[test]
    fn accept_new_learns_then_matches() {
        let tmp = TempKnownHosts::new();
        let key = fresh_key();
        let v = KnownHostsVerifier::with_callback(tmp.path.clone(), Arc::new(AcceptNewHost));
        assert!(v.verify("host.local", 22, &key).unwrap());
        // Second time it is recognised even by the strict verifier.
        let strict = KnownHostsVerifier::strict(tmp.path.clone());
        assert!(strict.verify("host.local", 22, &key).unwrap());
        let contents = std::fs::read_to_string(&tmp.path).unwrap();
        assert!(contents.contains("host.local"), "{contents}");
        assert!(contents.contains("ssh-ed25519"), "{contents}");
    }

    #[test]
    fn reject_callback_leaves_file_untouched() {
        let tmp = TempKnownHosts::new();
        let v = KnownHostsVerifier::with_callback(tmp.path.clone(), Arc::new(RejectUnknownHost));
        assert!(!v.verify("host.local", 22, &fresh_key()).unwrap());
        assert!(!tmp.path.exists());
    }

    #[test]
    fn callback_receives_host_port_and_fingerprint() {
        let tmp = TempKnownHosts::new();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen2 = Arc::clone(&seen);
        let cb = FnHostKeyCallback::new(move |host: &str, port: u16, fp: &str| {
            seen2
                .lock()
                .unwrap()
                .push((host.to_string(), port, fp.to_string()));
            true
        });
        let v = KnownHostsVerifier::with_callback(tmp.path.clone(), Arc::new(cb));
        let key = fresh_key();
        assert!(v.verify("builder.lan", 2222, &key).unwrap());
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, "builder.lan");
        assert_eq!(seen[0].1, 2222);
        assert_eq!(seen[0].2, fingerprint_of(&key));
    }

    #[test]
    fn changed_key_is_hard_error() {
        let tmp = TempKnownHosts::new();
        let first = fresh_key();
        let v = KnownHostsVerifier::with_callback(tmp.path.clone(), Arc::new(AcceptNewHost));
        assert!(v.verify("host.local", 22, &first).unwrap());
        let impostor = fresh_key();
        match v.verify("host.local", 22, &impostor) {
            Err(Error::HostKeyChanged { fingerprint, line }) => {
                assert_eq!(fingerprint, fingerprint_of(&impostor));
                assert!(line >= 1, "line numbers are 1-based, got {line}");
            }
            other => panic!("expected HostKeyChanged, got {other:?}"),
        }
    }

    #[test]
    fn non_default_port_uses_bracket_form() {
        let tmp = TempKnownHosts::new();
        let key = fresh_key();
        let v = KnownHostsVerifier::with_callback(tmp.path.clone(), Arc::new(AcceptNewHost));
        assert!(v.verify("host.local", 2222, &key).unwrap());
        let contents = std::fs::read_to_string(&tmp.path).unwrap();
        assert!(contents.contains("[host.local]:2222"), "{contents}");
        // Same key on the default port is a *different* entry: still unknown.
        let strict = KnownHostsVerifier::strict(tmp.path.clone());
        assert!(!strict.verify("host.local", 22, &key).unwrap());
    }

    #[test]
    fn fixed_verifier_pins_fingerprint() {
        let key = fresh_key();
        let fp = fingerprint_of(&key);
        let v = FixedHostKeyVerifier::new(format!("SHA256:{fp}"));
        assert!(v.verify("anything", 22, &key).unwrap());
        assert!(!v.verify("anything", 22, &fresh_key()).unwrap());
    }

    #[test]
    fn default_path_ends_with_ssh_known_hosts() {
        if let Ok(p) = KnownHostsVerifier::default_path() {
            assert!(p.ends_with(".ssh/known_hosts") || p.ends_with(".ssh\\known_hosts"));
        }
    }
}
