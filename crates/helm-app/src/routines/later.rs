//! 预约发送: the composer's message, sent to its chat at a chosen time
//! as a one-off schedule (§5.2).

use helm_protocol::core::NewSchedule;
use helm_protocol::model::ConversationId;
use helm_protocol::schedule::{ClockTime, ScheduleSpec, ScheduleTarget};
use jiff::tz::TimeZone;
use nsh_base::{input, theme};
use nsh_core::element::AdaptiveColor;
use nsh_core::prelude::*;
use nsh_core::t;

use super::{LocalTime, When};
use crate::chat::ChatPane;
use crate::ui::{self, Tone};
use crate::{BODY, Icon, SMALL, Workspace, token};

/// The message being scheduled and when.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct LaterDraft {
    /// The chat it goes to; its composers are cleared once it is kept.
    conversation_id: ConversationId,
    text: String,
    /// `YYYY-MM-DD HH:MM`.
    at: String,
}

/// The next `hour:00` after `after`, in the local zone.
fn next_clock(hour: i8, after: i64) -> Option<i64> {
    ScheduleSpec::Daily {
        time: ClockTime::new(hour, 0)?,
    }
    .next_after(after, &TimeZone::system())
}

impl ChatPane {
    /// Opens 预约发送 on the composer's text; nothing without text.
    pub(crate) fn schedule_draft(self) {
        let text = self.draft.get_untracked().trim().to_owned();
        let Some(conversation_id) = self.open_id_untracked() else {
            return;
        };
        if text.is_empty() {
            self.notice.set(Some(t!("先写下要预约发送的消息")));
            return;
        }
        let now = crate::listing::now_ms();
        self.workspace.routines.later.set(Some(LaterDraft {
            conversation_id,
            text,
            at: LocalTime(now + 3_600_000).to_string(),
        }));
    }
}

impl Workspace {
    /// Keeps the draft as a one-off message schedule; the composer is
    /// cleared once the core took it.
    fn schedule_later(self) {
        let later = self.routines.later;
        let Some(draft) = later.get_untracked() else {
            return;
        };
        let at = match draft.at.parse::<LocalTime>() {
            Ok(at) => at.0,
            Err(why) => {
                self.routines.notice.set(Some(why));
                return;
            }
        };
        let chat = draft.conversation_id.clone();
        self.request(
            NewSchedule {
                title: String::new(),
                spec: ScheduleSpec::Once { at },
                target: ScheduleTarget::Message {
                    conversation_id: draft.conversation_id,
                    text: draft.text,
                },
            },
            self.routines.notice,
            move |workspace, schedule| {
                tracing::info!("message scheduled as {}", schedule.id);
                workspace.schedule_changed(schedule);
                for pane in workspace.showing(&chat) {
                    pane.draft.set(String::new());
                }
                later.set(None);
            },
        );
    }

    /// The 预约发送 dialog: presets, a date and time, and confirm.
    pub(crate) fn later_dialog(self) -> impl IntoElement {
        let later = self.routines.later;
        let notice = self.routines.notice;
        let close = move || {
            notice.set(None);
            later.set(None);
        };
        let set_at = move |at: i64| {
            later.update(|d| {
                if let Some(d) = d {
                    d.at = LocalTime(at).to_string();
                }
            })
        };
        let preset =
            move |name: &'static str, at: Box<dyn Fn() -> Option<i64>>| {
                ui::button(t!(name), None, Tone::Plain, move || {
                    if let Some(at) = at() {
                        set_at(at);
                    }
                })
            };
        let now = crate::listing::now_ms;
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
                    .w(px(420.0))
                    .p(px(20.0))
                    .gap(px(12.0))
                    .rounded(px(14.0))
                    .border_1()
                    .border_color(move || theme().border)
                    .bg(token("surface"))
                    .shadow_2xl()
                    .label(t!("预约发送对话框"))
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .child(
                                text(t!("预约发送"))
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
                        text(move || {
                            later.with(|d| {
                                d.as_ref()
                                    .map(|d| d.text.clone())
                                    .unwrap_or_default()
                            })
                        })
                        .text_size(px(SMALL))
                        .text_color(token("text-muted"))
                        .truncate(),
                    )
                    .child(
                        view()
                            .flex_row()
                            .flex_wrap()
                            .gap(px(8.0))
                            .child(preset(
                                "1 小时后",
                                Box::new(move || Some(now() + 3_600_000)),
                            ))
                            .child(preset(
                                "今晚 22:00",
                                Box::new(move || next_clock(22, now())),
                            ))
                            .child(preset(
                                "明早 09:00",
                                Box::new(move || {
                                    next_clock(9, next_clock(0, now())? - 1)
                                }),
                            )),
                    )
                    .child(
                        input()
                            .w_full()
                            .label(t!("发送时间"))
                            .placeholder("2026-01-31 09:00")
                            .text_size(px(BODY))
                            .value(move || {
                                later.with(|d| {
                                    d.as_ref()
                                        .map(|d| d.at.clone())
                                        .unwrap_or_default()
                                })
                            })
                            .on_change(move |text: &str| {
                                later.update(|d| {
                                    if let Some(d) = d {
                                        d.at = text.to_owned();
                                    }
                                })
                            }),
                    )
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap(px(12.0))
                            .child(
                                text(move || {
                                    notice.get().unwrap_or_else(|| {
                                        later.with(|d| {
                                            match d.as_ref().map(|d| {
                                                d.at.parse::<LocalTime>()
                                            }) {
                                                Some(Ok(at)) => t!(
                                                    "将在 %{at} 发送",
                                                    at = When(
                                                        at.0,
                                                        self.now.get()
                                                    )
                                                ),
                                                Some(Err(why)) => why,
                                                None => String::new(),
                                            }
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
                                t!("预约"),
                                None,
                                Tone::Primary,
                                move || self.schedule_later(),
                            )),
                    ),
            )
    }
}
