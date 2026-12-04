//! Client of the core's JSON-RPC WebSocket, used by the apps.
//!
//! Only [`CoreClient::connect`] needs a tokio runtime; [`CoreClient::call`]
//! awaits tokio channels alone, so a UI executor (nsh's `spawn`) can await
//! it directly.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use futures::{SinkExt, StreamExt};
use helm_protocol::core::{
    CORE_PROTOCOL_VERSION, ClientKind, CoreEndpoint, CoreMethod, RpcError,
    RpcNotification, RpcOutcome, RpcRequest, ServerMessage, SystemHello,
    SystemHelloResult,
};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;

/// Why a core call failed.
#[derive(Debug, thiserror::Error)]
pub enum CoreClientError {
    /// The WebSocket could not be opened (core down, wrong token).
    #[error("cannot connect to the core: {0}")]
    Connect(#[from] tokio_tungstenite::tungstenite::Error),
    /// The connection closed before the response arrived.
    #[error("the core connection closed")]
    Disconnected,
    /// The core answered with an error.
    #[error("the core refused the request: {0}")]
    Rpc(#[from] RpcError),
    /// A request or response did not match the protocol.
    #[error("malformed core message: {0}")]
    Malformed(#[from] serde_json::Error),
}

impl From<oneshot::error::RecvError> for CoreClientError {
    /// The reader dropped the waiter: the connection closed.
    fn from(_: oneshot::error::RecvError) -> Self {
        Self::Disconnected
    }
}

/// Responses the client still waits for, by request id.
#[derive(Default)]
struct Pending(Mutex<HashMap<u64, oneshot::Sender<RpcOutcome>>>);

impl Pending {
    /// Locks the table; a panic elsewhere must not wedge every call.
    fn lock(
        &self,
    ) -> MutexGuard<'_, HashMap<u64, oneshot::Sender<RpcOutcome>>> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// A connection to the core, after `system.hello`.
pub struct CoreClient {
    out: mpsc::UnboundedSender<String>,
    pending: Arc<Pending>,
    next_id: AtomicU64,
    core: SystemHelloResult,
}

impl CoreClient {
    /// Connects to the core at `endpoint` as a `kind` client and runs the
    /// handshake. Notifications arrive on the returned receiver.
    pub async fn connect(
        endpoint: &CoreEndpoint,
        kind: ClientKind,
    ) -> Result<(Self, mpsc::UnboundedReceiver<RpcNotification>), CoreClientError>
    {
        let mut request = format!("ws://127.0.0.1:{}/", endpoint.port)
            .into_client_request()?;
        let bearer =
            HeaderValue::from_str(&format!("Bearer {}", endpoint.token))
                .map_err(|error| {
                    CoreClientError::Connect(
                        tokio_tungstenite::tungstenite::Error::HttpFormat(
                            error.into(),
                        ),
                    )
                })?;
        request.headers_mut().insert("authorization", bearer);
        let (socket, _) = tokio_tungstenite::connect_async(request)
            .await
            .inspect_err(|error| {
                tracing::warn!(
                    "connecting to the core on port {} failed: {}",
                    endpoint.port,
                    error
                );
            })?;
        let (mut sink, mut stream) = socket.split();
        let (out, mut out_rx) = mpsc::unbounded_channel::<String>();
        let (notifications, notifications_rx) = mpsc::unbounded_channel();
        let pending = Arc::new(Pending::default());

        tokio::spawn(async move {
            while let Some(text) = out_rx.recv().await {
                if let Err(error) = sink.send(Message::text(text)).await {
                    tracing::warn!("writing to the core failed: {}", error);
                    break;
                }
            }
            let _ = sink.close().await;
        });

        let reader_pending = Arc::clone(&pending);
        tokio::spawn(async move {
            while let Some(message) = stream.next().await {
                let text = match message {
                    Ok(Message::Text(text)) => text,
                    Ok(Message::Close(_)) => break,
                    Ok(_) => continue,
                    Err(error) => {
                        tracing::warn!(
                            "reading from the core failed: {}",
                            error
                        );
                        break;
                    }
                };
                match serde_json::from_str::<ServerMessage>(text.as_str()) {
                    Ok(ServerMessage::Response(response)) => {
                        let waiter = response
                            .id
                            .and_then(|id| reader_pending.lock().remove(&id));
                        if let Some(waiter) = waiter {
                            let _ = waiter.send(response.outcome);
                        }
                    }
                    Ok(ServerMessage::Notification(notification)) => {
                        // The owner dropped the receiver: it wants none.
                        let _ = notifications.send(notification);
                    }
                    Err(error) => {
                        tracing::warn!(
                            "ignoring malformed core message: {}",
                            error
                        );
                    }
                }
            }
            tracing::info!("core connection closed");
            // Dropping the waiters fails their calls with `Disconnected`.
            reader_pending.lock().clear();
        });

        let mut client = Self {
            out,
            pending,
            next_id: AtomicU64::new(1),
            core: SystemHelloResult {
                version: String::new(),
                protocol_version: 0,
            },
        };
        client.core = client
            .call(SystemHello {
                protocol_version: CORE_PROTOCOL_VERSION,
                client: kind,
            })
            .await
            .inspect_err(|error| {
                tracing::error!("core handshake failed: {}", error);
            })?;
        tracing::info!("connected to core {}", client.core.version);
        Ok((client, notifications_rx))
    }

    /// What the core said about itself in the handshake.
    pub fn core(&self) -> &SystemHelloResult {
        &self.core
    }

    /// Sends one request and waits for its typed result.
    pub async fn call<M: CoreMethod>(
        &self,
        params: M,
    ) -> Result<M::Result, CoreClientError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let text = serde_json::to_string(&RpcRequest::new(id, &params)?)?;
        let (waiter, response) = oneshot::channel();
        self.pending.lock().insert(id, waiter);
        if self.out.send(text).is_err() {
            self.pending.lock().remove(&id);
            return Err(CoreClientError::Disconnected);
        }
        match response.await? {
            RpcOutcome::Result(value) => Ok(serde_json::from_value(value)?),
            RpcOutcome::Error(error) => {
                tracing::warn!("core call {} failed: {}", M::NAME, error);
                Err(error.into())
            }
        }
    }
}
