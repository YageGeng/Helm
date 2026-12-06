//! The schedules page (侧栏「定时」): every schedule with its plan and
//! latest run, its run history, and the editor and "send later" dialogs
//! (`docs/specs/M5-overview-schedules.md` §5).

mod editor;
mod later;
mod time;

use helm_protocol::core::{
    DeleteSchedule, ListScheduleRuns, ListSchedules, MarkScheduleSeen,
    RunSchedule, UpdateSchedule,
};
use helm_protocol::model::ConversationId;
use helm_protocol::schedule::{
    RunStatus, Schedule, ScheduleId, ScheduleRun, ScheduleSpec, ScheduleTarget,
};
use nsh_base::theme;
use nsh_core::notifications::Notification;
use nsh_core::prelude::*;
use nsh_core::t;
use typed_builder::TypedBuilder;

use crate::ui::{self, Tone};
use crate::{BODY, Icon, Route, SMALL, Titled, Workspace, token};

pub(crate) use self::editor::ScheduleDraft;
pub(crate) use self::later::LaterDraft;
use self::time::Plan;
pub(crate) use self::time::{LocalTime, When};

/// Runs shown when a schedule is opened.
const HISTORY: u32 = 20;

/// What the schedules page holds.
#[derive(Clone, Copy, TypedBuilder)]
pub(crate) struct Routines {
    /// Every schedule, newest first.
    #[builder(default = signal(Vec::new()))]
    pub(crate) schedules: Signal<Vec<Schedule>>,
    /// The schedule whose history is open.
    #[builder(default = signal(None))]
    expanded: Signal<Option<ScheduleId>>,
    /// The open schedule's latest runs.
    #[builder(default = signal(Vec::new()))]
    history: Signal<Vec<ScheduleRun>>,
    /// The schedule being written, while the editor is open.
    #[builder(default = signal(None))]
    editor: Signal<Option<ScheduleDraft>>,
    /// The message being scheduled, while "send later" is open.
    #[builder(default = signal(None))]
    pub(crate) later: Signal<Option<LaterDraft>>,
    /// Why the last request failed.
    #[builder(default = signal(None))]
    notice: Signal<Option<String>>,
}

impl Workspace {
    /// Loads every schedule once connected.
    pub(crate) async fn load_schedules(self) {
        let Some(client) = self.client() else {
            return;
        };
        match client.call(ListSchedules {}).await {
            Ok(schedules) => {
                tracing::info!("loaded {} schedules", schedules.len());
                self.routines.schedules.set(schedules);
            }
            Err(error) => {
                tracing::warn!("loading schedules failed: {}", error);
            }
        }
    }

    /// Takes a changed schedule in, telling the user of a new failed run
    /// and reading the open history again when it ran.
    pub(crate) fn schedule_changed(self, schedule: Schedule) {
        let routines = self.routines;
        let held_run = routines.schedules.with_untracked(|all| {
            all.iter()
                .find(|held| held.id == schedule.id)
                .map(|held| held.last_run.as_ref().map(|run| run.id.clone()))
        });
        let new_run = schedule.last_run.as_ref().filter(|run| {
            held_run
                .as_ref()
                .is_none_or(|held| held.as_ref() != Some(&run.id))
        });
        if let Some(run) = new_run {
            if run.status == RunStatus::Failed {
                self.notify_failed(&schedule);
            }
            if routines.expanded.get_untracked().as_ref() == Some(&schedule.id)
            {
                self.load_history(schedule.id.clone());
            }
        }
        routines.schedules.update(|all| {
            match all.iter_mut().find(|held| held.id == schedule.id) {
                Some(held) => *held = schedule,
                None => all.insert(0, schedule),
            }
        });
    }

    /// Drops a deleted schedule.
    pub(crate) fn schedule_removed(self, id: &ScheduleId) {
        self.routines
            .schedules
            .update(|all| all.retain(|held| &held.id != id));
    }

    /// A system notification that `schedule`'s run failed.
    fn notify_failed(self, schedule: &Schedule) {
        let notification = Notification::new(
            schedule.id.0.clone(),
            t!("定时运行失败"),
            schedule.title.clone(),
        );
        let id = schedule.id.clone();
        self.task(async move {
            let shown = show_notification(notification).await;
            tracing::info!("failure of schedule {} told: {}", id, shown);
        });
    }

