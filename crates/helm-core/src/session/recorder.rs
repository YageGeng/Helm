//! Turns one conversation's ACP traffic into Helm's chat items: writes
//! them to the store and tells clients (see `docs/specs/M2-session.md`
//! §2.3–2.5).

use std::collections::HashMap;
use std::time::Instant;

use agent_client_protocol::v1::schema::{
    ContentBlock, Plan, RequestPermissionRequest, SessionUpdate,
    StopReason as AcpStopReason, ToolCall, ToolCallUpdate,
};
use helm_protocol::core::{ConversationConfig, CoreEvent, RpcError};
use helm_protocol::model::{
    ChatContent, ConfigOption, ConversationId, ConversationStatus,
    PermissionChoice, PermissionItem, PermissionOutcome, PlanItem, StopReason,
    ToolCallItem, TurnEnd,
};
use helm_store::Store;
use serde::Serialize;
use tokio::sync::{Mutex, broadcast, oneshot};

use super::config::{ConfigRoute, LEGACY_MODE, SessionConfig};
use super::queue::Queue;

/// Which streamed text an item collects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TextKind {
    Agent,
    Thought,
}

impl TextKind {
    /// The content holding `text`.
    fn content(self, text: String) -> ChatContent {
        match self {
            Self::Agent => ChatContent::AgentMessage { text },
            Self::Thought => ChatContent::Thought { text },
        }
    }
}

/// The text item chunks are being appended to.
struct OpenText {
    kind: TextKind,
    seq: i64,
    text: String,
}

/// A permission request waiting for the user.
struct PendingPermission {
    seq: i64,
    item: PermissionItem,
    answer: oneshot::Sender<Option<String>>,
}

/// The turn in progress.
struct Turn {
    id: String,
    started: Instant,
    /// The user asked to stop it.
    cancelled: bool,
    open_text: Option<OpenText>,
    tool_calls: HashMap<String, (i64, ToolCallItem)>,
    plan_seq: Option<i64>,
}

/// What the recorder knows between updates.
#[derive(Default)]
struct State {
    turn: Option<Turn>,
    permissions: HashMap<String, PendingPermission>,
    /// `session/load` is replaying history the store already holds.
    replaying: bool,
    /// What the agent offers to set.
    config: SessionConfig,
    /// Messages waiting for the turn to end.
    queue: Queue,
}

/// Records one conversation's session.
pub(crate) struct Recorder {
    conversation_id: ConversationId,
    store: Store,
    events: broadcast::Sender<CoreEvent>,
    state: Mutex<State>,
}

/// The wire name of an ACP enum value (`in_progress`, `allow_once`, ...).
pub(super) fn wire_name(value: &impl Serialize) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}

/// Turns an ACP value into what Helm stores for it.
pub(super) trait Normalize {
    /// Helm's form.
    type Normalized;
    /// Converts, keeping ACP enums as their wire names.
    fn normalize(&self) -> Self::Normalized;
}

impl Normalize for ToolCall {
    type Normalized = ToolCallItem;

    fn normalize(&self) -> ToolCallItem {
        let call = self;
        ToolCallItem::builder()
            .tool_call_id(call.tool_call_id.to_string())
            .title(call.title.clone())
            .kind(wire_name(&call.kind))
            .status(wire_name(&call.status))
            .content(serde_json::to_value(&call.content).unwrap_or_default())
            .locations(
                serde_json::to_value(&call.locations).unwrap_or_default(),
            )
            .raw_input(call.raw_input.clone())
            .build()
    }
}

/// Applies the fields an ACP tool call update carries onto an item.
trait ApplyUpdate {
    /// Overwrites what `update` sets, keeps the rest.
    fn apply(&mut self, update: &ToolCallUpdate);
}

