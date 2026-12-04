//! The right panel: the open task's changed files and one file's diff
//! (`docs/specs/M3-tasks.md` §4).

use helm_client::CoreClientError;
use helm_protocol::core::{
    ChangeKind, ChangedFile, GetTaskChanges, GetTaskDiff,
};
use helm_protocol::model::TaskId;
use nsh_base::{DiffLayout, diff_view, theme};
use nsh_core::prelude::*;
use nsh_core::t;

use crate::workbench::PanelTab;
use crate::{Icon, Route, SMALL, TITLE_BAR, Workspace, token, ui};

impl Workspace {
    /// The task the panel inspects: the open task, or the task whose
    /// conversation is open.
    pub(crate) fn inspected_task(self) -> Option<TaskId> {
        match self.route.get() {
            Route::Task(id) => Some(id),
            Route::Conversation(conversation_id) => self.tasks.with(|tasks| {
                tasks
                    .iter()
                    .find(|task| {
                        task.conversation_id.as_ref() == Some(&conversation_id)
                    })
                    .map(|task| task.id.clone())
            }),
            _ => None,
        }
    }

    /// Reloads the changes whenever the panel opens, the inspected task
    /// changes or that task's state changes.
    pub(crate) fn watch_inspector(self) {
        // A memo, so changes to other tasks or conversations do not reload
        // the changes nor clear the panel's note.
        let inspected = computed(move || self.inspected_task());
        effect(move || {
            let open = self.inspector_open.get();
            match inspected.get() {
                Some(id) if open => self.load_changes(id),
                _ => {
                    self.changes.set(None);
                    self.file_diff.set(None);
                    self.inspector_note.set(None);
                }
            }
        });
    }

    /// Text the panel shows for a failed request.
    pub(crate) fn shown_error(error: CoreClientError) -> String {
        match error {
            CoreClientError::Rpc(refusal) => refusal.message,
            other => other.to_string(),
        }
    }

    /// Loads the changes of task `id`, keeping the open diff only if its
    /// file is still changed.
    fn load_changes(self, id: TaskId) {
        self.task(async move {
            let Some(client) = self.client() else {
                return;
            };
            let reply = client.call(GetTaskChanges { id: id.clone() }).await;
            if self.inspected_task().as_ref() != Some(&id) {
                tracing::info!("dropped the changes of task {}: left", id);
                return;
            }
            match reply {
                Ok(changes) => {
                    // The open diff stays only for the same task and a
                    // file still changed.
                    let same_task = self.changes.with_untracked(|held| {
                        held.as_ref().is_some_and(|held| held.id == id)
                    });
                    let still = same_task
                        && self.file_diff.with_untracked(|diff| {
                            diff.as_ref().is_some_and(|diff| {
                                changes
                                    .files
                                    .iter()
                                    .any(|file| file.path == diff.path)
                            })
                        });
                    if !still {
                        self.file_diff.set(None);
                    }
                    self.inspector_note.set(None);
                    self.changes.set(Some(changes));
                }
                Err(error) => {
                    tracing::info!("no changes for task {}: {}", id, error);
                    self.changes.set(None);
                    self.file_diff.set(None);
                    self.inspector_note.set(Some(Self::shown_error(error)));
                }
            }
        });
    }

    /// Loads the diff of `path` in task `id`.
    fn load_diff(self, id: TaskId, path: String) {
        self.task(async move {
            let Some(client) = self.client() else {
                return;
            };
            let reply = client
                .call(GetTaskDiff {
                    id: id.clone(),
                    path,
                })
                .await;
            if self.inspected_task().as_ref() != Some(&id) {
                tracing::info!("dropped a diff of task {}: left", id);
                return;
            }
            match reply {
                Ok(diff) => self.file_diff.set(Some(diff)),
                Err(error) => {
                    tracing::warn!("loading a diff failed: {}", error);
                    self.inspector_note.set(Some(Self::shown_error(error)));
                }
            }
        });
    }

