//! Tasks: work an agent does in a worktree (`docs/specs/M3-tasks.md` §2.1).

use helm_protocol::core::UpdateTask;
use helm_protocol::model::{
    Conversation, NewConversation, NewTask, ProjectId, Task, TaskId, TaskStatus,
};
use sqlx::types::Json;

use crate::{Store, StoreError, logged, now_ms};

impl Store {
    /// Adds a pending task.
    pub async fn create_task(&self, new: NewTask) -> Result<Task, StoreError> {
        let now = now_ms();
        let task: Task = logged(
            "creating a task",
            sqlx::query_as(
                "INSERT INTO tasks
                     (id, project_id, title, body, agent_id, depends_on,
                      team_id, created_at, updated_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
                 RETURNING *",
            )
            .bind(TaskId::random())
            .bind(&new.project_id)
            .bind(&new.title)
            .bind(&new.body)
            .bind(&new.agent_id)
            .bind(Json(&new.depends_on))
            .bind(&new.team_id)
            .bind(now)
            .bind(now)
            .fetch_one(&self.pool)
            .await,
        )?;
        tracing::info!(
            "created task {} in project {}",
            task.id,
            task.project_id
        );
        Ok(task)
    }

    /// One task, if it exists.
    pub async fn task(&self, id: &TaskId) -> Result<Option<Task>, StoreError> {
        logged(
            "reading a task",
            sqlx::query_as("SELECT * FROM tasks WHERE id = ?")
                .bind(id)
                .fetch_optional(&self.pool)
                .await,
        )
    }

    /// One task, or `NotFound`.
    pub async fn existing_task(&self, id: &TaskId) -> Result<Task, StoreError> {
        self.task(id)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("task {id}")))
    }

    /// A project's tasks, or every task for `None`; most recently changed
    /// first.
    pub async fn list_tasks(
        &self,
        project_id: Option<&ProjectId>,
    ) -> Result<Vec<Task>, StoreError> {
        logged(
            "listing tasks",
            sqlx::query_as(
                "SELECT * FROM tasks
                 WHERE ?1 IS NULL OR project_id = ?1
                 ORDER BY updated_at DESC",
            )
            .bind(project_id)
            .fetch_all(&self.pool)
            .await,
        )
    }

    /// Changes the fields `update` gives.
    pub async fn update_task(
        &self,
        update: &UpdateTask,
    ) -> Result<Task, StoreError> {
        let task: Option<Task> = logged(
            "updating a task",
            sqlx::query_as(
                "UPDATE tasks SET
                     title = COALESCE(?, title),
                     body = COALESCE(?, body),
                     agent_id = COALESCE(?, agent_id),
                     depends_on = COALESCE(?, depends_on),
                     updated_at = ?
                 WHERE id = ?
                 RETURNING *",
            )
            .bind(&update.title)
            .bind(&update.body)
            .bind(&update.agent_id)
            .bind(update.depends_on.as_ref().map(Json))
            .bind(now_ms())
            .bind(&update.id)
            .fetch_optional(&self.pool)
            .await,
        )?;
        task.ok_or_else(|| StoreError::NotFound(format!("task {}", update.id)))
    }

    /// Moves a task to `status`.
    pub async fn set_task_status(
        &self,
        id: &TaskId,
        status: TaskStatus,
    ) -> Result<Task, StoreError> {
        tracing::info!("task {} is now {:?}", id, status);
        let task: Option<Task> = logged(
            "moving a task",
            sqlx::query_as(
                "UPDATE tasks SET status = ?, updated_at = ?
                 WHERE id = ? RETURNING *",
            )
            .bind(status)
            .bind(now_ms())
            .bind(id)
            .fetch_optional(&self.pool)
            .await,
        )?;
        task.ok_or_else(|| StoreError::NotFound(format!("task {id}")))
    }

    /// Starts a pending task in one transaction: creates its conversation
    /// working in `worktree` on `branch`, and records it with the commit
    /// the worktree started from and `running`. `NotFound` when the task
    /// is not pending (anymore); nothing is written then.
    pub async fn start_task(
        &self,
        id: &TaskId,
        new: NewConversation,
        worktree: &str,
        branch: &str,
        start_commit: &str,
    ) -> Result<(Task, Conversation), StoreError> {
        let mut transaction =
            logged("starting a task", self.pool.begin().await)?;
        let conversation = Self::insert_conversation(
            &mut *transaction,
            new,
            Some((worktree, branch)),
        )
        .await?;
        let task: Option<Task> = logged(
            "starting a task",
            sqlx::query_as(
                "UPDATE tasks SET status = 'running', conversation_id = ?,
                     start_commit = ?, updated_at = ?
                 WHERE id = ? AND status = 'pending' RETURNING *",
            )
            .bind(&conversation.id)
            .bind(start_commit)
            .bind(now_ms())
            .bind(id)
            .fetch_optional(&mut *transaction)
            .await,
        )?;
        let Some(task) = task else {
            // Dropping the transaction rolls the conversation back.
            tracing::warn!("task {} is not pending, not started", id);
            return Err(StoreError::NotFound(format!("pending task {id}")));
        };
        logged("committing a task start", transaction.commit().await)?;
        tracing::info!("task {} runs in conversation {}", id, conversation.id);
        Ok((task, conversation))
    }

    /// Whether any task depends on task `id`.
    pub async fn task_has_dependents(
        &self,
        id: &TaskId,
    ) -> Result<bool, StoreError> {
        logged(
            "finding a task's dependents",
            sqlx::query_scalar(
                "SELECT EXISTS (
                     SELECT 1 FROM tasks, json_each(tasks.depends_on)
                     WHERE json_each.value = ?
                 )",
            )
            .bind(id)
            .fetch_one(&self.pool)
            .await,
        )
    }

    /// Deletes a task; its conversation stays.
    pub async fn delete_task(&self, id: &TaskId) -> Result<(), StoreError> {
        let result = logged(
            "deleting a task",
            sqlx::query("DELETE FROM tasks WHERE id = ?")
                .bind(id)
                .execute(&self.pool)
                .await,
        )?;
        if result.rows_affected() == 0 {
            return Err(StoreError::NotFound(format!("task {id}")));
        }
        tracing::info!("deleted task {}", id);
        Ok(())
    }
}
