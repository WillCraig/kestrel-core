//! Machine-readable error codes for protocol `Error` responses.

use serde::{Deserialize, Serialize};

/// Machine-readable reason a request failed.
///
/// Every [`crate::Response::Error`] carries one of these codes so clients can
/// react programmatically (retry, prompt, surface a message) instead of
/// parsing the human-readable `message`. The set is closed within a
/// protocol major: a peer that receives an unknown code fails to decode
/// and should treat the session as broken — see the crate-level
/// versioning rules. [`ErrorCode::AlreadyExists`] and
/// [`ErrorCode::PermissionDenied`] arrived with protocol v2 and are only
/// ever sent for the v2 filesystem-mutation operations, which a
/// v1-negotiated session never carries — so a v1 peer never has to
/// decode them.
///
/// # Example
///
/// ```
/// use kestrel_remote_proto::ErrorCode;
/// assert_eq!(ErrorCode::NotFound.as_str(), "not_found");
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// The client's protocol major is outside the daemon's supported range.
    UnsupportedProtocol,
    /// The operation needs a capability that was not negotiated, or the path
    /// is outside a root the daemon serves.
    Forbidden,
    /// The referenced file, directory or session does not exist.
    NotFound,
    /// Arguments failed validation (for example a zero terminal size).
    InvalidInput,
    /// The operation was cancelled by the client via `Cancel`.
    Cancelled,
    /// The operation exceeded a daemon-side deadline.
    Timeout,
    /// A filesystem or process I/O error aborted the operation.
    Io,
    /// Catch-all for failures that do not fit another code. Also the default
    /// when decoding an older peer's `Error` that predates this field.
    #[default]
    Internal,
    /// The daemon does not implement this message yet.
    NotImplemented,
    /// Protocol v2: something already exists where the operation needed
    /// free space (`FsCopy`/`FsRename` onto an existing destination
    /// without `overwrite`, `FsCreateDir` onto an existing path without
    /// `all`).
    AlreadyExists,
    /// Protocol v2: the OS denied the operation (for example copying
    /// over a read-only file, or creating/removing/renaming inside a
    /// directory the daemon user cannot write). Distinct from
    /// [`ErrorCode::Forbidden`], which keeps its existing meaning
    /// (capability not negotiated, or path outside the served roots).
    PermissionDenied,
}

impl ErrorCode {
    /// The stable wire spelling of this code.
    pub fn as_str(self) -> &'static str {
        match self {
            ErrorCode::UnsupportedProtocol => "unsupported_protocol",
            ErrorCode::Forbidden => "forbidden",
            ErrorCode::NotFound => "not_found",
            ErrorCode::InvalidInput => "invalid_input",
            ErrorCode::Cancelled => "cancelled",
            ErrorCode::Timeout => "timeout",
            ErrorCode::Io => "io",
            ErrorCode::Internal => "internal",
            ErrorCode::NotImplemented => "not_implemented",
            ErrorCode::AlreadyExists => "already_exists",
            ErrorCode::PermissionDenied => "permission_denied",
        }
    }
}

impl std::fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}
