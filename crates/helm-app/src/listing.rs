//! The sidebar's extras: status marks, relative times, unread and system
//! notifications (`docs/specs/M2-session.md` §2.8).

use std::fmt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use helm_protocol::core::MarkRead;
use helm_protocol::model::{Conversation, ConversationId, ConversationStatus};
use nsh_base::theme;
use nsh_core::element::AdaptiveColor;
use nsh_core::notifications::Notification;
use nsh_core::platform::Lifecycle;
use nsh_core::prelude::*;
use nsh_core::t;

use crate::{Route, Titled, Workspace, token};

/// How often relative times are redrawn.
const TICK: Duration = Duration::from_secs(60);

/// Milliseconds since the Unix epoch, as the core stamps rows.
pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

/// Time elapsed, in milliseconds, as the sidebar says it.
pub(crate) struct Ago(pub(crate) i64);

impl fmt::Display for Ago {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let minutes = self.0 / 60_000;
        let (hours, days) = (minutes / 60, minutes / 1440);
        match () {
            () if minutes < 1 => f.write_str(&t!("刚刚")),
            () if hours < 1 => f.write_str(&t!("%{n} 分钟前", n = minutes)),
            () if days < 1 => f.write_str(&t!("%{n} 小时前", n = hours)),
            () if days < 7 => f.write_str(&t!("%{n} 天前", n = days)),
            () if days < 30 => f.write_str(&t!("%{n} 周前", n = days / 7)),
            () => f.write_str(&t!("%{n} 个月前", n = days / 30)),
        }
    }
}

/// The dot before a conversation's title.
#[derive(Clone, Copy, PartialEq)]
enum Mark {
    Running,
    Waiting,
    Failed,
    Unread,
}

impl Mark {
    /// The mark of a conversation in `status`, `unread` or not; none for
    /// an idle, read one.
    fn of(status: ConversationStatus, unread: bool) -> Option<Self> {
        match status {
            ConversationStatus::Running => Some(Self::Running),
            ConversationStatus::Waiting => Some(Self::Waiting),
            ConversationStatus::Failed => Some(Self::Failed),
            ConversationStatus::Idle => unread.then_some(Self::Unread),
        }
    }

    /// What screen readers say of it.
    fn label(self) -> String {
        match self {
            Self::Running => t!("运行中"),
            Self::Waiting => t!("等待确认"),
            Self::Failed => t!("失败"),
            Self::Unread => t!("未读"),
        }
    }

    /// Its color.
    fn color(self) -> AdaptiveColor {
        match self {
            Self::Running => token("status-running")(),
            Self::Unread => theme().primary,
            Self::Waiting => token("warning")(),
            Self::Failed => theme().destructive,
        }
    }
}

impl Workspace {
    /// Keeps relative times current, clears the unread mark of the
    /// conversation the user is looking at, and opens conversations whose
    /// notification was pressed. Call once, under the app's owner.
    pub(crate) fn watch(self) {
        let now = self.now;
        // Runs as long as the app's owner does.
        set_interval(TICK, move || now.set(now_ms()));
        effect(move || {
            if lifecycle() != Lifecycle::Active {
                return;
            }
            let Route::Conversation(id) = self.route.get() else {
                return;
            };
            let unread = self
                .conversations
                .with(|all| all.iter().any(|c| c.id == id && c.unread));
            if unread {
                self.mark_read(id);
            }
        });
        self.task(async move {
            loop {
                let id = next_notification_press().await;
                if id.is_empty() {
                    break;
                }
                tracing::info!("notification for {} pressed", id);
                self.open_conversation(helm_protocol::model::ConversationId(
                    id,
                ));
            }
        });
    }

