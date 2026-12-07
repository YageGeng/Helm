//! Helm's core: serves clients JSON-RPC over a token-guarded WebSocket on
//! 127.0.0.1 (see `docs/specs/M1-core-shell.md`) and runs their
//! conversations' agent sessions (`docs/specs/M2-session.md`).

mod accounts;
mod conversations;
mod delegations;
mod discussions;
mod files;
mod git;
mod mcp;
mod profiles;
mod quotas;
mod scheduler;
mod session;
mod settings;
mod tasks;
mod teams;
mod terminals;
mod todos;

use std::future::Future;
use std::io::{ErrorKind, Write as _};
use std::net::{Ipv4Addr, SocketAddr};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use helm_protocol::HelmPaths;
use helm_protocol::core::{
    Ack, AddAccount, AgentInfo, ArchiveConversation, CORE_PROTOCOL_VERSION,
    CancelResume, CancelTask, CancelTurn, CleanWorktree, CloseTerminal,
    CoreEndpoint, CoreEvent, CoreMethod, DeleteAccount, DeleteConversation,
    DeleteTask, ForkConversation, GetConfig, GetGitStatus, GetQueue,
    GetTaskChanges, GetTaskDiff, GitCommit, Handoff, ListAccounts, ListAgents,
    ListArchived, ListChatItems, ListConversations, ListDirFiles, ListFiles,
    ListProjects, ListQuotas, ListTasks, LoginAccount, MarkRead, MoveTask,
    OpenTerminal, ReadFile, RefreshQuotas, RenameAccount, ReopenTask,
    ResizeTerminal, RespondPermission, RpcError, RpcNotification, RpcOutcome,
    RpcRequest, RpcResponse, SendMessage, SendQueued, SetConfig,
    SetConversationAccount, StartTask, SubmitTask, SystemHello,
    SystemHelloResult, UnarchiveConversation, Unqueue, UpdateTask, UsageQuery,
    WriteFile, WriteTerminal,
};
use helm_protocol::core::{
    AddTodos, AgentDispatch, ArchiveProfile, ArchiveTeam, CancelAgentCall,
    CheckTodo, ClientKind, GetTeamRun, ListAgentCalls, ListProfiles, ListTeams,
    ListTodos, McpAgentStatus, McpCancelCall, McpCheckTodo, McpListAgents,
    McpListTodos, McpTeamRoster, McpTools, McpToolsets, ReadCommand,
    RemoveTodo, RetryWork, RunCommand, SaveProfile, SaveTeam, StopCommand,
    TeamDispatch, TeamFinish,
};
use helm_protocol::core::{
    DeleteSchedule, ListScheduleRuns, ListSchedules, MarkScheduleSeen,
    NewSchedule, RunSchedule, UpdateSchedule,
};
use helm_protocol::discussion::{GetDiscussion, NewDiscussion};
use helm_protocol::model::{
    Conversation, ConversationId, NewConversation, NewProject, NewTask,
};
use helm_protocol::settings::{GetSettings, SetSettings};
use helm_store::Store;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{
    ErrorResponse, Request, Response,
};
use tokio_tungstenite::tungstenite::http::StatusCode;

/// Random bytes in a connection token.
const TOKEN_BYTES: usize = 32;
/// How long probing a previous core's port may take.
const PROBE_TIMEOUT: Duration = Duration::from_secs(1);
/// Notifications a slow client may fall behind by before it is dropped.
const EVENT_BACKLOG: usize = 4096;

/// Why the core could not start serving.
#[derive(Debug, thiserror::Error)]
pub enum CoreError {
    /// Another core answers on the port in `core.json`; not a failure for
    /// callers that only need one running.
    #[error("another Helm core is already serving on port {0}")]
    AlreadyRunning(u16),
    /// Listening or writing `core.json` failed.
    #[error("cannot start the core: {0}")]
    Io(#[from] std::io::Error),
    /// The system gave no random bytes for the token.
    #[error("cannot generate a connection token: {0}")]
    Random(getrandom::Error),
}

/// A bound core: listening, with its endpoint written to `core.json`.
pub struct CoreServer {
    paths: HelmPaths,
    listener: TcpListener,
    endpoint_file: PathBuf,
    token: String,
    version: String,
    /// Signs the tokens of conversations' helm-mcp processes.
    mcp: mcp::McpKey,
    /// Held locked while the core lives, so only one core serves.
    _lock: std::fs::File,
}

impl CoreServer {
    /// Listens on a free port of 127.0.0.1 and writes `core.json` (mode
    /// 0600). Fails with [`CoreError::AlreadyRunning`] when another core
    /// holds `core.lock` (its port is 0 while that core is still starting)
    /// or the core named by an existing `core.json` still answers.
    pub async fn bind(
        paths: &HelmPaths,
        version: impl Into<String>,
    ) -> Result<Self, CoreError> {
        let endpoint_file = paths.core_file();
        std::fs::create_dir_all(paths.home())?;
        // The database and endpoint are the user's alone.
        std::fs::set_permissions(
            paths.home(),
            std::fs::Permissions::from_mode(0o700),
        )?;
        let lock = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(paths.home().join("core.lock"))?;
        // An flock, released by the kernel however the core ends.
        if lock.try_lock().is_err() {
            let port = Self::running_core(&endpoint_file).await.unwrap_or(0);
            tracing::info!("another core holds the lock, port {}", port);
            return Err(CoreError::AlreadyRunning(port));
        }
        if let Some(port) = Self::running_core(&endpoint_file).await {
            tracing::info!("core already serving on port {}", port);
            return Err(CoreError::AlreadyRunning(port));
        }

        let mut token = [0u8; TOKEN_BYTES];
        getrandom::fill(&mut token).map_err(CoreError::Random)?;
        let token = hex::encode(token);
        let listener =
            TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
                .await
                .inspect_err(|error| {
                    tracing::error!(
                        "binding the core's port failed: {}",
                        error
                    );
                })?;
        let port = listener.local_addr()?.port();
        let endpoint = CoreEndpoint {
            port,
            token: token.clone(),
            pid: std::process::id(),
        };
        write_private(
            &endpoint_file,
            &serde_json::to_vec(&endpoint).map_err(|error| {
                std::io::Error::new(ErrorKind::InvalidData, error)
            })?,
        )
        .inspect_err(|error| {
            tracing::error!(
                "writing {} failed: {}",
                endpoint_file.display(),
                error
            );
        })?;
        tracing::info!(
            "core listening on 127.0.0.1:{}, endpoint in {}",
            port,
            endpoint_file.display()
        );
        // Found like the daemon's; tests name it with `mcp_command`.
        let mcp = mcp::McpKey::load(
            paths,
            session::daemon::DaemonLink::helm_binary(),
        )?;
        Ok(Self {
            paths: paths.clone(),
            listener,
            endpoint_file,
            token,
            version: version.into(),
            mcp,
            _lock: lock,
        })
    }

