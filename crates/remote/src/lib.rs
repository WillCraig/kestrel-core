//! kestrel-remote: the daemon that runs on a Mac or Linux host and executes
//! builds, runs code, hosts language servers and streams terminal output.
//!
//! This crate also contains the client side of that connection (`client`):
//! an `russh`-based SSH transport used by the iPad app (and tests) to reach
//! the daemon. The daemon binary itself is in `main.rs`.

pub mod client;

use kestrel_remote_proto::{Request, Response, PROTOCOL_VERSION};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Handles one request. Scaffold: only Ping is implemented.
pub fn handle(req: &Request) -> Vec<Response> {
    match req {
        Request::Ping { id } => vec![Response::Pong {
            id: *id,
            protocol: PROTOCOL_VERSION,
            version: VERSION.to_string(),
        }],
        Request::Exec { id, .. } => vec![Response::Error {
            id: *id,
            message: "exec is not implemented yet".to_string(),
        }],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ping_returns_pong() {
        let out = handle(&Request::Ping { id: 3 });
        assert_eq!(
            out,
            vec![Response::Pong {
                id: 3,
                protocol: PROTOCOL_VERSION,
                version: VERSION.to_string()
            }]
        );
    }
}
