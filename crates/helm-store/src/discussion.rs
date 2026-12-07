//! Discussions (`docs/specs/M5-agents.md` §7.1).

use helm_protocol::discussion::Discussion;
use helm_protocol::model::ConversationId;
use sqlx::types::Json;

use crate::{Store, StoreError, logged, now_ms};

impl Store {
    /// Writes `discussion` as given, new or replacing the one of its
    /// conversation; its change time is stamped.
    pub async fn save_discussion(
        &self,
        discussion: &Discussion,
    ) -> Result<Discussion, StoreError> {
        logged(
            "saving a discussion",
            sqlx::query_as(
                "INSERT INTO discussions
                     (conversation_id, members, chair, max_rounds, topic,
                      created_at, updated_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?)
                 ON CONFLICT (conversation_id) DO UPDATE SET
                     members = excluded.members,
                     chair = excluded.chair,
                     max_rounds = excluded.max_rounds,
                     topic = excluded.topic,
                     updated_at = excluded.updated_at
                 RETURNING *",
            )
            .bind(&discussion.conversation_id)
            .bind(Json(&discussion.members))
            .bind(Json(&discussion.chair))
            .bind(discussion.max_rounds)
            .bind(&discussion.topic)
            .bind(discussion.created_at)
            .bind(now_ms())
            .fetch_one(&self.pool)
            .await,
        )
    }

    /// The discussion held in conversation `id`, if it is one.
    pub async fn discussion(
        &self,
        id: &ConversationId,
    ) -> Result<Option<Discussion>, StoreError> {
        logged(
            "reading a discussion",
            sqlx::query_as(
                "SELECT * FROM discussions WHERE conversation_id = ?",
            )
            .bind(id)
            .fetch_optional(&self.pool)
            .await,
        )
    }
}
