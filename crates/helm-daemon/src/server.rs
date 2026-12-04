//! The daemon's unix socket: claims it, accepts clients and answers their
//! requests with the [`ProcessHost`].

use std::future::Future;
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use helm_protocol::daemon::{
    DAEMON_PROTOCOL_VERSION, DaemonError, DaemonErrorCode, DaemonRequest,
    HelloResult, MAX_LINE_BYTES, Outcome, ReplyLine, RequestLine,
};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{broadcast, mpsc};
use tokio_util::codec::{FramedRead, FramedWrite, LinesCodec};

use crate::host::{EVENT_BACKLOG, ProcessHost};

/// How long a probe of an existing socket may take before it counts as
/// unknown.
const PROBE_TIMEOUT: Duration = Duration::from_secs(1);

/// Why the daemon could not start serving.
#[derive(Debug, thiserror::Error)]
pub enum ServeError {
    /// Another daemon answers on the socket; not a failure for callers
    /// that only need one running.
    #[error("another Helm daemon is already serving {0}")]
    AlreadyRunning(PathBuf),
    /// The socket exists but could not be probed; replacing it could cut
    /// off every process a live daemon serves.
    #[error("cannot tell whether {0} is in use: {1}")]
    UnknownSocket(PathBuf, std::io::Error),
    /// Creating the directory or listening failed.
    #[error("cannot listen on {0}: {1}")]
    Listen(PathBuf, std::io::Error),
}

/// The daemon: a claimed socket and the processes it hosts.
pub struct Server {
    listener: UnixListener,
    socket: PathBuf,
    host: Arc<ProcessHost>,
    version: String,
}

impl Server {
    /// Claims `socket`: a live daemon there wins, a stale file is removed.
    /// Creates the parent directory with mode 0700 and the socket with
    /// mode 0600.
    pub async fn bind(
        socket: &Path,
        version: impl Into<String>,
    ) -> Result<Self, ServeError> {
        let listen_error =
            |error| ServeError::Listen(socket.to_path_buf(), error);
        if let Some(dir) = socket.parent() {
            std::fs::create_dir_all(dir).map_err(listen_error)?;
            std::fs::set_permissions(
                dir,
                std::fs::Permissions::from_mode(0o700),
            )
            .map_err(listen_error)?;
        }
        let probe =
            tokio::time::timeout(PROBE_TIMEOUT, UnixStream::connect(socket))
                .await;
        match probe {
            Ok(Ok(_)) => {
                tracing::info!("daemon already serving {}", socket.display());
                return Err(ServeError::AlreadyRunning(socket.to_path_buf()));
            }
            Ok(Err(error)) if error.kind() == ErrorKind::NotFound => {}
            Ok(Err(error)) if error.kind() == ErrorKind::ConnectionRefused => {
                // Only a refused connection proves the old daemon is gone.
                tracing::info!("removing stale socket {}", socket.display());
                std::fs::remove_file(socket).map_err(listen_error)?;
            }
            Ok(Err(error)) => {
                tracing::error!(
                    "probing {} failed: {}",
                    socket.display(),
                    error
                );
                return Err(ServeError::UnknownSocket(
                    socket.to_path_buf(),
                    error,
                ));
            }
            Err(_) => {
                tracing::error!("probing {} timed out", socket.display());
                return Err(ServeError::UnknownSocket(
                    socket.to_path_buf(),
                    ErrorKind::TimedOut.into(),
                ));
            }
        }
        let listener = UnixListener::bind(socket).map_err(listen_error)?;
        std::fs::set_permissions(
            socket,
            std::fs::Permissions::from_mode(0o600),
        )
        .map_err(listen_error)?;
        tracing::info!("daemon listening on {}", socket.display());
        Ok(Self {
            listener,
            socket: socket.to_path_buf(),
            host: Arc::new(ProcessHost::default()),
            version: version.into(),
        })
    }

    /// Serves clients until `shutdown` resolves, then terminates every
    /// process (killing those that outlive the grace period) and removes
    /// the socket.
    pub async fn run(self, shutdown: impl Future<Output = ()>) {
        let version: Arc<str> = self.version.into();
        tokio::pin!(shutdown);
        loop {
            tokio::select! {
                () = &mut shutdown => break,
                accepted = self.listener.accept() => match accepted {
                    Ok((stream, _)) => {
                        let connection = Connection {
                            host: Arc::clone(&self.host),
                            version: Arc::clone(&version),
                        };
                        tokio::spawn(connection.serve(stream));
                    }
                    Err(error) => {
                        tracing::warn!("accepting a client failed: {}", error);
                    }
                },
            }
        }
        tracing::info!("daemon shutting down");
        self.host.shutdown().await;
        if let Err(error) = std::fs::remove_file(&self.socket) {
            tracing::warn!(
                "removing {} failed: {}",
                self.socket.display(),
                error
            );
        }
    }
}

