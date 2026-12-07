//! The task board, its new-task form and a task's details
//! (`docs/specs/M3-tasks.md` §3).

use helm_protocol::core::{
    CancelTask, CleanWorktree, CoreMethod, DeleteTask, ListTasks, MoveTask,
    ReopenTask, StartMode, StartTask, SubmitTask,
};
use helm_protocol::model::{NewTask, ProjectId, Task, TaskId, TaskStatus};
use helm_protocol::team::TeamId;
use nsh_base::{input, text_view, theme};
use nsh_core::LineHeight;
use nsh_core::element::{AdaptiveColor, ImageSrc};
use nsh_core::prelude::*;
use nsh_core::t;
use typed_builder::TypedBuilder;

use crate::ui::Boxed;
use crate::ui::{self, Tone};
use crate::{BODY, Icon, Route, SMALL, TITLE_BAR, Workspace, token};

/// What the new-task form holds while it is being filled in.
#[derive(Debug, Clone, Default, PartialEq, TypedBuilder)]
pub(crate) struct TaskDraft {
    #[builder(default)]
    title: String,
    #[builder(default)]
    body: String,
    #[builder(default)]
    project_id: Option<ProjectId>,
    #[builder(default)]
    agent_id: Option<String>,
    #[builder(default)]
    depends_on: Vec<TaskId>,
    /// The team that carries it out instead of one agent.
    #[builder(default)]
    team_id: Option<TeamId>,
}

/// Something the user can do to a task, offered by its status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskAction {
    StartPlan,
    StartDirect,
    OpenChat,
    Submit,
    Accept,
    MarkDone,
    Cancel,
    Reopen,
    Clean,
    Delete,
}

impl TaskAction {
    /// Its button's icon, for the steps that move the task on.
    fn icon(self) -> Option<Icon> {
        match self {
            Self::StartPlan | Self::StartDirect => Some(Icon::Play),
            Self::Accept | Self::MarkDone => Some(Icon::Check),
            Self::OpenChat => Some(Icon::Chat),
            Self::Delete => Some(Icon::Trash),
            _ => None,
        }
    }

    /// Its button text.
    fn label(self) -> String {
        match self {
            Self::StartPlan => t!("开始"),
            Self::StartDirect => t!("直接执行"),
            Self::OpenChat => t!("打开对话"),
            Self::Submit => t!("提交验收"),
            Self::Accept => t!("验收通过"),
            Self::MarkDone => t!("标记完成"),
            Self::Cancel => t!("取消任务"),
            Self::Reopen => t!("重开"),
            Self::Clean => t!("清理 worktree"),
            Self::Delete => t!("删除"),
        }
    }

    /// The one action a board card offers.
    fn card(status: TaskStatus) -> Self {
        match status {
            TaskStatus::Pending => Self::StartPlan,
            TaskStatus::Running => Self::Submit,
            TaskStatus::Review => Self::Accept,
            TaskStatus::Done | TaskStatus::Abandoned => Self::Reopen,
        }
    }

    /// Everything the details page offers for `status`, its main step
    /// first.
    fn offered(status: TaskStatus) -> &'static [Self] {
        match status {
            TaskStatus::Pending => &[
                Self::StartPlan,
                Self::StartDirect,
                Self::MarkDone,
                Self::Cancel,
                Self::Delete,
            ],
            TaskStatus::Running => {
                &[Self::Submit, Self::OpenChat, Self::MarkDone, Self::Cancel]
            }
            TaskStatus::Review => &[Self::Accept, Self::OpenChat, Self::Cancel],
            TaskStatus::Done | TaskStatus::Abandoned => {
                &[Self::Reopen, Self::OpenChat, Self::Clean, Self::Delete]
            }
        }
    }

    /// Does it to `task`; the core's answer comes back as `task.changed`.
    fn run(self, workspace: Workspace, task: &Task) {
        let id = task.id.clone();
        match self {
            Self::StartPlan | Self::StartDirect => {
                let mode = if self == Self::StartPlan {
                    StartMode::Plan
                } else {
                    StartMode::Direct
                };
                workspace.act(StartTask { id, mode }, |_, _| {});
            }
            Self::OpenChat => {
                if let Some(conversation_id) = task.conversation_id.clone() {
                    workspace.open_conversation(conversation_id);
                }
            }
            Self::Submit => workspace.act(SubmitTask { id }, |_, _| {}),
            Self::Accept | Self::MarkDone => workspace.act(
                MoveTask {
                    id,
                    status: TaskStatus::Done,
                },
                |_, _| {},
            ),
            Self::Cancel => workspace.act(CancelTask { id }, |_, _| {}),
            Self::Reopen => workspace.act(ReopenTask { id }, |_, _| {}),
            Self::Clean => {
                workspace.act(CleanWorktree { task_id: id }, |workspace, _| {
                    workspace
                        .task_notice
                        .set(Some(t!("worktree 已清理，分支保留").to_owned()));
                })
            }
            Self::Delete => workspace.act(DeleteTask { id }, |workspace, _| {
                workspace.route.set(Route::Tasks);
            }),
        }
    }
}

