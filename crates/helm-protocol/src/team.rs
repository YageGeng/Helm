//! Teams (`docs/specs/M5-agents.md` §6): a leader and 2-5 members that
//! carry out a task together. The leader is the task's own conversation;
//! each member's work is a delegation of it ([`crate::delegation`]).

use serde::{Deserialize, Serialize};
use typed_builder::TypedBuilder;

use crate::delegation::AgentCall;
use crate::model::{ConversationId, TaskId};
use crate::profile::ProfileId;

string_id! {
    /// Identifier of a team.
    TeamId,
    /// Identifier of one run of a team on a task.
    TeamRunId,
}

/// Longest team name, in characters.
pub const MAX_TEAM_NAME: usize = 60;
/// Longest team description, in characters.
pub const MAX_TEAM_DESCRIPTION: usize = 2000;
/// Longest team instructions, in characters.
pub const MAX_TEAM_INSTRUCTIONS: usize = 10_000;
/// Longest member role, in characters.
pub const MAX_MEMBER_ROLE: usize = 2000;
/// Fewest members besides the leader.
pub const MIN_MEMBERS: usize = 2;
/// Most members besides the leader.
pub const MAX_MEMBERS: usize = 5;

/// The leader or a member of a team.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TeamMember {
    /// Unique in its team; the leader names members by it.
    pub id: String,
    /// Unique in its team, ignoring case.
    pub name: String,
    /// Runs as this profile: its agent and settings.
    #[serde(default)]
    pub profile_id: Option<ProfileId>,
    /// The agent it runs on; the profile's when it has one.
    pub agent_id: String,
    /// Settings its conversations start with, without a profile.
    #[serde(default = "crate::model::empty_object")]
    pub options: serde_json::Value,
    /// What it does in the team.
    #[serde(default)]
    pub role: String,
    /// Kept from changing files; the leader always is.
    #[serde(default)]
    pub read_only: bool,
}

/// A saved team.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TypedBuilder)]
#[cfg_attr(feature = "sqlx", derive(sqlx::FromRow))]
pub struct Team {
    #[builder(default = TeamId::random())]
    pub id: TeamId,
    /// Unique among teams not archived, ignoring case.
    pub name: String,
    #[builder(default)]
    pub description: String,
    /// What every member is told about the team's way of working.
    #[builder(default)]
    pub instructions: String,
    /// Coordinates in the task's conversation; read-only.
    #[cfg_attr(feature = "sqlx", sqlx(json))]
    pub leader: TeamMember,
    #[cfg_attr(feature = "sqlx", sqlx(json))]
    pub members: Vec<TeamMember>,
    /// Unix milliseconds.
    pub created_at: i64,
    pub updated_at: i64,
    #[builder(default)]
    pub archived_at: Option<i64>,
}

/// Where a team's run on a task stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "sqlx",
    derive(sqlx::Type),
    sqlx(rename_all = "snake_case")
)]
#[serde(rename_all = "snake_case")]
pub enum TeamRunState {
    /// The leader hands out work.
    Running,
    /// The leader finished; the task waits for the user.
    Review,
    /// The task was cancelled.
    Cancelled,
}

/// One run of a team on a task, started with the task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TypedBuilder)]
#[cfg_attr(feature = "sqlx", derive(sqlx::FromRow))]
pub struct TeamRun {
    #[builder(default = TeamRunId::random())]
    pub id: TeamRunId,
    pub task_id: TaskId,
    pub team_id: TeamId,
    /// The task's conversation, where the leader works; members' works
    /// are its delegations.
    pub conversation_id: ConversationId,
    #[builder(default = TeamRunState::Running)]
    pub state: TeamRunState,
    /// The leader's summary at `team_finish`.
    #[builder(default)]
    pub summary: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// What `team_roster` tells the leader and the members.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TeamRoster {
    pub team: Team,
    pub run: TeamRun,
    /// Every work handed out so far, oldest first.
    pub works: Vec<AgentCall>,
}
