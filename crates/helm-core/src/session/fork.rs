//! Forking a chat at an earlier user message (`docs/specs/M5-accounts.md`
//! §5.2): the agent forks its session at the point before the message,
//! and a new conversation holds the history up to there, so the user can
//! send the message again, changed. ACP cannot rewrite a session in place,
//! so this is Helm's 回退.

use std::sync::Arc;

use helm_protocol::core::{CoreEvent, ForkConversation, RpcError};
use helm_protocol::model::{ChatContent, Conversation, ConversationId};
use tokio::sync::oneshot;

use super::{SessionCommand, Sessions};

impl Sessions {
    /// `conversation.fork`: a new conversation of the same agent, project
    /// and account whose history is this one's before user message `seq`.
    pub(crate) async fn fork(
        self: &Arc<Self>,
        fork: ForkConversation,
    ) -> Result<Conversation, RpcError> {
        let id = &fork.conversation_id;
        let from = self.idle_chat(id, "fork").await?;
        // Only the message forked at is read, however long the chat.
        let target = self
            .store
            .chat_items_after(id, fork.seq.saturating_sub(1), 1)
            .await?
            .into_iter()
            .next()
            .filter(|item| item.seq == fork.seq);
        let Some(target) = target else {
            tracing::warn!("{} has no item {} to fork at", id, fork.seq);
            return Err(RpcError::new(
                RpcError::NOT_FOUND,
                format!("chat item {} of {id}", fork.seq),
            ));
        };
        let Ok(ChatContent::UserMessage { fork_cursor, .. }) =
            ChatContent::try_from(&target)
        else {
            return Err(RpcError::new(
                RpcError::INVALID_PARAMS,
                "only a message of the user can be forked at",
            ));
        };
        let session = match fork_cursor {
            Some(cursor) => Some(self.fork_session(id, cursor).await?),
            // Before the chat's first item the agent has nothing to keep.
            None if self
                .store
                .chat_items_before(id, fork.seq, 1)
                .await?
                .is_empty() =>
            {
                None
            }
            None => {
                tracing::warn!("{} has no fork point at {}", id, fork.seq);
                return Err(RpcError::new(
                    RpcError::INVALID_PARAMS,
                    "the agent named no fork point before this message",
                ));
            }
        };
        let to = self
            .store
            .fork_conversation(&from, fork.seq, session.as_deref())
            .await?;
        let _ = self.events.send(CoreEvent::ConversationChanged(to.clone()));
        Ok(to)
    }

    /// Forks `id`'s agent session at `cursor`, starting the session if
    /// needed, then stops its agent: the agent keeps the new session busy
    /// until it exits, and the fork's own agent must load it.
    async fn fork_session(
        self: &Arc<Self>,
        id: &ConversationId,
        cursor: String,
    ) -> Result<String, RpcError> {
        let (reply, answer) = oneshot::channel();
        let command = SessionCommand::Fork { cursor, reply };
        if self.command(id, true, command).await.is_err() {
            return Err(Self::session_gone());
        }
        let forked = answer.await.map_err(|_closed| Self::session_gone())??;
        // The new session stays locked until this agent exits: the fork's
        // first message must not reach a fresh agent before then.
        self.stop(id).await;
        self.agent_gone(id).await;
        Ok(forked)
    }
}
