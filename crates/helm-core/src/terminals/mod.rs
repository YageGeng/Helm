//! Shells in pseudo-terminals, hosted by the daemon like agents, for the
//! workbench's terminal panel (`docs/specs/M3-tasks.md` §5.1), and the
//! commands agents run through helm-mcp (`docs/specs/M5-agents.md` §2.3).

mod commands;

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use helm_protocol::core::{
    CoreEvent, RpcError, TerminalExit, TerminalOpened, TerminalOutput,
};
use helm_protocol::daemon::{
    Io, Kill, Launch, ProcessId, Resize, Spawn, Write,
};
use tokio::sync::{broadcast, oneshot};

use self::commands::{CommandLog, Kept};
use crate::session::Sessions;

/// Where a terminal's output goes: to the clients, which show the
/// shells they open, or to the log an agent reads its command through.
enum Sink {
    Clients(broadcast::Sender<CoreEvent>),
    Log(Arc<Mutex<CommandLog>>),
}

impl Sink {
    /// Takes what terminal `terminal_id` printed.
    fn output(&self, terminal_id: &str, data: String) {
        match self {
            Self::Clients(events) => {
                let _ =
                    events.send(CoreEvent::TerminalOutput(TerminalOutput {
                        terminal_id: terminal_id.to_owned(),
                        data,
                    }));
            }
            Self::Log(log) => Terminals::lock(log).push(&data),
        }
    }

    /// Notes that terminal `terminal_id` ended with `code`.
    fn exited(&self, terminal_id: String, code: Option<i32>) {
        match self {
            Self::Clients(events) => {
                let _ = events.send(CoreEvent::TerminalExit(TerminalExit {
                    terminal_id,
                    code,
                }));
            }
            Self::Log(log) => Terminals::lock(log).exited(code),
        }
    }
}

/// Every terminal the core opened, which alone clients may drive.
pub(crate) struct Terminals {
    sessions: Arc<Sessions>,
    events: broadcast::Sender<CoreEvent>,
    open: Arc<Mutex<HashSet<ProcessId>>>,
    /// The commands agents ran, newest last, for `terminal_read`.
    commands: Mutex<Vec<Kept>>,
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
            commands: Mutex::default(),
        }
    }

    /// Locks `held`; a panic elsewhere must not wedge it.
    fn lock<T>(held: &Mutex<T>) -> MutexGuard<'_, T> {
        held.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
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
        let shell =
            std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_owned());
        let launch = Launch::builder().command(shell).cwd(cwd).build();
        let (opened, _exit) = self.run(launch, cols, rows, None).await?;
        Ok(opened)
    }

    /// Runs `launch` in a terminal clients can drive like a shell (an
    /// account's login, `docs/specs/M5-accounts.md` §3.3); the receiver
    /// gets its exit code, `None` when killed or the daemon was lost.
    /// `log`, when given, keeps what it prints and how it ended.
    pub(crate) async fn run(
        &self,
        mut launch: Launch,
        cols: u16,
        rows: u16,
        log: Option<Arc<Mutex<CommandLog>>>,
    ) -> Result<(TerminalOpened, oneshot::Receiver<Option<i32>>), RpcError>
    {
        let daemon = self.sessions.daemon().await?;
        let client = daemon.client();
        launch
            .env
            .insert("TERM".to_owned(), "xterm-256color".to_owned());
        launch.owner = Some("terminal".to_owned());
        let command = launch.command.clone();
        let cwd = launch.cwd.clone();
        let spawned = client
            .call(Spawn {
                launch,
                io: Io::Pty {
                    cols: cols.max(1),
                    rows: rows.max(1),
                },
            })
            .await
            .map_err(|error| Self::failed("starting a terminal", error))?;
        let id = spawned.process_id;
        // Read what it printed before the route existed.
        let (attached, mut output, mut exited) = daemon
            .attach(&id)
            .await
            .map_err(|error| Self::failed("attaching a terminal", error))?;
        Self::lock(&self.open).insert(id.clone());
        tracing::info!(
            "opened terminal {} running {} in {}",
            id,
            command,
            cwd.display()
        );

        let sink =
            log.map_or_else(|| Sink::Clients(self.events.clone()), Sink::Log);
        let open = Arc::clone(&self.open);
        let terminal_id = id.0.clone();
        let (exit, exit_code) = oneshot::channel();
        if !attached.buffer.is_empty() {
            sink.output(&terminal_id, attached.buffer);
        }
        tokio::spawn(async move {
            let status = loop {
                tokio::select! {
                    data = output.recv() => match data {
                        Some(data) => sink.output(&terminal_id, data),
                        // The route closed: on an exit its status follows
                        // at once; on a lost daemon it never comes.
                        None => break (&mut exited).await.ok(),
                    },
                    status = &mut exited => break status.ok(),
                }
            };
            tracing::info!("terminal {} ended: {:?}", terminal_id, status);
            // The daemon link releases the exited process.
            Self::lock(&open).remove(&ProcessId(terminal_id.clone()));
            let code = status.and_then(|status| status.code);
            sink.exited(terminal_id, code);
            // Nobody waits for a plain shell's exit.
            let _ = exit.send(code);
        });
        Ok((
            TerminalOpened {
                terminal_id: id.0,
                cwd: cwd.to_string_lossy().into_owned(),
            },
            exit_code,
        ))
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
