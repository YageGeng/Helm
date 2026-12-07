//! Turns one conversation's ACP traffic into Helm's chat items: writes
//! them to the store and tells clients (see `docs/specs/M2-session.md`
//! §2.3–2.5).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use agent_client_protocol::schema::MaybeUndefined;
use agent_client_protocol::v1::schema::{
    ContentBlock, ContentChunk, Cost as AcpCost, CursorUpdate, MessageId, Plan,
    PromptResponse, RequestPermissionRequest, SessionUpdate,
    StopReason as AcpStopReason, ToolCall, ToolCallUpdate, Usage as AcpUsage,
};
use helm_protocol::core::{ConversationConfig, CoreEvent, RpcError};
use helm_protocol::model::{
    ChatContent, ConfigOption, ContextUsage, ConversationId,
    ConversationStatus, Cost, NewChatItem, PermissionChoice, PermissionItem,
    PermissionOutcome, PlanItem, StopReason, ToolCallItem, TurnEnd, TurnUsage,
};
use helm_store::Store;
use serde::Serialize;
use tokio::sync::{Mutex, broadcast, oneshot};

use super::config::{ConfigRoute, LEGACY_MODE, SessionConfig};
use super::queue::Queue;
use crate::settings::SettingsFile;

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

/// Least time between two stored and told updates of a growing text.
pub(super) const TEXT_FLUSH: Duration = Duration::from_millis(150);

/// The text item chunks are being appended to. Chunks gather here and
/// reach the store and clients at most every [`TEXT_FLUSH`].
struct OpenText {
    kind: TextKind,
    /// The agent's id for the message, when it gives one: a new id starts
    /// a new item even when no other update came between.
    message_id: Option<MessageId>,
    seq: i64,
    text: String,
    /// Chunks came since the item was last stored.
    dirty: bool,
    /// When the item was last stored.
    flushed: Instant,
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
    /// The session's running cost when the turn began, to tell the turn's
    /// own share.
    cost_at_start: Option<f64>,
    open_text: Option<OpenText>,
    tool_calls: HashMap<String, (i64, ToolCallItem)>,
    plan_seq: Option<i64>,
    /// The user message that started it, with its seq; the agent's fork
    /// point before it is added once announced.
    message: (i64, ChatContent),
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
    /// How full the context window is, as the agent last said.
    context: Option<ContextUsage>,
}

/// The most characters of a first message an untitled conversation takes
/// as its title.
const TITLE_CHARS: usize = 40;

/// Records one conversation's session.
pub(crate) struct Recorder {
    conversation_id: ConversationId,
    store: Store,
    events: broadcast::Sender<CoreEvent>,
    /// Read for whether a first message names the conversation.
    settings: Arc<SettingsFile>,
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

impl Normalize for AcpCost {
    type Normalized = Cost;

    fn normalize(&self) -> Cost {
        Cost {
            amount: self.amount,
            currency: self.currency.clone(),
        }
    }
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
        settings: Arc<SettingsFile>,
    ) -> Self {
        Self {
            conversation_id,
            store,
            events,
            settings,
            state: Mutex::new(State::default()),
        }
    }

    /// Runs `change` on the queue, keeps it in the store when it held or
    /// holds messages, then tells clients how it stands.
    pub(crate) async fn with_queue<R>(
        &self,
        change: impl FnOnce(&mut Queue) -> R,
    ) -> R {
        let mut state = self.state.lock().await;
        let was_empty = state.queue.is_empty();
        let result = change(&mut state.queue);
        let queue = &state.queue;
        // Turn ends and sends to an idle chat touch an empty queue: no
        // write. `shortcut:` the whole queue is rewritten with its images
        // on each change; store entries one per row if big queues appear.
        if !(was_empty && queue.is_empty())
            && let Err(error) = self
                .store
                .set_conversation_queue(
                    &self.conversation_id,
                    (!queue.is_empty()).then_some(queue),
                )
                .await
        {
            tracing::error!(
                "keeping the queue of {} failed: {}",
                self.conversation_id,
                error
            );
        }
        let _ = self
            .events
            .send(CoreEvent::QueueChanged(queue.state(&self.conversation_id)));
        result
    }