    /// Starts agents' helm-mcp as `command mcp` instead of this
    /// executable's `mcp` subcommand.
    #[must_use]
    pub fn mcp_command(mut self, command: impl Into<PathBuf>) -> Self {
        self.mcp = self.mcp.with_command(command.into());
        self
    }

    /// The port of the core named in `endpoint_file`, if that process is
    /// alive and its port accepts connections.
    async fn running_core(endpoint_file: &Path) -> Option<u16> {
        let bytes = std::fs::read(endpoint_file).ok()?;
        let endpoint: CoreEndpoint = serde_json::from_slice(&bytes).ok()?;
        let pid =
            rustix::process::Pid::from_raw(i32::try_from(endpoint.pid).ok()?)?;
        // Signal 0 only checks that the process exists.
        rustix::process::test_kill_process(pid).ok()?;
        let connect = TcpStream::connect((Ipv4Addr::LOCALHOST, endpoint.port));
        match tokio::time::timeout(PROBE_TIMEOUT, connect).await {
            Ok(Ok(_)) => Some(endpoint.port),
            _ => None,
        }
    }

    /// The port the core listens on.
    pub fn port(&self) -> u16 {
        self.listener
            .local_addr()
            .map(|addr| addr.port())
            .unwrap_or(0)
    }

    /// Serves clients with `store` until `shutdown` resolves, then removes
    /// `core.json`. Agent sessions start on their first message.
    pub async fn run(self, store: Store, shutdown: impl Future<Output = ()>) {
        let (events, _) = broadcast::channel(EVENT_BACKLOG);
        let settings = Arc::new(
            settings::SettingsFile::load(
                self.paths.config_file(),
                store.clone(),
                events.clone(),
            )
            .await,
        );
        let mcp = Arc::new(self.mcp);
        let (turn_ends, ended_turns) = mpsc::unbounded_channel();
        let quotas = Arc::new(quotas::Quotas::new(
            self.paths.clone(),
            store.clone(),
            events.clone(),
        ));
        let sessions = Arc::new(
            session::Sessions::builder()
                .paths(self.paths.clone())
                .store(store.clone())
                .events(events.clone())
                .quotas(Arc::clone(&quotas))
                .mcp(Arc::clone(&mcp))
                .turn_ends(turn_ends)
                .settings(Arc::clone(&settings))
                .build(),
        );
        sessions.interrupt_stale().await;
        sessions.restore_resumes().await;
        let delegations = Arc::new(delegations::Delegations::new(
            store.clone(),
            events.clone(),
            Arc::clone(&sessions),
        ));
        delegations.restore().await;
        let following = Arc::clone(&delegations).follow(ended_turns);
        let teams = Arc::new(teams::Teams::new(
            store.clone(),
            events.clone(),
            Arc::clone(&delegations),
        ));
        let discussions = Arc::new(discussions::Discussions::new(
            store.clone(),
            events.clone(),
            Arc::clone(&sessions),
        ));
        let tasks = tasks::Tasks::builder()
            .paths(self.paths.clone())
            .store(store.clone())
            .events(events.clone())
            .sessions(Arc::clone(&sessions))
            .teams(Arc::clone(&teams))
            .settings(Arc::clone(&settings))
            .build();
        let conversations = Arc::new(
            conversations::Conversations::builder()
                .store(store.clone())
                .events(events.clone())
                .sessions(Arc::clone(&sessions))
                .settings(Arc::clone(&settings))
                .build(),
        );
        let archiving = Arc::clone(&conversations).start();
        let terminals =
            terminals::Terminals::new(Arc::clone(&sessions), events.clone());
        let poller = quotas.poll();
        let scheduler = Arc::new(scheduler::Scheduler::new(
            store.clone(),
            events.clone(),
            Arc::clone(&sessions),
        ));
        let schedules = Arc::clone(&scheduler).start();
        let accounts = Arc::new(accounts::Accounts::new(
            self.paths.clone(),
            store.clone(),
            events.clone(),
            Arc::clone(&sessions),
            Arc::clone(&quotas),
        ));
        let service = Arc::new(CoreService {
            store: store.clone(),
            sessions,
            accounts,
            quotas,
            tasks,
            terminals,
            scheduler,
            todos: todos::Todos::new(store.clone(), events.clone()),
            profiles: profiles::Profiles::new(store.clone(), events.clone()),
            delegations,
            teams,
            discussions,
            settings,
            conversations,
            mcp,
            events,
            version: self.version,
        });
        let token: Arc<str> = self.token.into();
        tokio::pin!(shutdown);
        loop {
            tokio::select! {
                () = &mut shutdown => break,
                accepted = self.listener.accept() => match accepted {
                    Ok((stream, peer)) => {
                        let connection = Connection {
                            service: Arc::clone(&service),
                            token: Arc::clone(&token),
                            access: Access::Full,
                            greeted: false,
                        };
                        tokio::spawn(connection.serve(stream, peer));
                    }
                    Err(error) => {
                        tracing::warn!("accepting a client failed: {}", error);
                    }
                },
            }
        }
        tracing::info!("core shutting down");
        poller.abort();
        schedules.abort();
        archiving.abort();
        following.abort();
        service.sessions.shutdown().await;
        if let Err(error) = std::fs::remove_file(&self.endpoint_file) {
            tracing::warn!(
                "removing {} failed: {}",
                self.endpoint_file.display(),
                error
            );
        }
    }
}

/// Writes `bytes` to `path` with mode 0600, through a temporary file and a
/// rename so a reader never sees half of it.
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let temporary = path.with_extension("json.tmp");
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&temporary)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    std::fs::rename(&temporary, path)
}

