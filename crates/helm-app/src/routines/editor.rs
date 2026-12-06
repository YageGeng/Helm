//! The schedule editor: what to send, to which agent and project, and
//! when, with the next run worked out as it is written (§5.1).

use helm_protocol::core::{NewSchedule, UpdateSchedule};
use helm_protocol::model::{ConversationId, ProjectId};
use helm_protocol::schedule::{
    ClockTime, Schedule, ScheduleId, ScheduleSpec, ScheduleTarget, Weekday,
};
use jiff::tz::TimeZone;
use nsh_base::{Input, input, theme};
use nsh_core::element::AdaptiveColor;
use nsh_core::prelude::*;
use nsh_core::t;
use typed_builder::TypedBuilder;

use super::time::WEEKDAYS;
use super::{LocalTime, When};
use crate::ui::{self, Tone};
use crate::{BODY, Icon, SMALL, Workspace, token};

/// How often a schedule runs, as the editor offers it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Cadence {
    Daily,
    Weekdays,
    Weekly,
    Hourly,
    Manual,
    Once,
}

/// The cadences, as the editor's switch names them.
const CADENCES: [(Cadence, &str); 6] = [
    (Cadence::Daily, "每天"),
    (Cadence::Weekdays, "工作日"),
    (Cadence::Weekly, "每周"),
    (Cadence::Hourly, "每隔 N 小时"),
    (Cadence::Manual, "只手动"),
    (Cadence::Once, "一次"),
];

/// What the editor holds while a schedule is written.
#[derive(Debug, Clone, PartialEq, TypedBuilder)]
pub(crate) struct ScheduleDraft {
    /// The schedule edited; `None` for a new one.
    #[builder(default)]
    id: Option<ScheduleId>,
    #[builder(default)]
    title: String,
    #[builder(default)]
    text: String,
    #[builder(default)]
    agent_id: Option<String>,
    #[builder(default)]
    project_id: Option<ProjectId>,
    /// A new chat's model, mode and effort, kept as they were.
    #[builder(default = serde_json::json!({}))]
    options: serde_json::Value,
    /// The chat a message schedule writes to; such a schedule runs once.
    #[builder(default)]
    chat: Option<ConversationId>,
    #[builder(default = Cadence::Daily)]
    cadence: Cadence,
    /// `HH:MM`, for daily, weekday and weekly runs.
    #[builder(default = "09:00".to_owned())]
    time: String,
    #[builder(default = vec![Weekday::Monday])]
    days: Vec<Weekday>,
    #[builder(default = 1)]
    every: u8,
    /// `YYYY-MM-DD HH:MM`, for a single run.
    #[builder(default = LocalTime(crate::listing::now_ms() + 3_600_000).to_string())]
    at: String,
}

impl From<&Schedule> for ScheduleDraft {
    fn from(schedule: &Schedule) -> Self {
        let mut draft = Self::builder()
            .id(Some(schedule.id.clone()))
            .title(schedule.title.clone())
            .text(schedule.target.text().to_owned())
            .build();
        match &schedule.target {
            ScheduleTarget::NewChat {
                agent_id,
                project_id,
                options,
                ..
            } => {
                draft.agent_id = Some(agent_id.clone());
                draft.project_id = project_id.clone();
                draft.options = options.clone();
            }
            ScheduleTarget::Message {
                conversation_id, ..
            } => draft.chat = Some(conversation_id.clone()),
        }
        draft.cadence = match &schedule.spec {
            ScheduleSpec::Once { at } => {
                draft.at = LocalTime(*at).to_string();
                Cadence::Once
            }
            ScheduleSpec::Daily { time } => {
                draft.time = time.to_string();
                Cadence::Daily
            }
            ScheduleSpec::Weekdays { time } => {
                draft.time = time.to_string();
                Cadence::Weekdays
            }
            ScheduleSpec::Weekly { days, time } => {
                draft.time = time.to_string();
                draft.days = days.clone();
                Cadence::Weekly
            }
            ScheduleSpec::Hourly { every } => {
                draft.every = *every;
                Cadence::Hourly
            }
            ScheduleSpec::Manual => Cadence::Manual,
        };
        draft
    }
}

