//! Connection configuration and client identities (private keys).

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use russh::keys::{Algorithm, PrivateKey, PublicKey};

use super::error::{Error, Result};
use super::known_hosts::HostKeyVerifier;

/// Default SSH port.
pub const DEFAULT_PORT: u16 = 22;
/// Default timeout for the TCP + SSH handshake and authentication.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Algorithm family of an [`Identity`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdentityKind {
    /// Ed25519 (`ssh-ed25519`).
    Ed25519,
    /// RSA (`ssh-rsa`, `rsa-sha2-256`, `rsa-sha2-512`).
    Rsa,
    /// ECDSA (nistp256/384/521).
    Ecdsa,
}

/// A client private key used for public-key authentication.
///
/// The key material is held behind an `Arc` so an `Identity` is cheap to
/// clone into a [`ConnectionConfig`](super::ConnectionConfig). The secret
/// itself is never exposed: [`Debug`] prints only the kind and fingerprint.
pub struct Identity {
    pair: Arc<PrivateKey>,
}

impl Clone for Identity {
    fn clone(&self) -> Self {
        Identity {
            pair: Arc::clone(&self.pair),
        }
    }
}

impl std::fmt::Debug for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let fingerprint = self.fingerprint();
        f.debug_struct("Identity")
            .field("kind", &self.kind())
            .field("fingerprint", &fingerprint)
            .finish_non_exhaustive()
    }
}

/// OS randomness from `/dev/urandom` (present on Linux, macOS and iOS).
///
/// `rand_core` 0.10 no longer ships an `OsRng`; like the historical
/// `OsRng`, this panics if OS randomness is unavailable.
struct SystemRng;

impl russh::keys::ssh_key::rand_core::TryRng for SystemRng {
    type Error = std::convert::Infallible;

    fn try_next_u32(&mut self) -> std::result::Result<u32, Self::Error> {
        let mut buf = [0u8; 4];
        self.try_fill_bytes(&mut buf)?;
        Ok(u32::from_le_bytes(buf))
    }

    fn try_next_u64(&mut self) -> std::result::Result<u64, Self::Error> {
        let mut buf = [0u8; 8];
        self.try_fill_bytes(&mut buf)?;
        Ok(u64::from_le_bytes(buf))
    }

    fn try_fill_bytes(&mut self, dst: &mut [u8]) -> std::result::Result<(), Self::Error> {
        use std::io::Read;
        let mut file = std::fs::File::open("/dev/urandom").expect("/dev/urandom unavailable");
        file.read_exact(dst).expect("/dev/urandom read failed");
        Ok(())
    }
}

// `Rng` and `CryptoRng` are blanket-implemented for infallible `TryRng`s.
impl russh::keys::ssh_key::rand_core::TryCryptoRng for SystemRng {}

impl Identity {
    /// Loads a private key from OpenSSH / PKCS#8 PEM text.
    ///
    /// Supports unencrypted and passphrase-encrypted Ed25519 and RSA keys
    /// (the formats `ssh-keygen` writes). Pass `Some(passphrase)` for an
    /// encrypted key.
    ///
    /// # Errors
    ///
    /// [`Error::BadKey`] if the text is not a parseable private key, or the
    /// passphrase is missing/wrong for an encrypted key.
    ///
    /// # Example
    ///
    /// ```no_run
    /// use kestrel_remote::client::Identity;
    ///
    /// let pem = std::fs::read_to_string("/path/to/id_ed25519").unwrap();
    /// let identity = Identity::from_openssh(&pem, None).unwrap();
    /// assert_eq!(identity.kind(), kestrel_remote::client::IdentityKind::Ed25519);
    /// ```
    pub fn from_openssh(secret: &str, passphrase: Option<&str>) -> Result<Self> {
        let pair = russh::keys::decode_secret_key(secret, passphrase).map_err(Error::BadKey)?;
        Ok(Identity {
            pair: Arc::new(pair),
        })
    }