impl ApplyUpdate for ToolCallItem {
    fn apply(&mut self, update: &ToolCallUpdate) {
        let fields = &update.fields;
        if let Some(title) = &fields.title {
            self.title.clone_from(title);
        }
        if let Some(kind) = &fields.kind {
            self.kind = wire_name(kind);
        }
        if let Some(status) = &fields.status {
            self.status = wire_name(status);
        }
        if let Some(content) = &fields.content {
            self.content = serde_json::to_value(content).unwrap_or_default();
        }
        if let Some(locations) = &fields.locations {
            self.locations =
                serde_json::to_value(locations).unwrap_or_default();
        }
        if let Some(raw_input) = &fields.raw_input {
            self.raw_input = Some(raw_input.clone());
        }
    }
}

impl Normalize for Plan {
    type Normalized = ChatContent;

    fn normalize(&self) -> ChatContent {
        let plan = self;
        ChatContent::Plan {
            entries: plan
                .entries
                .iter()
                .map(|entry| PlanItem {
                    content: entry.content.clone(),
                    priority: wire_name(&entry.priority),
                    status: wire_name(&entry.status),
                })
                .collect(),
        }
    }
}

impl Recorder {
    /// A recorder for `conversation_id`'s session.
    pub(crate) fn new(
        conversation_id: ConversationId,
        store: Store,
        events: broadcast::Sender<CoreEvent>,
    ) -> Self {
        Self {
            conversation_id,
            store,
            events,
            state: Mutex::new(State::default()),
        }
    }

    /// Runs `change` on the queue, then tells clients how it stands.
    pub(crate) async fn with_queue<R>(
        &self,
        change: impl FnOnce(&mut Queue) -> R,
    ) -> R {
        let mut state = self.state.lock().await;
        let result = change(&mut state.queue);
        let _ = self.events.send(CoreEvent::QueueChanged(
            state.queue.state(&self.conversation_id),
        ));
        result
    }

    /// The queue as clients see it.
    pub(crate) async fn queue_state(&self) -> helm_protocol::core::QueueState {
        self.state.lock().await.queue.state(&self.conversation_id)
    }

    /// Tells clients what the agent offers now.
    fn tell_config(&self, config: &SessionConfig) {
        let _ =
            self.events
                .send(CoreEvent::ConfigChanged(ConversationConfig {
                    conversation_id: self.conversation_id.clone(),
                    options: config.options(),
                }));
    }

    /// Takes what the agent offers when its session opens.
    pub(crate) async fn offer_config(&self, config: SessionConfig) {
        let mut state = self.state.lock().await;
        state.config = config;
        self.tell_config(&state.config);
    }

    /// Every setting the agent offers.
    pub(crate) async fn config_options(&self) -> Vec<ConfigOption> {
        self.state.lock().await.config.options()
    }

    /// The setting `id` and how to change it, if offered.
    pub(crate) async fn config_option(
        &self,
        id: &str,
    ) -> Option<(ConfigOption, ConfigRoute)> {
        let state = self.state.lock().await;
        Some((state.config.option(id)?.clone(), state.config.route(id)?))
    }

    /// Records the agent's answer to a change: the full set it returned, or
    /// for a legacy mode, `value` as the new current one.
    pub(crate) async fn config_changed(
        &self,
        answered: Option<
            &[agent_client_protocol::v1::schema::SessionConfigOption],
        >,
        id: &str,
        value: &str,
    ) {
        let mut state = self.state.lock().await;
        match answered {
            Some(options) => state.config.replace(options),
            None => state.config.set_current(id, value),
        }
        self.tell_config(&state.config);
    }

    /// Appends `content` to turn `turn_id` and tells clients; the item's
    /// seq, if stored.
    async fn append(&self, turn_id: &str, content: ChatContent) -> Option<i64> {
        let new = content.into_new_item(Some(turn_id.to_owned()));
        match self
            .store
            .append_chat_item(&self.conversation_id, new)
            .await
        {
            Ok(item) => {
                let seq = item.seq;
                let _ = self.events.send(CoreEvent::ChatItem(item));
                Some(seq)
            }
            Err(error) => {
                tracing::error!(
                    "recording a chat item of {} failed: {}",
                    self.conversation_id,
                    error
                );
                None
            }
        }
    }

