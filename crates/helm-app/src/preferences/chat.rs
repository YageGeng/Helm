//! The 会话 section of the settings page: titles, auto-archiving, the
//! worktree folder and its cleaning, and the archived conversations.

use helm_protocol::core::{
    ArchiveConversation, DeleteConversation, ListArchived,
    UnarchiveConversation,
};
use helm_protocol::model::{Conversation, ConversationId};
use helm_protocol::settings::{ChatSettings, SetSettings, WorktreeSettings};
use nsh_base::input;
use nsh_core::prelude::*;
use nsh_core::t;
use typed_builder::TypedBuilder;

use crate::listing::Ago;
use crate::ui::{self, Boxed, Tone};
use crate::{BODY, Icon, SMALL, Titled, Workspace, token};

/// The days auto-archiving offers; `None` never archives.
const ARCHIVE_DAYS: [Option<u32>; 4] = [None, Some(7), Some(30), Some(90)];

/// What the 会话 section holds between renders.
#[derive(Clone, Copy, TypedBuilder)]
pub(crate) struct ArchiveShelf {
    /// The archived conversations, newest archived first.
    #[builder(default = signal(Vec::new()))]
    archived: Signal<Vec<Conversation>>,
    /// The archived conversation whose deletion waits for confirmation.
    #[builder(default = signal(None))]
    deleting: Signal<Option<ConversationId>>,
    /// The worktree folder as typed, saved on 保存.
    #[builder(default = signal(String::new()))]
    root_draft: Signal<String>,
}

impl Workspace {
    /// Saves the sections `set` gives and takes the core's answer.
    pub(super) fn save_settings(self, set: SetSettings) {
        self.request(set, self.settings_notice, |this, state| {
            this.settings_notice.set(None);
            this.settings_changed(state);
        });
    }

    /// Saves the 会话 rules changed by `change`.
    fn save_chat(self, change: impl FnOnce(&mut ChatSettings)) {
        let mut chat =
            self.settings.with_untracked(|s| s.settings.chat.clone());
        change(&mut chat);
        self.save_settings(SetSettings {
            chat: Some(chat),
            ..SetSettings::default()
        });
    }

    /// Saves the worktree rules changed by `change`.
    fn save_worktree(self, change: impl FnOnce(&mut WorktreeSettings)) {
        let mut worktree = self
            .settings
            .with_untracked(|s| s.settings.worktree.clone());
        change(&mut worktree);
        self.save_settings(SetSettings {
            worktree: Some(worktree),
            ..SetSettings::default()
        });
    }

    /// Takes a changed conversation into the archive shelf: listed while
    /// archived, gone once back.
    pub(crate) fn shelve(self, conversation: &Conversation) {
        let id = conversation.id.clone();
        // Most changes are of conversations never archived: leave the
        // shelf, and what shows it, untouched.
        let shelved = conversation.archived_at.is_some()
            || self
                .shelf
                .archived
                .with_untracked(|all| all.iter().any(|held| held.id == id));
        if !shelved {
            return;
        }
        self.shelf.archived.update(|all| {
            all.retain(|held| held.id != id);
            if conversation.archived_at.is_some() {
                all.insert(0, conversation.clone());
            }
        });
    }

    /// Archives `id`: out of the sidebar, its agent stopped.
    pub(crate) fn archive_conversation(self, id: ConversationId) {
        tracing::info!("archiving conversation {}", id);
        self.request(
            ArchiveConversation {
                conversation_id: id,
            },
            self.settings_notice,
            |_, _| {},
        );
    }

    /// Brings archived `id` back to the sidebar.
    fn unarchive_conversation(self, id: ConversationId) {
        tracing::info!("bringing back conversation {}", id);
        self.request(
            UnarchiveConversation {
                conversation_id: id,
            },
            self.settings_notice,
            |_, _| {},
        );
    }

    /// Deletes the archived conversation waiting for confirmation.
    fn delete_conversation(self) {
        let Some(id) = self.shelf.deleting.get_untracked() else {
            return;
        };
        self.shelf.deleting.set(None);
        tracing::info!("deleting archived conversation {}", id);
        let gone = id.clone();
        self.request(
            DeleteConversation {
                conversation_id: id,
            },
            self.settings_notice,
            move |this, _| {
                this.shelf
                    .archived
                    .update(|all| all.retain(|c| c.id != gone));
            },
        );
    }