/// Compares two tokens in time independent of where they differ.
fn tokens_match(expected: &str, given: &str) -> bool {
    expected.len() == given.len()
        && expected
            .bytes()
            .zip(given.bytes())
            .fold(0u8, |diff, (a, b)| diff | (a ^ b))
            == 0
}

/// What every connection serves requests with.
struct CoreService {
    store: Store,
    sessions: Arc<session::Sessions>,
    accounts: Arc<accounts::Accounts>,
    quotas: Arc<quotas::Quotas>,
    tasks: tasks::Tasks,
    terminals: terminals::Terminals,
    scheduler: Arc<scheduler::Scheduler>,
    todos: todos::Todos,
    profiles: profiles::Profiles,
    delegations: Arc<delegations::Delegations>,
    teams: Arc<teams::Teams>,
    discussions: Arc<discussions::Discussions>,
    settings: Arc<settings::SettingsFile>,
    /// Archiving, by hand and by the quiet-days loop.
    conversations: Arc<conversations::Conversations>,
    /// Tells which conversation an MCP connection serves.
    mcp: Arc<mcp::McpKey>,
    /// What every connection forwards to its client.
    events: broadcast::Sender<CoreEvent>,
    version: String,
}

impl CoreService {
    /// Decodes `params` as `M`, runs `handler` and encodes its result.
    async fn handle<M: CoreMethod>(
        &self,
        params: serde_json::Value,
        handler: impl AsyncFnOnce(&Self, M) -> Result<M::Result, RpcError>,
    ) -> Result<serde_json::Value, RpcError> {
        let params: M = serde_json::from_value(params).map_err(|error| {
            RpcError::new(RpcError::INVALID_PARAMS, error.to_string())
        })?;
        let result = handler(self, params).await?;
        serde_json::to_value(result).map_err(|error| {
            RpcError::new(RpcError::INTERNAL_ERROR, error.to_string())
        })
    }

    /// `project.files`: the project's files best matching the query.
    async fn files(&self, list: ListFiles) -> Result<Vec<String>, RpcError> {
        let project =
            self.store.project(&list.project_id).await?.ok_or_else(|| {
                RpcError::new(
                    RpcError::NOT_FOUND,
                    format!("project {}", list.project_id),
                )
            })?;
        // Listing runs git or walks the disk: keep it off the async threads.
        tokio::task::spawn_blocking(move || {
            files::best_matches(
                files::ProjectFiles::new(&project.path).list(),
                &list.query,
            )
        })
        .await
        .map_err(|error| {
            tracing::error!(
                "listing the files of {} failed: {}",
                project.id,
                error
            );
            RpcError::new(RpcError::INTERNAL_ERROR, error.to_string())
        })
    }

