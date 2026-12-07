//! Delegation (`docs/specs/M5-agents.md` §5): a conversation hands a
//! subtask to a profile or an agent, which runs it in a hidden child
//! conversation; the child's last message goes back to the parent.

use std::fmt;
use std::sync::Arc;

use helm_agents::find_adapter;
use helm_protocol::core::{
    AgentDispatch, CoreEvent, Delivery, RpcError, SendMessage,
};
use helm_protocol::delegation::{
    AgentCall, CallId, CallResult, CallState, CallTarget, MAX_CALL_INSTRUCTION,
    MAX_CALL_REF, MAX_CALL_RESULT, MAX_OPEN_CALLS, RESULTS_LEAD,
};
use helm_protocol::model::{
    Conversation, ConversationId, ConversationKind, NewConversation,
};
use helm_protocol::profile::{AgentProfile, ProfileId};
use helm_store::{Store, StoreError, now_ms};
use tokio::sync::{Mutex, broadcast, mpsc};

use crate::profiles::{checked, locked_options};
use crate::session::Sessions;

/// Whether `conversation`'s agent is kept from changing files, by its
/// current settings; an unknown agent counts as read-only.
pub(crate) fn read_only(conversation: &Conversation) -> bool {
    find_adapter(&conversation.agent_id)
        .is_none_or(|adapter| adapter.read_only(&conversation.options))
}

/// Makes, starts, ends and delivers delegations.
pub(crate) struct Delegations {
    store: Store,
    events: broadcast::Sender<CoreEvent>,
    sessions: Arc<Sessions>,
    /// Checks then writes: one change at a time keeps the cap on open
    /// calls and the one-writer rule.
    gate: Mutex<()>,
}

/// The first message of a child conversation (§5.3).
struct Subtask<'a>(&'a AgentCall);

impl fmt::Display for Subtask<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0.preamble {
            Some(preamble) => writeln!(f, "{preamble}")?,
            None => writeln!(
                f,
                "This is a subtask another agent delegated to you. Do it \
                 and answer with concrete results, the evidence for them and \
                 how you checked them. Do not delegate it further."
            )?,
        }
        if self.0.read_only {
            writeln!(
                f,
                "It is read-only: do not change files and do not run \
                 commands that change anything."
            )?;
        }
        write!(f, "\n{}", self.0.instruction)
    }
}

/// The message that brings ended delegations back to their parent.
struct Results<'a>(&'a [AgentCall]);

impl fmt::Display for Results<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let entries: Vec<CallResult> =
            self.0.iter().map(CallResult::from).collect();
        let json = serde_json::to_string(&entries)
            .map_err(|_unserializable| fmt::Error)?;
        write!(
            f,
            "{RESULTS_LEAD}{json}\nWeigh the results and go on with the \
             original task."
        )
    }
}

/// The queued calls of one parent that may start now, oldest first:
/// read-only ones always; one writing call, and only while the parent is
/// idle and no other writes, so one agent at a time changes the folder.
/// A team member does one work at a time.
fn startable(calls: Vec<AgentCall>, parent_busy: bool) -> Vec<AgentCall> {
    let running = || calls.iter().filter(|c| c.state == CallState::Running);
    let mut writing = parent_busy || running().any(|call| !call.read_only);
    let mut working: Vec<String> = running()
        .filter_map(|call| call.member_id.clone())
        .collect();
    calls
        .into_iter()
        .filter(|call| call.state == CallState::Queued)
        .filter(|call| {
            let member_busy = call
                .member_id
                .as_ref()
                .is_some_and(|member| working.contains(member));
            if member_busy || (!call.read_only && writing) {
                return false;
            }
            writing |= !call.read_only;
            working.extend(call.member_id.clone());
            true
        })
        .collect()
}

