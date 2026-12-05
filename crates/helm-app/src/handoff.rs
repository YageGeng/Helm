//! Handing the open chat over to another agent
//! (`docs/specs/M5-accounts.md` §3.6): the header's 移交 button, the agent
//! list it opens above the composer, and the request.

use helm_protocol::core::Handoff;
use helm_protocol::model::ConversationKind;
use nsh_base::theme;
use nsh_core::prelude::*;
use nsh_core::t;

use crate::chat::ChatPane;
use crate::ui::{self, Tone};
use crate::{PAGE_READING, SMALL, token};

/// The composer picker key of the handoff list.
pub(crate) const HANDOFF_PICKER: &str = "handoff";

impl ChatPane {
    /// Whether the open conversation is an idle chat, the only kind that
    /// can be handed over.
    fn can_hand_over(self) -> bool {
        let Some(id) = self.conversation.get() else {
            return false;
        };
        let chat = self.workspace.conversations.with(|all| {
            all.iter()
                .any(|c| c.id == id && c.kind == ConversationKind::Chat)
        });
        chat && !self.running()
    }

    /// The header's 移交 button; it opens the agent list.
    pub(crate) fn handoff_button(self) -> impl IntoElement {
        when(
            move || self.can_hand_over(),
            move || {
                ui::button(t!("移交"), None, Tone::Ghost, move || {
                    let open = self.picker.get_untracked();
                    self.picker.set(
                        (open.as_deref() != Some(HANDOFF_PICKER))
                            .then(|| HANDOFF_PICKER.to_owned()),
                    );
                })
            },
        )
    }

    /// The agents the chat can go to; the draft goes with it as a note.
    pub(crate) fn handoff_list(self) -> impl IntoElement {
        let agents = move || {
            self.workspace.agents.with(|agents| {
                agents
                    .iter()
                    .filter(|agent| agent.available)
                    .map(|agent| (agent.id.clone(), agent.name.clone()))
                    .collect::<Vec<_>>()
            })
        };
        view()
            .w_full()
            .max_w(px(PAGE_READING))
            .self_center()
            .px(px(16.0))
            .pb(px(8.0))
            .child(
                view()
                    .self_start()
                    .min_w(px(260.0))
                    .p(px(4.0))
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(move || theme().border)
                    .bg(token("surface"))
                    .shadow_md()
                    .child(
                        text(t!(
                            "移交给另一个 Agent，输入框里的文字会作为备注"
                        ))
                        .px(px(8.0))
                        .py(px(4.0))
                        .text_size(px(SMALL))
                        .text_color(token("text-muted")),
                    )
                    .child(each(
                        agents,
                        |(id, _)| id.clone(),
                        move |agent, _| {
                            let (id, name) = agent.get_untracked();
                            view()
                                .px(px(8.0))
                                .py(px(6.0))
                                .rounded(px(6.0))
                                .hover(|s| s.bg(token("fill")))
                                .label(t!("移交给 %{name}", name = name))
                                .on_press(move || self.hand_over(id.clone()))
                                .child(text(name).text_size(px(13.0)))
                        },
                    )),
            )
    }

    /// Hands the open chat over to `agent_id`, then opens the new
    /// conversation; the draft is the note and is kept on failure.
    fn hand_over(self, agent_id: String) {
        self.picker.set(None);
        let Some(conversation_id) = self.open_id_untracked() else {
            return;
        };
        let note = self.draft.get_untracked().trim().to_owned();
        tracing::info!("handing {} over to {}", conversation_id, agent_id);
        self.workspace.request(
            Handoff {
                conversation_id,
                agent_id,
                note: (!note.is_empty()).then_some(note),
            },
            self.notice,
            move |workspace, to| {
                self.draft.set(String::new());
                workspace.task(async move {
                    workspace.refresh().await;
                    workspace.open_conversation(to.id);
                });
            },
        );
    }
}
