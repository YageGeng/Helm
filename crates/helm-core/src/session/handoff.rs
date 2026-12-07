//! Handing a chat over to another agent (`docs/specs/M5-accounts.md`
//! §3.6): what was said goes into a Markdown file, and a new conversation
//! of the same project starts by reading it. No agent protocol is
//! involved, so any agent can take over from any other.

use std::fmt;
use std::sync::Arc;

use helm_agents::find_adapter;
use helm_protocol::core::{CoreEvent, Handoff, RpcError, SendMessage};
use helm_protocol::model::{
    ChatContent, ChatItem, Conversation, ConversationKind, NewConversation,
};
use helm_store::now_ms;

use super::Sessions;

/// How many items are read from the log at a time.
const PAGE: u32 = 500;

/// A conversation's log as the handoff file says it.
struct Transcript<'a> {
    conversation: &'a Conversation,
    items: &'a [ChatItem],
}

impl fmt::Display for Transcript<'_> {
    /// What the user and the agent said, the tools it ran and its last
    /// plans; thoughts, permissions and turn ends are left out.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let conversation = self.conversation;
        writeln!(f, "# 移交：{}\n", conversation.title)?;
        writeln!(
            f,
            "原会话 `{}`，由 `{}` 进行。以下是会话中可见的消息。\n",
            conversation.id, conversation.agent_id
        )?;
        for item in self.items {
            let Ok(content) = ChatContent::try_from(item) else {
                continue;
            };
            match content {
                ChatContent::UserMessage { text, images, .. } => {
                    writeln!(f, "## 用户\n\n{text}\n")?;
                    for image in images {
                        writeln!(f, "- 图片：`{image}`")?;
                    }
                }
                ChatContent::AgentMessage { text } => {
                    writeln!(f, "## Agent\n\n{text}\n")?;
                }
                ChatContent::Speech(speech) => {
                    writeln!(f, "## {}\n\n{}\n", speech.name, speech.text)?;
                }
                ChatContent::ToolCall(call) => {
                    writeln!(f, "- 工具：{}（{}）", call.title, call.status)?;
                }
                ChatContent::Plan { entries } => {
                    writeln!(f, "\n计划：")?;
                    for entry in entries {
                        writeln!(f, "- [{}] {}", entry.status, entry.content)?;
                    }
                    writeln!(f)?;
                }
                ChatContent::Thought { .. }
                | ChatContent::Permission(_)
                | ChatContent::TurnEnd(_)
                | ChatContent::UsageLimit(_) => {}
            }
        }
        Ok(())
    }
}

impl Sessions {
    /// `conversation.handoff`: writes the chat's handoff file, stops its
    /// agent, and starts a new conversation of `agent_id` in the same
    /// project whose first message points at the file.
    pub(crate) async fn handoff(
        self: &Arc<Self>,
        handoff: Handoff,
    ) -> Result<Conversation, RpcError> {
        let id = &handoff.conversation_id;
        let from = self.idle_chat(id, "handoff").await?;
        if find_adapter(&handoff.agent_id).is_none() {
            tracing::warn!("handoff of {} to unknown {}", id, handoff.agent_id);
            return Err(RpcError::new(
                RpcError::INVALID_PARAMS,
                format!("unknown agent {}", handoff.agent_id),
            ));
        }

        let mut items = Vec::new();
        loop {
            let after = items.last().map_or(0, |item: &ChatItem| item.seq);
            let page = self.store.chat_items_after(id, after, PAGE).await?;
            let done = page.len() < PAGE as usize;
            items.extend(page);
            if done {
                break;
            }
        }
        if items.is_empty() {
            tracing::info!("{} has nothing said to hand over", id);
            return Err(RpcError::new(
                RpcError::INVALID_PARAMS,
                "nothing to hand over yet",
            ));
        }
        let folder = self.paths.handoffs();
        let file = folder.join(format!("{}-{}.md", id, now_ms()));
        let transcript = Transcript {
            conversation: &from,
            items: &items,
        }
        .to_string();
        std::fs::create_dir_all(&folder)
            .and_then(|()| std::fs::write(&file, transcript))
            .map_err(|error| {
                tracing::error!(
                    "writing handoff file {} failed: {}",
                    file.display(),
                    error
                );
                RpcError::new(RpcError::INTERNAL_ERROR, error.to_string())
            })?;
        tracing::info!(
            "handing {} over to {} through {}",
            id,
            handoff.agent_id,
            file.display()
        );

        // A new agent started while this one still exits can stall for
        // minutes (seen with codex): wait for it to be gone.
        self.stop(id).await;
        self.agent_gone(id).await;
        // Settings are kept by the agent's own ids, so only the same agent
        // takes them over (mode, reasoning effort, ...).
        let options = if handoff.agent_id == from.agent_id {
            from.options.clone()
        } else {
            serde_json::json!({})
        };
        let mut new = NewConversation::builder()
            .kind(ConversationKind::Chat)
            .agent_id(handoff.agent_id)
            .title(from.title.clone())
            .options(options)
            .build();
        new.project_id = from.project_id.clone();
        let to = self.store.create_conversation(new).await?;
        let _ = self.events.send(CoreEvent::ConversationChanged(to.clone()));
        let mut text = format!(
            "请先阅读移交文件 `{}`，结合当前项目目录现状继续协助用户。",
            file.display()
        );
        if let Some(note) = handoff
            .note
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
        {
            text = format!("{text}\n\n{note}");
        }
        self.send(
            SendMessage::builder()
                .conversation_id(to.id.clone())
                .text(text)
                .build(),
        )
        .await?;
        tracing::info!("{} handed over to {}", id, to.id);
        Ok(to)
    }
}
