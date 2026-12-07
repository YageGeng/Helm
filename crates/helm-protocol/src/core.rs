//! The client ↔ core protocol: JSON-RPC 2.0 over a WebSocket, one message
//! per text frame, opened with `system.hello`.
//!
//! Each params type implements [`CoreMethod`], which names the method and
//! its result type, so a client gets typed results without one function
//! per method.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use typed_builder::TypedBuilder;

use crate::delegation::{AgentCall, CallId, CallTarget};
use crate::discussion::{Discussion, GetDiscussion, NewDiscussion};
use crate::model::{
    Account, AccountId, AccountQuota, ChatItem, ConfigOption, ContextUsage,
    Conversation, ConversationId, NewConversation, NewProject, NewTask,
    Project, ProjectId, Task, TaskId, TaskStatus, UsageSummary,
};
use crate::profile::{AgentProfile, ProfileId};
use crate::schedule::{
    Schedule, ScheduleId, ScheduleRun, ScheduleSpec, ScheduleTarget,
};
use crate::settings::{GetSettings, SetSettings, SettingsState};
use crate::team::{Team, TeamId, TeamMember, TeamRoster, TeamRun};
use crate::todo::{ConversationTodos, NewTodoItem, TodoGroup};

/// Version of the client ↔ core protocol; `system.hello` refuses others.
pub const CORE_PROTOCOL_VERSION: u32 = 1;

/// Contents of `~/.helm/core.json` (mode 0600): how to reach the core.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoreEndpoint {
    /// Port the core listens on, on 127.0.0.1.
    pub port: u16,
    /// Bearer token every connection must present.
    pub token: String,
    /// Process id of the core, to tell a stale file from a live one.
    pub pid: u32,
}

/// Which kind of client is connecting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientKind {
    /// The desktop app.
    Desktop,
    /// The Android app, through the phone link.
    Mobile,
    /// A helm-mcp process serving one conversation's agent; it connects
    /// with that conversation's MCP token and may call only `mcp.*`.
    Mcp,
}

/// Params of `system.hello`, the first request of every connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemHello {
    /// Protocol version the client speaks.
    pub protocol_version: u32,
    /// Which client this is.
    pub client: ClientKind,
}

/// Result of `system.hello`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemHelloResult {
    /// Helm's version, for display.
    pub version: String,
    /// Protocol version the core speaks.
    pub protocol_version: u32,
}

/// A request params type, its method name and the result it answers with.
pub trait CoreMethod: Serialize + DeserializeOwned {
    /// The method name, `namespace.method`.
    const NAME: &'static str;
    /// What a successful reply carries.
    type Result: Serialize + DeserializeOwned;
}

/// Params of `project.list`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListProjects {}

/// Params of `conversation.list`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListConversations {
    /// Project whose conversations to list; `None` lists those of no
    /// project.
    pub project_id: Option<ProjectId>,
}

/// Params of `chat.items`: a page of a conversation's log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListChatItems {
    /// Whose log.
    pub conversation_id: ConversationId,
    /// Items after this seq, oldest first: what a client holding up to it
    /// is missing.
    pub after: Option<i64>,
    /// Items before this seq (when `after` is unset); both unset gives the
    /// latest page.
    pub before: Option<i64>,
    /// Most items to return.
    #[serde(default = "default_page")]
    pub limit: u32,
}

/// `conversation.config`: the settings the conversation's agent offers,
/// starting its session if none runs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GetConfig {
    pub conversation_id: ConversationId,
}

/// `conversation.set_config`: chooses `value` for the setting `config_id`,
/// kept for the conversation and applied to its session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SetConfig {
    pub conversation_id: ConversationId,
    pub config_id: String,
    pub value: String,
}

/// The settings of a conversation's agent, as `conversation.config`
/// notifies them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConversationConfig {
    pub conversation_id: ConversationId,
    pub options: Vec<ConfigOption>,
}

/// Default page size of `chat.items`.
fn default_page() -> u32 {
    200
}

/// What `chat.send` does while a turn runs (§2.9, 2.4b).
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum Delivery {
    /// Start a turn now; refused while one runs.
    #[default]
    Now,
    /// Queue it until the running turn ends.
    AfterTurn,
    /// Stop the running turn, then send it.
    Interrupt,
    /// Add it to the running turn, which goes on with it in mind
    /// (`_session/steering`); an agent that cannot is interrupted instead.
    Steer,
}

/// Params of `chat.send`: starts a turn with the user's text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TypedBuilder)]
pub struct SendMessage {
    /// Which conversation.
    pub conversation_id: ConversationId,
    /// What the user wrote.
    #[builder(setter(into))]
    pub text: String,
    /// What to do while a turn runs.
    #[builder(default)]
    #[serde(default)]
    pub delivery: Delivery,
    /// Images sent with the text.
    #[builder(default)]
    #[serde(default)]
    pub images: Vec<ImageInput>,
}

/// An image sent with a message (§2.9, 2.4d).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageInput {
    /// `image/png`, `image/jpeg`, `image/gif` or `image/webp`.
    pub mime_type: String,
    /// The file's bytes, base64.
    pub data: String,
}