impl Delegations {
    /// Delegations kept in `store`, told through `events`, run through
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
            gate: Mutex::new(()),
        }
    }

    /// Whether `conversation` may delegate (§5.1): only one level, so
    /// not a child, nor a discussion, nor what a schedule started, nor an
    /// archived one, nor a team's leader.
    pub(crate) async fn may_delegate(
        store: &Store,
        conversation: &Conversation,
    ) -> Result<bool, StoreError> {
        if conversation.parent_id.is_some()
            || conversation.archived_at.is_some()
            || conversation.kind == ConversationKind::Discussion
        {
            return Ok(false);
        }
        // A team's leader hands out work with the team tools instead.
        if store.team_run_led_in(&conversation.id).await?.is_some() {
            return Ok(false);
        }
        Ok(!store.conversation_scheduled(&conversation.id).await?)
    }

    /// Ends what an earlier core left running, sends what it left
    /// undelivered and starts what it left queued.
    pub(crate) async fn restore(&self) {
        let left = async {
            let running = self.store.calls_in(CallState::Running).await?;
            let queued = self.store.calls_in(CallState::Queued).await?;
            Ok::<_, StoreError>((running, queued))
        };
        let (running, queued) = match left.await {
            Ok(left) => left,
            Err(error) => {
                tracing::error!(
                    "reading delegations to restore failed: {}",
                    error
                );
                return;
            }
        };
        let mut parents = Vec::new();
        for call in running {
            tracing::info!("delegation {} was cut off by a restart", call.id);
            self.end(
                &call,
                CallState::Failed,
                (None, Some("Helm restarted while it ran")),
                false,
            )
            .await;
            parents.push(call.parent_id);
        }
        parents.extend(queued.into_iter().map(|call| call.parent_id));
        parents.sort();
        parents.dedup();
        for parent in parents {
            self.settle(&parent).await;
        }
    }

    /// Follows turn ends until the core stops.
    pub(crate) fn follow(
        self: Arc<Self>,
        mut turn_ends: mpsc::UnboundedReceiver<ConversationId>,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            while let Some(id) = turn_ends.recv().await {
                self.turn_ended(&id).await;
            }
        })
    }

    /// `id`'s turn ended: a child's delegation ends with it, a parent
    /// hears of what ended unheard (a call that failed to start), and may
    /// start the writing delegation it queued.
    async fn turn_ended(&self, id: &ConversationId) {
        match self.store.running_call_of(id).await {
            Ok(Some(call)) => self.finish(&call, id).await,
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(
                    "reading the delegation of {} failed: {}",
                    id,
                    error
                );
            }
        }
        self.settle(id).await;
    }

    /// Whom `parent` may delegate to (§5.1): a profile's chat only the
    /// profiles it may call; a plain chat every profile, and every agent
    /// as it is. `shortcut:` quotas are not checked; refuse an agent whose
    /// account ran out once quotas are known per agent.
    async fn allowed(
        &self,
        parent: &Conversation,
    ) -> Result<(Vec<AgentProfile>, bool), RpcError> {
        let own = match &parent.profile_id {
            Some(id) => self.store.profile(id).await?,
            None => None,
        };
        let profiles = self
            .store
            .list_profiles()
            .await?
            .into_iter()
            .filter(|profile| profile.archived_at.is_none())
            .filter(|profile| match &own {
                None => true,
                Some(own) => {
                    own.id != profile.id
                        && own.callable.as_ref().is_none_or(|callable| {
                            callable.contains(&profile.id)
                        })
                }
            })
            .collect();
        Ok((profiles, parent.profile_id.is_none()))
    }

    /// `mcp.agent_list`.
    pub(crate) async fn targets(
        &self,
        parent_id: &ConversationId,
    ) -> Result<Vec<CallTarget>, RpcError> {
        let parent = self.parent(parent_id).await?;
        let (profiles, plain_agents) = self.allowed(&parent).await?;
        let mut targets: Vec<CallTarget> = profiles
            .into_iter()
            .map(|profile| CallTarget {
                profile_id: Some(profile.id),
                agent_id: profile.agent_id,
                name: profile.name,
                description: profile.description,
                read_only: profile.read_only,
            })
            .collect();
        if plain_agents {
            targets.extend(
                helm_agents::ADAPTERS
                    .iter()
                    .filter(|adapter| adapter.available())
                    .map(|adapter| CallTarget {
                        profile_id: None,
                        agent_id: adapter.id().to_owned(),
                        name: adapter.name().to_owned(),
                        description: "The agent as it is, without a role."
                            .to_owned(),
                        read_only: true,
                    }),
            );
        }
        Ok(targets)
    }

    /// `parent_id`, refused unless it may delegate.
    async fn parent(
        &self,
        parent_id: &ConversationId,
    ) -> Result<Conversation, RpcError> {
        let parent = self.store.existing_conversation(parent_id).await?;
        if !Self::may_delegate(&self.store, &parent).await? {
            tracing::warn!("{} may not delegate", parent_id);
            return Err(RpcError::refused(
                "this conversation cannot delegate: a delegated, scheduled \
                 or archived conversation works on its own",
            ));
        }
        Ok(parent)
    }

    /// `mcp.agent_dispatch`: records the delegation and starts a read-only
    /// one at once; a writing one waits for the parent's turn to end.
    pub(crate) async fn dispatch(
        &self,
        parent_id: &ConversationId,
        dispatch: AgentDispatch,
    ) -> Result<AgentCall, RpcError> {
        let parent = self.parent(parent_id).await?;
        let instruction = checked(
            &dispatch.instruction,
            MAX_CALL_INSTRUCTION,
            true,
            "instruction",
        )?;
        let call_ref = checked(&dispatch.call_ref, MAX_CALL_REF, true, "ref")?;
        let profile_id = dispatch.profile_id.clone().map(ProfileId);
        let _gate = self.gate.lock().await;
        if let Some(earlier) =
            self.store.call_by_ref(parent_id, &call_ref).await?
        {
            let same = earlier.instruction == instruction
                && earlier.profile_id == profile_id
                && dispatch
                    .agent_id
                    .as_ref()
                    .is_none_or(|agent| *agent == earlier.agent_id);
            if !same {
                tracing::warn!(
                    "{} sent ref {} again for another task",
                    parent_id,
                    call_ref
                );
                return Err(RpcError::refused(format!(
                    "ref {call_ref} was used for another delegation"
                )));
            }
            tracing::info!(
                "{} sent ref {} again; returning {}",
                parent_id,
                call_ref,
                earlier.id
            );
            return Ok(earlier);
        }
        let (agent_id, options, read_only) =
            self.target(&parent, &dispatch, profile_id.as_ref()).await?;
        let open = self
            .store
            .agent_calls(parent_id)
            .await?
            .iter()
            .filter(|call| !call.state.is_ended())
            .count();
        if open >= MAX_OPEN_CALLS {
            tracing::warn!(
                "{} has {} delegations open; refused another",
                parent_id,
                open
            );
            return Err(RpcError::refused(format!(
                "at most {MAX_OPEN_CALLS} delegations may be open at once"
            )));
        }
        let call = AgentCall::builder()
            .parent_id(parent_id.clone())
            .profile_id(profile_id)
            .options(locked_options(options, &agent_id, read_only))
            .agent_id(agent_id)
            .instruction(instruction)
            .call_ref(call_ref)
            .read_only(read_only)
            .created_at(now_ms())
            .build();
        self.record(call).await
    }

    /// Hands team member `member` `call` (§6.2): named `{member} #n`, the
    /// leader's n-th work, under the gate so two at once never share a
    /// name; refused past the open cap; started when its member and, for
    /// writing, the folder are free.
    pub(crate) async fn hand_out(
        &self,
        mut call: AgentCall,
        member: &str,
    ) -> Result<AgentCall, RpcError> {
        let _gate = self.gate.lock().await;
        let calls = self.store.agent_calls(&call.parent_id).await?;
        let open = calls.iter().filter(|c| !c.state.is_ended()).count();
        if open >= MAX_OPEN_CALLS {
            tracing::warn!(
                "{} has {} works open; refused another",
                call.parent_id,
                open
            );
            return Err(RpcError::refused(format!(
                "at most {MAX_OPEN_CALLS} works may be open at once"
            )));
        }
        call.call_ref = format!("{member} #{}", calls.len() + 1);
        let call = self.record(call).await?;
        self.start_ready(&call.parent_id).await;
        Ok(self.store.agent_call(&call.id).await?.unwrap_or(call))
    }

    /// Writes `call`; a plain read-only one starts at once, the rest wait
    /// for [`startable`]. The caller holds the gate.
    async fn record(&self, call: AgentCall) -> Result<AgentCall, RpcError> {
        let call = self.store.insert_call(&call).await?;
        tracing::info!(
            "{} delegated {} to {} (read-only: {}, member: {:?})",
            call.parent_id,
            call.id,
            call.agent_id,
            call.read_only,
            call.member_id
        );
        self.tell(&call);
        if call.read_only && call.member_id.is_none() {
            return self.start(call).await;
        }
        Ok(call)
    }

    /// The agent `dispatch` goes to, the settings its child starts with
    /// and whether it is read-only: one of
    /// the parent's allowed targets; read-only when the parent, the
    /// profile or the call is.
    async fn target(
        &self,
        parent: &Conversation,
        dispatch: &AgentDispatch,
        profile_id: Option<&ProfileId>,
    ) -> Result<(String, serde_json::Value, bool), RpcError> {
        let (profiles, plain_agents) = self.allowed(parent).await?;
        let parent_read_only = read_only(parent);
        match (profile_id, &dispatch.agent_id) {
            (Some(id), None) => {
                let profile = profiles
                    .into_iter()
                    .find(|profile| profile.id == *id)
                    .ok_or_else(|| {
                        RpcError::refused(format!(
                            "profile {id} is not one this conversation may \
                             delegate to; see agent_list"
                        ))
                    })?;
                let read_only = parent_read_only
                    || profile.read_only
                    || dispatch.read_only.unwrap_or(false);
                Ok((profile.agent_id, profile.options, read_only))
            }
            (None, Some(agent_id)) => {
                let known = find_adapter(agent_id)
                    .is_some_and(|adapter| adapter.available());
                if !plain_agents || !known {
                    return Err(RpcError::refused(format!(
                        "agent {agent_id} is not one this conversation may \
                         delegate to; see agent_list"
                    )));
                }
                let read_only =
                    parent_read_only || dispatch.read_only.unwrap_or(true);
                Ok((agent_id.clone(), serde_json::json!({}), read_only))
            }
            _ => Err(RpcError::refused(
                "give exactly one of profile_id and agent_id",
            )),
        }
    }

    /// Starts `call` in a new child conversation and sends it its subtask
    /// from a task of its own: the agent may take a while to start.
    async fn start(&self, call: AgentCall) -> Result<AgentCall, RpcError> {
        let parent = self.store.existing_conversation(&call.parent_id).await?;
        let title: String = call
            .instruction
            .lines()
            .next()
            .unwrap_or_default()
            .chars()
            .take(60)
            .collect();
        let mut new = NewConversation::builder()
            .kind(ConversationKind::Chat)
            .agent_id(call.agent_id.clone())
            .parent_id(parent.id.clone())
            .title(title)
            .options(call.options.clone())
            .build();
        new.project_id = parent.project_id.clone();
        new.profile_id = call.profile_id.clone();
        let child = self.store.create_conversation(new).await?;
        // The child works where its parent does, a task's worktree too.
        if let Some(worktree) = &parent.worktree {
            self.store
                .set_conversation_worktree(
                    &child.id,
                    Some(worktree),
                    parent.branch.as_deref().unwrap_or_default(),
                )
                .await?;
        }
        let Some(started) = self.store.start_call(&call.id, &child.id).await?
        else {
            tracing::info!("delegation {} ended before it started", call.id);
            return Ok(call);
        };
        tracing::info!("delegation {} runs in {}", started.id, child.id);
        self.tell(&started);
        let send = SendMessage::builder()
            .conversation_id(child.id)
            .text(Subtask(&started).to_string())
            .build();
        let sessions = Arc::clone(&self.sessions);
        let store = self.store.clone();
        let events = self.events.clone();
        let id = started.id.clone();
        let parent_id = started.parent_id.clone();
        tokio::spawn(async move {
            if let Err(error) = sessions.send(send).await {
                tracing::warn!(
                    "starting delegation {} failed: {}",
                    id,
                    error.message
                );
                if let Ok(Some(failed)) = store
                    .end_call(
                        &id,
                        CallState::Failed,
                        (None, Some(&error.message)),
                        false,
                    )
                    .await
                {
                    let _ = events.send(CoreEvent::AgentCallChanged(failed));
                }
                // As if the parent's turn ended: it hears of the failure
                // even when idle, through the same path as other results.
                sessions.turn_ended(&parent_id);
            }
        });
        Ok(started)
    }

    /// Starts what `parent_id` queued and may now run: read-only calls at
    /// once, a writing one when the parent is idle and no other writes.
    async fn pump(&self, parent_id: &ConversationId) {
        let _gate = self.gate.lock().await;
        self.start_ready(parent_id).await;
    }

    /// Starts what [`startable`] lets of `parent_id`'s queued calls. The
    /// caller holds the gate.
    async fn start_ready(&self, parent_id: &ConversationId) {
        let ready = async {
            let calls = self.store.agent_calls(parent_id).await?;
            let busy = self
                .store
                .conversation(parent_id)
                .await?
                .is_none_or(|parent| parent.status.is_busy());
            Ok::<_, StoreError>((calls, busy))
        };
        let (calls, busy) = match ready.await {
            Ok(ready) => ready,
            Err(error) => {
                tracing::warn!(
                    "reading the delegations of {} failed: {}",
                    parent_id,
                    error
                );
                return;
            }
        };
        for call in startable(calls, busy) {
            let id = call.id.clone();
            if let Err(error) = self.start(call).await {
                tracing::warn!(
                    "starting delegation {} failed: {}",
                    id,
                    error.message
                );
                self.end_by_id(&id, (None, Some(&error.message))).await;
            }
        }
    }

    /// Fails delegation `id` with `outcome`, telling clients.
    async fn end_by_id(
        &self,
        id: &CallId,
        outcome: (Option<&str>, Option<&str>),
    ) {
        match self
            .store
            .end_call(id, CallState::Failed, outcome, false)
            .await
        {
            Ok(Some(call)) => self.tell(&call),
            Ok(None) => {}
            Err(error) => {
                tracing::warn!("failing delegation {} failed: {}", id, error)
            }
        }
    }

    /// The child `child_id` of `call` ended its turn: the call ends with
    /// the child's last message, the child stops and the parent hears.
    async fn finish(&self, call: &AgentCall, child_id: &ConversationId) {
        let outcome = async {
            let child = self.store.existing_conversation(child_id).await?;
            let text = self.store.last_agent_message(child_id).await?;
            Ok::<_, StoreError>((child, text))
        };
        let (state, result, error) = match outcome.await {
            Ok((child, _))
                if child.status
                    == helm_protocol::model::ConversationStatus::Failed =>
            {
                (
                    CallState::Failed,
                    None,
                    Some("the subtask's turn failed".to_owned()),
                )
            }
            Ok((_, text)) => {
                let text: String = text
                    .unwrap_or_default()
                    .chars()
                    .take(MAX_CALL_RESULT)
                    .collect();
                (CallState::Completed, Some(text), None)
            }
            Err(error) => {
                tracing::warn!(
                    "reading the result of {} failed: {}",
                    call.id,
                    error
                );
                (CallState::Failed, None, Some(error.to_string()))
            }
        };
        tracing::info!("delegation {} ended: {:?}", call.id, state);
        self.end(call, state, (result.as_deref(), error.as_deref()), false)
            .await;
        self.sessions.stop(child_id).await;
        self.settle(&call.parent_id).await;
    }

    /// Ends `call` in `state`, telling clients; stops nothing.
    async fn end(
        &self,
        call: &AgentCall,
        state: CallState,
        outcome: (Option<&str>, Option<&str>),
        delivered: bool,
    ) -> Option<AgentCall> {
        match self
            .store
            .end_call(&call.id, state, outcome, delivered)
            .await
        {
            Ok(ended) => {
                if let Some(ended) = &ended {
                    self.tell(ended);
                }
                ended
            }
            Err(error) => {
                tracing::warn!(
                    "ending delegation {} failed: {}",
                    call.id,
                    error
                );
                None
            }
        }
    }

    /// Sends `parent_id` what ended unheard, or else starts what it
    /// queued: results start a turn of the parent, which must end before
    /// a writing call may start.
    async fn settle(&self, parent_id: &ConversationId) {
        if !self.deliver(parent_id).await {
            self.pump(parent_id).await;
        }
    }

    /// Sends `parent_id` the results it has not had, as one message after
    /// its turn, resuming it when idle; whether it sent any.
    async fn deliver(&self, parent_id: &ConversationId) -> bool {
        let calls = match self.store.take_ended_calls(parent_id).await {
            Ok(calls) => calls,
            Err(error) => {
                tracing::warn!(
                    "taking the results of {} failed: {}",
                    parent_id,
                    error
                );
                return false;
            }
        };
        if calls.is_empty() {
            return false;
        }
        tracing::info!(
            "sending {} delegation results to {}",
            calls.len(),
            parent_id
        );
        for call in &calls {
            self.tell(call);
        }
        let send = SendMessage::builder()
            .conversation_id(parent_id.clone())
            .text(Results(&calls).to_string())
            .delivery(Delivery::AfterTurn)
            .build();
        let sessions = Arc::clone(&self.sessions);
        let id = parent_id.clone();
        // The parent's agent may take a while to start.
        tokio::spawn(async move {
            if let Err(error) = sessions.send(send).await {
                tracing::warn!(
                    "sending results to {} failed: {}",
                    id,
                    error.message
                );
            }
        });
        true
    }

    /// `mcp.agent_status`: `parent_id`'s delegations; the results it
    /// reads here are not sent again.
    pub(crate) async fn status(
        &self,
        parent_id: &ConversationId,
    ) -> Result<Vec<AgentCall>, RpcError> {
        self.store.existing_conversation(parent_id).await?;
        for call in self.store.take_ended_calls(parent_id).await? {
            self.tell(&call);
        }
        Ok(self.store.agent_calls(parent_id).await?)
    }

    /// `agent_call.list`.
    pub(crate) async fn list(
        &self,
        parent_id: &ConversationId,
    ) -> Result<Vec<AgentCall>, RpcError> {
        Ok(self.store.agent_calls(parent_id).await?)
    }

    /// `agent_call.cancel` (`by_parent` `None`) and `mcp.agent_cancel`:
    /// stops the child and ends the call; a parent that cancelled it
    /// itself is not told again.
    pub(crate) async fn cancel(
        &self,
        id: &CallId,
        by_parent: Option<&ConversationId>,
    ) -> Result<AgentCall, RpcError> {
        let call = self
            .store
            .agent_call(id)
            .await?
            .filter(|call| {
                by_parent.is_none_or(|parent| *parent == call.parent_id)
            })
            .ok_or_else(|| {
                RpcError::new(RpcError::NOT_FOUND, format!("delegation {id}"))
            })?;
        if call.state.is_ended() {
            return Ok(call);
        }
        tracing::info!("cancelling delegation {}", id);
        let ended = self
            .end(
                &call,
                CallState::Cancelled,
                (None, None),
                by_parent.is_some(),
            )
            .await;
        if let Some(child) = &call.conversation_id {
            self.sessions.stop(child).await;
        }
        // The parent hears of a cancel it did not make; a writer it
        // queued starts at its next turn end.
        if by_parent.is_none() {
            self.deliver(&call.parent_id).await;
        }
        // `None`: it ended meanwhile; read how.
        match ended {
            Some(ended) => Ok(ended),
            None => Ok(self.store.agent_call(id).await?.unwrap_or(call)),
        }
    }

    /// Tells clients how `call` stands.
    fn tell(&self, call: &AgentCall) {
        let _ = self.events.send(CoreEvent::AgentCallChanged(call.clone()));
    }
}

