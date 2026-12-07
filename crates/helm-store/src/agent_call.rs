//! Delegations (`docs/specs/M5-agents.md` §5.2).

use helm_protocol::delegation::{AgentCall, CallId, CallState};
use helm_protocol::model::ConversationId;

use sqlx::types::Json;

use crate::{Store, StoreError, logged, now_ms};

impl Store {
    /// Writes a new delegation as given.
    pub async fn insert_call(
        &self,
        call: &AgentCall,
    ) -> Result<AgentCall, StoreError> {
        logged(
            "recording a delegation",
            sqlx::query_as(
                "INSERT INTO agent_calls
                     (id, parent_id, conversation_id, profile_id, agent_id,
                      options, member_id, retry_of, preamble, instruction,
                      ref, read_only, state, result, error, delivered,
                      created_at, ended_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                 RETURNING *",
            )
            .bind(&call.id)
            .bind(&call.parent_id)
            .bind(&call.conversation_id)
            .bind(&call.profile_id)
            .bind(&call.agent_id)
            .bind(Json(&call.options))
            .bind(&call.member_id)
            .bind(&call.retry_of)
            .bind(&call.preamble)
            .bind(&call.instruction)
            .bind(&call.call_ref)
            .bind(call.read_only)
            .bind(call.state)
            .bind(&call.result)
            .bind(&call.error)
            .bind(call.delivered)
            .bind(call.created_at)
            .bind(call.ended_at)
            .fetch_one(&self.pool)
            .await,
        )
    }

    /// The delegation `id`, if any.
    pub async fn agent_call(
        &self,
        id: &CallId,
    ) -> Result<Option<AgentCall>, StoreError> {
        logged(
            "reading a delegation",
            sqlx::query_as("SELECT * FROM agent_calls WHERE id = ?")
                .bind(id)
                .fetch_optional(&self.pool)
                .await,
        )
    }

    /// The delegation `parent_id` made under `call_ref`, if any.
    pub async fn call_by_ref(
        &self,
        parent_id: &ConversationId,
        call_ref: &str,
    ) -> Result<Option<AgentCall>, StoreError> {
        logged(
            "reading a delegation by ref",
            sqlx::query_as(
                "SELECT * FROM agent_calls WHERE parent_id = ? AND ref = ?",
            )
            .bind(parent_id)
            .bind(call_ref)
            .fetch_optional(&self.pool)
            .await,
        )
    }

    /// Every delegation `parent_id` made, oldest first.
    pub async fn agent_calls(
        &self,
        parent_id: &ConversationId,
    ) -> Result<Vec<AgentCall>, StoreError> {
        logged(
            "listing delegations",
            sqlx::query_as(
                "SELECT * FROM agent_calls WHERE parent_id = ?
                 ORDER BY created_at, rowid",
            )
            .bind(parent_id)
            .fetch_all(&self.pool)
            .await,
        )
    }

    /// Every delegation in `state`, oldest first.
    pub async fn calls_in(
        &self,
        state: CallState,
    ) -> Result<Vec<AgentCall>, StoreError> {
        logged(
            "listing delegations by state",
            sqlx::query_as(
                "SELECT * FROM agent_calls WHERE state = ?
                 ORDER BY created_at, rowid",
            )
            .bind(state)
            .fetch_all(&self.pool)
            .await,
        )
    }

    /// The running delegation whose child is `conversation_id`, if any.
    pub async fn running_call_of(
        &self,
        conversation_id: &ConversationId,
    ) -> Result<Option<AgentCall>, StoreError> {
        logged(
            "reading a child's delegation",
            sqlx::query_as(
                "SELECT * FROM agent_calls
                 WHERE conversation_id = ? AND state = 'running'",
            )
            .bind(conversation_id)
            .fetch_optional(&self.pool)
            .await,
        )
    }

    /// Marks the queued delegation `id` running in `child`; `None` when it
    /// is no longer queued.
    pub async fn start_call(
        &self,
        id: &CallId,
        child: &ConversationId,
    ) -> Result<Option<AgentCall>, StoreError> {
        logged(
            "starting a delegation",
            sqlx::query_as(
                "UPDATE agent_calls SET state = 'running', conversation_id = ?
                 WHERE id = ? AND state = 'queued' RETURNING *",
            )
            .bind(child)
            .bind(id)
            .fetch_optional(&self.pool)
            .await,
        )
    }

    /// Ends the delegation `id` in `state` with its `result` or `error`,
    /// already `delivered` when its parent needs no news of it; `None`
    /// when it had ended already.
    pub async fn end_call(
        &self,
        id: &CallId,
        state: CallState,
        outcome: (Option<&str>, Option<&str>),
        delivered: bool,
    ) -> Result<Option<AgentCall>, StoreError> {
        let (result, error) = outcome;
        logged(
            "ending a delegation",
            sqlx::query_as(
                "UPDATE agent_calls
                 SET state = ?, result = ?, error = ?, ended_at = ?,
                     delivered = ?
                 WHERE id = ? AND state IN ('queued', 'running')
                 RETURNING *",
            )
            .bind(state)
            .bind(result)
            .bind(error)
            .bind(now_ms())
            .bind(delivered)
            .bind(id)
            .fetch_optional(&self.pool)
            .await,
        )
    }

    /// Marks every ended, undelivered delegation of `parent_id` delivered
    /// and returns them, oldest first: whoever takes them sends them.
    pub async fn take_ended_calls(
        &self,
        parent_id: &ConversationId,
    ) -> Result<Vec<AgentCall>, StoreError> {
        let mut calls: Vec<AgentCall> = logged(
            "taking ended delegations",
            sqlx::query_as(
                "UPDATE agent_calls SET delivered = 1
                 WHERE parent_id = ? AND delivered = 0
                   AND state IN ('completed', 'failed', 'cancelled')
                 RETURNING *",
            )
            .bind(parent_id)
            .fetch_all(&self.pool)
            .await,
        )?;
        calls.sort_by_key(|call| call.created_at);
        Ok(calls)
    }

    /// Whether a schedule started `conversation_id`.
    pub async fn conversation_scheduled(
        &self,
        conversation_id: &ConversationId,
    ) -> Result<bool, StoreError> {
        let run: Option<i64> = logged(
            "checking a conversation's schedule",
            sqlx::query_scalar(
                "SELECT 1 FROM schedule_runs WHERE conversation_id = ? LIMIT 1",
            )
            .bind(conversation_id)
            .fetch_optional(&self.pool)
            .await,
        )?;
        Ok(run.is_some())
    }

    /// The text of the last agent message of `conversation_id`, if any.
    pub async fn last_agent_message(
        &self,
        conversation_id: &ConversationId,
    ) -> Result<Option<String>, StoreError> {
        logged(
            "reading the last agent message",
            sqlx::query_scalar(
                "SELECT json_extract(payload, '$.text') FROM chat_items
                 WHERE conversation_id = ? AND kind = 'agent_message'
                 ORDER BY seq DESC LIMIT 1",
            )
            .bind(conversation_id)
            .fetch_optional(&self.pool)
            .await,
        )
    }
}
