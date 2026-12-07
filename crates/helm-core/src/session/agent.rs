//! One conversation's agent: its process in the daemon and the ACP
//! connection to it, serving the conversation's commands until the agent
//! goes away (`docs/specs/M2-session.md` §2.2).

use std::path::PathBuf;
use std::sync::Arc;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{
    CancelNotification, ClientCapabilities, ClientSessionCapabilities,
    ContentBlock, CursorId, ForkSessionRequest, InitializeRequest,
    LoadSessionRequest, NewSessionRequest, PromptRequest,
    RequestPermissionOutcome, RequestPermissionRequest,
    RequestPermissionResponse, SelectedPermissionOutcome, SessionConfigValueId,
    SessionCursorsCapabilities, SessionId, SessionNotification,
    SetSessionConfigOptionRequest, SetSessionModeRequest, TextContent,
};
use agent_client_protocol::{Agent, Client, UntypedMessage};
use helm_agents::{AgentAdapter, DaemonLines, UsageLimit, find_adapter};
use helm_protocol::core::{Ack, CoreEvent, Delivery, RpcError, TurnStarted};
use helm_protocol::daemon::{Io, List, ProcessId, Spawn};
use helm_protocol::model::{
    ChatContent, ConfigOption, Conversation, ConversationId, StopReason,
    UsageLimitItem,
};
use helm_store::now_ms;
use tokio::sync::{mpsc, oneshot};

use super::attachment::Attachment;
use super::config::{ConfigRoute, SessionConfig};
use super::daemon::DaemonLink;
use super::limits::{AccountPick, LimitHit};
use super::queue::{Outgoing, Queue};
use super::recorder::{Recorder, TEXT_FLUSH};
use super::{SessionCommand, Sessions};
use crate::delegations::Delegations;
use crate::profiles::Brief;

/// The agent process a session talks to.
struct AgentProcess {
    process_id: ProcessId,
    output: mpsc::UnboundedReceiver<String>,
    exited: oneshot::Receiver<helm_protocol::daemon::ExitStatus>,
}

/// The steering extension codex-acp and claude-agent-acp offer in
/// `initialize` (`_meta.steering.supported`), as Antumi calls it.
const STEERING: &str = "_session/steering";

/// How long a stopped agent may take to exit before the next one starts.
pub(super) const EXIT_WAIT: std::time::Duration =
    std::time::Duration::from_secs(5);

/// How a turn ended, for what follows it.
struct TurnOutcome {
    /// It ended normally; the queue drains on it.
    normally: bool,
    /// The account's quota stopped it.
    limit: Option<UsageLimit>,
}

/// Why serving a session stopped without an error.
enum Ended {
    /// The commands closed: the core is stopping or the session was
    /// dropped.
    Stopped,
    /// The conversation moved to another account: start again as it.
    Switched,
}

/// What commands act on once the ACP session is open.
struct Live {
    connection: ConnectionTo<Agent>,
    session_id: SessionId,
    /// Each turn's end.
    ended: mpsc::UnboundedSender<TurnOutcome>,
    /// The agent takes images in prompts.
    takes_images: bool,
    /// The agent takes messages into a running turn ([`STEERING`]).
    steers: bool,
    /// The folder the session works in; forks work there too.
    cwd: PathBuf,
    /// The agent's adapter, which reads its usage-limit errors.
    adapter: &'static dyn AgentAdapter,
    /// The profile's brief, for the first prompt of a new ACP session.
    brief: PendingBrief,
}

/// A profile's brief waiting for the first prompt of a new ACP session
/// (`docs/specs/M5-agents.md` §3.3); a loaded session has it already.
struct PendingBrief(std::sync::Mutex<Option<String>>);

impl PendingBrief {
    /// `blocks` led by the brief, as its own block the chat never shows,
    /// the first time; as they are after.
    fn lead(&self, blocks: Vec<ContentBlock>) -> Vec<ContentBlock> {
        let brief = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        brief
            .map(|brief| ContentBlock::Text(TextContent::new(brief)))
            .into_iter()
            .chain(blocks)
            .collect()
    }
}