    /// Schedules whose latest run failed and was not looked at.
    pub(crate) fn failed_schedules(self) -> Vec<Schedule> {
        self.routines.schedules.with(|all| {
            all.iter()
                .filter(|s| {
                    s.last_run.as_ref().is_some_and(|run| {
                        run.status == RunStatus::Failed && !run.seen
                    })
                })
                .cloned()
                .collect()
        })
    }

    /// Schedules due in the next 24 hours, soonest first.
    pub(crate) fn schedules_due_soon(self) -> Vec<Schedule> {
        let until = self.now.get() + 24 * 3_600_000;
        let mut due: Vec<Schedule> = self.routines.schedules.with(|all| {
            all.iter()
                .filter(|s| {
                    s.enabled && s.next_run_at.is_some_and(|at| at <= until)
                })
                .cloned()
                .collect()
        });
        due.sort_by_key(|s| s.next_run_at);
        due
    }

    /// Message schedules waiting to write to `id`, soonest first.
    pub(crate) fn scheduled_for(self, id: &ConversationId) -> Vec<Schedule> {
        let mut waiting: Vec<Schedule> = self.routines.schedules.with(|all| {
            all.iter()
                .filter(|s| {
                    s.enabled
                        && s.next_run_at.is_some()
                        && matches!(&s.target, ScheduleTarget::Message { conversation_id, .. } if conversation_id == id)
                })
                .cloned()
                .collect()
        });
        waiting.sort_by_key(|s| s.next_run_at);
        waiting
    }

    /// Opens the schedules page with `id`'s history shown.
    pub(crate) fn open_schedule(self, id: ScheduleId) {
        self.route.set(Route::Routines);
        if self.routines.expanded.get_untracked().as_ref() != Some(&id) {
            self.toggle_history(id);
        }
    }

    /// Reads `id`'s latest runs into the history.
    fn load_history(self, id: ScheduleId) {
        let routines = self.routines;
        self.request(
            ListScheduleRuns {
                id,
                before: None,
                limit: HISTORY,
            },
            routines.notice,
            move |_, runs| routines.history.set(runs),
        );
    }

    /// Opens or closes `id`'s history; opening marks its runs seen.
    fn toggle_history(self, id: ScheduleId) {
        let routines = self.routines;
        if routines.expanded.get_untracked().as_ref() == Some(&id) {
            routines.expanded.set(None);
            return;
        }
        routines.expanded.set(Some(id.clone()));
        routines.history.set(Vec::new());
        self.load_history(id.clone());
        let unseen = routines.schedules.with_untracked(|all| {
            all.iter().any(|s| {
                s.id == id && s.last_run.as_ref().is_some_and(|run| !run.seen)
            })
        });
        if unseen {
            self.request(MarkScheduleSeen { id }, routines.notice, |_, _| {});
        }
    }

    /// What a schedule does, in words: the agent and project of a new
    /// chat, or the chat a message goes to.
    fn target_said(self, target: &ScheduleTarget) -> String {
        match target {
            ScheduleTarget::NewChat {
                agent_id,
                project_id,
                ..
            } => {
                let project = project_id.as_ref().and_then(|id| {
                    self.projects.with(|all| {
                        all.iter().find(|p| &p.id == id).map(|p| p.name.clone())
                    })
                });
                match project {
                    Some(project) => {
                        format!("{} · {project}", self.agent_called(agent_id))
                    }
                    None => self.agent_called(agent_id),
                }
            }
            ScheduleTarget::Message {
                conversation_id, ..
            } => {
                let title = self.conversations.with(|all| {
                    all.iter()
                        .find(|c| &c.id == conversation_id)
                        .map(Titled::shown_title)
                });
                t!(
                    "发给「%{title}」",
                    title = title.unwrap_or_else(|| t!("已删除的会话"))
                )
            }
        }
    }

    /// The line under a schedule's title: plan, target and next run.
    fn schedule_said(self, schedule: &Schedule) -> String {
        let mut said = format!(
            "{} · {}",
            Plan(&schedule.spec, self.now.get()),
            self.target_said(&schedule.target)
        );
        if let Some(next) = schedule.next_run_at.filter(|_| schedule.enabled) {
            said.push_str(&t!(
                " · 下次 %{at}",
                at = When(next, self.now.get())
            ));
        }
        said
    }

