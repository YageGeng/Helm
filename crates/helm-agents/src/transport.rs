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
        Lines::new(outgoing, split_lines(self.output))
    }
}

/// Splits the output chunks on `output` into lines without their `\n` or
/// `\r\n`; a last line with no newline still ends the stream as a line.
fn split_lines(
    output: mpsc::UnboundedReceiver<String>,
) -> impl Stream<Item = io::Result<String>> + Send + 'static {
    // State: the receiver, text not yet split, and how much of that text is
    // known to hold no newline, so each byte is scanned once.
    futures::stream::unfold(
        (output, String::new(), 0),
        async |(mut output, mut pending, mut scanned)| loop {
            let newline = pending
                .get(scanned..)
                .and_then(|rest| rest.find('\n'))
                .map(|index| scanned + index);
            if let Some(end) = newline {
                let rest = pending.split_off(end + 1);
                let mut line = std::mem::replace(&mut pending, rest);
                line.truncate(line.trim_end_matches(['\n', '\r']).len());
                return Some((Ok(line), (output, pending, 0)));
            }
            scanned = pending.len();
            match output.recv().await {
                Some(chunk) => pending.push_str(&chunk),
                // The process exited or the route closed: the stream ends.
                None if pending.is_empty() => return None,
                None => {
                    tracing::warn!(
                        "agent output ended without a final newline ({} bytes)",
                        pending.len()
                    );
                    let mut line = std::mem::take(&mut pending);
                    line.truncate(line.trim_end_matches('\r').len());
                    return Some((Ok(line), (output, pending, 0)));
                }
            }
        },
    )
}

#[cfg(test)]
mod tests {
    use futures::StreamExt;

    use super::*;

    /// Feeds `chunks` through [`split_lines`] and collects the lines.
    async fn lines_of(chunks: &[&str]) -> Vec<String> {
        let (tx, rx) = mpsc::unbounded_channel();
        for chunk in chunks {
            tx.send((*chunk).to_owned()).expect("receiver alive");
        }
        drop(tx);
        split_lines(rx)
            .map(|line| line.expect("lines never fail"))
            .collect()
            .await
    }

    #[tokio::test]
    async fn joins_a_line_split_across_chunks() {
        assert_eq!(lines_of(&["ab", "c\nd", "e\n"]).await, ["abc", "de"]);
    }

    #[tokio::test]
    async fn strips_crlf_split_across_chunks() {
        assert_eq!(lines_of(&["a\r", "\nb\r\n"]).await, ["a", "b"]);
    }

    #[tokio::test]
    async fn yields_a_partial_line_at_eof() {
        assert_eq!(lines_of(&["a\nlast", " bit"]).await, ["a", "last bit"]);
        assert!(lines_of(&[]).await.is_empty());
    }
}
