//! Token use per turn (`docs/specs/M5-accounts.md` §3.1).

use helm_protocol::model::{ConversationId, TurnUsage};

use crate::{Store, StoreError, logged};

impl Store {
    /// Records one turn's token use; the agent and account are the
    /// conversation's as the turn ends.
    pub async fn record_usage(
        &self,
        usage: &TurnUsage,
    ) -> Result<(), StoreError> {
        logged(
            "recording usage",
            sqlx::query(
                "INSERT INTO usage
                     (conversation_id, account_id, agent_id, model,
                      input_tokens, output_tokens, cached_tokens,
                      cost_micros, at)
                 SELECT id, account_id, agent_id, ?, ?, ?, ?, ?, ?
                 FROM conversations WHERE id = ?",
            )
            .bind(&usage.model)
            .bind(usage.input_tokens)
            .bind(usage.output_tokens)
            .bind(usage.cached_tokens)
            .bind(usage.cost_micros)
            .bind(usage.at)
            .bind(&usage.conversation_id)
            .execute(&self.pool)
            .await,
        )?;
        Ok(())
    }

    /// A conversation's turns' token use, oldest first.
    pub async fn usage_of(
        &self,
        conversation_id: &ConversationId,
    ) -> Result<Vec<TurnUsage>, StoreError> {
        logged(
            "reading usage",
            sqlx::query_as(
                "SELECT conversation_id, account_id, model, input_tokens,
                        output_tokens,
                        cached_tokens, cost_micros, at
                 FROM usage WHERE conversation_id = ? ORDER BY at, id",
            )
            .bind(conversation_id)
            .fetch_all(&self.pool)
            .await,
        )
    }
}