impl ImageInput {
    /// The image types messages may carry.
    pub const TYPES: [&str; 4] =
        ["image/png", "image/jpeg", "image/gif", "image/webp"];
    /// Most images one message carries.
    pub const MAX_COUNT: usize = 10;
    /// Largest image, in bytes before encoding.
    pub const MAX_BYTES: usize = 10 * 1024 * 1024;
}

/// Result of `chat.send`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnStarted {
    /// The new turn; its items carry it. Empty when the message was
    /// queued instead.
    pub turn_id: String,
    /// The queued message, when the message waits for the running turn.
    pub queued_id: Option<String>,
}

/// A message waiting for the running turn to end.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedMessage {
    pub id: String,
    pub text: String,
}

/// A conversation's queued messages, as `chat.queue` returns and notifies
/// them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueState {
    pub conversation_id: ConversationId,
    /// The last turn did not end normally: nothing is sent on its own
    /// until the user sends one.
    pub held: bool,
    pub items: Vec<QueuedMessage>,
}

/// Params of `project.files`: the project's files matching `query`, for
/// `@` references; paths are relative, best match first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListFiles {
    pub project_id: ProjectId,
    #[serde(default)]
    pub query: String,
}

/// Params of `task.list`: a project's tasks, or every task for `None`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListTasks {
    pub project_id: Option<ProjectId>,
}

/// Params of `task.update`: the fields given change, the rest stay.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TypedBuilder)]
pub struct UpdateTask {
    pub id: TaskId,
    #[builder(default, setter(strip_option, into))]
    pub title: Option<String>,
    #[builder(default, setter(strip_option, into))]
    pub body: Option<String>,
    #[builder(default, setter(strip_option, into))]
    pub agent_id: Option<String>,
    #[builder(default, setter(strip_option))]
    pub depends_on: Option<Vec<TaskId>>,
}

/// How a task's first prompt asks the agent to proceed.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum StartMode {
    /// Plan first, change code once the user agrees.
    #[default]
    Plan,
    /// Implement right away.
    Direct,
}

/// Params of `task.start`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartTask {
    pub id: TaskId,
    #[serde(default)]
    pub mode: StartMode,
}

/// Params of `task.move`: the only manual move is to `done`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MoveTask {
    pub id: TaskId,
    pub status: TaskStatus,
}

/// Which task an id-only task method acts on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskRef {
    pub id: TaskId,
}

/// Params of `task.submit`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubmitTask {
    pub id: TaskId,
}

/// Params of `task.cancel`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CancelTask {
    pub id: TaskId,
}

/// Params of `task.reopen`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReopenTask {
    pub id: TaskId,
}

/// Params of `task.delete`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteTask {
    pub id: TaskId,
}

/// Params of `worktree.clean`: removes a finished task's worktree when
/// nothing in it can be lost.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanWorktree {
    pub task_id: TaskId,
}

/// Params of `task.changes`: what the task's branch changed since it
/// started, uncommitted work included while its worktree exists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetTaskChanges {
    pub id: TaskId,
}

/// How a file changed (`docs/specs/M3-tasks.md` §4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    Added,
    Modified,
    Deleted,
    Renamed,
    /// New and not yet added to git.
    Untracked,
}

impl ChangeKind {
    /// Its one-letter mark, as `git status` shows it.
    pub fn mark(self) -> &'static str {
        match self {
            Self::Added => "A",
            Self::Modified => "M",
            Self::Deleted => "D",
            Self::Renamed => "R",
            Self::Untracked => "U",
        }
    }
}

/// One file a task changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TypedBuilder)]
pub struct ChangedFile {
    #[builder(setter(into))]
    pub path: String,
    /// Where a renamed file was.
    #[builder(default, setter(strip_option, into))]
    pub old_path: Option<String>,
    pub kind: ChangeKind,
    /// Lines added; `None` for binary or untracked files.
    #[builder(default)]
    pub additions: Option<u32>,
    /// Lines removed; `None` for binary or untracked files.
    #[builder(default)]
    pub deletions: Option<u32>,
}

/// Result of `task.changes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskChanges {
    pub id: TaskId,
    /// The commit the changes are counted from.
    pub base: String,
    /// Sorted by path.
    pub files: Vec<ChangedFile>,
}

/// Params of `task.diff`: one changed file's unified diff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetTaskDiff {
    pub id: TaskId,
    pub path: String,
}

/// Result of `task.diff`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileDiff {
    pub path: String,
    /// `git diff` output.
    pub patch: String,
    /// The patch was cut at `FileDiff::MAX_BYTES`.
    pub truncated: bool,
}

impl FileDiff {
    /// Longest patch sent, as Antumi cuts it.
    pub const MAX_BYTES: usize = 256 * 1024;
}

/// The folder a workbench panel acts in (`docs/specs/M3-tasks.md` §5): a
/// task's worktree while it exists, else its project's folder; or a
/// project's folder. The core resolves it, so clients never send paths.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkDir {
    pub task_id: Option<TaskId>,
    pub project_id: Option<ProjectId>,
}

/// Params of `terminal.open`: a shell in a pseudo-terminal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenTerminal {
    pub dir: WorkDir,
    pub cols: u16,
    pub rows: u16,
}