/// Queues `line` for the client's writer; false means the client must be
/// dropped, because it is gone or too far behind.
fn forward(out: &mpsc::Sender<String>, line: String) -> bool {
    match out.try_send(line) {
        Ok(()) => true,
        Err(mpsc::error::TrySendError::Full(_)) => {
            tracing::warn!(
                "dropping client that fell {} lines behind",
                EVENT_BACKLOG
            );
            false
        }
        Err(mpsc::error::TrySendError::Closed(_)) => false,
    }
}

/// One connected client.
struct Connection {
    host: Arc<ProcessHost>,
    version: Arc<str>,
}

impl Connection {
    /// Answers the client's requests and forwards every event to it until
    /// either side closes.
    async fn serve(self, stream: UnixStream) {
        tracing::info!("client connected");
        let (read, write) = stream.into_split();
        let mut lines = FramedRead::new(
            read,
            LinesCodec::new_with_max_length(MAX_LINE_BYTES),
        );
        let mut sink = FramedWrite::new(write, LinesCodec::new());
        // Bounded like the broadcast backlog: a client that stops reading
        // is dropped instead of making the daemon buffer for it forever.
        let (out, mut out_rx) = mpsc::channel::<String>(EVENT_BACKLOG);
        let mut events = self.host.subscribe();

        // Replies and events share one writer so lines never interleave.
        let writer = tokio::spawn(async move {
            while let Some(line) = out_rx.recv().await {
                if let Err(error) = sink.send(line).await {
                    tracing::warn!("writing to client failed: {}", error);
                    break;
                }
            }
        });

        loop {
            tokio::select! {
                line = lines.next() => match line {
                    Some(Ok(line)) => {
                        if !forward(&out, self.answer(&line)) {
                            // Its writer may be stuck on a full socket.
                            writer.abort();
                            break;
                        }
                    }
                    Some(Err(error)) => {
                        tracing::warn!("dropping client: {}", error);
                        break;
                    }
                    None => break,
                },
                event = events.recv() => match event {
                    Ok(event) => {
                        let line = serde_json::to_string(&event)
                            .unwrap_or_default();
                        if !forward(&out, line) {
                            writer.abort();
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(missed)) => {
                        // It lost output; it must reattach to catch up.
                        tracing::warn!(
                            "dropping client that fell {} events behind",
                            missed
                        );
                        writer.abort();
                        break;
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                },
            }
        }
        drop(out);
        let _ = writer.await;
        tracing::info!("client disconnected");
    }

    /// Answers one request line with one reply line.
    fn answer(&self, line: &str) -> String {
        let reply = match serde_json::from_str::<RequestLine>(line) {
            Ok(request) => ReplyLine {
                id: request.id,
                outcome: match self.dispatch(request.request) {
                    Ok(result) => Outcome::Result(result),
                    Err(error) => Outcome::Error(error),
                },
            },
            Err(error) => {
                tracing::warn!("invalid request: {}", error);
                // Answer with the id when one can be read, so the client's
                // call fails instead of hanging.
                let id = serde_json::from_str::<serde_json::Value>(line)
                    .ok()
                    .and_then(|value| value.get("id")?.as_u64())
                    .unwrap_or(0);
                ReplyLine {
                    id,
                    outcome: Outcome::Error(DaemonError::new(
                        DaemonErrorCode::InvalidRequest,
                        error.to_string(),
                    )),
                }
            }
        };
        serde_json::to_string(&reply).unwrap_or_default()
    }

    /// Runs one request on the host and encodes its result.
    fn dispatch(
        &self,
        request: DaemonRequest,
    ) -> Result<serde_json::Value, DaemonError> {
        let host = &self.host;
        let result = match request {
            DaemonRequest::Hello(hello) => {
                if hello.protocol_version != DAEMON_PROTOCOL_VERSION {
                    return Err(DaemonError::new(
                        DaemonErrorCode::ProtocolMismatch,
                        format!(
                            "client speaks {}, daemon speaks {}",
                            hello.protocol_version, DAEMON_PROTOCOL_VERSION
                        ),
                    ));
                }
                serde_json::to_value(HelloResult {
                    version: self.version.to_string(),
                    pid: std::process::id(),
                    protocol_version: DAEMON_PROTOCOL_VERSION,
                })
            }
            DaemonRequest::Spawn(spawn) => {
                serde_json::to_value(host.spawn(spawn)?)
            }
            DaemonRequest::Write(write) => {
                serde_json::to_value(host.write(write)?)
            }
            DaemonRequest::Resize(resize) => {
                serde_json::to_value(host.resize(resize)?)
            }
            DaemonRequest::Kill(kill) => serde_json::to_value(host.kill(kill)?),
            DaemonRequest::Attach(attach) => {
                serde_json::to_value(host.attach(attach)?)
            }
            DaemonRequest::List(list) => serde_json::to_value(host.list(list)),
            DaemonRequest::Release(release) => {
                serde_json::to_value(host.release(release)?)
            }
        };
        result.map_err(|error| {
            DaemonError::new(DaemonErrorCode::Io, error.to_string())
        })
    }
}
