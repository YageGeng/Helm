//! Teams (`docs/specs/M5-agents.md` §6): saved teams, and their runs on
//! tasks. The task's conversation is the leader; a member's work is a
//! delegation of it, so [`Delegations`] schedules, starts and delivers it.

use std::fmt;
use std::sync::Arc;

use helm_agents::find_adapter;
use helm_protocol::core::{
    CoreEvent, RpcError, SaveTeam, TeamDispatch, TeamFinish,
};
use helm_protocol::delegation::{
    AgentCall, CallId, CallState, MAX_CALL_INSTRUCTION, MAX_CALL_RESULT,
};
use helm_protocol::model::{
    Conversation, ConversationId, NewConversation, Task, TaskId, TaskStatus,
};
use helm_protocol::team::{
    MAX_MEMBER_ROLE, MAX_MEMBERS, MAX_TEAM_DESCRIPTION, MAX_TEAM_INSTRUCTIONS,
    MAX_TEAM_NAME, MIN_MEMBERS, Team, TeamId, TeamMember, TeamRoster, TeamRun,
    TeamRunState,
};
use helm_store::{Store, now_ms};
use tokio::sync::{Mutex, broadcast};

use crate::delegations::Delegations;
use crate::profiles::{checked, locked_options};

/// What the leader is told before the task (§6.2): it coordinates only.
pub(crate) struct Lead<'a>(pub(crate) &'a Team);

impl fmt::Display for Lead<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let team = self.0;
        writeln!(
            f,
            "You lead the team \"{}\" on this task. You only coordinate: do \
             not change files yourself. Hand work to a member with the helm \
             MCP tool team_dispatch, then end your turn; each member does one \
             work at a time and only one member writes at a time. Results \
             come back to you as a message. When all work is done and \
             checked, call team_finish with a summary for the user.",
            team.name
        )?;
        let instructions = team.instructions.trim();
        if !instructions.is_empty() {
            writeln!(f, "\nHow the team works:\n{instructions}")?;
        }
        writeln!(f, "\nMembers (member_id: name, mode, role):")?;
        for member in &team.members {
            let mode = if member.read_only {
                "read-only"
            } else {
                "can write"
            };
            writeln!(
                f,
                "- {}: {}, {mode}, {}",
                member.id,
                member.name,
                member.role.trim()
            )?;
        }
        Ok(())
    }
}

/// What a member is told before each work (§6.2).
struct Seat<'a> {
    team: &'a Team,
    member: &'a TeamMember,
}

impl fmt::Display for Seat<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "You are \"{}\", a member of the team \"{}\" working on a task in \
             this folder. The team's leader gives you this work. Do it and \
             answer with concrete results, the evidence for them and how you \
             checked them. Do not delegate it; team_roster shows the team.",
            self.member.name, self.team.name
        )?;
        let role = self.member.role.trim();
        if !role.is_empty() {
            writeln!(f, "Your role: {role}")?;
        }
        let instructions = self.team.instructions.trim();
        if !instructions.is_empty() {
            writeln!(f, "How the team works:\n{instructions}")?;
        }
        Ok(())
    }
}

/// `new`, the conversation of a task `team` carries out, as its leader:
/// the leader's agent and settings, always read-only.
pub(crate) fn led_by(team: &Team, mut new: NewConversation) -> NewConversation {
    let leader = &team.leader;
    new.agent_id = leader.agent_id.clone();
    new.options =
        locked_options(leader.options.clone(), &leader.agent_id, true);
    new.profile_id = leader.profile_id.clone();
    new
}

/// Saves teams and runs them through delegations.
pub(crate) struct Teams {
    store: Store,
    events: broadcast::Sender<CoreEvent>,
    delegations: Arc<Delegations>,
    /// A save checks the names in use, then writes.
    saving: Mutex<()>,
}

impl Teams {
    /// Teams kept in `store`, told through `events`, working through
    /// `delegations`.
    pub(crate) fn new(
        store: Store,
        events: broadcast::Sender<CoreEvent>,
        delegations: Arc<Delegations>,
    ) -> Self {
        Self {
            store,
            events,
            delegations,
            saving: Mutex::new(()),
        }
    }

    /// `team.list`.
    pub(crate) async fn list(&self) -> Result<Vec<Team>, RpcError> {
        Ok(self.store.list_teams().await?)
    }