/// What `open` learns of the session and the agent.
struct Opened {
    session_id: SessionId,
    takes_images: bool,
    steers: bool,
    /// The profile's brief when the session is new; a loaded one has it
    /// in its history.
    brief: Option<String>,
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
        let error = loop {
            match self.serve(&mut commands).await {
                // The core is stopping; the next one picks the agent up.
                Ok(Ended::Stopped) => {
                    // Keep the text a running turn streamed so far.
                    self.recorder.flush().await;
                    tracing::info!(
                        "session of {} stopped",
                        self.conversation_id
                    );
                    return;
                }
                // Start again as the new account and go on at once.
                Ok(Ended::Switched) => {
                    tracing::info!(
                        "session of {} restarts as another account",
                        self.conversation_id
                    );
                    // Answered by this loop once the agent is up again.
                    self.sessions.go_on_aside(self.conversation_id.clone());
                }
                Err(error) => break error,
            }
        };
        tracing::warn!("session of {} ended: {}", self.conversation_id, error);
        self.recorder.fail(error.clone()).await;
        self.sessions.turn_ended(&self.conversation_id);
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
    ) -> Result<Ended, String> {
        let conversation = self
            .sessions
            .store
            .conversation(&self.conversation_id)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| {
                format!("conversation {} is gone", self.conversation_id)
            })?;
        let cwd = self.sessions.working_directory(&conversation).await?;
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

    /// The prepared directory of the account the conversation runs as;
    /// `None` for the user's own login. Fails rather than fall back to the
    /// user's login when the chosen account cannot be used.
    async fn account_home(
        &self,
        adapter: &dyn helm_agents::AgentAdapter,
        conversation: &Conversation,
    ) -> Result<Option<PathBuf>, String> {
        let Some(id) = conversation.account_id.clone() else {
            return Ok(None);
        };
        let account = self
            .sessions
            .store
            .account(&id)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| {
                tracing::warn!("account {} of {} is gone", id, conversation.id);
                format!("account {id} is gone")
            })?;
        crate::accounts::Accounts::prepare_home(adapter, &account).map_err(
            |error| {
                tracing::warn!("preparing account {} failed: {}", id, error);
                format!("cannot prepare account {id}: {error}")
            },
        )?;
        // The account idle longest is picked first when moving (§3.5).
        if let Err(error) = self.sessions.store.set_account_used(&id).await {
            tracing::warn!("recording the use of {} failed: {}", id, error);
        }
        tracing::info!("{} runs as account {}", conversation.id, id);
        Ok(Some(account.home_dir))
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
        let home = self.account_home(adapter, conversation).await?;
        let mut launch = adapter.launch(cwd, home.as_deref());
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

    /// Opens the ACP session, then serves commands until they stop, the
    /// agent exits or the conversation moves to another account.
    async fn drive(
        &self,
        connection: ConnectionTo<Agent>,
        conversation: &Conversation,
        cwd: PathBuf,
        commands: &mut mpsc::UnboundedReceiver<SessionCommand>,
        mut exited: oneshot::Receiver<helm_protocol::daemon::ExitStatus>,
    ) -> Result<Ended, String> {
        let adapter =
            find_adapter(&conversation.agent_id).ok_or_else(|| {
                format!("unknown agent {}", conversation.agent_id)
            })?;
        let opened = self.open(&connection, conversation, cwd.clone()).await?;
        let (ended, mut turn_ends) = mpsc::unbounded_channel();
        let live = Live {
            connection,
            session_id: opened.session_id,
            ended,
            takes_images: opened.takes_images,
            steers: opened.steers,
            cwd,
            adapter,
            brief: PendingBrief(std::sync::Mutex::new(opened.brief)),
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
                    None => return Ok(Ended::Stopped),
                },
                Some(outcome) = turn_ends.recv() => match outcome.limit {
                    Some(limit) => {
                        if self.hit_limit(limit).await {
                            self.stop_agent(&mut exited).await;
                            return Ok(Ended::Switched);
                        }
                    }
                    None => {
                        if outcome.normally {
                            self.sessions.resumes.settle(&self.conversation_id);
                        }
                        self.drain(&live, outcome.normally).await;
                        self.sessions.turn_ended(&self.conversation_id);
                    }
                },
                _ = &mut exited => return Err("the agent process exited".to_owned()),
            }
        }
    }

    /// `initialize`, then `session/load` of the stored session or
    /// `session/new`, then the conversation's kept settings; the session
    /// and what the agent can do.
    async fn open(
        &self,
        connection: &ConnectionTo<Agent>,
        conversation: &Conversation,
        cwd: PathBuf,
    ) -> Result<Opened, String> {
        // Cursors tell where the session can be forked (§5.2).
        let capabilities = ClientCapabilities::new().session(
            ClientSessionCapabilities::new()
                .cursors(SessionCursorsCapabilities::new()),
        );
        let initialized = connection
            .send_request(
                InitializeRequest::new(ProtocolVersion::V1)
                    .client_capabilities(capabilities),
            )
            .block_task()
            .await
            .map_err(|error| format!("ACP initialize failed: {error}"))?;
        let can_load = initialized.agent_capabilities.load_session;
        let takes_images =
            initialized.agent_capabilities.prompt_capabilities.image;
        let steers = initialized
            .meta
            .as_ref()
            .and_then(|meta| meta.get("steering"))
            .and_then(|steering| steering.get("supported"))
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        tracing::info!(
            "agent of {} takes messages into a turn: {}",
            conversation.id,
            steers
        );
        // Helm's own tools, for this conversation alone (M5-agents §2.1).
        let mcp_servers = vec![self.sessions.mcp.server(&conversation.id)];
        let mut brief = None;
        let session_id = match (&conversation.acp_session_id, can_load) {
            (Some(stored), true) => {
                let session_id = SessionId::new(stored.clone());
                self.recorder.set_replaying(true).await;
                let loaded = connection
                    .send_request(
                        LoadSessionRequest::new(session_id.clone(), cwd)
                            .mcp_servers(mcp_servers),
                    )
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
                brief = self.brief(conversation).await?;
                let opened = connection
                    .send_request(
                        NewSessionRequest::new(cwd).mcp_servers(mcp_servers),
                    )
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
        Ok(Opened {
            session_id,
            takes_images,
            steers,
            brief,
        })
    }

    /// What `conversation`'s profile, and its right to delegate, tell a
    /// new ACP session; `None` when there is nothing to tell.
    async fn brief(
        &self,
        conversation: &Conversation,
    ) -> Result<Option<String>, String> {
        let store = &self.sessions.store;
        let profile = match &conversation.profile_id {
            Some(id) => {
                let profile = store
                    .profile(id)
                    .await
                    .map_err(|error| error.to_string())?;
                if profile.is_none() {
                    tracing::warn!(
                        "profile {} of {} is gone; no role sent",
                        id,
                        conversation.id
                    );
                }
                profile
            }
            None => None,
        };
        let team = match store.team_run_led_in(&conversation.id).await {
            Ok(Some(run)) => store.team(&run.team_id).await,
            Ok(None) => Ok(None),
            Err(error) => Err(error),
        }
        .map_err(|error| error.to_string())?;
        // A leader never delegates: no need to ask again.
        let delegates = team.is_none()
            && Delegations::may_delegate(store, conversation)
                .await
                .map_err(|error| error.to_string())?;
        if profile.is_none() && !delegates && team.is_none() {
            return Ok(None);
        }
        tracing::info!(
            "{} will brief its new session (profile: {}, delegates: {}, team: {})",
            conversation.id,
            profile
                .as_ref()
                .map_or("none", |profile| profile.name.as_str()),
            delegates,
            team.as_ref().map_or("none", |team| team.name.as_str())
        );
        let brief = Brief {
            profile: profile.as_ref(),
            delegates,
            leads: team.as_ref(),
        };
        Ok(Some(brief.to_string()))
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
        let files = self.keep_images(&message)?;
        let text = message.text.clone();
        self.prompt(live, text, files, message.into_blocks()).await
    }

    /// Records the user's `text` with its kept image `files` as a new
    /// turn and prompts the agent with `blocks`; the turn ends on its own
    /// task. The recorder refuses it while a turn runs.
    async fn prompt(
        &self,
        live: &Live,
        text: String,
        files: Vec<String>,
        blocks: Vec<ContentBlock>,
    ) -> Result<TurnStarted, RpcError> {
        let turn_id = self.recorder.begin_turn(text, files).await?;
        let prompt = PromptRequest::new(
            live.session_id.clone(),
            live.brief.lead(blocks),
        );
        let sender = live.connection.clone();
        let recorder = Arc::clone(&self.recorder);
        let ended = live.ended.clone();
        let adapter = live.adapter;
        // The prompt answers when the turn ends; meanwhile the session
        // serves cancels and permission answers.
        let spawned = live.connection.spawn(async move {
            let result = sender.send_request(prompt).block_task().await;
            let limit = result
                .as_ref()
                .err()
                .and_then(|error| error.data.as_ref())
                .and_then(|data| adapter.usage_limit(data));
            let stop = recorder
                .end_turn(result.map_err(|error| error.to_string()))
                .await;
            let _ = ended.send(TurnOutcome {
                normally: stop == Some(StopReason::EndTurn),
                // A turn the user stopped is theirs, whatever the error.
                limit: limit.filter(|_| stop != Some(StopReason::Cancelled)),
            });
            Ok(())
        });
        if let Err(error) = spawned {
            let stop = self.recorder.end_turn(Err(error.to_string())).await;
            let _ = live.ended.send(TurnOutcome {
                normally: stop == Some(StopReason::EndTurn),
                limit: None,
            });
        }
        Ok(TurnStarted {
            turn_id,
            queued_id: None,
        })
    }

    /// Writes `message`'s images to the attachments folder; their paths.
    /// `shortcut:` images are written on the session's task; move it to a
    /// blocking thread if large images stall other commands.
    fn keep_images(&self, message: &Outgoing) -> Result<Vec<String>, RpcError> {
        let folder = self.sessions.paths.attachments();
        Attachment::check_all(&message.images)?
            .iter()
            .map(|image| image.save(&folder))
            .map(|saved| saved.map(|path| path.display().to_string()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| {
                tracing::error!("keeping an image failed: {}", error);
                RpcError::new(RpcError::INTERNAL_ERROR, error)
            })
    }

    /// Sends `message` into the running turn ([`STEERING`]); the agent
    /// goes on with it in mind. A turn that ended meanwhile gets it as a
    /// turn of its own.
    async fn steer(
        &self,
        live: &Live,
        message: Outgoing,
    ) -> Result<TurnStarted, RpcError> {
        // Kept before the agent hears of them, so a failed write never
        // leaves a message the agent has but the chat lacks.
        let files = self.keep_images(&message)?;
        let text = message.text.clone();
        let blocks = message.into_blocks();
        let params = serde_json::json!({
            "sessionId": live.session_id,
            "prompt": &blocks,
            // Never let the agent start a turn of its own for it.
            "_meta": { "steering": { "idleBehavior": "promptRequired" } },
        });
        let request =
            UntypedMessage::new(STEERING, params).map_err(|error| {
                RpcError::new(RpcError::INTERNAL_ERROR, error.to_string())
            })?;
        tracing::info!("steering the turn of {}", self.conversation_id);
        let answer = live
            .connection
            .send_request(request)
            .block_task()
            .await
            .map_err(|error| {
            tracing::warn!(
                "steering {} failed: {}",
                self.conversation_id,
                error
            );
            RpcError::new(
                RpcError::AGENT_UNAVAILABLE,
                format!("插话失败：{error}"),
            )
        })?;
        let outcome = answer.get("outcome").and_then(serde_json::Value::as_str);
        match outcome {
            Some("injected" | "startedNewTurn") => {
                let turn_id = self
                    .recorder
                    .steer_message(text, files)
                    .await
                    .unwrap_or_default();
                Ok(TurnStarted {
                    turn_id,
                    queued_id: None,
                })
            }
            Some("promptRequired") => {
                tracing::info!(
                    "the turn of {} ended before the steer; sending it",
                    self.conversation_id
                );
                self.prompt(live, text, files, blocks).await
            }
            other => {
                tracing::warn!(
                    "steering {} answered {:?}",
                    self.conversation_id,
                    other
                );
                Err(RpcError::new(
                    RpcError::AGENT_UNAVAILABLE,
                    format!("插话失败：{}", other.unwrap_or("无结果")),
                ))
            }
        }
    }

    /// `conversation.fork` at the agent: a new session whose history is
    /// this one's before `cursor`; its id.
    async fn fork(
        &self,
        live: &Live,
        cursor: String,
    ) -> Result<String, RpcError> {
        if self.recorder.is_busy().await {
            return Err(RpcError::new(
                RpcError::CONVERSATION_BUSY,
                "fork after the turn",
            ));
        }
        tracing::info!("forking {} at {}", self.conversation_id, cursor);
        let forked = live
            .connection
            .send_request(
                ForkSessionRequest::new(
                    live.session_id.clone(),
                    live.cwd.clone(),
                )
                .cursor_id(CursorId::new(cursor)),
            )
            .block_task()
            .await
            .map_err(|error| {
                tracing::warn!(
                    "forking {} failed: {}",
                    self.conversation_id,
                    error
                );
                RpcError::new(
                    RpcError::AGENT_UNAVAILABLE,
                    format!("ACP session/fork failed: {error}"),
                )
            })?;
        Ok(forked.session_id.to_string())
    }

    /// After a turn the quota stopped (§3.5): marks the account used up,
    /// then moves the conversation to another account or waits for the
    /// reset, and records which in a limit item. Whether it moved, so the
    /// agent must start again as the new account.
    async fn hit_limit(&self, limit: UsageLimit) -> bool {
        let id = &self.conversation_id;
        let store = &self.sessions.store;
        let conversation = match store.conversation(id).await {
            Ok(Some(conversation)) => conversation,
            Ok(None) => return false,
            Err(error) => {
                tracing::warn!(
                    "reading {} after its limit failed: {}",
                    id,
                    error
                );
                return false;
            }
        };
        let accounts = store.list_accounts().await.unwrap_or_else(|error| {
            tracing::warn!("listing accounts after a limit failed: {}", error);
            Vec::new()
        });
        let quotas = self.sessions.quotas.list();
        let pick = AccountPick {
            accounts: &accounts,
            quotas: &quotas,
            now: now_ms(),
        };
        let current = conversation.account_id.clone();
        let hit = LimitHit {
            resets_at: limit.resets_at.or_else(|| {
                current
                    .as_ref()
                    .and_then(|account| pick.spent_until(account))
            }),
            streak: self.sessions.resumes.hit(id),
            now: pick.now,
        };
        tracing::info!(
            "{} hit the usage limit of account {:?} ({} in a row), back at {}",
            id,
            current,
            hit.streak,
            hit.back_at()
        );
        if let Some(account) = &current {
            match store.set_account_limited(account, hit.back_at()).await {
                // The settings page shows it limited.
                Ok(()) => self.sessions.notify_accounts().await,
                Err(error) => {
                    tracing::warn!(
                        "marking {} limited failed: {}",
                        account,
                        error
                    );
                }
            }
        }
        // A conversation whose account the user chose waits for it.
        let next = (hit.goes_on() && !conversation.account_pinned)
            .then(|| pick.pick(&conversation.agent_id, current.as_ref()))
            .flatten();
        let moved = match next {
            Some(next) => self.move_to(next).await,
            None => false,
        };
        let item = UsageLimitItem {
            resets_at: hit.resets_at,
            switched_to: next.filter(|_| moved).map(|next| next.label.clone()),
            continue_at: if moved { None } else { hit.continue_at() },
        };
        let seq = self
            .recorder
            .note(ChatContent::UsageLimit(item.clone()))
            .await;
        if let (false, Some(seq), Some(at)) = (moved, seq, item.continue_at) {
            self.sessions.wait_to_resume(id.clone(), seq, item, at);
        }
        moved
    }

    /// Sets the conversation to run as `account` from its next start, as
    /// the core's choice, and tells clients; whether it took.
    async fn move_to(&self, account: &helm_protocol::model::Account) -> bool {
        let id = &self.conversation_id;
        let store = &self.sessions.store;
        tracing::info!("{} moves to account {}", id, account.id);
        if let Err(error) = store
            .set_conversation_account(id, Some(&account.id), false)
            .await
        {
            tracing::warn!("moving {} to {} failed: {}", id, account.id, error);
            return false;
        }
        match store.conversation(id).await {
            Ok(Some(changed)) => {
                let _ = self
                    .sessions
                    .events
                    .send(CoreEvent::ConversationChanged(changed));
            }
            Ok(None) => {}
            Err(error) => tracing::warn!("reading {} failed: {}", id, error),
        }
        true
    }

    /// Stops the agent process and waits a moment for it to exit, so the
    /// next start does not reattach to it.
    async fn stop_agent(
        &self,
        exited: &mut oneshot::Receiver<helm_protocol::daemon::ExitStatus>,
    ) {
        match self.sessions.daemon().await {
            Ok(daemon) => {
                Sessions::kill_agent(daemon, &self.conversation_id).await
            }
            Err(error) => {
                tracing::warn!("stopping the agent failed: {}", error.message);
            }
        }
        if tokio::time::timeout(EXIT_WAIT, exited).await.is_err() {
            tracing::warn!(
                "the agent of {} did not exit within {} s",
                self.conversation_id,
                EXIT_WAIT.as_secs()
            );
        }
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
            (true, Delivery::Steer) if live.steers => {
                return self.steer(live, message).await;
            }
            (true, Delivery::AfterTurn) => false,
            // An agent that cannot steer is interrupted instead.
            (true, Delivery::Interrupt | Delivery::Steer) => true,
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
                // A client reading the config has just opened the
                // conversation: it wants the context usage too.
                self.recorder.tell_context().await;
            }
            SessionCommand::Fork { cursor, reply } => {
                let _ = reply.send(self.fork(live, cursor).await);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_brief_leads_the_first_prompt_only() {
        let text = |said: &str| ContentBlock::Text(TextContent::new(said));
        let brief = PendingBrief(std::sync::Mutex::new(Some("role".into())));
        assert_eq!(brief.lead(vec![text("hi")]), [text("role"), text("hi")]);
        assert_eq!(brief.lead(vec![text("again")]), [text("again")]);
    }
}
