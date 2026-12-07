//! Teams and their runs on tasks (`docs/specs/M5-agents.md` §6.1).

use helm_protocol::model::{ConversationId, TaskId};
use helm_protocol::team::{Team, TeamId, TeamRun, TeamRunId, TeamRunState};
use sqlx::types::Json;

use crate::{Store, StoreError, logged, now_ms};

impl Store {
    /// Every team, in use ones first, then by name.
    pub async fn list_teams(&self) -> Result<Vec<Team>, StoreError> {
        logged(
            "listing teams",
            sqlx::query_as(
                "SELECT * FROM teams
                 ORDER BY archived_at IS NOT NULL, name COLLATE NOCASE",
            )
            .fetch_all(&self.pool)
            .await,
        )
    }

    /// The team `id`, if any.
    pub async fn team(&self, id: &TeamId) -> Result<Option<Team>, StoreError> {
        logged(
            "reading a team",
            sqlx::query_as("SELECT * FROM teams WHERE id = ?")
                .bind(id)
                .fetch_optional(&self.pool)
                .await,
        )
    }

    /// Whether a team in use other than `except` is called `name`,
    /// ignoring case.
    pub async fn team_name_taken(
        &self,
        name: &str,
        except: Option<&TeamId>,
    ) -> Result<bool, StoreError> {
        let taken: Option<i64> = logged(
            "checking a team name",
            sqlx::query_scalar(
                "SELECT 1 FROM teams
                 WHERE name = ? COLLATE NOCASE AND archived_at IS NULL
                   AND (? IS NULL OR id != ?)",
            )
            .bind(name)
            .bind(except)
            .bind(except)
            .fetch_optional(&self.pool)
            .await,
        )?;
        Ok(taken.is_some())
    }

    /// Writes `team` as given, new or replacing the one with its id; its
    /// change time is stamped.
    pub async fn save_team(&self, team: &Team) -> Result<Team, StoreError> {
        let saved: Team = logged(
            "saving a team",
            sqlx::query_as(
                "INSERT INTO teams
                     (id, name, description, instructions, leader, members,
                      created_at, updated_at, archived_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
                 ON CONFLICT (id) DO UPDATE SET
                     name = excluded.name,
                     description = excluded.description,
                     instructions = excluded.instructions,
                     leader = excluded.leader,
                     members = excluded.members,
                     updated_at = excluded.updated_at,
                     archived_at = excluded.archived_at
                 RETURNING *",
            )
            .bind(&team.id)
            .bind(&team.name)
            .bind(&team.description)
            .bind(&team.instructions)
            .bind(Json(&team.leader))
            .bind(Json(&team.members))
            .bind(team.created_at)
            .bind(now_ms())
            .bind(team.archived_at)
            .fetch_one(&self.pool)
            .await,
        )?;
        tracing::info!("saved team {} ({})", saved.id, saved.name);
        Ok(saved)
    }

    /// Writes a new run as given, in place of an earlier run of its task:
    /// a task reopened to pending starts again.
    pub async fn insert_team_run(
        &self,
        run: &TeamRun,
    ) -> Result<TeamRun, StoreError> {
        logged(
            "recording a team run",
            sqlx::query_as(
                "INSERT INTO team_runs
                     (id, task_id, team_id, conversation_id, state, summary,
                      created_at, updated_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?)
                 ON CONFLICT (task_id) DO UPDATE SET
                     id = excluded.id,
                     team_id = excluded.team_id,
                     conversation_id = excluded.conversation_id,
                     state = excluded.state,
                     summary = excluded.summary,
                     created_at = excluded.created_at,
                     updated_at = excluded.updated_at
                 RETURNING *",
            )
            .bind(&run.id)
            .bind(&run.task_id)
            .bind(&run.team_id)
            .bind(&run.conversation_id)
            .bind(run.state)
            .bind(&run.summary)
            .bind(run.created_at)
            .bind(run.updated_at)
            .fetch_one(&self.pool)
            .await,
        )
    }

    /// The run of task `task_id`'s team, if any.
    pub async fn team_run_of_task(
        &self,
        task_id: &TaskId,
    ) -> Result<Option<TeamRun>, StoreError> {
        logged(
            "reading a task's team run",
            sqlx::query_as("SELECT * FROM team_runs WHERE task_id = ?")
                .bind(task_id)
                .fetch_optional(&self.pool)
                .await,
        )
    }

    /// The run whose leader works in `conversation_id`, if any.
    pub async fn team_run_led_in(
        &self,
        conversation_id: &ConversationId,
    ) -> Result<Option<TeamRun>, StoreError> {
        logged(
            "reading a conversation's team run",
            sqlx::query_as("SELECT * FROM team_runs WHERE conversation_id = ?")
                .bind(conversation_id)
                .fetch_optional(&self.pool)
                .await,
        )
    }

    /// Moves run `id` to `state`, keeping `summary` when given.
    pub async fn set_team_run_state(
        &self,
        id: &TeamRunId,
        state: TeamRunState,
        summary: Option<&str>,
    ) -> Result<TeamRun, StoreError> {
        logged(
            "changing a team run",
            sqlx::query_as(
                "UPDATE team_runs
                 SET state = ?, summary = COALESCE(?, summary), updated_at = ?
                 WHERE id = ? RETURNING *",
            )
            .bind(state)
            .bind(summary)
            .bind(now_ms())
            .bind(id)
            .fetch_one(&self.pool)
            .await,
        )
    }
}
