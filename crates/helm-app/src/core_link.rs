//! The app's link to the core: starts `helm core` when none answers and
//! connects to it over its WebSocket.
//!
//! The WebSocket runs on a small tokio runtime of its own; the UI awaits
//! [`CoreClient::call`] on nsh's executor, since it waits only on tokio
//! channels.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use helm_client::{CoreClient, CoreClientError};
use helm_protocol::HelmPaths;
use helm_protocol::core::{ClientKind, CoreEndpoint, RpcNotification};
use tokio::sync::mpsc;

/// How long a core the app started may take to answer.
const START_TIMEOUT: Duration = Duration::from_secs(5);
/// Pause between attempts while a started core comes up.
const RETRY: Duration = Duration::from_millis(100);

/// Why the app could not reach a core.
#[derive(Debug, thiserror::Error)]
pub(crate) enum LinkError {
    /// No home directory and no `HELM_HOME`.
    #[error("cannot find a home directory; set HELM_HOME")]
    NoHome,
    /// The runtime or the `helm core` process could not start.
    #[error("cannot start the core: {0}")]
    Start(#[from] std::io::Error),
    /// A started core never answered.
    #[error("the core did not answer within {0:?}: {1}")]
    Timeout(Duration, String),
    /// The link task ended without an answer.
    #[error("the core link task failed: {0}")]
    Task(#[from] tokio::task::JoinError),
}

/// A connected client and the core's notifications to it.
pub(crate) type Connected =
    (CoreClient, mpsc::UnboundedReceiver<RpcNotification>);

/// Owns the runtime the core connection runs on.
#[derive(Clone)]
pub(crate) struct CoreLink {
    runtime: Arc<tokio::runtime::Runtime>,
    paths: HelmPaths,
}

impl CoreLink {
    /// Starts the link's runtime for the Helm home in the environment.
    pub(crate) fn new() -> Result<Self, LinkError> {
        let paths = HelmPaths::from_env().ok_or(LinkError::NoHome)?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("helm-core-link")
            .enable_all()
            .build()?;
        Ok(Self {
            runtime: Arc::new(runtime),
            paths,
        })
    }

    /// Connects to the running core, starting one first when none answers.
    pub(crate) async fn connect(&self) -> Result<Connected, LinkError> {
        let link = self.clone();
        self.runtime
            .spawn(async move { link.reach().await })
            .await?
    }

    /// Runs on the link's runtime: connects, or starts a core and retries
    /// until it answers.
    async fn reach(&self) -> Result<Connected, LinkError> {
        if let Ok(client) = self.try_connect().await {
            return Ok(client);
        }
        let helm = Self::helm_binary();
        tracing::info!("no core answers, starting {}", helm.display());
        Self::start_core(&helm)?;

        let deadline = tokio::time::Instant::now() + START_TIMEOUT;
        loop {
            tokio::time::sleep(RETRY).await;
            match self.try_connect().await {
                Ok(client) => return Ok(client),
                Err(error) if tokio::time::Instant::now() >= deadline => {
                    tracing::error!(
                        "the started core never answered: {}",
                        error
                    );
                    return Err(LinkError::Timeout(START_TIMEOUT, error));
                }
                Err(_) => {}
            }
        }
    }

    /// One attempt: read `core.json` and connect with its token.
    async fn try_connect(&self) -> Result<Connected, String> {
        let file = self.paths.core_file();
        let bytes = std::fs::read(&file)
            .map_err(|error| format!("{}: {error}", file.display()))?;
        let endpoint: CoreEndpoint = serde_json::from_slice(&bytes)
            .map_err(|error| format!("{}: {error}", file.display()))?;
        CoreClient::connect(&endpoint, ClientKind::Desktop)
            .await
            .map_err(|error: CoreClientError| error.to_string())
    }

    /// `helm` next to the app's own executable, else `helm` on `PATH`.
    fn helm_binary() -> PathBuf {
        std::env::current_exe()
            .ok()
            .and_then(|exe| Some(exe.parent()?.join("helm")))
            .filter(|sibling| sibling.is_file())
            .unwrap_or_else(|| PathBuf::from("helm"))
    }

    /// Starts `helm core` in its own process group, so it outlives the app
    /// and a Ctrl-C in the app's terminal.
    fn start_core(helm: &Path) -> std::io::Result<()> {
        use std::os::unix::process::CommandExt;

        Command::new(helm)
            .arg("core")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .inspect_err(|error| {
                tracing::error!(
                    "starting {} failed: {}",
                    helm.display(),
                    error
                );
            })?;
        Ok(())
    }
}
