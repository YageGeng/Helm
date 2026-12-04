//! Helm's daemon: hosts agent processes and terminals so they outlive the
//! core and the UI, and serves them over a unix socket (see
//! `docs/specs/M1-protocol-daemon.md`).

mod host;
mod output;
mod server;

pub use host::ProcessHost;
pub use server::{ServeError, Server};
