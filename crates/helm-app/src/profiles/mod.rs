//! "My agents" (侧栏「智能体」, `docs/specs/M5-agents.md` §3.4): saved
//! agents as cards, the pinned ones in the sidebar, and chats started
//! from them.

mod editor;
mod teams;

use helm_protocol::core::{ArchiveProfile, ListProfiles, SaveProfile};
use helm_protocol::delegation::AgentCall;
use helm_protocol::profile::AgentProfile;
use helm_protocol::team::{Team, TeamRun};
use nsh_base::theme;
use nsh_core::prelude::*;
use nsh_core::t;
use typed_builder::TypedBuilder;

use crate::ui::{self, Tone};
use crate::{BODY, Icon, SMALL, Workspace, token};

pub(crate) use self::editor::ProfileDraft;
use self::teams::TeamDraft;

/// What the agents page holds.
#[derive(Clone, Copy, TypedBuilder)]
pub(crate) struct MyAgents {
    /// Every profile in use, by name; archived ones are left out.
    #[builder(default = signal(Vec::new()))]
    pub(crate) profiles: Signal<Vec<AgentProfile>>,
    /// The profile being written, while the editor is open.
    #[builder(default = signal(None))]
    editor: Signal<Option<ProfileDraft>>,
    /// Why the last request failed.
    #[builder(default = signal(None))]
    notice: Signal<Option<String>>,
    /// The page shows the teams instead of the profiles.
    #[builder(default = signal(false))]
    teams_tab: Signal<bool>,
    /// Every team in use, by name.
    #[builder(default = signal(Vec::new()))]
    pub(crate) teams: Signal<Vec<Team>>,
    /// The team being written, while its editor is open.
    #[builder(default = signal(None))]
    team_editor: Signal<Option<TeamDraft>>,
    /// The team run of the task page's task, if it has one.
    #[builder(default = signal(None))]
    run: Signal<Option<TeamRun>>,
    /// That run's works, oldest first.
    #[builder(default = signal(Vec::new()))]
    works: Signal<Vec<AgentCall>>,
}

impl Workspace {
    /// Loads the profiles once connected.
    pub(crate) async fn load_profiles(self) {
        let Some(client) = self.client() else {
            return;
        };
        match client.call(ListProfiles {}).await {
            Ok(profiles) => {
                tracing::info!("loaded {} profiles", profiles.len());
                self.my_agents.profiles.set(
                    profiles
                        .into_iter()
                        .filter(|p| p.archived_at.is_none())
                        .collect(),
                );
            }
            Err(error) => tracing::warn!("loading profiles failed: {}", error),
        }
    }

    /// Takes a saved or archived profile in, keeping the list by name.
    pub(crate) fn profile_changed(self, profile: AgentProfile) {
        self.my_agents.profiles.update(|all| {
            all.retain(|held| held.id != profile.id);
            if profile.archived_at.is_none() {
                all.push(profile);
                all.sort_by_key(|p| p.name.to_lowercase());
            }
        });
    }

    /// The name of agent `id`, or the id when Helm does not know it.
    fn agent_name(self, id: &str) -> String {
        self.agents.with(|agents| {
            agents
                .iter()
                .find(|agent| agent.id == id)
                .map_or_else(|| id.to_owned(), |agent| agent.name.clone())
        })
    }

    /// Opens the latest chat of `profile`, or starts one when it has none.
    pub(crate) fn open_profile(self, profile: &AgentProfile) {
        let latest = self.conversations.with_untracked(|all| {
            all.iter()
                // A subtask delegated to it is not a chat of its own.
                .filter(|c| {
                    c.profile_id.as_ref() == Some(&profile.id)
                        && c.parent_id.is_none()
                })
                .max_by_key(|c| c.updated_at)
                .map(|c| c.id.clone())
        });
        match latest {
            Some(id) => self.open_conversation(id),
            None => self.start_as(profile),
        }
    }

    /// Starts a new chat as `profile`, in the project "new conversation"
    /// is set to.
    pub(crate) fn start_as(self, profile: &AgentProfile) {
        self.new_conversation(
            profile.agent_id.clone(),
            self.new_in.get_untracked(),
            Some(profile.id.clone()),
        );
    }

