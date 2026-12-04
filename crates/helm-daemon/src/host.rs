//! The process table: starts processes, buffers their output and reports
//! what happens to them as [`DaemonEvent`]s.

use std::collections::HashMap;
use std::io::{Read, Write as _};
use std::os::unix::process::ExitStatusExt;
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use helm_protocol::daemon::{
    Ack, Attach, Attached, DaemonError, DaemonErrorCode, DaemonEvent,
    ExitStatus, Io, IoKind, Kill, Launch, List, ProcessId, ProcessInfo,
    ProcessList, Release, Resize, Spawn, Spawned, Write,
};
use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use rustix::process::{Pid, Signal, kill_process_group};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::sync::{broadcast, mpsc};
use typed_builder::TypedBuilder;

use crate::output::{OutputBuffer, Utf8Joiner};

/// Terminal scrollback kept for a reattaching UI to repaint; not history.
const PTY_SCROLLBACK_BYTES: usize = 512 * 1024;
/// Pipe output kept so the core can replay an agent's ACP lines.
const PIPE_OUTPUT_BYTES: usize = 8 * 1024 * 1024;
/// Pipe stderr kept for error reports.
const PIPE_STDERR_BYTES: usize = 64 * 1024;
/// How long a process may ignore SIGTERM before it gets SIGKILL.
const KILL_GRACE: Duration = Duration::from_secs(2);
/// How long an exited terminal's reader may take to drain before the exit
/// is reported anyway.
const PTY_DRAIN_WAIT: Duration = Duration::from_millis(200);
/// Size of one read from a process.
const READ_CHUNK: usize = 64 * 1024;
/// Events a slow client may fall behind before it is disconnected.
pub(crate) const EVENT_BACKLOG: usize = 4096;

/// Which output stream a chunk came from.
#[derive(Clone, Copy)]
enum Stream {
    Stdout,
    Stderr,
}

/// One hosted process.
#[derive(TypedBuilder)]
struct Hosted {
    io: IoKind,
    owner: Option<String>,
    #[builder(default)]
    exit: Option<ExitStatus>,
    /// Process group to signal; the process leads its own group.
    pid: Option<i32>,
    stdout: OutputBuffer,
    stderr: Option<OutputBuffer>,
    /// Feeds the process's stdin or terminal.
    input: mpsc::UnboundedSender<Vec<u8>>,
    /// The terminal's master side, for resizing.
    #[builder(default)]
    master: Option<Box<dyn MasterPty + Send>>,
}

impl Hosted {
    /// What a client sees of this process.
    fn info(&self, process_id: &ProcessId) -> ProcessInfo {
        ProcessInfo::builder()
            .process_id(process_id.clone())
            .io(self.io)
            .owner(self.owner.clone())
            .exit(self.exit)
            .build()
    }
}

/// State shared by the host and the tasks reading its processes.
struct HostState {
    processes: Mutex<HashMap<ProcessId, Hosted>>,
    events: broadcast::Sender<DaemonEvent>,
}

impl HostState {
    /// Locks the table; a panic elsewhere must not take the daemon down.
    fn table(&self) -> MutexGuard<'_, HashMap<ProcessId, Hosted>> {
        self.processes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Buffers a chunk of output and announces it. The event is sent under
    /// the lock, so an `attach` sees either all of it or none of it.
    fn record_output(
        &self,
        process_id: &ProcessId,
        stream: Stream,
        text: &str,
    ) {
        if text.is_empty() {
            return;
        }
        let mut table = self.table();
        let Some(hosted) = table.get_mut(process_id) else {
            return;
        };
        let event = match stream {
            Stream::Stdout => DaemonEvent::Output {
                process_id: process_id.clone(),
                offset: hosted.stdout.append(text),
                data: text.to_owned(),
            },
            Stream::Stderr => {
                if let Some(stderr) = hosted.stderr.as_mut() {
                    stderr.append(text);
                }
                DaemonEvent::Stderr {
                    process_id: process_id.clone(),
                    data: text.to_owned(),
                }
            }
        };
        // No client connected is fine: the buffer keeps the output.
        let _ = self.events.send(event);
    }