    /// The right panel (Antumi `.inspector`): a header strip with its
    /// tabs and actions over the open tab.
    pub(crate) fn inspector(self) -> impl IntoElement {
        view()
            .flex_1()
            .bg(token("surface"))
            .border_l_1()
            .border_l_color(move || theme().border)
            .child(
                view()
                    .h(px(TITLE_BAR))
                    .flex_shrink_0()
                    .pl(px(10.0))
                    .pr(px(6.0))
                    .flex_row()
                    .items_center()
                    .gap(px(4.0))
                    .border_b_1()
                    .border_b_color(move || theme().border)
                    .child(self.panel_tabs())
                    .child(view().flex_1())
                    .child(ui::tool(
                        Icon::Refresh,
                        t!("刷新"),
                        28.0,
                        move || self.refresh_panel(),
                    ))
                    .child(ui::tool(
                        Icon::Close,
                        t!("收起右侧面板"),
                        28.0,
                        move || self.inspector_open.set(false),
                    )),
            )
            .child(
                view()
                    .flex_1()
                    .px(px(12.0))
                    .pt(px(10.0))
                    .pb(px(14.0))
                    .child(self.panel_body()),
            )
    }

    /// The changes tab: a summary of the inspected task's changed files
    /// over their list, or the open file's diff in its place.
    pub(crate) fn changes_pane(self) -> impl IntoElement {
        when(
            move || self.file_diff.with(Option::is_some),
            move || self.diff_pane(),
        )
        .otherwise(move || {
            let totals = move || {
                self.changes.with(|c| {
                    c.as_ref().map_or((0, 0), |c| {
                        c.files.iter().fold((0, 0), |(a, d), f| {
                            (
                                a + f.additions.unwrap_or(0),
                                d + f.deletions.unwrap_or(0),
                            )
                        })
                    })
                })
            };
            view()
                .flex_1()
                .gap(px(6.0))
                .child(
                    view()
                        .min_h(px(24.0))
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .text_color(token("text-muted"))
                        .child(
                            text(t!("分支上的改动"))
                                .text_size(px(SMALL))
                                .font_weight(FontWeight::MEDIUM),
                        )
                        .child(ui::count_pill(move || {
                            let count = self.changes.with(|c| {
                                c.as_ref().map_or(0, |c| c.files.len())
                            });
                            t!("%{n} 个文件", n = count)
                        }))
                        .child(
                            text(move || {
                                let (added, removed) = totals();
                                format!("+{added} −{removed}")
                            })
                            .text_size(px(11.0))
                            .font_family(ui::MONO)
                            .text_color(token("text-3")),
                        ),
                )
                .child(ui::empty_note(move || {
                    SharedString::from(if self.inspected_task().is_none() {
                        t!("打开任务或任务的对话后，这里显示改动").to_owned()
                    } else {
                        self.inspector_note.get().unwrap_or_default()
                    })
                }))
                .child(scroll().flex_1().child(view().gap(px(1.0)).child(
                    each(
                        move || {
                            self.changes.with(|c| {
                                c.as_ref()
                                    .map(|c| c.files.clone())
                                    .unwrap_or_default()
                            })
                        },
                        |file| file.path.clone(),
                        move |file, _| self.file_row(file, true),
                    ),
                )))
        })
    }

