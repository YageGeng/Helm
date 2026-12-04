//! One conversation's agent: its process in the daemon and the ACP
//! connection to it, serving the conversation's commands until the agent
//! goes away (`docs/specs/M2-session.md` §2.2).

use std::path::PathBuf;
use std::sync::Arc;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{
    CancelNotification, ContentBlock, ImageContent, InitializeRequest,
    LoadSessionRequest, NewSessionRequest, PromptRequest,
    RequestPermissionOutcome, RequestPermissionRequest,
    RequestPermissionResponse, SelectedPermissionOutcome, SessionConfigValueId,
    SessionId, SessionNotification, SetSessionConfigOptionRequest,
    SetSessionModeRequest, TextContent,
};
use agent_client_protocol::{Agent, Client};
use helm_agents::{DaemonLines, find_adapter};
use helm_protocol::core::{Ack, Delivery, RpcError, TurnStarted};
use helm_protocol::daemon::{Io, List, ProcessId, Spawn};
use helm_protocol::model::{
    ConfigOption, Conversation, ConversationId, StopReason,
};
use tokio::sync::{mpsc, oneshot};

use super::attachment::Attachment;
use super::config::{ConfigRoute, SessionConfig};
use super::daemon::DaemonLink;
use super::queue::{Outgoing, Queue};
use super::recorder::{Recorder, TEXT_FLUSH};
use super::{SessionCommand, Sessions};

/// The agent process a session talks to.
struct AgentProcess {
    process_id: ProcessId,
    output: mpsc::UnboundedReceiver<String>,
    exited: oneshot::Receiver<helm_protocol::daemon::ExitStatus>,
}

/// What commands act on once the ACP session is open.
struct Live {
    connection: ConnectionTo<Agent>,
    session_id: SessionId,
    /// Each turn's end, `true` when it ended normally; the queue drains
    /// on it.
    ended: mpsc::UnboundedSender<bool>,
    /// The agent takes images in prompts.
    takes_images: bool,
}

/// One conversation's running session.
pub(super) struct AgentSession {
    sessions: Arc<Sessions>,
    conversation_id: ConversationId,
    recorder: Arc<Recorder>,
}

impl AgentSession {
    /// A session for `conversation_id`, recording through `recorder`.
    pub(super) fn new(
        sessions: Arc<Sessions>,
        conversation_id: ConversationId,
        recorder: Arc<Recorder>,
    ) -> Self {
        Self {
            sessions,
            conversation_id,
            recorder,
        }
    }

    /// Serves `commands` until the agent goes away, then refuses what is
    /// left.
    pub(super) async fn run(
        self,
        mut commands: mpsc::UnboundedReceiver<SessionCommand>,
    ) {
        tracing::info!("session of {} starting", self.conversation_id);
        let error = match self.serve(&mut commands).await {
            // The core is stopping; the next one picks the agent up.
            Ok(()) => {
                // Keep the text a running turn streamed so far.
                self.recorder.flush().await;
                tracing::info!("session of {} stopped", self.conversation_id);
                return;
            }
            Err(error) => error,
        };
        tracing::warn!("session of {} ended: {}", self.conversation_id, error);
        self.recorder.fail(error.clone()).await;
        commands.close();
        while let Ok(command) = commands.try_recv() {
            command.refuse(RpcError::new(
                RpcError::AGENT_UNAVAILABLE,
                error.clone(),
            ));
        }
    }

    /// Connects to the agent and serves commands; why it stopped.
    async fn serve(
        &self,
        commands: &mut mpsc::UnboundedReceiver<SessionCommand>,
    ) -> Result<(), String> {
        let conversation = self
            .sessions
            .store
            .conversation(&self.conversation_id)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| {
                format!("conversation {} is gone", self.conversation_id)
            })?;
        let cwd = self.working_directory(&conversation).await?;
        let daemon = self
            .sessions
            .daemon()
            .await
            .map_err(|error| error.message)?;
        let process = self.process(daemon, &conversation, &cwd).await?;
        let lines = DaemonLines::new(
            daemon.client(),
            process.process_id,
            process.output,
        );