/// Result of `terminal.open`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalOpened {
    pub terminal_id: String,
    /// The folder the shell started in.
    pub cwd: String,
}

/// Params of `terminal.write`: keys or pasted text for the shell.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriteTerminal {
    pub terminal_id: String,
    pub data: String,
}

/// Params of `terminal.resize`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResizeTerminal {
    pub terminal_id: String,
    pub cols: u16,
    pub rows: u16,
}

/// Params of `terminal.close`: ends the shell.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloseTerminal {
    pub terminal_id: String,
}

/// Notification `terminal.output`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalOutput {
    pub terminal_id: String,
    pub data: String,
}

/// Notification `terminal.exit`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalExit {
    pub terminal_id: String,
    /// Exit code, when the shell exited on its own.
    pub code: Option<i32>,
}

/// Params of `fs.list`: the folder's files, relative paths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListDirFiles {
    pub dir: WorkDir,
}

/// Params of `fs.read`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadFile {
    pub dir: WorkDir,
    /// Relative to the folder.
    pub path: String,
}

/// Result of `fs.read`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileText {
    pub path: String,
    pub text: String,
}

impl FileText {
    /// Largest file read.
    pub const MAX_BYTES: u64 = 1024 * 1024;
}

/// Params of `fs.write`: replaces a file's text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriteFile {
    pub dir: WorkDir,
    pub path: String,
    pub text: String,
}

/// Params of `git.status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetGitStatus {
    pub dir: WorkDir,
}

/// Result of `git.status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TypedBuilder)]
pub struct GitStatus {
    /// `None` on a detached `HEAD`.
    #[builder(default)]
    pub branch: Option<String>,
    /// Commits not on the upstream yet; 0 without an upstream.
    #[builder(default)]
    pub ahead: u32,
    /// Upstream commits not here yet.
    #[builder(default)]
    pub behind: u32,
    /// Uncommitted changes, against `HEAD`; sorted by path.
    pub files: Vec<ChangedFile>,
}

/// Params of `git.commit`: stages everything, then commits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitCommit {
    pub dir: WorkDir,
    pub message: String,
}

/// Result of `git.commit`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitCommitted {
    pub commit: String,
}

/// Params of `agent.list`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListAgents {}

/// An agent Helm can run, as `agent.list` returns it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentInfo {
    /// What `NewConversation::agent_id` names.
    pub id: String,
    pub name: String,
    /// Its program is installed.
    pub available: bool,
}

/// Params of `chat.queue`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetQueue {
    pub conversation_id: ConversationId,
}

/// Params of `chat.unqueue`: drops a queued message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unqueue {
    pub conversation_id: ConversationId,
    pub queued_id: String,
}

/// Params of `chat.send_queued`: sends a queued message now, between
/// turns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendQueued {
    pub conversation_id: ConversationId,
    pub queued_id: String,
}

/// Params of `chat.cancel`: stops the running turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CancelTurn {
    /// Which conversation.
    pub conversation_id: ConversationId,
}

/// Params of `permission.respond`: answers a permission request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RespondPermission {
    /// Which conversation.
    pub conversation_id: ConversationId,
    /// The request, as its `permission` item names it.
    pub request_id: String,
    /// The chosen option; `None` cancels the request.
    pub option_id: Option<String>,
}

/// Params of `account.list`: every account, by agent then age.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListAccounts {}

/// Params of `account.add`: creates an account and its empty
/// configuration directory; `account.login` then signs it in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddAccount {
    pub agent_id: String,
    pub label: String,
}

/// Params of `account.login`: opens a terminal running the agent's login
/// command as this account (`docs/specs/M5-accounts.md` §3.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginAccount {
    pub account_id: AccountId,
}

/// Params of `account.rename`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenameAccount {
    pub account_id: AccountId,
    pub label: String,
}

/// Params of `account.delete`: stops the sessions running on it, then
/// removes it and its directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteAccount {
    pub account_id: AccountId,
}

/// Params of `conversation.handoff`: hands a chat over to another agent
/// in a new conversation of the same project, through a file of what was
/// said (`docs/specs/M5-accounts.md` §3.6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Handoff {
    /// The chat handed over.
    pub conversation_id: ConversationId,
    /// The agent that goes on.
    pub agent_id: String,
    /// What the user adds for it.
    pub note: Option<String>,
}

/// Params of `conversation.fork`: a new conversation whose history is
/// this one's before user message `seq`, to send that message again,
/// changed (`docs/specs/M5-accounts.md` §5.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForkConversation {
    /// The conversation forked.
    pub conversation_id: ConversationId,
    /// The user message it forks before.
    pub seq: i64,
}

/// Params of `conversation.mark_read`: a client showed the
/// conversation, so its last turn is no news any more.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarkRead {
    /// Which conversation.
    pub conversation_id: ConversationId,
}

/// Params of `conversation.archive`: out of the sidebar, its session
/// stopped; everything in it is kept.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveConversation {
    pub conversation_id: ConversationId,
}

/// Params of `conversation.unarchive`: back in the sidebar.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnarchiveConversation {
    pub conversation_id: ConversationId,
}

/// Params of `conversation.list_archived`: newest archived first.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListArchived {}

