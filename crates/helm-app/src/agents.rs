//! The agent menu of "new conversation": every agent Helm knows, those not
//! installed dimmed (`docs/specs/M2-session.md` §2.9, 2.4e).

use helm_protocol::core::{AgentInfo, ListAgents};
use helm_protocol::model::{Project, ProjectId};
use nsh_base::theme;
use nsh_core::prelude::*;
use nsh_core::t;

use crate::{Route, Workspace, token, ui};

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
    /// It opens on the project of the open conversation, else the first.
    pub(crate) fn toggle_agent_menu(self) {
        self.sidebar_collapsed.set(false);
        if !self.agent_menu.get_untracked() {
            let open = match self.route.get_untracked() {
                Route::Conversation(id) => {
                    self.conversations.with_untracked(|all| {
                        all.iter()
                            .find(|c| c.id == id)
                            .map(|c| c.project_id.clone())
                    })
                }
                _ => None,
            };
            let first = || {
                self.projects
                    .with_untracked(|all| all.first().map(|p| p.id.clone()))
            };
            self.new_in.set(open.unwrap_or_else(first));
        }
        self.agent_menu.update(|open| *open = !*open);
    }

    /// The projects a new conversation can work in, and none.
    fn chat_projects(self) -> impl IntoElement {
        let choice = move |label: String, project: Option<ProjectId>| {
            let chosen = project.clone();
            ui::chip(
                label,
                move || self.new_in.with(|now| *now == chosen),
                move || self.new_in.set(project.clone()),
            )
        };
        view()
            .px(px(8.0))
            .py(px(4.0))
            .flex_row()
            .flex_wrap()
            .gap(px(6.0))
            .child(each(
                move || self.projects.get(),
                |project: &Project| project.id.clone(),
                move |project, _| {
                    let Project { id, name, .. } = project.get_untracked();
                    choice(name, Some(id))
                },
            ))
            .child(choice(t!("无项目").to_owned(), None))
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
            .child(when(
                move || self.projects.with(|all| !all.is_empty()),
                move || self.chat_projects(),
            ))
            .child(self.profile_menu_rows())
            .child(
                view()
                    .px(px(8.0))
                    .py(px(6.0))
                    .rounded(px(6.0))
                    .hover(|s| s.bg(token("fill")))
                    .label(t!("新建群聊"))
                    .on_press(move || self.open_discussion_dialog())
                    .child(text(t!("新建群聊…")).text_size(px(13.0))),
            )
            .child(each(
                move || {
                    let chosen = self.settings.with(|state| {
                        state.settings.general.default_agent.clone()
                    });
                    let mut agents = self.agents.get();
                    // The default agent leads; the rest keep their order.
                    agents.sort_by_key(|agent| {
                        Some(&agent.id) != chosen.as_ref()
                    });
                    agents
                },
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
                                self.new_conversation(
                                    id.clone(),
                                    self.new_in.get_untracked(),
                                    None,
                                );
                            })
                    } else {
                        row.label(t!("%{name} 未安装", name = name))
                    }
                },
            ))
    }
}
