//! Shells in pseudo-terminals, hosted by the daemon like agents, for the
//! workbench's terminal panel (`docs/specs/M3-tasks.md` §5.1).

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use helm_protocol::core::{
    CoreEvent, RpcError, TerminalExit, TerminalOpened, TerminalOutput,
};
use helm_protocol::daemon::{
    Attach, Io, Kill, Launch, ProcessId, Release, Resize, Spawn, Write,
};
use tokio::sync::broadcast;

use crate::session::Sessions;

/// Every terminal the core opened, which alone clients may drive.
pub(crate) struct Terminals {
    sessions: Arc<Sessions>,
    events: broadcast::Sender<CoreEvent>,
    open: Arc<Mutex<HashSet<ProcessId>>>,
}

impl Terminals {
    /// Terminals run through the daemon `sessions` use, told through
    /// `events`.
    pub(crate) fn new(
        sessions: Arc<Sessions>,
        events: broadcast::Sender<CoreEvent>,
    ) -> Self {
        Self {
            sessions,
            events,
            open: Arc::default(),
        }
    }

    /// Locks the open set; a panic elsewhere must not wedge it.
    fn lock(
        open: &Mutex<HashSet<ProcessId>>,
    ) -> MutexGuard<'_, HashSet<ProcessId>> {
        open.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The process of `terminal_id`, if the core opened it and it runs;
    /// clients must not reach agent processes through these methods.
    fn known(&self, terminal_id: &str) -> Result<ProcessId, RpcError> {
        let id = ProcessId(terminal_id.to_owned());
        if Self::lock(&self.open).contains(&id) {
            Ok(id)
        } else {
            Err(RpcError::new(
                RpcError::NOT_FOUND,
                format!("terminal {terminal_id}"),
            ))
        }
    }

    /// Turns a daemon failure into the client's error.
    fn failed(what: &str, error: impl std::fmt::Display) -> RpcError {
        tracing::warn!("{} failed: {}", what, error);
        RpcError::new(RpcError::INTERNAL_ERROR, format!("{what}: {error}"))
    }

    /// `terminal.open`: the user's shell in `cwd`, its output forwarded
    /// to every client until it exits.
    pub(crate) async fn open(
        &self,
        cwd: &Path,
        cols: u16,
        rows: u16,
    ) -> Result<TerminalOpened, RpcError> {
        let daemon = self.sessions.daemon().await?;
        let client = daemon.client();
        let shell =
            std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_owned());
        let launch = Launch::builder()
            .command(shell.clone())
            .cwd(cwd)
            .env([("TERM".to_owned(), "xterm-256color".to_owned())].into())
            .owner("terminal")
            .build();
        let spawned = client
            .call(Spawn {
                launch,
                io: Io::Pty {
                    cols: cols.max(1),
                    rows: rows.max(1),
                },
            })
            .await
            .map_err(|error| Self::failed("starting a shell", error))?;
        let id = spawned.process_id;
        // Route first, then read what it printed before the route existed.
        let (mut output, mut exited) = daemon.route(id.clone(), u64::MAX);
        let attached = client
            .call(Attach {
                process_id: id.clone(),
            })
            .await
            .map_err(|error| Self::failed("attaching a shell", error))?;
        daemon.start_at(&id, attached.end_offset);
        Self::lock(&self.open).insert(id.clone());
        tracing::info!(
            "opened terminal {} running {} in {}",
            id,
            shell,
            cwd.display()
        );

        let events = self.events.clone();
        let open = Arc::clone(&self.open);
        let terminal_id = id.0.clone();
        if !attached.buffer.is_empty() {
            let _ = events.send(CoreEvent::TerminalOutput(TerminalOutput {
                terminal_id: terminal_id.clone(),
                data: attached.buffer,
            }));
        }
        tokio::spawn(async move {
            let status = loop {
                tokio::select! {
                    data = output.recv() => match data {
                        Some(data) => {
                            let _ = events.send(CoreEvent::TerminalOutput(
                                TerminalOutput { terminal_id: terminal_id.clone(), data },
                            ));
                        }
                        // The route closed: on an exit its status follows
                        // at once; on a lost daemon it never comes.
                        None => break (&mut exited).await.ok(),
                    },
                    status = &mut exited => break status.ok(),
                }
            };
            tracing::info!("terminal {} ended: {:?}", terminal_id, status);
            Self::lock(&open).remove(&ProcessId(terminal_id.clone()));
            if let Err(error) = client
                .call(Release {
                    process_id: ProcessId(terminal_id.clone()),
                })
                .await
            {
                tracing::warn!(
                    "releasing terminal {} failed: {}",
                    terminal_id,
                    error
                );
            }
            let _ = events.send(CoreEvent::TerminalExit(TerminalExit {
                terminal_id,
                code: status.and_then(|status| status.code),
            }));
        });
        Ok(TerminalOpened {
            terminal_id: id.0,
            cwd: cwd.to_string_lossy().into_owned(),
        })
    }

    /// `terminal.write`: keys or pasted text.
    pub(crate) async fn write(
        &self,
        terminal_id: &str,
        data: String,
    ) -> Result<(), RpcError> {
        let process_id = self.known(terminal_id)?;
        let client = self.sessions.daemon().await?.client();
        client
            .call(Write { process_id, data })
            .await
            .map_err(|error| Self::failed("writing to a terminal", error))?;
        Ok(())
    }

    /// `terminal.resize`.
    pub(crate) async fn resize(
        &self,
        terminal_id: &str,
        cols: u16,
        rows: u16,
    ) -> Result<(), RpcError> {
        let process_id = self.known(terminal_id)?;
        let client = self.sessions.daemon().await?.client();
        client
            .call(Resize {
                process_id,
                cols: cols.max(1),
                rows: rows.max(1),
            })
            .await
            .map_err(|error| Self::failed("resizing a terminal", error))?;
        Ok(())
    }

    /// `terminal.close`: ends the shell; its exit is told as usual.
    pub(crate) async fn close(
        &self,
        terminal_id: &str,
    ) -> Result<(), RpcError> {
        let process_id = self.known(terminal_id)?;
        tracing::info!("closing terminal {}", process_id);
        let client = self.sessions.daemon().await?.client();
        client
            .call(Kill {
                process_id,
                force: false,
            })
            .await
            .map_err(|error| Self::failed("closing a terminal", error))?;
        Ok(())
    }
}
