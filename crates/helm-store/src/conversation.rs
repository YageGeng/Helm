//! Conversations: chats, task runs and discussions with an agent.

use sqlx::types::Json;

use crate::{Store, StoreError, logged, now_ms};
use helm_protocol::model::{
    AccountId, Conversation, ConversationId, ConversationStatus,
    NewConversation, ProjectId,
};

impl Store {
    /// Starts a conversation.
    pub async fn create_conversation(
        &self,
        new: NewConversation,
    ) -> Result<Conversation, StoreError> {
        Self::insert_conversation(&self.pool, new, None).await
    }

    /// Inserts a conversation through `executor` (the pool or a
    /// transaction), working in `worktree` on `branch` when given.
    pub(crate) async fn insert_conversation<'e>(
        executor: impl sqlx::SqliteExecutor<'e>,
        new: NewConversation,
        worktree: Option<(&str, &str)>,
    ) -> Result<Conversation, StoreError> {
        let now = now_ms();
        let conversation: Conversation = logged(
            "creating a conversation",
            sqlx::query_as(
                "INSERT INTO conversations
                     (id, kind, project_id, agent_id, parent_id, title,
                      options, worktree, branch, profile_id, created_at,
                      updated_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                 RETURNING *",
            )
            .bind(ConversationId::random())
            .bind(new.kind)
            .bind(&new.project_id)
            .bind(&new.agent_id)
            .bind(&new.parent_id)
            .bind(&new.title)
            .bind(Json(&new.options))
            .bind(worktree.map(|(path, _)| path))
            .bind(worktree.map(|(_, branch)| branch))
            .bind(&new.profile_id)
            .bind(now)
            .bind(now)
            .fetch_one(executor)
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

    /// The conversation `id`, or [`StoreError::NotFound`] when there is
    /// none.
    pub async fn existing_conversation(
        &self,
        id: &ConversationId,
    ) -> Result<Conversation, StoreError> {
        self.conversation(id)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("conversation {id}")))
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

    /// Sets the account a conversation's agent runs as; `None` is the
    /// user's own login.
    pub async fn set_conversation_account(
        &self,
        id: &ConversationId,
        account_id: Option<&AccountId>,
        pinned: bool,
    ) -> Result<(), StoreError> {
        tracing::info!(
            "conversation {} runs as account {:?} (chosen by the user: {})",
            id,
            account_id,
            pinned
        );
        let result = logged(
            "setting a conversation's account",
            sqlx::query(
                "UPDATE conversations
                 SET account_id = ?, account_pinned = ?, updated_at = ?
                 WHERE id = ?",
            )
            .bind(account_id)
            .bind(pinned)
            .bind(now_ms())
            .bind(id)
            .execute(&self.pool)
            .await,
        )?;
        if result.rows_affected() == 0 {
            tracing::warn!("conversation {} not found to set its account", id);
            return Err(StoreError::NotFound(format!("conversation {id}")));
        }
        Ok(())
    }

    /// Forks `from` before item `before_seq` in one transaction: a chat
    /// of the same agent, project, options and account, in agent session
    /// `session` when given, holding `from`'s items before that seq with
    /// their numbers. Nothing is kept when a step fails.
    pub async fn fork_conversation(
        &self,
        from: &Conversation,
        before_seq: i64,
        session: Option<&str>,
    ) -> Result<Conversation, StoreError> {
        let mut transaction =
            logged("starting a fork", self.pool.begin().await)?;
        let mut new = NewConversation::builder()
            .kind(from.kind)
            .agent_id(from.agent_id.clone())
            .title(from.title.clone())
            .options(from.options.clone())
            .build();
        new.project_id = from.project_id.clone();
        let created =
            Self::insert_conversation(&mut *transaction, new, None).await?;
        let to: Conversation = logged(
            "forking a conversation",
            sqlx::query_as(
                "UPDATE conversations
                 SET acp_session_id = ?, account_id = ?, account_pinned = ?
                 WHERE id = ? RETURNING *",
            )
            .bind(session)
            .bind(&from.account_id)
            .bind(from.account_pinned)
            .bind(&created.id)
            .fetch_one(&mut *transaction)
            .await,
        )?;
        let copied = logged(
            "copying chat items",
            sqlx::query(
                "INSERT INTO chat_items
                     (conversation_id, seq, turn_id, kind, payload, created_at)
                 SELECT ?, seq, turn_id, kind, payload, created_at
                 FROM chat_items WHERE conversation_id = ? AND seq < ?",
            )
            .bind(&to.id)
            .bind(&from.id)
            .bind(before_seq)
            .execute(&mut *transaction)
            .await,
        )?
        .rows_affected();
        logged("committing a fork", transaction.commit().await)?;
        tracing::info!(
            "forked {} before {} into {} with {} items",
            from.id,
            before_seq,
            to.id,
            copied
        );
        Ok(to)
    }

    /// Names an untitled conversation `title`; whether it was untitled.
    /// One statement, so a title the user set meanwhile is never replaced.
    pub async fn name_conversation(
        &self,
        id: &ConversationId,
        title: &str,
    ) -> Result<bool, StoreError> {
        let result = logged(
            "naming a conversation",
            sqlx::query(
                "UPDATE conversations SET title = ?, updated_at = ?
                 WHERE id = ? AND title = ''",
            )
            .bind(title)
            .bind(now_ms())
            .bind(id)
            .execute(&self.pool)
            .await,
        )?;
        let named = result.rows_affected() > 0;
        if named {
            tracing::info!(
                "conversation {} is named after its first message",
                id
            );
        }
        Ok(named)
    }

    /// Marks whether a conversation has a turn no client showed yet, and
    /// returns it. Its place in the list stays: `updated_at` is left alone.
    pub async fn set_conversation_unread(
        &self,
        id: &ConversationId,
        unread: bool,
    ) -> Result<Conversation, StoreError> {
        let marked: Option<Conversation> = logged(
            "marking a conversation read or unread",
            sqlx::query_as(
                "UPDATE conversations SET unread = ? WHERE id = ? RETURNING *",
            )
            .bind(unread)
            .bind(id)
            .fetch_optional(&self.pool)
            .await,
        )?;
        let Some(marked) = marked else {
            tracing::warn!("conversation {} not found to mark unread", id);
            return Err(StoreError::NotFound(format!("conversation {id}")));
        };
        tracing::debug!("conversation {} unread: {}", id, unread);
        Ok(marked)
    }

    /// The messages a conversation has waiting, as last kept; a row that
    /// no longer reads as `T` is a decode error.
    pub async fn conversation_queue<T>(
        &self,
        id: &ConversationId,
    ) -> Result<Option<T>, StoreError>
    where
        T: serde::de::DeserializeOwned + Send + Unpin + 'static,
    {
        let entries: Option<Json<T>> = logged(
            "reading a conversation's queue",
            sqlx::query_scalar(
                "SELECT entries FROM conversation_queues
                 WHERE conversation_id = ?",
            )
            .bind(id)
            .fetch_optional(&self.pool)
            .await,
        )?;
        Ok(entries.map(|Json(entries)| entries))
    }

    /// Keeps the messages a conversation has waiting, stored as JSON;
    /// `None` drops them.
    pub async fn set_conversation_queue<T>(
        &self,
        id: &ConversationId,
        entries: Option<&T>,
    ) -> Result<(), StoreError>
    where
        T: serde::Serialize + Sync,
    {
        let query = match entries {
            Some(entries) => sqlx::query(
                "INSERT INTO conversation_queues (conversation_id, entries)
                 VALUES (?, ?)
                 ON CONFLICT (conversation_id)
                 DO UPDATE SET entries = excluded.entries",
            )
            .bind(id)
            .bind(Json(entries)),
            None => sqlx::query(
                "DELETE FROM conversation_queues WHERE conversation_id = ?",
            )
            .bind(id),
        };
        logged(
            "keeping a conversation's queue",
            query.execute(&self.pool).await,
        )?;
        Ok(())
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

    /// Archives a conversation (`true`) or brings it back, and returns it.
    pub async fn set_conversation_archived(
        &self,
        id: &ConversationId,
        archived: bool,
    ) -> Result<Conversation, StoreError> {
        tracing::info!("conversation {} archived: {}", id, archived);
        self.update_conversation(id, "archived_at = ?", archived.then(now_ms))
            .await?;
        self.existing_conversation(id).await
    }

    /// Archived conversations, newest archived first.
    pub async fn list_archived_conversations(
        &self,
    ) -> Result<Vec<Conversation>, StoreError> {
        logged(
            "listing archived conversations",
            sqlx::query_as(
                "SELECT * FROM conversations WHERE archived_at IS NOT NULL
                 ORDER BY archived_at DESC",
            )
            .fetch_all(&self.pool)
            .await,
        )
    }

    /// Deletes a conversation with everything said in it, and with the
    /// conversations it started (delegations, team members, speakers) all
    /// the way down, which would otherwise surface on their own; returns
    /// every one deleted.
    pub async fn delete_conversation(
        &self,
        id: &ConversationId,
    ) -> Result<Vec<ConversationId>, StoreError> {
        let deleted: Vec<ConversationId> = logged(
            "deleting a conversation",
            sqlx::query_scalar(
                "WITH RECURSIVE tree(id) AS (
                     SELECT id FROM conversations WHERE id = ?
                     UNION ALL
                     SELECT c.id FROM conversations c
                     JOIN tree ON c.parent_id = tree.id
                 )
                 DELETE FROM conversations WHERE id IN (SELECT id FROM tree)
                 RETURNING id",
            )
            .bind(id)
            .fetch_all(&self.pool)
            .await,
        )?;
        if deleted.is_empty() {
            tracing::warn!("conversation {} not found for deleting", id);
            return Err(StoreError::NotFound(format!("conversation {id}")));
        }
        tracing::info!(
            "deleted conversation {} with {} it started",
            id,
            deleted.len() - 1
        );
        Ok(deleted)
    }

    /// Archives every conversation whose last message (or start, with
    /// none) is older than `before`, and returns them. Kept: busy ones,
    /// pinned ones, and task runs or conversations a task points at.
    pub async fn archive_stale_conversations(
        &self,
        before: i64,
    ) -> Result<Vec<ConversationId>, StoreError> {
        let ids: Vec<ConversationId> = logged(
            "archiving stale conversations",
            sqlx::query_scalar(
                "UPDATE conversations SET archived_at = ?
                 WHERE archived_at IS NULL AND pinned = 0
                   AND status IN ('idle', 'failed') AND kind != 'task'
                   AND NOT EXISTS (SELECT 1 FROM tasks
                                   WHERE tasks.conversation_id = conversations.id)
                   AND COALESCE((SELECT created_at FROM chat_items
                                 WHERE conversation_id = conversations.id
                                 ORDER BY seq DESC LIMIT 1),
                                created_at) < ?
                 RETURNING id",
            )
            .bind(now_ms())
            .bind(before)
            .fetch_all(&self.pool)
            .await,
        )?;
        if !ids.is_empty() {
            tracing::info!("archived {} stale conversations", ids.len());
        }
        Ok(ids)
    }
}
