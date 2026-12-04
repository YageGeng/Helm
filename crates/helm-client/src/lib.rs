//! Clients of Helm's two protocols: the daemon's (used by the core) and
//! the core's (used by the desktop and Android apps).

mod calls;
mod core_client;
mod daemon;

pub use core_client::{CoreClient, CoreClientError};
pub use daemon::{ClientError, DaemonClient};
