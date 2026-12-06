//! The right panel's to-do tab: the groups the open conversation's agent
//! wrote through helm-mcp, which the user ticks off or removes
//! (`docs/specs/M5-agents.md` §2.4).

use helm_protocol::core::{CheckTodo, ListTodos, RemoveTodo, TodoCheck};
use helm_protocol::model::ConversationId;
use helm_protocol::todo::{ConversationTodos, TodoGroup, TodoItem, TodoOwner};
use nsh_base::theme;
use nsh_core::prelude::*;
use nsh_core::t;

use crate::ui;
use crate::{BODY, Icon, Route, SMALL, Workspace, token};

impl Workspace {
    /// The conversation the panel inspects: the open one, or the open
    /// task's.
    fn inspected_conversation(self) -> Option<ConversationId> {
        match self.route.get() {
            Route::Conversation(id) => Some(id),
            Route::Task(id) => self.tasks.with(|tasks| {
                tasks
                    .iter()
                    .find(|task| task.id == id)
                    .and_then(|task| task.conversation_id.clone())
            }),
            _ => None,
        }
    }

    /// Loads the inspected conversation's to-dos whenever it changes, so
    /// the tab's count is right before the tab is opened.
    pub(crate) fn watch_todos(self) {
        let inspected = computed(move || self.inspected_conversation());
        effect(move || {
            let Some(id) = inspected.get() else {
                self.todos.set(None);
                return;
            };
            let todos = self.todos;
            self.request(
                ListTodos {
                    conversation_id: id.clone(),
                },
                self.inspector_note,
                move |_, groups| {
                    todos.set(Some(ConversationTodos {
                        conversation_id: id,
                        groups,
                    }));
                },
            );
        });
    }

    /// Takes the core's news of a conversation's to-dos when the panel
    /// shows that conversation.
    pub(crate) fn todos_changed(self, changed: ConversationTodos) {
        let shown = self.todos.with_untracked(|todos| {
            todos.as_ref().is_some_and(|todos| {
                todos.conversation_id == changed.conversation_id
            })
        });
        if shown {
            self.todos.set(Some(changed));
        }
    }

    /// Keeps the groups the core answered a change with.
    fn kept_todos(self, id: ConversationId, groups: Vec<TodoGroup>) {
        self.todos.set(Some(ConversationTodos {
            conversation_id: id,
            groups,
        }));
    }

    /// How many items are still open, for the tab's count.
    pub(crate) fn open_todos(self) -> usize {
        self.todos.with(|todos| {
            todos.as_ref().map_or(0, |todos| {
                todos
                    .groups
                    .iter()
                    .flat_map(|group| &group.items)
                    .filter(|item| !item.done)
                    .count()
            })
        })
    }

    /// The tab's content: each group with its items.
    pub(crate) fn todos_pane(self) -> impl IntoElement {
        let groups = move || {
            self.todos
                .with(|todos| todos.as_ref().map(|todos| todos.groups.clone()))
                .unwrap_or_default()
        };
        scroll().flex_1().child(
            view()
                .gap(px(12.0))
                .child(when(
                    move || self.todos.with(Option::is_none),
                    || ui::empty_note(t!("打开一个会话后，这里显示它的待办。")),
                ))
                .child(when(
                    move || {
                        self.todos.with(|todos| {
                            todos.as_ref().is_some_and(|todos| todos.groups.is_empty())
                        })
                    },
                    || {
                        ui::empty_note(t!(
                            "还没有待办。agent 用 Helm 的待办工具记下的事会出现在这里。"
                        ))
                    },
                ))
                .child(each(
                    groups,
                    |group| group.id.clone(),
                    move |group, _| self.todo_group(group),
                )),
        )
    }