    /// Loads a private key from a file (see [`Identity::from_openssh`]).
    ///
    /// # Errors
    ///
    /// [`Error::Io`] if the file cannot be read, [`Error::BadKey`] if it
    /// cannot be parsed.
    pub fn from_file(path: &Path, passphrase: Option<&str>) -> Result<Self> {
        let pair = russh::keys::load_secret_key(path, passphrase).map_err(Error::BadKey)?;
        Ok(Identity {
            pair: Arc::new(pair),
        })
    }

    /// Wraps an already-parsed private key.
    #[must_use]
    pub fn from_private_key(pair: PrivateKey) -> Self {
        Identity {
            pair: Arc::new(pair),
        }
    }

    /// Generates a fresh Ed25519 identity.
    ///
    /// Intended for tests and ephemeral sessions; production code should
    /// load a persistent key from the iPad Keychain via
    /// [`Identity::from_openssh`].
    ///
    /// # Errors
    ///
    /// [`Error::BadKey`] in the unlikely event key generation fails.
    pub fn generate_ed25519() -> Result<Self> {
        let pair = PrivateKey::random(&mut SystemRng, Algorithm::Ed25519)
            .map_err(|_| Error::BadKey(russh::keys::Error::CouldNotReadKey))?;
        Ok(Identity::from_private_key(pair))
    }

    /// Algorithm family of this key.
    #[must_use]
    pub fn kind(&self) -> IdentityKind {
        let algorithm = self.pair.algorithm();
        let is_ed25519 = matches!(
            &algorithm,
            Algorithm::Ed25519 | Algorithm::SkEd25519 | Algorithm::MlDsa44Ed25519
        );
        if algorithm.is_rsa() {
            IdentityKind::Rsa
        } else if is_ed25519 {
            IdentityKind::Ed25519
        } else {
            IdentityKind::Ecdsa
        }
    }

    /// The public half of this key (safe to share with the server).
    #[must_use]
    pub fn public_key(&self) -> PublicKey {
        self.pair.public_key().clone()
    }

    /// SHA-256 fingerprint of the public key, base64 without padding
    /// (the part after `SHA256:` in `ssh-keygen -lf` output).
    #[must_use]
    pub fn fingerprint(&self) -> String {
        super::known_hosts::fingerprint_of(&self.public_key())
    }

    pub(crate) fn private_key(&self) -> Arc<PrivateKey> {
        Arc::clone(&self.pair)
    }
}

/// Everything needed to open one SSH connection to a host.
///
/// Cheap to clone (the identity and verifier are behind `Arc`s), which is
/// what makes [`connect_with_backoff`](super::connect_with_backoff) possible.
#[derive(Clone)]
pub struct ConnectionConfig {
    /// Hostname or IP literal of the Mac/Linux host.
    pub host: String,
    /// SSH port (default [`DEFAULT_PORT`]).
    pub port: u16,
    /// Remote username to authenticate as.
    pub username: String,
    /// Private key presented for public-key authentication.
    pub identity: Identity,
    /// Decides whether the server's host key is trusted.
    pub verifier: Arc<dyn HostKeyVerifier>,
    /// Timeout for connection setup + authentication.
    /// `Duration::ZERO` disables the timeout.
    pub connect_timeout: Duration,
}

impl ConnectionConfig {
    /// Builds a config with the default port and connect timeout.
    ///
    /// # Example
    ///
    /// ```no_run
    /// use std::sync::Arc;
    /// use kestrel_remote::client::{
    ///     ConnectionConfig, Identity, KnownHostsVerifier, RejectUnknownHost,
    /// };
    ///
    /// let identity = Identity::generate_ed25519().unwrap();
    /// let verifier = Arc::new(KnownHostsVerifier::with_callback(
    ///     std::path::PathBuf::from("/home/user/.ssh/known_hosts"),
    ///     Arc::new(RejectUnknownHost),
    /// ));
    /// let config = ConnectionConfig::new("builder.local", "will", identity, verifier);
    /// assert_eq!(config.port, 22);
    /// ```
    #[must_use]
    pub fn new(
        host: impl Into<String>,
        username: impl Into<String>,
        identity: Identity,
        verifier: Arc<dyn HostKeyVerifier>,
    ) -> Self {
        ConnectionConfig {
            host: host.into(),
            port: DEFAULT_PORT,
            username: username.into(),
            identity,
            verifier,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
        }
    }

