//! Helm's records: database rows in `helm-store` and the values the core
//! sends to clients, defined once. The `sqlx` feature adds the row
//! derives; clients build without it.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use typed_builder::TypedBuilder;

use crate::profile::ProfileId;

string_id! {
    /// Identifier of a project.
    ProjectId,
    /// Identifier of a conversation.
    ConversationId,
    /// Identifier of a task.
    TaskId,
    /// Identifier of an agent account.
    AccountId,
}

/// A project: a folder conversations and tasks work in.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TypedBuilder)]
#[cfg_attr(feature = "sqlx", derive(sqlx::FromRow))]
pub struct Project {
    /// The project.
    pub id: ProjectId,
    /// Its folder; unique.
    #[cfg_attr(feature = "sqlx", sqlx(try_from = "String"))]
    pub path: PathBuf,
    /// Name shown in the sidebar.
    pub name: String,
    /// Folder color, a palette token name.
    #[builder(default)]
    pub color: Option<String>,
    /// Per-project settings.
    #[cfg_attr(feature = "sqlx", sqlx(json))]
    pub settings: serde_json::Value,
    /// When it was added, in Unix milliseconds.
    pub created_at: i64,
    /// When it last changed, in Unix milliseconds.
    pub updated_at: i64,
}

/// What a new project needs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewProject {
    /// Its folder.
    pub path: PathBuf,
    /// Name shown in the sidebar.
    pub name: String,
    /// Folder color.
    pub color: Option<String>,
}

/// What a conversation is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "sqlx",
    derive(sqlx::Type),
    sqlx(rename_all = "snake_case")
)]
#[serde(rename_all = "snake_case")]
pub enum ConversationKind {
    /// A chat with one agent.
    Chat,
    /// An agent working on a task.
    Task,
    /// Several agents in one conversation.
    Discussion,
}

/// Where a conversation stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "sqlx",
    derive(sqlx::Type),
    sqlx(rename_all = "snake_case")
)]
#[serde(rename_all = "snake_case")]
pub enum ConversationStatus {
    /// No turn running.
    Idle,
    /// The agent is working.
    Running,
    /// The agent waits for the user (a permission, a question, a plan).
    Waiting,
    /// The last turn failed.
    Failed,
}

impl ConversationStatus {
    /// Whether a turn is in progress: running or waiting for the user.
    pub fn is_busy(self) -> bool {
        matches!(self, Self::Running | Self::Waiting)
    }

    /// Its name in the conversation list.
    pub fn label(self) -> &'static str {
        match self {
            Self::Idle => "空闲",
            Self::Running => "运行中",
            Self::Waiting => "等待确认",
            Self::Failed => "失败",
        }
    }
}

/// A conversation with an agent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TypedBuilder)]
#[cfg_attr(feature = "sqlx", derive(sqlx::FromRow))]
pub struct Conversation {
    /// The conversation.
    pub id: ConversationId,
    /// Chat, task or discussion.
    pub kind: ConversationKind,
    /// Project it works in.
    #[builder(default)]
    pub project_id: Option<ProjectId>,
    /// Agent adapter id (`codex-acp`).
    pub agent_id: String,
    /// Account it runs as; `None` is the agent's default login.
    #[builder(default)]
    pub account_id: Option<AccountId>,
    /// The user chose `account_id`; otherwise the core may move it to
    /// another account when the quota runs out.
    #[builder(default)]
    pub account_pinned: bool,
    /// Agent profile it was started from.
    #[builder(default)]
    pub profile_id: Option<ProfileId>,
    /// Conversation that delegated this one.
    #[builder(default)]
    pub parent_id: Option<ConversationId>,
    /// The agent's ACP session, for `session/load`.
    #[builder(default)]
    pub acp_session_id: Option<String>,
    /// Git worktree it runs in.
    #[builder(default)]
    pub worktree: Option<String>,
    /// Branch of that worktree.
    #[builder(default)]
    pub branch: Option<String>,
    /// Title shown in the list.
    pub title: String,
    /// Where it stands.
    pub status: ConversationStatus,
    /// Model, mode and reasoning effort.
    #[cfg_attr(feature = "sqlx", sqlx(json))]
    pub options: serde_json::Value,
    /// Kept at the top of the list.
    pub pinned: bool,
    /// When it was archived; `None` while active.
    #[builder(default)]
    pub archived_at: Option<i64>,
    /// When it started.
    pub created_at: i64,
    /// When it last changed; the list is sorted by it.
    pub updated_at: i64,
    /// A turn ended that no client has shown yet.
    #[builder(default)]
    pub unread: bool,
}

