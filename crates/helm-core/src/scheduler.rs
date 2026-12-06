//! Schedules: the methods that keep them and the loop that runs them
//! when due (`docs/specs/M5-overview-schedules.md` §4.2–4.4).

use std::sync::Arc;
use std::time::Duration;

use helm_protocol::core::{
    CoreEvent, Delivery, ListScheduleRuns, NewSchedule, RpcError, SendMessage,
    UpdateSchedule,
};
use helm_protocol::model::{ConversationId, ConversationKind, NewConversation};
use helm_protocol::schedule::{
    RunStatus, Schedule, ScheduleId, ScheduleRun, ScheduleSpec, ScheduleTarget,
};
use helm_store::{Store, StoreError, now_ms};
use jiff::tz::TimeZone;
use tokio::sync::{Notify, broadcast};

use crate::session::Sessions;

/// Longest sleep between looks at the clock: a machine asleep stops the
/// monotonic clock, so one long sleep could wake far too late.
const LONGEST_WAIT: Duration = Duration::from_secs(60);
/// Shortest sleep, so a run that cannot be claimed never spins the loop.
const SHORTEST_WAIT: Duration = Duration::from_millis(50);
/// How far in the past a new `Once` may be, for a slow click.
const ONCE_GRACE_MS: i64 = 60_000;
/// Most runs one `schedule.runs` page returns.
const MOST_RUNS: u32 = 100;

/// How a run went, before it is recorded.
struct Outcome {
    status: RunStatus,
    conversation_id: Option<ConversationId>,
    error: Option<String>,
}

impl Outcome {
    /// A run that sent its text to `conversation_id`, or failed doing so.
    fn sent(
        conversation_id: ConversationId,
        sent: Result<impl Sized, RpcError>,
    ) -> Self {
        let error = sent.err().map(|error| error.message);
        Self {
            status: match error {
                None => RunStatus::Started,
                Some(_) => RunStatus::Failed,
            },
            conversation_id: Some(conversation_id),
            error,
        }
    }
}

/// Every schedule operation and the loop that runs them.
pub(crate) struct Scheduler {
    store: Store,
    events: broadcast::Sender<CoreEvent>,
    sessions: Arc<Sessions>,
    /// The wall clock schedules are written in.
    zone: TimeZone,
    /// Wakes the loop early when a schedule changes.
    wake: Notify,
}

impl Scheduler {
    /// Schedules on `store`, in the system's time zone, sending through
    /// `sessions`.
    pub(crate) fn new(
        store: Store,
        events: broadcast::Sender<CoreEvent>,
        sessions: Arc<Sessions>,
    ) -> Self {
        Self {
            store,
            events,
            sessions,
            zone: TimeZone::system(),
            wake: Notify::new(),
        }
    }

    /// Tells clients `schedule` changed and the loop to look again.
    fn changed(&self, schedule: Schedule) -> Schedule {
        let _ = self
            .events
            .send(CoreEvent::ScheduleChanged(schedule.clone()));
        self.wake.notify_one();
        schedule
    }

    /// The first run of `spec` planned at `now`. A `Once` just written
    /// (`fresh`) keeps its time even when a little past, for a slow
    /// click; an existing one plans only a time still ahead, since a past
    /// one has run or was missed while paused.
    fn planned(
        &self,
        spec: &ScheduleSpec,
        now: i64,
        fresh: bool,
    ) -> Option<i64> {
        match spec {
            ScheduleSpec::Once { at } => (fresh || *at > now).then_some(*at),
            spec => spec.next_after(now, &self.zone),
        }
    }

    /// `title` trimmed, or the first line of what `target` sends when it
    /// is empty.
    fn titled(title: &str, target: &ScheduleTarget) -> String {
        match title.trim() {
            "" => target.text().trim().lines().next().unwrap_or_default(),
            title => title,
        }
        .to_owned()
    }