    /// Builder-style port override.
    #[must_use]
    pub fn with_port(mut self, port: u16) -> Self {
        self.port = port;
        self
    }

    /// Builder-style connect-timeout override.
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Throwaway test keys generated for this test suite only. Never reuse.
    const ED25519_KEY: &str = "\
        -----BEGIN OPENSSH PRIVATE KEY-----\n\
        b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW\n\
        QyNTUxOQAAACA+E5TV02Nj5ZT12XZSA1itu63mCTcNAV2M+bqvnyYUVAAAAJCjM3V1ozN1\n\
        dQAAAAtzc2gtZWQyNTUxOQAAACA+E5TV02Nj5ZT12XZSA1itu63mCTcNAV2M+bqvnyYUVA\n\
        AAAEAutwvu/3+aJhhnEIbu9wMwTDF+V3m8hdgqzdyUen76zD4TlNXTY2PllPXZdlIDWK27\n\
        reYJNw0BXYz5uq+fJhRUAAAADXVidW50dUBjdXJzb3I=\n\
        -----END OPENSSH PRIVATE KEY-----\n\
        ";
    const ED25519_ENCRYPTED_KEY: &str = "\
        -----BEGIN OPENSSH PRIVATE KEY-----\n\
        b3BlbnNzaC1rZXktdjEAAAAACmFlczI1Ni1jdHIAAAAGYmNyeXB0AAAAGAAAABAg8BZ9j+\n\
        pjtjqw3hlNFE++AAAAGAAAAAEAAAAzAAAAC3NzaC1lZDI1NTE5AAAAIPJB4YsgtEi0l780\n\
        3OBUqrREkNqfA+Xvr9KwbKIQwb8XAAAAkFlS9+uha716ic2gpT/7rpRB4zeAS5NZMRSlG9\n\
        uYZkGBKRPFIiqs+Wgxs94Nj/KgrYpp00CdlPzripaa6ew/tZnR1w3XIKsS9W21TvnXEHep\n\
        YEtoyhk/nnrJLve02PbR1TC1K1KVjho4kbREsSdee8XH4vhnxUScb7TE51IdtubvsVTxx6\n\
        bn7QW8vJ0IY9kLCA==\n\
        -----END OPENSSH PRIVATE KEY-----\n\
        ";
    // RSA identities are exercised end-to-end (authentication) in the
    // integration tests via an embedded PEM key; PEM decoding itself is
    // shared with the Ed25519 cases above.

    #[test]
    fn ed25519_openssh_key_loads() {
        let id = Identity::from_openssh(ED25519_KEY, None).unwrap();
        assert_eq!(id.kind(), IdentityKind::Ed25519);
        assert!(!id.fingerprint().is_empty());
        // SHA-256 fingerprints are 43-char unpadded base64.
        assert_eq!(id.fingerprint().len(), 43);
    }

    #[test]
    fn encrypted_ed25519_needs_passphrase() {
        assert!(Identity::from_openssh(ED25519_ENCRYPTED_KEY, None).is_err());
        assert!(Identity::from_openssh(ED25519_ENCRYPTED_KEY, Some("wrong")).is_err());
        let id = Identity::from_openssh(ED25519_ENCRYPTED_KEY, Some("test-pass")).unwrap();
        assert_eq!(id.kind(), IdentityKind::Ed25519);
    }

    #[test]
    fn garbage_key_is_rejected() {
        assert!(Identity::from_openssh("not a key", None).is_err());
        assert!(Identity::from_openssh("", None).is_err());
    }

    #[test]
    fn debug_never_leaks_secret() {
        let id = Identity::from_openssh(ED25519_KEY, None).unwrap();
        let dbg = format!("{id:?}");
        assert!(dbg.contains("Ed25519"), "{dbg}");
        assert!(!dbg.contains("b3BlbnNzaC1rZXktdjE"), "{dbg}");
    }

    #[test]
    fn generated_identity_is_ed25519() {
        let id = Identity::generate_ed25519().unwrap();
        assert_eq!(id.kind(), IdentityKind::Ed25519);
    }
}