impl ScheduleDraft {
    /// When it runs, or why it cannot be read.
    fn spec(&self) -> Result<ScheduleSpec, String> {
        let time = || {
            ClockTime::try_from(self.time.trim().to_owned())
                .map_err(|_unreadable| t!("时间要写成 09:00"))
        };
        let spec = match self.cadence {
            Cadence::Daily => ScheduleSpec::Daily { time: time()? },
            Cadence::Weekdays => ScheduleSpec::Weekdays { time: time()? },
            Cadence::Weekly => ScheduleSpec::Weekly {
                days: self.days.clone(),
                time: time()?,
            },
            Cadence::Hourly => ScheduleSpec::Hourly { every: self.every },
            Cadence::Manual => ScheduleSpec::Manual,
            Cadence::Once => ScheduleSpec::Once {
                at: self.at.parse::<LocalTime>()?.0,
            },
        };
        match spec.invalid() {
            Some(_) => Err(t!("每周至少选一天")),
            None => Ok(spec),
        }
    }

    /// What it does, or what is missing.
    fn target(&self) -> Result<ScheduleTarget, String> {
        if self.text.trim().is_empty() {
            return Err(t!("写下要发送的指令"));
        }
        let text = self.text.trim().to_owned();
        match (&self.chat, &self.agent_id) {
            (Some(conversation_id), _) => Ok(ScheduleTarget::Message {
                conversation_id: conversation_id.clone(),
                text,
            }),
            (None, Some(agent_id)) => Ok(ScheduleTarget::NewChat {
                agent_id: agent_id.clone(),
                project_id: self.project_id.clone(),
                text,
                options: self.options.clone(),
            }),
            (None, None) => Err(t!("选择一个智能体")),
        }
    }

    /// The line over the buttons: the next run, or what is wrong.
    /// Measured from `now`, the workspace's minute clock.
    fn preview(&self, now: i64) -> String {
        match self.spec() {
            Err(why) => why,
            Ok(ScheduleSpec::Manual) => t!("只在「立即运行」时运行"),
            Ok(spec) => {
                let next = match spec {
                    ScheduleSpec::Once { at } => Some(at),
                    spec => spec.next_after(now, &TimeZone::system()),
                };
                match next {
                    Some(at) => t!("下次运行：%{at}", at = When(at, now)),
                    None => t!("不会再运行"),
                }
            }
        }
    }
}

impl Workspace {
    /// Opens the editor on `draft`, the first agent picked for a new one.
    pub(crate) fn open_editor(self, mut draft: ScheduleDraft) {
        if draft.chat.is_none() && draft.agent_id.is_none() {
            draft.agent_id = self.agents.with_untracked(|agents| {
                agents.iter().find(|a| a.available).map(|a| a.id.clone())
            });
        }
        self.routines.notice.set(None);
        self.routines.editor.set(Some(draft));
    }

    /// Creates or saves the draft; the editor closes once the core took it.
    fn save_schedule(self) {
        let routines = self.routines;
        let Some(draft) = routines.editor.get_untracked() else {
            return;
        };
        let read = draft.spec().and_then(|spec| Ok((spec, draft.target()?)));
        let (spec, target) = match read {
            Ok(read) => read,
            Err(why) => {
                routines.notice.set(Some(why));
                return;
            }
        };
        let saved = move |workspace: Workspace, schedule: Schedule| {
            workspace.schedule_changed(schedule);
            routines.editor.set(None);
        };
        match draft.id {
            Some(id) => self.request(
                UpdateSchedule::builder()
                    .id(id)
                    .title(draft.title)
                    .spec(spec)
                    .target(target)
                    .build(),
                routines.notice,
                saved,
            ),
            None => self.request(
                NewSchedule {
                    title: draft.title,
                    spec,
                    target,
                },
                routines.notice,
                saved,
            ),
        }
    }