    /// Records how a process ended and announces it.
    fn record_exit(&self, process_id: &ProcessId, status: ExitStatus) {
        tracing::info!(
            "process {} exited with code {:?} signal {:?}",
            process_id,
            status.code,
            status.signal
        );
        let mut table = self.table();
        if let Some(hosted) = table.get_mut(process_id) {
            hosted.exit = Some(status);
        }
        let _ = self.events.send(DaemonEvent::Exit {
            process_id: process_id.clone(),
            status,
        });
    }

    /// Sends SIGKILL to the group `pid` of `process_id` if the process is
    /// still running a grace period after `gentle`.
    fn kill_if_running(
        &self,
        process_id: &ProcessId,
        pid: i32,
        gentle: Signal,
    ) {
        let running = self
            .table()
            .get(process_id)
            .is_some_and(|hosted| hosted.exit.is_none());
        if running {
            tracing::warn!(
                "process {} ignored {:?} for {:?}, sending SIGKILL",
                process_id,
                gentle,
                KILL_GRACE
            );
            signal_group(pid, Signal::KILL);
        }
    }

    /// Reads one pipe until it closes, recording what it carries.
    async fn pump(
        &self,
        process_id: &ProcessId,
        stream: Stream,
        mut pipe: impl AsyncRead + Unpin,
    ) {
        let mut joiner = Utf8Joiner::default();
        let mut chunk = vec![0u8; READ_CHUNK];
        loop {
            match pipe.read(&mut chunk).await {
                Ok(0) => break,
                Ok(len) => {
                    self.record_output(
                        process_id,
                        stream,
                        &joiner.push(chunk.get(..len).unwrap_or_default()),
                    );
                }
                Err(error) => {
                    tracing::warn!(
                        "reading process {} failed: {}",
                        process_id,
                        error
                    );
                    break;
                }
            }
        }
    }
}

/// Starts and tracks every process the daemon hosts.
pub struct ProcessHost {
    state: Arc<HostState>,
}

impl Default for ProcessHost {
    fn default() -> Self {
        let (events, _) = broadcast::channel(EVENT_BACKLOG);
        Self {
            state: Arc::new(HostState {
                processes: Mutex::new(HashMap::new()),
                events,
            }),
        }
    }
}

impl ProcessHost {
    /// Subscribes to every process's events.
    pub fn subscribe(&self) -> broadcast::Receiver<DaemonEvent> {
        self.state.events.subscribe()
    }

    /// Starts a process behind pipes or a pseudo-terminal.
    pub fn spawn(&self, spawn: Spawn) -> Result<Spawned, DaemonError> {
        let process_id = ProcessId(uuid::Uuid::new_v4().to_string());
        let env_names: Vec<&String> = spawn.launch.env.keys().collect();
        tracing::info!(
            "spawning process {} ({:?}) for {:?}: {} {:?} in {}, env {:?}",
            process_id,
            IoKind::from(spawn.io),
            spawn.launch.owner,
            spawn.launch.command,
            spawn.launch.args,
            spawn.launch.cwd.display(),
            env_names
        );
        let result = match spawn.io {
            Io::Pipe => self.spawn_pipe(&process_id, spawn.launch),
            Io::Pty { cols, rows } => {
                self.spawn_pty(&process_id, spawn.launch, cols, rows)
            }
        };
        if let Err(error) = &result {
            tracing::error!(
                "spawning process {} failed: {}",
                process_id,
                error
            );
        }
        result.map(|()| Spawned { process_id })
    }