    /// Replaces item `seq` with `content` and tells clients.
    async fn replace(&self, seq: i64, content: ChatContent) {
        let (_, payload) = content.into_parts();
        match self
            .store
            .update_chat_item(&self.conversation_id, seq, &payload)
            .await
        {
            Ok(item) => {
                let _ = self.events.send(CoreEvent::ChatItem(item));
            }
            Err(error) => {
                tracing::error!(
                    "updating chat item {} of {} failed: {}",
                    seq,
                    self.conversation_id,
                    error
                );
            }
        }
    }

    /// Records the conversation's status and tells clients.
    pub(crate) async fn set_status(&self, status: ConversationStatus) {
        let updated = async {
            self.store
                .set_conversation_status(&self.conversation_id, status)
                .await?;
            self.store.conversation(&self.conversation_id).await
        };
        match updated.await {
            Ok(Some(conversation)) => {
                let _ = self
                    .events
                    .send(CoreEvent::ConversationChanged(conversation));
            }
            Ok(None) => {
                tracing::warn!(
                    "conversation {} vanished",
                    self.conversation_id
                );
            }
            Err(error) => {
                tracing::error!(
                    "setting {} to {:?} failed: {}",
                    self.conversation_id,
                    status,
                    error
                );
            }
        }
    }

    /// Starts a turn with the user's `text`; refuses while one runs.
    pub(crate) async fn begin_turn(
        &self,
        text: String,
        images: Vec<String>,
    ) -> Result<String, RpcError> {
        let mut state = self.state.lock().await;
        if state.turn.is_some() {
            return Err(RpcError::new(
                RpcError::CONVERSATION_BUSY,
                format!("{} is already running a turn", self.conversation_id),
            ));
        }
        let id = uuid::Uuid::new_v4().to_string();
        tracing::info!("turn {} of {} starts", id, self.conversation_id);
        self.append(&id, ChatContent::UserMessage { text, images })
            .await;
        state.turn = Some(Turn {
            id: id.clone(),
            started: Instant::now(),
            cancelled: false,
            open_text: None,
            tool_calls: HashMap::new(),
            plan_seq: None,
        });
        drop(state);
        self.set_status(ConversationStatus::Running).await;
        Ok(id)
    }

    /// Whether a turn is running.
    pub(crate) async fn is_busy(&self) -> bool {
        self.state.lock().await.turn.is_some()
    }

    /// Drops or keeps updates while `session/load` replays history.
    pub(crate) async fn set_replaying(&self, replaying: bool) {
        self.state.lock().await.replaying = replaying;
    }