    /// Runs one request of a connection that has completed `system.hello`.
    async fn dispatch(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, RpcError> {
        match method {
            ListProjects::NAME => {
                self.handle(params, async |service, _: ListProjects| {
                    Ok(service.store.list_projects().await?)
                })
                .await
            }
            NewProject::NAME => {
                self.handle(params, async |service, new: NewProject| {
                    Ok(service.store.create_project(new).await?)
                })
                .await
            }
            ListConversations::NAME => {
                self.handle(params, async |service, list: ListConversations| {
                    Ok(service
                        .store
                        .list_conversations(list.project_id.as_ref())
                        .await?)
                })
                .await
            }
            NewConversation::NAME => {
                self.handle(params, async |service, new: NewConversation| {
                    let new = service.profiles.started(new).await?;
                    Ok(service.store.create_conversation(new).await?)
                })
                .await
            }
            ListChatItems::NAME => {
                self.handle(params, async |service, list: ListChatItems| {
                    let store = &service.store;
                    let items = match (list.after, list.before) {
                        (Some(after), _) => {
                            store
                                .chat_items_after(
                                    &list.conversation_id,
                                    after,
                                    list.limit,
                                )
                                .await?
                        }
                        (None, before) => {
                            store
                                .chat_items_before(
                                    &list.conversation_id,
                                    before.unwrap_or(i64::MAX),
                                    list.limit,
                                )
                                .await?
                        }
                    };
                    Ok(items)
                })
                .await
            }
            // A discussion runs its speakers itself (§7.2).
            SendMessage::NAME => {
                self.handle(params, async |service, send: SendMessage| {
                    match service.discussions.send(&send).await? {
                        Some(started) => Ok(started),
                        None => service.sessions.send(send).await,
                    }
                })
                .await
            }
            CancelTurn::NAME => {
                self.handle(params, async |service, cancel: CancelTurn| {
                    if service.discussions.cancel(&cancel.conversation_id).await
                    {
                        return Ok(Ack {});
                    }
                    service.sessions.cancel(cancel).await
                })
                .await
            }
            NewDiscussion::NAME => {
                self.handle(params, async |service, new: NewDiscussion| {
                    service.discussions.create(new).await
                })
                .await
            }
            GetSettings::NAME => {
                self.handle(params, async |service, _: GetSettings| {
                    Ok(service.settings.get().await)
                })
                .await
            }
            SetSettings::NAME => {
                self.handle(params, async |service, set: SetSettings| {
                    service.settings.set(set).await
                })
                .await
            }
            GetDiscussion::NAME => {
                self.handle(params, async |service, get: GetDiscussion| {
                    service.discussions.get(&get.conversation_id).await
                })
                .await
            }
            RespondPermission::NAME => {
                self.handle(
                    params,
                    async |service, respond: RespondPermission| {
                        service.sessions.respond(respond).await
                    },
                )
                .await
            }
            GetConfig::NAME => {
                self.handle(params, async |service, get: GetConfig| {
                    service.sessions.config(get).await
                })
                .await
            }
            ListTasks::NAME => {
                self.handle(params, async |service, list: ListTasks| {
                    Ok(service
                        .store
                        .list_tasks(list.project_id.as_ref())
                        .await?)
                })
                .await
            }
            NewTask::NAME => {
                self.handle(params, async |service, new: NewTask| {
                    service.tasks.create(new).await
                })
                .await
            }
            UpdateTask::NAME => {
                self.handle(params, async |service, update: UpdateTask| {
                    service.tasks.update(update).await
                })
                .await
            }
            DeleteTask::NAME => {
                self.handle(params, async |service, delete: DeleteTask| {
                    service.tasks.delete(delete.id).await.map(|()| Ack {})
                })
                .await
            }
            StartTask::NAME => {
                self.handle(params, async |service, start: StartTask| {
                    service.tasks.start(start.id, start.mode).await
                })
                .await
            }
            MoveTask::NAME => {
                self.handle(params, async |service, to: MoveTask| {
                    service.tasks.move_to(to.id, to.status).await
                })
                .await
            }
            SubmitTask::NAME => {
                self.handle(params, async |service, submit: SubmitTask| {
                    service.tasks.submit(submit.id).await
                })
                .await
            }
            CancelTask::NAME => {
                self.handle(params, async |service, cancel: CancelTask| {
                    service.tasks.cancel(cancel.id).await
                })
                .await
            }
            ReopenTask::NAME => {
                self.handle(params, async |service, reopen: ReopenTask| {
                    service.tasks.reopen(reopen.id).await
                })
                .await
            }
            CleanWorktree::NAME => {
                self.handle(params, async |service, clean: CleanWorktree| {
                    service.tasks.clean(clean.task_id).await
                })
                .await
            }
            GetTaskChanges::NAME => {
                self.handle(params, async |service, get: GetTaskChanges| {
                    service.tasks.changes(get.id).await
                })
                .await
            }
            GetTaskDiff::NAME => {
                self.handle(params, async |service, get: GetTaskDiff| {
                    service.tasks.diff(get.id, get.path).await
                })
                .await
            }
            OpenTerminal::NAME => {
                self.handle(params, async |service, open: OpenTerminal| {
                    let cwd = service.tasks.work_dir(&open.dir).await?;
                    service.terminals.open(&cwd, open.cols, open.rows).await
                })
                .await
            }
            WriteTerminal::NAME => {
                self.handle(params, async |service, write: WriteTerminal| {
                    service
                        .terminals
                        .write(&write.terminal_id, write.data)
                        .await
                        .map(|()| Ack {})
                })
                .await
            }
            ResizeTerminal::NAME => {
                self.handle(params, async |service, resize: ResizeTerminal| {
                    service
                        .terminals
                        .resize(&resize.terminal_id, resize.cols, resize.rows)
                        .await
                        .map(|()| Ack {})
                })
                .await
            }
            CloseTerminal::NAME => {
                self.handle(params, async |service, close: CloseTerminal| {
                    service
                        .terminals
                        .close(&close.terminal_id)
                        .await
                        .map(|()| Ack {})
                })
                .await
            }
            ListDirFiles::NAME => {
                self.handle(params, async |service, list: ListDirFiles| {
                    service.tasks.list_files(&list.dir).await
                })
                .await
            }
            ReadFile::NAME => {
                self.handle(params, async |service, read: ReadFile| {
                    service.tasks.read_file(&read.dir, read.path).await
                })
                .await
            }
            WriteFile::NAME => {
                self.handle(params, async |service, write: WriteFile| {
                    service
                        .tasks
                        .write_file(&write.dir, write.path, write.text)
                        .await
                        .map(|()| Ack {})
                })
                .await
            }
            GetGitStatus::NAME => {
                self.handle(params, async |service, get: GetGitStatus| {
                    service.tasks.git_status(&get.dir).await
                })
                .await
            }
            GitCommit::NAME => {
                self.handle(params, async |service, commit: GitCommit| {
                    service.tasks.git_commit(&commit.dir, commit.message).await
                })
                .await
            }
            ListAgents::NAME => {
                self.handle(params, async |_service, _: ListAgents| {
                    Ok(helm_agents::ADAPTERS
                        .iter()
                        .map(|adapter| AgentInfo {
                            id: adapter.id().to_owned(),
                            name: adapter.name().to_owned(),
                            available: adapter.available(),
                        })
                        .collect::<Vec<_>>())
                })
                .await
            }
            ListFiles::NAME => {
                self.handle(params, async |service, list: ListFiles| {
                    service.files(list).await
                })
                .await
            }
            GetQueue::NAME => {
                self.handle(params, async |service, get: GetQueue| {
                    service.sessions.queue(get).await
                })
                .await
            }
            Unqueue::NAME => {
                self.handle(params, async |service, unqueue: Unqueue| {
                    service.sessions.unqueue(unqueue).await
                })
                .await
            }
            SendQueued::NAME => {
                self.handle(params, async |service, send: SendQueued| {
                    service.sessions.send_queued(send).await
                })
                .await
            }
            SetConfig::NAME => {
                self.handle(params, async |service, set: SetConfig| {
                    service.sessions.set_config(set).await
                })
                .await
            }
            ListAccounts::NAME => {
                self.handle(params, async |service, _: ListAccounts| {
                    service.accounts.list().await
                })
                .await
            }
            AddAccount::NAME => {
                self.handle(params, async |service, add: AddAccount| {
                    service.accounts.add(add).await
                })
                .await
            }
            LoginAccount::NAME => {
                self.handle(params, async |service, login: LoginAccount| {
                    service.accounts.login(&service.terminals, login).await
                })
                .await
            }
            RenameAccount::NAME => {
                self.handle(params, async |service, rename: RenameAccount| {
                    service.accounts.rename(rename).await
                })
                .await
            }
            DeleteAccount::NAME => {
                self.handle(params, async |service, delete: DeleteAccount| {
                    service.accounts.delete(delete).await
                })
                .await
            }
            SetConversationAccount::NAME => {
                self.handle(
                    params,
                    async |service, set: SetConversationAccount| {
                        service.accounts.set_conversation_account(set).await
                    },
                )
                .await
            }
            ForkConversation::NAME => {
                self.handle(params, async |service, fork: ForkConversation| {
                    service.sessions.fork(fork).await
                })
                .await
            }
            Handoff::NAME => {
                self.handle(params, async |service, handoff: Handoff| {
                    service.sessions.handoff(handoff).await
                })
                .await
            }
            UsageQuery::NAME => {
                self.handle(params, async |service, query: UsageQuery| {
                    if !(1..=90).contains(&query.days) {
                        tracing::warn!("usage asked for {} days", query.days);
                        return Err(RpcError::new(
                            RpcError::INVALID_PARAMS,
                            "days must be 1 to 90",
                        ));
                    }
                    let agent = query.agent_id.as_deref();
                    Ok(service.store.usage_summary(query.days, agent).await?)
                })
                .await
            }
            ListSchedules::NAME => {
                self.handle(params, async |service, _: ListSchedules| {
                    Ok(service.store.list_schedules().await?)
                })
                .await
            }
            NewSchedule::NAME => {
                self.handle(params, async |service, new: NewSchedule| {
                    service.scheduler.create(new).await
                })
                .await
            }
            UpdateSchedule::NAME => {
                self.handle(params, async |service, update: UpdateSchedule| {
                    service.scheduler.update(update).await
                })
                .await
            }
            DeleteSchedule::NAME => {
                self.handle(params, async |service, delete: DeleteSchedule| {
                    service.scheduler.delete(delete.id).await.map(|()| Ack {})
                })
                .await
            }
            RunSchedule::NAME => {
                self.handle(params, async |service, run: RunSchedule| {
                    service.scheduler.run_now(run.id).await
                })
                .await
            }
            ListScheduleRuns::NAME => {
                self.handle(params, async |service, list: ListScheduleRuns| {
                    service.scheduler.runs(list).await
                })
                .await
            }
            MarkScheduleSeen::NAME => {
                self.handle(params, async |service, seen: MarkScheduleSeen| {
                    service.scheduler.mark_seen(seen.id).await.map(|()| Ack {})
                })
                .await
            }
            ArchiveConversation::NAME => {
                self.handle(
                    params,
                    async |service, archive: ArchiveConversation| {
                        service
                            .conversations
                            .archive(archive.conversation_id)
                            .await
                    },
                )
                .await
            }
            UnarchiveConversation::NAME => {
                self.handle(
                    params,
                    async |service, back: UnarchiveConversation| {
                        service
                            .conversations
                            .unarchive(back.conversation_id)
                            .await
                    },
                )
                .await
            }
            ListArchived::NAME => {
                self.handle(params, async |service, _: ListArchived| {
                    service.conversations.list_archived().await
                })
                .await
            }
            DeleteConversation::NAME => {
                self.handle(
                    params,
                    async |service, delete: DeleteConversation| {
                        service
                            .conversations
                            .delete(delete.conversation_id)
                            .await
                    },
                )
                .await
            }
            MarkRead::NAME => {
                self.handle(params, async |service, read: MarkRead| {
                    service.sessions.mark_read(&read.conversation_id).await
                })
                .await
            }
            CancelResume::NAME => {
                self.handle(params, async |service, cancel: CancelResume| {
                    service
                        .sessions
                        .cancel_resume(&cancel.conversation_id)
                        .await;
                    Ok(Ack {})
                })
                .await
            }
            ListProfiles::NAME => {
                self.handle(params, async |service, _: ListProfiles| {
                    Ok(service.store.list_profiles().await?)
                })
                .await
            }
            SaveProfile::NAME => {
                self.handle(params, async |service, save: SaveProfile| {
                    service.profiles.save(save).await
                })
                .await
            }
            ArchiveProfile::NAME => {
                self.handle(params, async |service, archive: ArchiveProfile| {
                    service.profiles.archive(&archive.id).await
                })
                .await
            }
            ListTodos::NAME => {
                self.handle(params, async |service, list: ListTodos| {
                    service.todos.list(&list.conversation_id).await
                })
                .await
            }
            CheckTodo::NAME => {
                self.handle(params, async |service, check: CheckTodo| {
                    service
                        .todos
                        .check(&check.conversation_id, &check.check)
                        .await
                })
                .await
            }
            RemoveTodo::NAME => {
                self.handle(params, async |service, remove: RemoveTodo| {
                    service
                        .todos
                        .remove(
                            &remove.conversation_id,
                            &remove.group,
                            remove.item.as_deref(),
                        )
                        .await
                })
                .await
            }
            ListQuotas::NAME => {
                self.handle(params, async |service, _: ListQuotas| {
                    Ok(service.quotas.list())
                })
                .await
            }
            ListTeams::NAME => {
                self.handle(params, async |service, _: ListTeams| {
                    service.teams.list().await
                })
                .await
            }
            SaveTeam::NAME => {
                self.handle(params, async |service, save: SaveTeam| {
                    service.teams.save(save).await
                })
                .await
            }
            ArchiveTeam::NAME => {
                self.handle(params, async |service, archive: ArchiveTeam| {
                    service.teams.archive(&archive.id).await
                })
                .await
            }
            GetTeamRun::NAME => {
                self.handle(params, async |service, get: GetTeamRun| {
                    service.teams.run_of_task(&get.task_id).await
                })
                .await
            }
            RetryWork::NAME => {
                self.handle(params, async |service, retry: RetryWork| {
                    service.teams.retry(&retry.call_id).await
                })
                .await
            }
            ListAgentCalls::NAME => {
                self.handle(params, async |service, list: ListAgentCalls| {
                    service.delegations.list(&list.parent_id).await
                })
                .await
            }
            CancelAgentCall::NAME => {
                self.handle(params, async |service, cancel: CancelAgentCall| {
                    service.delegations.cancel(&cancel.id, None).await
                })
                .await
            }
            RefreshQuotas::NAME => {
                self.handle(params, async |service, _: RefreshQuotas| {
                    Ok(service.quotas.refresh_all().await)
                })
                .await
            }
            other => Err(RpcError::new(
                RpcError::METHOD_NOT_FOUND,
                format!("unknown method {other}"),
            )),
        }
    }

    /// The tool sets `conversation`'s agent has, but for delegation
    /// (`docs/specs/M5-agents.md` §2.3): a delegated child keeps no to-dos
    /// of its own, and an agent kept from changing files runs no
    /// commands. Who may delegate takes a store read: `mcp.tools` adds it,
    /// and the agent tools check it themselves.
    fn toolsets(conversation: &Conversation) -> McpToolsets {
        McpToolsets {
            todos: conversation.parent_id.is_none(),
            commands: !delegations::read_only(conversation),
            delegation: false,
            team: false,
            team_lead: false,
        }
    }

    /// Where `conversation`'s agent runs a command: its own folder, or
    /// the folder `inside` names within it.
    async fn command_dir(
        &self,
        conversation: &Conversation,
        inside: Option<&str>,
    ) -> Result<PathBuf, RpcError> {
        let root = self
            .sessions
            .working_directory(conversation)
            .await
            .map_err(RpcError::refused)?;
        let Some(inside) = inside.filter(|inside| !inside.is_empty()) else {
            return Ok(root);
        };
        let dir = files::ProjectFiles::new(&root)
            .inside(inside, true)
            .map_err(RpcError::refused)?;
        if !dir.is_dir() {
            return Err(RpcError::refused(format!("not a folder: {inside}")));
        }
        Ok(dir)
    }

    /// Conversation `id`, refused when its agent was not given the tool
    /// `has` asks for.
    async fn require(
        &self,
        id: &ConversationId,
        has: impl FnOnce(&McpToolsets) -> bool,
    ) -> Result<Conversation, RpcError> {
        let conversation = self.store.existing_conversation(id).await?;
        if has(&Self::toolsets(&conversation)) {
            return Ok(conversation);
        }
        tracing::warn!("{} called a tool it was not given", id);
        Err(RpcError::refused(
            "this conversation does not have that tool",
        ))
    }

    /// Serves `method` for the helm-mcp process of conversation `id`; it
    /// reaches only `mcp.*`, always for its own conversation.
    async fn dispatch_mcp(
        &self,
        id: &ConversationId,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, RpcError> {
        match method {
            McpTools::NAME => {
                self.handle(params, async |service, _: McpTools| {
                    let conversation =
                        service.store.existing_conversation(id).await?;
                    let (team, team_lead) =
                        service.teams.toolsets(&conversation).await?;
                    Ok(McpToolsets {
                        delegation: delegations::Delegations::may_delegate(
                            &service.store,
                            &conversation,
                        )
                        .await?,
                        team,
                        team_lead,
                        ..Self::toolsets(&conversation)
                    })
                })
                .await
            }
            McpListTodos::NAME => {
                self.handle(params, async |service, _: McpListTodos| {
                    service.require(id, |sets| sets.todos).await?;
                    service.todos.list(id).await
                })
                .await
            }
            AddTodos::NAME => {
                self.handle(params, async |service, add: AddTodos| {
                    service.require(id, |sets| sets.todos).await?;
                    service.todos.add(id, add).await
                })
                .await
            }
            McpCheckTodo::NAME => {
                self.handle(params, async |service, check: McpCheckTodo| {
                    service.require(id, |sets| sets.todos).await?;
                    service.todos.check(id, &check.check).await
                })
                .await
            }
            RunCommand::NAME => {
                self.handle(params, async |service, run: RunCommand| {
                    let conversation =
                        service.require(id, |sets| sets.commands).await?;
                    let cwd = service
                        .command_dir(&conversation, run.cwd.as_deref())
                        .await?;
                    service.terminals.run_command(id, &cwd, &run.command).await
                })
                .await
            }
            ReadCommand::NAME => {
                self.handle(params, async |service, read: ReadCommand| {
                    service.terminals.read_command(id, &read.id, read.tail)
                })
                .await
            }
            McpListAgents::NAME => {
                // `targets` and `dispatch` refuse who may not delegate.
                self.handle(params, async |service, _: McpListAgents| {
                    service.delegations.targets(id).await
                })
                .await
            }
            AgentDispatch::NAME => {
                self.handle(params, async |service, dispatch: AgentDispatch| {
                    service.delegations.dispatch(id, dispatch).await
                })
                .await
            }
            // The team methods refuse who is not in a running team.
            McpTeamRoster::NAME => {
                self.handle(params, async |service, _: McpTeamRoster| {
                    service.teams.roster(id).await
                })
                .await
            }
            TeamDispatch::NAME => {
                self.handle(params, async |service, dispatch: TeamDispatch| {
                    service.teams.dispatch(id, dispatch).await
                })
                .await
            }
            TeamFinish::NAME => {
                self.handle(params, async |service, finish: TeamFinish| {
                    service.teams.finish(id, finish).await
                })
                .await
            }
            McpAgentStatus::NAME => {
                // Only its own calls: a child has none.
                self.handle(params, async |service, _: McpAgentStatus| {
                    service.delegations.status(id).await
                })
                .await
            }
            McpCancelCall::NAME => {
                // `cancel` finds only calls `id` made.
                self.handle(params, async |service, cancel: McpCancelCall| {
                    let call_id =
                        helm_protocol::delegation::CallId(cancel.call_id);
                    service.delegations.cancel(&call_id, Some(id)).await
                })
                .await
            }
            StopCommand::NAME => {
                self.handle(params, async |service, stop: StopCommand| {
                    service.require(id, |sets| sets.commands).await?;
                    service.terminals.stop_command(id, &stop.id).await?;
                    Ok(Ack {})
                })
                .await
            }
            other => Err(RpcError::new(
                RpcError::METHOD_NOT_FOUND,
                format!("an MCP connection cannot call {other}"),
            )),
        }
    }
}

/// What a connection may reach, told by the token it presented.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Access {
    /// The core's token: every client method.
    Full,
    /// A conversation's MCP token: that conversation's `mcp.*` methods.
    Mcp(ConversationId),
}

/// One connected client.
struct Connection {
    service: Arc<CoreService>,
    token: Arc<str>,
    /// Set from the token when the WebSocket is accepted.
    access: Access,
    /// Whether `system.hello` succeeded; nothing else is served before.
    greeted: bool,
}

impl Connection {
    /// Accepts the WebSocket when the client presents the token, then
    /// answers its requests until it leaves.
    async fn serve(mut self, stream: TcpStream, peer: SocketAddr) {
        let token = Arc::clone(&self.token);
        let service = Arc::clone(&self.service);
        let access = &mut self.access;
        let authorize = move |request: &Request, response: Response| {
            let presented = request
                .headers()
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.strip_prefix("Bearer "));
            let granted = presented.and_then(|given| {
                if tokens_match(&token, given) {
                    Some(Access::Full)
                } else {
                    service.mcp.conversation(given).map(Access::Mcp)
                }
            });
            match granted {
                Some(granted) => {
                    *access = granted;
                    Ok(response)
                }
                None => {
                    let mut refusal = ErrorResponse::new(Some(
                        "missing or wrong token".to_owned(),
                    ));
                    *refusal.status_mut() = StatusCode::UNAUTHORIZED;
                    Err(refusal)
                }
            }
        };
        let mut socket = match tokio_tungstenite::accept_hdr_async(
            stream, authorize,
        )
        .await
        {
            Ok(socket) => socket,
            Err(error) => {
                tracing::warn!("refused client {}: {}", peer, error);
                return;
            }
        };
        tracing::info!("client {} connected as {:?}", peer, self.access);
        // Only full clients follow what happens.
        let follows = self.access == Access::Full;

