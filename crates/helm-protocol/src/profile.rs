//! "My agents": an agent with a name, a role and settings, which chats
//! start from and others delegate to (`docs/specs/M5-agents.md` §3).

use serde::{Deserialize, Serialize};
use typed_builder::TypedBuilder;

string_id! {
    /// Identifier of an agent profile.
    ProfileId,
}

/// Longest name, in characters.
pub const MAX_PROFILE_NAME: usize = 60;
/// Longest description, in characters.
pub const MAX_PROFILE_DESCRIPTION: usize = 2000;
/// Longest role instructions, in characters.
pub const MAX_PROFILE_INSTRUCTIONS: usize = 20_000;

/// A saved agent: what it runs on and how it behaves.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TypedBuilder)]
#[cfg_attr(feature = "sqlx", derive(sqlx::FromRow))]
pub struct AgentProfile {
    #[builder(default = ProfileId::random())]
    pub id: ProfileId,
    /// Unique among profiles not archived, ignoring case.
    pub name: String,
    /// What it is good at, shown where it is picked.
    #[builder(default)]
    pub description: String,
    /// Its role, given to the agent before the first message.
    #[builder(default)]
    pub instructions: String,
    /// The agent adapter it runs on.
    pub agent_id: String,
    /// Settings its chats start with, as a conversation keeps them.
    #[builder(default = serde_json::json!({}))]
    #[cfg_attr(feature = "sqlx", sqlx(json))]
    pub options: serde_json::Value,
    /// Kept from changing files, through the agent's own read-only mode.
    #[builder(default)]
    pub read_only: bool,
    /// Which profiles it may delegate to; `None` is every profile.
    #[builder(default)]
    #[cfg_attr(feature = "sqlx", sqlx(json(nullable)))]
    pub callable: Option<Vec<ProfileId>>,
    /// Shown in the sidebar.
    #[builder(default)]
    pub pinned: bool,
    /// Unix milliseconds.
    pub created_at: i64,
    /// Unix milliseconds.
    pub updated_at: i64,
    /// Archived ones start no new chats; the old ones keep it.
    #[builder(default)]
    pub archived_at: Option<i64>,
}