/// What a new conversation needs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TypedBuilder)]
pub struct NewConversation {
    /// Chat, task or discussion.
    pub kind: ConversationKind,
    /// Project it works in.
    #[builder(default, setter(strip_option))]
    pub project_id: Option<ProjectId>,
    /// Agent adapter id.
    #[builder(setter(into))]
    pub agent_id: String,
    /// Conversation that delegated this one.
    #[builder(default, setter(strip_option))]
    pub parent_id: Option<ConversationId>,
    /// Title shown in the list.
    #[builder(default, setter(into))]
    #[serde(default)]
    pub title: String,
    /// Model, mode and reasoning effort.
    #[builder(default = serde_json::json!({}))]
    #[serde(default = "empty_object")]
    pub options: serde_json::Value,
    /// Start it as this profile: the core takes the agent and settings
    /// from it.
    #[builder(default, setter(strip_option))]
    #[serde(default)]
    pub profile_id: Option<ProfileId>,
}

/// `{}`, the default of JSON object fields.
pub(crate) fn empty_object() -> serde_json::Value {
    serde_json::json!({})
}

/// One entry of a conversation's log: a message, tool call, plan,
/// permission request or turn end.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TypedBuilder)]
#[cfg_attr(feature = "sqlx", derive(sqlx::FromRow))]
pub struct ChatItem {
    /// Conversation it belongs to.
    pub conversation_id: ConversationId,
    /// Position in the conversation, from 1 without gaps; clients sync by
    /// asking for items after the last one they hold.
    pub seq: i64,
    /// Turn it belongs to.
    #[builder(default)]
    pub turn_id: Option<String>,
    /// What it is (`user_message`, `tool_call`, `turn_end`, ...).
    pub kind: String,
    /// Its content.
    #[cfg_attr(feature = "sqlx", sqlx(json))]
    pub payload: serde_json::Value,
    /// When it was appended.
    pub created_at: i64,
}

/// What a new chat item needs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewChatItem {
    /// Turn it belongs to.
    pub turn_id: Option<String>,
    /// What it is.
    pub kind: String,
    /// Its content.
    pub payload: serde_json::Value,
}

/// What a chat item says, typed: the `kind` column is the variant's name
/// and `payload` its fields (see `docs/specs/M2-session.md` §2.4).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload", rename_all = "snake_case")]
pub enum ChatContent {
    /// What the user sent: text, and the files of the images with it.
    UserMessage {
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<String>,
        /// The agent's point just before this message, where
        /// `conversation.fork` can start a new history.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fork_cursor: Option<String>,
    },
    /// The agent's reply, its streamed chunks joined.
    AgentMessage { text: String },
    /// The agent's reasoning, its streamed chunks joined.
    Thought { text: String },
    /// A tool the agent ran, updated in place as it progresses.
    ToolCall(Box<ToolCallItem>),
    /// The agent's plan for the turn, replaced whole on each update.
    Plan { entries: Vec<PlanItem> },
    /// The agent asked before doing something.
    Permission(PermissionItem),
    /// The turn is over.
    TurnEnd(TurnEnd),
    /// The account's quota ran out (`docs/specs/M5-accounts.md` §3.5).
    UsageLimit(UsageLimitItem),
    /// A speaker's word in a discussion (`docs/specs/M5-agents.md` §7).
    Speech(crate::discussion::Speech),
}

impl ChatContent {
    /// The item to append for this content in turn `turn_id`.
    pub fn into_new_item(self, turn_id: Option<String>) -> NewChatItem {
        let (kind, payload) = self.into_parts();
        NewChatItem {
            turn_id,
            kind,
            payload,
        }
    }

    /// The `kind` and `payload` columns of this content.
    pub fn into_parts(self) -> (String, serde_json::Value) {
        // Serializing an enum of plain data cannot fail.
        let mut value = serde_json::to_value(self).unwrap_or_default();
        let kind = value
            .get("kind")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let payload = value
            .get_mut("payload")
            .map(serde_json::Value::take)
            .unwrap_or_default();
        (kind, payload)
    }
}

