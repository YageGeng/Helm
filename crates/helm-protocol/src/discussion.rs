//! Discussions (`docs/specs/M5-agents.md` §7): 2-5 agents and a chair
//! talk a topic through in rounds, then the chair sums it up. The
//! discussion is a conversation of its own; each speaker runs in a
//! read-only child of it.

use serde::{Deserialize, Serialize};
use typed_builder::TypedBuilder;

use crate::model::{ConversationId, ProjectId};

/// Fewest members besides the chair.
pub const MIN_SPEAKERS: usize = 2;
/// Most members besides the chair.
pub const MAX_SPEAKERS: usize = 5;
/// Most rounds of one cycle.
pub const MAX_ROUNDS: u32 = 5;
/// Rounds of a cycle unless set.
pub const DEFAULT_ROUNDS: u32 = 3;
/// What a member ends its answer with to keep its position; a round in
/// which everyone does ends the cycle early.
pub const KEEP_MARK: &str = "[KEEP]";
/// What a message mentions (`@所有人`, `@everyone`) to ask every member
/// at once; the app shows the first.
pub const EVERYONE: [&str; 2] = ["所有人", "everyone"];

/// A member or the chair of a discussion.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Speaker {
    /// Unique in its discussion; the core fills it in.
    #[serde(default)]
    pub id: String,
    /// Unique in its discussion, ignoring case; `@` names it.
    pub name: String,
    /// The agent it runs on.
    pub agent_id: String,
    /// Settings its conversation starts with; read-only ones go on top.
    #[serde(default = "crate::model::empty_object")]
    pub options: serde_json::Value,
    /// The view it argues from.
    #[serde(default)]
    pub role: String,
    /// The child conversation it speaks in, once it spoke.
    #[serde(default)]
    pub conversation_id: Option<ConversationId>,
}

/// A discussion: its speakers, rounds and the topic now discussed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TypedBuilder)]
#[cfg_attr(feature = "sqlx", derive(sqlx::FromRow))]
pub struct Discussion {
    pub conversation_id: ConversationId,
    #[cfg_attr(feature = "sqlx", sqlx(json))]
    pub members: Vec<Speaker>,
    #[cfg_attr(feature = "sqlx", sqlx(json))]
    pub chair: Speaker,
    /// 1 to [`MAX_ROUNDS`].
    pub max_rounds: u32,
    /// What the latest cycle is about; empty before the first.
    #[builder(default)]
    pub topic: String,
    /// Unix milliseconds.
    pub created_at: i64,
    pub updated_at: i64,
}

/// One speaker's word in a discussion, kept as a chat item of the
/// discussion itself.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TypedBuilder)]
pub struct Speech {
    pub speaker_id: String,
    #[builder(setter(into))]
    pub name: String,
    /// The round of a cycle; `None` for an answer to an `@`.
    #[builder(default)]
    #[serde(default)]
    pub round: Option<u32>,
    #[builder(setter(into))]
    pub text: String,
    /// The chair's summary of a cycle.
    #[builder(default)]
    #[serde(default)]
    pub summary: bool,
}

/// Params of `discussion.create`: a new discussion conversation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TypedBuilder)]
pub struct NewDiscussion {
    #[builder(default)]
    #[serde(default)]
    pub project_id: Option<ProjectId>,
    #[builder(default, setter(into))]
    #[serde(default)]
    pub title: String,
    pub members: Vec<Speaker>,
    pub chair: Speaker,
    #[builder(default = DEFAULT_ROUNDS)]
    #[serde(default = "default_rounds")]
    pub max_rounds: u32,
}

/// [`DEFAULT_ROUNDS`], for serde.
fn default_rounds() -> u32 {
    DEFAULT_ROUNDS
}

/// Params of `discussion.get`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetDiscussion {
    pub conversation_id: ConversationId,
}