/// Params of `conversation.delete`: only an archived conversation, with
/// everything said in it; its worktree and branch stay on disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteConversation {
    pub conversation_id: ConversationId,
}

/// Params of `conversation.cancel_resume`: the core does not go on by
/// itself after the conversation's last usage limit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CancelResume {
    /// Which conversation.
    pub conversation_id: ConversationId,
}

/// Params of `conversation.set_account`: the account its agent runs as
/// from the next start, chosen by the user; `None` is 自动: the user's own
/// login, moved to another account when its quota runs out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetConversationAccount {
    pub conversation_id: ConversationId,
    pub account_id: Option<AccountId>,
}

/// How a login terminal ended, as the identity in the account's
/// directory shows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LoginOutcome {
    /// Signed in as `email`.
    SignedIn { email: String },
    /// No identity, but the account had one before: kept as it was.
    Unchanged,
    /// No identity on a new account: it was removed.
    NotSignedIn,
    /// Another account of the agent is already `email`: this one was
    /// removed.
    Duplicate { email: String },
}

/// Notification `account.login_ended`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginEnded {
    pub account_id: AccountId,
    pub outcome: LoginOutcome,
}

/// Params of `usage.summary`: token use of the last `days` local days
/// (1 to 90), of one agent or all.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageQuery {
    pub days: u32,
    pub agent_id: Option<String>,
}

/// Params of `account.quotas`: the last quota reading of every
/// Helm-managed account that has one (`docs/specs/M5-accounts.md` §3.4).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListQuotas {}

/// Params of `account.quota_refresh`: reads every account's quota now;
/// the result is what `account.quotas` then returns.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefreshQuotas {}

/// Params of `schedule.list`: every schedule with its latest run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListSchedules {}

/// Params of `schedule.create`. An empty title takes the text's first
/// line.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewSchedule {
    pub title: String,
    pub spec: ScheduleSpec,
    pub target: ScheduleTarget,
}

/// Params of `schedule.update`: the fields given change. A new spec or
/// re-enabling plans the next run from now; pausing drops it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TypedBuilder)]
pub struct UpdateSchedule {
    pub id: ScheduleId,
    #[builder(default, setter(strip_option))]
    pub title: Option<String>,
    #[builder(default, setter(strip_option))]
    pub spec: Option<ScheduleSpec>,
    #[builder(default, setter(strip_option))]
    pub target: Option<ScheduleTarget>,
    #[builder(default, setter(strip_option))]
    pub enabled: Option<bool>,
}

/// Params of `schedule.delete`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteSchedule {
    pub id: ScheduleId,
}

/// Params of `schedule.run_now`: runs it once now, its plan unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunSchedule {
    pub id: ScheduleId,
}

/// Params of `schedule.runs`: its runs, newest first, started before
/// `before` (Unix milliseconds) when given.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListScheduleRuns {
    pub id: ScheduleId,
    pub before: Option<i64>,
    pub limit: u32,
}

/// Params of `schedule.mark_seen`: every run of the schedule is seen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarkScheduleSeen {
    pub id: ScheduleId,
}

/// Params of `todo.list`: a conversation's to-dos.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListTodos {
    pub conversation_id: ConversationId,
}

/// Which item to tick, or untick, in a group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct TodoCheck {
    /// The group's id.
    pub group: String,
    /// The item's id; leave it out to apply to every item of the group.
    #[serde(default)]
    pub item: Option<String>,
    /// `true` (the default) ticks it off, `false` opens it again.
    #[serde(default = "TodoCheck::ticked")]
    pub done: bool,
}

impl TodoCheck {
    /// The default of `done`.
    fn ticked() -> bool {
        true
    }
}

/// Params of `todo.check`: the user ticks an item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckTodo {
    pub conversation_id: ConversationId,
    #[serde(flatten)]
    pub check: TodoCheck,
}

/// Params of `todo.remove`: the user drops an item, or a whole group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoveTodo {
    pub conversation_id: ConversationId,
    pub group: String,
    /// `None` drops the group.
    pub item: Option<String>,
}

/// Params of `mcp.tools`: which tool sets the calling conversation has.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpTools {}

/// Result of `mcp.tools` (`docs/specs/M5-agents.md` §2.3).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpToolsets {
    /// `todo_list`, `todo_add`, `todo_check`.
    pub todos: bool,
    /// `terminal_run` and `terminal_stop`; `terminal_read` is always
    /// there. Not in a read-only conversation.
    pub commands: bool,
    /// `agent_list`, `agent_dispatch`, `agent_status`, `agent_cancel`.
    #[serde(default)]
    pub delegation: bool,
    /// `team_roster`: the leader and the members of a team run.
    #[serde(default)]
    pub team: bool,
    /// `team_dispatch` and `team_finish`: only the leader.
    #[serde(default)]
    pub team_lead: bool,
}

/// Params of `mcp.todo_list`: the calling conversation's to-dos.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct McpListTodos {}

/// Params of `mcp.todo_add`: items for a group of the calling
/// conversation, found by id or by title, else new.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct AddTodos {
    /// The group's title, 1-120 characters; items join an open group of
    /// the same title.
    pub title: String,
    /// 1-30 items; ones the group already has are skipped.
    pub items: Vec<NewTodoItem>,
    /// Add to this group (by id) instead of matching the title.
    #[serde(default)]
    pub group: Option<String>,
}

