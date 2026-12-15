//! Handshake: capability advertisement and version negotiation.
//!
//! The client opens every session with [`crate::Request::Hello`]; the daemon
//! answers [`crate::Response::Pong`] with the negotiated protocol major and
//! the intersection of both capability sets, or a terminal
//! [`crate::Response::Error`] with [`crate::ErrorCode::UnsupportedProtocol`].
//! See the crate-level documentation for the full negotiation rules.

use serde::{Deserialize, Serialize};

/// Why version negotiation failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NegotiationError {
    /// The client's protocol major lies outside the supported range.
    UnsupportedProtocol {
        /// The protocol major the client asked for.
        client_protocol: u32,
        /// The lowest protocol major this implementation accepts.
        min_supported: u32,
        /// The highest protocol major this implementation accepts.
        max_supported: u32,
    },
}

impl std::fmt::Display for NegotiationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NegotiationError::UnsupportedProtocol {
                client_protocol,
                min_supported,
                max_supported,
            } => write!(
                f,
                "unsupported protocol {client_protocol}: daemon supports \
                 {min_supported}..={max_supported}"
            ),
        }
    }
}

impl std::error::Error for NegotiationError {}

impl NegotiationError {
    /// The [`crate::ErrorCode`] a daemon reports for this failure.
    pub fn error_code(&self) -> crate::ErrorCode {
        match self {
            NegotiationError::UnsupportedProtocol { .. } => crate::ErrorCode::UnsupportedProtocol,
        }
    }
}

/// A single negotiable daemon feature.
///
/// Clients advertise the features they can use; the daemon advertises the
/// features it implements; only the intersection is enabled for a session.
///
/// # Example
///
/// ```
/// use kestrel_remote_proto::{Capabilities, Capability};
/// let caps = Capabilities { exec: true, ..Default::default() };
/// assert!(Capability::Exec.enabled_in(&caps));
/// assert!(!Capability::Pty.enabled_in(&caps));
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Capability {
    /// Run build/test commands (`Exec`).
    Exec,
    /// Interactive terminals (`PtyOpen` and friends).
    Pty,
    /// Spawn and pipe a language server (`LspSpawn` and friends).
    Lsp,
    /// Read remote files (`FsRead`, `FsList`, `FsStat`).
    FsRead,
    /// Write remote files (`FsWrite`).
    FsWrite,
    /// Watch remote paths (`FsWatch`).
    FsWatch,
    /// Host-side text search (`Search`).
    Search,
    /// Mutate the remote filesystem tree (`FsCopy`, `FsRename`,
    /// `FsCreateDir`, `FsRemove`). Protocol v2 only: additionally
    /// requires a negotiated protocol major of at least 2 (see
    /// [`crate::Request::minimum_protocol`]).
    FsMutate,
}

impl Capability {
    /// Whether `caps` enables this capability.
    pub fn enabled_in(self, caps: &Capabilities) -> bool {
        match self {
            Capability::Exec => caps.exec,
            Capability::Pty => caps.pty,
            Capability::Lsp => caps.lsp,
            Capability::FsRead => caps.fs_read,
            Capability::FsWrite => caps.fs_write,
            Capability::FsWatch => caps.fs_watch,
            Capability::Search => caps.search,
            Capability::FsMutate => caps.fs_mutate,
        }
    }

    /// Every capability, in declaration order.
    pub const ALL: [Capability; 8] = [
        Capability::Exec,
        Capability::Pty,
        Capability::Lsp,
        Capability::FsRead,
        Capability::FsWrite,
        Capability::FsWatch,
        Capability::Search,
        Capability::FsMutate,
    ];
}