/// A status's 16px mark in its color (Antumi `StatusIcon`); the running
/// one turns.
fn status_icon(status: TaskStatus) -> AnyElement {
    let markup = match status {
        TaskStatus::Pending => include_str!("../icons/status-pending.svg"),
        TaskStatus::Running => include_str!("../icons/status-running.svg"),
        TaskStatus::Review => include_str!("../icons/status-review.svg"),
        TaskStatus::Done => include_str!("../icons/status-done.svg"),
        TaskStatus::Abandoned => include_str!("../icons/status-abandoned.svg"),
    };
    let icon = svg(ImageSrc::svg_markup(markup))
        .w(px(16.0))
        .h(px(16.0))
        .flex_shrink_0();
    let icon = if status == TaskStatus::Running {
        icon.animate_spin()
    } else {
        icon
    };
    view()
        .text_color(token(status_token(status)))
        .child(icon)
        .into_element()
}

/// The theme token tinting a status.
fn status_token(status: TaskStatus) -> &'static str {
    match status {
        TaskStatus::Pending => "status-pending",
        TaskStatus::Running => "status-running",
        TaskStatus::Review => "warning",
        TaskStatus::Done => "status-done",
        TaskStatus::Abandoned => "text-3",
    }
}

impl Workspace {
    /// Loads every task once connected.
    pub(crate) async fn load_tasks(self) {
        let Some(client) = self.client() else {
            return;
        };
        match client.call(ListTasks::default()).await {
            Ok(tasks) => {
                tracing::info!("loaded {} tasks", tasks.len());
                self.tasks.set(tasks);
            }
            Err(error) => tracing::warn!("loading tasks failed: {}", error),
        }
    }

    /// Takes a changed task in, newest first.
    pub(crate) fn task_changed(self, task: Task) {
        self.tasks.update(|tasks| {
            tasks.retain(|held| held.id != task.id);
            tasks.insert(0, task);
        });
    }

    /// Drops a deleted task.
    pub(crate) fn task_deleted(self, id: &TaskId) {
        self.tasks
            .update(|tasks| tasks.retain(|held| &held.id != id));
    }