/// Params of `mcp.todo_check`: the agent ticks an item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct McpCheckTodo {
    #[serde(flatten)]
    pub check: TodoCheck,
}

/// Params of `mcp.terminal_run`: a command in a new terminal of the
/// calling conversation's folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct RunCommand {
    /// The shell command, 1-4000 characters.
    pub command: String,
    /// A folder inside the conversation's folder to run it in, relative;
    /// its root when left out.
    #[serde(default)]
    pub cwd: Option<String>,
}

/// Params of `mcp.terminal_read`: what a command printed so far.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ReadCommand {
    /// The terminal id `terminal_run` returned.
    pub id: String,
    /// How many characters of the end of the output, 200-50000; 8000
    /// when left out.
    #[serde(default)]
    pub tail: Option<usize>,
}

/// Params of `mcp.terminal_stop`: ends a command and closes its terminal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct StopCommand {
    /// The terminal id `terminal_run` returned.
    pub id: String,
}

/// A command an agent ran and what it printed, without terminal escapes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandOutput {
    pub terminal_id: String,
    pub command: String,
    /// The folder it runs in.
    pub cwd: String,
    pub running: bool,
    /// Its exit code once it exited on its own.
    pub exit_code: Option<i32>,
    /// The end of what it printed.
    pub output: String,
    /// Whether earlier output was left out.
    pub truncated: bool,
}

/// Params of `profile.list`: every profile, archived ones included.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListProfiles {}

/// Params of `profile.save`: a new profile without `id`, else the
/// profile's new fields.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TypedBuilder)]
pub struct SaveProfile {
    #[builder(default, setter(strip_option))]
    #[serde(default)]
    pub id: Option<ProfileId>,
    #[builder(setter(into))]
    pub name: String,
    #[builder(default, setter(into))]
    #[serde(default)]
    pub description: String,
    #[builder(default, setter(into))]
    #[serde(default)]
    pub instructions: String,
    #[builder(setter(into))]
    pub agent_id: String,
    #[builder(default = serde_json::json!({}))]
    #[serde(default)]
    pub options: serde_json::Value,
    #[builder(default)]
    #[serde(default)]
    pub read_only: bool,
    /// `None` lets it delegate to every profile.
    #[builder(default)]
    #[serde(default)]
    pub callable: Option<Vec<ProfileId>>,
    #[builder(default)]
    #[serde(default)]
    pub pinned: bool,
}

/// Params of `profile.archive`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveProfile {
    pub id: ProfileId,
}

/// Params of `agent_call.list`: the delegations a conversation made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListAgentCalls {
    pub parent_id: ConversationId,
}

/// Params of `agent_call.cancel`: the user stops a delegation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CancelAgentCall {
    pub id: CallId,
}

/// Params of `mcp.agent_list`: whom the calling conversation may
/// delegate to.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct McpListAgents {}

/// Params of `mcp.agent_dispatch`: hands a subtask to a profile or an
/// agent (`docs/specs/M5-agents.md` §5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct AgentDispatch {
    /// The profile to delegate to, as agent_list gives it.
    #[serde(default)]
    pub profile_id: Option<String>,
    /// Or an agent called as it is (`codex-acp`), without a role.
    #[serde(default)]
    pub agent_id: Option<String>,
    /// What to do, 1-20000 characters: the child sees nothing else.
    pub instruction: String,
    /// Your key for this subtask, 1-200 characters: sending the same key
    /// again returns the first delegation instead of a second one.
    #[serde(rename = "ref")]
    pub call_ref: String,
    /// Keep the child from changing files; profiles default to their own
    /// mode, plain agents to read-only.
    #[serde(default)]
    pub read_only: Option<bool>,
}

/// Params of `team.list`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListTeams {}

/// Params of `team.save`: a new team without `id`, else the team to
/// replace.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TypedBuilder)]
pub struct SaveTeam {
    #[builder(default, setter(strip_option))]
    #[serde(default)]
    pub id: Option<TeamId>,
    #[builder(setter(into))]
    pub name: String,
    #[builder(default, setter(into))]
    #[serde(default)]
    pub description: String,
    #[builder(default, setter(into))]
    #[serde(default)]
    pub instructions: String,
    pub leader: TeamMember,
    pub members: Vec<TeamMember>,
}

/// Params of `team.archive`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveTeam {
    pub id: TeamId,
}

/// Params of `team_run.get`: the run of a task's team, if any.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetTeamRun {
    pub task_id: crate::model::TaskId,
}

/// Params of `team_work.retry`: the user hands a failed work to its
/// member again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetryWork {
    pub call_id: CallId,
}

/// Params of `mcp.team_roster`: the calling conversation's team, members
/// and works.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct McpTeamRoster {}

/// Params of `mcp.team_dispatch`: the leader hands a member a work.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct TeamDispatch {
    /// The member's id, as team_roster lists it.
    pub member_id: String,
    /// What to do, 1-20000 characters: the member sees nothing else of
    /// the task.
    pub instruction: String,
    /// The call id of a failed work this one tries again.
    #[serde(default)]
    pub retry_of: Option<String>,
}

