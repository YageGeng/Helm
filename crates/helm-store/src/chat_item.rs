//! The chat item log: every message, tool call, plan, permission request
//! and turn end of a conversation, one row each, in order.

use sqlx::types::Json;

use crate::{Store, StoreError, logged, now_ms};
use helm_protocol::model::{ChatItem, ConversationId, NewChatItem};

impl Store {
    /// Appends an item at the next `seq` and marks the conversation as
    /// changed.
    pub async fn append_chat_item(
        &self,
        conversation_id: &ConversationId,
        new: NewChatItem,
    ) -> Result<ChatItem, StoreError> {
        let now = now_ms();
        let mut transaction =
            logged("starting an append", self.pool.begin().await)?;
        // One statement picks the next seq and inserts, so concurrent
        // appends cannot take the same number.
        let item: ChatItem = logged(
            "appending a chat item",
            sqlx::query_as(
                "INSERT INTO chat_items
                     (conversation_id, seq, turn_id, kind, payload, created_at)
                 SELECT ?, COALESCE(MAX(seq), 0) + 1, ?, ?, ?, ?
                 FROM chat_items WHERE conversation_id = ?
                 RETURNING *",
            )
            .bind(conversation_id)
            .bind(&new.turn_id)
            .bind(&new.kind)
            .bind(Json(&new.payload))
            .bind(now)
            .bind(conversation_id)
            .fetch_one(&mut *transaction)
            .await,
        )?;
        logged(
            "touching the conversation",
            sqlx::query("UPDATE conversations SET updated_at = ? WHERE id = ?")
                .bind(now)
                .bind(conversation_id)
                .execute(&mut *transaction)
                .await,
        )?;
        logged("committing an append", transaction.commit().await)?;
        Ok(item)
    }

    /// Replaces an item's payload in place (a growing message, a tool
    /// call's progress, a permission's answer); its `seq` stays.
    pub async fn update_chat_item(
        &self,
        conversation_id: &ConversationId,
        seq: i64,
        payload: &serde_json::Value,
    ) -> Result<ChatItem, StoreError> {
        let item: Option<ChatItem> = logged(
            "updating a chat item",
            sqlx::query_as(
                "UPDATE chat_items SET payload = ?
                 WHERE conversation_id = ? AND seq = ?
                 RETURNING *",
            )
            .bind(Json(payload))
            .bind(conversation_id)
            .bind(seq)
            .fetch_optional(&self.pool)
            .await,
        )?;
        item.ok_or_else(|| {
            tracing::warn!(
                "chat item {} of {} not found",
                seq,
                conversation_id
            );
            StoreError::NotFound(format!(
                "chat item {seq} of {conversation_id}"
            ))
        })
    }

    /// Up to `limit` items after `after_seq`, oldest first: what a client
    /// holding everything up to `after_seq` is missing.
    pub async fn chat_items_after(
        &self,
        conversation_id: &ConversationId,
        after_seq: i64,
        limit: u32,
    ) -> Result<Vec<ChatItem>, StoreError> {
        logged(
            "reading chat items",
            sqlx::query_as(
                "SELECT * FROM chat_items
                 WHERE conversation_id = ? AND seq > ?
                 ORDER BY seq LIMIT ?",
            )
            .bind(conversation_id)
            .bind(after_seq)
            .bind(limit)
            .fetch_all(&self.pool)
            .await,
        )
    }

    /// Up to `limit` items before `before_seq`, oldest first: the page
    /// above what a scrolled-back view shows. `i64::MAX` gives the latest.
    pub async fn chat_items_before(
        &self,
        conversation_id: &ConversationId,
        before_seq: i64,
        limit: u32,
    ) -> Result<Vec<ChatItem>, StoreError> {
        let mut items: Vec<ChatItem> = logged(
            "reading chat history",
            sqlx::query_as(
                "SELECT * FROM chat_items
                 WHERE conversation_id = ? AND seq < ?
                 ORDER BY seq DESC LIMIT ?",
            )
            .bind(conversation_id)
            .bind(before_seq)
            .bind(limit)
            .fetch_all(&self.pool)
            .await,
        )?;
        items.reverse();
        Ok(items)
    }
}
