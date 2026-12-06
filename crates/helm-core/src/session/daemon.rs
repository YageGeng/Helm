//! The core's one connection to the daemon, and the router that hands each
//! agent process's output to the session that owns it.

use std::collections::HashMap;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use helm_client::DaemonClient;
use helm_protocol::HelmPaths;
use helm_protocol::daemon::{
    Attach, Attached, DaemonEvent, ExitStatus, ProcessId, Release,
};
use tokio::sync::{mpsc, oneshot};

/// How long a daemon the core started may take to answer.
const START_TIMEOUT: Duration = Duration::from_secs(5);
/// Pause between attempts while a started daemon comes up.
const RETRY: Duration = Duration::from_millis(100);

/// Where one process's output goes.
struct Route {
    output: mpsc::UnboundedSender<String>,
    /// Output before this offset belongs to an earlier connection;
    /// `u64::MAX` until the attach tells where it starts.
    from_offset: u64,
    /// Output that came before the attach answered, by offset.
    early: Vec<(u64, String)>,
    /// An exit that came before the attach answered.
    early_exit: Option<ExitStatus>,
    /// Fired when the process exits.
    exited: Option<oneshot::Sender<ExitStatus>>,
}

/// Routes by process; shared with the event loop.
#[derive(Default)]
struct Routes(Mutex<HashMap<ProcessId, Route>>);

impl Routes {
    /// Locks the table; a panic elsewhere must not wedge routing.
    fn lock(&self) -> MutexGuard<'_, HashMap<ProcessId, Route>> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Delivers one daemon event to its route; the process to release
    /// when it exited and nothing more will be read of it.
    fn deliver(&self, event: DaemonEvent) -> Option<ProcessId> {
        match event {
            DaemonEvent::Output {
                process_id,
                offset,
                data,
            } => {
                let mut routes = self.lock();
                let route = routes.get_mut(&process_id)?;
                if route.from_offset == u64::MAX {
                    route.early.push((offset, data));
                } else if offset >= route.from_offset
                    && route.output.send(data).is_err()
                {
                    // The session dropped its transport: stop routing.
                    routes.remove(&process_id);
                }
                None
            }
            DaemonEvent::Exit { process_id, status } => {
                tracing::info!("process {} exited: {:?}", process_id, status);
                let mut routes = self.lock();
                if let Some(route) = routes.get_mut(&process_id)
                    && route.from_offset == u64::MAX
                {
                    // Its attach is in flight: the attach fires it.
                    route.early_exit = Some(status);
                    return None;
                }
                if let Some(mut route) = routes.remove(&process_id)
                    && let Some(exited) = route.exited.take()
                {
                    let _ = exited.send(status);
                }
                Some(process_id)
            }
            // shortcut: agent stderr is dropped; surface it in the
            // session's error once agents fail in ways worth showing.
            DaemonEvent::Stderr { .. } => None,
        }
    }

    /// Starts `process_id`'s route at `offset` once its attach answered:
    /// sends the output that came meanwhile from there on, and fires its
    /// exit if it already exited (`exit`, or an exit event meanwhile).
    /// Whether it exited.
    fn start_at(
        &self,
        process_id: &ProcessId,
        offset: u64,
        exit: Option<ExitStatus>,
    ) -> bool {
        let mut routes = self.lock();
        let Some(route) = routes.get_mut(process_id) else {
            return false;
        };
        route.from_offset = offset;
        for (at, data) in route.early.drain(..) {
            if at >= offset {
                let _ = route.output.send(data);
            }
        }
        let Some(status) = route.early_exit.take().or(exit) else {
            return false;
        };
        tracing::info!("process {} had exited by its attach", process_id);
        if let Some(mut route) = routes.remove(process_id)
            && let Some(exited) = route.exited.take()
        {
            let _ = exited.send(status);
        }
        true
    }
}

/// A connected daemon and the routes of the processes sessions run in it.
#[derive(Clone)]
pub(crate) struct DaemonLink {
    client: Arc<DaemonClient>,
    routes: Arc<Routes>,
}