/// Params of `mcp.team_finish`: the leader hands the task to the user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct TeamFinish {
    /// What the team did, for the user, 1-20000 characters.
    pub summary: String,
}

/// Params of `mcp.agent_status`: the calling conversation's delegations.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct McpAgentStatus {}

/// Params of `mcp.agent_cancel`: stops one of the calling conversation's
/// delegations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct McpCancelCall {
    /// The delegation's id, as agent_dispatch returned it.
    pub call_id: String,
}

/// The empty result of methods that only succeed or fail.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ack {}

/// Declares each params type's method name and result.
macro_rules! core_methods {
    ($($params:ty => $name:literal, $result:ty;)*) => {$(
        impl CoreMethod for $params {
            const NAME: &'static str = $name;
            type Result = $result;
        }
    )*};
}

core_methods! {
    SystemHello => "system.hello", SystemHelloResult;
    ListProjects => "project.list", Vec<Project>;
    NewProject => "project.create", Project;
    ListConversations => "conversation.list", Vec<Conversation>;
    NewConversation => "conversation.create", Conversation;
    ListChatItems => "chat.items", Vec<ChatItem>;
    SendMessage => "chat.send", TurnStarted;
    CancelTurn => "chat.cancel", Ack;
    RespondPermission => "permission.respond", Ack;
    GetConfig => "conversation.config", Vec<ConfigOption>;
    SetConfig => "conversation.set_config", Vec<ConfigOption>;
    GetQueue => "chat.queue", QueueState;
    ListFiles => "project.files", Vec<String>;
    ListAgents => "agent.list", Vec<AgentInfo>;
    ListTasks => "task.list", Vec<Task>;
    NewTask => "task.create", Task;
    UpdateTask => "task.update", Task;
    DeleteTask => "task.delete", Ack;
    StartTask => "task.start", Task;
    MoveTask => "task.move", Task;
    SubmitTask => "task.submit", Task;
    CancelTask => "task.cancel", Task;
    ReopenTask => "task.reopen", Task;
    CleanWorktree => "worktree.clean", Task;
    GetTaskChanges => "task.changes", TaskChanges;
    GetTaskDiff => "task.diff", FileDiff;
    OpenTerminal => "terminal.open", TerminalOpened;
    WriteTerminal => "terminal.write", Ack;
    ResizeTerminal => "terminal.resize", Ack;
    CloseTerminal => "terminal.close", Ack;
    ListDirFiles => "fs.list", Vec<String>;
    ReadFile => "fs.read", FileText;
    WriteFile => "fs.write", Ack;
    GetGitStatus => "git.status", GitStatus;
    GitCommit => "git.commit", GitCommitted;
    Unqueue => "chat.unqueue", Ack;
    SendQueued => "chat.send_queued", TurnStarted;
    ListAccounts => "account.list", Vec<Account>;
    AddAccount => "account.add", Account;
    LoginAccount => "account.login", TerminalOpened;
    RenameAccount => "account.rename", Account;
    DeleteAccount => "account.delete", Ack;
    SetConversationAccount => "conversation.set_account", Conversation;
    CancelResume => "conversation.cancel_resume", Ack;
    Handoff => "conversation.handoff", Conversation;
    ForkConversation => "conversation.fork", Conversation;
    ListQuotas => "account.quotas", Vec<AccountQuota>;
    RefreshQuotas => "account.quota_refresh", Vec<AccountQuota>;
    MarkRead => "conversation.mark_read", Ack;
    UsageQuery => "usage.summary", UsageSummary;
    ListSchedules => "schedule.list", Vec<Schedule>;
    NewSchedule => "schedule.create", Schedule;
    UpdateSchedule => "schedule.update", Schedule;
    DeleteSchedule => "schedule.delete", Ack;
    RunSchedule => "schedule.run_now", ScheduleRun;
    ListScheduleRuns => "schedule.runs", Vec<ScheduleRun>;
    MarkScheduleSeen => "schedule.mark_seen", Ack;
    ListTodos => "todo.list", Vec<TodoGroup>;
    CheckTodo => "todo.check", Vec<TodoGroup>;
    RemoveTodo => "todo.remove", Vec<TodoGroup>;
    McpTools => "mcp.tools", McpToolsets;
    McpListTodos => "mcp.todo_list", Vec<TodoGroup>;
    AddTodos => "mcp.todo_add", Vec<TodoGroup>;
    McpCheckTodo => "mcp.todo_check", Vec<TodoGroup>;
    ListProfiles => "profile.list", Vec<AgentProfile>;
    SaveProfile => "profile.save", AgentProfile;
    ArchiveProfile => "profile.archive", AgentProfile;
    RunCommand => "mcp.terminal_run", CommandOutput;
    ReadCommand => "mcp.terminal_read", CommandOutput;
    StopCommand => "mcp.terminal_stop", Ack;
    ListAgentCalls => "agent_call.list", Vec<AgentCall>;
    CancelAgentCall => "agent_call.cancel", AgentCall;
    McpListAgents => "mcp.agent_list", Vec<CallTarget>;
    AgentDispatch => "mcp.agent_dispatch", AgentCall;
    McpAgentStatus => "mcp.agent_status", Vec<AgentCall>;
    McpCancelCall => "mcp.agent_cancel", AgentCall;
    GetSettings => "settings.get", SettingsState;
    SetSettings => "settings.set", SettingsState;
    ListTeams => "team.list", Vec<Team>;
    SaveTeam => "team.save", Team;
    ArchiveTeam => "team.archive", Team;
    GetTeamRun => "team_run.get", Option<TeamRun>;
    RetryWork => "team_work.retry", AgentCall;
    McpTeamRoster => "mcp.team_roster", TeamRoster;
    TeamDispatch => "mcp.team_dispatch", AgentCall;
    TeamFinish => "mcp.team_finish", TeamRun;
    NewDiscussion => "discussion.create", Conversation;
    GetDiscussion => "discussion.get", Discussion;
    ArchiveConversation => "conversation.archive", Conversation;
    UnarchiveConversation => "conversation.unarchive", Conversation;
    ListArchived => "conversation.list_archived", Vec<Conversation>;
    DeleteConversation => "conversation.delete", Ack;
}

