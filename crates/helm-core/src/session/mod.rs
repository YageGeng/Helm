//! Agent sessions: each conversation's agent runs in the daemon and talks
//! ACP to an [`agent::AgentSession`] task here, which a [`Recorder`]
//! turns into chat items (see `docs/specs/M2-session.md`).

mod agent;
mod attachment;
mod config;
pub(crate) mod daemon;
mod fork;
mod handoff;
mod limits;
mod queue;
mod recorder;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use helm_agents::find_adapter;
use helm_protocol::HelmPaths;
use helm_protocol::core::{
    Ack, CancelTurn, CoreEvent, Delivery, GetConfig, GetQueue, QueueState,
    RespondPermission, RpcError, SendMessage, SendQueued, SetConfig,
    TurnStarted, Unqueue,
};
use helm_protocol::daemon::{Kill, List};
use helm_protocol::model::{
    ChatContent, ConfigOption, Conversation, ConversationId, ConversationKind,
    ConversationStatus, StopReason, TurnEnd, UsageLimitItem,
};
use helm_store::{Store, now_ms};
use tokio::sync::{OnceCell, broadcast, mpsc, oneshot};

use self::agent::AgentSession;
use self::daemon::DaemonLink;
use self::limits::{Pending, Resumes};
use self::queue::Outgoing;
use self::recorder::Recorder;
use crate::mcp::McpKey;
use crate::quotas::Quotas;

/// Where a command's answer goes.
type Reply<T> = oneshot::Sender<Result<T, RpcError>>;

/// What clients ask of a running session.
enum SessionCommand {
    /// Start a turn.
    Send {
        message: Outgoing,
        delivery: Delivery,
        reply: Reply<TurnStarted>,
    },
    /// Stop the running turn.
    Cancel { reply: Reply<Ack> },
    /// Answer a permission request.
    Respond {
        request_id: String,
        option_id: Option<String>,
        reply: Reply<Ack>,
    },
    /// Report the queued messages.
    Queue { reply: Reply<QueueState> },
    /// Drop a queued message.
    Unqueue {
        queued_id: String,
        reply: Reply<Ack>,
    },
    /// Send a queued message now.
    SendQueued {
        queued_id: String,
        reply: Reply<TurnStarted>,
    },
    /// Report what the agent offers to set.
    Config { reply: Reply<Vec<ConfigOption>> },
    /// Fork the agent's session at a cursor; the new session's id.
    Fork {
        cursor: String,
        reply: Reply<String>,
    },
    /// Choose a setting's value.
    SetConfig {
        config_id: String,
        value: String,
        reply: Reply<Vec<ConfigOption>>,
    },
}

impl SessionCommand {
    /// Answers the command with `error` without running it.
    fn refuse(self, error: RpcError) {
        match self {
            Self::Send { reply, .. } | Self::SendQueued { reply, .. } => {
                let _ = reply.send(Err(error));
            }
            Self::Queue { reply } => {
                let _ = reply.send(Err(error));
            }
            Self::Unqueue { reply, .. } => {
                let _ = reply.send(Err(error));
            }
            Self::Cancel { reply } | Self::Respond { reply, .. } => {
                let _ = reply.send(Err(error));
            }
            Self::Config { reply } | Self::SetConfig { reply, .. } => {
                let _ = reply.send(Err(error));
            }
            Self::Fork { reply, .. } => {
                let _ = reply.send(Err(error));
            }
        }
    }
}

/// Every conversation's session, started on its first message.
pub(crate) struct Sessions {
    paths: HelmPaths,
    store: Store,
    events: broadcast::Sender<CoreEvent>,
    /// The accounts' last quota readings, for moving off a used-up one.
    quotas: Arc<Quotas>,
    /// Limits in a row and the go-ons waiting for a reset.
    resumes: Resumes,
    /// Signs the helm-mcp entry every ACP session gets.
    mcp: Arc<McpKey>,
    /// Every conversation whose turn ended or whose session failed, for
    /// the delegations that wait on it.
    turn_ends: mpsc::UnboundedSender<ConversationId>,
    /// Connected on first use, so a core with no sessions needs no daemon.
    daemon: OnceCell<DaemonLink>,
    live: tokio::sync::Mutex<
        HashMap<ConversationId, mpsc::UnboundedSender<SessionCommand>>,
    >,
}