    /// Saves `profile` with `change` made, from a card's own buttons.
    fn change_profile(
        self,
        profile: &AgentProfile,
        change: impl FnOnce(&mut SaveProfile),
    ) {
        let mut save = SaveProfile::from(ProfileDraft::from(profile));
        change(&mut save);
        self.request(save, self.my_agents.notice, Workspace::profile_changed);
    }

    /// The agents page: a card per profile.
    pub(crate) fn profiles_page(self) -> impl IntoElement {
        let my_agents = self.my_agents;
        view()
            .flex_1()
            .px(px(24.0))
            .pt(px(20.0))
            .gap(px(16.0))
            .child(ui::page_header(
                t!("智能体"),
                t!("保存常用的角色和设置，用它们开始会话"),
                ui::button(
                    move || {
                        SharedString::from(if my_agents.teams_tab.get() {
                            t!("新建团队")
                        } else {
                            t!("新建智能体")
                        })
                    },
                    Some(Icon::Plus),
                    Tone::Primary,
                    move || {
                        if my_agents.teams_tab.get_untracked() {
                            self.open_team_editor(None);
                        } else {
                            self.open_profile_editor(None);
                        }
                    },
                ),
            ))
            .child(view().flex_row().child(ui::segmented(
                &[(false, "智能体"), (true, "团队")],
                move || my_agents.teams_tab.get(),
                move |teams| my_agents.teams_tab.set(teams),
            )))
            .child(when(
                move || {
                    my_agents.notice.with(Option::is_some)
                        && my_agents.editor.with(Option::is_none)
                },
                move || {
                    ui::empty_note(move || {
                        my_agents.notice.get().unwrap_or_default()
                    })
                },
            ))
            .child(when(
                move || my_agents.teams_tab.get(),
                move || self.teams_tab(),
            ))
            .child(when(
                move || {
                    !my_agents.teams_tab.get()
                        && my_agents.profiles.with(Vec::is_empty)
                },
                move || {
                    ui::empty_state(
                        Icon::Squad,
                        t!("还没有智能体"),
                        t!("新建一个，给它起名字、写好角色，以后用它开会话。"),
                        ui::button(
                            t!("新建智能体"),
                            Some(Icon::Plus),
                            Tone::Plain,
                            move || self.open_profile_editor(None),
                        ),
                    )
                },
            ))
            .child(when(
                move || !my_agents.teams_tab.get(),
                move || {
                    scroll().flex_1().child(
                        view()
                            .pb(px(24.0))
                            .flex_row()
                            .flex_wrap()
                            .gap(px(12.0))
                            .child(each(
                                move || my_agents.profiles.get(),
                                |profile| profile.id.clone(),
                                move |profile, _| self.profile_card(profile),
                            )),
                    )
                },
            ))
            .child(when(
                move || my_agents.editor.with(Option::is_some),
                move || self.profile_editor(),
            ))
    }

