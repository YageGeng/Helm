//! Messages shared by Helm's processes: the daemon's NDJSON protocol, the
//! core's handshake and the files under `~/.helm` that point at them.

/// Declares a string id stored as TEXT and sent as a JSON string.
macro_rules! string_id {
    ($($(#[$doc:meta])* $name:ident),* $(,)?) => {$(
        $(#[$doc])*
        #[derive(
            Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord,
            serde::Serialize, serde::Deserialize,
        )]
        #[cfg_attr(feature = "sqlx", derive(sqlx::Type), sqlx(transparent))]
        #[serde(transparent)]
        pub struct $name(pub String);

        impl $name {
            /// A new random id.
            pub fn random() -> Self {
                Self(uuid::Uuid::new_v4().to_string())
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(&self.0)
            }
        }
    )*};
}

pub mod core;
pub mod daemon;
pub mod delegation;
pub mod discussion;
pub mod model;
pub mod profile;
pub mod schedule;
pub mod settings;
pub mod team;
pub mod todo;

use std::path::{Path, PathBuf};

/// Environment variable that moves Helm's home away from `~/.helm`.
pub const HOME_ENV: &str = "HELM_HOME";

/// Environment variable carrying a helm-mcp process's token: the
/// conversation it serves, signed by the core (`docs/specs/M5-agents.md`
/// §2.1).
pub const MCP_TOKEN_ENV: &str = "HELM_MCP_TOKEN";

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

    /// The key that signs helm-mcp tokens (mode 0600).
    pub fn mcp_key(&self) -> PathBuf {
        self.home.join("mcp.key")
    }

    /// Where handoff files go (`docs/specs/M5-accounts.md` §3.6).
    pub fn handoffs(&self) -> PathBuf {
        self.home.join("handoffs")
    }

    /// Helm's settings (`docs/specs/M5-settings.md` §3.1).
    pub fn config_file(&self) -> PathBuf {
        self.home.join("config.json")
    }
}