    /// `member` checked for its team (§6.1): a name, a role, and an agent
    /// Helm knows, the profile's when it has one; one that must be
    /// read-only only on an agent that has such a mode.
    async fn member(
        &self,
        mut member: TeamMember,
        read_only: bool,
    ) -> Result<TeamMember, RpcError> {
        member.name =
            checked(&member.name, MAX_TEAM_NAME, true, "a member's name")?;
        member.role = checked(&member.role, MAX_MEMBER_ROLE, false, "a role")?;
        if member.id.trim().is_empty() {
            member.id = uuid::Uuid::new_v4().simple().to_string();
        }
        if let Some(id) = &member.profile_id {
            let profile = self
                .store
                .profile(id)
                .await?
                .filter(|profile| profile.archived_at.is_none())
                .ok_or_else(|| {
                    RpcError::refused(format!(
                        "{}'s profile is gone",
                        member.name
                    ))
                })?;
            member.agent_id = profile.agent_id;
        }
        let adapter = find_adapter(&member.agent_id).ok_or_else(|| {
            RpcError::refused(format!("unknown agent {}", member.agent_id))
        })?;
        member.read_only |= read_only;
        if member.read_only && adapter.read_only_options().is_none() {
            return Err(RpcError::refused(format!(
                "{} cannot be kept read-only on {}",
                member.name,
                adapter.name()
            )));
        }
        Ok(member)
    }

    /// `team.save`: checked as §6.1 says; the leader is made read-only.
    pub(crate) async fn save(&self, save: SaveTeam) -> Result<Team, RpcError> {
        let name = checked(&save.name, MAX_TEAM_NAME, true, "the name")?;
        let description = checked(
            &save.description,
            MAX_TEAM_DESCRIPTION,
            false,
            "the description",
        )?;
        let instructions = checked(
            &save.instructions,
            MAX_TEAM_INSTRUCTIONS,
            false,
            "the instructions",
        )?;
        if !(MIN_MEMBERS..=MAX_MEMBERS).contains(&save.members.len()) {
            return Err(RpcError::refused(format!(
                "a team has {MIN_MEMBERS} to {MAX_MEMBERS} members besides its leader"
            )));
        }
        let leader = self.member(save.leader, true).await?;
        let mut members = Vec::with_capacity(save.members.len());
        for member in save.members {
            members.push(self.member(member, false).await?);
        }
        if members.iter().all(|member| member.read_only) {
            return Err(RpcError::refused(
                "a team needs a member that can write",
            ));
        }
        let mut seen: Vec<(String, String)> = Vec::new();
        for member in std::iter::once(&leader).chain(&members) {
            let key = (member.id.clone(), member.name.to_lowercase());
            if seen.iter().any(|(id, name)| *id == key.0 || *name == key.1) {
                return Err(RpcError::refused(format!(
                    "two members are called {}",
                    member.name
                )));
            }
            seen.push(key);
        }
        let _saving = self.saving.lock().await;
        if self.store.team_name_taken(&name, save.id.as_ref()).await? {
            return Err(RpcError::refused(format!("a team is called {name}")));
        }
        let earlier = match &save.id {
            Some(id) => Some(self.existing(id).await?),
            None => None,
        };
        let now = now_ms();
        let team = Team::builder()
            .id(save.id.unwrap_or_else(TeamId::random))
            .name(name)
            .description(description)
            .instructions(instructions)
            .leader(leader)
            .members(members)
            .created_at(earlier.as_ref().map_or(now, |team| team.created_at))
            .updated_at(now)
            .archived_at(earlier.and_then(|team| team.archived_at))
            .build();
        self.write(&team).await
    }

    /// `team.archive`: no new task takes it; running ones go on.
    pub(crate) async fn archive(&self, id: &TeamId) -> Result<Team, RpcError> {
        let _saving = self.saving.lock().await;
        let mut team = self.existing(id).await?;
        if team.archived_at.is_some() {
            return Ok(team);
        }
        team.archived_at = Some(now_ms());
        tracing::info!("archiving team {} ({})", team.id, team.name);
        self.write(&team).await
    }

    /// Team `id`, or `NOT_FOUND`.
    async fn existing(&self, id: &TeamId) -> Result<Team, RpcError> {
        self.store.team(id).await?.ok_or_else(|| {
            RpcError::new(RpcError::NOT_FOUND, format!("team {id}"))
        })
    }

    /// Stores `team` and tells clients.
    async fn write(&self, team: &Team) -> Result<Team, RpcError> {
        let saved = self.store.save_team(team).await?;
        let _ = self.events.send(CoreEvent::TeamChanged(saved.clone()));
        Ok(saved)
    }

    /// The team task `task` names, refused when archived; `None` without
    /// one. Read before the task starts.
    pub(crate) async fn of_task(
        &self,
        task: &Task,
    ) -> Result<Option<Team>, RpcError> {
        let Some(id) = &task.team_id else {
            return Ok(None);
        };
        let team = self.existing(id).await?;
        if team.archived_at.is_some() {
            return Err(RpcError::refused(format!(
                "team {} is archived",
                team.name
            )));
        }
        Ok(Some(team))
    }