/// Features a peer advertises in the handshake.
///
/// Missing JSON fields decode as `false`, and unknown fields are ignored, so
/// a newer peer can add a capability without breaking an older one — the
/// older peer simply never enables it. Within one protocol major the field
/// set is closed; adding a field is an additive minor change (that is how
/// `fs_mutate` arrived with protocol v2: v1 peers decode its absence as
/// `false` and their `Pong` never carries it).
///
/// # Example
///
/// ```
/// use kestrel_remote_proto::Capabilities;
/// let client = Capabilities { exec: true, pty: true, ..Default::default() };
/// let server = Capabilities::all();
/// let negotiated = kestrel_remote_proto::negotiate_capabilities(&client, &server);
/// assert!(negotiated.exec && negotiated.pty && !negotiated.lsp);
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    /// `Exec` requests are accepted.
    pub exec: bool,
    /// `PtyOpen`/`PtyInput`/`PtyResize`/`PtyClose` are accepted.
    pub pty: bool,
    /// `LspSpawn`/`LspData`/`LspClose` are accepted.
    pub lsp: bool,
    /// `FsRead`/`FsList`/`FsStat` are accepted.
    pub fs_read: bool,
    /// `FsWrite` is accepted.
    pub fs_write: bool,
    /// `FsWatch` is accepted.
    pub fs_watch: bool,
    /// `Search` is accepted.
    pub search: bool,
    /// `FsCopy`/`FsRename`/`FsCreateDir`/`FsRemove` are accepted
    /// (protocol v2; see [`Capability::FsMutate`]). Added in protocol
    /// v2: a v1 peer never sends the field and a v1 daemon never
    /// negotiates it, so it reads as `false` for them.
    #[serde(default)]
    pub fs_mutate: bool,
}

impl Capabilities {
    /// Every capability enabled.
    pub fn all() -> Self {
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

    /// No capability enabled (the `Default`).
    pub fn empty() -> Self {
        Capabilities::default()
    }

    /// The capability set both peers support: field-wise `AND`.
    ///
    /// This is the set a daemon echoes in `Pong` and the only set a client
    /// may rely on for the session.
    pub fn intersection(self, other: Capabilities) -> Capabilities {
        Capabilities {
            exec: self.exec && other.exec,
            pty: self.pty && other.pty,
            lsp: self.lsp && other.lsp,
            fs_read: self.fs_read && other.fs_read,
            fs_write: self.fs_write && other.fs_write,
            fs_watch: self.fs_watch && other.fs_watch,
            search: self.search && other.search,
            fs_mutate: self.fs_mutate && other.fs_mutate,
        }
    }
}

/// Negotiates the protocol major for a session.
///
/// Returns `client_protocol` unchanged when it lies in
/// `MIN_SUPPORTED_PROTOCOL..=MAX_SUPPORTED_PROTOCOL`, otherwise
/// [`NegotiationError::UnsupportedProtocol`]. There is deliberately no
/// silent downgrade: a client asking for a newer major than the daemon
/// understands must upgrade, and an older protocol than the floor is gone.
pub fn negotiate_protocol(client_protocol: u32) -> Result<u32, NegotiationError> {
    if (crate::MIN_SUPPORTED_PROTOCOL..=crate::MAX_SUPPORTED_PROTOCOL).contains(&client_protocol) {
        Ok(client_protocol)
    } else {
        Err(NegotiationError::UnsupportedProtocol {
            client_protocol,
            min_supported: crate::MIN_SUPPORTED_PROTOCOL,
            max_supported: crate::MAX_SUPPORTED_PROTOCOL,
        })
    }
}

/// Negotiates capabilities for a session: the intersection of both sets.
///
/// # Example
///
/// ```
/// use kestrel_remote_proto::{negotiate_capabilities, Capabilities};
/// let a = Capabilities { search: true, fs_read: true, ..Default::default() };
/// let b = Capabilities { search: true, ..Default::default() };
/// let n = negotiate_capabilities(&a, &b);
/// assert!(n.search && !n.fs_read);
/// ```
pub fn negotiate_capabilities(client: &Capabilities, server: &Capabilities) -> Capabilities {
    client.intersection(*server)
}
