//! Messages waiting for a conversation's running turn to end
//! (`docs/specs/M2-session.md` §2.9, 2.4b).

use std::collections::VecDeque;

use agent_client_protocol::v1::schema::{
    ContentBlock, ImageContent, TextContent,
};

use helm_protocol::core::{ImageInput, QueueState, QueuedMessage};
use helm_protocol::model::ConversationId;
use serde::{Deserialize, Serialize};

/// A message to send: its text and images.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Outgoing {
    pub(super) text: String,
    pub(super) images: Vec<ImageInput>,
}

impl Outgoing {
    /// The prompt it makes: its text, then its images.
    pub(super) fn into_blocks(self) -> Vec<ContentBlock> {
        std::iter::once(ContentBlock::Text(TextContent::new(self.text)))
            .chain(self.images.into_iter().map(|image| {
                ContentBlock::Image(ImageContent::new(
                    image.data,
                    image.mime_type,
                ))
            }))
            .collect()
    }

    /// The message going on after a usage limit.
    pub(super) fn continuing() -> Self {
        Self {
            text: super::limits::CONTINUE_TEXT.to_owned(),
            images: Vec::new(),
        }
    }
}

/// One queued message.
#[derive(Debug, Serialize, Deserialize)]
struct Entry {
    id: String,
    message: Outgoing,
    /// Sent once the turn it interrupted ends, however it ended.
    urgent: bool,
}

/// A session's queue; the recorder keeps it in the store after each
/// change, so it outlives the core.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(super) struct Queue {
    entries: VecDeque<Entry>,
    /// The last turn did not end normally: wait for the user.
    #[serde(skip)]
    held: bool,
}

impl Queue {
    /// A queue kept before its session ended: the turn it waited for
    /// died with it, so what is left waits for the user.
    pub(super) fn restored(mut self) -> Self {
        self.held = !self.entries.is_empty();
        self
    }

    /// Whether nothing waits.
    pub(super) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// How many messages wait.
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    /// Queues `text`; an `urgent` one goes first. Its id.
    pub(super) fn push(&mut self, message: Outgoing, urgent: bool) -> String {
        let id = uuid::Uuid::new_v4().to_string();
        let entry = Entry {
            id: id.clone(),
            message,
            urgent,
        };
        if urgent {
            // After the urgent ones already waiting, so they keep their order.
            let at = self.entries.iter().take_while(|e| e.urgent).count();
            self.entries.insert(at, entry);
        } else {
            self.entries.push_back(entry);
        }
        id
    }

    /// Drops message `id`; whether it was queued.
    pub(super) fn remove(&mut self, id: &str) -> bool {
        let before = self.entries.len();
        self.entries.retain(|entry| entry.id != id);
        self.entries.len() != before
    }

    /// Takes message `id` to send now; the user acting releases the queue.
    pub(super) fn take(&mut self, id: &str) -> Option<Outgoing> {
        let index = self.entries.iter().position(|entry| entry.id == id)?;
        self.held = false;
        self.entries.remove(index).map(|entry| entry.message)
    }

    /// The message to send after a turn that ended `normally` or not: an
    /// urgent one always, the next one only after a normal end. A turn
    /// that did not end normally holds the rest.
    pub(super) fn next(&mut self, normally: bool) -> Option<Outgoing> {
        if self.entries.front().is_some_and(|entry| entry.urgent) {
            return self.entries.pop_front().map(|entry| entry.message);
        }
        if !normally {
            self.held = !self.entries.is_empty();
            return None;
        }
        if self.held {
            return None;
        }
        self.entries.pop_front().map(|entry| entry.message)
    }

    /// The user started a turn of their own: queued messages follow it.
    pub(super) fn release(&mut self) {
        self.held = false;
    }

    /// What clients see of it.
    pub(super) fn state(&self, conversation_id: &ConversationId) -> QueueState {
        QueueState {
            conversation_id: conversation_id.clone(),
            held: self.held,
            items: self
                .entries
                .iter()
                .map(|entry| QueuedMessage {
                    id: entry.id.clone(),
                    text: entry.message.text.clone(),
                })
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Outgoing, Queue};

    /// A message of `text` alone.
    fn text(text: &str) -> Outgoing {
        Outgoing {
            text: text.to_owned(),
            images: Vec::new(),
        }
    }

    #[test]
    fn normal_ends_send_in_order_and_others_hold() {
        let mut queue = Queue::default();
        let first = queue.push(text("one"), false);
        queue.push(text("two"), false);
        assert_eq!(queue.next(false), None, "a stopped turn holds the queue");
        assert_eq!(queue.next(true), None, "held until the user acts");
        assert_eq!(queue.take(&first), Some(text("one")));
        assert_eq!(queue.next(true), Some(text("two")));
        assert_eq!(queue.next(true), None);
    }

    #[test]
    fn urgent_goes_first_after_any_end() {
        let mut queue = Queue::default();
        queue.push(text("later"), false);
        let urgent = queue.push(text("now"), true);
        queue.push(text("now too"), true);
        assert!(!urgent.is_empty());
        assert_eq!(queue.next(false), Some(text("now")));
        assert_eq!(queue.next(false), Some(text("now too")));
        assert_eq!(queue.next(false), None);
        let left =
            queue.state(&helm_protocol::model::ConversationId(String::new()));
        let later = left.items.first().expect("one left");
        assert!(queue.remove(&later.id));
        assert!(!queue.remove(&later.id), "removed once");
    }

    #[test]
    fn a_restored_queue_keeps_its_order_and_waits() {
        let mut queue = Queue::default();
        queue.push(text("one"), false);
        queue.push(text("urgent"), true);
        let kept = serde_json::to_value(&queue).expect("serializes");
        let mut restored = serde_json::from_value::<Queue>(kept)
            .expect("deserializes")
            .restored();
        assert_eq!(restored.next(true), Some(text("urgent")));
        assert_eq!(restored.next(true), None, "held for the user");
        restored.release();
        assert_eq!(restored.next(true), Some(text("one")));
        assert!(!Queue::default().restored().held, "nothing to hold");
    }
}