    /// Sends `request`; a refusal is shown on the task pages, a success
    /// goes to `done`.
    fn act<M>(self, request: M, done: impl FnOnce(Self, M::Result) + 'static)
    where
        M: CoreMethod + 'static,
        M::Result: 'static,
    {
        self.task_notice.set(None);
        self.request(request, self.task_notice, done);
    }

    /// The name of agent `id`, or the id when it is unknown.
    pub(crate) fn agent_called(self, id: &str) -> String {
        self.agents.with(|agents| {
            agents
                .iter()
                .find(|agent| agent.id == id)
                .map_or_else(|| id.to_owned(), |agent| agent.name.clone())
        })
    }

    /// The name of project `id`.
    pub(crate) fn project_name(self, id: &ProjectId) -> String {
        self.projects.with(|projects| {
            projects
                .iter()
                .find(|project| &project.id == id)
                .map(|project| project.name.clone())
                .unwrap_or_default()
        })
    }

    /// The refusal or result of the last task action, if any.
    fn task_notice_line(self) -> impl IntoElement {
        when(
            move || self.task_notice.with(Option::is_some),
            move || {
                view()
                    .px(px(12.0))
                    .py(px(6.0))
                    .rounded(px(6.0))
                    .bg(token("fill"))
                    .child(
                        text(move || {
                            self.task_notice.get().unwrap_or_default()
                        })
                        .text_size(px(SMALL))
                        .text_color(token("warning"))
                        .label(t!("任务提示")),
                    )
            },
        )
    }

    /// Opens the new-task dialog with the draft as it was left: only a
    /// created task empties it.
    pub(crate) fn open_task_form(self) {
        self.task_notice.set(None);
        let agent_id = self.default_agent();
        // With one project there is nothing to choose.
        let only = self.projects.with_untracked(|projects| {
            match projects.as_slice() {
                [project] => Some(project.id.clone()),
                _ => None,
            }
        });
        self.task_draft.update(|draft| {
            if draft.agent_id.is_none() {
                draft.agent_id = agent_id;
            }
            if draft.project_id.is_none() {
                draft.project_id = only;
            }
        });
        self.task_form_open.set(true);
    }

    /// Clears the task notice whenever the page changes, so a refusal is
    /// not shown on another task.
    pub(crate) fn watch_board(self) {
        effect(move || {
            self.route.with(|_| ());
            self.task_notice.set(None);
        });
    }

    /// The board: its toolbar, one tinted column per status, and the
    /// new-task dialog over it when open.
    pub(crate) fn board_page(self) -> impl IntoElement {
        view()
            .flex_1()
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .px(px(20.0))
                    .pt(px(16.0))
                    .pb(px(12.0))
                    .child(
                        text(t!("任务"))
                            .mr(px(8.0))
                            .text_size(px(18.0))
                            .font_weight(FontWeight::SEMIBOLD),
                    )
                    .child(
                        text(move || {
                            t!("%{n} 个任务", n = self.tasks.with(Vec::len))
                        })
                        .text_size(px(SMALL))
                        .text_color(token("text-3")),
                    )
                    .child(view().flex_1())
                    .child(
                        ui::button(
                            t!("已取消"),
                            None,
                            Tone::Plain,
                            move || self.show_abandoned.update(|on| *on = !*on),
                        )
                        .bg(move || {
                            if self.show_abandoned.get() {
                                token("fill-2")()
                            } else {
                                AdaptiveColor::TRANSPARENT
                            }
                        })
                        .label(t!("显示已取消")),
                    )
                    .child(ui::button(
                        t!("新建任务"),
                        Some(Icon::Plus),
                        Tone::Primary,
                        move || self.open_task_form(),
                    )),
            )
            .child(view().px(px(20.0)).child(when(
                move || !self.task_form_open.get(),
                move || self.task_notice_line(),
            )))
            .child(
                scroll().horizontal().flex_1().child(
                    view()
                        .flex_row()
                        .gap(px(12.0))
                        .px(px(20.0))
                        .pt(px(4.0))
                        .pb(px(20.0))
                        .child(TaskStatus::ALL.map(|status| {
                            when(
                                move || {
                                    status != TaskStatus::Abandoned
                                        || self.show_abandoned.get()
                                },
                                move || self.board_column(status),
                            )
                        })),
                ),
            )
            .child(when(
                move || self.task_form_open.get(),
                move || self.task_dialog(),
            ))
    }

    /// One status's column, washed in the status's color.
    fn board_column(self, status: TaskStatus) -> impl IntoElement {
        // Filtered once per change of the tasks, shared by the count, the
        // cards and the empty mark.
        let column = computed(move || {
            self.tasks.with(|tasks| {
                tasks
                    .iter()
                    .filter(|task| task.status == status)
                    .cloned()
                    .collect::<Vec<_>>()
            })
        });
        let count = move || column.with(Vec::len);
        let tint = status_token(status);
        view()
            // Narrower than Antumi's 240 so the four columns fit beside the
            // sidebar at 1280 points; wider boards still scroll.
            .min_w(px(200.0))
            .max_w(px(400.0))
            .flex_1()
            .rounded(px(12.0))
            .bg(move || token(tint)().opacity(0.07))
            .label(t!("%{status}列", status = t!(status.label())))
            .child(
                view()
                    .h(px(40.0))
                    .px(px(12.0))
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .label(move || {
                        format!("{} · {}", t!(status.label()), count())
                    })
                    .child(status_icon(status))
                    .child(
                        text(t!(status.label()))
                            .text_size(px(SMALL))
                            .font_weight(FontWeight::SEMIBOLD),
                    )
                    .child(
                        text(move || count().to_string())
                            .text_size(px(SMALL))
                            .text_color(token("text-3")),
                    ),
            )
            .child(
                scroll().flex_1().child(
                    view()
                        .px(px(8.0))
                        .pb(px(8.0))
                        .gap(px(8.0))
                        .child(each(
                            move || column.get(),
                            |task| task.id.clone(),
                            move |task, _| self.task_card(task),
                        ))
                        .child(when(
                            move || count() == 0,
                            move || {
                                // The first column offers the first step.
                                let pending = status == TaskStatus::Pending;
                                let empty = view()
                                    .h(px(64.0))
                                    .flex_row()
                                    .items_center()
                                    .justify_center()
                                    .gap(px(6.0))
                                    .rounded(px(12.0))
                                    .border_1()
                                    .border_dashed()
                                    .border_color(token("border-2"))
                                    .text_color(token("text-3"));
                                if !pending {
                                    return empty.child(
                                        text(t!("暂无")).text_size(px(SMALL)),
                                    );
                                }
                                empty
                                    .hover(|s| {
                                        s.bg(token("surface"))
                                            .text_color(move || theme().primary)
                                    })
                                    .label(t!("新建第一个任务"))
                                    .on_press(move || self.open_task_form())
                                    .child(Icon::Plus.sized(14.0))
                                    .child(
                                        text(t!("新建任务"))
                                            .text_size(px(13.0)),
                                    )
                            },
                        )),
                ),
            )
    }

