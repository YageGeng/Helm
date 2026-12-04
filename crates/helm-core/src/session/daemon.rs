//! The core's one connection to the daemon, and the router that hands each
//! agent process's output to the session that owns it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use helm_client::DaemonClient;
use helm_protocol::HelmPaths;
use helm_protocol::daemon::{DaemonEvent, ExitStatus, ProcessId};
use tokio::sync::{mpsc, oneshot};

/// How long a daemon the core started may take to answer.
const START_TIMEOUT: Duration = Duration::from_secs(5);
/// Pause between attempts while a started daemon comes up.
const RETRY: Duration = Duration::from_millis(100);

/// Where one process's output goes.
struct Route {
    output: mpsc::UnboundedSender<String>,
    /// Output before this offset belongs to an earlier connection.
    from_offset: u64,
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

    /// Delivers one daemon event to its route.
    fn deliver(&self, event: DaemonEvent) {
        match event {
            DaemonEvent::Output {
                process_id,
                offset,
                data,
            } => {
                let mut routes = self.lock();
                let gone = routes.get(&process_id).is_some_and(|route| {
                    offset >= route.from_offset
                        && route.output.send(data).is_err()
                });
                if gone {
                    // The session dropped its transport: stop routing.
                    routes.remove(&process_id);
                }
            }
            DaemonEvent::Exit { process_id, status } => {
                tracing::info!("process {} exited: {:?}", process_id, status);
                if let Some(mut route) = self.lock().remove(&process_id)
                    && let Some(exited) = route.exited.take()
                {
                    let _ = exited.send(status);
                }
            }
            // shortcut: agent stderr is dropped; surface it in the
            // session's error once agents fail in ways worth showing.
            DaemonEvent::Stderr { .. } => {}
        }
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
        let routes = Arc::new(Routes::default());
        let loop_routes = Arc::clone(&routes);
        tokio::spawn(async move {
            let mut events = events;
            while let Some(event) = events.recv().await {
                loop_routes.deliver(event);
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
        Ok(Self {
            client: Arc::new(client),
            routes,
        })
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
    fn helm_binary() -> PathBuf {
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

    /// Starts routing `process_id`'s output from `from_offset` on. The
    /// receivers get its output lines' text and its exit.
    pub(crate) fn route(
        &self,
        process_id: ProcessId,
        from_offset: u64,
    ) -> (
        mpsc::UnboundedReceiver<String>,
        oneshot::Receiver<ExitStatus>,
    ) {
        let (output, output_rx) = mpsc::unbounded_channel();
        let (exited, exited_rx) = oneshot::channel();
        self.routes.lock().insert(
            process_id,
            Route {
                output,
                from_offset,
                exited: Some(exited),
            },
        );
        (output_rx, exited_rx)
    }

    /// Moves where `process_id`'s routed output starts (after an attach).
    pub(crate) fn start_at(&self, process_id: &ProcessId, offset: u64) {
        if let Some(route) = self.routes.lock().get_mut(process_id) {
            route.from_offset = offset;
        }
    }
}