        let updates = Arc::clone(&self.recorder);
        let permissions = Arc::clone(&self.recorder);
        let exited = process.exited;
        Client
            .v1()
            .on_receive_notification(
                async move |notification: SessionNotification, _connection| {
                    updates.update(notification.update).await;
                    Ok(())
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .on_receive_request(
                async move |request: RequestPermissionRequest,
                            responder,
                            connection| {
                    let answered = permissions.ask(&request).await;
                    // Waiting here would stall the connection: wait aside.
                    connection.spawn(async move {
                        let outcome = match answered.await {
                            Ok(Some(option_id)) => {
                                RequestPermissionOutcome::Selected(
                                    SelectedPermissionOutcome::new(option_id),
                                )
                            }
                            _ => RequestPermissionOutcome::Cancelled,
                        };
                        responder
                            .respond(RequestPermissionResponse::new(outcome))
                    })
                },
                agent_client_protocol::on_receive_request!(),
            )
            .connect_with(lines.into_lines(), async |connection| {
                Ok(self
                    .drive(connection, &conversation, cwd, commands, exited)
                    .await)
            })
            .await
            .map_err(|error| format!("ACP connection failed: {error}"))?
    }

    /// The project's folder, or `~/.helm/scratch` without a project.
    async fn working_directory(
        &self,
        conversation: &Conversation,
    ) -> Result<PathBuf, String> {
        // A task's conversation works in its worktree.
        if let Some(worktree) = &conversation.worktree {
            return Ok(PathBuf::from(worktree));
        }
        let Some(project_id) = &conversation.project_id else {
            let scratch = self.sessions.paths.home().join("scratch");
            std::fs::create_dir_all(&scratch).map_err(|error| {
                format!("cannot create {}: {error}", scratch.display())
            })?;
            return Ok(scratch);
        };
        let project = self
            .sessions
            .store
            .project(project_id)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("project {project_id} is gone"))?;
        Ok(project.path)
    }

    /// Reattaches to the conversation's agent if it still runs in the
    /// daemon, else starts one.
    async fn process(
        &self,
        daemon: &DaemonLink,
        conversation: &Conversation,
        cwd: &std::path::Path,
    ) -> Result<AgentProcess, String> {
        let client = daemon.client();
        let owner = format!("conversation:{}", conversation.id);
        let running = client
            .call(List {})
            .await
            .map_err(|error| error.to_string())?
            .processes
            .into_iter()
            .find(|info| {
                info.owner.as_deref() == Some(&owner) && info.exit.is_none()
            });
        if let Some(info) = running {
            // What it printed before belongs to an earlier connection.
            let (_, output, exited) = daemon.attach(&info.process_id).await?;
            tracing::info!(
                "reattached {} to agent process {}",
                conversation.id,
                info.process_id
            );
            return Ok(AgentProcess {
                process_id: info.process_id,
                output,
                exited,
            });
        }

        let adapter =
            find_adapter(&conversation.agent_id).ok_or_else(|| {
                format!("unknown agent {}", conversation.agent_id)
            })?;
        let mut launch = adapter.launch(cwd, None);
        launch.owner = Some(owner);
        let spawned = client
            .call(Spawn {
                launch,
                io: Io::Pipe,
            })
            .await
            .map_err(|error| {
                format!("cannot start {}: {error}", conversation.agent_id)
            })?;
        // An ACP agent says nothing before `initialize`, so the attach's
        // buffer is empty; attaching catches an agent that died at once.
        let (_, output, exited) = daemon.attach(&spawned.process_id).await?;
        tracing::info!(
            "started agent process {} for {}",
            spawned.process_id,
            conversation.id
        );
        Ok(AgentProcess {
            process_id: spawned.process_id,
            output,
            exited,
        })
    }