    /// Refuses a spec and target that cannot run together, or that name
    /// an agent, project or chat that is not there.
    async fn check(
        &self,
        spec: &ScheduleSpec,
        target: &ScheduleTarget,
    ) -> Result<(), RpcError> {
        if let Some(why) = spec.invalid() {
            return Err(RpcError::refused(why));
        }
        if target.text().trim().is_empty() {
            return Err(RpcError::refused("a schedule needs text to send"));
        }
        match target {
            ScheduleTarget::NewChat {
                agent_id,
                project_id,
                ..
            } => {
                if helm_agents::find_adapter(agent_id).is_none() {
                    return Err(RpcError::refused(format!(
                        "unknown agent {agent_id}"
                    )));
                }
                if let Some(project_id) = project_id {
                    self.store.project(project_id).await?.ok_or_else(|| {
                        RpcError::new(
                            RpcError::NOT_FOUND,
                            format!("project {project_id}"),
                        )
                    })?;
                }
            }
            ScheduleTarget::Message {
                conversation_id, ..
            } => {
                if !matches!(spec, ScheduleSpec::Once { .. }) {
                    return Err(RpcError::refused(
                        "a message is only sent once",
                    ));
                }
                self.store.conversation(conversation_id).await?.ok_or_else(
                    || {
                        RpcError::new(
                            RpcError::NOT_FOUND,
                            format!("conversation {conversation_id}"),
                        )
                    },
                )?;
            }
        }
        Ok(())
    }

    /// Refuses a `Once` planned more than a minute in the past.
    fn check_not_past(spec: &ScheduleSpec, now: i64) -> Result<(), RpcError> {
        match spec {
            ScheduleSpec::Once { at } if *at < now - ONCE_GRACE_MS => {
                Err(RpcError::refused("the time is in the past"))
            }
            _ => Ok(()),
        }
    }

    /// `schedule.create`.
    pub(crate) async fn create(
        &self,
        new: NewSchedule,
    ) -> Result<Schedule, RpcError> {
        let now = now_ms();
        self.check(&new.spec, &new.target).await?;
        Self::check_not_past(&new.spec, now)?;
        let title = Self::titled(&new.title, &new.target);
        let schedule = Schedule::builder()
            .title(title)
            .next_run_at(self.planned(&new.spec, now, true))
            .spec(new.spec)
            .target(new.target)
            .created_at(now)
            .updated_at(now)
            .build();
        let schedule = self.store.insert_schedule(&schedule).await?;
        Ok(self.changed(schedule))
    }

    /// `schedule.update`.
    pub(crate) async fn update(
        &self,
        update: UpdateSchedule,
    ) -> Result<Schedule, RpcError> {
        let now = now_ms();
        let mut schedule = self.store.existing_schedule(&update.id).await?;
        let read_next = schedule.next_run_at;
        // The editor sends every field: only a changed one counts, so a
        // new title alone neither replans nor checks a past `Once`.
        let spec = update.spec.filter(|spec| *spec != schedule.spec);
        let target = update.target.filter(|target| *target != schedule.target);
        let replan = spec.is_some()
            || (update.enabled == Some(true) && !schedule.enabled);
        let fresh = spec.is_some();
        let recheck = fresh || target.is_some();
        if let Some(spec) = spec {
            Self::check_not_past(&spec, now)?;
            schedule.spec = spec;
        }
        if let Some(target) = target {
            schedule.target = target;
        }
        if recheck {
            self.check(&schedule.spec, &schedule.target).await?;
        }
        if let Some(title) = update.title {
            schedule.title = Self::titled(&title, &schedule.target);
        }
        if let Some(enabled) = update.enabled {
            schedule.enabled = enabled;
        }
        if !schedule.enabled {
            schedule.next_run_at = None;
        } else if replan {
            schedule.next_run_at = self.planned(&schedule.spec, now, fresh);
        }
        tracing::info!(
            "schedule {} updated, enabled {}, next run at {:?}",
            schedule.id,
            schedule.enabled,
            schedule.next_run_at
        );
        let saved = self.store.save_schedule(&schedule, read_next).await?;
        let schedule = saved.ok_or_else(|| {
            RpcError::new(
                RpcError::CONFLICT,
                "the schedule ran while it was changed; try again",
            )
        })?;
        Ok(self.changed(schedule))
    }

