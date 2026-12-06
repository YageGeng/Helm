//! A conversation's to-dos: lists its agent writes for the user and for
//! itself through helm-mcp, which the user ticks off
//! (`docs/specs/M5-agents.md` §2.4).

use serde::{Deserialize, Serialize};

use crate::model::ConversationId;

/// Most groups one conversation keeps.
pub const MAX_TODO_GROUPS: usize = 50;
/// Most items one group keeps.
pub const MAX_TODO_ITEMS: usize = 30;
/// Longest group title, in characters.
pub const MAX_TODO_TITLE: usize = 120;
/// Longest item text, in characters.
pub const MAX_TODO_TEXT: usize = 500;

/// Who an item is for.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize,
)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum TodoOwner {
    /// Something the user has to do.
    #[default]
    User,
    /// Something the agent itself will do.
    Agent,
}

/// One item of a group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoItem {
    /// Short id, unique within the conversation.
    pub id: String,
    pub text: String,
    pub owner: TodoOwner,
    pub done: bool,
    /// Unix milliseconds.
    pub created_at: i64,
    /// When it was ticked off, Unix milliseconds.
    pub done_at: Option<i64>,
}

/// A titled list of items.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoGroup {
    /// Short id, unique within the conversation.
    pub id: String,
    pub title: String,
    pub items: Vec<TodoItem>,
    /// Unix milliseconds.
    pub created_at: i64,
    /// Unix milliseconds.
    pub updated_at: i64,
}

impl TodoGroup {
    /// Whether every item is done.
    pub fn done(&self) -> bool {
        self.items.iter().all(|item| item.done)
    }
}

/// A conversation's groups, as `todo.changed` sends them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationTodos {
    pub conversation_id: ConversationId,
    pub groups: Vec<TodoGroup>,
}

/// One item to add.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct NewTodoItem {
    /// What to do, 1-500 characters.
    pub text: String,
    /// `user` (the default) for what the user has to do, `agent` for what
    /// you will do yourself.
    #[serde(default)]
    pub owner: TodoOwner,
}
