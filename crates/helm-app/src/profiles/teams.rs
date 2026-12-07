//! Teams on the agents page (`docs/specs/M5-agents.md` §6.3): a card per
//! team, the team editor, and a task's team run on its page.

use helm_protocol::core::{
    ArchiveTeam, GetTeamRun, ListAgentCalls, ListTeams, RetryWork, SaveTeam,
};
use helm_protocol::delegation::{AgentCall, CallState};
use helm_protocol::model::Task;
use helm_protocol::profile::ProfileId;
use helm_protocol::team::{Team, TeamId, TeamMember, TeamRun, TeamRunState};
use nsh_base::{Input, input, theme};
use nsh_core::element::AdaptiveColor;
use nsh_core::prelude::*;
use nsh_core::t;

use crate::chat::state_label;
use crate::ui::Boxed;
use crate::ui::{self, Tone};
use crate::{BODY, Icon, SMALL, Workspace, token};

/// The modes a member's switch offers.
const MODES: [(bool, &str); 2] = [(false, "开发"), (true, "只读")];

/// Which place of the draft an editor row writes.
#[derive(Debug, Clone, PartialEq)]
enum Seat {
    Leader,
    /// A member, by its id.
    Member(String),
}

/// What the editor holds while a team is written.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct TeamDraft {
    /// The team edited; `None` for a new one.
    id: Option<TeamId>,
    name: String,
    description: String,
    instructions: String,
    leader: TeamMember,
    members: Vec<TeamMember>,
    /// Numbers the members added here.
    added: usize,
}

impl TeamDraft {
    /// The member `seat` names.
    fn seat(&self, seat: &Seat) -> Option<&TeamMember> {
        match seat {
            Seat::Leader => Some(&self.leader),
            Seat::Member(id) => self.members.iter().find(|m| m.id == *id),
        }
    }

    /// The member `seat` names, to change.
    fn seat_mut(&mut self, seat: &Seat) -> Option<&mut TeamMember> {
        match seat {
            Seat::Leader => Some(&mut self.leader),
            Seat::Member(id) => self.members.iter_mut().find(|m| m.id == *id),
        }
    }

    /// Adds an unnamed member on `agent_id`.
    fn add_member(&mut self, agent_id: String) {
        self.added += 1;
        self.members.push(TeamMember {
            id: format!("new-{}", self.added),
            name: String::new(),
            profile_id: None,
            agent_id,
            options: serde_json::json!({}),
            role: String::new(),
            read_only: false,
        });
    }
}

impl From<&Team> for TeamDraft {
    fn from(team: &Team) -> Self {
        Self {
            id: Some(team.id.clone()),
            name: team.name.clone(),
            description: team.description.clone(),
            instructions: team.instructions.clone(),
            leader: team.leader.clone(),
            members: team.members.clone(),
            added: 0,
        }
    }
}

impl From<TeamDraft> for SaveTeam {
    fn from(draft: TeamDraft) -> Self {
        let mut save = SaveTeam::builder()
            .name(draft.name)
            .description(draft.description)
            .instructions(draft.instructions)
            .leader(draft.leader)
            // Ids made here are only placeholders: the core names them.
            .members(
                draft
                    .members
                    .into_iter()
                    .map(|mut member| {
                        if member.id.starts_with("new-") {
                            member.id.clear();
                        }
                        member
                    })
                    .collect(),
            )
            .build();
        save.id = draft.id;
        save
    }
}

/// Whom a member can run as: a saved profile, or an agent as it is.
#[derive(Debug, Clone, PartialEq)]
struct Runner {
    name: String,
    profile_id: Option<ProfileId>,
    agent_id: String,
}

impl Workspace {
    /// Loads the teams once connected; archived ones are left out.
    pub(crate) async fn load_teams(self) {
        let Some(client) = self.client() else {
            return;
        };
        match client.call(ListTeams {}).await {
            Ok(teams) => {
                tracing::info!("loaded {} teams", teams.len());
                self.my_agents.teams.set(
                    teams
                        .into_iter()
                        .filter(|team| team.archived_at.is_none())
                        .collect(),
                );
            }
            Err(error) => tracing::warn!("loading teams failed: {}", error),
        }
    }