    /// `schedule.delete`.
    pub(crate) async fn delete(&self, id: ScheduleId) -> Result<(), RpcError> {
        if !self.store.delete_schedule(&id).await? {
            tracing::warn!("schedule {} to delete is not there", id);
            return Err(StoreError::NotFound(format!("schedule {id}")).into());
        }
        tracing::info!("schedule {} deleted", id);
        let _ = self.events.send(CoreEvent::ScheduleRemoved(id));
        self.wake.notify_one();
        Ok(())
    }

    /// `schedule.runs`.
    pub(crate) async fn runs(
        &self,
        list: ListScheduleRuns,
    ) -> Result<Vec<ScheduleRun>, RpcError> {
        Ok(self
            .store
            .schedule_runs(
                &list.id,
                list.before.unwrap_or(i64::MAX),
                list.limit.min(MOST_RUNS),
            )
            .await?)
    }

    /// `schedule.mark_seen`.
    pub(crate) async fn mark_seen(
        &self,
        id: ScheduleId,
    ) -> Result<(), RpcError> {
        // Nothing to tell when every run was seen already.
        if self.store.mark_schedule_runs_seen(&id).await? {
            let schedule = self.store.existing_schedule(&id).await?;
            self.changed(schedule);
        }
        Ok(())
    }

    /// `schedule.run_now`: one run now; the plan stays as it was.
    pub(crate) async fn run_now(
        &self,
        id: ScheduleId,
    ) -> Result<ScheduleRun, RpcError> {
        let schedule = self.store.existing_schedule(&id).await?;
        tracing::info!("schedule {} run by hand", id);
        self.fire(schedule, now_ms()).await
    }

    /// Does what `schedule` does (§4.4).
    async fn execute(&self, schedule: &Schedule) -> Result<Outcome, RpcError> {
        match &schedule.target {
            ScheduleTarget::NewChat {
                agent_id,
                project_id,
                text,
                options,
            } => {
                let previous = schedule
                    .last_run
                    .as_ref()
                    .and_then(|run| run.conversation_id.as_ref());
                if let Some(previous) = previous
                    && let Some(chat) =
                        self.store.conversation(previous).await?
                    && chat.status.is_busy()
                {
                    tracing::info!(
                        "schedule {} skipped: chat {} of its last run is busy",
                        schedule.id,
                        previous
                    );
                    return Ok(Outcome {
                        status: RunStatus::Skipped,
                        conversation_id: Some(previous.clone()),
                        error: Some("the last run's chat is still busy".into()),
                    });
                }
                let mut new = NewConversation::builder()
                    .kind(ConversationKind::Chat)
                    .agent_id(agent_id.as_str())
                    .title(schedule.title.as_str())
                    .options(options.clone())
                    .build();
                new.project_id = project_id.clone();
                let chat = self.store.create_conversation(new).await?;
                let id = chat.id.clone();
                let _ = self.events.send(CoreEvent::ConversationChanged(chat));
                let sent = self
                    .sessions
                    .send(
                        SendMessage::builder()
                            .conversation_id(id.clone())
                            .text(text.as_str())
                            .build(),
                    )
                    .await;
                Ok(Outcome::sent(id, sent))
            }
            ScheduleTarget::Message {
                conversation_id,
                text,
            } => {
                if self.store.conversation(conversation_id).await?.is_none() {
                    return Ok(Outcome {
                        status: RunStatus::Failed,
                        conversation_id: None,
                        error: Some("the chat no longer exists".into()),
                    });
                }
                // Queued behind a running turn; the queue survives restarts.
                let sent = self
                    .sessions
                    .send(
                        SendMessage::builder()
                            .conversation_id(conversation_id.clone())
                            .text(text.as_str())
                            .delivery(Delivery::AfterTurn)
                            .build(),
                    )
                    .await;
                Ok(Outcome::sent(conversation_id.clone(), sent))
            }
        }
    }

