//! The profile editor: name, description, role, agent and mode
//! (`docs/specs/M5-agents.md` §3.4).
//!
//! `shortcut:` the model and effort, whom it may delegate to, and its
//! memory are not edited here yet; a saved profile keeps what it had.
//! They come with delegation (§5) and memory (§4).

use helm_protocol::core::SaveProfile;
use helm_protocol::profile::{AgentProfile, ProfileId};
use nsh_base::{Input, input, theme};
use nsh_core::element::AdaptiveColor;
use nsh_core::prelude::*;
use nsh_core::t;

use crate::ui::{self, Tone};
use crate::{BODY, Icon, SMALL, Workspace, token};

/// What the editor holds while a profile is written.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct ProfileDraft {
    /// The profile edited; `None` for a new one.
    id: Option<ProfileId>,
    name: String,
    description: String,
    instructions: String,
    agent_id: String,
    read_only: bool,
    pinned: bool,
    /// Kept as they were: the editor does not show them yet.
    options: serde_json::Value,
    callable: Option<Vec<ProfileId>>,
}

impl From<&AgentProfile> for ProfileDraft {
    fn from(profile: &AgentProfile) -> Self {
        Self {
            id: Some(profile.id.clone()),
            name: profile.name.clone(),
            description: profile.description.clone(),
            instructions: profile.instructions.clone(),
            agent_id: profile.agent_id.clone(),
            read_only: profile.read_only,
            pinned: profile.pinned,
            options: profile.options.clone(),
            callable: profile.callable.clone(),
        }
    }
}

impl From<ProfileDraft> for SaveProfile {
    fn from(draft: ProfileDraft) -> Self {
        let mut save = SaveProfile::builder()
            .name(draft.name)
            .description(draft.description)
            .instructions(draft.instructions)
            .agent_id(draft.agent_id)
            .options(if draft.options.is_object() {
                draft.options
            } else {
                serde_json::json!({})
            })
            .read_only(draft.read_only)
            .callable(draft.callable)
            .pinned(draft.pinned)
            .build();
        save.id = draft.id;
        save
    }
}

/// The modes the editor's switch offers.
const MODES: [(bool, &str); 2] = [(false, "开发"), (true, "只读")];

impl Workspace {
    /// Opens the editor on `profile`, or on a new one with the first
    /// installed agent.
    pub(crate) fn open_profile_editor(self, profile: Option<&AgentProfile>) {
        let draft =
            profile
                .map(ProfileDraft::from)
                .unwrap_or_else(|| ProfileDraft {
                    agent_id: self.agents.with_untracked(|agents| {
                        agents
                            .iter()
                            .find(|a| a.available)
                            .map(|a| a.id.clone())
                            .unwrap_or_default()
                    }),
                    ..ProfileDraft::default()
                });
        self.my_agents.notice.set(None);
        self.my_agents.editor.set(Some(draft));
    }

    /// Saves the draft; the editor closes once the core took it.
    fn save_profile(self) {
        let my_agents = self.my_agents;
        let Some(draft) = my_agents.editor.get_untracked() else {
            return;
        };
        self.request(
            SaveProfile::from(draft),
            my_agents.notice,
            move |workspace, profile| {
                workspace.profile_changed(profile);
                my_agents.editor.set(None);
            },
        );
    }

    /// A text field writing one field of the draft.
    fn profile_input(
        self,
        name: &'static str,
        read: impl Fn(&ProfileDraft) -> String + 'static,
        write: impl Fn(&mut ProfileDraft, String) + 'static,
    ) -> Input {
        let editor = self.my_agents.editor;
        input()
            .label(t!(name))
            .placeholder(t!(name))
            .text_size(px(BODY))
            .w_full()
            .value(move || {
                editor.with(|d| d.as_ref().map(&read).unwrap_or_default())
            })
            .on_change(move |text: &str| {
                editor.update(|d| {
                    if let Some(d) = d {
                        write(d, text.to_owned());
                    }
                })
            })
    }

    /// A named row of the editor.
    fn profile_row(
        name: &'static str,
        body: impl IntoElement,
    ) -> impl IntoElement {
        view()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .child(
                text(t!(name))
                    .w(px(56.0))
                    .text_size(px(SMALL))
                    .text_color(token("text-muted")),
            )
            .child(
                view()
                    .flex_1()
                    .flex_row()
                    .flex_wrap()
                    .gap(px(8.0))
                    .child(body),
            )
    }