impl Sessions {
    /// Sessions of the conversations in `store`, telling clients through
    /// `events` and turn ends through `turn_ends`.
    pub(crate) fn new(
        paths: HelmPaths,
        store: Store,
        events: broadcast::Sender<CoreEvent>,
        quotas: Arc<Quotas>,
        mcp: Arc<McpKey>,
        turn_ends: mpsc::UnboundedSender<ConversationId>,
    ) -> Self {
        Self {
            paths,
            store,
            events,
            quotas,
            mcp,
            turn_ends,
            resumes: Resumes::default(),
            daemon: OnceCell::new(),
            live: tokio::sync::Mutex::new(HashMap::new()),
        }
    }

    /// Where `conversation`'s agent works: its task's worktree, its
    /// project's folder, or `~/.helm/scratch` without a project.
    pub(crate) async fn working_directory(
        &self,
        conversation: &Conversation,
    ) -> Result<PathBuf, String> {
        // A task's conversation works in its worktree.
        if let Some(worktree) = &conversation.worktree {
            return Ok(PathBuf::from(worktree));
        }
        let Some(project_id) = &conversation.project_id else {
            let scratch = self.paths.home().join("scratch");
            std::fs::create_dir_all(&scratch).map_err(|error| {
                format!("cannot create {}: {error}", scratch.display())
            })?;
            return Ok(scratch);
        };
        let project = self
            .store
            .project(project_id)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("project {project_id} is gone"))?;
        Ok(project.path)
    }

    /// Ends the turns a previous core left running (§2.6).
    pub(crate) async fn interrupt_stale(&self) {
        let ids = match self.store.interrupt_active_conversations().await {
            Ok(ids) => ids,
            Err(error) => {
                tracing::error!("interrupting stale turns failed: {}", error);
                return;
            }
        };
        for id in ids {
            let end = ChatContent::TurnEnd(TurnEnd {
                stop_reason: StopReason::Interrupted,
                error: None,
                duration_ms: 0,
            });
            if let Err(error) = self
                .store
                .append_chat_item(&id, end.into_new_item(None))
                .await
            {
                tracing::error!(
                    "recording the interruption of {} failed: {}",
                    id,
                    error
                );
            }
        }
    }

    /// Stops every session; their agents keep running in the daemon.
    pub(crate) async fn shutdown(&self) {
        let mut live = self.live.lock().await;
        tracing::info!("stopping {} agent sessions", live.len());
        // Closing a session's commands ends it cleanly.
        live.clear();
    }

    /// Ends `conversation_id`'s agent: an idle session stops quietly; a
    /// session in a turn sees its agent exit and ends the turn. Its next
    /// message starts a new agent. `shortcut:` only a core connected to
    /// the daemon stops agents; an agent left by an earlier core runs on
    /// until its conversation is used again.
    pub(crate) async fn stop(&self, conversation_id: &ConversationId) {
        let Some(daemon) = self.daemon.get() else {
            return;
        };
        let busy = match self.store.conversation(conversation_id).await {
            Ok(conversation) => conversation
                .is_some_and(|conversation| conversation.status.is_busy()),
            Err(error) => {
                tracing::warn!(
                    "reading {} to stop its agent failed: {}",
                    conversation_id,
                    error
                );
                true
            }
        };
        if !busy {
            self.live.lock().await.remove(conversation_id);
        }
        Self::kill_agent(daemon, conversation_id).await;
    }

    /// Asks the daemon to stop every agent process of `conversation_id`.
    async fn kill_agent(daemon: &DaemonLink, conversation_id: &ConversationId) {
        let client = daemon.client();
        let owner = format!("conversation:{conversation_id}");
        let processes = match client.call(List {}).await {
            Ok(list) => list.processes,
            Err(error) => {
                tracing::warn!(
                    "listing agents to stop {} failed: {}",
                    conversation_id,
                    error
                );
                return;
            }
        };
        let running = processes.into_iter().filter(|info| {
            info.owner.as_deref() == Some(&owner) && info.exit.is_none()
        });
        for info in running {
            tracing::info!(
                "stopping agent process {} of {}",
                info.process_id,
                conversation_id
            );
            if let Err(error) = client
                .call(Kill {
                    process_id: info.process_id.clone(),
                    force: false,
                })
                .await
            {
                tracing::warn!(
                    "stopping agent process {} failed: {}",
                    info.process_id,
                    error
                );
            }
        }
    }

    /// Waits up to [`agent::EXIT_WAIT`] until no agent process of
    /// `conversation_id` runs; a wait that fails or times out is logged.
    async fn agent_gone(&self, conversation_id: &ConversationId) {
        let Ok(daemon) = self.daemon().await else {
            return;
        };
        let owner = format!("conversation:{conversation_id}");
        let deadline = tokio::time::Instant::now() + agent::EXIT_WAIT;
        loop {
            let running = match daemon.client().call(List {}).await {
                Ok(list) => list.processes.iter().any(|info| {
                    info.owner.as_deref() == Some(&owner) && info.exit.is_none()
                }),
                Err(error) => {
                    tracing::warn!(
                        "listing agents of {} failed: {}",
                        conversation_id,
                        error
                    );
                    return;
                }
            };
            if !running {
                return;
            }
            if tokio::time::Instant::now() >= deadline {
                tracing::warn!(
                    "the agent of {} did not exit within {} s",
                    conversation_id,
                    agent::EXIT_WAIT.as_secs()
                );
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }

    /// Conversation `id`, which `action` (a fork, a handoff) needs to be an
    /// idle chat: a task has exactly one conversation, and a running turn
    /// would go on in the old one.
    async fn idle_chat(
        &self,
        id: &ConversationId,
        action: &str,
    ) -> Result<Conversation, RpcError> {
        let conversation = self.store.existing_conversation(id).await?;
        if conversation.kind != ConversationKind::Chat {
            tracing::warn!("{} is not a chat: no {}", id, action);
            return Err(RpcError::new(
                RpcError::INVALID_PARAMS,
                format!("only a chat takes a {action}"),
            ));
        }
        if conversation.status.is_busy() {
            tracing::info!("{} is busy: no {} until its turn ends", id, action);
            return Err(RpcError::new(
                RpcError::CONVERSATION_BUSY,
                format!("{action} after the turn"),
            ));
        }
        Ok(conversation)
    }

    /// The daemon, connected (and started) on first use.
    pub(crate) async fn daemon(&self) -> Result<&DaemonLink, RpcError> {
        self.daemon
            .get_or_try_init(|| DaemonLink::connect(&self.paths))
            .await
            .map_err(|error| RpcError::new(RpcError::AGENT_UNAVAILABLE, error))
    }

    /// Sends `command` to `conversation_id`'s session, starting it when
    /// `start` and none runs; else `None` when none runs.
    async fn command(
        self: &Arc<Self>,
        conversation_id: &ConversationId,
        start: bool,
        command: SessionCommand,
    ) -> Result<(), SessionCommand> {
        let mut live = self.live.lock().await;
        if let Some(session) = live.get(conversation_id)
            && !session.is_closed()
        {
            return session.send(command).map_err(|error| error.0);
        }
        if !start {
            return Err(command);
        }
        let (session, commands) = mpsc::unbounded_channel();
        let recorder = Arc::new(self.recorder(conversation_id).await);
        let agent = AgentSession::new(
            Arc::clone(self),
            conversation_id.clone(),
            recorder,
        );
        tokio::spawn(agent.run(commands));
        let sent = session.send(command).map_err(|error| error.0);
        live.insert(conversation_id.clone(), session);
        sent
    }

    /// `chat.send`: starts a turn, starting the session if needed.
    pub(crate) async fn send(
        self: &Arc<Self>,
        send: SendMessage,
    ) -> Result<TurnStarted, RpcError> {
        self.known(&send.conversation_id).await?;
        // The user went on themselves: a waiting go-on would now come out
        // of nowhere, and the core may go on by itself again.
        self.cancel_resume(&send.conversation_id).await;
        self.resumes.settle(&send.conversation_id);
        let (reply, answer) = oneshot::channel();
        let command = SessionCommand::Send {
            message: Outgoing {
                text: send.text,
                images: send.images,
            },
            delivery: send.delivery,
            reply,
        };
        if self
            .command(&send.conversation_id, true, command)
            .await
            .is_err()
        {
            return Err(Self::session_gone());
        }
        answer.await.map_err(|_closed| Self::session_gone())?
    }

    /// `chat.cancel`: stops the running turn; nothing to do without one.
    pub(crate) async fn cancel(
        self: &Arc<Self>,
        cancel: CancelTurn,
    ) -> Result<Ack, RpcError> {
        let (reply, answer) = oneshot::channel();
        let command = SessionCommand::Cancel { reply };
        if self
            .command(&cancel.conversation_id, false, command)
            .await
            .is_err()
        {
            return Ok(Ack {});
        }
        answer.await.map_err(|_closed| Self::session_gone())?
    }

    /// `permission.respond`: answers a waiting permission request.
    pub(crate) async fn respond(
        self: &Arc<Self>,
        respond: RespondPermission,
    ) -> Result<Ack, RpcError> {
        let (reply, answer) = oneshot::channel();
        let command = SessionCommand::Respond {
            request_id: respond.request_id.clone(),
            option_id: respond.option_id,
            reply,
        };
        if self
            .command(&respond.conversation_id, false, command)
            .await
            .is_err()
        {
            return Err(RpcError::new(
                RpcError::NOT_FOUND,
                format!("permission {}", respond.request_id),
            ));
        }
        answer.await.map_err(|_closed| Self::session_gone())?
    }

    /// `conversation.config`: what the agent offers, starting its session.
    pub(crate) async fn config(
        self: &Arc<Self>,
        get: GetConfig,
    ) -> Result<Vec<ConfigOption>, RpcError> {
        self.known(&get.conversation_id).await?;
        let (reply, answer) = oneshot::channel();
        let command = SessionCommand::Config { reply };
        if self
            .command(&get.conversation_id, true, command)
            .await
            .is_err()
        {
            return Err(Self::session_gone());
        }
        answer.await.map_err(|_closed| Self::session_gone())?
    }

    /// `conversation.set_config`: keeps and applies a setting, starting the
    /// session to apply it.
    pub(crate) async fn set_config(
        self: &Arc<Self>,
        set: SetConfig,
    ) -> Result<Vec<ConfigOption>, RpcError> {
        self.known(&set.conversation_id).await?;
        let (reply, answer) = oneshot::channel();
        let command = SessionCommand::SetConfig {
            config_id: set.config_id,
            value: set.value,
            reply,
        };
        if self
            .command(&set.conversation_id, true, command)
            .await
            .is_err()
        {
            return Err(Self::session_gone());
        }
        answer.await.map_err(|_closed| Self::session_gone())?
    }

    /// `conversation.mark_read`: a client showed `id`; tells the others.
    pub(crate) async fn mark_read(
        &self,
        id: &ConversationId,
    ) -> Result<Ack, RpcError> {
        let read = self.store.set_conversation_unread(id, false).await?;
        let _ = self.events.send(CoreEvent::ConversationChanged(read));
        Ok(Ack {})
    }

    /// A recorder of `conversation_id` holding the queue the store kept.
    async fn recorder(&self, conversation_id: &ConversationId) -> Recorder {
        let recorder = Recorder::new(
            conversation_id.clone(),
            self.store.clone(),
            self.events.clone(),
        );
        recorder.restore_queue().await;
        recorder
    }

    /// `chat.queue`: the queued messages; without a session, those the
    /// store kept.
    pub(crate) async fn queue(
        self: &Arc<Self>,
        get: GetQueue,
    ) -> Result<QueueState, RpcError> {
        let (reply, answer) = oneshot::channel();
        let command = SessionCommand::Queue { reply };
        if self
            .command(&get.conversation_id, false, command)
            .await
            .is_err()
        {
            let kept = self.recorder(&get.conversation_id).await;
            return Ok(kept.queue_state().await);
        }
        answer.await.map_err(|_closed| Self::session_gone())?
    }

    /// `chat.unqueue`: drops a queued message.
    pub(crate) async fn unqueue(
        self: &Arc<Self>,
        unqueue: Unqueue,
    ) -> Result<Ack, RpcError> {
        let (reply, answer) = oneshot::channel();
        let command = SessionCommand::Unqueue {
            queued_id: unqueue.queued_id.clone(),
            reply,
        };
        if self
            .command(&unqueue.conversation_id, false, command)
            .await
            .is_err()
        {
            // No session: drop it from what the store kept.
            let kept = self.recorder(&unqueue.conversation_id).await;
            let id = &unqueue.queued_id;
            let removed = kept.with_queue(|queue| queue.remove(id)).await;
            return if removed {
                Ok(Ack {})
            } else {
                Err(Self::no_queued(id))
            };
        }
        answer.await.map_err(|_closed| Self::session_gone())?
    }

    /// `chat.send_queued`: sends a queued message now.
    pub(crate) async fn send_queued(
        self: &Arc<Self>,
        send: SendQueued,
    ) -> Result<TurnStarted, RpcError> {
        self.known(&send.conversation_id).await?;
        // The user going on, as in `send`.
        self.cancel_resume(&send.conversation_id).await;
        self.resumes.settle(&send.conversation_id);
        let (reply, answer) = oneshot::channel();
        let command = SessionCommand::SendQueued {
            queued_id: send.queued_id.clone(),
            reply,
        };
        // A kept queue outlives its session: start one to send it.
        if self
            .command(&send.conversation_id, true, command)
            .await
            .is_err()
        {
            return Err(Self::no_queued(&send.queued_id));
        }
        answer.await.map_err(|_closed| Self::session_gone())?
    }

    /// Tells clients every account as it now stands.
    pub(crate) async fn notify_accounts(&self) {
        match self.store.list_accounts().await {
            Ok(accounts) => {
                let _ = self.events.send(CoreEvent::AccountsChanged(accounts));
            }
            Err(error) => {
                tracing::warn!("listing accounts to notify failed: {}", error);
            }
        }
    }

    /// Goes on with `id` at `at` (Unix milliseconds), as limit item `seq`
    /// announced, unless cancelled before.
    fn wait_to_resume(
        self: &Arc<Self>,
        id: ConversationId,
        seq: i64,
        item: UsageLimitItem,
        at: i64,
    ) {
        let delay = std::time::Duration::from_millis(
            u64::try_from(at - now_ms()).unwrap_or(0),
        );
        tracing::info!("{} goes on by itself in {} s", id, delay.as_secs());
        let sessions = Arc::clone(self);
        let conversation_id = id.clone();
        let timer = tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            sessions.resume(&conversation_id, seq).await;
        })
        .abort_handle();
        self.resumes.wait(&id, Pending { seq, item, timer });
    }

    /// The timer of limit item `seq` fired: goes on unless cancelled.
    async fn resume(self: &Arc<Self>, id: &ConversationId, seq: i64) {
        if self.resumes.fired(id, seq) {
            self.go_on(id).await;
        }
    }

    /// Sends the go-on message of `id` from a task of its own, for its
    /// session, which answers it, to go on serving meanwhile. A plain
    /// function: an async one would make the session's future contain
    /// itself.
    pub(super) fn go_on_aside(self: &Arc<Self>, id: ConversationId) {
        let sessions = Arc::clone(self);
        tokio::spawn(async move { sessions.go_on(&id).await });
    }

    /// Sends the go-on message after a usage limit, starting the session
    /// if needed.
    async fn go_on(self: &Arc<Self>, id: &ConversationId) {
        tracing::info!("{} goes on after its usage limit", id);
        let (reply, answer) = oneshot::channel();
        let command = SessionCommand::Send {
            message: Outgoing::continuing(),
            delivery: Delivery::AfterTurn,
            reply,
        };
        if self.command(id, true, command).await.is_err() {
            tracing::warn!("going on with {} failed: no session", id);
            return;
        }
        match answer.await {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                tracing::warn!(
                    "going on with {} failed: {}",
                    id,
                    error.message
                );
            }
            Err(_) => {
                tracing::warn!("going on with {} failed: session ended", id)
            }
        }
    }

    /// `conversation.cancel_resume`, and the user acting: the core no
    /// longer goes on by itself; the limit item says so.
    pub(crate) async fn cancel_resume(&self, id: &ConversationId) {
        let Some(pending) = self.resumes.take(id) else {
            return;
        };
        tracing::info!("cancelled the go-on of {}", id);
        let item = UsageLimitItem {
            continue_at: None,
            ..pending.item
        };
        let (_, payload) = ChatContent::UsageLimit(item).into_parts();
        match self.store.update_chat_item(id, pending.seq, &payload).await {
            Ok(item) => {
                let _ = self.events.send(CoreEvent::ChatItem(item));
            }
            Err(error) => {
                tracing::warn!(
                    "marking the go-on of {} cancelled failed: {}",
                    id,
                    error
                );
            }
        }
    }

    /// Sets the timers of the go-ons an earlier core left waiting (§3.5).
    pub(crate) async fn restore_resumes(self: &Arc<Self>) {
        let items = match self.store.pending_resumes().await {
            Ok(items) => items,
            Err(error) => {
                tracing::error!("reading waiting go-ons failed: {}", error);
                return;
            }
        };
        for item in items {
            let Ok(ChatContent::UsageLimit(limit)) =
                ChatContent::try_from(&item)
            else {
                tracing::warn!(
                    "limit item {} of {} does not read",
                    item.seq,
                    item.conversation_id
                );
                continue;
            };
            if let Some(at) = limit.continue_at {
                self.wait_to_resume(item.conversation_id, item.seq, limit, at);
            }
        }
    }

    /// The error for a queued message no session holds.
    fn no_queued(queued_id: &str) -> RpcError {
        RpcError::new(
            RpcError::NOT_FOUND,
            format!("queued message {queued_id}"),
        )
    }

    /// Fails with `NOT_FOUND` unless the conversation exists and its agent
    /// is one Helm knows.
    async fn known(&self, id: &ConversationId) -> Result<(), RpcError> {
        let conversation = self.store.existing_conversation(id).await?;
        if find_adapter(&conversation.agent_id).is_none() {
            tracing::warn!(
                "conversation {} names unknown agent {}",
                conversation.id,
                conversation.agent_id
            );
            return Err(RpcError::new(
                RpcError::AGENT_UNAVAILABLE,
                format!("unknown agent {}", conversation.agent_id),
            ));
        }
        Ok(())
    }

    /// Tells whoever waits on turn ends that `id`'s turn is over.
    pub(crate) fn turn_ended(&self, id: &ConversationId) {
        let _ = self.turn_ends.send(id.clone());
    }

    /// Appends `content` to `id`'s log outside any agent turn, telling
    /// clients: what a discussion records itself.
    pub(crate) async fn note(&self, id: &ConversationId, content: ChatContent) {
        self.recorder_of(id).note(content).await;
    }

    /// Records `id`'s status and tells clients, for a conversation no
    /// agent session runs (a discussion).
    pub(crate) async fn set_status(
        &self,
        id: &ConversationId,
        status: ConversationStatus,
    ) {
        self.recorder_of(id).set_status(status).await;
    }

    /// A recorder of `id` with no session behind it.
    fn recorder_of(&self, id: &ConversationId) -> Recorder {
        Recorder::new(id.clone(), self.store.clone(), self.events.clone())
    }

    /// The error of a command whose session ended before answering.
    fn session_gone() -> RpcError {
        RpcError::new(RpcError::AGENT_UNAVAILABLE, "the agent session ended")
    }
}