impl TryFrom<&ChatItem> for ChatContent {
    type Error = serde_json::Error;

    /// Reads an item back; fails for a kind this build does not know.
    fn try_from(item: &ChatItem) -> Result<Self, Self::Error> {
        serde_json::from_value(serde_json::json!({
            "kind": item.kind,
            "payload": item.payload,
        }))
    }
}

/// A tool call as the chat shows it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TypedBuilder)]
pub struct ToolCallItem {
    /// The agent's id for the call, unique in the session.
    #[builder(setter(into))]
    pub tool_call_id: String,
    /// What it does, in the agent's words.
    #[builder(setter(into))]
    pub title: String,
    /// ACP tool kind (`read`, `edit`, `execute`, ...).
    #[builder(setter(into))]
    pub kind: String,
    /// `pending`, `in_progress`, `completed` or `failed`.
    #[builder(setter(into))]
    pub status: String,
    /// ACP tool call content (text, diffs, terminals), as sent.
    #[builder(default)]
    pub content: serde_json::Value,
    /// Files it touches, as sent.
    #[builder(default)]
    pub locations: serde_json::Value,
    /// Its input, as sent.
    #[builder(default)]
    pub raw_input: Option<serde_json::Value>,
}

/// One step of an agent's plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanItem {
    /// What the step does.
    pub content: String,
    /// `high`, `medium` or `low`.
    pub priority: String,
    /// `pending`, `in_progress` or `completed`.
    pub status: String,
}

/// A permission request and, once answered, its answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TypedBuilder)]
pub struct PermissionItem {
    /// Helm's id for the request; `permission.respond` names it.
    #[builder(setter(into))]
    pub request_id: String,
    /// What the agent wants to do.
    #[builder(setter(into))]
    pub title: String,
    /// The answers the agent offers.
    pub options: Vec<PermissionChoice>,
    /// The ACP tool kind it is for; `switch_mode` is a plan to approve.
    #[builder(default)]
    pub kind: Option<String>,
    /// The plan to approve, for a `switch_mode` request.
    #[builder(default)]
    pub plan: Option<String>,
    /// The answer; `None` while waiting.
    #[builder(default)]
    pub outcome: Option<PermissionOutcome>,
}

/// One answer a permission request offers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionChoice {
    /// The agent's id for it.
    pub option_id: String,
    /// What the user sees.
    pub name: String,
    /// `allow_once`, `allow_always`, `reject_once` or `reject_always`.
    pub kind: String,
}

/// How a permission request was answered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionOutcome {
    /// The user picked one of the options.
    Selected { option_id: String },
    /// The turn was cancelled or the session ended first.
    Cancelled,
}

/// The end of a turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnEnd {
    /// Why it ended, normalized across agents.
    pub stop_reason: StopReason,
    /// What went wrong, for `error`.
    pub error: Option<String>,
    /// From the user's message to the end.
    pub duration_ms: u64,
}

/// A turn the account's quota stopped, and what the core does about it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageLimitItem {
    /// When the quota comes back, in Unix milliseconds, if known.
    pub resets_at: Option<i64>,
    /// The name of the account the conversation moved to, if it did.
    pub switched_to: Option<String>,
    /// When the core goes on by itself, in Unix milliseconds; `None` once
    /// cancelled or when it will not.
    pub continue_at: Option<i64>,
}

/// Why a turn ended (see `docs/specs/M2-session.md` §2.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    /// The agent finished.
    EndTurn,
    /// The user cancelled.
    Cancelled,
    /// The model hit its token limit.
    MaxTokens,
    /// The agent hit its request limit.
    MaxTurnRequests,
    /// The model refused.
    Refusal,
    /// The prompt failed or the agent went away.
    Error,
    /// The core stopped during the turn.
    Interrupted,
}

/// One setting an agent offers for its session, such as the model or the
/// permission mode (`docs/specs/M2-session.md` §2.9, 2.4a).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TypedBuilder)]
pub struct ConfigOption {
    /// The agent's id for it; also its key in `Conversation::options`.
    #[builder(setter(into))]
    pub id: String,
    /// Its name as the agent gives it.
    #[builder(setter(into))]
    pub name: String,
    /// `mode`, `model`, `thought_level`, ... as ACP names its category.
    #[builder(default)]
    pub category: Option<String>,
    /// The chosen value.
    #[builder(setter(into))]
    pub current: String,
    /// The values to choose from.
    pub choices: Vec<ConfigChoice>,
}

