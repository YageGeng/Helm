//! Agent sessions: each conversation's agent runs in the daemon and talks
//! ACP to an [`agent::AgentSession`] task here, which a [`Recorder`]
//! turns into chat items (see `docs/specs/M2-session.md`).

mod agent;
mod attachment;
mod config;
pub(crate) mod daemon;
mod queue;
mod recorder;

use std::collections::HashMap;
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
    ChatContent, ConfigOption, ConversationId, ConversationStatus, StopReason,
    TurnEnd,
};
use helm_store::Store;
use tokio::sync::{OnceCell, broadcast, mpsc, oneshot};

use self::agent::AgentSession;
use self::daemon::DaemonLink;
use self::queue::Outgoing;
use self::recorder::Recorder;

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
        }
    }
}

/// Every conversation's session, started on its first message.
pub(crate) struct Sessions {
    paths: HelmPaths,
    store: Store,
    events: broadcast::Sender<CoreEvent>,
    /// Connected on first use, so a core with no sessions needs no daemon.
    daemon: OnceCell<DaemonLink>,
    live: tokio::sync::Mutex<
        HashMap<ConversationId, mpsc::UnboundedSender<SessionCommand>>,
    >,
}

impl Sessions {
    /// Sessions of the conversations in `store`, telling clients through
    /// `events`.
    pub(crate) fn new(
        paths: HelmPaths,
        store: Store,
        events: broadcast::Sender<CoreEvent>,
    ) -> Self {
        Self {
            paths,
            store,
            events,
            daemon: OnceCell::new(),
            live: tokio::sync::Mutex::new(HashMap::new()),
        }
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
            Ok(conversation) => conversation.is_some_and(|conversation| {
                matches!(
                    conversation.status,
                    ConversationStatus::Running | ConversationStatus::Waiting
                )
            }),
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
        let recorder = Arc::new(Recorder::new(
            conversation_id.clone(),
            self.store.clone(),
            self.events.clone(),
        ));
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

    /// `chat.queue`: the queued messages; none without a session.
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
            return Ok(QueueState {
                conversation_id: get.conversation_id,
                held: false,
                items: Vec::new(),
            });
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
            return Err(Self::no_queued(&unqueue.queued_id));
        }
        answer.await.map_err(|_closed| Self::session_gone())?
    }

    /// `chat.send_queued`: sends a queued message now.
    pub(crate) async fn send_queued(
        self: &Arc<Self>,
        send: SendQueued,
    ) -> Result<TurnStarted, RpcError> {
        let (reply, answer) = oneshot::channel();
        let command = SessionCommand::SendQueued {
            queued_id: send.queued_id.clone(),
            reply,
        };
        if self
            .command(&send.conversation_id, false, command)
            .await
            .is_err()
        {
            return Err(Self::no_queued(&send.queued_id));
        }
        answer.await.map_err(|_closed| Self::session_gone())?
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
        let conversation =
            self.store.conversation(id).await?.ok_or_else(|| {
                RpcError::new(RpcError::NOT_FOUND, format!("conversation {id}"))
            })?;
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

    /// The error of a command whose session ended before answering.
    fn session_gone() -> RpcError {
        RpcError::new(RpcError::AGENT_UNAVAILABLE, "the agent session ended")
    }
}