impl DaemonLink {
    /// Connects to the daemon of `paths`, starting `helm daemon` first
    /// when none answers.
    pub(crate) async fn connect(paths: &HelmPaths) -> Result<Self, String> {
        let socket = paths.daemon_socket();
        let (client, events) = match DaemonClient::connect(&socket).await {
            Ok(connected) => connected,
            Err(_) => Self::start_and_connect(&socket).await?,
        };
        tracing::info!("core connected to daemon {}", client.daemon().version);
        let client = Arc::new(client);
        let routes = Arc::new(Routes::default());
        let loop_routes = Arc::clone(&routes);
        let loop_client = Arc::clone(&client);
        tokio::spawn(async move {
            let mut events = events;
            while let Some(event) = events.recv().await {
                if let Some(exited) = loop_routes.deliver(event) {
                    Self::release(&loop_client, exited);
                }
            }
            // Only this loop holding the routes means the core dropped the
            // link on purpose (it is stopping).
            if Arc::strong_count(&loop_routes) == 1 {
                tracing::info!("daemon connection closed");
            } else {
                // shortcut: sessions end and the core stays without a
                // daemon until it restarts; reconnect here once that matters.
                tracing::error!(
                    "lost the daemon connection; agent sessions end"
                );
            }
            loop_routes.lock().clear();
        });
        Ok(Self { client, routes })
    }

    /// Lets the daemon forget exited `process_id`; the core read all of it.
    fn release(client: &Arc<DaemonClient>, process_id: ProcessId) {
        let client = Arc::clone(client);
        // Aside, so the event loop never waits on a reply.
        tokio::spawn(async move {
            match client
                .call(Release {
                    process_id: process_id.clone(),
                })
                .await
            {
                Ok(_) => tracing::info!("released process {}", process_id),
                Err(error) => tracing::warn!(
                    "releasing process {} failed: {}",
                    process_id,
                    error
                ),
            }
        });
    }

    /// Starts `helm daemon` and retries until it answers.
    async fn start_and_connect(
        socket: &Path,
    ) -> Result<(DaemonClient, mpsc::UnboundedReceiver<DaemonEvent>), String>
    {
        let helm = Self::helm_binary();
        tracing::info!("no daemon answers, starting {} daemon", helm.display());
        Command::new(&helm)
            .arg("daemon")
            // Its own process group: a Ctrl-C on the core must not reach
            // the daemon and the agents it hosts.
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| {
                tracing::error!(
                    "starting {} failed: {}",
                    helm.display(),
                    error
                );
                format!("cannot start {} daemon: {error}", helm.display())
            })?;
        let deadline = tokio::time::Instant::now() + START_TIMEOUT;
        loop {
            tokio::time::sleep(RETRY).await;
            match DaemonClient::connect(socket).await {
                Ok(connected) => return Ok(connected),
                Err(error) if tokio::time::Instant::now() >= deadline => {
                    tracing::error!(
                        "the started daemon never answered: {}",
                        error
                    );
                    return Err(format!("the daemon did not answer: {error}"));
                }
                Err(_) => {}
            }
        }
    }

    /// This executable when it is `helm`, else `helm` next to it, else
    /// `helm` on `PATH`.
    pub(crate) fn helm_binary() -> PathBuf {
        let exe = std::env::current_exe().ok();
        let sibling = exe
            .as_ref()
            .and_then(|exe| Some(exe.parent()?.join("helm")));
        exe.filter(|exe| exe.file_name().is_some_and(|name| name == "helm"))
            .or(sibling.filter(|sibling| sibling.is_file()))
            .unwrap_or_else(|| PathBuf::from("helm"))
    }

    /// The daemon client.
    pub(crate) fn client(&self) -> Arc<DaemonClient> {
        Arc::clone(&self.client)
    }

    /// Attaches to `process_id` and routes its output after the attach's
    /// buffer, with nothing lost in between. The receivers get its output
    /// text and its exit, fired at once when it had already exited.
    pub(crate) async fn attach(
        &self,
        process_id: &ProcessId,
    ) -> Result<
        (
            Attached,
            mpsc::UnboundedReceiver<String>,
            oneshot::Receiver<ExitStatus>,
        ),
        String,
    > {
        let (output, output_rx) = mpsc::unbounded_channel();
        let (exited, exited_rx) = oneshot::channel();
        // Route first, holding what arrives until the attach says where
        // its buffer ends.
        self.routes.lock().insert(
            process_id.clone(),
            Route {
                output,
                from_offset: u64::MAX,
                early: Vec::new(),
                early_exit: None,
                exited: Some(exited),
            },
        );
        let attached = match self
            .client
            .call(Attach {
                process_id: process_id.clone(),
            })
            .await
        {
            Ok(attached) => attached,
            Err(error) => {
                self.routes.lock().remove(process_id);
                tracing::warn!("attaching {} failed: {}", process_id, error);
                return Err(format!("cannot attach {process_id}: {error}"));
            }
        };
        if self.routes.start_at(
            process_id,
            attached.end_offset,
            attached.info.exit,
        ) {
            Self::release(&self.client, process_id.clone());
        }
        Ok((attached, output_rx, exited_rx))
    }
}