/// One value of a [`ConfigOption`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConfigChoice {
    /// What is sent to choose it.
    pub value: String,
    /// What the user sees.
    pub name: String,
    /// A longer explanation, if the agent gives one.
    pub description: Option<String>,
}

/// Where a task stands (`docs/specs/M3-tasks.md` §2.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(
    feature = "sqlx",
    derive(sqlx::Type),
    sqlx(rename_all = "snake_case")
)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    /// Not started.
    Pending,
    /// An agent works on it.
    Running,
    /// Waiting for the user to accept it.
    Review,
    /// Accepted.
    Done,
    /// Given up.
    Abandoned,
}

impl TaskStatus {
    /// Board order, cancelled last.
    pub const ALL: [Self; 5] = [
        Self::Pending,
        Self::Running,
        Self::Review,
        Self::Done,
        Self::Abandoned,
    ];

    /// Its name on the board.
    pub fn label(self) -> &'static str {
        match self {
            Self::Pending => "未执行",
            Self::Running => "执行中",
            Self::Review => "待验收",
            Self::Done => "已完成",
            Self::Abandoned => "已取消",
        }
    }
}

/// A piece of work an agent does in a worktree of its project.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TypedBuilder)]
#[cfg_attr(feature = "sqlx", derive(sqlx::FromRow))]
pub struct Task {
    pub id: TaskId,
    /// The project whose repository it changes.
    pub project_id: ProjectId,
    pub title: String,
    /// Details, Markdown.
    pub body: String,
    pub status: TaskStatus,
    /// The agent that runs it.
    pub agent_id: String,
    /// Tasks that must be done first.
    #[cfg_attr(feature = "sqlx", sqlx(json))]
    pub depends_on: Vec<TaskId>,
    /// Its conversation, once started.
    #[builder(default)]
    pub conversation_id: Option<ConversationId>,
    /// The commit its worktree started from.
    #[builder(default)]
    pub start_commit: Option<String>,
    /// The team that carries it out; its conversation is the leader.
    #[builder(default)]
    pub team_id: Option<crate::team::TeamId>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// What a new task needs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TypedBuilder)]
pub struct NewTask {
    pub project_id: ProjectId,
    #[builder(setter(into))]
    pub title: String,
    #[builder(default, setter(into))]
    #[serde(default)]
    pub body: String,
    #[builder(setter(into))]
    pub agent_id: String,
    #[builder(default)]
    #[serde(default)]
    pub depends_on: Vec<TaskId>,
    /// The team that carries it out (`docs/specs/M5-agents.md` §6).
    #[builder(default)]
    #[serde(default)]
    pub team_id: Option<crate::team::TeamId>,
}

/// What an agent charged, as it reports it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Cost {
    /// The amount, in `currency`.
    pub amount: f64,
    /// An ISO 4217 code such as `USD`.
    pub currency: String,
}

/// How much of its context window a conversation's session fills, as the
/// agent last said (`docs/specs/M5-accounts.md` §3.7).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TypedBuilder)]
pub struct ContextUsage {
    pub conversation_id: ConversationId,
    /// Tokens in the context now.
    pub used: u64,
    /// The context window's size in tokens.
    pub size: u64,
    /// The session's running cost, when the agent reports one (Claude
    /// does, Codex does not).
    #[builder(default)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<Cost>,
}

impl ContextUsage {
    /// The running cost's amount, if the agent reports one.
    pub fn cost_amount(&self) -> Option<f64> {
        self.cost.as_ref().map(|cost| cost.amount)
    }
}

/// One turn's token use, one row of the `usage` table (§3.1). Counts are
/// `i64` as SQLite stores them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TypedBuilder)]
#[cfg_attr(feature = "sqlx", derive(sqlx::FromRow))]
pub struct TurnUsage {
    pub conversation_id: ConversationId,
    /// The account the turn ran on, `None` for the user's own login. Read
    /// back from the table; a recorded turn takes its conversation's.
    #[builder(default)]
    pub account_id: Option<AccountId>,
    /// The model the turn ran on, when the agent names one.
    #[builder(default)]
    pub model: Option<String>,
    /// Input tokens, cached ones included.
    pub input_tokens: i64,
    pub output_tokens: i64,
    /// Input tokens read from or written to the agent's cache.
    pub cached_tokens: i64,
    /// The turn's cost in millionths of `Cost::currency`, when known.
    #[builder(default)]
    pub cost_micros: Option<i64>,
    /// Unix milliseconds.
    pub at: i64,
}