    /// One task on the board: title, tags, who and where, one action.
    fn task_card(self, task: ReadSignal<Task>) -> impl IntoElement {
        let id = task.with_untracked(|task| task.id.clone());
        view()
            .p(px(12.0))
            .gap(px(8.0))
            .rounded(px(12.0))
            .border_1()
            .border_color(move || theme().border)
            .bg(token("surface"))
            .shadow_xs()
            .hover(|s| s.border_color(token("border-2")))
            .label(move || {
                task.with(|task| t!("任务：%{title}", title = task.title))
            })
            .on_press(move || self.route.set(Route::Task(id.clone())))
            .child(
                text(move || task.with(|task| task.title.clone()))
                    .text_size(px(BODY))
                    .font_weight(FontWeight::MEDIUM)
                    .number_of_lines(2u32),
            )
            .child(when(
                move || task.with(|task| !task.depends_on.is_empty()),
                move || {
                    view().flex_row().gap(px(4.0)).child(ui::tag(move || {
                        SharedString::from(task.with(|task| {
                            t!("依赖 %{n}", n = task.depends_on.len())
                        }))
                    }))
                },
            ))
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        text(move || {
                            task.with(|task| {
                                format!(
                                    "{} · {}",
                                    self.agent_called(&task.agent_id),
                                    self.project_name(&task.project_id)
                                )
                            })
                        })
                        .text_size(px(SMALL))
                        .text_color(token("text-muted"))
                        .truncate()
                        .flex_1(),
                    )
                    .child(
                        text(move || {
                            let elapsed = self.now.get()
                                - task.with(|task| task.updated_at);
                            crate::listing::Ago(elapsed.max(0)).to_string()
                        })
                        .text_size(px(SMALL))
                        .text_color(token("text-3")),
                    ),
            )
            .child(
                view().flex_row().child(
                    ui::button(
                        move || {
                            SharedString::from(task.with(|task| {
                                TaskAction::card(task.status).label()
                            }))
                        },
                        None,
                        Tone::Plain,
                        move || {
                            let task = task.get_untracked();
                            TaskAction::card(task.status).run(self, &task);
                        },
                    )
                    .h(px(26.0))
                    .label(move || {
                        task.with(|task| {
                            format!(
                                "{} {}",
                                TaskAction::card(task.status).label(),
                                task.title
                            )
                        })
                    }),
                ),
            )
    }

    /// The new-task dialog (Antumi `NewTaskDialog`): a borderless title
    /// and details over pill pickers for the project, the executor and
    /// the dependencies, and the create button.
    fn task_dialog(self) -> impl IntoElement {
        let draft = self.task_draft;
        let close = move || self.task_form_open.set(false);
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
                    .w(px(840.0))
                    .h(px(520.0))
                    .rounded(px(14.0))
                    .border_1()
                    .border_color(move || theme().border)
                    .bg(token("surface"))
                    .shadow_2xl()
                    .label(t!("新建任务对话框"))
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap(px(12.0))
                            .px(px(28.0))
                            .pt(px(20.0))
                            .pb(px(8.0))
                            .child(
                                text("Helm")
                                    .text_size(px(BODY))
                                    .text_color(token("text-muted")),
                            )
                            .child(
                                text("›")
                                    .text_size(px(20.0))
                                    .text_color(token("text-3")),
                            )
                            .child(
                                text(t!("新建任务"))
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
                                .px(px(28.0))
                                .pt(px(12.0))
                                .gap(px(12.0))
                                .child(
                                    input()
                                        .w_full()
                                        .placeholder(t!("任务标题"))
                                        .label(t!("任务标题"))
                                        .text_size(px(24.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .value(move || {
                                            draft.with(|d| d.title.clone())
                                        })
                                        .on_change(move |text: &str| {
                                            draft.update(|d| {
                                                d.title = text.to_owned()
                                            })
                                        }),
                                )
                                .child(
                                    input()
                                        .w_full()
                                        .multiline(true)
                                        .min_h(px(120.0))
                                        .boxed()
                                        .placeholder(t!(
                                            "添加详情...（支持 Markdown）"
                                        ))
                                        .label(t!("任务详情"))
                                        .text_size(px(15.0))
                                        .value(move || {
                                            draft.with(|d| d.body.clone())
                                        })
                                        .on_change(move |text: &str| {
                                            draft.update(|d| {
                                                d.body = text.to_owned()
                                            })
                                        }),
                                ),
                        ),
                    )
                    .child(
                        view()
                            .mx(px(28.0))
                            .mb(px(16.0))
                            .px(px(14.0))
                            .py(px(12.0))
                            .gap(px(10.0))
                            .rounded(px(10.0))
                            .bg(token("fill"))
                            .child(ui::form_row("项目", self.project_choices()))
                            .child(ui::form_row("执行者", self.agent_choices()))
                            .child(ui::form_row("团队", self.team_choices()))
                            .child(ui::form_row(
                                "依赖任务",
                                self.dependency_choices(),
                            )),
                    )
                    .child(
                        view()
                            .min_h(px(64.0))
                            .px(px(24.0))
                            .flex_row()
                            .items_center()
                            .gap(px(12.0))
                            .border_t_1()
                            .border_t_color(move || theme().border)
                            .child(
                                view().flex_1().child(self.task_notice_line()),
                            )
                            .child(ui::button(
                                t!("取消"),
                                None,
                                Tone::Ghost,
                                close,
                            ))
                            .child(
                                ui::button(
                                    t!("创建任务"),
                                    None,
                                    Tone::Primary,
                                    move || self.create_task(),
                                )
                                .h(px(36.0))
                                .px(px(16.0))
                                .label(t!("创建")),
                            ),
                    ),
            )
    }

    /// The project pills of the dialog.
    fn project_choices(self) -> impl IntoElement {
        let draft = self.task_draft;
        each(
            move || self.projects.get(),
            |project| project.id.clone(),
            move |project, _| {
                let project = project.get_untracked();
                let (id, chosen) = (project.id.clone(), project.id);
                ui::chip(
                    project.name,
                    move || {
                        draft.with(|d| d.project_id.as_ref() == Some(&chosen))
                    },
                    move || {
                        draft.update(|d| {
                            d.project_id = Some(id.clone());
                            d.depends_on.clear();
                        })
                    },
                )
            },
        )
    }

    /// The executor pills of the dialog: the installed agents.
    fn agent_choices(self) -> impl IntoElement {
        let draft = self.task_draft;
        each(
            move || {
                self.agents.with(|agents| {
                    agents
                        .iter()
                        .filter(|agent| agent.available)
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
                        draft.with(|d| {
                            d.agent_id.as_deref() == Some(chosen.as_str())
                        })
                    },
                    move || draft.update(|d| d.agent_id = Some(id.clone())),
                )
            },
        )
    }

    /// The team pills of the dialog: a team leads the task with its
    /// members; none, the executor works alone.
    fn team_choices(self) -> impl IntoElement {
        let draft = self.task_draft;
        view()
            .flex_row()
            .flex_wrap()
            .gap(px(8.0))
            .child(ui::chip(
                t!("不用团队"),
                move || draft.with(|d| d.team_id.is_none()),
                move || draft.update(|d| d.team_id = None),
            ))
            .child(each(
                move || self.my_agents.teams.get(),
                |team| team.id.clone(),
                move |team, _| {
                    let team = team.get_untracked();
                    let (id, chosen) = (team.id.clone(), team.id);
                    ui::chip(
                        team.name,
                        move || {
                            draft.with(|d| d.team_id.as_ref() == Some(&chosen))
                        },
                        move || draft.update(|d| d.team_id = Some(id.clone())),
                    )
                },
            ))
    }

    /// The dependency pills of the dialog: the chosen project's tasks.
    fn dependency_choices(self) -> impl IntoElement {
        let draft = self.task_draft;
        each(
            move || {
                let project = draft.with(|d| d.project_id.clone());
                self.tasks.with(|tasks| {
                    tasks
                        .iter()
                        .filter(|task| {
                            Some(&task.project_id) == project.as_ref()
                        })
                        .cloned()
                        .collect::<Vec<_>>()
                })
            },
            |task| task.id.clone(),
            move |task, _| {
                let task = task.get_untracked();
                let (id, chosen) = (task.id.clone(), task.id);
                ui::chip(
                    t!("依赖：%{title}", title = task.title),
                    move || draft.with(|d| d.depends_on.contains(&chosen)),
                    move || {
                        draft.update(|d| {
                            if d.depends_on.contains(&id) {
                                d.depends_on.retain(|dep| dep != &id);
                            } else {
                                d.depends_on.push(id.clone());
                            }
                        })
                    },
                )
            },
        )
    }

    /// Creates the drafted task, or says what is missing.
    fn create_task(self) {
        let draft = self.task_draft.get_untracked();
        let (Some(project_id), Some(agent_id)) =
            (draft.project_id, draft.agent_id)
        else {
            self.task_notice
                .set(Some(t!("请先选择项目和 agent").to_owned()));
            return;
        };
        if draft.title.trim().is_empty() {
            self.task_notice.set(Some(t!("任务需要标题").to_owned()));
            return;
        }
        let new = NewTask::builder()
            .project_id(project_id)
            .title(draft.title.trim())
            .body(draft.body)
            .agent_id(agent_id)
            .depends_on(draft.depends_on)
            .team_id(draft.team_id)
            .build();
        // Closed before sending, so a second press cannot create it twice;
        // a refusal shows on the board and the draft stays for a retry.
        self.task_form_open.set(false);
        self.act(new, |workspace, task| {
            tracing::info!("created task {}", task.id);
            workspace.task_draft.set(TaskDraft::builder().build());
        });
    }

    /// The task the route points at.
    fn open_task(self) -> Option<Task> {
        let Route::Task(id) = self.route.get() else {
            return None;
        };
        self.tasks
            .with(|tasks| tasks.iter().find(|task| task.id == id).cloned())
    }

    /// The title and status of task `id`, for the dependency lists.
    fn task_line(self, id: &TaskId) -> (String, Option<TaskStatus>) {
        self.tasks.with(|tasks| {
            tasks.iter().find(|task| &task.id == id).map_or_else(
                || (t!("（已删除）").to_owned(), None),
                |task| (task.title.clone(), Some(task.status)),
            )
        })
    }

    /// A task's page (Antumi `TaskDetail`): a breadcrumb header, then the
    /// title, actions and details beside a panel of its properties.
    pub(crate) fn task_page(self) -> impl IntoElement {
        // Looked up once per change, shared by every part of the page.
        let open = computed(move || self.open_task());
        // The team run is read again when the task or its start changes.
        let started = computed(move || {
            open.with(|task| {
                task.as_ref()
                    .map(|task| (task.id.clone(), task.conversation_id.clone()))
            })
        });
        effect(move || {
            started.with(|_| ());
            if let Some(task) = open.get_untracked() {
                self.load_team_run(&task);
            }
        });
        let shown = move |read: fn(Workspace, &Task) -> String| {
            move || {
                open.with(|task| {
                    task.as_ref()
                        .map(|task| read(self, task))
                        .unwrap_or_default()
                })
            }
        };
        let prop = |name: &'static str, value: AnyElement| {
            view()
                .gap(px(6.0))
                .child(
                    text(t!(name))
                        .text_size(px(SMALL))
                        .text_color(token("text-muted")),
                )
                .child(value)
        };
        view()
            .flex_1()
            .child(
                view()
                    .h(px(TITLE_BAR))
                    .flex_shrink_0()
                    .px(px(20.0))
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        view()
                            .px(px(4.0))
                            .rounded(px(4.0))
                            .hover(|s| s.bg(token("fill")))
                            .label(t!("返回任务看板"))
                            .on_press(move || self.route.set(Route::Tasks))
                            .child(
                                text(t!("任务"))
                                    .text_size(px(13.0))
                                    .text_color(token("text-muted")),
                            ),
                    )
                    .child(
                        text("/")
                            .text_size(px(13.0))
                            .text_color(token("text-3")),
                    )
                    .child(
                        text(shown(|_, task| {
                            task.id.to_string().chars().take(8).collect()
                        }))
                        .text_size(px(SMALL))
                        .font_family(ui::MONO)
                        .text_color(token("text-muted"))
                        .flex_1(),
                    )
                    .child(self.inspector_toggle()),
            )
            .child(
                scroll().flex_1().child(
                    view()
                        .w_full()
                        .max_w(px(1100.0))
                        .self_center()
                        .px(px(20.0))
                        .pt(px(12.0))
                        .pb(px(32.0))
                        .flex_row()
                        .gap(px(40.0))
                        .child(
                            view()
                                .flex_1()
                                .gap(px(16.0))
                                .child(
                                    text(shown(|_, task| task.title.clone()))
                                        .text_size(px(26.0))
                                        .font_weight(FontWeight::SEMIBOLD),
                                )
                                .child(self.task_actions(open))
                                .child(self.task_notice_line())
                                .child(self.team_run_section())
                                .child(
                                    when(
                                        move || {
                                            open.with(|task| {
                                                task.as_ref().is_some_and(
                                                    |task| {
                                                        !task
                                                            .body
                                                            .trim()
                                                            .is_empty()
                                                    },
                                                )
                                            })
                                        },
                                        move || {
                                            text_view()
                                                .markdown(move || {
                                                    open.with(|task| {
                                                        task.as_ref().map(
                                                            |task| {
                                                                SharedString::from(
                                                                    task.body
                                                                        .clone(),
                                                                )
                                                            },
                                                        )
                                                    })
                                                })
                                                .selectable(true)
                                                .text_size(px(15.0))
                                                .line_height(
                                                    LineHeight::Multiple(1.6),
                                                )
                                        },
                                    )
                                    .otherwise(|| {
                                        ui::empty_note(t!("没有详情"))
                                    }),
                                ),
                        )
                        .child(
                            view()
                                .w(px(260.0))
                                .flex_shrink_0()
                                .gap(px(14.0))
                                .child(
                                    view()
                                        .h(px(30.0))
                                        .px(px(8.0))
                                        .flex_row()
                                        .items_center()
                                        .gap(px(8.0))
                                        .rounded(px(6.0))
                                        .bg(token("fill"))
                                        .child(TaskStatus::ALL.map(|status| {
                                            when(
                                                move || {
                                                    open.with(|task| {
                                                        task.as_ref()
                                                            .map(|task| task.status)
                                                            == Some(status)
                                                    })
                                                },
                                                move || status_icon(status),
                                            )
                                        }))
                                        .child(
                                            text(shown(|_, task| {
                                                t!(task.status.label())
                                            }))
                                            .text_size(px(13.0))
                                            .font_weight(FontWeight::MEDIUM),
                                        ),
                                )
                                .child(prop(
                                    "项目",
                                    text(shown(|ws, task| {
                                        ws.project_name(&task.project_id)
                                    }))
                                    .text_size(px(13.0))
                                    .into_element(),
                                ))
                                .child(prop(
                                    "执行者",
                                    text(shown(|ws, task| {
                                        ws.agent_called(&task.agent_id)
                                    }))
                                    .text_size(px(13.0))
                                    .into_element(),
                                ))
                                .child(when(
                                    move || open.with(|task| task.as_ref().is_some_and(|task| task.team_id.is_some())),
                                    move || {
                                        prop(
                                            "团队",
                                            text(shown(|ws, task| ws.team_name(task)))
                                                .text_size(px(13.0))
                                                .into_element(),
                                        )
                                    },
                                ))
                                .child(prop(
                                    "依赖",
                                    self.dependency_list(open, false)
                                        .into_element(),
                                ))
                                .child(prop(
                                    "被依赖",
                                    self.dependency_list(open, true)
                                        .into_element(),
                                ))
                                .child(
                                    view()
                                        .mt(px(6.0))
                                        .pt(px(12.0))
                                        .border_t_1()
                                        .border_t_color(move || theme().border)
                                        .child(
                                            text(move || {
                                                let created =
                                                    open.with(|task| {
                                                        task.as_ref().map_or(
                                                            0,
                                                            |task| task.created_at,
                                                        )
                                                    });
                                                let elapsed =
                                                    self.now.get() - created;
                                                t!(
                                                    "创建于 %{ago}",
                                                    ago = crate::listing::Ago(
                                                        elapsed.max(0)
                                                    )
                                                )
                                            })
                                            .text_size(px(SMALL))
                                            .text_color(token("text-muted")),
                                        ),
                                ),
                        ),
                ),
            )
    }

    /// The open task's actions: the first is its main step. "Open the
    /// conversation" is left out while the task has none.
    fn task_actions(self, open: Memo<Option<Task>>) -> impl IntoElement {
        view().flex_row().flex_wrap().gap(px(8.0)).child(each(
            move || {
                open.with(|task| {
                    task.as_ref()
                        .map(|task| {
                            TaskAction::offered(task.status)
                                .iter()
                                .copied()
                                .filter(|action| {
                                    *action != TaskAction::OpenChat
                                        || task.conversation_id.is_some()
                                })
                                .enumerate()
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default()
                })
            },
            |(_, action)| action.label(),
            move |entry, _| {
                let (index, action) = entry.get_untracked();
                ui::button(
                    action.label(),
                    action.icon(),
                    if index == 0 {
                        Tone::Primary
                    } else {
                        Tone::Plain
                    },
                    move || {
                        if let Some(task) = open.get_untracked() {
                            action.run(self, &task);
                        }
                    },
                )
                .h(px(32.0))
                .px(px(12.0))
            },
        ))
    }

    /// The open task's dependencies, or with `dependents` the tasks that
    /// wait on it: one line each, with its status.
    fn dependency_list(
        self,
        open: Memo<Option<Task>>,
        dependents: bool,
    ) -> impl IntoElement {
        let ids = move || {
            let Some(open) = open.get() else {
                return Vec::new();
            };
            if dependents {
                self.tasks.with(|tasks| {
                    tasks
                        .iter()
                        .filter(|task| task.depends_on.contains(&open.id))
                        .map(|task| task.id.clone())
                        .collect()
                })
            } else {
                open.depends_on
            }
        };
        view()
            .gap(px(6.0))
            .child(when(
                move || ids().is_empty(),
                || {
                    text(t!("无"))
                        .text_size(px(13.0))
                        .text_color(token("text-3"))
                },
            ))
            .child(each(
                ids,
                |id| id.clone(),
                move |id, _| {
                    // The id is the row's key; its title and status follow
                    // the task as it changes.
                    let id = id.get_untracked();
                    let target = id.clone();
                    let titled = id.clone();
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .rounded(px(4.0))
                        .hover(|s| s.bg(token("fill")))
                        .on_press(move || {
                            self.route.set(Route::Task(target.clone()))
                        })
                        .child(TaskStatus::ALL.map(|status| {
                            let id = id.clone();
                            when(
                                move || self.task_line(&id).1 == Some(status),
                                move || status_icon(status),
                            )
                        }))
                        .child(
                            text(move || self.task_line(&titled).0)
                                .text_size(px(13.0))
                                .truncate(),
                        )
                },
            ))
    }
}

#[cfg(test)]
mod tests {
    use helm_protocol::model::TaskStatus;

    use super::TaskAction;

    /// Whether `action` may start from `status`, by the state table of
    /// `docs/specs/M3-tasks.md` §2.2; actions that move no state may.
    fn allowed(action: TaskAction, status: TaskStatus) -> bool {
        use TaskStatus::{Abandoned, Done, Pending, Review, Running};
        match action {
            TaskAction::StartPlan | TaskAction::StartDirect => {
                status == Pending
            }
            TaskAction::Accept | TaskAction::MarkDone => {
                matches!(status, Pending | Running | Review)
            }
            TaskAction::Submit => status == Running,
            TaskAction::Cancel => !matches!(status, Done | Abandoned),
            TaskAction::Reopen => matches!(status, Done | Abandoned),
            TaskAction::OpenChat | TaskAction::Clean | TaskAction::Delete => {
                true
            }
        }
    }

    #[test]
    fn offered_actions_follow_the_state_table() {
        for status in TaskStatus::ALL {
            let offered = TaskAction::offered(status);
            for action in offered {
                assert!(
                    allowed(*action, status),
                    "{action:?} offered from {status:?}"
                );
            }
            assert_eq!(
                offered.first(),
                Some(&TaskAction::card(status)),
                "the main step of {status:?} is its card's"
            );
        }
    }

    #[test]
    fn cards_offer_the_board_step() {
        // §3.1: pending starts (plan mode), running submits, review
        // accepts, done and cancelled reopen.
        let expected = [
            (TaskStatus::Pending, TaskAction::StartPlan),
            (TaskStatus::Running, TaskAction::Submit),
            (TaskStatus::Review, TaskAction::Accept),
            (TaskStatus::Done, TaskAction::Reopen),
            (TaskStatus::Abandoned, TaskAction::Reopen),
        ];
        for (status, action) in expected {
            assert_eq!(TaskAction::card(status), action, "{status:?}");
        }
    }
}
