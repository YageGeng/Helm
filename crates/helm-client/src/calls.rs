//! Request/reply bookkeeping shared by the daemon and core clients: a
//! writer task, the table of waiting calls and its teardown when the
//! connection closes.

use std::collections::HashMap;
use std::fmt::Display;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use futures::{Sink, SinkExt};
use tokio::sync::{mpsc, oneshot};

/// Waiters by request id; `None` once the connection has closed, so a
/// call made afterwards fails at once instead of waiting forever.
struct Pending<O>(Mutex<Option<HashMap<u64, oneshot::Sender<O>>>>);

impl<O> Pending<O> {
    /// Locks the table; a panic elsewhere must not wedge every call.
    fn lock(&self) -> MutexGuard<'_, Option<HashMap<u64, oneshot::Sender<O>>>> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// The calling side of a connection: sends request lines and waits for
/// the replies the paired [`Replies`] routes back.
pub(crate) struct Calls<O> {
    out: mpsc::UnboundedSender<String>,
    pending: Arc<Pending<O>>,
    next_id: AtomicU64,
}

/// The reading side of a connection. Dropping it, which the reader task
/// does when the connection closes, fails every waiting and later call.
pub(crate) struct Replies<O> {
    pending: Arc<Pending<O>>,
}

impl<O: Send + 'static> Calls<O> {
    /// Spawns a task writing request lines to `sink` (`peer` names the
    /// other side in logs) and returns both sides of the call table.
    pub(crate) fn spawn<S>(
        mut sink: S,
        peer: &'static str,
    ) -> (Self, Replies<O>)
    where
        S: Sink<String> + Send + Unpin + 'static,
        S::Error: Display,
    {
        let (out, mut out_rx) = mpsc::unbounded_channel::<String>();
        tokio::spawn(async move {
            while let Some(line) = out_rx.recv().await {
                if let Err(error) = sink.send(line).await {
                    tracing::warn!("writing to {} failed: {}", peer, error);
                    break;
                }
            }
            let _ = sink.close().await;
        });
        let pending = Arc::new(Pending(Mutex::new(Some(HashMap::new()))));
        let replies = Replies {
            pending: Arc::clone(&pending),
        };
        let calls = Self {
            out,
            pending,
            next_id: AtomicU64::new(1),
        };
        (calls, replies)
    }

    /// Reserves the id of the next request.
    pub(crate) fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Sends the request line `line` with id `id` and waits for its reply;
    /// `None` means the connection closed.
    pub(crate) async fn send(&self, id: u64, line: String) -> Option<O> {
        let (waiter, reply) = oneshot::channel();
        // Insert under the same lock the reader closes the table with, so
        // a waiter is either dropped by the close or never inserted.
        self.pending.lock().as_mut()?.insert(id, waiter);
        if self.out.send(line).is_err() {
            if let Some(table) = self.pending.lock().as_mut() {
                table.remove(&id);
            }
            return None;
        }
        reply.await.ok()
    }
}

impl<O> Replies<O> {
    /// Hands `outcome` to the call waiting for `id`, if any.
    pub(crate) fn resolve(&self, id: u64, outcome: O) {
        let waiter = self
            .pending
            .lock()
            .as_mut()
            .and_then(|table| table.remove(&id));
        if let Some(waiter) = waiter {
            // The caller gave up waiting: nothing to deliver.
            let _ = waiter.send(outcome);
        }
    }
}

impl<O> Drop for Replies<O> {
    /// Closes the table: dropping the waiters fails their calls.
    fn drop(&mut self) {
        self.pending.lock().take();
    }
}
