//! Conversations: chats, task runs and discussions with an agent.

use sqlx::types::Json;

use crate::{Store, StoreError, logged, now_ms};
use helm_protocol::model::{
    Conversation, ConversationId, ConversationStatus, NewConversation,
    ProjectId,
};

impl Store {
    /// Starts a conversation.
    pub async fn create_conversation(
        &self,
        new: NewConversation,
    ) -> Result<Conversation, StoreError> {
        let now = now_ms();
        let conversation: Conversation = logged(
            "creating a conversation",
            sqlx::query_as(
                "INSERT INTO conversations
                     (id, kind, project_id, agent_id, parent_id, title,
                      options, created_at, updated_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
                 RETURNING *",
            )
            .bind(ConversationId::random())
            .bind(new.kind)
            .bind(&new.project_id)
            .bind(&new.agent_id)
            .bind(&new.parent_id)
            .bind(&new.title)
            .bind(Json(&new.options))
            .bind(now)
            .bind(now)
            .fetch_one(&self.pool)
            .await,
        )?;
        tracing::info!(
            "created {:?} conversation {} with {} in project {:?}",
            conversation.kind,
            conversation.id,
            conversation.agent_id,
            conversation.project_id
        );
        Ok(conversation)
    }

    /// One conversation, if it exists.
    pub async fn conversation(
        &self,
        id: &ConversationId,
    ) -> Result<Option<Conversation>, StoreError> {
        logged(
            "reading a conversation",
            sqlx::query_as("SELECT * FROM conversations WHERE id = ?")
                .bind(id)
                .fetch_optional(&self.pool)
                .await,
        )
    }

    /// Active (not archived) conversations of a project, or of no project
    /// for `None`: pinned first, then most recently changed.
    pub async fn list_conversations(
        &self,
        project_id: Option<&ProjectId>,
    ) -> Result<Vec<Conversation>, StoreError> {
        logged(
            "listing conversations",
            sqlx::query_as(
                "SELECT * FROM conversations
                 WHERE project_id IS ? AND archived_at IS NULL
                 ORDER BY pinned DESC, updated_at DESC",
            )
            .bind(project_id)
            .fetch_all(&self.pool)
            .await,
        )
    }

    /// Runs one `UPDATE conversations SET <assignments>, updated_at = now
    /// WHERE id = ?`, binding `value` first; fails when no row matched.
    async fn update_conversation<'q, T>(
        &self,
        id: &ConversationId,
        assignments: &'static str,
        value: T,
    ) -> Result<(), StoreError>
    where
        T: 'q
            + sqlx::Encode<'q, sqlx::Sqlite>
            + sqlx::Type<sqlx::Sqlite>
            + Send,
    {
        let sql = format!(
            "UPDATE conversations SET {assignments}, updated_at = ? WHERE id = ?"
        );
        let result = logged(
            "updating a conversation",
            // `assignments` is always a literal from this file.
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(value)
                .bind(now_ms())
                .bind(id)
                .execute(&self.pool)
                .await,
        )?;
        if result.rows_affected() == 0 {
            tracing::warn!("conversation {} not found for an update", id);
            return Err(StoreError::NotFound(format!("conversation {id}")));
        }
        Ok(())
    }

    /// Records where a conversation stands.
    pub async fn set_conversation_status(
        &self,
        id: &ConversationId,
        status: ConversationStatus,
    ) -> Result<(), StoreError> {
        tracing::info!("conversation {} is now {:?}", id, status);
        self.update_conversation(id, "status = ?", status).await
    }

    /// Sets every running or waiting conversation back to idle and returns
    /// them: their turns died with the core that ran them.
    pub async fn interrupt_active_conversations(
        &self,
    ) -> Result<Vec<ConversationId>, StoreError> {
        let ids: Vec<ConversationId> = logged(
            "interrupting active conversations",
            sqlx::query_scalar(
                "UPDATE conversations SET status = 'idle', updated_at = ?
                 WHERE status IN ('running', 'waiting')
                 RETURNING id",
            )
            .bind(now_ms())
            .fetch_all(&self.pool)
            .await,
        )?;
        if !ids.is_empty() {
            tracing::info!("interrupted {} active conversations", ids.len());
        }
        Ok(ids)
    }

    /// Records the agent's ACP session for later `session/load`.
    pub async fn set_acp_session(
        &self,
        id: &ConversationId,
        session_id: &str,
    ) -> Result<(), StoreError> {
        self.update_conversation(
            id,
            "acp_session_id = ?",
            session_id.to_owned(),
        )
        .await
    }

    /// Keeps `value` for the agent setting `key` in the conversation's
    /// `options`, leaving its other settings as they are.
    pub async fn set_conversation_option(
        &self,
        id: &ConversationId,
        key: &str,
        value: &str,
    ) -> Result<(), StoreError> {
        let conversation = self.conversation(id).await?.ok_or_else(|| {
            StoreError::NotFound(format!("conversation {id}"))
        })?;
        let mut options = match conversation.options {
            serde_json::Value::Object(options) => options,
            _ => serde_json::Map::new(),
        };
        options.insert(key.to_owned(), value.into());
        tracing::info!("conversation {} sets {} to {}", id, key, value);
        self.update_conversation(
            id,
            "options = ?",
            serde_json::Value::Object(options).to_string(),
        )
        .await
    }

    /// Records where a conversation's agent works: its worktree (`None`
    /// once removed) and branch.
    pub async fn set_conversation_worktree(
        &self,
        id: &ConversationId,
        worktree: Option<&str>,
        branch: &str,
    ) -> Result<(), StoreError> {
        tracing::info!(
            "conversation {} works in {:?} on branch {}",
            id,
            worktree,
            branch
        );
        self.update_conversation(
            id,
            "worktree = ?",
            worktree.map(str::to_owned),
        )
        .await?;
        self.update_conversation(id, "branch = ?", branch.to_owned())
            .await
    }

    /// Renames a conversation.
    pub async fn rename_conversation(
        &self,
        id: &ConversationId,
        title: &str,
    ) -> Result<(), StoreError> {
        self.update_conversation(id, "title = ?", title.to_owned())
            .await
    }

    /// Pins or unpins a conversation.
    pub async fn pin_conversation(
        &self,
        id: &ConversationId,
        pinned: bool,
    ) -> Result<(), StoreError> {
        self.update_conversation(id, "pinned = ?", pinned).await
    }

    /// Archives a conversation, or restores it with `false`.
    pub async fn archive_conversation(
        &self,
        id: &ConversationId,
        archived: bool,
    ) -> Result<(), StoreError> {
        tracing::info!("conversation {} archived: {}", id, archived);
        self.update_conversation(id, "archived_at = ?", archived.then(now_ms))
            .await
    }
}
