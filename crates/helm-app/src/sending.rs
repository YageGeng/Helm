//! How a message goes out while a turn runs: the send card and the queue
//! above the composer (`docs/specs/M2-session.md` §2.9, 2.4b).

use helm_protocol::core::{
    Delivery, GetQueue, QueueState, QueuedMessage, SendQueued, Unqueue,
};
use helm_protocol::model::ConversationId;
use nsh_base::theme;
use nsh_core::prelude::*;
use nsh_core::t;

use crate::chat::ChatPane;
use crate::{Icon, PAGE_READING, SMALL, token, ui};

/// A row of the send card, inverted on the dark card.
fn small_button(
    caption: &'static str,
    on_press: impl Fn() + 'static,
) -> impl IntoElement {
    view()
        .h(px(28.0))
        .px(px(8.0))
        .justify_center()
        .rounded(px(6.0))
        .hover(|s| s.bg(token("fill")))
        .label(t!(caption))
        .on_press(on_press)
        .child(text(t!(caption)).text_size(px(13.0)))
}

impl ChatPane {
    /// Loads `id`'s queued messages.
    pub(crate) fn load_queue(self, id: ConversationId) {
        self.queue.set(None);
        self.workspace.task(async move {
            let Some(client) = self.workspace.client() else {
                return;
            };
            match client
                .call(GetQueue {
                    conversation_id: id.clone(),
                })
                .await
            {
                Ok(queue) => self.show_queue(queue),
                Err(error) => tracing::warn!(
                    "loading the queue of {} failed: {}",
                    id,
                    error
                ),
            }
        });
    }

    /// Shows `queue` if it is the open conversation's.
    pub(crate) fn show_queue(self, queue: QueueState) {
        if self.open_id_untracked().as_ref() == Some(&queue.conversation_id) {
            self.queue.set(Some(queue));
        }
    }

    /// The open conversation's queued messages.
    fn queued(self) -> Vec<QueuedMessage> {
        self.queue.with(|queue| {
            queue
                .as_ref()
                .map(|queue| queue.items.clone())
                .unwrap_or_default()
        })
    }

    /// Whether anything is queued.
    pub(crate) fn has_queue(self) -> bool {
        self.queue.with(|queue| {
            queue.as_ref().is_some_and(|queue| !queue.items.is_empty())
        })
    }

    /// Drops queued message `queued_id`.
    fn unqueue(self, queued_id: String) {
        let Some(conversation_id) = self.open_id_untracked() else {
            return;
        };
        self.workspace.task(async move {
            let Some(client) = self.workspace.client() else {
                return;
            };
            if let Err(error) = client
                .call(Unqueue {
                    conversation_id,
                    queued_id,
                })
                .await
            {
                tracing::warn!("dropping a queued message failed: {}", error);
                self.notice
                    .set(Some(t!("删除失败：%{error}", error = error)));
            }
        });
    }

    /// Sends queued message `queued_id` now.
    fn send_queued(self, queued_id: String) {
        let Some(conversation_id) = self.open_id_untracked() else {
            return;
        };
        self.workspace.task(async move {
            let Some(client) = self.workspace.client() else {
                return;
            };
            if let Err(error) = client
                .call(SendQueued {
                    conversation_id,
                    queued_id,
                })
                .await
            {
                tracing::warn!("sending a queued message failed: {}", error);
                self.notice
                    .set(Some(t!("发送失败：%{error}", error = error)));
            }
        });
    }

