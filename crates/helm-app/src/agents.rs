//! The agent menu of "new conversation": every agent Helm knows, those not
//! installed dimmed (`docs/specs/M2-session.md` §2.9, 2.4e).

use helm_protocol::core::{AgentInfo, ListAgents};
use nsh_base::theme;
use nsh_core::prelude::*;
use nsh_core::t;

use crate::{Workspace, token};

impl Workspace {
    /// Loads the agents and whether each is installed.
    pub(crate) async fn load_agents(self) {
        let Some(client) = self.client() else {
            return;
        };
        match client.call(ListAgents {}).await {
            Ok(agents) => self.agents.set(agents),
            Err(error) => {
                tracing::warn!("loading the agents failed: {}", error)
            }
        }
    }

    /// Opens or closes the agent menu, showing the sidebar it sits in.
    pub(crate) fn toggle_agent_menu(self) {
        self.sidebar_collapsed.set(false);
        self.agent_menu.update(|open| *open = !*open);
    }

    /// One row per agent; pressing an installed one starts a conversation.
    pub(crate) fn agent_menu(self) -> impl IntoElement {
        view()
            .mx(px(8.0))
            .mb(px(6.0))
            .p(px(4.0))
            .rounded(px(8.0))
            .border_1()
            .border_color(move || theme().border)
            .bg(token("surface"))
            .shadow_md()
            .child(
                text(t!("新建会话 · 选择 Agent"))
                    .px(px(8.0))
                    .pt(px(4.0))
                    .pb(px(2.0))
                    .text_size(px(11.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(token("text-muted")),
            )
            .child(each(
                move || self.agents.get(),
                |agent: &AgentInfo| agent.id.clone(),
                move |agent, _| {
                    let AgentInfo {
                        id,
                        name,
                        available,
                    } = agent.get_untracked();
                    let row =
                        view().px(px(8.0)).py(px(6.0)).rounded(px(6.0)).child(
                            text(if available {
                                name.clone()
                            } else {
                                t!("%{name}（未安装）", name = name)
                            })
                            .text_size(px(13.0))
                            .text_color(
                                move || {
                                    if available {
                                        theme().foreground
                                    } else {
                                        token("text-3")()
                                    }
                                },
                            ),
                        );
                    if available {
                        row.hover(|s| s.bg(token("fill")))
                            .label(t!("新建 %{name} 会话", name = name))
                            .on_press(move || {
                                self.agent_menu.set(false);
                                self.new_conversation(id.clone());
                            })
                    } else {
                        row.label(t!("%{name} 未安装", name = name))
                    }
                },
            ))
    }
}
