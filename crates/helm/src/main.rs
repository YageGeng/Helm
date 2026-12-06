//! The `helm` binary: one executable, one process role per subcommand.
//!
//! ```bash
//! helm daemon   # host agents and terminals on ~/.helm/daemon.sock
//! helm core     # serve clients on 127.0.0.1, endpoint in ~/.helm/core.json
//! helm mcp      # serve one conversation's tools over stdio (agents start it)
//! ```

use anyhow::{Context, bail};
use helm_core::{CoreError, CoreServer};
use helm_daemon::{ServeError, Server};
use helm_mcp::HelmTools;
use helm_protocol::{HelmPaths, MCP_TOKEN_ENV};
use helm_store::Store;
use tokio::signal::unix::{SignalKind, signal};

/// Resolves when the process is asked to stop (SIGTERM or Ctrl-C).
async fn terminated() {
    match signal(SignalKind::terminate()) {
        Ok(mut terminate) => {
            tokio::select! {
                _ = terminate.recv() => {}
                _ = tokio::signal::ctrl_c() => {}
            }
        }
        Err(error) => {
            tracing::warn!(
                "cannot watch SIGTERM, only Ctrl-C stops: {}",
                error
            );
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let command = std::env::args().nth(1);
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".into()),
        )
        // stdout carries `helm mcp`'s protocol; logs go beside it.
        .with_writer(std::io::stderr)
        .init();
    let paths = HelmPaths::from_env()
        .context("cannot find a home directory; set HELM_HOME")?;
    let version = env!("CARGO_PKG_VERSION");
    match command.as_deref() {
        Some("daemon") => {
            let server =
                match Server::bind(&paths.daemon_socket(), version).await {
                    // One daemon is enough: the running one keeps serving.
                    Err(ServeError::AlreadyRunning(_)) => return Ok(()),
                    other => other?,
                };
            server.run(terminated()).await;
            Ok(())
        }
        Some("core") => {
            let server = match CoreServer::bind(&paths, version).await {
                // One core is enough: the running one keeps serving.
                Err(CoreError::AlreadyRunning(_)) => return Ok(()),
                other => other?,
            };
            let store = Store::open(&paths.database())
                .await
                .context("cannot open the database")?;
            server.run(store, terminated()).await;
            Ok(())
        }
        Some("mcp") => {
            let token = std::env::var(MCP_TOKEN_ENV)
                .with_context(|| format!("{MCP_TOKEN_ENV} is not set"))?;
            HelmTools::new(paths, token).await.serve_stdio().await?;
            Ok(())
        }
        other => {
            bail!(
                "unknown command {other:?}; usage: helm daemon | helm core | helm mcp"
            )
        }
    }
}
