//! Messages shared by Helm's processes: the daemon's NDJSON protocol, the
//! core's handshake and the files under `~/.helm` that point at them.

pub mod core;
pub mod daemon;
pub mod model;

use std::path::{Path, PathBuf};

/// Environment variable that moves Helm's home away from `~/.helm`.
pub const HOME_ENV: &str = "HELM_HOME";

/// Where Helm keeps its sockets, endpoint files and data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelmPaths {
    home: PathBuf,
}

impl HelmPaths {
    /// Uses `dir` as Helm's home.
    pub fn new(home: impl Into<PathBuf>) -> Self {
        Self { home: home.into() }
    }

    /// Resolves the home from `HELM_HOME`, else `~/.helm`; `None` when
    /// neither the variable nor the user's home directory is known.
    pub fn from_env() -> Option<Self> {
        match std::env::var_os(HOME_ENV) {
            Some(home) if !home.is_empty() => Some(Self::new(home)),
            _ => std::env::home_dir().map(|home| Self::new(home.join(".helm"))),
        }
    }

    /// Helm's home directory.
    pub fn home(&self) -> &Path {
        &self.home
    }

    /// Unix socket the daemon listens on.
    pub fn daemon_socket(&self) -> PathBuf {
        self.home.join("daemon.sock")
    }

    /// File the core writes its port and token to.
    pub fn core_file(&self) -> PathBuf {
        self.home.join("core.json")
    }

    /// The SQLite database.
    pub fn database(&self) -> PathBuf {
        self.home.join("helm.db")
    }

    /// Where tasks' worktrees go.
    pub fn worktrees(&self) -> PathBuf {
        self.home.join("worktrees")
    }

    /// Where accounts' configuration directories go, one folder per
    /// agent (`docs/specs/M5-accounts.md` §3.1).
    pub fn accounts_dir(&self) -> PathBuf {
        self.home.join("accounts")
    }

    /// Where images sent with messages are kept.
    pub fn attachments(&self) -> PathBuf {
        self.home.join("attachments")
    }

    /// Where handoff files go (`docs/specs/M5-accounts.md` §3.6).
    pub fn handoffs(&self) -> PathBuf {
        self.home.join("handoffs")
    }
}
