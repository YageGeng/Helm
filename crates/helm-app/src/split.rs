//! Two conversations side by side (`docs/specs/M3-tasks.md` §6.2),
//! Antumi's `conversation-split.ts`: the rules on [`Split`], kept apart
//! from the views so they read and test on their own, then what the shell
//! does with them.

use helm_protocol::model::{Conversation, ConversationId, ConversationKind};

use crate::chat::Side;
use crate::{Route, Workspace};

/// Two different conversations, left then right.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Pair {
    pub(crate) left: ConversationId,
    pub(crate) right: ConversationId,
}

impl Pair {
    /// `left` beside `right`, unless they are the same.
    fn new(left: ConversationId, right: ConversationId) -> Option<Self> {
        (left != right).then_some(Self { left, right })
    }

    /// Whether `id` is one of the two.
    fn has(&self, id: &ConversationId) -> bool {
        self.left == *id || self.right == *id
    }

    /// The side `id` is on.
    pub(crate) fn side_of(&self, id: &ConversationId) -> Option<Side> {
        if self.left == *id {
            Some(Side::Left)
        } else if self.right == *id {
            Some(Side::Right)
        } else {
            None
        }
    }

    /// The conversation on `side`.
    pub(crate) fn on(&self, side: Side) -> &ConversationId {
        match side {
            Side::Left => &self.left,
            Side::Right => &self.right,
        }
    }

    /// The one that is not `id`: what stays when `id`'s column closes.
    fn other(&self, id: &ConversationId) -> &ConversationId {
        if self.left == *id {
            &self.right
        } else {
            &self.left
        }
    }
}

/// The split columns, if any; they show only while the conversation in
/// front (`current`) is one of them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Split(pub(crate) Option<Pair>);

impl Split {
    /// The pair as shown with `current` in front.
    pub(crate) fn shown(
        &self,
        current: Option<&ConversationId>,
    ) -> Option<&Pair> {
        self.0
            .as_ref()
            .filter(|pair| current.is_some_and(|id| pair.has(id)))
    }

    /// Selecting `id`: one of the two comes to the front; another takes
    /// the place of the one in front, as an editor's tab does; from
    /// anywhere else the pair is put away.
    pub(crate) fn after_select(
        &self,
        current: Option<&ConversationId>,
        id: &ConversationId,
    ) -> Self {
        let Some(pair) = &self.0 else {
            return Self(None);
        };
        if pair.has(id) {
            return self.clone();
        }
        match current.and_then(|current| pair.side_of(current)) {
            Some(Side::Left) => Self(Pair::new(id.clone(), pair.right.clone())),
            Some(Side::Right) => Self(Pair::new(pair.left.clone(), id.clone())),
            None => Self(None),
        }
    }

    /// Opening `id` beside `current`: on its right when one shows, in
    /// place of the other when two do. Nothing in front, or `id` itself,
    /// changes nothing.
    pub(crate) fn beside(
        &self,
        current: Option<&ConversationId>,
        id: &ConversationId,
    ) -> Self {
        let Some(current) = current.filter(|current| *current != id) else {
            return Self(self.shown(current).cloned());
        };
        match self.shown(Some(current)) {
            None => Self(Pair::new(current.clone(), id.clone())),
            Some(pair) if pair.has(id) => Self(Some(pair.clone())),
            Some(pair) if pair.left == *current => {
                Self(Pair::new(current.clone(), id.clone()))
            }
            Some(_) => Self(Pair::new(id.clone(), current.clone())),
        }
    }

    /// Ctrl+\ from `current` with no split showing: the pair put away
    /// `last`, as it was, if `current` is one of it and the other is
    /// still `splittable`; else `current` on the left beside the other of
    /// that pair, or the newest other splittable conversation.
    pub(crate) fn restore(
        current: &ConversationId,
        last: &Self,
        splittable: &[Conversation],
    ) -> Self {
        let showable = |id: &ConversationId| {
            id != current
                && splittable.iter().any(|conversation| conversation.id == *id)
        };
        if let Some(pair) = last.0.as_ref().filter(|pair| pair.has(current))
            && showable(pair.other(current))
        {
            return Self(Some(pair.clone()));
        }
        let partner = last
            .0
            .iter()
            .flat_map(|pair| [&pair.left, &pair.right])
            .find(|id| showable(id))
            .cloned()
            .or_else(|| {
                splittable
                    .iter()
                    .filter(|conversation| showable(&conversation.id))
                    .max_by_key(|conversation| conversation.updated_at)
                    .map(|conversation| conversation.id.clone())
            });
        Self(partner.and_then(|partner| Pair::new(current.clone(), partner)))
    }
}