    /// Records `team`'s run on `task`, which just started in
    /// `conversation_id`.
    pub(crate) async fn begin(
        &self,
        task: &Task,
        team: &Team,
        conversation_id: &ConversationId,
    ) -> Result<TeamRun, RpcError> {
        let now = now_ms();
        let run = TeamRun::builder()
            .task_id(task.id.clone())
            .team_id(team.id.clone())
            .conversation_id(conversation_id.clone())
            .created_at(now)
            .updated_at(now)
            .build();
        let run = self.store.insert_team_run(&run).await?;
        tracing::info!(
            "team {} runs task {} as {}",
            team.name,
            task.id,
            run.id
        );
        let _ = self.events.send(CoreEvent::TeamRunChanged(run.clone()));
        Ok(run)
    }

    /// The run `conversation` takes part in, with whether it leads it:
    /// the task's own conversation leads, a member's work is its child.
    async fn run_of(
        &self,
        conversation: &Conversation,
    ) -> Result<Option<(TeamRun, bool)>, RpcError> {
        if let Some(run) = self.store.team_run_led_in(&conversation.id).await? {
            return Ok(Some((run, true)));
        }
        let Some(parent) = &conversation.parent_id else {
            return Ok(None);
        };
        Ok(self
            .store
            .team_run_led_in(parent)
            .await?
            .map(|run| (run, false)))
    }

    /// The team tools `conversation` has: (roster, dispatch and finish).
    pub(crate) async fn toolsets(
        &self,
        conversation: &Conversation,
    ) -> Result<(bool, bool), RpcError> {
        Ok(match self.run_of(conversation).await? {
            Some((run, leads)) => {
                (true, leads && run.state == TeamRunState::Running)
            }
            None => (false, false),
        })
    }

    /// `mcp.team_roster`: the team, its run and the works so far.
    pub(crate) async fn roster(
        &self,
        id: &ConversationId,
    ) -> Result<TeamRoster, RpcError> {
        let conversation = self.store.existing_conversation(id).await?;
        let (run, _) = self.run_of(&conversation).await?.ok_or_else(|| {
            RpcError::refused("this conversation is in no team")
        })?;
        let team = self.existing(&run.team_id).await?;
        let works = self
            .store
            .agent_calls(&run.conversation_id)
            .await?
            .into_iter()
            .filter(|call| call.member_id.is_some())
            .collect();
        Ok(TeamRoster { team, run, works })
    }

    /// The running run `leader` leads, with its team; refused otherwise.
    async fn led(
        &self,
        leader: &ConversationId,
    ) -> Result<(TeamRun, Team), RpcError> {
        let run = self
            .store
            .team_run_led_in(leader)
            .await?
            .filter(|run| run.state == TeamRunState::Running)
            .ok_or_else(|| {
                RpcError::refused("only a running team's leader can do that")
            })?;
        let team = self.existing(&run.team_id).await?;
        Ok((run, team))
    }

    /// `mcp.team_dispatch`: hands a member a work; it starts when the
    /// member and, for writing, the folder are free.
    pub(crate) async fn dispatch(
        &self,
        leader: &ConversationId,
        dispatch: TeamDispatch,
    ) -> Result<AgentCall, RpcError> {
        let (_, team) = self.led(leader).await?;
        let member = team
            .members
            .iter()
            .find(|member| member.id == dispatch.member_id)
            .ok_or_else(|| {
                let ids: Vec<&str> =
                    team.members.iter().map(|m| m.id.as_str()).collect();
                RpcError::refused(format!(
                    "no member {}; the members are {}",
                    dispatch.member_id,
                    ids.join(", ")
                ))
            })?;
        let instruction = checked(
            &dispatch.instruction,
            MAX_CALL_INSTRUCTION,
            true,
            "the instruction",
        )?;
        let works = self.store.agent_calls(leader).await?;
        let retry_of = match dispatch.retry_of {
            Some(id) => {
                let id = CallId(id);
                let earlier = works.iter().find(|call| call.id == id);
                let retriable = earlier.is_some_and(|call| {
                    call.member_id.as_deref() == Some(member.id.as_str())
                        && matches!(
                            call.state,
                            CallState::Failed | CallState::Cancelled
                        )
                });
                if !retriable {
                    return Err(RpcError::refused(format!(
                        "{id} is not a failed or cancelled work of {}",
                        member.name
                    )));
                }
                Some(id)
            }
            None => None,
        };
        // Its own settings, or its profile's as they now are.
        let options = match &member.profile_id {
            Some(id) => self.store.profile(id).await?.map_or_else(
                || member.options.clone(),
                |profile| profile.options,
            ),
            None => member.options.clone(),
        };
        let call = AgentCall::builder()
            .parent_id(leader.clone())
            .profile_id(member.profile_id.clone())
            .agent_id(member.agent_id.clone())
            .options(locked_options(
                options,
                &member.agent_id,
                member.read_only,
            ))
            .member_id(Some(member.id.clone()))
            .retry_of(retry_of)
            .preamble(Some(
                Seat {
                    team: &team,
                    member,
                }
                .to_string(),
            ))
            .instruction(instruction)
            // Named by `hand_out`, under its gate.
            .call_ref(String::new())
            .read_only(member.read_only)
            .created_at(now_ms())
            .build();
        self.delegations.hand_out(call, &member.name).await
    }