    /// Runs `schedule` for the run due at `due_at` and records how it
    /// went; any failure is a `failed` run, retried only by its next run.
    async fn fire(
        &self,
        schedule: Schedule,
        due_at: i64,
    ) -> Result<ScheduleRun, RpcError> {
        let started_at = now_ms();
        tracing::info!(
            "schedule {} runs, due at {}, started at {}",
            schedule.id,
            due_at,
            started_at
        );
        let outcome =
            self.execute(&schedule)
                .await
                .unwrap_or_else(|error| Outcome {
                    status: RunStatus::Failed,
                    conversation_id: None,
                    error: Some(error.message),
                });
        if let Some(error) = &outcome.error {
            tracing::warn!(
                "schedule {} ran {:?}: {}",
                schedule.id,
                outcome.status,
                error
            );
        }
        let run = ScheduleRun::builder()
            .schedule_id(schedule.id.clone())
            .due_at(due_at)
            .started_at(started_at)
            .status(outcome.status)
            .conversation_id(outcome.conversation_id)
            .error(outcome.error)
            .build();
        self.store.record_schedule_run(&run).await?;
        let schedule = self.store.existing_schedule(&schedule.id).await?;
        self.changed(schedule);
        Ok(run)
    }

    /// Plans every waiting periodic schedule again from now, in case the
    /// time zone or clock changed while the core was down. Runs already
    /// due are left due, so they catch up once.
    pub(crate) async fn replan(&self) {
        let now = now_ms();
        let schedules = match self.store.list_schedules().await {
            Ok(schedules) => schedules,
            Err(error) => {
                tracing::error!("replanning schedules failed: {}", error);
                return;
            }
        };
        for schedule in schedules {
            let waiting = schedule.next_run_at.is_some_and(|at| at > now);
            if !(schedule.enabled && waiting && schedule.spec.is_periodic()) {
                continue;
            }
            let next = schedule.spec.next_after(now, &self.zone);
            if next == schedule.next_run_at {
                continue;
            }
            tracing::info!(
                "schedule {} replanned from {:?} to {:?}",
                schedule.id,
                schedule.next_run_at,
                next
            );
            if let Err(error) = self
                .store
                .claim_schedule(&schedule.id, schedule.next_run_at, next)
                .await
            {
                tracing::error!(
                    "replanning schedule {} failed: {}",
                    schedule.id,
                    error
                );
            }
        }
    }

    /// Claims and starts every due run. The next run is written before
    /// the run starts, so a crash loses that run rather than repeating
    /// it, and runs missed while asleep or down happen once.
    async fn tick(self: &Arc<Self>) -> Result<(), StoreError> {
        let now = now_ms();
        for due in self.store.due_schedules(now).await? {
            let next = due.spec.next_after(now, &self.zone);
            let Some(mut claimed) = self
                .store
                .claim_schedule(&due.id, due.next_run_at, next)
                .await?
            else {
                tracing::info!("schedule {} changed before it ran", due.id);
                continue;
            };
            claimed.last_run = due.last_run;
            let due_at = due.next_run_at.unwrap_or(now);
            // A slow agent start must not hold the other runs back.
            let scheduler = Arc::clone(self);
            tokio::spawn(async move {
                let id = claimed.id.clone();
                if let Err(error) = scheduler.fire(claimed, due_at).await {
                    tracing::error!(
                        "recording a run of schedule {} failed: {}",
                        id,
                        error.message
                    );
                }
            });
        }
        Ok(())
    }

    /// Runs schedules as they come due until aborted.
    pub(crate) fn start(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            self.replan().await;
            tracing::info!("scheduler started");
            loop {
                if let Err(error) = self.tick().await {
                    tracing::error!("running due schedules failed: {}", error);
                }
                let next = self.store.next_schedule_run().await.ok().flatten();
                let wait = next.map_or(LONGEST_WAIT, |at| {
                    Duration::from_millis(
                        u64::try_from(at - now_ms()).unwrap_or_default(),
                    )
                    .clamp(SHORTEST_WAIT, LONGEST_WAIT)
                });
                tokio::select! {
                    () = tokio::time::sleep(wait) => {}
                    () = self.wake.notified() => {}
                }
            }
        })
    }
}