    /// Takes up the queue the store kept for the conversation, held for
    /// the user (see [`Queue::restored`]).
    pub(crate) async fn restore_queue(&self) {
        let id = &self.conversation_id;
        match self.store.conversation_queue::<Queue>(id).await {
            Ok(Some(queue)) => {
                let queue = queue.restored();
                tracing::info!(
                    "restored the queue of {}: {} waiting",
                    id,
                    queue.len()
                );
                self.state.lock().await.queue = queue;
            }
            Ok(None) => {}
            Err(error) => {
                // An unreadable queue would stay forever, as an empty one
                // is never written: drop it.
                tracing::error!(
                    "restoring the queue of {} failed, dropping it: {}",
                    id,
                    error
                );
                if let Err(error) =
                    self.store.set_conversation_queue(id, None::<&Queue>).await
                {
                    tracing::error!(
                        "dropping the queue of {} failed: {}",
                        id,
                        error
                    );
                }
            }
        }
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
        self.store_item(content.into_new_item(Some(turn_id.to_owned())))
            .await
    }

    /// Appends `content` outside any turn (a usage limit) and tells
    /// clients; the item's seq, if stored.
    pub(crate) async fn note(&self, content: ChatContent) -> Option<i64> {
        self.store_item(content.into_new_item(None)).await
    }