    /// Takes a saved or archived team in, keeping the list by name.
    pub(crate) fn team_changed(self, team: Team) {
        self.my_agents.teams.update(|all| {
            all.retain(|held| held.id != team.id);
            if team.archived_at.is_none() {
                all.push(team);
                all.sort_by_key(|team| team.name.to_lowercase());
            }
        });
    }

    /// Profiles first, then the installed agents as they are.
    fn runners(self) -> Vec<Runner> {
        let profiles = self.my_agents.profiles.with(|profiles| {
            profiles
                .iter()
                .map(|p| Runner {
                    name: p.name.clone(),
                    profile_id: Some(p.id.clone()),
                    agent_id: p.agent_id.clone(),
                })
                .collect::<Vec<_>>()
        });
        let agents = self.agents.with(|agents| {
            agents
                .iter()
                .filter(|a| a.available)
                .map(|a| Runner {
                    name: a.name.clone(),
                    profile_id: None,
                    agent_id: a.id.clone(),
                })
                .collect::<Vec<_>>()
        });
        profiles.into_iter().chain(agents).collect()
    }

    /// The teams tab: a card per team.
    pub(crate) fn teams_tab(self) -> impl IntoElement {
        let my_agents = self.my_agents;
        view()
            .flex_1()
            .gap(px(16.0))
            .child(when(
                move || my_agents.teams.with(Vec::is_empty),
                move || {
                    ui::empty_state(
                        Icon::Squad,
                        t!("还没有团队"),
                        t!("新建一个：一位队长带两到五位成员，一起完成一个任务。"),
                        ui::button(
                            t!("新建团队"),
                            Some(Icon::Plus),
                            Tone::Plain,
                            move || self.open_team_editor(None),
                        ),
                    )
                },
            ))
            .child(
                scroll().flex_1().child(
                    view()
                        .pb(px(24.0))
                        .flex_row()
                        .flex_wrap()
                        .gap(px(12.0))
                        .child(each(
                            move || my_agents.teams.get(),
                            |team| team.id.clone(),
                            move |team, _| self.team_card(team),
                        )),
                ),
            )
            .child(when(
                move || my_agents.team_editor.with(Option::is_some),
                move || self.team_editor(),
            ))
    }

    /// Opens the editor on `team`, or on a new one: a leader and two
    /// members on the default agent.
    pub(crate) fn open_team_editor(self, team: Option<&Team>) {
        let draft = team.map(TeamDraft::from).unwrap_or_else(|| {
            let agent_id = self.default_agent().unwrap_or_default();
            let mut draft = TeamDraft {
                id: None,
                name: String::new(),
                description: String::new(),
                instructions: String::new(),
                leader: TeamMember {
                    id: "leader".to_owned(),
                    name: t!("队长"),
                    profile_id: None,
                    agent_id: agent_id.clone(),
                    options: serde_json::json!({}),
                    role: String::new(),
                    read_only: true,
                },
                members: Vec::new(),
                added: 0,
            };
            draft.add_member(agent_id.clone());
            draft.add_member(agent_id);
            draft
        });
        self.my_agents.notice.set(None);
        self.my_agents.team_editor.set(Some(draft));
    }