    /// Records one session update of the running turn.
    pub(crate) async fn update(&self, update: SessionUpdate) {
        let mut state = self.state.lock().await;
        if state.replaying {
            return;
        }
        match &update {
            SessionUpdate::ConfigOptionUpdate(changed) => {
                state.config.replace(&changed.config_options);
                self.tell_config(&state.config);
                return;
            }
            SessionUpdate::CurrentModeUpdate(changed) => {
                if state.config.route(LEGACY_MODE)
                    == Some(ConfigRoute::LegacyMode)
                {
                    state.config.set_current(
                        LEGACY_MODE,
                        &changed.current_mode_id.to_string(),
                    );
                    self.tell_config(&state.config);
                }
                return;
            }
            _ => {}
        }
        let Some(turn) = state.turn.as_mut() else {
            // Command and usage updates come between turns too; none is
            // kept yet.
            return;
        };
        let text = match &update {
            SessionUpdate::AgentMessageChunk(chunk) => {
                Some((TextKind::Agent, &chunk.content))
            }
            SessionUpdate::AgentThoughtChunk(chunk) => {
                Some((TextKind::Thought, &chunk.content))
            }
            _ => None,
        };
        if let Some((kind, content)) = text {
            let ContentBlock::Text(chunk) = content else {
                return;
            };
            match turn.open_text.as_mut() {
                Some(open) if open.kind == kind => {
                    open.text.push_str(&chunk.text);
                    let (seq, content) =
                        (open.seq, kind.content(open.text.clone()));
                    self.replace(seq, content).await;
                }
                _ => {
                    let text = chunk.text.clone();
                    let turn_id = turn.id.clone();
                    if let Some(seq) =
                        self.append(&turn_id, kind.content(text.clone())).await
                    {
                        turn.open_text = Some(OpenText { kind, seq, text });
                    }
                }
            }
            return;
        }
        match update {
            SessionUpdate::ToolCall(call) => {
                turn.open_text = None;
                let item = call.normalize();
                let turn_id = turn.id.clone();
                if let Some(seq) = self
                    .append(
                        &turn_id,
                        ChatContent::ToolCall(Box::new(item.clone())),
                    )
                    .await
                {
                    turn.tool_calls
                        .insert(item.tool_call_id.clone(), (seq, item));
                }
            }
            SessionUpdate::ToolCallUpdate(update) => {
                let id = update.tool_call_id.to_string();
                if let Some((seq, item)) = turn.tool_calls.get_mut(&id) {
                    item.apply(&update);
                    let (seq, content) =
                        (*seq, ChatContent::ToolCall(Box::new(item.clone())));
                    self.replace(seq, content).await;
                } else {
                    // An update for a call we never saw starts it.
                    turn.open_text = None;
                    let mut item = ToolCallItem::builder()
                        .tool_call_id(id.clone())
                        .title("")
                        .kind("other")
                        .status("pending")
                        .build();
                    item.apply(&update);
                    let turn_id = turn.id.clone();
                    if let Some(seq) = self
                        .append(
                            &turn_id,
                            ChatContent::ToolCall(Box::new(item.clone())),
                        )
                        .await
                    {
                        turn.tool_calls.insert(id, (seq, item));
                    }
                }
            }
            SessionUpdate::Plan(plan) => {
                let content = plan.normalize();
                match turn.plan_seq {
                    Some(seq) => self.replace(seq, content).await,
                    None => {
                        turn.open_text = None;
                        let turn_id = turn.id.clone();
                        turn.plan_seq = self.append(&turn_id, content).await;
                    }
                }
            }
            _ => {}
        }
    }

    /// Records a permission request and returns where the user's answer
    /// (an option id, or `None` to cancel) arrives.
    pub(crate) async fn ask(
        &self,
        request: &RequestPermissionRequest,
    ) -> oneshot::Receiver<Option<String>> {
        let (answer, answered) = oneshot::channel();
        let mut state = self.state.lock().await;
        let Some(turn) = state.turn.as_mut() else {
            tracing::warn!(
                "{} asked permission outside a turn; cancelling it",
                self.conversation_id
            );
            let _ = answer.send(None);
            return answered;
        };
        turn.open_text = None;
        let call_id = request.tool_call.tool_call_id.to_string();
        let title = request
            .tool_call
            .fields
            .title
            .clone()
            .or_else(|| {
                turn.tool_calls
                    .get(&call_id)
                    .map(|(_, item)| item.title.clone())
            })
            .unwrap_or_default();
        let item = PermissionItem::builder()
            .request_id(uuid::Uuid::new_v4().to_string())
            .title(title)
            .options(
                request
                    .options
                    .iter()
                    .map(|option| PermissionChoice {
                        option_id: option.option_id.to_string(),
                        name: option.name.clone(),
                        kind: wire_name(&option.kind),
                    })
                    .collect(),
            )
            .build();
        let turn_id = turn.id.clone();
        tracing::info!(
            "{} asks permission {} for {}",
            self.conversation_id,
            item.request_id,
            call_id
        );
        if let Some(seq) = self
            .append(&turn_id, ChatContent::Permission(item.clone()))
            .await
        {
            state.permissions.insert(
                item.request_id.clone(),
                PendingPermission { seq, item, answer },
            );
        } else {
            let _ = answer.send(None);
        }
        drop(state);
        self.set_status(ConversationStatus::Waiting).await;
        answered
    }