    /// Clears `id`'s unread mark here at once, and at the core so other
    /// clients and the next start see it read.
    pub(crate) fn mark_read(self, id: ConversationId) {
        self.conversations.update(|all| {
            if let Some(shown) = all.iter_mut().find(|c| c.id == id) {
                shown.unread = false;
            }
        });
        self.task(async move {
            let Some(client) = self.client() else {
                return;
            };
            let read = MarkRead {
                conversation_id: id.clone(),
            };
            if let Err(error) = client.call(read).await {
                tracing::warn!("marking {} read failed: {}", id, error);
            }
        });
    }

    /// Announces what `conversation` going from `before` to its status
    /// means for the user (§2.8); the core marks a turn's end unread.
    pub(crate) fn status_changed(
        self,
        before: ConversationStatus,
        conversation: &Conversation,
    ) {
        let after = conversation.status;
        let open = self.route.get_untracked()
            == Route::Conversation(conversation.id.clone());
        let seen = open && lifecycle() == Lifecycle::Active;
        let was_busy = matches!(
            before,
            ConversationStatus::Running | ConversationStatus::Waiting
        );
        let title = match after {
            ConversationStatus::Waiting
                if before != ConversationStatus::Waiting =>
            {
                t!("等你确认")
            }
            ConversationStatus::Idle if was_busy => t!("回合完成"),
            ConversationStatus::Failed if was_busy => t!("回合失败"),
            _ => return,
        };
        if seen {
            return;
        }
        let notification = Notification::new(
            conversation.id.0.clone(),
            title.clone(),
            conversation.shown_title(),
        );
        let id = conversation.id.clone();
        self.task(async move {
            let shown = show_notification(notification).await;
            tracing::info!(
                "notification \"{}\" for {} shown: {}",
                title,
                id,
                shown
            );
        });
    }

    /// The status mark of `conversation`'s row (Antumi
    /// `.status-dot`): a spinner while it runs, a filled dot when it waits,
    /// failed or has news, and a faint ring when it is idle.
    pub(crate) fn status_mark(
        self,
        conversation: ReadSignal<Conversation>,
    ) -> impl IntoElement {
        let mark = move || conversation.with(|c| Mark::of(c.status, c.unread));
        view()
            .w(px(12.0))
            .h(px(12.0))
            .items_center()
            .justify_center()
            .label(move || {
                SharedString::from(mark().map_or_else(String::new, Mark::label))
            })
            .child(
                when(
                    move || mark() == Some(Mark::Running),
                    move || {
                        view()
                            .w(px(12.0))
                            .h(px(12.0))
                            .rounded(px(6.0))
                            .border_2()
                            .border_color(move || theme().border)
                            .border_t_color(token("status-running"))
                            .animate_spin()
                    },
                )
                .otherwise(move || {
                    view()
                        .w(px(9.0))
                        .h(px(9.0))
                        .rounded(px(5.0))
                        .border_1()
                        .border_color(move || {
                            mark().map_or_else(
                                || token("text-muted")().opacity(0.55),
                                Mark::color,
                            )
                        })
                        .bg(move || {
                            mark()
                                .map_or(AdaptiveColor::TRANSPARENT, Mark::color)
                        })
                }),
            )
    }

    /// `conversation`'s mark as a badge on the corner of its agent's
    /// avatar: nothing while it is idle and read, so only news shows.
    pub(crate) fn status_badge(
        self,
        conversation: ReadSignal<Conversation>,
    ) -> impl IntoElement {
        when(
            move || {
                conversation.with(|c| Mark::of(c.status, c.unread).is_some())
            },
            move || {
                view()
                    .absolute()
                    .right(px(-3.0))
                    .bottom(px(-3.0))
                    .p(px(1.5))
                    .rounded(px(8.0))
                    // The row under it may be raised: match the surface.
                    .bg(token("surface"))
                    .child(self.status_mark(conversation))
            },
        )
    }

    /// When `conversation` last changed, relative to now.
    pub(crate) fn ago(self, conversation: ReadSignal<Conversation>) -> String {
        let elapsed = self.now.get() - conversation.with(|c| c.updated_at);
        Ago(elapsed.max(0)).to_string()
    }
}