    /// The queue above the composer: each message with its actions.
    pub(crate) fn queue_list(self) -> impl IntoElement {
        let held = move || {
            self.queue
                .with(|queue| queue.as_ref().is_some_and(|queue| queue.held))
        };
        view()
            .w_full()
            .max_w(px(PAGE_READING))
            .self_center()
            .px(px(16.0))
            .pb(px(8.0))
            .child(
                view()
                    .p(px(4.0))
                    .gap(px(2.0))
                    .rounded(px(8.0))
                    .bg(move || {
                        if held() {
                            token("warning")().opacity(0.1)
                        } else {
                            token("fill")()
                        }
                    })
                    .child(
                        text(move || {
                            let count = self.queued().len();
                            if held() {
                                t!("已暂停 · %{n} 条排队", n = count)
                            } else {
                                t!("回合结束后发送：%{n} 条排队", n = count)
                            }
                        })
                        .px(px(8.0))
                        .py(px(2.0))
                        .text_size(px(SMALL))
                        .text_color(token("text-muted")),
                    )
                    .child(each(
                        move || self.queued(),
                        |message| message.id.clone(),
                        move |message, _| {
                            let id = message
                                .with_untracked(|message| message.id.clone());
                            let sent = id.clone();
                            view()
                                .min_h(px(26.0))
                                .px(px(8.0))
                                .rounded(px(6.0))
                                .hover(|s| s.bg(token("fill")))
                                .flex_row()
                                .items_center()
                                .gap(px(6.0))
                                .child(
                                    text(move || {
                                        message.with(|message| {
                                            message.text.clone()
                                        })
                                    })
                                    .flex_1()
                                    .text_size(px(SMALL))
                                    .truncate(),
                                )
                                .child(when(
                                    move || held() || !self.running(),
                                    move || {
                                        let sent = sent.clone();
                                        ui::tool(
                                            Icon::Enter,
                                            t!("立即发送"),
                                            22.0,
                                            move || {
                                                self.send_queued(sent.clone())
                                            },
                                        )
                                    },
                                ))
                                .child(ui::tool(
                                    Icon::Close,
                                    t!("删除排队消息"),
                                    22.0,
                                    move || self.unqueue(id.clone()),
                                ))
                        },
                    )),
            )
    }

    /// The send card: what to do with the draft while a turn runs.
    pub(crate) fn send_card(self) -> impl IntoElement {
        let close = move || self.send_card.set(false);
        view()
            .w_full()
            .max_w(px(PAGE_READING))
            .self_center()
            .px(px(16.0))
            .pb(px(8.0))
            .child(
                view()
                    .self_end()
                    .min_w(px(200.0))
                    .p(px(4.0))
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(move || theme().border)
                    .bg(token("surface"))
                    .shadow_md()
                    .child(
                        text(t!("发送方式"))
                            .text_size(px(11.0))
                            .text_color(token("text-muted"))
                            .px(px(8.0))
                            .py(px(2.0)),
                    )
                    .child(when(
                        move || self.running(),
                        move || {
                            view()
                                .child(small_button("中断", move || {
                                    close();
                                    self.cancel_turn();
                                }))
                                .child(small_button("插话", move || {
                                    close();
                                    self.send_draft(Delivery::Steer);
                                }))
                                .child(small_button(
                                    "回合结束后发送",
                                    move || {
                                        close();
                                        self.send_draft(Delivery::AfterTurn);
                                    },
                                ))
                                .child(small_button(
                                    "打断并发送",
                                    move || {
                                        close();
                                        self.send_draft(Delivery::Interrupt);
                                    },
                                ))
                        },
                    ))
                    .child(small_button("预约发送…", move || {
                        close();
                        self.schedule_draft();
                    })),
            )
    }

    /// Whether messages to the open chat wait in schedules.
    pub(crate) fn has_scheduled(self) -> bool {
        self.open_id()
            .is_some_and(|id| !self.workspace.scheduled_for(&id).is_empty())
    }

    /// 「已预约 N 条 · 明天 09:00」 over the composer; pressing it opens the
    /// schedules page at the soonest.
    pub(crate) fn scheduled_line(self) -> impl IntoElement {
        let waiting = move || {
            self.open_id()
                .map(|id| self.workspace.scheduled_for(&id))
                .unwrap_or_default()
        };
        let said = move || {
            let waiting = waiting();
            let soonest = waiting
                .first()
                .and_then(|s| s.next_run_at)
                .unwrap_or_default();
            t!(
                "已预约 %{n} 条 · %{at}",
                n = waiting.len(),
                at = crate::routines::When(soonest, self.workspace.now.get())
            )
        };
        view()
            .w_full()
            .max_w(px(PAGE_READING))
            .self_center()
            .px(px(16.0))
            .pb(px(6.0))
            .child(
                view()
                    .self_start()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .px(px(10.0))
                    .h(px(26.0))
                    .rounded(px(999.0))
                    .bg(token("fill-2"))
                    .hover(|s| s.opacity(0.8))
                    .label(move || SharedString::from(said()))
                    .on_press(move || {
                        if let Some(first) = waiting().into_iter().next() {
                            self.workspace.open_schedule(first.id);
                        }
                    })
                    .child(
                        view()
                            .text_color(token("text-muted"))
                            .child(Icon::Clock),
                    )
                    .child(
                        text(said)
                            .text_size(px(SMALL))
                            .text_color(token("text-muted")),
                    ),
            )
    }
}
