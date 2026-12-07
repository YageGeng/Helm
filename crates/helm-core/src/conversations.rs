//! Archiving conversations (`docs/specs/M5-settings.md` §3.3): by hand,
//! back again, deleting archived ones, and the loop that archives quiet
//! ones once the settings ask for it.

use std::sync::Arc;
use std::time::Duration;

use helm_protocol::core::{Ack, CoreEvent, RpcError};
use helm_protocol::model::{Conversation, ConversationId};
use helm_store::{Store, now_ms};
use tokio::sync::broadcast;

use crate::session::Sessions;
use crate::settings::SettingsFile;

/// How often quiet conversations are looked for.
const ARCHIVE_EVERY: Duration = Duration::from_secs(60 * 60);

/// A day in milliseconds.
const DAY_MS: i64 = 24 * 60 * 60 * 1000;

/// Every archiving operation, with what they share.
#[derive(typed_builder::TypedBuilder)]
pub(crate) struct Conversations {
    store: Store,
    events: broadcast::Sender<CoreEvent>,
    /// Stops the agents of archived conversations.
    sessions: Arc<Sessions>,
    /// How many quiet days archive a conversation.
    settings: Arc<SettingsFile>,
}

impl Conversations {
    /// Tells clients `conversation` changed and returns it.
    fn changed(&self, conversation: Conversation) -> Conversation {
        let _ = self
            .events
            .send(CoreEvent::ConversationChanged(conversation.clone()));
        conversation
    }

    /// The conversation `id`, refused while its agent is in a turn.
    async fn idle(
        &self,
        id: &ConversationId,
    ) -> Result<Conversation, RpcError> {
        let conversation = self.store.existing_conversation(id).await?;
        if conversation.status.is_busy() {
            tracing::info!("refused changing busy conversation {}", id);
            return Err(RpcError::refused("agent 还在工作，回合结束后再试"));
        }
        Ok(conversation)
    }

    /// `conversation.archive`: out of the sidebar, its agent stopped.
    pub(crate) async fn archive(
        &self,
        id: ConversationId,
    ) -> Result<Conversation, RpcError> {
        self.idle(&id).await?;
        self.sessions.stop(&id).await;
        let archived = self.store.set_conversation_archived(&id, true).await?;
        Ok(self.changed(archived))
    }

    /// `conversation.unarchive`: back in the sidebar.
    pub(crate) async fn unarchive(
        &self,
        id: ConversationId,
    ) -> Result<Conversation, RpcError> {
        let back = self.store.set_conversation_archived(&id, false).await?;
        Ok(self.changed(back))
    }

    /// `conversation.list_archived`.
    pub(crate) async fn list_archived(
        &self,
    ) -> Result<Vec<Conversation>, RpcError> {
        Ok(self.store.list_archived_conversations().await?)
    }

    /// `conversation.delete`: only an archived conversation goes, so one
    /// in use is never lost by a stray click.
    pub(crate) async fn delete(
        &self,
        id: ConversationId,
    ) -> Result<Ack, RpcError> {
        let conversation = self.idle(&id).await?;
        if conversation.archived_at.is_none() {
            tracing::info!("refused deleting unarchived conversation {}", id);
            return Err(RpcError::refused("先归档，再删除"));
        }
        for deleted in self.store.delete_conversation(&id).await? {
            self.sessions.stop(&deleted).await;
        }
        Ok(Ack {})
    }

    /// Archives the conversations quiet for the days the settings give;
    /// nothing when auto-archiving is off.
    async fn archive_quiet(&self) {
        let Some(days) = self.settings.current().await.chat.auto_archive_days
        else {
            return;
        };
        let before = now_ms() - i64::from(days) * DAY_MS;
        let ids = match self.store.archive_stale_conversations(before).await {
            Ok(ids) => ids,
            Err(error) => {
                tracing::error!("auto-archiving failed: {}", error);
                return;
            }
        };
        for id in ids {
            tracing::info!("auto-archived {} after {} quiet days", id, days);
            self.sessions.stop(&id).await;
            match self.store.existing_conversation(&id).await {
                Ok(archived) => {
                    self.changed(archived);
                }
                Err(error) => tracing::warn!(
                    "reading auto-archived {} failed: {}",
                    id,
                    error
                ),
            }
        }
    }

    /// Archives quiet conversations at start, every
    /// [`ARCHIVE_EVERY`] and whenever the settings change, until aborted.
    pub(crate) fn start(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        let mut events = self.events.subscribe();
        tokio::spawn(async move {
            let mut every = tokio::time::interval(ARCHIVE_EVERY);
            loop {
                tokio::select! {
                    _ = every.tick() => {}
                    event = events.recv() => match event {
                        Ok(CoreEvent::SettingsChanged(_))
                        | Err(broadcast::error::RecvError::Lagged(_)) => {}
                        Ok(_) => continue,
                        Err(broadcast::error::RecvError::Closed) => return,
                    },
                }
                self.archive_quiet().await;
            }
        })
    }
}