    /// Opens the ACP session, then serves commands until they stop or the
    /// agent exits.
    async fn drive(
        &self,
        connection: ConnectionTo<Agent>,
        conversation: &Conversation,
        cwd: PathBuf,
        commands: &mut mpsc::UnboundedReceiver<SessionCommand>,
        mut exited: oneshot::Receiver<helm_protocol::daemon::ExitStatus>,
    ) -> Result<(), String> {
        let (session_id, takes_images) =
            self.open(&connection, conversation, cwd).await?;
        let (ended, mut turn_ends) = mpsc::unbounded_channel();
        let live = Live {
            connection,
            session_id,
            ended,
            takes_images,
        };
        // Streamed text is stored and told in batches; this sends the
        // last batch when no chunk follows it.
        let mut flush = tokio::time::interval(TEXT_FLUSH);
        flush.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = flush.tick() => self.recorder.flush().await,
                command = commands.recv() => match command {
                    Some(command) => self.handle(&live, command).await,
                    None => return Ok(()),
                },
                Some(normally) = turn_ends.recv() => self.drain(&live, normally).await,
                _ = &mut exited => return Err("the agent process exited".to_owned()),
            }
        }
    }

    /// `initialize`, then `session/load` of the stored session or
    /// `session/new`, then the conversation's kept settings; the session
    /// and whether the agent takes images.
    async fn open(
        &self,
        connection: &ConnectionTo<Agent>,
        conversation: &Conversation,
        cwd: PathBuf,
    ) -> Result<(SessionId, bool), String> {
        let initialized = connection
            .send_request(InitializeRequest::new(ProtocolVersion::V1))
            .block_task()
            .await
            .map_err(|error| format!("ACP initialize failed: {error}"))?;
        let can_load = initialized.agent_capabilities.load_session;
        let takes_images =
            initialized.agent_capabilities.prompt_capabilities.image;
        let session_id = match (&conversation.acp_session_id, can_load) {
            (Some(stored), true) => {
                let session_id = SessionId::new(stored.clone());
                self.recorder.set_replaying(true).await;
                let loaded = connection
                    .send_request(LoadSessionRequest::new(
                        session_id.clone(),
                        cwd,
                    ))
                    .block_task()
                    .await;
                self.recorder.set_replaying(false).await;
                let loaded = loaded.map_err(|error| {
                    format!("ACP session/load failed: {error}")
                })?;
                self.recorder
                    .offer_config(SessionConfig::offered(
                        loaded.config_options.as_deref(),
                        loaded.modes.as_ref(),
                    ))
                    .await;
                tracing::info!(
                    "loaded ACP session {} for {}",
                    session_id,
                    conversation.id
                );
                session_id
            }
            _ => {
                let opened = connection
                    .send_request(NewSessionRequest::new(cwd))
                    .block_task()
                    .await
                    .map_err(|error| {
                        format!("ACP session/new failed: {error}")
                    })?;
                self.recorder
                    .offer_config(SessionConfig::offered(
                        opened.config_options.as_deref(),
                        opened.modes.as_ref(),
                    ))
                    .await;
                let session_id = opened.session_id;
                self.sessions
                    .store
                    .set_acp_session(&conversation.id, &session_id.to_string())
                    .await
                    .map_err(|error| error.to_string())?;
                tracing::info!(
                    "opened ACP session {} for {}",
                    session_id,
                    conversation.id
                );
                session_id
            }
        };
        // Re-apply what the user chose before; the agent forgets it with
        // a new process.
        let chosen = conversation.options.as_object().into_iter().flatten();
        for (id, value) in chosen {
            let Some(value) = value.as_str() else {
                continue;
            };
            match self.recorder.config_option(id).await {
                Some((option, _)) if option.current == value => {}
                Some((_, route)) => {
                    if let Err(error) = self
                        .apply_config(connection, &session_id, route, id, value)
                        .await
                    {
                        tracing::warn!(
                            "kept setting {}={} of {} not applied: {}",
                            id,
                            value,
                            conversation.id,
                            error
                        );
                    }
                }
                None => tracing::warn!(
                    "agent of {} offers no setting {}; kept {} ignored",
                    conversation.id,
                    id,
                    value
                ),
            }
        }
        Ok((session_id, takes_images))
    }

    /// Sets `id` to `value` at the agent, the way `route` says.
    async fn apply_config(
        &self,
        connection: &ConnectionTo<Agent>,
        session_id: &SessionId,
        route: ConfigRoute,
        id: &str,
        value: &str,
    ) -> Result<(), String> {
        tracing::info!(
            "setting {} to {} for {}",
            id,
            value,
            self.conversation_id
        );
        match route {
            ConfigRoute::LegacyMode => {
                connection
                    .send_request(SetSessionModeRequest::new(
                        session_id.clone(),
                        value.to_owned(),
                    ))
                    .block_task()
                    .await
                    .map_err(|error| {
                        format!("ACP session/set_mode {value} failed: {error}")
                    })?;
                self.recorder.config_changed(None, id, value).await;
            }
            ConfigRoute::Option => {
                let answered = connection
                    .send_request(SetSessionConfigOptionRequest::new(
                        session_id.clone(),
                        id.to_owned(),
                        SessionConfigValueId::new(value.to_owned()),
                    ))
                    .block_task()
                    .await
                    .map_err(|error| {
                        format!(
                            "ACP session/set_config_option {id} failed: {error}"
                        )
                    })?;
                self.recorder
                    .config_changed(Some(&answered.config_options), id, value)
                    .await;
            }
        }
        Ok(())
    }

    /// `conversation.set_config` on a running session: refused during a
    /// turn, else kept for the conversation and applied.
    async fn set_config(
        &self,
        connection: &ConnectionTo<Agent>,
        session_id: &SessionId,
        id: &str,
        value: &str,
    ) -> Result<Vec<ConfigOption>, RpcError> {
        if self.recorder.is_busy().await {
            return Err(RpcError::new(
                RpcError::CONVERSATION_BUSY,
                "change settings after the turn",
            ));
        }
        let Some((option, route)) = self.recorder.config_option(id).await
        else {
            tracing::warn!(
                "{} has no setting {} to change",
                self.conversation_id,
                id
            );
            return Err(RpcError::new(
                RpcError::INVALID_PARAMS,
                format!("the agent offers no setting {id}"),
            ));
        };
        if !option.choices.iter().any(|choice| choice.value == value) {
            return Err(RpcError::new(
                RpcError::INVALID_PARAMS,
                format!("{value} is not a choice of {id}"),
            ));
        }
        self.sessions
            .store
            .set_conversation_option(&self.conversation_id, id, value)
            .await?;
        self.apply_config(connection, session_id, route, id, value)
            .await
            .map_err(|error| {
                RpcError::new(RpcError::AGENT_UNAVAILABLE, error)
            })?;
        Ok(self.recorder.config_options().await)
    }

    /// Starts a turn with `message`; its end is reported on `live.ended`.
    async fn start_turn(
        &self,
        live: &Live,
        message: Outgoing,
    ) -> Result<TurnStarted, RpcError> {
        if self.recorder.is_busy().await {
            return Err(RpcError::new(
                RpcError::CONVERSATION_BUSY,
                format!("{} is already running a turn", self.conversation_id),
            ));
        }
        // shortcut: images are written on the session's task; move it to a
        // blocking thread if large images stall other commands.
        let folder = self.sessions.paths.attachments();
        let files = Attachment::check_all(&message.images)?
            .iter()
            .map(|image| image.save(&folder))
            .map(|saved| saved.map(|path| path.display().to_string()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| {
                tracing::error!("keeping an image failed: {}", error);
                RpcError::new(RpcError::INTERNAL_ERROR, error)
            })?;
        let turn_id = self
            .recorder
            .begin_turn(message.text.clone(), files)
            .await?;
        let blocks =
            std::iter::once(ContentBlock::Text(TextContent::new(message.text)))
                .chain(message.images.into_iter().map(|image| {
                    ContentBlock::Image(ImageContent::new(
                        image.data,
                        image.mime_type,
                    ))
                }))
                .collect();
        let prompt = PromptRequest::new(live.session_id.clone(), blocks);
        let sender = live.connection.clone();
        let recorder = Arc::clone(&self.recorder);
        let ended = live.ended.clone();
        // The prompt answers when the turn ends; meanwhile the session
        // serves cancels and permission answers.
        let spawned = live.connection.spawn(async move {
            let result = sender.send_request(prompt).block_task().await;
            let stop = recorder
                .end_turn(
                    result
                        .map(|done| done.stop_reason)
                        .map_err(|error| error.to_string()),
                )
                .await;
            let _ = ended.send(stop == Some(StopReason::EndTurn));
            Ok(())
        });
        if let Err(error) = spawned {
            let stop = self.recorder.end_turn(Err(error.to_string())).await;
            let _ = live.ended.send(stop == Some(StopReason::EndTurn));
        }
        Ok(TurnStarted {
            turn_id,
            queued_id: None,
        })
    }

    /// After a turn ends: sends the next queued message, if it may go.
    async fn drain(&self, live: &Live, normally: bool) {
        let Some(message) =
            self.recorder.with_queue(|queue| queue.next(normally)).await
        else {
            return;
        };
        tracing::info!("sending a queued message of {}", self.conversation_id);
        if let Err(error) = self.start_turn(live, message).await {
            tracing::warn!(
                "sending the queued message of {} failed: {}",
                self.conversation_id,
                error.message
            );
        }
    }

    /// Stops the running turn, if any.
    async fn cancel_turn(&self, live: &Live) {
        if !self.recorder.cancel().await {
            return;
        }
        tracing::info!("cancelling the turn of {}", self.conversation_id);
        if let Err(error) = live
            .connection
            .send_notification(CancelNotification::new(live.session_id.clone()))
        {
            tracing::warn!("sending session/cancel failed: {}", error);
        }
    }

    /// `chat.send`: starts a turn, or queues the message while one runs
    /// as `delivery` says.
    async fn send(
        &self,
        live: &Live,
        message: Outgoing,
        delivery: Delivery,
    ) -> Result<TurnStarted, RpcError> {
        // Refuse what cannot be sent now rather than when it leaves the
        // queue.
        if !message.images.is_empty() && !live.takes_images {
            tracing::warn!(
                "the agent of {} takes no images",
                self.conversation_id
            );
            return Err(RpcError::new(
                RpcError::INVALID_PARAMS,
                "该 agent 不支持图片",
            ));
        }
        let busy = self.recorder.is_busy().await;
        let urgent = match (busy, delivery) {
            (false, _) => {
                self.recorder.with_queue(Queue::release).await;
                return self.start_turn(live, message).await;
            }
            (true, Delivery::Now) => {
                return self.start_turn(live, message).await;
            }
            (true, Delivery::AfterTurn) => false,
            (true, Delivery::Interrupt) => true,
        };
        // A queued message is checked now; one sent now, by its turn.
        Attachment::check_all(&message.images)?;
        let queued_id = self
            .recorder
            .with_queue(|queue| queue.push(message, urgent))
            .await;
        tracing::info!(
            "queued a message of {} (interrupting: {})",
            self.conversation_id,
            urgent
        );
        if urgent {
            self.cancel_turn(live).await;
        }
        Ok(TurnStarted {
            turn_id: String::new(),
            queued_id: Some(queued_id),
        })
    }

    /// `chat.send_queued`: sends a queued message now, between turns.
    async fn send_queued(
        &self,
        live: &Live,
        queued_id: &str,
    ) -> Result<TurnStarted, RpcError> {
        if self.recorder.is_busy().await {
            return Err(RpcError::new(
                RpcError::CONVERSATION_BUSY,
                "a turn is running",
            ));
        }
        let message = self
            .recorder
            .with_queue(|queue| queue.take(queued_id))
            .await
            .ok_or_else(|| {
                RpcError::new(
                    RpcError::NOT_FOUND,
                    format!("queued message {queued_id}"),
                )
            })?;
        self.start_turn(live, message).await
    }

    /// Runs one client command.
    async fn handle(&self, live: &Live, command: SessionCommand) {
        let (connection, session_id) = (&live.connection, &live.session_id);
        match command {
            SessionCommand::Send {
                message,
                delivery,
                reply,
            } => {
                let _ = reply.send(self.send(live, message, delivery).await);
            }
            SessionCommand::Cancel { reply } => {
                self.cancel_turn(live).await;
                let _ = reply.send(Ok(Ack {}));
            }
            SessionCommand::Queue { reply } => {
                let _ = reply.send(Ok(self.recorder.queue_state().await));
            }
            SessionCommand::Unqueue { queued_id, reply } => {
                let removed = self
                    .recorder
                    .with_queue(|queue| queue.remove(&queued_id))
                    .await;
                let _ = reply.send(if removed {
                    Ok(Ack {})
                } else {
                    Err(RpcError::new(
                        RpcError::NOT_FOUND,
                        format!("queued message {queued_id}"),
                    ))
                });
            }
            SessionCommand::SendQueued { queued_id, reply } => {
                let _ = reply.send(self.send_queued(live, &queued_id).await);
            }
            SessionCommand::Respond {
                request_id,
                option_id,
                reply,
            } => {
                let answered =
                    self.recorder.answer(&request_id, option_id).await;
                let _ = reply.send(answered.map(|()| Ack {}));
            }
            SessionCommand::Config { reply } => {
                let _ = reply.send(Ok(self.recorder.config_options().await));
            }
            SessionCommand::SetConfig {
                config_id,
                value,
                reply,
            } => {
                let set = self
                    .set_config(connection, session_id, &config_id, &value)
                    .await;
                let _ = reply.send(set);
            }
        }
    }
}