    /// The schedules page.
    pub(crate) fn routines_page(self) -> impl IntoElement {
        let routines = self.routines;
        view()
            .flex_1()
            .px(px(24.0))
            .pt(px(20.0))
            .gap(px(16.0))
            .child(ui::page_header(
                t!("定时"),
                t!("按时开始会话，或预约发送消息"),
                ui::button(
                    t!("新建定时"),
                    Some(Icon::Plus),
                    Tone::Primary,
                    move || self.open_editor(ScheduleDraft::builder().build()),
                ),
            ))
            .child(when(
                move || {
                    routines.notice.with(Option::is_some)
                        && routines.editor.with(Option::is_none)
                },
                move || {
                    ui::empty_note(move || {
                        routines.notice.get().unwrap_or_default()
                    })
                },
            ))
            .child(
                scroll().flex_1().child(
                    view()
                        .pb(px(24.0))
                        .gap(px(16.0))
                        .child(self.schedule_group(false))
                        .child(self.schedule_group(true)),
                ),
            )
            .child(when(
                move || routines.editor.with(Option::is_some),
                move || self.schedule_editor(),
            ))
    }

    /// The repeating schedules, or the one-off ones.
    fn schedule_group(self, once: bool) -> impl IntoElement {
        let listed = move || {
            self.routines.schedules.with(|all| {
                all.iter()
                    .filter(|s| {
                        matches!(s.spec, ScheduleSpec::Once { .. }) == once
                    })
                    .cloned()
                    .collect::<Vec<_>>()
            })
        };
        let (heading, empty) = if once {
            (t!("预约"), t!("没有预约"))
        } else {
            (t!("周期"), t!("没有周期定时"))
        };
        ui::card_section(
            heading,
            view()
                .child(when(
                    move || listed().is_empty(),
                    move || ui::empty_note(empty.clone()),
                ))
                .child(each(
                    listed,
                    |schedule| schedule.id.clone(),
                    move |schedule, _| self.schedule_row(schedule),
                )),
        )
    }

