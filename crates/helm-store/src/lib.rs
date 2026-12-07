//! Helm's SQLite store (ROADMAP §3.2): only what has to be queried,
//! filtered or joined. M1 holds projects, conversations and the chat item
//! log.

mod account;
mod agent_call;
mod chat_item;
mod conversation;
mod discussion;
mod profile;
mod project;
mod schedule;
mod task;
mod team;
mod todo;
mod usage;

use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sqlx::SqlitePool;
use sqlx::sqlite::{
    SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions,
    SqliteSynchronous,
};

pub use helm_protocol::model::{
    Account, AccountId, ChatItem, Conversation, ConversationId,
    ConversationKind, ConversationStatus, NewChatItem, NewConversation,
    NewProject, Project, ProjectId,
};

/// How long a write waits for another connection's lock before failing.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Why a store operation failed.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// SQLite or the connection pool failed.
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),
    /// The schema could not be brought up to date.
    #[error("migration failed: {0}")]
    Migrate(#[from] sqlx::migrate::MigrateError),
    /// No row has this id.
    #[error("{0} not found")]
    NotFound(String),
    /// A path that is not valid UTF-8 cannot be stored.
    #[error("path is not valid UTF-8: {0}")]
    InvalidPath(String),
}

impl From<StoreError> for helm_protocol::core::RpcError {
    fn from(error: StoreError) -> Self {
        let code = match error {
            StoreError::NotFound(_) => Self::NOT_FOUND,
            StoreError::InvalidPath(_) => Self::INVALID_PARAMS,
            StoreError::Database(_) | StoreError::Migrate(_) => {
                Self::INTERNAL_ERROR
            }
        };
        Self::new(code, error.to_string())
    }
}

/// The current time in Unix milliseconds, as every timestamp is stored.
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or_default()
}

/// Logs a failed query before it is returned.
fn logged<T>(
    what: &str,
    result: Result<T, sqlx::Error>,
) -> Result<T, StoreError> {
    result.map_err(|error| {
        tracing::error!("{} failed: {}", what, error);
        StoreError::from(error)
    })
}

/// Handle to the database; cheap to clone, every clone shares the pool.
#[derive(Clone)]
pub struct Store {
    pool: SqlitePool,
}

impl Store {
    /// Opens (creating when missing) the database at `path` in WAL mode
    /// and applies pending migrations.
    pub async fn open(path: &Path) -> Result<Self, StoreError> {
        tracing::info!("opening store at {}", path.display());
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .foreign_keys(true)
            .busy_timeout(BUSY_TIMEOUT);
        let pool = logged(
            "opening the store",
            SqlitePoolOptions::new().connect_with(options).await,
        )?;
        sqlx::migrate!("./migrations")
            .run(&pool)
            .await
            .inspect_err(|error| {
                tracing::error!("migrating the store failed: {}", error);
            })?;
        tracing::info!("store ready at {}", path.display());
        Ok(Self { pool })
    }

    /// Closes every connection, checkpointing the WAL.
    pub async fn close(self) {
        self.pool.close().await;
    }
}