    /// The 会话 section; showing it reloads the archive and the typed
    /// worktree folder.
    pub(super) fn chat_section(self) -> impl IntoElement {
        self.request(ListArchived {}, self.settings_notice, |this, all| {
            this.shelf.archived.set(all);
        });
        let root = self.settings.with_untracked(|s| {
            s.settings.worktree.root.clone().unwrap_or_default()
        });
        self.shelf
            .root_draft
            .set(root.to_string_lossy().into_owned());
        let on_off: [(bool, &'static str); 2] =
            [(true, "开启"), (false, "关闭")];
        let chat = move || self.settings.with(|s| s.settings.chat.clone());
        let worktree =
            move || self.settings.with(|s| s.settings.worktree.clone());
        view()
            .gap(px(20.0))
            .child(Self::setting_row(
                t!("自动起标题"),
                t!("用第一条消息给新会话命名"),
                ui::segmented(
                    &on_off,
                    move || chat().auto_title,
                    move |on| self.save_chat(|chat| chat.auto_title = on),
                ),
            ))
            .child(Self::setting_row(
                t!("自动归档"),
                t!("这么多天没有新消息的空闲会话自动归档；有任务的会话不归档"),
                view().flex_row().gap(px(6.0)).children(ARCHIVE_DAYS.map(
                    |days| {
                        let caption = days.map_or_else(
                            || t!("从不"),
                            |n| t!("%{n} 天", n = n),
                        );
                        ui::chip(
                            caption,
                            move || chat().auto_archive_days == days,
                            move || {
                                self.save_chat(|chat| {
                                    chat.auto_archive_days = days;
                                })
                            },
                        )
                    },
                )),
            ))
            .child(Self::setting_row(
                t!("worktree 目录"),
                t!("新任务的 worktree 放在这里；留空用 ~/.helm/worktrees"),
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        input()
                            .w(px(360.0))
                            .boxed()
                            .placeholder("~/.helm/worktrees")
                            .label(t!("worktree 目录"))
                            .text_size(px(BODY))
                            .value(move || self.shelf.root_draft.get())
                            .on_change(move |text: &str| {
                                self.shelf.root_draft.set(text.to_owned());
                            }),
                    )
                    .child(ui::button(
                        t!("保存"),
                        None,
                        Tone::Plain,
                        move || {
                            let typed = self.shelf.root_draft.get_untracked();
                            let typed = typed.trim();
                            let root =
                                (!typed.is_empty()).then(|| typed.into());
                            self.save_worktree(|worktree| worktree.root = root);
                        },
                    )),
            ))
            .child(Self::setting_row(
                t!("自动清理 worktree"),
                t!("任务完成或取消后，没有未提交改动且提交已合并时自动删除"),
                ui::segmented(
                    &on_off,
                    move || worktree().auto_clean,
                    move |on| {
                        self.save_worktree(|worktree| worktree.auto_clean = on)
                    },
                ),
            ))
            .child(Self::setting_row(
                t!("已归档的会话"),
                t!("恢复后回到侧栏；删除会去掉会话里的所有内容"),
                view()
                    .w_full()
                    .max_w(px(640.0))
                    .gap(px(4.0))
                    .child(when(
                        move || self.shelf.archived.with(Vec::is_empty),
                        || ui::empty_note(t!("没有归档的会话")),
                    ))
                    .child(each(
                        move || self.shelf.archived.get(),
                        |conversation| conversation.id.clone(),
                        move |conversation, _| self.archived_row(conversation),
                    )),
            ))
    }

    /// One archived conversation: its agent, title and when it was
    /// archived, with 恢复 and 删除 (which asks first).
    fn archived_row(
        self,
        conversation: ReadSignal<Conversation>,
    ) -> impl IntoElement {
        let held = conversation.get_untracked();
        let title = held.shown_title();
        let (agent, id) = (held.agent_id.clone(), held.id.clone());
        let deleting_id = id.clone();
        let deleting = computed(move || {
            self.shelf
                .deleting
                .with(|open| open.as_ref() == Some(&deleting_id))
        });
        let archived_at = held.archived_at.unwrap_or(held.updated_at);
        view()
            .flex_row()
            .items_center()
            .gap(px(10.0))
            .px(px(10.0))
            .py(px(8.0))
            .rounded(px(8.0))
            .border_1()
            .border_color(token("border-2"))
            .child(ui::avatar(
                {
                    let agent = agent.clone();
                    move || self.agent_called(&agent)
                },
                24.0,
            ))
            .child(
                view()
                    .flex_1()
                    .gap(px(2.0))
                    .child(text(title.clone()).text_size(px(BODY)).truncate())
                    .child(
                        text(move || {
                            let ago =
                                Ago((self.now.get() - archived_at).max(0));
                            t!(
                                "%{agent} · %{ago}归档",
                                agent = self.agent_called(&agent),
                                ago = ago
                            )
                        })
                        .text_size(px(SMALL))
                        .text_color(token("text-muted")),
                    ),
            )
            .child(when(
                move || deleting.get(),
                move || {
                    view()
                        .flex_row()
                        .gap(px(6.0))
                        .child(ui::button(
                            t!("确认删除"),
                            Some(Icon::Trash),
                            Tone::Primary,
                            move || self.delete_conversation(),
                        ))
                        .child(ui::button(
                            t!("取消"),
                            None,
                            Tone::Ghost,
                            move || self.shelf.deleting.set(None),
                        ))
                },
            ))
            .child(when(
                move || !deleting.get(),
                move || {
                    let (back, delete) = (id.clone(), id.clone());
                    view()
                        .flex_row()
                        .gap(px(2.0))
                        .child(ui::button(
                            t!("恢复"),
                            None,
                            Tone::Plain,
                            move || self.unarchive_conversation(back.clone()),
                        ))
                        .child(ui::tool(
                            Icon::Trash,
                            t!("删除：%{title}", title = title),
                            28.0,
                            move || {
                                self.shelf.deleting.set(Some(delete.clone()))
                            },
                        ))
                },
            ))
    }
}