        // Requests run concurrently (a `chat.send` may wait for an agent to
        // start); their responses and the core's notifications all leave
        // through this loop.
        let (responses, mut responded) =
            mpsc::unbounded_channel::<RpcResponse>();
        let mut events = self.service.events.subscribe();
        loop {
            let outgoing = tokio::select! {
                message = socket.next() => {
                    let text = match message {
                        Some(Ok(Message::Text(text))) => text,
                        Some(Ok(Message::Close(_))) | None => break,
                        Some(Ok(_)) => continue,
                        Some(Err(error)) => {
                            tracing::warn!("reading from client {} failed: {}", peer, error);
                            break;
                        }
                    };
                    match self.answer(text.as_str(), &responses) {
                        Some(response) => serde_json::to_string(&response),
                        None => continue,
                    }
                }
                Some(response) = responded.recv() => serde_json::to_string(&response),
                event = events.recv(), if self.greeted && follows => match event {
                    Ok(event) => serde_json::to_string(&RpcNotification::from(event)),
                    Err(broadcast::error::RecvError::Lagged(missed)) => {
                        tracing::warn!(
                            "client {} fell {} notifications behind; disconnecting",
                            peer,
                            missed
                        );
                        break;
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                },
            };
            let encoded = outgoing.unwrap_or_default();
            if let Err(error) = socket.send(Message::text(encoded)).await {
                tracing::warn!("writing to client {} failed: {}", peer, error);
                break;
            }
        }
        tracing::info!("client {} disconnected", peer);
    }