    /// One changed file (Antumi `.changed-file`): its mark, its name in
    /// the change's color with its folder muted, and its line counts;
    /// with `opens_diff`, press for its diff in the inspected task. The
    /// path is the row's key; its kind and counts follow `file`.
    pub(crate) fn file_row(
        self,
        file: ReadSignal<ChangedFile>,
        opens_diff: bool,
    ) -> impl IntoElement {
        // Antumi's colors: new files green, edits blue, deletions red.
        let tint = move || {
            token(file.with(|file| match file.kind {
                ChangeKind::Added | ChangeKind::Untracked => "status-done",
                ChangeKind::Modified | ChangeKind::Renamed => "info",
                ChangeKind::Deleted => "destructive",
            }))()
        };
        let path = file.with_untracked(|file| file.path.clone());
        let (folder, name) = match path.rsplit_once('/') {
            Some((folder, name)) => (folder.to_owned(), name.to_owned()),
            None => (String::new(), path.clone()),
        };
        let counts =
            move || file.with(|file| file.additions.zip(file.deletions));
        view()
            .px(px(6.0))
            .py(px(4.0))
            .rounded(px(6.0))
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .hover(|s| s.bg(token("fill")))
            .label(t!("改动：%{path}", path = path))
            .on_press(move || {
                if !opens_diff {
                    return;
                }
                if let Some(id) = self.inspected_task() {
                    self.load_diff(id, path.clone());
                }
            })
            .child(
                text(move || file.with(|file| file.kind.mark()))
                    .w(px(14.0))
                    .text_size(px(11.0))
                    .font_weight(FontWeight::BOLD)
                    .font_family(ui::MONO)
                    .text_color(tint),
            )
            .child(
                text(name)
                    .text_size(px(SMALL))
                    .text_color(tint)
                    .flex_shrink_0(),
            )
            .child(
                text(folder)
                    .text_size(px(SMALL))
                    .text_color(token("text-3"))
                    .truncate()
                    .flex_1(),
            )
            .child(
                when(
                    move || counts().is_some(),
                    move || {
                        let (added, removed) = (
                            move || counts().map_or(0, |(added, _)| added),
                            move || counts().map_or(0, |(_, removed)| removed),
                        );
                        view()
                            .flex_row()
                            .gap(px(4.0))
                            .child(
                                text(move || format!("+{}", added()))
                                    .text_size(px(11.0))
                                    .font_family(ui::MONO)
                                    .text_color(token("status-done")),
                            )
                            .child(
                                text(move || format!("−{}", removed()))
                                    .text_size(px(11.0))
                                    .font_family(ui::MONO)
                                    .text_color(move || theme().destructive),
                            )
                    },
                )
                .otherwise(|| {
                    text(t!("二进制"))
                        .text_size(px(11.0))
                        .text_color(token("text-3"))
                }),
            )
    }

    /// The open file's diff (Antumi `.inspector-diff`): a header with the
    /// way back and the layout choice over the diff.
    fn diff_pane(self) -> impl IntoElement {
        view()
            .flex_1()
            .gap(px(8.0))
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(ui::tool(
                        Icon::ArrowLeft,
                        t!("返回文件列表"),
                        24.0,
                        move || self.file_diff.set(None),
                    ))
                    .child(
                        text(move || {
                            self.file_diff.with(|diff| {
                                diff.as_ref()
                                    .map(|diff| diff.path.clone())
                                    .unwrap_or_default()
                            })
                        })
                        .text_size(px(SMALL))
                        .font_family(ui::MONO)
                        .truncate()
                        .flex_1(),
                    )
                    .child(ui::segmented(
                        &[
                            (DiffLayout::Unified, "统一"),
                            (DiffLayout::Split, "并排"),
                        ],
                        move || self.bench.diff_layout.get(),
                        move |layout| self.bench.diff_layout.set(layout),
                    )),
            )
            .child(when(
                move || {
                    self.file_diff
                        .with(|d| d.as_ref().is_some_and(|d| d.truncated))
                },
                || ui::empty_note(t!("diff 太长，只显示了前 256KB。")),
            ))
            .child(
                view()
                    .flex_1()
                    .rounded(px(6.0))
                    .border_1()
                    .border_color(move || theme().border)
                    .overflow_hidden()
                    .label(t!("文件 diff"))
                    .child(
                        diff_view()
                            .flex_1()
                            .layout(move || self.bench.diff_layout.get())
                            .patch(move || {
                                self.file_diff.with(|diff| {
                                    diff.as_ref().map(|diff| {
                                        SharedString::from(diff.patch.clone())
                                    })
                                })
                            }),
                    ),
            )
    }

    /// Reloads what the open tab shows.
    fn refresh_panel(self) {
        match self.bench.tab.get_untracked() {
            PanelTab::Changes => {
                if let Some(id) = self.inspected_task() {
                    self.load_changes(id);
                }
            }
            tab => self.refresh_bench(tab),
        }
    }
}