    /// The agent chips: the installed ones.
    fn profile_agents(self) -> impl IntoElement {
        let editor = self.my_agents.editor;
        each(
            move || {
                self.agents.with(|agents| {
                    agents
                        .iter()
                        .filter(|a| a.available)
                        .cloned()
                        .collect::<Vec<_>>()
                })
            },
            |agent| agent.id.clone(),
            move |agent, _| {
                let agent = agent.get_untracked();
                let (id, chosen) = (agent.id.clone(), agent.id);
                ui::chip(
                    agent.name,
                    move || {
                        editor.with(|d| {
                            d.as_ref().is_some_and(|d| d.agent_id == chosen)
                        })
                    },
                    move || {
                        editor.update(|d| {
                            if let Some(d) = d {
                                d.agent_id = id.clone();
                            }
                        })
                    },
                )
            },
        )
    }

    /// The editor dialog.
    pub(crate) fn profile_editor(self) -> impl IntoElement {
        let my_agents = self.my_agents;
        let editor = my_agents.editor;
        let close = move || editor.set(None);
        overlay()
            .inset_0()
            .items_center()
            .justify_center()
            .bg(move || {
                AdaptiveColor::from(nsh_core::Hsla::black().opacity(0.38))
            })
            .on_cancel(close)
            .child(
                view()
                    .w(px(640.0))
                    // A definite height: the scrolling body fills it, and
                    // under a mere max height it would shrink to nothing.
                    .h(px(600.0))
                    .rounded(px(14.0))
                    .border_1()
                    .border_color(move || theme().border)
                    .bg(token("surface"))
                    .shadow_2xl()
                    .label(t!("智能体编辑对话框"))
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .px(px(24.0))
                            .pt(px(18.0))
                            .pb(px(8.0))
                            .child(
                                text(move || {
                                    if editor.with(|d| {
                                        d.as_ref()
                                            .is_some_and(|d| d.id.is_some())
                                    }) {
                                        t!("编辑智能体")
                                    } else {
                                        t!("新建智能体")
                                    }
                                })
                                .text_size(px(BODY))
                                .font_weight(FontWeight::SEMIBOLD)
                                .flex_1(),
                            )
                            .child(ui::tool(
                                Icon::Close,
                                t!("关闭"),
                                28.0,
                                close,
                            )),
                    )
                    .child(
                        scroll().flex_1().child(
                            view()
                                .px(px(24.0))
                                .py(px(8.0))
                                .gap(px(12.0))
                                .child(self.profile_input(
                                    "名字",
                                    |d| d.name.clone(),
                                    |d, text| d.name = text,
                                ))
                                .child(self.profile_input(
                                    "简介（在哪里选它时显示）",
                                    |d| d.description.clone(),
                                    |d, text| d.description = text,
                                ))
                                .child(
                                    self.profile_input(
                                        "角色指令",
                                        |d| d.instructions.clone(),
                                        |d, text| d.instructions = text,
                                    )
                                    .multiline(true)
                                    .min_h(px(140.0)),
                                )
                                .child(Self::profile_row(
                                    "Agent",
                                    self.profile_agents(),
                                ))
                                .child(Self::profile_row(
                                    "模式",
                                    ui::segmented(
                                        &MODES,
                                        move || {
                                            editor.with(|d| {
                                                d.as_ref().is_some_and(|d| {
                                                    d.read_only
                                                })
                                            })
                                        },
                                        move |read_only| {
                                            editor.update(|d| {
                                                if let Some(d) = d {
                                                    d.read_only = read_only;
                                                }
                                            })
                                        },
                                    ),
                                ))
                                .child(Self::profile_row(
                                    "侧栏",
                                    ui::chip(
                                        t!("置顶"),
                                        move || {
                                            editor.with(|d| {
                                                d.as_ref()
                                                    .is_some_and(|d| d.pinned)
                                            })
                                        },
                                        move || {
                                            editor.update(|d| {
                                                if let Some(d) = d {
                                                    d.pinned = !d.pinned;
                                                }
                                            })
                                        },
                                    ),
                                )),
                        ),
                    )
                    .child(
                        view()
                            .min_h(px(60.0))
                            .px(px(24.0))
                            .flex_row()
                            .items_center()
                            .gap(px(12.0))
                            .border_t_1()
                            .border_t_color(move || theme().border)
                            .child(
                                text(move || {
                                    my_agents.notice.get().unwrap_or_default()
                                })
                                .flex_1()
                                .text_size(px(SMALL))
                                .text_color(token("warning")),
                            )
                            .child(ui::button(
                                t!("取消"),
                                None,
                                Tone::Ghost,
                                close,
                            ))
                            .child(ui::button(
                                t!("保存"),
                                None,
                                Tone::Primary,
                                move || self.save_profile(),
                            )),
                    ),
            )
    }
}