    /// One profile: name, mode, agent and description, and its actions.
    fn profile_card(
        self,
        profile: ReadSignal<AgentProfile>,
    ) -> impl IntoElement {
        let name = profile.with_untracked(|p| p.name.clone());
        let named = |action: &str| {
            t!("%{action}：%{name}", action = t!(action), name = name)
        };
        view()
            .w(px(300.0))
            .p(px(14.0))
            .gap(px(6.0))
            .rounded(px(10.0))
            .border_1()
            .border_color(move || theme().border)
            .bg(token("surface"))
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        text(move || profile.with(|p| p.name.clone()))
                            .flex_1()
                            .text_size(px(BODY))
                            .font_weight(FontWeight::MEDIUM)
                            .truncate(),
                    )
                    .child(ui::tag(move || {
                        SharedString::from(if profile.with(|p| p.read_only) {
                            t!("只读")
                        } else {
                            t!("开发")
                        })
                    })),
            )
            .child(
                text(move || {
                    profile.with(|p| {
                        let agent = self.agent_name(&p.agent_id);
                        if p.pinned {
                            t!("%{agent} · 已置顶", agent = agent)
                        } else {
                            agent
                        }
                    })
                })
                .text_size(px(SMALL))
                .text_color(token("text-muted")),
            )
            .child(
                text(move || {
                    profile.with(|p| {
                        if p.description.is_empty() {
                            t!("没有简介")
                        } else {
                            p.description.clone()
                        }
                    })
                })
                .text_size(px(SMALL))
                .min_h(px(36.0)),
            )
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(4.0))
                    .child(
                        ui::button(
                            t!("开始会话"),
                            Some(Icon::Chat),
                            Tone::Plain,
                            move || self.start_as(&profile.get_untracked()),
                        )
                        .label(named("开始会话")),
                    )
                    .child(view().flex_1())
                    .child(ui::tool(
                        Icon::Pencil,
                        named("编辑"),
                        26.0,
                        move || {
                            self.open_profile_editor(Some(
                                &profile.get_untracked(),
                            ))
                        },
                    ))
                    .child(
                        ui::tool(Icon::Check, String::new(), 26.0, move || {
                            let held = profile.get_untracked();
                            self.change_profile(&held, |save| {
                                save.pinned = !held.pinned
                            });
                        })
                        // Says what pressing does, so its state is heard.
                        .label(move || {
                            SharedString::from(t!(
                                "%{action}：%{name}",
                                action = if profile.with(|p| p.pinned) {
                                    t!("取消置顶")
                                } else {
                                    t!("置顶")
                                },
                                name = profile.with(|p| p.name.clone())
                            ))
                        }),
                    )
                    .child(ui::tool(
                        Icon::Trash,
                        named("归档"),
                        26.0,
                        move || {
                            let id = profile.with_untracked(|p| p.id.clone());
                            self.request(
                                ArchiveProfile { id },
                                self.my_agents.notice,
                                Workspace::profile_changed,
                            );
                        },
                    )),
            )
    }

    /// The pinned profiles under the sidebar's entries.
    pub(crate) fn pinned_profiles(self) -> impl IntoElement {
        let pinned = move || {
            self.my_agents.profiles.with(|all| {
                all.iter().filter(|p| p.pinned).cloned().collect::<Vec<_>>()
            })
        };
        view().gap(px(2.0)).child(each(
            pinned,
            |profile| profile.id.clone(),
            move |profile, _| {
                let held = profile.get_untracked();
                view()
                    .h(px(30.0))
                    .px(px(12.0))
                    .flex_row()
                    .items_center()
                    .gap(px(10.0))
                    .rounded(px(8.0))
                    .hover(|s| s.bg(token("fill")))
                    .label(t!("智能体：%{name}", name = held.name))
                    .on_press(move || {
                        self.open_profile(&profile.get_untracked())
                    })
                    .child(
                        view()
                            .text_color(token("text-muted"))
                            .child(Icon::Squad),
                    )
                    .child(
                        text(move || profile.with(|p| p.name.clone()))
                            .text_size(px(BODY))
                            .truncate(),
                    )
            },
        ))
    }

    /// The "my agents" rows of the new-conversation menu.
    pub(crate) fn profile_menu_rows(self) -> impl IntoElement {
        view()
            .child(when(
                move || self.my_agents.profiles.with(|all| !all.is_empty()),
                || {
                    text(t!("我的智能体"))
                        .px(px(8.0))
                        .pt(px(6.0))
                        .pb(px(2.0))
                        .text_size(px(11.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(token("text-muted"))
                },
            ))
            .child(each(
                move || self.my_agents.profiles.get(),
                |profile| profile.id.clone(),
                move |profile, _| {
                    let name = profile.with_untracked(|p| p.name.clone());
                    view()
                        .px(px(8.0))
                        .py(px(6.0))
                        .rounded(px(6.0))
                        .hover(|s| s.bg(token("fill")))
                        .label(t!("以 %{name} 新建会话", name = name))
                        .on_press(move || {
                            // Closing the menu drops this row and its
                            // signal: read the profile first.
                            let picked = profile.get_untracked();
                            self.agent_menu.set(false);
                            self.start_as(&picked);
                        })
                        .child(text(name).text_size(px(13.0)))
                },
            ))
    }
}