    /// Stores `new` and tells clients; its seq, if stored.
    async fn store_item(&self, new: NewChatItem) -> Option<i64> {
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

    /// Stores and tells the open text of `turn` if chunks came since.
    async fn flush_text(&self, turn: &mut Turn) {
        if let Some(open) = turn.open_text.as_mut()
            && open.dirty
        {
            open.dirty = false;
            open.flushed = Instant::now();
            let (seq, content) =
                (open.seq, open.kind.content(open.text.clone()));
            self.replace(seq, content).await;
        }
    }

    /// Flushes, then closes the open text of `turn`: what comes next is a
    /// new item after it.
    async fn close_text(&self, turn: &mut Turn) {
        self.flush_text(turn).await;
        turn.open_text = None;
    }

    /// Stores and tells the running turn's held chunks; the session calls
    /// it every [`TEXT_FLUSH`] so the last chunks are not held.
    pub(crate) async fn flush(&self) {
        let mut state = self.state.lock().await;
        if let Some(turn) = state.turn.as_mut() {
            self.flush_text(turn).await;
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
        let message = ChatContent::UserMessage {
            text,
            images,
            fork_cursor: None,
        };
        let Some(seq) = self.append(&id, message.clone()).await else {
            return Err(RpcError::new(
                RpcError::INTERNAL_ERROR,
                "cannot record the message",
            ));
        };
        // Only a chat's first message can name it: later turns skip the
        // write, which runs under the state lock.
        if let (1, ChatContent::UserMessage { text, .. }) = (seq, &message) {
            self.name_after(text).await;
        }
        let cost_at_start =
            state.context.as_ref().and_then(ContextUsage::cost_amount);
        state.turn = Some(Turn {
            id: id.clone(),
            started: Instant::now(),
            cancelled: false,
            cost_at_start,
            open_text: None,
            tool_calls: HashMap::new(),
            plan_seq: None,
            message: (seq, message),
        });
        drop(state);
        self.set_status(ConversationStatus::Running).await;
        Ok(id)
    }

    /// Names an untitled conversation after `text`, its first line cut to
    /// [`TITLE_CHARS`], and tells clients.
    async fn name_after(&self, text: &str) {
        let line = text.lines().map(str::trim).find(|line| !line.is_empty());
        let Some(line) = line else {
            return;
        };
        if !self.settings.current().await.chat.auto_title {
            tracing::info!(
                "left {} untitled: auto titles are off",
                self.conversation_id
            );
            return;
        }
        let mut title: String = line.chars().take(TITLE_CHARS).collect();
        if line.chars().count() > TITLE_CHARS {
            title.push('…');
        }
        let id = &self.conversation_id;
        match self.store.name_conversation(id, &title).await {
            Ok(true) => {}
            Ok(false) => return,
            Err(error) => {
                tracing::warn!("naming {} failed: {}", id, error);
                return;
            }
        }
        match self.store.conversation(id).await {
            Ok(Some(named)) => {
                let _ = self.events.send(CoreEvent::ConversationChanged(named));
            }
            Ok(None) => {}
            Err(error) => tracing::warn!(
                "reading {} after naming it failed: {}",
                id,
                error
            ),
        }
    }

    /// Keeps the first fork point announced in a turn on its user message:
    /// codex announces the point before a turn's message as the turn
    /// starts (`docs/specs/M5-accounts.md` §5.2). `shortcut:` the cursor's
    /// anchor is not read; read it if an agent announces other points.
    async fn keep_fork_cursor(&self, turn: &mut Turn, cursor: &CursorUpdate) {
        let forks = matches!(
            &cursor.capabilities,
            MaybeUndefined::Value(capabilities) if capabilities.fork.is_some()
        );
        let (seq, message) = &mut turn.message;
        let ChatContent::UserMessage { fork_cursor, .. } = message else {
            return;
        };
        if !forks || fork_cursor.is_some() {
            return;
        }
        tracing::debug!(
            "turn {} of {} forks at {}",
            turn.id,
            self.conversation_id,
            cursor.cursor_id
        );
        *fork_cursor = Some(cursor.cursor_id.to_string());
        let (seq, content) = (*seq, message.clone());
        self.replace(seq, content).await;
    }

    /// Records `text` sent into the running turn (`_session/steering`);
    /// the turn's id, or `None` when no turn runs any more.
    pub(crate) async fn steer_message(
        &self,
        text: String,
        images: Vec<String>,
    ) -> Option<String> {
        let mut state = self.state.lock().await;
        let turn = state.turn.as_mut()?;
        // What the agent says next answers it, so it starts a new message.
        self.close_text(turn).await;
        let turn_id = turn.id.clone();
        let message = ChatContent::UserMessage {
            text,
            images,
            fork_cursor: None,
        };
        self.append(&turn_id, message).await?;
        tracing::info!("steered turn {} of {}", turn_id, self.conversation_id);
        Some(turn_id)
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
            SessionUpdate::UsageUpdate(usage) => {
                let context = ContextUsage::builder()
                    .conversation_id(self.conversation_id.clone())
                    .used(usage.used)
                    .size(usage.size)
                    .cost(usage.cost.as_ref().map(Normalize::normalize))
                    .build();
                let _ =
                    self.events.send(CoreEvent::ContextUsage(context.clone()));
                state.context = Some(context);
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
                Some((TextKind::Agent, chunk))
            }
            SessionUpdate::AgentThoughtChunk(chunk) => {
                Some((TextKind::Thought, chunk))
            }
            _ => None,
        };
        if let Some((
            kind,
            ContentChunk {
                content,
                message_id,
                ..
            },
        )) = text
        {
            let ContentBlock::Text(chunk) = content else {
                return;
            };
            match turn.open_text.as_mut() {
                Some(open)
                    if open.kind == kind
                        && (message_id.is_none()
                            || open.message_id == *message_id) =>
                {
                    open.text.push_str(&chunk.text);
                    open.dirty = true;
                    if open.flushed.elapsed() >= TEXT_FLUSH {
                        self.flush_text(turn).await;
                    }
                }
                _ => {
                    self.close_text(turn).await;
                    let text = chunk.text.clone();
                    let turn_id = turn.id.clone();
                    if let Some(seq) =
                        self.append(&turn_id, kind.content(text.clone())).await
                    {
                        turn.open_text = Some(OpenText {
                            kind,
                            message_id: message_id.clone(),
                            seq,
                            text,
                            dirty: false,
                            flushed: Instant::now(),
                        });
                    }
                }
            }
            return;
        }
        match update {
            SessionUpdate::CursorUpdate(cursor) => {
                self.keep_fork_cursor(turn, &cursor).await;
            }
            SessionUpdate::ToolCall(call) => {
                self.close_text(turn).await;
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
                    self.close_text(turn).await;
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
                        self.close_text(turn).await;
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
        self.close_text(turn).await;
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
        // A plan to approve names itself by kind and carries its text.
        let plan = request
            .tool_call
            .fields
            .raw_input
            .as_ref()
            .and_then(|input| input.get("plan"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        let item = PermissionItem::builder()
            .request_id(uuid::Uuid::new_v4().to_string())
            .title(title)
            .kind(request.tool_call.fields.kind.as_ref().map(wire_name))
            .plan(plan)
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
        let Some(seq) = self
            .append(&turn_id, ChatContent::Permission(item.clone()))
            .await
        else {
            // Unrecorded, the user could never answer it: cancel it.
            let _ = answer.send(None);
            return answered;
        };
        state.permissions.insert(
            item.request_id.clone(),
            PendingPermission { seq, item, answer },
        );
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
        result: Result<PromptResponse, String>,
    ) -> Option<StopReason> {
        let mut state = self.state.lock().await;
        let mut turn = state.turn.take()?;
        let model = state.config.model();
        let cost_now =
            state.context.as_ref().and_then(ContextUsage::cost_amount);
        // Its text is stored before the turn's end.
        self.flush_text(&mut turn).await;
        let pending: Vec<_> = state
            .permissions
            .drain()
            .map(|(_, pending)| pending)
            .collect();
        drop(state);
        for request in pending {
            self.settle(request, None).await;
        }
        if let Ok(PromptResponse {
            usage: Some(usage), ..
        }) = &result
        {
            let cost_micros = cost_now.map(|now| {
                // The session's cost is a running total: the turn's share
                // is what it grew by.
                let spent = now - turn.cost_at_start.unwrap_or_default();
                (spent * 1_000_000.0).round() as i64
            });
            self.record_usage(usage, model, cost_micros).await;
        }
        let (stop_reason, error) = match result.map(|done| done.stop_reason) {
            // A stopped agent fails the prompt of a turn the user cancelled.
            _ if turn.cancelled => (StopReason::Cancelled, None),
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
        // News until a client shows it (`conversation.mark_read`); told
        // with the status below.
        if let Err(error) = self
            .store
            .set_conversation_unread(&self.conversation_id, true)
            .await
        {
            tracing::warn!(
                "marking {} unread failed: {}",
                self.conversation_id,
                error
            );
        }
        self.set_status(status).await;
        Some(stop_reason)
    }

    /// Stores one turn's token use; a failed write only loses statistics,
    /// so it is logged and the turn goes on.
    async fn record_usage(
        &self,
        usage: &AcpUsage,
        model: Option<String>,
        cost_micros: Option<i64>,
    ) {
        let count = |tokens: u64| i64::try_from(tokens).unwrap_or(i64::MAX);
        let cached = usage.cached_read_tokens.unwrap_or_default()
            + usage.cached_write_tokens.unwrap_or_default();
        let row = TurnUsage::builder()
            .conversation_id(self.conversation_id.clone())
            .model(model)
            .input_tokens(count(usage.input_tokens + cached))
            .output_tokens(count(usage.output_tokens))
            .cached_tokens(count(cached))
            .cost_micros(cost_micros)
            .at(helm_store::now_ms())
            .build();
        match self.store.record_usage(&row).await {
            Ok(()) => {
                let id = self.conversation_id.clone();
                let _ = self.events.send(CoreEvent::UsageChanged(id));
            }
            Err(error) => tracing::warn!(
                "usage of a turn of {} not recorded: {}",
                self.conversation_id,
                error
            ),
        }
    }

    /// Tells clients how full the context window is, if the agent said.
    pub(crate) async fn tell_context(&self) {
        if let Some(context) = self.state.lock().await.context.clone() {
            let _ = self.events.send(CoreEvent::ContextUsage(context));
        }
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use agent_client_protocol::v1::schema::{
        ContentBlock, ContentChunk, Cost, PermissionOption,
        PermissionOptionKind, PromptResponse, RequestPermissionRequest,
        SessionUpdate, StopReason as AcpStopReason, TextContent,
        ToolCallUpdate, ToolCallUpdateFields, Usage, UsageUpdate,
    };
    use helm_protocol::core::{CoreEvent, RpcError};
    use helm_protocol::model::{
        ConversationKind, ConversationStatus, NewConversation,
    };
    use helm_store::Store;
    use tokio::sync::broadcast;

    use helm_protocol::settings::{ChatSettings, SetSettings};

    use crate::settings::SettingsFile;

    use super::Recorder;

    /// A recorder of a fresh conversation in a store named after the test,
    /// with the store and a receiver of what clients are told.
    async fn recorder(
        name: &str,
    ) -> (Recorder, Store, broadcast::Receiver<CoreEvent>) {
        let dir = std::env::temp_dir()
            .join(format!("helm-recorder-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("store dir");
        let store = Store::open(&dir.join("helm.db")).await.expect("store");
        let conversation = store
            .create_conversation(
                NewConversation::builder()
                    .kind(ConversationKind::Chat)
                    .agent_id("codex-acp")
                    .build(),
            )
            .await
            .expect("conversation");
        let (events, told) = broadcast::channel(64);
        let settings = Arc::new(
            SettingsFile::load(
                dir.join("config.json"),
                store.clone(),
                events.clone(),
            )
            .await,
        );
        let recorder =
            Recorder::new(conversation.id, store.clone(), events, settings);
        (recorder, store, told)
    }

    /// An agent message chunk of `text`.
    fn chunk(text: &str) -> SessionUpdate {
        SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
            TextContent::new(text),
        )))
    }

    /// The conversation's status in the store.
    async fn status(recorder: &Recorder, store: &Store) -> ConversationStatus {
        store
            .conversation(&recorder.conversation_id)
            .await
            .expect("read")
            .expect("exists")
            .status
    }

    /// How many chat item events clients were told so far.
    fn items_told(told: &mut broadcast::Receiver<CoreEvent>) -> usize {
        std::iter::from_fn(|| told.try_recv().ok())
            .filter(|event| matches!(event, CoreEvent::ChatItem(_)))
            .count()
    }

    #[tokio::test]
    async fn streamed_text_is_batched_and_stored_whole_before_the_end() {
        let (recorder, store, mut told) = recorder("stream").await;
        recorder
            .begin_turn("hi".into(), Vec::new())
            .await
            .expect("turn");
        let busy = recorder.begin_turn("again".into(), Vec::new()).await;
        assert!(busy.is_err_and(|e| e.code == RpcError::CONVERSATION_BUSY));
        assert_eq!(
            status(&recorder, &store).await,
            ConversationStatus::Running
        );
        recorder.update(chunk("Hel")).await;
        recorder.update(chunk("lo")).await;
        assert_eq!(items_told(&mut told), 2, "the message and first chunk");

        recorder
            .end_turn(Ok(PromptResponse::new(AcpStopReason::EndTurn)))
            .await;
        let items = store
            .chat_items_after(&recorder.conversation_id, 0, 10)
            .await
            .expect("items");
        let kinds: Vec<_> =
            items.iter().map(|item| item.kind.as_str()).collect();
        assert_eq!(kinds, ["user_message", "agent_message", "turn_end"]);
        let text = items
            .get(1)
            .and_then(|item| item.payload.get("text"))
            .and_then(|text| text.as_str());
        assert_eq!(text, Some("Hello"));
        assert_eq!(items_told(&mut told), 2, "the whole text, then the end");
        assert_eq!(status(&recorder, &store).await, ConversationStatus::Idle);
    }

    #[tokio::test]
    async fn a_first_message_names_the_chat_only_with_auto_titles_on() {
        let title = |recorder: Recorder, store: Store| async move {
            recorder
                .begin_turn("fix the pager".into(), Vec::new())
                .await
                .expect("turn");
            store
                .existing_conversation(&recorder.conversation_id)
                .await
                .expect("conversation")
                .title
        };
        let (on, store, _told) = recorder("titled").await;
        assert_eq!(title(on, store).await, "fix the pager");

        let (off, store, _told) = recorder("untitled").await;
        off.settings
            .set(SetSettings {
                chat: Some(ChatSettings {
                    auto_title: false,
                    auto_archive_days: None,
                }),
                ..SetSettings::default()
            })
            .await
            .expect("auto titles off");
        assert_eq!(title(off, store).await, "");
    }

    #[tokio::test]
    async fn usage_is_told_and_each_turn_recorded() {
        let (recorder, store, mut told) = recorder("usage").await;
        let spent = |amount| {
            SessionUpdate::UsageUpdate(
                UsageUpdate::new(1_000, 200_000).cost(Cost::new(amount, "USD")),
            )
        };
        recorder.update(spent(0.25)).await;
        recorder
            .begin_turn("hi".into(), Vec::new())
            .await
            .expect("turn");
        recorder.update(spent(0.75)).await;
        let usage = Usage::new(1_510, 1_000, 10).cached_read_tokens(500);
        recorder
            .end_turn(Ok(
                PromptResponse::new(AcpStopReason::EndTurn).usage(usage)
            ))
            .await;

        let mut contexts = Vec::new();
        while let Ok(event) = told.try_recv() {
            if let CoreEvent::ContextUsage(context) = event {
                contexts.push(context);
            }
        }
        assert_eq!(contexts.len(), 2, "each usage update is told");
        assert!(contexts.iter().all(|context| context.size == 200_000));

        let rows = store
            .usage_of(&recorder.conversation_id)
            .await
            .expect("usage");
        let [row] = rows.as_slice() else {
            panic!("one row per turn, got {rows:?}");
        };
        assert_eq!(row.input_tokens, 1_500, "cached input counts as input");
        assert_eq!(row.output_tokens, 10);
        assert_eq!(row.cached_tokens, 500);
        assert_eq!(row.cost_micros, Some(500_000), "the turn's share only");
    }

    #[tokio::test]
    async fn the_timer_flush_sends_held_chunks() {
        let (recorder, store, mut told) = recorder("flush").await;
        recorder
            .begin_turn("hi".into(), Vec::new())
            .await
            .expect("turn");
        recorder.update(chunk("a")).await;
        recorder.update(chunk("b")).await;
        let _ = items_told(&mut told);
        recorder.flush().await;
        assert_eq!(items_told(&mut told), 1);
        recorder.flush().await;
        assert_eq!(items_told(&mut told), 0, "nothing new to send");
        let items = store
            .chat_items_after(&recorder.conversation_id, 1, 10)
            .await
            .expect("items");
        let text = items
            .first()
            .and_then(|item| item.payload.get("text"))
            .and_then(|text| text.as_str());
        assert_eq!(text, Some("ab"));
    }

    #[tokio::test]
    async fn a_new_message_id_starts_a_new_item() {
        let (recorder, store, _told) = recorder("message-id").await;
        recorder
            .begin_turn("hi".into(), Vec::new())
            .await
            .expect("turn");
        let chunk_of = |text: &str, id: &str| {
            SessionUpdate::AgentMessageChunk(
                ContentChunk::new(ContentBlock::Text(TextContent::new(text)))
                    .message_id(id),
            )
        };
        recorder.update(chunk_of("70 ", "a")).await;
        recorder.update(chunk_of("71", "a")).await;
        recorder.update(chunk_of("1 2 3", "b")).await;
        recorder.flush().await;
        let items = store
            .chat_items_after(&recorder.conversation_id, 1, 10)
            .await
            .expect("items");
        let texts: Vec<_> = items
            .iter()
            .filter_map(|item| item.payload.get("text")?.as_str())
            .collect();
        assert_eq!(texts, ["70 71", "1 2 3"]);
    }

    #[tokio::test]
    async fn a_permission_waits_for_its_answer() {
        let (recorder, store, mut told) = recorder("permission").await;
        recorder
            .begin_turn("hi".into(), Vec::new())
            .await
            .expect("turn");
        let request = RequestPermissionRequest::new(
            "session",
            ToolCallUpdate::new("call-1", ToolCallUpdateFields::default()),
            vec![PermissionOption::new(
                "yes",
                "Allow",
                PermissionOptionKind::AllowOnce,
            )],
        );
        let answered = recorder.ask(&request).await;
        assert_eq!(
            status(&recorder, &store).await,
            ConversationStatus::Waiting
        );
        let request_id = std::iter::from_fn(|| told.try_recv().ok())
            .find_map(|event| match event {
                CoreEvent::ChatItem(item) if item.kind == "permission" => item
                    .payload
                    .get("request_id")
                    .and_then(|id| id.as_str())
                    .map(str::to_owned),
                _ => None,
            })
            .expect("the permission was told");

        let wrong = recorder.answer(&request_id, Some("no".into())).await;
        assert!(wrong.is_err_and(|e| e.code == RpcError::INVALID_PARAMS));
        recorder
            .answer(&request_id, Some("yes".into()))
            .await
            .expect("answered");
        assert_eq!(answered.await.expect("sent"), Some("yes".to_owned()));
        assert_eq!(
            status(&recorder, &store).await,
            ConversationStatus::Running
        );
        let again = recorder.answer(&request_id, None).await;
        assert!(again.is_err_and(|e| e.code == RpcError::NOT_FOUND));
    }
}