    /// One team: its name, leader and members, and its actions.
    fn team_card(self, team: ReadSignal<Team>) -> impl IntoElement {
        let name = team.with_untracked(|team| team.name.clone());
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
                text(move || team.with(|team| team.name.clone()))
                    .text_size(px(BODY))
                    .font_weight(FontWeight::MEDIUM)
                    .truncate(),
            )
            .child(
                text(move || {
                    team.with(|team| {
                        // Each with its agent, so whom a task starts is seen.
                        let who = |m: &TeamMember| {
                            format!(
                                "{}（{}）",
                                m.name,
                                self.agent_name(&m.agent_id)
                            )
                        };
                        let members: Vec<String> =
                            team.members.iter().map(who).collect();
                        t!(
                            "队长 %{leader} · %{members}",
                            leader = who(&team.leader),
                            members = members.join("、")
                        )
                    })
                })
                .text_size(px(SMALL))
                .text_color(token("text-muted")),
            )
            .child(
                text(move || {
                    team.with(|team| {
                        if team.description.is_empty() {
                            t!("没有简介")
                        } else {
                            team.description.clone()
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
                    .child(view().flex_1())
                    .child(ui::tool(
                        Icon::Pencil,
                        named("编辑"),
                        26.0,
                        move || {
                            self.open_team_editor(Some(&team.get_untracked()))
                        },
                    ))
                    .child(ui::tool(
                        Icon::Trash,
                        named("归档"),
                        26.0,
                        move || {
                            let id =
                                team.with_untracked(|team| team.id.clone());
                            self.request(
                                ArchiveTeam { id },
                                self.my_agents.notice,
                                Workspace::team_changed,
                            );
                        },
                    )),
            )
    }

    /// A text field writing one field of the draft.
    fn team_input(
        self,
        name: &'static str,
        read: impl Fn(&TeamDraft) -> String + 'static,
        write: impl Fn(&mut TeamDraft, String) + 'static,
    ) -> Input {
        let editor = self.my_agents.team_editor;
        input()
            .label(t!(name))
            .placeholder(t!(name))
            .text_size(px(BODY))
            .w_full()
            .boxed()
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

    /// The rows of one seat: whom it runs as, its name and role, and for
    /// a member its mode and 移除.
    fn seat_rows(self, seat: Seat) -> impl IntoElement {
        let editor = self.my_agents.team_editor;
        let leads = seat == Seat::Leader;
        let seat = stored(seat);
        let read = move |pick: fn(&TeamMember) -> String| {
            move || {
                seat.with(|seat| {
                    editor.with(|d| {
                        d.as_ref().and_then(|d| d.seat(seat)).map(pick)
                    })
                })
                .unwrap_or_default()
            }
        };
        let write = move |change: &dyn Fn(&mut TeamMember)| {
            seat.with(|seat| {
                editor.update(|d| {
                    if let Some(member) =
                        d.as_mut().and_then(|d| d.seat_mut(seat))
                    {
                        change(member);
                    }
                })
            })
        };
        let field =
            move |name: &'static str,
                  pick: fn(&TeamMember) -> String,
                  put: fn(&mut TeamMember, String)| {
                input()
                    .label(t!(name))
                    .placeholder(t!(name))
                    .text_size(px(SMALL))
                    .flex_1()
                    .boxed()
                    .value(read(pick))
                    .on_change(move |text: &str| {
                        write(&|member| put(member, text.to_owned()))
                    })
            };
        view()
            .p(px(10.0))
            .gap(px(8.0))
            .rounded(px(8.0))
            .bg(token("fill"))
            .child(
                view()
                    .flex_row()
                    .gap(px(8.0))
                    .child(field(
                        "成员名字",
                        |m| m.name.clone(),
                        |m, text| m.name = text,
                    ))
                    .child(field(
                        "职责",
                        |m| m.role.clone(),
                        |m, text| m.role = text,
                    ))
                    .child(when(!leads, move || {
                        ui::tool(
                            Icon::Trash,
                            t!("移除成员"),
                            26.0,
                            move || {
                                seat.with(|seat| {
                                    editor.update(|d| {
                                        if let (Some(d), Seat::Member(id)) =
                                            (d, seat)
                                        {
                                            d.members.retain(|m| m.id != *id);
                                        }
                                    })
                                })
                            },
                        )
                    })),
            )
            .child(view().flex_row().flex_wrap().gap(px(6.0)).child(each(
                move || self.runners(),
                |runner| (runner.profile_id.clone(), runner.agent_id.clone()),
                move |runner, _| {
                    let runner = runner.get_untracked();
                    let chosen = runner.clone();
                    ui::chip(
                        runner.name.clone(),
                        move || {
                            seat.with(|seat| {
                                editor.with(|d| {
                                    d.as_ref()
                                        .and_then(|d| d.seat(seat))
                                        .is_some_and(|m| {
                                            m.profile_id == chosen.profile_id
                                                && (m.profile_id.is_some()
                                                    || m.agent_id
                                                        == chosen.agent_id)
                                        })
                                })
                            })
                        },
                        move || {
                            write(&|member| {
                                member.profile_id = runner.profile_id.clone();
                                member.agent_id = runner.agent_id.clone();
                                if member.name.trim().is_empty() {
                                    member.name = runner.name.clone();
                                }
                            })
                        },
                    )
                },
            )))
            .child(
                when(!leads, move || {
                    ui::segmented(
                        &MODES,
                        move || {
                            seat.with(|seat| {
                                editor.with(|d| {
                                    d.as_ref()
                                        .and_then(|d| d.seat(seat))
                                        .is_some_and(|m| m.read_only)
                                })
                            })
                        },
                        move |read_only| {
                            write(&|member| member.read_only = read_only)
                        },
                    )
                })
                .otherwise(|| {
                    text(t!("队长只协调，不改文件"))
                        .text_size(px(SMALL))
                        .text_color(token("text-muted"))
                }),
            )
    }

    /// Saves the draft; the editor closes once the core took it.
    fn save_team(self) {
        let my_agents = self.my_agents;
        let Some(draft) = my_agents.team_editor.get_untracked() else {
            return;
        };
        self.request(
            SaveTeam::from(draft),
            my_agents.notice,
            move |workspace, team| {
                workspace.team_changed(team);
                my_agents.team_editor.set(None);
            },
        );
    }

    /// The editor dialog.
    fn team_editor(self) -> impl IntoElement {
        let my_agents = self.my_agents;
        let editor = my_agents.team_editor;
        let close = move || editor.set(None);
        let section = |name: String| {
            text(name)
                .text_size(px(SMALL))
                .font_weight(FontWeight::MEDIUM)
        };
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
                    .w(px(720.0))
                    .h(px(680.0))
                    .rounded(px(14.0))
                    .border_1()
                    .border_color(move || theme().border)
                    .bg(token("surface"))
                    .shadow_2xl()
                    .label(t!("团队编辑对话框"))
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
                                        t!("编辑团队")
                                    } else {
                                        t!("新建团队")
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
                                .child(self.team_input(
                                    "团队名字",
                                    |d| d.name.clone(),
                                    |d, text| d.name = text,
                                ))
                                .child(self.team_input(
                                    "简介",
                                    |d| d.description.clone(),
                                    |d, text| d.description = text,
                                ))
                                .child(
                                    self.team_input(
                                        "协作方式（每位成员都会读到）",
                                        |d| d.instructions.clone(),
                                        |d, text| d.instructions = text,
                                    )
                                    .multiline(true)
                                    .min_h(px(90.0)),
                                )
                                .child(section(t!("队长")))
                                .child(self.seat_rows(Seat::Leader))
                                .child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .child(
                                            section(t!("成员（2 到 5 位）"))
                                                .flex_1(),
                                        )
                                        .child(ui::button(
                                            t!("添加成员"),
                                            Some(Icon::Plus),
                                            Tone::Ghost,
                                            move || {
                                                editor.update(|d| {
                                                    if let Some(d) = d {
                                                        let agent = d
                                                            .leader
                                                            .agent_id
                                                            .clone();
                                                        d.add_member(agent);
                                                    }
                                                })
                                            },
                                        )),
                                )
                                .child(each(
                                    move || {
                                        editor.with(|d| {
                                            d.as_ref()
                                                .map(|d| {
                                                    d.members
                                                        .iter()
                                                        .map(|m| m.id.clone())
                                                        .collect::<Vec<_>>()
                                                })
                                                .unwrap_or_default()
                                        })
                                    },
                                    |id| id.clone(),
                                    move |id, _| {
                                        self.seat_rows(Seat::Member(
                                            id.get_untracked(),
                                        ))
                                    },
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
                                move || self.save_team(),
                            )),
                    ),
            )
    }

    /// Loads the team run of `task` and its works, for the task page.
    pub(crate) fn load_team_run(self, task: &Task) {
        let my_agents = self.my_agents;
        my_agents.run.set(None);
        my_agents.works.set(Vec::new());
        if task.team_id.is_none() || task.conversation_id.is_none() {
            return;
        }
        let task_id = task.id.clone();
        self.request(
            GetTeamRun { task_id },
            self.task_notice,
            move |workspace, run| {
                let Some(run) = run else {
                    return;
                };
                let parent_id = run.conversation_id.clone();
                my_agents.run.set(Some(run));
                workspace.request(
                    ListAgentCalls { parent_id },
                    workspace.task_notice,
                    move |_, works| {
                        my_agents.works.set(
                            works
                                .into_iter()
                                .filter(|w: &AgentCall| w.member_id.is_some())
                                .collect(),
                        );
                    },
                );
            },
        );
    }

    /// Takes a changed run in when the task page shows it.
    pub(crate) fn team_run_changed(self, run: TeamRun) {
        let my_agents = self.my_agents;
        if my_agents.run.with_untracked(|held| {
            held.as_ref()
                .is_some_and(|held| held.task_id == run.task_id)
        }) {
            my_agents.run.set(Some(run));
        }
    }

    /// Takes a changed work in when the task page shows its run.
    pub(crate) fn team_work_changed(self, work: &AgentCall) {
        let my_agents = self.my_agents;
        let shown = my_agents.run.with_untracked(|run| {
            run.as_ref()
                .is_some_and(|run| run.conversation_id == work.parent_id)
        });
        if !shown || work.member_id.is_none() {
            return;
        }
        my_agents.works.update(|works| {
            match works.iter_mut().find(|held| held.id == work.id) {
                Some(held) => *held = work.clone(),
                None => works.push(work.clone()),
            }
        });
    }

    /// The name of the team of `task`, or "" without one.
    pub(crate) fn team_name(self, task: &Task) -> String {
        let Some(id) = &task.team_id else {
            return String::new();
        };
        self.my_agents
            .teams
            .with(|teams| {
                teams
                    .iter()
                    .find(|team| team.id == *id)
                    .map(|team| team.name.clone())
            })
            .unwrap_or_else(|| t!("已归档的团队"))
    }

    /// The team section of a task page: how the run stands, the leader's
    /// summary, and each work with 打开 and, failed, 重试.
    pub(crate) fn team_run_section(self) -> impl IntoElement {
        let my_agents = self.my_agents;
        when(
            move || my_agents.run.with(Option::is_some),
            move || {
                ui::card_section(
                    move || {
                        SharedString::from(my_agents.run.with(|run| {
                            match run.as_ref().map(|run| run.state) {
                                Some(TeamRunState::Review) => {
                                    t!("团队 · 已交付验收")
                                }
                                Some(TeamRunState::Cancelled) => {
                                    t!("团队 · 已取消")
                                }
                                _ => t!("团队 · 进行中"),
                            }
                        }))
                    },
                    view()
                        .gap(px(8.0))
                        .child(
                            text(move || {
                                my_agents.run.with(|run| {
                                    run.as_ref()
                                        .and_then(|run| run.summary.clone())
                                        .unwrap_or_default()
                                })
                            })
                            .text_size(px(SMALL))
                            .select_text(),
                        )
                        .child(when(
                            move || my_agents.works.with(Vec::is_empty),
                            || ui::empty_note(t!("队长还没有分派工作")),
                        ))
                        .child(each(
                            move || my_agents.works.get(),
                            // Rebuilt when its state changes: the row reads it once.
                            |work| (work.id.clone(), state_label(work.state)),
                            move |work, _| self.work_row(work.get_untracked()),
                        )),
                )
            },
        )
    }

    /// One work: its member and state, its instruction's first line, and
    /// its actions.
    fn work_row(self, work: AgentCall) -> impl IntoElement {
        let child = work.conversation_id.clone();
        let failed = work.state == CallState::Failed;
        let id = work.id.clone();
        view()
            .gap(px(4.0))
            .label(t!("工作：%{name}", name = work.call_ref))
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        text(work.call_ref.clone())
                            .text_size(px(SMALL))
                            .font_weight(FontWeight::MEDIUM)
                            .flex_1()
                            .truncate(),
                    )
                    .child(ui::tag(state_label(work.state)))
                    .child(when(child.is_some(), move || {
                        let child = child.clone();
                        ui::button(t!("打开"), None, Tone::Ghost, move || {
                            if let Some(child) = child.clone() {
                                self.open_conversation(child);
                            }
                        })
                    }))
                    .child(when(failed, move || {
                        let id = id.clone();
                        ui::button(t!("重试"), None, Tone::Ghost, move || {
                            self.request(
                                RetryWork {
                                    call_id: id.clone(),
                                },
                                self.task_notice,
                                move |workspace, work| {
                                    workspace.team_work_changed(&work)
                                },
                            );
                        })
                    })),
            )
            .child(
                text(
                    work.instruction
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .to_owned(),
                )
                .text_size(px(SMALL))
                .text_color(token("text-muted"))
                .truncate(),
            )
    }
}
