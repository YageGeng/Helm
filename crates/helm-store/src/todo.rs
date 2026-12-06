//! A conversation's to-dos (`docs/specs/M5-agents.md` §2.4).

use helm_protocol::model::ConversationId;
use helm_protocol::todo::TodoGroup;
use sqlx::types::Json;

use crate::{Store, StoreError, logged};

impl Store {
    /// The groups of `id`'s to-dos; none when it has none.
    pub async fn todos(
        &self,
        id: &ConversationId,
    ) -> Result<Vec<TodoGroup>, StoreError> {
        let groups: Option<Json<Vec<TodoGroup>>> = logged(
            "reading a conversation's to-dos",
            sqlx::query_scalar(
                "SELECT groups FROM conversation_todos
                 WHERE conversation_id = ?",
            )
            .bind(id)
            .fetch_optional(&self.pool)
            .await,
        )?;
        Ok(groups.map(|Json(groups)| groups).unwrap_or_default())
    }

    /// Keeps `groups` as `id`'s to-dos; an empty list drops the row.
    pub async fn set_todos(
        &self,
        id: &ConversationId,
        groups: &[TodoGroup],
    ) -> Result<(), StoreError> {
        let query = if groups.is_empty() {
            sqlx::query(
                "DELETE FROM conversation_todos WHERE conversation_id = ?",
            )
            .bind(id)
        } else {
            sqlx::query(
                "INSERT INTO conversation_todos (conversation_id, groups)
                 VALUES (?, ?)
                 ON CONFLICT (conversation_id)
                 DO UPDATE SET groups = excluded.groups",
            )
            .bind(id)
            .bind(Json(groups))
        };
        logged(
            "keeping a conversation's to-dos",
            query.execute(&self.pool).await,
        )?;
        Ok(())
    }
}
