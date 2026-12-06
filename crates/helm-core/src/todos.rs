//! A conversation's to-dos (`docs/specs/M5-agents.md` §2.4): its agent
//! adds and ticks them through helm-mcp, the user ticks and removes them.

use helm_protocol::core::{AddTodos, CoreEvent, RpcError, TodoCheck};
use helm_protocol::model::ConversationId;
use helm_protocol::todo::{
    ConversationTodos, MAX_TODO_GROUPS, MAX_TODO_ITEMS, MAX_TODO_TEXT,
    MAX_TODO_TITLE, TodoGroup, TodoItem,
};
use helm_store::{Store, now_ms};
use tokio::sync::{Mutex, broadcast};

/// Reads and edits to-dos, one edit at a time.
pub(crate) struct Todos {
    store: Store,
    events: broadcast::Sender<CoreEvent>,
    /// Edits read, change and write a whole list: two at once would lose
    /// one.
    editing: Mutex<()>,
}

/// A conversation's groups while one edit changes them.
struct Board {
    groups: Vec<TodoGroup>,
    now: i64,
}

/// A new short id: enough to tell a conversation's items apart, short
/// enough for an agent to repeat.
fn short_id() -> String {
    uuid::Uuid::new_v4()
        .simple()
        .to_string()
        .chars()
        .take(8)
        .collect()
}

/// `text` trimmed, refused when empty or longer than `most` characters.
fn bounded<'a>(
    text: &'a str,
    most: usize,
    what: &str,
) -> Result<&'a str, RpcError> {
    let text = text.trim();
    if text.is_empty() || text.chars().count() > most {
        return Err(RpcError::refused(format!(
            "{what} must have 1 to {most} characters"
        )));
    }
    Ok(text)
}

impl Board {
    /// The group `id`, refused when there is none.
    fn group(&mut self, id: &str) -> Result<&mut TodoGroup, RpcError> {
        self.groups
            .iter_mut()
            .find(|group| group.id == id)
            .ok_or_else(|| RpcError::refused(format!("no to-do group {id}")))
    }

    /// Adds `add`'s items to its group, made when no open group has its
    /// title; items the group already has are skipped.
    fn add(&mut self, add: AddTodos) -> Result<(), RpcError> {
        let title = bounded(&add.title, MAX_TODO_TITLE, "the title")?;
        if add.items.is_empty() || add.items.len() > MAX_TODO_ITEMS {
            return Err(RpcError::refused(format!(
                "give 1 to {MAX_TODO_ITEMS} items"
            )));
        }
        let mut items = Vec::with_capacity(add.items.len());
        for item in &add.items {
            items.push((
                bounded(&item.text, MAX_TODO_TEXT, "an item")?,
                item.owner,
            ));
        }
        let now = self.now;
        let found = match &add.group {
            Some(id) => Some(self.group(id)?.id.clone()),
            None => self
                .groups
                .iter()
                .find(|group| {
                    !group.done() && group.title.eq_ignore_ascii_case(title)
                })
                .map(|group| group.id.clone()),
        };
        let id = match found {
            Some(id) => id,
            None => {
                if self.groups.len() >= MAX_TODO_GROUPS {
                    return Err(RpcError::refused(format!(
                        "a conversation keeps at most {MAX_TODO_GROUPS} to-do groups"
                    )));
                }
                let id = short_id();
                self.groups.push(TodoGroup {
                    id: id.clone(),
                    title: title.to_owned(),
                    items: Vec::new(),
                    created_at: now,
                    updated_at: now,
                });
                id
            }
        };
        let group = self.group(&id)?;
        for (text, owner) in items {
            if group
                .items
                .iter()
                .any(|kept| kept.text.eq_ignore_ascii_case(text))
            {
                continue;
            }
            if group.items.len() >= MAX_TODO_ITEMS {
                return Err(RpcError::refused(format!(
                    "a group keeps at most {MAX_TODO_ITEMS} items"
                )));
            }
            group.items.push(TodoItem {
                id: short_id(),
                text: text.to_owned(),
                owner,
                done: false,
                created_at: now,
                done_at: None,
            });
        }
        group.updated_at = now;
        Ok(())
    }