    /// Starts a process with piped stdin, stdout and stderr.
    fn spawn_pipe(
        &self,
        process_id: &ProcessId,
        launch: Launch,
    ) -> Result<(), DaemonError> {
        let mut command = tokio::process::Command::new(&launch.command);
        command
            .args(&launch.args)
            .current_dir(&launch.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // Its own group, so a kill reaches the children it starts.
            .process_group(0)
            .kill_on_drop(false);
        for name in &launch.unset_env {
            command.env_remove(name);
        }
        command.envs(&launch.env);
        let mut child = command.spawn().map_err(|error| {
            DaemonError::new(DaemonErrorCode::SpawnFailed, error.to_string())
        })?;
        let (Some(mut stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(DaemonError::new(
                DaemonErrorCode::SpawnFailed,
                "child pipes were not captured",
            ));
        };
        let (input, mut input_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        self.state.table().insert(
            process_id.clone(),
            Hosted::builder()
                .io(IoKind::Pipe)
                .owner(launch.owner)
                .pid(child.id().and_then(|pid| i32::try_from(pid).ok()))
                .stdout(OutputBuffer::new(PIPE_OUTPUT_BYTES))
                .stderr(Some(OutputBuffer::new(PIPE_STDERR_BYTES)))
                .input(input)
                .build(),
        );

        let writer_id = process_id.clone();
        tokio::spawn(async move {
            while let Some(data) = input_rx.recv().await {
                let written = match stdin.write_all(&data).await {
                    Ok(()) => stdin.flush().await,
                    Err(error) => Err(error),
                };
                if let Err(error) = written {
                    tracing::warn!(
                        "writing to process {} failed: {}",
                        writer_id,
                        error
                    );
                    break;
                }
            }
        });

        let state = Arc::clone(&self.state);
        let process_id = process_id.clone();
        tokio::spawn(async move {
            // Drain both pipes before reporting the exit, so the exit event
            // comes after the last output.
            // shortcut: a grandchild holding the pipes open delays the exit
            // event until it closes them; track the child alone if agents
            // ever leave daemons behind.
            tokio::join!(
                state.pump(&process_id, Stream::Stdout, stdout),
                state.pump(&process_id, Stream::Stderr, stderr),
            );
            let status = match child.wait().await {
                Ok(status) => ExitStatus {
                    code: status.code(),
                    signal: status.signal(),
                },
                Err(error) => {
                    tracing::error!(
                        "waiting for process {} failed: {}",
                        process_id,
                        error
                    );
                    ExitStatus {
                        code: None,
                        signal: None,
                    }
                }
            };
            state.record_exit(&process_id, status);
        });
        Ok(())
    }

    /// Starts a process in a new pseudo-terminal of `cols` × `rows`.
    fn spawn_pty(
        &self,
        process_id: &ProcessId,
        launch: Launch,
        cols: u16,
        rows: u16,
    ) -> Result<(), DaemonError> {
        /// Wraps a portable-pty failure as `spawn_failed`.
        fn spawn_failed(error: impl std::fmt::Display) -> DaemonError {
            DaemonError::new(DaemonErrorCode::SpawnFailed, error.to_string())
        }
        let pair = native_pty_system()
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(spawn_failed)?;
        let mut command = CommandBuilder::new(&launch.command);
        command.args(&launch.args);
        command.cwd(&launch.cwd);
        for name in &launch.unset_env {
            command.env_remove(name);
        }
        for (name, value) in &launch.env {
            command.env(name, value);
        }
        let mut child =
            pair.slave.spawn_command(command).map_err(spawn_failed)?;
        // Only the child may hold the slave, or reads never see its end.
        drop(pair.slave);
        let ends = pair
            .master
            .try_clone_reader()
            .and_then(|reader| Ok((reader, pair.master.take_writer()?)));
        let (mut reader, mut writer) = match ends {
            Ok(ends) => ends,
            Err(error) => {
                // Nothing would ever track the child: do not orphan it.
                tracing::warn!(
                    "killing terminal {} whose master failed: {}",
                    process_id,
                    error
                );
                let _ = child.kill();
                let _ = child.wait();
                return Err(spawn_failed(error));
            }
        };

        let (input, mut input_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        self.state.table().insert(
            process_id.clone(),
            Hosted::builder()
                .io(IoKind::Pty)
                .owner(launch.owner)
                .pid(child.process_id().and_then(|pid| i32::try_from(pid).ok()))
                .stdout(OutputBuffer::new(PTY_SCROLLBACK_BYTES))
                .stderr(None)
                .input(input)
                .master(Some(pair.master))
                .build(),
        );

        let writer_id = process_id.clone();
        tokio::task::spawn_blocking(move || {
            while let Some(data) = input_rx.blocking_recv() {
                if let Err(error) =
                    writer.write_all(&data).and_then(|()| writer.flush())
                {
                    tracing::warn!(
                        "writing to terminal {} failed: {}",
                        writer_id,
                        error
                    );
                    break;
                }
            }
        });

        // Closed (by dropping its sender) once the reader has drained the
        // terminal.
        let (drained, reader_done) = std::sync::mpsc::channel::<()>();
        let state = Arc::clone(&self.state);
        let reader_id = process_id.clone();
        // Terminal reads block, so the reader gets its own thread.
        tokio::task::spawn_blocking(move || {
            let _drained = drained;
            let mut joiner = Utf8Joiner::default();
            let mut chunk = vec![0u8; READ_CHUNK];
            // A closed terminal reads as EOF or EIO; both end the loop.
            while let Ok(len @ 1..) = reader.read(&mut chunk) {
                state.record_output(
                    &reader_id,
                    Stream::Stdout,
                    &joiner.push(chunk.get(..len).unwrap_or_default()),
                );
            }
        });

        let state = Arc::clone(&self.state);
        let process_id = process_id.clone();
        // The exit is recorded when the child ends, not when the terminal
        // closes: a background job may hold the terminal open for good.
        tokio::task::spawn_blocking(move || {
            let status = match child.wait() {
                // shortcut: portable-pty names the signal but not its
                // number, so a killed terminal reports neither; parse the
                // name if the UI ever needs it.
                Ok(status) if status.signal().is_none() => ExitStatus {
                    code: i32::try_from(status.exit_code()).ok(),
                    signal: None,
                },
                Ok(_) => ExitStatus {
                    code: None,
                    signal: None,
                },
                Err(error) => {
                    tracing::error!(
                        "waiting for terminal {} failed: {}",
                        process_id,
                        error
                    );
                    ExitStatus {
                        code: None,
                        signal: None,
                    }
                }
            };
            // Give the reader a moment to drain, so the exit usually
            // follows the last output.
            if reader_done.recv_timeout(PTY_DRAIN_WAIT)
                == Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            {
                tracing::info!(
                    "terminal {} still open after its process exited",
                    process_id
                );
            }
            state.record_exit(&process_id, status);
        });
        Ok(())
    }

    /// Runs `f` on a hosted process, or fails with `process_not_found`.
    fn with_process<T>(
        &self,
        process_id: &ProcessId,
        f: impl FnOnce(&mut Hosted) -> Result<T, DaemonError>,
    ) -> Result<T, DaemonError> {
        let mut table = self.state.table();
        match table.get_mut(process_id) {
            Some(hosted) => f(hosted),
            None => Err(DaemonError::new(
                DaemonErrorCode::ProcessNotFound,
                process_id.to_string(),
            )),
        }
    }

    /// Sends input to a process; input to an exited one is dropped.
    pub fn write(&self, write: Write) -> Result<Ack, DaemonError> {
        self.with_process(&write.process_id, |hosted| {
            if hosted.exit.is_none() {
                // The writer task is gone only once the process is.
                let _ = hosted.input.send(write.data.into_bytes());
            }
            Ok(Ack {})
        })
    }

    /// Resizes a process's terminal.
    pub fn resize(&self, resize: Resize) -> Result<Ack, DaemonError> {
        self.with_process(&resize.process_id, |hosted| {
            let Some(master) = hosted.master.as_ref() else {
                return Err(DaemonError::new(
                    DaemonErrorCode::NotPty,
                    resize.process_id.to_string(),
                ));
            };
            if hosted.exit.is_none() {
                master
                    .resize(PtySize {
                        rows: resize.rows,
                        cols: resize.cols,
                        pixel_width: 0,
                        pixel_height: 0,
                    })
                    .map_err(|error| {
                        DaemonError::new(DaemonErrorCode::Io, error.to_string())
                    })?;
            }
            Ok(Ack {})
        })
    }

    /// Stops a process: SIGTERM (SIGHUP for a terminal), then SIGKILL if
    /// it is still there after the grace period; `force` sends SIGKILL at
    /// once.
    pub fn kill(&self, kill: Kill) -> Result<Ack, DaemonError> {
        let running = self.with_process(&kill.process_id, |hosted| {
            Ok(hosted
                .exit
                .is_none()
                .then_some(hosted.pid)
                .flatten()
                .map(|pid| (pid, hosted.io)))
        })?;
        let Some((pid, io)) = running else {
            return Ok(Ack {});
        };
        tracing::info!(
            "killing process {} (force {})",
            kill.process_id,
            kill.force
        );
        if kill.force {
            signal_group(pid, Signal::KILL);
            return Ok(Ack {});
        }
        // A closed terminal hangs up: interactive shells ignore SIGTERM.
        let gentle = match io {
            IoKind::Pty => Signal::HUP,
            IoKind::Pipe => Signal::TERM,
        };
        signal_group(pid, gentle);
        let state = Arc::clone(&self.state);
        tokio::spawn(async move {
            tokio::time::sleep(KILL_GRACE).await;
            state.kill_if_running(&kill.process_id, pid, gentle);
        });
        Ok(Ack {})
    }

    /// Returns a process and its buffered output.
    pub fn attach(&self, attach: Attach) -> Result<Attached, DaemonError> {
        self.with_process(&attach.process_id, |hosted| {
            let (buffer, buffer_start, end_offset) = hosted.stdout.snapshot();
            Ok(Attached::builder()
                .info(hosted.info(&attach.process_id))
                .buffer(buffer)
                .buffer_start(buffer_start)
                .end_offset(end_offset)
                .stderr(
                    hosted.stderr.as_ref().map(|stderr| stderr.snapshot().0),
                )
                .build())
        })
    }

    /// Lists every hosted process.
    pub fn list(&self, _list: List) -> ProcessList {
        let table = self.state.table();
        ProcessList {
            processes: table
                .iter()
                .map(|(process_id, hosted)| hosted.info(process_id))
                .collect(),
        }
    }

    /// Forgets an exited process.
    pub fn release(&self, release: Release) -> Result<Ack, DaemonError> {
        let mut table = self.state.table();
        match table.get(&release.process_id) {
            None => Err(DaemonError::new(
                DaemonErrorCode::ProcessNotFound,
                release.process_id.to_string(),
            )),
            Some(hosted) if hosted.exit.is_none() => Err(DaemonError::new(
                DaemonErrorCode::ProcessRunning,
                release.process_id.to_string(),
            )),
            Some(_) => {
                table.remove(&release.process_id);
                Ok(Ack {})
            }
        }
    }

    /// Sends SIGTERM to every running process, for daemon shutdown.
    pub fn terminate_all(&self) {
        self.terminate();
    }

    /// Sends SIGTERM to every running process, then SIGKILL to those still
    /// running after the grace period; for daemon shutdown.
    pub async fn shutdown(&self) {
        let terminated = self.terminate();
        if terminated.is_empty() {
            return;
        }
        tokio::time::sleep(KILL_GRACE).await;
        for (process_id, pid) in &terminated {
            self.state.kill_if_running(process_id, *pid, Signal::TERM);
        }
    }

    /// Sends SIGTERM to every running process and returns those signalled.
    fn terminate(&self) -> Vec<(ProcessId, i32)> {
        let table = self.state.table();
        let mut terminated = Vec::new();
        for (process_id, hosted) in table.iter() {
            if let (None, Some(pid)) = (hosted.exit, hosted.pid) {
                tracing::info!(
                    "terminating process {} on shutdown",
                    process_id
                );
                signal_group(pid, Signal::TERM);
                terminated.push((process_id.clone(), pid));
            }
        }
        terminated
    }
}

/// Signals a process group; a group that is already gone is not an error.
fn signal_group(pid: i32, signal: Signal) {
    let Some(pid) = Pid::from_raw(pid) else {
        return;
    };
    if let Err(error) = kill_process_group(pid, signal)
        && error != rustix::io::Errno::SRCH
    {
        tracing::warn!(
            "signalling process group {} failed: {}",
            pid.as_raw_nonzero(),
            error
        );
    }
}