    /// `team_work.retry`: the user hands a failed work to its member
    /// again; it starts at once when it may.
    pub(crate) async fn retry(
        &self,
        id: &CallId,
    ) -> Result<AgentCall, RpcError> {
        let call = self.store.agent_call(id).await?.ok_or_else(|| {
            RpcError::new(RpcError::NOT_FOUND, format!("work {id}"))
        })?;
        let Some(member_id) = call.member_id.clone() else {
            return Err(RpcError::refused("only a team's work is tried again"));
        };
        let dispatch = TeamDispatch {
            member_id,
            instruction: call.instruction.clone(),
            retry_of: Some(id.0.clone()),
        };
        self.dispatch(&call.parent_id, dispatch).await
    }

    /// `mcp.team_finish`: with no work open or failed unretried, the run
    /// and its task go to review.
    pub(crate) async fn finish(
        &self,
        leader: &ConversationId,
        finish: TeamFinish,
    ) -> Result<TeamRun, RpcError> {
        let (run, _) = self.led(leader).await?;
        let summary =
            checked(&finish.summary, MAX_CALL_RESULT, true, "the summary")?;
        let works: Vec<AgentCall> = self
            .store
            .agent_calls(leader)
            .await?
            .into_iter()
            .filter(|call| call.member_id.is_some())
            .collect();
        if works.iter().any(|call| !call.state.is_ended()) {
            return Err(RpcError::refused(
                "some work is still queued or running",
            ));
        }
        let unretried = works.iter().find(|call| {
            call.state == CallState::Failed
                && !works
                    .iter()
                    .any(|later| later.retry_of.as_ref() == Some(&call.id))
        });
        if let Some(failed) = unretried {
            return Err(RpcError::refused(format!(
                "work {} failed; retry it with retry_of first",
                failed.id
            )));
        }
        let run = self
            .store
            .set_team_run_state(&run.id, TeamRunState::Review, Some(&summary))
            .await?;
        tracing::info!(
            "team run {} finished; task {} goes to review",
            run.id,
            run.task_id
        );
        let _ = self.events.send(CoreEvent::TeamRunChanged(run.clone()));
        // The leader calls this in its turn, which the user's submit waits
        // out; the leader's word is enough here.
        let task = self
            .store
            .set_task_status(&run.task_id, TaskStatus::Review)
            .await?;
        let _ = self.events.send(CoreEvent::TaskChanged(task));
        Ok(run)
    }

    /// Task `task` was cancelled or marked done: a running run ends and
    /// its open works stop.
    pub(crate) async fn task_ended(&self, task: &Task) {
        let run = match self.store.team_run_of_task(&task.id).await {
            Ok(Some(run)) if run.state == TeamRunState::Running => run,
            Ok(_) => return,
            Err(error) => {
                tracing::warn!(
                    "reading the team run of {} failed: {}",
                    task.id,
                    error
                );
                return;
            }
        };
        match self
            .store
            .set_team_run_state(&run.id, TeamRunState::Cancelled, None)
            .await
        {
            Ok(run) => {
                let _ = self.events.send(CoreEvent::TeamRunChanged(run));
            }
            Err(error) => {
                tracing::warn!(
                    "cancelling team run {} failed: {}",
                    run.id,
                    error
                );
            }
        }
        let open = match self.store.agent_calls(&run.conversation_id).await {
            Ok(calls) => {
                calls.into_iter().filter(|call| !call.state.is_ended())
            }
            Err(error) => {
                tracing::warn!(
                    "reading the works of {} failed: {}",
                    run.id,
                    error
                );
                return;
            }
        };
        for call in open {
            if let Err(error) = self
                .delegations
                .cancel(&call.id, Some(&run.conversation_id))
                .await
            {
                tracing::warn!(
                    "cancelling work {} failed: {}",
                    call.id,
                    error.message
                );
            }
        }
    }

    /// `team_run.get`.
    pub(crate) async fn run_of_task(
        &self,
        task: &TaskId,
    ) -> Result<Option<TeamRun>, RpcError> {
        Ok(self.store.team_run_of_task(task).await?)
    }
}