    /// Ticks, or opens again, one item of a group or all of them.
    fn check(&mut self, check: &TodoCheck) -> Result<(), RpcError> {
        let now = self.now;
        let group = self.group(&check.group)?;
        let done_at = check.done.then_some(now);
        match &check.item {
            Some(id) => {
                let item = group
                    .items
                    .iter_mut()
                    .find(|item| item.id == *id)
                    .ok_or_else(|| {
                    RpcError::refused(format!("no to-do item {id}"))
                })?;
                item.done = check.done;
                item.done_at = done_at;
            }
            None => {
                for item in &mut group.items {
                    item.done = check.done;
                    item.done_at = done_at;
                }
            }
        }
        group.updated_at = now;
        Ok(())
    }

    /// Drops one item of a group, or the whole group; a group left empty
    /// goes too.
    fn remove(
        &mut self,
        group: &str,
        item: Option<&str>,
    ) -> Result<(), RpcError> {
        let now = self.now;
        let kept = self.group(group)?;
        if let Some(id) = item {
            let before = kept.items.len();
            kept.items.retain(|item| item.id != id);
            if kept.items.len() == before {
                return Err(RpcError::refused(format!("no to-do item {id}")));
            }
            kept.updated_at = now;
        }
        self.groups.retain(|kept| {
            !(kept.id == group && (item.is_none() || kept.items.is_empty()))
        });
        Ok(())
    }
}

impl Todos {
    /// To-dos kept in `store`, changes told through `events`.
    pub(crate) fn new(
        store: Store,
        events: broadcast::Sender<CoreEvent>,
    ) -> Self {
        Self {
            store,
            events,
            editing: Mutex::new(()),
        }
    }

    /// The to-dos of `id`.
    pub(crate) async fn list(
        &self,
        id: &ConversationId,
    ) -> Result<Vec<TodoGroup>, RpcError> {
        Ok(self.store.todos(id).await?)
    }

    /// Runs `change` on `id`'s groups, keeps and announces them; the
    /// groups as kept.
    async fn edit(
        &self,
        id: &ConversationId,
        change: impl FnOnce(&mut Board) -> Result<(), RpcError>,
    ) -> Result<Vec<TodoGroup>, RpcError> {
        let _editing = self.editing.lock().await;
        // A conversation that does not exist has nothing to edit.
        self.store.existing_conversation(id).await?;
        let mut board = Board {
            groups: self.store.todos(id).await?,
            now: now_ms(),
        };
        change(&mut board).inspect_err(|error| {
            tracing::info!("to-do change of {} refused: {}", id, error.message);
        })?;
        self.store.set_todos(id, &board.groups).await?;
        tracing::info!("{} now has {} to-do groups", id, board.groups.len());
        let _ = self.events.send(CoreEvent::TodosChanged(ConversationTodos {
            conversation_id: id.clone(),
            groups: board.groups.clone(),
        }));
        Ok(board.groups)
    }

    /// Adds items to a group of `id`.
    pub(crate) async fn add(
        &self,
        id: &ConversationId,
        add: AddTodos,
    ) -> Result<Vec<TodoGroup>, RpcError> {
        self.edit(id, |board| board.add(add)).await
    }

    /// Ticks, or opens again, items of `id`.
    pub(crate) async fn check(
        &self,
        id: &ConversationId,
        check: &TodoCheck,
    ) -> Result<Vec<TodoGroup>, RpcError> {
        self.edit(id, |board| board.check(check)).await
    }

    /// Drops an item or a group of `id`.
    pub(crate) async fn remove(
        &self,
        id: &ConversationId,
        group: &str,
        item: Option<&str>,
    ) -> Result<Vec<TodoGroup>, RpcError> {
        self.edit(id, |board| board.remove(group, item)).await
    }
}
