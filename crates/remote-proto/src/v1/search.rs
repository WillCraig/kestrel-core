//! Payloads for host-side project search (`Search`).

use serde::{Deserialize, Serialize};

/// One match streamed by a `Search` request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchHit {
    /// Path of the file containing the match.
    pub path: String,
    /// 1-based line number of the match.
    pub line: u64,
    /// 1-based character column of the match start within the line, when the
    /// daemon reports it.
    #[serde(default)]
    pub column: Option<u64>,
    /// The full text of the matching line, without its trailing newline.
    pub text: String,
}