/// Token use summed over turns (`docs/specs/M5-overview-schedules.md`
/// §2.1).
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TypedBuilder,
)]
#[cfg_attr(feature = "sqlx", derive(sqlx::FromRow))]
pub struct UsageTotals {
    pub turns: i64,
    /// Input tokens, cached ones included.
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cached_tokens: i64,
    /// The cost of the turns that reported one, in millionths of the
    /// agent's currency; `None` when none did.
    #[builder(default)]
    pub cost_micros: Option<i64>,
    /// How many of the turns reported a cost.
    pub priced_turns: i64,
}

impl UsageTotals {
    /// Input and output tokens together.
    pub fn tokens(&self) -> i64 {
        self.input_tokens + self.output_tokens
    }
}

/// One local day's token use, `day` as `YYYY-MM-DD`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "sqlx", derive(sqlx::FromRow))]
pub struct DayUsage {
    pub day: String,
    #[serde(flatten)]
    #[cfg_attr(feature = "sqlx", sqlx(flatten))]
    pub totals: UsageTotals,
}

/// One agent's model's token use; `model` is `None` when the agent
/// named none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "sqlx", derive(sqlx::FromRow))]
pub struct ModelUsage {
    pub agent_id: String,
    pub model: Option<String>,
    #[serde(flatten)]
    #[cfg_attr(feature = "sqlx", sqlx(flatten))]
    pub totals: UsageTotals,
}

/// One account's token use; `account_id` is `None` for the agent's
/// default login.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "sqlx", derive(sqlx::FromRow))]
pub struct AccountUsage {
    pub agent_id: String,
    pub account_id: Option<AccountId>,
    #[serde(flatten)]
    #[cfg_attr(feature = "sqlx", sqlx(flatten))]
    pub totals: UsageTotals,
}

/// Token use of the last days: in all, per day (every day, oldest
/// first), per model and per account (most tokens first).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageSummary {
    pub totals: UsageTotals,
    pub days: Vec<DayUsage>,
    pub models: Vec<ModelUsage>,
    pub accounts: Vec<AccountUsage>,
}

/// One sign-in of an agent, kept in its own configuration directory
/// (`docs/specs/M5-accounts.md` §3.1). The user's own login is not a row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TypedBuilder)]
#[cfg_attr(feature = "sqlx", derive(sqlx::FromRow))]
pub struct Account {
    pub id: AccountId,
    /// Agent adapter id (`codex-acp`).
    #[builder(setter(into))]
    pub agent_id: String,
    /// Name the user gave it.
    #[builder(setter(into))]
    pub label: String,
    /// Who is signed in; `None` until a login succeeds.
    #[builder(default)]
    pub email: Option<String>,
    /// Its configuration directory, `<helm home>/accounts/<agent>/<id>`.
    #[cfg_attr(feature = "sqlx", sqlx(try_from = "String"))]
    pub home_dir: PathBuf,
    /// Unix milliseconds until which its quota is used up.
    #[builder(default)]
    pub limited_until: Option<i64>,
    /// When a session last ran on it, in Unix milliseconds.
    #[builder(default)]
    pub last_used_at: Option<i64>,
    pub created_at: i64,
}

/// One quota window of an account, as its agent's usage endpoint reports
/// it (`docs/specs/M5-accounts.md` §3.4).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotaWindow {
    /// Which window: `five_hour`, `seven_day`, `seven_day_opus`, ….
    pub kind: String,
    /// How much of it is used, 0–100.
    pub used_percent: f64,
    /// When it resets, in Unix milliseconds, when known.
    pub resets_at: Option<i64>,
}

/// The last quota reading of one Helm-managed account; kept in memory by
/// the core only.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TypedBuilder)]
pub struct AccountQuota {
    pub account_id: AccountId,
    /// Its windows; empty when the reading failed.
    #[builder(default)]
    pub windows: Vec<QuotaWindow>,
    /// When it was read, in Unix milliseconds.
    pub checked_at: i64,
    /// Why the reading failed, without any credential.
    #[builder(default)]
    pub error: Option<String>,
}