/// A notification the core sends, typed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "method", content = "params")]
pub enum CoreEvent {
    /// A chat item was appended or changed; replace it by
    /// `conversation_id` and `seq`.
    #[serde(rename = "chat.item")]
    ChatItem(ChatItem),
    /// A conversation's status, title or session changed.
    #[serde(rename = "conversation.changed")]
    ConversationChanged(Conversation),
    /// The settings a conversation's agent offers changed.
    #[serde(rename = "conversation.config")]
    ConfigChanged(ConversationConfig),
    /// A conversation's queued messages changed.
    #[serde(rename = "chat.queue")]
    QueueChanged(QueueState),
    /// A task was created or changed.
    #[serde(rename = "task.changed")]
    TaskChanged(Task),
    /// A task was deleted.
    #[serde(rename = "task.deleted")]
    TaskDeleted(TaskRef),
    /// A terminal's shell wrote.
    #[serde(rename = "terminal.output")]
    TerminalOutput(TerminalOutput),
    /// A terminal's shell ended.
    #[serde(rename = "terminal.exit")]
    TerminalExit(TerminalExit),
    /// How full a conversation's context window is, as its agent said;
    /// also sent again whenever a client reads the conversation's config.
    #[serde(rename = "conversation.usage")]
    ContextUsage(ContextUsage),
    /// The accounts changed; every account, as `account.list` returns.
    #[serde(rename = "accounts.changed")]
    AccountsChanged(Vec<Account>),
    /// A login terminal ended and its identity was read.
    #[serde(rename = "account.login_ended")]
    LoginEnded(LoginEnded),
    /// An account's quota was read.
    #[serde(rename = "account.quota")]
    AccountQuota(AccountQuota),
    /// A turn of this conversation recorded its token use: usage
    /// summaries are out of date.
    #[serde(rename = "usage.changed")]
    UsageChanged(ConversationId),
    /// A schedule was created, changed or ran; it carries its latest run.
    #[serde(rename = "schedule.changed")]
    ScheduleChanged(Schedule),
    /// A schedule was deleted.
    #[serde(rename = "schedule.removed")]
    ScheduleRemoved(ScheduleId),
    /// A profile was created, changed or archived.
    #[serde(rename = "profile.changed")]
    ProfileChanged(AgentProfile),
    /// A delegation was made or changed.
    #[serde(rename = "agent_call.changed")]
    AgentCallChanged(AgentCall),
    /// A team was created, changed or archived.
    #[serde(rename = "team.changed")]
    TeamChanged(Team),
    /// A team run started or changed state.
    #[serde(rename = "team_run.changed")]
    TeamRunChanged(TeamRun),
    /// The settings were changed.
    #[serde(rename = "settings.changed")]
    SettingsChanged(SettingsState),
    /// A conversation's to-dos changed; every group it has.
    #[serde(rename = "todo.changed")]
    TodosChanged(ConversationTodos),
}

impl From<CoreEvent> for RpcNotification {
    fn from(event: CoreEvent) -> Self {
        // Serializing plain data cannot fail.
        let mut value = serde_json::to_value(event).unwrap_or_default();
        Self {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            method: value
                .get("method")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            params: value
                .get_mut("params")
                .map(serde_json::Value::take)
                .unwrap_or_default(),
        }
    }
}

impl TryFrom<RpcNotification> for CoreEvent {
    type Error = serde_json::Error;

    /// Reads a notification; fails for a method this build does not know.
    fn try_from(notification: RpcNotification) -> Result<Self, Self::Error> {
        serde_json::from_value(serde_json::json!({
            "method": notification.method,
            "params": notification.params,
        }))
    }
}

/// The `jsonrpc` member every message carries.
pub const JSONRPC_VERSION: &str = "2.0";

/// A request from a client.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcRequest {
    /// Always `"2.0"`.
    pub jsonrpc: String,
    /// Chosen by the client; the response carries it back.
    pub id: u64,
    /// `namespace.method`.
    pub method: String,
    /// The method's params.
    #[serde(default)]
    pub params: serde_json::Value,
}