    /// Answers one request message: at once for the handshake and for
    /// errors, else from a task that sends the response to `responses`.
    fn answer(
        &mut self,
        text: &str,
        responses: &mpsc::UnboundedSender<RpcResponse>,
    ) -> Option<RpcResponse> {
        let request: RpcRequest = match serde_json::from_str(text) {
            Ok(request) => request,
            Err(error) => {
                tracing::warn!("invalid request: {}", error);
                let code = if serde_json::from_str::<serde_json::Value>(text)
                    .is_ok()
                {
                    RpcError::INVALID_REQUEST
                } else {
                    RpcError::PARSE_ERROR
                };
                return Some(RpcResponse::new(
                    None,
                    RpcOutcome::Error(RpcError::new(code, error.to_string())),
                ));
            }
        };
        let result = if request.method == SystemHello::NAME {
            self.hello(request.params)
        } else if !self.greeted {
            Err(RpcError::new(
                RpcError::HANDSHAKE_REQUIRED,
                "call system.hello first",
            ))
        } else {
            let service = Arc::clone(&self.service);
            let responses = responses.clone();
            let access = self.access.clone();
            tokio::spawn(async move {
                let result = match access {
                    Access::Full => {
                        service.dispatch(&request.method, request.params).await
                    }
                    Access::Mcp(id) => {
                        service
                            .dispatch_mcp(&id, &request.method, request.params)
                            .await
                    }
                };
                // The connection closed: nobody wants the answer.
                let _ = responses.send(Self::respond(
                    request.id,
                    &request.method,
                    result,
                ));
            });
            return None;
        };
        Some(Self::respond(request.id, &request.method, result))
    }