    /// A text field writing one field of the draft.
    fn draft_input(
        self,
        name: &'static str,
        read: impl Fn(&ScheduleDraft) -> String + 'static,
        write: impl Fn(&mut ScheduleDraft, String) + 'static,
    ) -> Input {
        let editor = self.routines.editor;
        input()
            .label(t!(name))
            .placeholder(t!(name))
            .text_size(px(BODY))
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

    /// A chip choosing a value of the draft.
    fn draft_chip(
        self,
        label: String,
        chosen: impl Fn(&ScheduleDraft) -> bool + Clone + 'static,
        choose: impl Fn(&mut ScheduleDraft) + 'static,
    ) -> impl IntoElement {
        let editor = self.routines.editor;
        ui::chip(
            label,
            move || editor.with(|d| d.as_ref().is_some_and(&chosen)),
            move || {
                editor.update(|d| {
                    if let Some(d) = d {
                        choose(d);
                    }
                })
            },
        )
    }

    /// A named row of the editor.
    fn editor_row(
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

    /// Agent and project chips of a new-chat schedule.
    fn editor_target(self) -> impl IntoElement {
        let agents = each(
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
                self.draft_chip(
                    agent.name,
                    move |d| d.agent_id.as_ref() == Some(&chosen),
                    move |d| d.agent_id = Some(id.clone()),
                )
            },
        );
        let projects = each(
            move || self.projects.get(),
            |project| project.id.clone(),
            move |project, _| {
                let project = project.get_untracked();
                let (id, chosen) = (project.id.clone(), project.id);
                self.draft_chip(
                    project.name,
                    move |d| d.project_id.as_ref() == Some(&chosen),
                    move |d| d.project_id = Some(id.clone()),
                )
            },
        );
        view()
            .gap(px(8.0))
            .child(Self::editor_row("智能体", agents))
            .child(Self::editor_row(
                "项目",
                view()
                    .flex_row()
                    .flex_wrap()
                    .gap(px(8.0))
                    .child(self.draft_chip(
                        t!("无项目"),
                        |d| d.project_id.is_none(),
                        |d| d.project_id = None,
                    ))
                    .child(projects),
            ))
    }

    /// The cadence switch and the fields of the chosen cadence; a message
    /// schedule only takes a time.
    fn editor_when(self) -> impl IntoElement {
        let editor = self.routines.editor;
        let cadence = move || editor.with(|d| d.as_ref().map(|d| d.cadence));
        let is = move |wanted: &'static [Cadence]| {
            move || cadence().is_some_and(|c| wanted.contains(&c))
        };
        let message = move || {
            editor.with(|d| d.as_ref().is_some_and(|d| d.chat.is_some()))
        };
        view()
            .gap(px(8.0))
            .child(when(
                move || !message(),
                move || {
                    Self::editor_row(
                        "何时",
                        ui::segmented(
                            &CADENCES,
                            move || cadence().unwrap_or(Cadence::Daily),
                            move |picked| {
                                editor.update(|d| {
                                    if let Some(d) = d {
                                        d.cadence = picked;
                                    }
                                })
                            },
                        ),
                    )
                },
            ))
            .child(when(
                is(&[Cadence::Daily, Cadence::Weekdays, Cadence::Weekly]),
                move || {
                    Self::editor_row(
                        "时间",
                        self.draft_input(
                            "时间",
                            |d| d.time.clone(),
                            |d, text| d.time = text,
                        )
                        .w(px(120.0)),
                    )
                },
            ))
            .child(when(is(&[Cadence::Weekly]), move || {
                Self::editor_row(
                    "星期",
                    view().flex_row().gap(px(6.0)).children(WEEKDAYS.map(
                        |(day, name)| {
                            self.draft_chip(
                                t!("周%{day}", day = t!(name)),
                                move |d| d.days.contains(&day),
                                move |d| match d
                                    .days
                                    .iter()
                                    .position(|held| *held == day)
                                {
                                    Some(at) => {
                                        d.days.remove(at);
                                    }
                                    None => d.days.push(day),
                                },
                            )
                        },
                    )),
                )
            }))
            .child(when(is(&[Cadence::Hourly]), move || {
                Self::editor_row(
                    "间隔",
                    view().flex_row().gap(px(6.0)).children(
                        ScheduleSpec::HOURLY_STEPS.map(|every| {
                            self.draft_chip(
                                t!("%{n} 小时", n = every),
                                move |d| d.every == every,
                                move |d| d.every = every,
                            )
                        }),
                    ),
                )
            }))
            .child(when(is(&[Cadence::Once]), move || {
                Self::editor_row(
                    "日期时间",
                    self.draft_input(
                        "日期时间",
                        |d| d.at.clone(),
                        |d, text| d.at = text,
                    )
                    .w(px(200.0)),
                )
            }))
    }