impl Workspace {
    /// The conversation in front, if the open page is one.
    fn current(self) -> Option<ConversationId> {
        match self.route.get_untracked() {
            Route::Conversation(id) => Some(id),
            _ => None,
        }
    }

    /// Whether `id` may stand in a split: a plain conversation, not a
    /// task's.
    pub(crate) fn splittable(self, id: &ConversationId) -> bool {
        self.conversations.with_untracked(|all| {
            all.iter()
                .any(|c| c.id == *id && c.kind == ConversationKind::Chat)
        })
    }

    /// The split as it shows now.
    pub(crate) fn shown_pair(self) -> Option<Pair> {
        let current = match self.route.get() {
            Route::Conversation(id) => Some(id),
            _ => None,
        };
        self.split
            .with(|split| split.shown(current.as_ref()).cloned())
    }

    /// Sets the split, remembering a pair that goes away for Ctrl+\.
    fn set_split(self, next: Split) {
        let before = self.split.get_untracked();
        if before != next {
            tracing::info!("split columns now {:?}", next.0);
        }
        if before.0.is_some() && next.0.is_none() {
            self.last_split.set(before);
        }
        self.split.set(next);
    }

    /// Brings `id` to the front: the route, then each column showing what
    /// it should (a column loads only when its conversation changes).
    pub(crate) fn show_conversation(self, id: ConversationId) {
        self.route.set(Route::Conversation(id.clone()));
        let pair = self
            .split
            .with_untracked(|split| split.shown(Some(&id)).cloned());
        let (left, right) = match pair {
            Some(pair) => (pair.left, Some(pair.right)),
            None => (id, None),
        };
        let left_pane = self.pane(Side::Left);
        if left_pane.conversation.get_untracked().as_ref() != Some(&left) {
            left_pane.open(left);
        }
        let right_pane = self.pane(Side::Right);
        match right {
            Some(right)
                if right_pane.conversation.get_untracked().as_ref()
                    != Some(&right) =>
            {
                right_pane.open(right)
            }
            Some(_) => {}
            None => right_pane.conversation.set(None),
        }
    }

    /// Opens `id`, as the sidebar and search do: in place of the column in
    /// front when split (§6.2).
    pub(crate) fn open_conversation(self, id: ConversationId) {
        let current = self.current();
        let next = if self.splittable(&id) {
            self.split.with_untracked(|split| {
                split.after_select(current.as_ref(), &id)
            })
        } else {
            Split(None)
        };
        self.set_split(next);
        self.show_conversation(id);
    }

    /// Opens `id` beside the conversation in front.
    pub(crate) fn open_beside(self, id: ConversationId) {
        let current = self.current().filter(|current| self.splittable(current));
        let Some(front) = current.clone() else {
            self.open_conversation(id);
            return;
        };
        let next = self
            .split
            .with_untracked(|split| split.beside(Some(&front), &id));
        self.set_split(next);
        self.show_conversation(front);
    }

    /// Closes the column on `side`; the other stays alone.
    pub(crate) fn close_side(self, side: Side) {
        let Some(pair) = self.shown_pair() else {
            return;
        };
        let stays = pair.other(pair.on(side)).clone();
        self.set_split(Split(None));
        self.show_conversation(stays);
    }