impl RpcRequest {
    /// Builds the request for `params` with `id`.
    pub fn new<M: CoreMethod>(
        id: u64,
        params: &M,
    ) -> Result<Self, serde_json::Error> {
        Ok(Self {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            id,
            method: M::NAME.to_owned(),
            params: serde_json::to_value(params)?,
        })
    }
}

/// A response's outcome.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RpcOutcome {
    /// The method's result.
    Result(serde_json::Value),
    /// Why it failed.
    Error(RpcError),
}

/// A response to one request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcResponse {
    /// Always `"2.0"`.
    pub jsonrpc: String,
    /// The request's id; `None` when it could not be read.
    pub id: Option<u64>,
    /// Result or error.
    #[serde(flatten)]
    pub outcome: RpcOutcome,
}

impl RpcResponse {
    /// A response to request `id`.
    pub fn new(id: Option<u64>, outcome: RpcOutcome) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            id,
            outcome,
        }
    }
}

/// Something the core tells clients without being asked.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcNotification {
    /// Always `"2.0"`.
    pub jsonrpc: String,
    /// `namespace.event`.
    pub method: String,
    /// What happened.
    #[serde(default)]
    pub params: serde_json::Value,
}

/// Any message the core sends.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ServerMessage {
    /// A response to one request.
    Response(RpcResponse),
    /// A notification.
    Notification(RpcNotification),
}

/// A failed request: a JSON-RPC error code and a message for logs.
#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error,
)]
#[error("{message} ({code})")]
pub struct RpcError {
    /// One of the `*` constants on this type.
    pub code: i32,
    /// Details for logs; not shown to users as is.
    pub message: String,
}

impl RpcError {
    /// The message is not JSON.
    pub const PARSE_ERROR: i32 = -32700;
    /// The JSON is not a request.
    pub const INVALID_REQUEST: i32 = -32600;
    /// No method has this name.
    pub const METHOD_NOT_FOUND: i32 = -32601;
    /// The params do not fit the method.
    pub const INVALID_PARAMS: i32 = -32602;
    /// The core failed while serving the request.
    pub const INTERNAL_ERROR: i32 = -32603;
    /// A request before `system.hello`.
    pub const HANDSHAKE_REQUIRED: i32 = -32001;
    /// `system.hello` with a protocol version the core does not speak.
    pub const PROTOCOL_MISMATCH: i32 = -32002;
    /// A turn is already running in the conversation.
    pub const CONVERSATION_BUSY: i32 = -32003;
    /// The request names a record that does not exist.
    pub const NOT_FOUND: i32 = -32004;
    /// The conversation's agent is unknown or could not start.
    pub const AGENT_UNAVAILABLE: i32 = -32005;
    /// The record changed while the request ran; read it and try again.
    pub const CONFLICT: i32 = -32006;

    /// Builds an error with a code and message.
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// A refusal of params that do not make sense, for the user to read.
    pub fn refused(message: impl Into<String>) -> Self {
        Self::new(Self::INVALID_PARAMS, message)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn request_carries_the_method_name_of_its_params() {
        let request =
            RpcRequest::new(4, &ListConversations::default()).unwrap();
        assert_eq!(
            serde_json::to_value(&request).unwrap(),
            json!({"jsonrpc": "2.0", "id": 4, "method": "conversation.list",
                   "params": {"project_id": null}})
        );
    }

    #[test]
    fn events_round_trip_through_notifications() {
        use crate::model::{ChatContent, ConversationId, StopReason, TurnEnd};

        let (kind, payload) = ChatContent::TurnEnd(TurnEnd {
            stop_reason: StopReason::Cancelled,
            error: None,
            duration_ms: 5,
        })
        .into_parts();
        assert_eq!(kind, "turn_end");
        let item = ChatItem::builder()
            .conversation_id(ConversationId("c1".to_owned()))
            .seq(3)
            .kind(kind)
            .payload(payload)
            .created_at(0)
            .build();
        let notification =
            RpcNotification::from(CoreEvent::ChatItem(item.clone()));
        assert_eq!(notification.method, "chat.item");
        assert_eq!(notification.params["payload"]["stop_reason"], "cancelled");
        let CoreEvent::ChatItem(back) =
            CoreEvent::try_from(notification).unwrap()
        else {
            unreachable!("a chat.item notification reads back as one");
        };
        assert!(matches!(
            ChatContent::try_from(&back).unwrap(),
            ChatContent::TurnEnd(TurnEnd {
                stop_reason: StopReason::Cancelled,
                ..
            })
        ));
    }

    #[test]
    fn server_messages_tell_responses_from_notifications() {
        let response: ServerMessage =
            serde_json::from_value(json!({"jsonrpc": "2.0", "id": 1,
                   "error": {"code": -32001, "message": "hello first"}}))
            .unwrap();
        assert_eq!(
            response,
            ServerMessage::Response(RpcResponse::new(
                Some(1),
                RpcOutcome::Error(RpcError::new(
                    RpcError::HANDSHAKE_REQUIRED,
                    "hello first"
                )),
            ))
        );
        let notification: ServerMessage = serde_json::from_value(
            json!({"jsonrpc": "2.0", "method": "conversation.changed",
                   "params": {}}),
        )
        .unwrap();
        assert!(matches!(notification, ServerMessage::Notification(_)));
    }
}