    /// The editor dialog.
    pub(crate) fn schedule_editor(self) -> impl IntoElement {
        let routines = self.routines;
        let editor = routines.editor;
        let close = move || editor.set(None);
        let new_chat = move || {
            editor.with(|d| d.as_ref().is_some_and(|d| d.chat.is_none()))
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
                    .w(px(680.0))
                    // A definite height: the scrolling body fills it, and
                    // under a mere max height it would shrink to nothing.
                    .h(px(600.0))
                    .rounded(px(14.0))
                    .border_1()
                    .border_color(move || theme().border)
                    .bg(token("surface"))
                    .shadow_2xl()
                    .label(t!("定时编辑对话框"))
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
                                        t!("编辑定时")
                                    } else {
                                        t!("新建定时")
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
                                .child(
                                    self.draft_input(
                                        "标题（可空，空就用指令的第一行）",
                                        |d| d.title.clone(),
                                        |d, text| d.title = text,
                                    )
                                    .w_full(),
                                )
                                .child(
                                    self.draft_input(
                                        "指令",
                                        |d| d.text.clone(),
                                        |d, text| d.text = text,
                                    )
                                    .w_full()
                                    .multiline(true)
                                    .min_h(px(96.0)),
                                )
                                .child(when(new_chat, move || {
                                    self.editor_target()
                                }))
                                .child(self.editor_when()),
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
                                    routines.notice.get().unwrap_or_else(|| {
                                        editor.with(|d| {
                                            d.as_ref()
                                                .map(|d| {
                                                    d.preview(self.now.get())
                                                })
                                                .unwrap_or_default()
                                        })
                                    })
                                })
                                .flex_1()
                                .text_size(px(SMALL))
                                .text_color(token("text-muted")),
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
                                move || self.save_schedule(),
                            )),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use helm_protocol::schedule::{
        ClockTime, Schedule, ScheduleSpec, ScheduleTarget, Weekday,
    };

    use super::ScheduleDraft;

    /// A schedule of `spec` and `target`.
    fn schedule(spec: ScheduleSpec, target: ScheduleTarget) -> Schedule {
        Schedule::builder()
            .title("t".to_owned())
            .spec(spec)
            .target(target)
            .created_at(0)
            .updated_at(0)
            .build()
    }

    // Error paths speak through `t!`, which needs the UI runtime: the
    // headless overview test covers them.
    #[test]
    fn a_draft_reads_back_the_schedule_it_was_made_from() {
        let time = ClockTime::new(17, 30).expect("a time");
        let new_chat = ScheduleTarget::NewChat {
            agent_id: "codex-acp".into(),
            project_id: None,
            text: "写周报".into(),
            options: serde_json::json!({ "mode": "plan" }),
        };
        let message = ScheduleTarget::Message {
            conversation_id: helm_protocol::model::ConversationId("c".into()),
            text: "later".into(),
        };
        for (spec, target) in [
            (
                ScheduleSpec::Weekly {
                    days: vec![Weekday::Friday, Weekday::Monday],
                    time,
                },
                new_chat.clone(),
            ),
            (ScheduleSpec::Weekdays { time }, new_chat.clone()),
            (ScheduleSpec::Hourly { every: 6 }, new_chat.clone()),
            (ScheduleSpec::Manual, new_chat),
            // Whole minutes: the draft writes times to the minute.
            (
                ScheduleSpec::Once {
                    at: 1_900_000_000_000 - 1_900_000_000_000 % 60_000,
                },
                message,
            ),
        ] {
            let draft =
                ScheduleDraft::from(&schedule(spec.clone(), target.clone()));
            assert_eq!(draft.spec(), Ok(spec));
            assert_eq!(draft.target(), Ok(target));
        }
    }
}