    /// Answers permission request `request_id` with `option_id` (`None`
    /// cancels it).
    pub(crate) async fn answer(
        &self,
        request_id: &str,
        option_id: Option<String>,
    ) -> Result<(), RpcError> {
        let mut state = self.state.lock().await;
        let pending =
            state.permissions.remove(request_id).ok_or_else(|| {
                tracing::warn!(
                    "no pending permission {} in {}",
                    request_id,
                    self.conversation_id
                );
                RpcError::new(
                    RpcError::NOT_FOUND,
                    format!("permission {request_id}"),
                )
            })?;
        if let Some(option_id) = &option_id
            && !pending
                .item
                .options
                .iter()
                .any(|option| &option.option_id == option_id)
        {
            state.permissions.insert(request_id.to_owned(), pending);
            return Err(RpcError::new(
                RpcError::INVALID_PARAMS,
                format!("permission {request_id} has no option {option_id}"),
            ));
        }
        let still_waiting = !state.permissions.is_empty();
        drop(state);
        self.settle(pending, option_id).await;
        if !still_waiting {
            self.set_status(ConversationStatus::Running).await;
        }
        Ok(())
    }

    /// Sends a request's answer to the agent and records it.
    async fn settle(
        &self,
        pending: PendingPermission,
        option_id: Option<String>,
    ) {
        let mut item = pending.item;
        item.outcome = Some(match &option_id {
            Some(option_id) => PermissionOutcome::Selected {
                option_id: option_id.clone(),
            },
            None => PermissionOutcome::Cancelled,
        });
        tracing::info!(
            "permission {} of {} answered: {:?}",
            item.request_id,
            self.conversation_id,
            item.outcome
        );
        let _ = pending.answer.send(option_id);
        self.replace(pending.seq, ChatContent::Permission(item))
            .await;
    }

    /// Marks the turn as cancelled by the user and cancels its pending
    /// permission requests; whether a turn was running.
    pub(crate) async fn cancel(&self) -> bool {
        let mut state = self.state.lock().await;
        let Some(turn) = state.turn.as_mut() else {
            return false;
        };
        turn.cancelled = true;
        let pending: Vec<_> = state
            .permissions
            .drain()
            .map(|(_, pending)| pending)
            .collect();
        drop(state);
        for request in pending {
            self.settle(request, None).await;
        }
        true
    }

    /// Ends the turn with the agent's answer to `session/prompt`.
    pub(crate) async fn end_turn(
        &self,
        result: Result<AcpStopReason, String>,
    ) -> Option<StopReason> {
        let mut state = self.state.lock().await;
        let turn = state.turn.take()?;
        let pending: Vec<_> = state
            .permissions
            .drain()
            .map(|(_, pending)| pending)
            .collect();
        drop(state);
        for request in pending {
            self.settle(request, None).await;
        }
        let (stop_reason, error) = match result {
            Ok(_) if turn.cancelled => (StopReason::Cancelled, None),
            Ok(AcpStopReason::MaxTokens) => (StopReason::MaxTokens, None),
            Ok(AcpStopReason::MaxTurnRequests) => {
                (StopReason::MaxTurnRequests, None)
            }
            Ok(AcpStopReason::Refusal) => (StopReason::Refusal, None),
            // Codex ends a turn whose permission was refused with
            // `Cancelled`; the user did not cancel it, so it simply ended.
            Ok(_) => (StopReason::EndTurn, None),
            Err(error) => (StopReason::Error, Some(error)),
        };
        let duration_ms = u64::try_from(turn.started.elapsed().as_millis())
            .unwrap_or(u64::MAX);
        tracing::info!(
            "turn {} of {} ended: {:?} after {} ms",
            turn.id,
            self.conversation_id,
            stop_reason,
            duration_ms
        );
        self.append(
            &turn.id,
            ChatContent::TurnEnd(TurnEnd {
                stop_reason,
                error,
                duration_ms,
            }),
        )
        .await;
        let status = if stop_reason == StopReason::Error {
            ConversationStatus::Failed
        } else {
            ConversationStatus::Idle
        };
        self.set_status(status).await;
        Some(stop_reason)
    }

    /// The session is gone: ends a running turn with `error`.
    pub(crate) async fn fail(&self, error: String) {
        if self.is_busy().await {
            self.end_turn(Err(error)).await;
        } else {
            self.set_status(ConversationStatus::Failed).await;
        }
    }
}
