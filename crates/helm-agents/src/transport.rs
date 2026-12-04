//! ACP over a process the daemon hosts: outgoing lines become `write`
//! requests, the process's `output` events are split back into lines.

use std::io;
use std::sync::Arc;

use agent_client_protocol::Lines;
use futures::{Sink, Stream};
use helm_client::DaemonClient;
use helm_protocol::daemon::{ProcessId, Write};
use tokio::sync::mpsc;

/// The ACP line transport of one agent process inside the daemon.
pub struct DaemonLines {
    client: Arc<DaemonClient>,
    process_id: ProcessId,
    /// The process's stdout, in order, as the daemon reported it. The
    /// caller routes `output` events here and must start at a line
    /// boundary (a fresh process, or the `end_offset` of an `attach`).
    output: mpsc::UnboundedReceiver<String>,
}

impl DaemonLines {
    /// Wraps the agent process `process_id`, whose output arrives on
    /// `output`.
    pub fn new(
        client: Arc<DaemonClient>,
        process_id: ProcessId,
        output: mpsc::UnboundedReceiver<String>,
    ) -> Self {
        Self {
            client,
            process_id,
            output,
        }
    }

    /// Turns the process into an ACP transport.
    pub fn into_lines(
        self,
    ) -> Lines<
        impl Sink<String, Error = io::Error> + Send + 'static,
        impl Stream<Item = io::Result<String>> + Send + 'static,
    > {
        let outgoing = futures::sink::unfold(
            (self.client, self.process_id),
            async |(client, process_id), line: String| {
                client
                    .call(Write {
                        process_id: process_id.clone(),
                        data: line + "\n",
                    })
                    .await
                    .map_err(|error| {
                        tracing::warn!(
                            "sending ACP line to process {} failed: {}",
                            process_id,
                            error
                        );
                        io::Error::other(error)
                    })?;
                Ok((client, process_id))
            },
        );
        let incoming = futures::stream::unfold(
            (self.output, String::new()),
            async |(mut output, mut pending)| loop {
                if let Some(end) = pending.find('\n') {
                    let line: String = pending.drain(..=end).collect();
                    let line = line.trim_end_matches(['\n', '\r']).to_owned();
                    return Some((Ok(line), (output, pending)));
                }
                // The process exited or the route closed: the stream ends.
                pending.push_str(&output.recv().await?);
            },
        );
        Lines::new(outgoing, incoming)
    }
}
