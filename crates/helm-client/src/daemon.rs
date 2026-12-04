//! Client of the daemon's NDJSON protocol, used by the core.

use std::path::Path;

use futures::StreamExt;
use helm_protocol::daemon::{
    DAEMON_PROTOCOL_VERSION, DaemonError, DaemonEvent, DaemonLine,
    DaemonMethod, Hello, HelloResult, MAX_LINE_BYTES, Outcome, RequestLine,
};
use tokio::net::UnixStream;
use tokio::sync::{mpsc, oneshot};
use tokio_util::codec::{FramedRead, FramedWrite, LinesCodec};

use crate::calls::Calls;

/// Why a daemon call failed.
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    /// The socket could not be reached.
    #[error("cannot connect to the daemon: {0}")]
    Connect(#[from] std::io::Error),
    /// The connection closed before the reply arrived.
    #[error("the daemon connection closed")]
    Disconnected,
    /// The daemon answered with an error.
    #[error("the daemon refused the request: {0}")]
    Daemon(#[from] DaemonError),
    /// A request or reply did not match the protocol.
    #[error("malformed daemon message: {0}")]
    Malformed(#[from] serde_json::Error),
}

impl From<oneshot::error::RecvError> for ClientError {
    /// The reader dropped the waiter: the connection closed.
    fn from(_: oneshot::error::RecvError) -> Self {
        Self::Disconnected
    }
}

/// A connection to the daemon.
///
/// Events arrive on the receiver [`DaemonClient::connect`] returns; it is
/// unbounded so no output is ever dropped on the client side.
pub struct DaemonClient {
    calls: Calls<Outcome>,
    daemon: HelloResult,
}

impl DaemonClient {
    /// Connects to the daemon at `socket` and checks its protocol version.
    pub async fn connect(
        socket: &Path,
    ) -> Result<(Self, mpsc::UnboundedReceiver<DaemonEvent>), ClientError> {
        let stream =
            UnixStream::connect(socket).await.inspect_err(|error| {
                tracing::warn!(
                    "connecting to daemon at {} failed: {}",
                    socket.display(),
                    error
                );
            })?;
        let (read, write) = stream.into_split();
        let mut lines = FramedRead::new(
            read,
            LinesCodec::new_with_max_length(MAX_LINE_BYTES),
        );
        let sink = FramedWrite::new(write, LinesCodec::new());
        let (events, events_rx) = mpsc::unbounded_channel();
        let (calls, replies) = Calls::spawn(sink, "daemon");

        tokio::spawn(async move {
            while let Some(line) = lines.next().await {
                let line = match line {
                    Ok(line) => line,
                    Err(error) => {
                        tracing::warn!("reading from daemon failed: {}", error);
                        break;
                    }
                };
                match serde_json::from_str::<DaemonLine>(&line) {
                    Ok(DaemonLine::Reply(reply)) => {
                        replies.resolve(reply.id, reply.outcome);
                    }
                    Ok(DaemonLine::Event(event)) => {
                        // The owner dropped the receiver: it wants no events.
                        let _ = events.send(event);
                    }
                    Err(error) => {
                        tracing::warn!(
                            "ignoring malformed daemon line: {}",
                            error
                        );
                    }
                }
            }
            tracing::info!("daemon connection closed");
            // Dropping `replies` fails every waiting and later call.
            drop(replies);
        });

        let mut client = Self {
            calls,
            daemon: HelloResult {
                version: String::new(),
                pid: 0,
                protocol_version: 0,
            },
        };
        client.daemon = client
            .call(Hello {
                protocol_version: DAEMON_PROTOCOL_VERSION,
            })
            .await
            .inspect_err(|error| {
                tracing::error!("daemon handshake failed: {}", error);
            })?;
        tracing::info!(
            "connected to daemon {} (pid {})",
            client.daemon.version,
            client.daemon.pid
        );
        Ok((client, events_rx))
    }

    /// What the daemon said about itself in the handshake.
    pub fn daemon(&self) -> &HelloResult {
        &self.daemon
    }

    /// Sends one request and waits for its typed result.
    pub async fn call<M: DaemonMethod>(
        &self,
        params: M,
    ) -> Result<M::Result, ClientError> {
        let id = self.calls.next_id();
        let line = serde_json::to_string(&RequestLine {
            id,
            request: params.into(),
        })?;
        let reply = self.calls.send(id, line).await;
        match reply.ok_or(ClientError::Disconnected)? {
            Outcome::Result(value) => Ok(serde_json::from_value(value)?),
            Outcome::Error(error) => Err(error.into()),
        }
    }
}