    /// Ctrl+\: puts the split away, leaving the column in front, or
    /// brings one back (§6.2).
    pub(crate) fn toggle_split(self) {
        let Some(current) = self.current() else {
            return;
        };
        if self.shown_pair().is_some() {
            self.set_split(Split(None));
            self.show_conversation(current);
            return;
        }
        if !self.splittable(&current) {
            return;
        }
        let splittable: Vec<Conversation> =
            self.conversations.with_untracked(|all| {
                all.iter()
                    .filter(|c| c.kind == ConversationKind::Chat)
                    .cloned()
                    .collect()
            });
        let next = self
            .last_split
            .with_untracked(|last| Split::restore(&current, last, &splittable));
        if next.0.is_none() {
            tracing::debug!("no conversation to split beside {}", current);
            return;
        }
        self.set_split(next);
        self.show_conversation(current);
    }

    /// Ctrl+1 / Ctrl+2: brings the column on `side` to the front and puts
    /// the cursor in its composer.
    pub(crate) fn focus_side(self, side: Side) {
        let Some(pair) = self.shown_pair() else {
            return;
        };
        self.route.set(Route::Conversation(pair.on(side).clone()));
        self.pane(side).composer.focus();
    }
}

#[cfg(test)]
mod tests {
    use helm_protocol::model::{
        Conversation, ConversationId, ConversationKind, ConversationStatus,
    };

    use super::{Pair, Split};

    /// A conversation id from a short name.
    fn id(name: &str) -> ConversationId {
        ConversationId(name.to_owned())
    }

    /// The split of `left` beside `right`.
    fn pair(left: &str, right: &str) -> Split {
        Split(Pair::new(id(left), id(right)))
    }

    /// A chat conversation updated at `updated_at`.
    fn chat(name: &str, updated_at: i64) -> Conversation {
        Conversation::builder()
            .id(id(name))
            .kind(ConversationKind::Chat)
            .agent_id("codex-acp".to_owned())
            .title(name.to_owned())
            .status(ConversationStatus::Idle)
            .options(serde_json::json!({}))
            .pinned(false)
            .created_at(0)
            .updated_at(updated_at)
            .build()
    }

    #[test]
    fn selecting_replaces_the_column_in_front() {
        let split = pair("a", "b");
        assert_eq!(split.after_select(Some(&id("a")), &id("b")), split);
        assert_eq!(
            split.after_select(Some(&id("a")), &id("c")),
            pair("c", "b")
        );
        assert_eq!(
            split.after_select(Some(&id("b")), &id("c")),
            pair("a", "c")
        );
        assert_eq!(split.after_select(None, &id("c")), Split(None));
        assert_eq!(
            Split(None).after_select(Some(&id("a")), &id("c")),
            Split(None)
        );
    }

    #[test]
    fn opening_beside_fills_the_other_column() {
        assert_eq!(
            Split(None).beside(Some(&id("a")), &id("b")),
            pair("a", "b")
        );
        assert_eq!(
            pair("a", "b").beside(Some(&id("a")), &id("c")),
            pair("a", "c")
        );
        assert_eq!(
            pair("a", "b").beside(Some(&id("b")), &id("c")),
            pair("c", "b")
        );
        assert_eq!(
            pair("a", "b").beside(Some(&id("a")), &id("b")),
            pair("a", "b")
        );
        assert_eq!(Split(None).beside(Some(&id("a")), &id("a")), Split(None));
        assert_eq!(Split(None).beside(None, &id("a")), Split(None));
    }

    #[test]
    fn restoring_brings_back_the_last_pair_or_the_newest_other() {
        let all = [chat("a", 1), chat("b", 2), chat("c", 3)];
        assert_eq!(
            Split::restore(&id("a"), &pair("b", "a"), &all),
            pair("b", "a")
        );
        // The last pair without this one: beside one of it.
        assert_eq!(
            Split::restore(&id("c"), &pair("a", "b"), &all),
            pair("c", "a")
        );
        // No last pair: beside the newest other.
        assert_eq!(
            Split::restore(&id("a"), &Split(None), &all),
            pair("a", "c")
        );
        assert_eq!(
            Split::restore(&id("a"), &Split(None), &all[..1]),
            Split(None)
        );
    }

    #[test]
    fn a_pair_shows_only_with_one_of_it_in_front() {
        let split = pair("a", "b");
        assert!(split.shown(Some(&id("b"))).is_some());
        assert!(split.shown(Some(&id("c"))).is_none());
        assert!(split.shown(None).is_none());
    }
}
