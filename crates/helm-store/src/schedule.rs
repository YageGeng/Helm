//! Schedules and their runs (`docs/specs/M5-overview-schedules.md` §4.1).

use std::collections::HashMap;

use helm_protocol::schedule::{Schedule, ScheduleId, ScheduleRun};
use sqlx::types::Json;

use crate::{Store, StoreError, logged, now_ms};

impl Store {
    /// Adds `schedule` as given.
    pub async fn insert_schedule(
        &self,
        schedule: &Schedule,
    ) -> Result<Schedule, StoreError> {
        let created: Schedule = logged(
            "creating a schedule",
            sqlx::query_as(
                "INSERT INTO schedules
                     (id, title, spec, target, enabled, next_run_at,
                      created_at, updated_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?)
                 RETURNING *",
            )
            .bind(&schedule.id)
            .bind(&schedule.title)
            .bind(Json(&schedule.spec))
            .bind(Json(&schedule.target))
            .bind(schedule.enabled)
            .bind(schedule.next_run_at)
            .bind(schedule.created_at)
            .bind(schedule.updated_at)
            .fetch_one(&self.pool)
            .await,
        )?;
        tracing::info!(
            "created schedule {}, next run at {:?}",
            created.id,
            created.next_run_at
        );
        Ok(created)
    }

    /// Writes `schedule`'s fields back, stamping the change, unless its
    /// next run is no longer `read_next`: `None` then, as the scheduler
    /// claimed a run meanwhile and writing would undo the claim.
    pub async fn save_schedule(
        &self,
        schedule: &Schedule,
        read_next: Option<i64>,
    ) -> Result<Option<Schedule>, StoreError> {
        let saved: Option<Schedule> = logged(
            "saving a schedule",
            sqlx::query_as(
                "UPDATE schedules
                 SET title = ?, spec = ?, target = ?, enabled = ?,
                     next_run_at = ?, updated_at = ?
                 WHERE id = ? AND next_run_at IS ?
                 RETURNING *",
            )
            .bind(&schedule.title)
            .bind(Json(&schedule.spec))
            .bind(Json(&schedule.target))
            .bind(schedule.enabled)
            .bind(schedule.next_run_at)
            .bind(now_ms())
            .bind(&schedule.id)
            .bind(read_next)
            .fetch_optional(&self.pool)
            .await,
        )?;
        let Some(saved) = saved else {
            tracing::info!(
                "schedule {} changed before it was saved",
                schedule.id
            );
            return Ok(None);
        };
        Ok(self
            .with_last_runs(vec![saved], Some(&schedule.id))
            .await?
            .pop())
    }

    /// Moves the next run of `id` from `due` to `next`, unless it changed
    /// meanwhile: the schedule claimed, or `None` when another writer got
    /// there first. Claiming before running keeps a run from happening
    /// twice.
    pub async fn claim_schedule(
        &self,
        id: &ScheduleId,
        due: Option<i64>,
        next: Option<i64>,
    ) -> Result<Option<Schedule>, StoreError> {
        logged(
            "claiming a schedule's run",
            sqlx::query_as(
                "UPDATE schedules SET next_run_at = ?
                 WHERE id = ? AND next_run_at IS ?
                 RETURNING *",
            )
            .bind(next)
            .bind(id)
            .bind(due)
            .fetch_optional(&self.pool)
            .await,
        )
    }

    /// One schedule with its latest run, if it exists.
    pub async fn schedule(
        &self,
        id: &ScheduleId,
    ) -> Result<Option<Schedule>, StoreError> {
        let schedule: Option<Schedule> = logged(
            "reading a schedule",
            sqlx::query_as("SELECT * FROM schedules WHERE id = ?")
                .bind(id)
                .fetch_optional(&self.pool)
                .await,
        )?;
        let Some(schedule) = schedule else {
            return Ok(None);
        };
        Ok(self.with_last_runs(vec![schedule], Some(id)).await?.pop())
    }