    /// The response carrying `result`; failures are logged.
    fn respond(
        id: u64,
        method: &str,
        result: Result<serde_json::Value, RpcError>,
    ) -> RpcResponse {
        let outcome = match result {
            Ok(value) => RpcOutcome::Result(value),
            Err(error) => {
                tracing::warn!("request {} failed: {}", method, error);
                RpcOutcome::Error(error)
            }
        };
        RpcResponse::new(Some(id), outcome)
    }

    /// Runs `system.hello`: checks the protocol version and opens the
    /// connection to every other method.
    fn hello(
        &mut self,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, RpcError> {
        let hello: SystemHello =
            serde_json::from_value(params).map_err(|error| {
                RpcError::new(RpcError::INVALID_PARAMS, error.to_string())
            })?;
        if hello.protocol_version != CORE_PROTOCOL_VERSION {
            return Err(RpcError::new(
                RpcError::PROTOCOL_MISMATCH,
                format!(
                    "client speaks {}, core speaks {}",
                    hello.protocol_version, CORE_PROTOCOL_VERSION
                ),
            ));
        }
        // An MCP token says MCP client, and only it.
        if (hello.client == ClientKind::Mcp)
            != matches!(self.access, Access::Mcp(_))
        {
            return Err(RpcError::refused(format!(
                "a {:?} client cannot use this token",
                hello.client
            )));
        }
        self.greeted = true;
        tracing::info!("{:?} client completed the handshake", hello.client);
        serde_json::to_value(SystemHelloResult {
            version: self.service.version.clone(),
            protocol_version: CORE_PROTOCOL_VERSION,
        })
        .map_err(|error| {
            RpcError::new(RpcError::INTERNAL_ERROR, error.to_string())
        })
    }
}