    /// One group: its title, how much is done, and its items.
    fn todo_group(self, group: ReadSignal<TodoGroup>) -> impl IntoElement {
        let group_id = group.with_untracked(|g| g.id.clone());
        let title = group.with_untracked(|g| g.title.clone());
        let removed = group_id.clone();
        view()
            .gap(px(4.0))
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        text(move || group.with(|g| g.title.clone()))
                            .flex_1()
                            .text_size(px(BODY))
                            .font_weight(FontWeight::MEDIUM)
                            .truncate(),
                    )
                    .child(
                        text(move || {
                            group.with(|g| {
                                let done =
                                    g.items.iter().filter(|i| i.done).count();
                                format!("{done}/{}", g.items.len())
                            })
                        })
                        .text_size(px(SMALL))
                        .tabular_nums()
                        .text_color(token("text-muted")),
                    )
                    .child(ui::tool(
                        Icon::Trash,
                        t!("删除分组：%{title}", title = title),
                        24.0,
                        move || self.remove_todo(removed.clone(), None),
                    )),
            )
            .child(each(
                move || group.with(|g| g.items.clone()),
                |item| item.id.clone(),
                move |item, _| self.todo_row(group_id.clone(), item),
            ))
    }

    /// One item: a box to tick, its text, whose it is, and remove.
    fn todo_row(
        self,
        group_id: String,
        item: ReadSignal<TodoItem>,
    ) -> impl IntoElement {
        let (item_id, said) =
            item.with_untracked(|i| (i.id.clone(), i.text.clone()));
        let done = move || item.with(|i| i.done);
        let tick = {
            let (group_id, item_id) = (group_id.clone(), item_id.clone());
            move || {
                let Some(id) = self.todos.with_untracked(|todos| {
                    todos.as_ref().map(|todos| todos.conversation_id.clone())
                }) else {
                    return;
                };
                let kept = id.clone();
                self.request(
                    CheckTodo {
                        conversation_id: id,
                        check: TodoCheck {
                            group: group_id.clone(),
                            item: Some(item_id.clone()),
                            done: !item.with_untracked(|i| i.done),
                        },
                    },
                    self.inspector_note,
                    move |workspace, groups| workspace.kept_todos(kept, groups),
                );
            }
        };
        let tick_label = said.clone();
        view()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .py(px(2.0))
            .child(
                view()
                    .w(px(16.0))
                    .h(px(16.0))
                    .flex_shrink_0()
                    .items_center()
                    .justify_center()
                    .rounded(px(4.0))
                    .border_1()
                    .border_color(move || {
                        if done() {
                            theme().primary
                        } else {
                            theme().border
                        }
                    })
                    .bg(move || {
                        if done() {
                            theme().primary
                        } else {
                            AdaptiveColor::TRANSPARENT
                        }
                    })
                    .text_color(move || theme().primary_foreground)
                    .label(move || {
                        SharedString::from(if done() {
                            t!("重新打开：%{text}", text = tick_label)
                        } else {
                            t!("完成：%{text}", text = tick_label)
                        })
                    })
                    .on_press(tick)
                    .child(when(done, || Icon::Check.sized(12.0))),
            )
            .child(
                text(move || item.with(|i| i.text.clone()))
                    .flex_1()
                    .text_size(px(BODY))
                    .text_color(move || {
                        if done() {
                            token("text-muted")()
                        } else {
                            theme().foreground
                        }
                    }),
            )
            .child(ui::tag(move || {
                SharedString::from(match item.with(|i| i.owner) {
                    TodoOwner::User => t!("我"),
                    TodoOwner::Agent => "agent".to_owned(),
                })
            }))
            .child(ui::tool(
                Icon::Close,
                t!("删除：%{text}", text = said),
                22.0,
                move || {
                    self.remove_todo(group_id.clone(), Some(item_id.clone()))
                },
            ))
    }

    /// Removes an item, or the whole group when `item` is `None`.
    fn remove_todo(self, group: String, item: Option<String>) {
        let Some(id) = self.todos.with_untracked(|todos| {
            todos.as_ref().map(|todos| todos.conversation_id.clone())
        }) else {
            return;
        };
        let kept = id.clone();
        self.request(
            RemoveTodo {
                conversation_id: id,
                group,
                item,
            },
            self.inspector_note,
            move |workspace, groups| workspace.kept_todos(kept, groups),
        );
    }
}