#[cfg(test)]
mod tests {
    use helm_protocol::delegation::{AgentCall, CallState};
    use helm_protocol::model::ConversationId;

    use super::startable;

    /// A call under `call_ref`, in `state`, writing unless `read_only`.
    fn call(call_ref: &str, state: CallState, read_only: bool) -> AgentCall {
        AgentCall::builder()
            .parent_id(ConversationId("parent".into()))
            .agent_id("codex-acp".to_owned())
            .instruction("x".to_owned())
            .call_ref(call_ref.to_owned())
            .read_only(read_only)
            .state(state)
            .created_at(0)
            .build()
    }

    /// The refs of what may start.
    fn refs(calls: Vec<AgentCall>, busy: bool) -> Vec<String> {
        startable(calls, busy)
            .into_iter()
            .map(|call| call.call_ref)
            .collect()
    }

    #[test]
    fn one_writer_at_a_time_and_only_while_the_parent_rests() {
        let queued = || {
            vec![
                call("w1", CallState::Queued, false),
                call("r1", CallState::Queued, true),
                call("w2", CallState::Queued, false),
            ]
        };
        // Idle parent: read-only calls and the oldest writer.
        assert_eq!(refs(queued(), false), ["w1", "r1"]);
        // A busy parent writes itself: only read-only calls start.
        assert_eq!(refs(queued(), true), ["r1"]);
        // Another writer runs: likewise.
        let mut calls = queued();
        calls.push(call("w0", CallState::Running, false));
        assert_eq!(refs(calls, false), ["r1"]);
        // A running read-only call does not hold the folder.
        let mut calls = queued();
        calls.push(call("r0", CallState::Running, true));
        assert_eq!(refs(calls, false), ["w1", "r1"]);
    }

    #[test]
    fn a_member_does_one_work_at_a_time() {
        let work = |call_ref: &str, state, read_only, member: &str| AgentCall {
            member_id: Some(member.to_owned()),
            ..call(call_ref, state, read_only)
        };
        // Its second work waits for its first, queued or running.
        let calls = vec![
            work("a1", CallState::Queued, true, "a"),
            work("a2", CallState::Queued, true, "a"),
            work("b1", CallState::Queued, true, "b"),
        ];
        assert_eq!(refs(calls, false), ["a1", "b1"]);
        let calls = vec![
            work("a1", CallState::Running, true, "a"),
            work("a2", CallState::Queued, true, "a"),
            work("b1", CallState::Queued, false, "b"),
        ];
        assert_eq!(refs(calls, false), ["b1"]);
        // A member waiting its turn does not hold the folder for others.
        let calls = vec![
            work("a1", CallState::Running, true, "a"),
            work("a2", CallState::Queued, false, "a"),
            work("b1", CallState::Queued, false, "b"),
        ];
        assert_eq!(refs(calls, false), ["b1"]);
    }
}