    /// One schedule: title and state, its plan, an unseen failure, the
    /// pause, run, edit and delete buttons, and its history when open.
    fn schedule_row(self, schedule: ReadSignal<Schedule>) -> impl IntoElement {
        let routines = self.routines;
        let id = schedule.with_untracked(|s| s.id.clone());
        let (toggled, run, edited, deleted, opened) =
            (id.clone(), id.clone(), id.clone(), id.clone(), id.clone());
        // Each button names its schedule, so a reader knows which it is.
        let named = move |action: &'static str| {
            move || {
                SharedString::from(t!(
                    "%{action}：%{title}",
                    action = t!(action),
                    title = schedule.with(|s| s.title.clone())
                ))
            }
        };
        // A one-off that has run, or whose time passed while paused.
        let done = move || {
            schedule.with(|s| {
                matches!(s.spec, ScheduleSpec::Once { .. })
                    && s.enabled
                    && s.next_run_at.is_none()
            })
        };
        let failure = move || {
            schedule.with(|s| {
                s.last_run
                    .as_ref()
                    .filter(|run| run.status == RunStatus::Failed && !run.seen)
                    .map(|run| run.error.clone().unwrap_or_default())
            })
        };
        view()
            .py(px(8.0))
            .gap(px(4.0))
            .border_b_1()
            .border_b_color(move || theme().border)
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        view()
                            .flex_1()
                            .gap(px(2.0))
                            .label(move || {
                                SharedString::from(t!(
                                    "运行记录：%{title}",
                                    title = schedule.with(|s| s.title.clone())
                                ))
                            })
                            .on_press(move || {
                                self.toggle_history(opened.clone())
                            })
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(
                                        text(move || {
                                            schedule.with(|s| s.title.clone())
                                        })
                                        .text_size(px(BODY))
                                        .font_weight(FontWeight::MEDIUM)
                                        .truncate(),
                                    )
                                    .child(ui::tag(move || {
                                        SharedString::from(schedule.with(|s| {
                                            match (&s.spec, s.enabled) {
                                                _ if done() => t!("已完成"),
                                                (_, false) => t!("已暂停"),
                                                (
                                                    ScheduleSpec::Manual,
                                                    true,
                                                ) => {
                                                    t!("只手动")
                                                }
                                                _ => t!("已启用"),
                                            }
                                        }))
                                    })),
                            )
                            .child(
                                text(move || {
                                    schedule.with(|s| self.schedule_said(s))
                                })
                                .text_size(px(SMALL))
                                .text_color(token("text-muted"))
                                .truncate(),
                            ),
                    )
                    // A finished one-off has nothing left to pause.
                    .child(when(
                        move || !done(),
                        move || {
                            let toggled = toggled.clone();
                            ui::button(
                                move || {
                                    SharedString::from(
                                        if schedule.with(|s| s.enabled) {
                                            t!("暂停")
                                        } else {
                                            t!("启用")
                                        },
                                    )
                                },
                                None,
                                Tone::Ghost,
                                move || {
                                    let enabled =
                                        !schedule.with_untracked(|s| s.enabled);
                                    self.request(
                                        UpdateSchedule::builder()
                                            .id(toggled.clone())
                                            .enabled(enabled)
                                            .build(),
                                        routines.notice,
                                        |workspace, changed| {
                                            workspace.schedule_changed(changed)
                                        },
                                    );
                                },
                            )
                            .label(move || {
                                let action = if schedule.with(|s| s.enabled) {
                                    "暂停"
                                } else {
                                    "启用"
                                };
                                named(action)()
                            })
                        },
                    ))
                    .child(
                        ui::tool(
                            Icon::Play,
                            t!("立即运行"),
                            28.0,
                            move || {
                                self.request(
                                    RunSchedule { id: run.clone() },
                                    routines.notice,
                                    |_, _| {},
                                );
                            },
                        )
                        .label(named("立即运行")),
                    )
                    .child(
                        ui::tool(Icon::Pencil, t!("编辑"), 28.0, move || {
                            let held =
                                self.routines.schedules.with_untracked(|all| {
                                    all.iter()
                                        .find(|s| s.id == edited)
                                        .map(ScheduleDraft::from)
                                });
                            if let Some(draft) = held {
                                self.open_editor(draft);
                            }
                        })
                        .label(named("编辑")),
                    )
                    .child(
                        ui::tool(Icon::Trash, t!("删除"), 28.0, move || {
                            self.request(
                                DeleteSchedule {
                                    id: deleted.clone(),
                                },
                                routines.notice,
                                |_, _| {},
                            );
                        })
                        .label(named("删除")),
                    ),
            )
            .child(when(
                move || failure().is_some(),
                move || {
                    text(move || {
                        t!(
                            "上次运行失败：%{error}",
                            error = failure().unwrap_or_default()
                        )
                    })
                    .text_size(px(SMALL))
                    .text_color(move || theme().destructive)
                },
            ))
            .child(when(
                move || {
                    routines.expanded.with(|open| open.as_ref() == Some(&id))
                },
                move || self.run_history(),
            ))
    }

    /// The open schedule's latest runs: when, how, and its chat.
    fn run_history(self) -> impl IntoElement {
        let history = self.routines.history;
        view()
            .pl(px(12.0))
            .pt(px(4.0))
            .gap(px(2.0))
            .child(when(
                move || history.with(Vec::is_empty),
                || ui::empty_note(t!("还没有运行过")),
            ))
            .child(each(
                move || history.get(),
                |run| run.id.clone(),
                move |run, _| {
                    let run = run.get_untracked();
                    let started_at = run.started_at;
                    let status = match run.status {
                        RunStatus::Started => t!("已开始"),
                        RunStatus::Failed => t!(
                            "失败：%{error}",
                            error = run.error.unwrap_or_default()
                        ),
                        RunStatus::Skipped => t!("已跳过：上次的会话还没结束"),
                    };
                    view()
                        .min_h(px(28.0))
                        .flex_row()
                        .items_center()
                        .gap(px(12.0))
                        .child(
                            text(move || {
                                When(started_at, self.now.get()).to_string()
                            })
                            .w(px(110.0))
                            .text_size(px(SMALL))
                            .tabular_nums()
                            .text_color(token("text-muted")),
                        )
                        .child(
                            text(status)
                                .flex_1()
                                .text_size(px(SMALL))
                                .truncate(),
                        )
                        .child(when(
                            {
                                let held = run.conversation_id.clone();
                                move || held.is_some()
                            },
                            move || {
                                let chat = run.conversation_id.clone();
                                ui::button(
                                    t!("打开会话"),
                                    None,
                                    Tone::Ghost,
                                    move || {
                                        if let Some(chat) = chat.clone() {
                                            self.open_conversation(chat);
                                        }
                                    },
                                )
                            },
                        ))
                },
            ))
    }
}