    /// One schedule, or `NotFound`.
    pub async fn existing_schedule(
        &self,
        id: &ScheduleId,
    ) -> Result<Schedule, StoreError> {
        self.schedule(id)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("schedule {id}")))
    }

    /// Every schedule with its latest run, newest first.
    pub async fn list_schedules(&self) -> Result<Vec<Schedule>, StoreError> {
        let schedules = logged(
            "listing schedules",
            sqlx::query_as("SELECT * FROM schedules ORDER BY created_at DESC")
                .fetch_all(&self.pool)
                .await,
        )?;
        self.with_last_runs(schedules, None).await
    }

    /// Enabled schedules whose next run is at or before `now`, with
    /// their latest runs.
    pub async fn due_schedules(
        &self,
        now: i64,
    ) -> Result<Vec<Schedule>, StoreError> {
        let schedules = logged(
            "listing due schedules",
            sqlx::query_as(
                "SELECT * FROM schedules
                 WHERE enabled AND next_run_at <= ?
                 ORDER BY next_run_at",
            )
            .bind(now)
            .fetch_all(&self.pool)
            .await,
        )?;
        self.with_last_runs(schedules, None).await
    }

    /// The earliest next run of any enabled schedule.
    pub async fn next_schedule_run(&self) -> Result<Option<i64>, StoreError> {
        logged(
            "reading the next schedule run",
            sqlx::query_scalar(
                "SELECT MIN(next_run_at) FROM schedules WHERE enabled",
            )
            .fetch_one(&self.pool)
            .await,
        )
    }

    /// Removes a schedule and its runs; whether it existed.
    pub async fn delete_schedule(
        &self,
        id: &ScheduleId,
    ) -> Result<bool, StoreError> {
        let deleted = logged(
            "deleting a schedule",
            sqlx::query("DELETE FROM schedules WHERE id = ?")
                .bind(id)
                .execute(&self.pool)
                .await,
        )?;
        Ok(deleted.rows_affected() > 0)
    }

    /// Keeps a run. `shortcut:` runs are never pruned; an hourly schedule
    /// keeps ~9k a year. Prune old seen runs once that shows.
    pub async fn record_schedule_run(
        &self,
        run: &ScheduleRun,
    ) -> Result<(), StoreError> {
        logged(
            "recording a schedule run",
            sqlx::query(
                "INSERT INTO schedule_runs
                     (id, schedule_id, due_at, started_at, status,
                      conversation_id, error, seen)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(&run.id)
            .bind(&run.schedule_id)
            .bind(run.due_at)
            .bind(run.started_at)
            .bind(run.status)
            .bind(&run.conversation_id)
            .bind(&run.error)
            .bind(run.seen)
            .execute(&self.pool)
            .await,
        )?;
        Ok(())
    }

    /// Up to `limit` runs of `id` started before `before`, newest first.
    pub async fn schedule_runs(
        &self,
        id: &ScheduleId,
        before: i64,
        limit: u32,
    ) -> Result<Vec<ScheduleRun>, StoreError> {
        logged(
            "listing schedule runs",
            sqlx::query_as(
                "SELECT * FROM schedule_runs
                 WHERE schedule_id = ? AND started_at < ?
                 ORDER BY started_at DESC, rowid DESC
                 LIMIT ?",
            )
            .bind(id)
            .bind(before)
            .bind(limit)
            .fetch_all(&self.pool)
            .await,
        )
    }

    /// Marks every run of `id` seen; whether any was unseen.
    pub async fn mark_schedule_runs_seen(
        &self,
        id: &ScheduleId,
    ) -> Result<bool, StoreError> {
        let marked = logged(
            "marking schedule runs seen",
            sqlx::query(
                "UPDATE schedule_runs SET seen = 1
                 WHERE schedule_id = ? AND NOT seen",
            )
            .bind(id)
            .execute(&self.pool)
            .await,
        )?;
        Ok(marked.rows_affected() > 0)
    }

    /// `schedules` with their latest runs: one index lookup per schedule,
    /// of `only` alone when given.
    async fn with_last_runs(
        &self,
        mut schedules: Vec<Schedule>,
        only: Option<&ScheduleId>,
    ) -> Result<Vec<Schedule>, StoreError> {
        if schedules.is_empty() {
            return Ok(schedules);
        }
        let runs: Vec<ScheduleRun> = logged(
            "reading the latest schedule runs",
            sqlx::query_as(
                "SELECT r.* FROM schedules s
                 JOIN schedule_runs r ON r.rowid = (
                     SELECT rowid FROM schedule_runs
                     WHERE schedule_id = s.id
                     ORDER BY started_at DESC, rowid DESC
                     LIMIT 1)
                 WHERE ?1 IS NULL OR s.id = ?1",
            )
            .bind(only)
            .fetch_all(&self.pool)
            .await,
        )?;
        let mut latest: HashMap<ScheduleId, ScheduleRun> = runs
            .into_iter()
            .map(|run| (run.schedule_id.clone(), run))
            .collect();
        for schedule in &mut schedules {
            schedule.last_run = latest.remove(&schedule.id);
        }
        Ok(schedules)
    }
}
