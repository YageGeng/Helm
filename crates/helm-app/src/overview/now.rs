//! The overview's "now" tab: four figures over the cards of what waits
//! for the user and what goes on, all read from what the window already
//! holds (`docs/specs/M5-overview-schedules.md` §3).

use helm_protocol::model::{Conversation, ConversationStatus};
use helm_protocol::schedule::Schedule;
use nsh_base::theme;
use nsh_core::element::AdaptiveColor;
use nsh_core::prelude::*;
use nsh_core::t;

use crate::listing::Ago;
use crate::routines::When;
use crate::{BODY, SMALL, Titled, Workspace, token, ui};

/// One part of the tab: a figure and the card it filters to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Section {
    /// Waiting for an answer, or failed; with schedules whose last run
    /// failed unseen.
    Mine,
    Unread,
    Running,
    /// Schedules due soon.
    Next,
}

impl Section {
    /// Every section, in the order of the figures.
    const ALL: [Self; 4] =
        [Self::Mine, Self::Running, Self::Next, Self::Unread];

    /// Its name.
    fn caption(self) -> String {
        match self {
            Self::Mine => t!("等我处理"),
            Self::Unread => t!("未读"),
            Self::Running => t!("运行中"),
            Self::Next => t!("接下来"),
        }
    }

    /// Its color, which its figure shows when it holds anything: the
    /// same colors the conversation status dots use.
    fn hue(self) -> AdaptiveColor {
        match self {
            Self::Mine => token("warning")(),
            Self::Unread => theme().primary,
            Self::Running => token("status-running")(),
            Self::Next => token("info")(),
        }
    }

    /// Whether `conversation` is listed under it.
    fn holds(self, conversation: &Conversation) -> bool {
        match self {
            Self::Mine => matches!(
                conversation.status,
                ConversationStatus::Waiting | ConversationStatus::Failed
            ),
            Self::Unread => conversation.unread,
            Self::Running => conversation.status == ConversationStatus::Running,
            // Schedules, not chats.
            Self::Next => false,
        }
    }
}

/// What one section lists, worked out once per change and shared by its
/// figure and its card.
#[derive(Debug, Clone, Default, PartialEq)]
struct Held {
    /// Chats, most recently changed first.
    chats: Vec<Conversation>,
    /// Schedules: failed ones under Mine, those due in a day under Next.
    schedules: Vec<Schedule>,
}

impl Held {
    /// How many chats and schedules.
    fn len(&self) -> usize {
        self.chats.len() + self.schedules.len()
    }
}

impl Workspace {
    /// What `section` lists now.
    fn held(self, section: Section) -> Held {
        let mut chats: Vec<Conversation> = self.conversations.with(|all| {
            all.iter()
                .filter(|c| {
                    c.archived_at.is_none()
                        && c.parent_id.is_none()
                        && section.holds(c)
                })
                .cloned()
                .collect()
        });
        chats.sort_by_key(|c| std::cmp::Reverse(c.updated_at));
        let schedules = match section {
            Section::Mine => self.failed_schedules(),
            Section::Next => self.schedules_due_soon(),
            Section::Unread | Section::Running => Vec::new(),
        };
        Held { chats, schedules }
    }

    /// How many wait for the user: the sidebar's badge on 总览. Counted
    /// without copying, as the sidebar shows on every page.
    pub(crate) fn waiting_on_me(self) -> usize {
        let chats = self.conversations.with(|all| {
            all.iter()
                .filter(|c| {
                    c.archived_at.is_none()
                        && c.parent_id.is_none()
                        && Section::Mine.holds(c)
                })
                .count()
        });
        chats + self.failed_schedules().len()
    }

    /// The figures, then the cards: what to act on left, what to follow
    /// right. A pressed figure shows only its card until pressed again.
    pub(crate) fn now_panel(self) -> impl IntoElement {
        let focus = self.overview.focus;
        let [mine, running, next, unread] = Section::ALL
            .map(|section| (section, computed(move || self.held(section))));
        let card = move |(section, held): (Section, Memo<Held>)| {
            when(
                move || focus.get().is_none_or(|only| only == section),
                move || self.section_card(section, held),
            )
        };
        scroll().flex_1().child(
            view()
                .pb(px(24.0))
                .gap(px(16.0))
                .child(
                    view().flex_row().flex_wrap().gap(px(12.0)).children(
                        [mine, running, next, unread]
                            .map(|(section, held)| self.figure(section, held)),
                    ),
                )
                .child(
                    view()
                        .flex_row()
                        .items_start()
                        .gap(px(16.0))
                        .child(
                            view()
                                .flex_1()
                                .gap(px(16.0))
                                .child(card(mine))
                                .child(card(unread)),
                        )
                        .child(
                            view()
                                .flex_1()
                                .gap(px(16.0))
                                .child(card(running))
                                .child(card(next)),
                        ),
                ),
        )
    }

    /// The line under a figure: what its number is made of.
    fn figure_foot(self, section: Section, held: &Held) -> String {
        match section {
            Section::Mine if held.len() == 0 => t!("没有要处理的"),
            Section::Mine => {
                let waiting = held
                    .chats
                    .iter()
                    .filter(|c| c.status == ConversationStatus::Waiting)
                    .count();
                t!(
                    "%{waiting} 个等确认 · %{failed} 个失败",
                    waiting = waiting,
                    failed = held.len() - waiting
                )
            }
            Section::Running => match held.chats.first() {
                None => t!("没有运行中的"),
                Some(first) => first.shown_title(),
            },
            Section::Next => {
                match held.schedules.first().and_then(|s| s.next_run_at) {
                    Some(at) => {
                        t!("下一个 %{at}", at = When(at, self.now.get()))
                    }
                    None => t!("没有安排"),
                }
            }
            Section::Unread => match held.chats.first() {
                None => t!("全部已读"),
                Some(latest) => t!(
                    "最新 %{ago}",
                    ago = Ago(self.now.get() - latest.updated_at)
                ),
            },
        }
    }

    /// One figure: its count large, its foot under it; pressing it shows
    /// only its card.
    fn figure(self, section: Section, held: Memo<Held>) -> impl IntoElement {
        let focus = self.overview.focus;
        let chosen = move || focus.get() == Some(section);
        view()
            .flex_1()
            .min_w(px(160.0))
            .p(px(14.0))
            .gap(px(4.0))
            .rounded(px(10.0))
            .border_1()
            .border_color(move || {
                if chosen() {
                    theme().primary
                } else {
                    theme().border
                }
            })
            .bg(token("surface"))
            .hover(|s| s.bg(token("fill")))
            .label(section.caption())
            .on_press(move || {
                focus.update(|only| {
                    *only = (*only != Some(section)).then_some(section);
                })
            })
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        view()
                            .w(px(8.0))
                            .h(px(8.0))
                            .rounded(px(4.0))
                            .bg(move || section.hue()),
                    )
                    .child(
                        text(section.caption())
                            .text_size(px(SMALL))
                            .text_color(token("text-muted")),
                    ),
            )
            .child(
                text(move || held.with(Held::len).to_string())
                    .text_size(px(24.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .tabular_nums()
                    // Colored only while there is something to see.
                    .text_color(move || {
                        if held.with(Held::len) > 0 {
                            section.hue()
                        } else {
                            theme().foreground
                        }
                    }),
            )
            .child(
                text(move || held.with(|held| self.figure_foot(section, held)))
                    .text_size(px(SMALL))
                    .text_color(token("text-3"))
                    .truncate(),
            )
    }

    /// A section's card: its chats and schedules, each opening on a
    /// press; the unread one can mark them all read.
    fn section_card(
        self,
        section: Section,
        held: Memo<Held>,
    ) -> impl IntoElement {
        let empty = match section {
            Section::Mine => t!("没有等你处理的会话"),
            Section::Unread => t!("没有未读的会话"),
            Section::Running => t!("没有运行中的会话"),
            Section::Next => t!("没有安排的定时"),
        };
        let all_read = move || {
            for conversation in held.with_untracked(|held| held.chats.clone()) {
                self.mark_read(conversation.id);
            }
        };
        ui::card_section(
            section.caption(),
            view()
                .gap(px(2.0))
                .child(when(
                    move || {
                        section == Section::Unread
                            && held.with(|held| !held.chats.is_empty())
                    },
                    move || {
                        view().self_end().child(ui::button(
                            t!("全部标为已读"),
                            None,
                            ui::Tone::Plain,
                            all_read,
                        ))
                    },
                ))
                .child(when(
                    move || held.with(Held::len) == 0,
                    move || ui::empty_note(empty.clone()),
                ))
                .child(each(
                    move || held.with(|held| held.chats.clone()),
                    |conversation| conversation.id.clone(),
                    move |conversation, _| self.section_row(conversation),
                ))
                .child(each(
                    move || held.with(|held| held.schedules.clone()),
                    |schedule| schedule.id.clone(),
                    move |schedule, _| self.schedule_section_row(schedule),
                )),
        )
    }

    /// A conversation in a card: its mark, title, agent and state or age.
    fn section_row(
        self,
        conversation: ReadSignal<Conversation>,
    ) -> impl IntoElement {
        let id = conversation.with_untracked(|c| c.id.clone());
        view()
            .px(px(8.0))
            .py(px(6.0))
            .flex_row()
            .items_center()
            .gap(px(10.0))
            .rounded(px(6.0))
            .hover(|s| s.bg(token("fill")))
            .label(move || {
                SharedString::from(t!(
                    "打开：%{title}",
                    title = conversation.with(Titled::shown_title)
                ))
            })
            .on_press(move || self.open_conversation(id.clone()))
            .child(self.status_mark(conversation))
            .child(
                text(move || conversation.with(Titled::shown_title))
                    .flex_1()
                    .text_size(px(BODY))
                    .truncate(),
            )
            .child(
                text(move || {
                    conversation.with(|c| {
                        format!(
                            "{} · {} · {}",
                            self.agent_called(&c.agent_id),
                            t!(c.status.label()),
                            Ago(self.now.get() - c.updated_at)
                        )
                    })
                })
                .text_size(px(SMALL))
                .text_color(token("text-muted")),
            )
    }

    /// A schedule in a card: its title, and its failure or next run;
    /// pressing it opens it on the schedules page.
    fn schedule_section_row(
        self,
        schedule: ReadSignal<Schedule>,
    ) -> impl IntoElement {
        let id = schedule.with_untracked(|s| s.id.clone());
        view()
            .px(px(8.0))
            .py(px(6.0))
            .flex_row()
            .items_center()
            .gap(px(10.0))
            .rounded(px(6.0))
            .hover(|s| s.bg(token("fill")))
            .label(move || {
                SharedString::from(t!(
                    "打开定时：%{title}",
                    title = schedule.with(|s| s.title.clone())
                ))
            })
            .on_press(move || self.open_schedule(id.clone()))
            .child(
                view()
                    .text_color(token("text-muted"))
                    .child(crate::Icon::Clock),
            )
            .child(
                text(move || schedule.with(|s| s.title.clone()))
                    .flex_1()
                    .text_size(px(BODY))
                    .truncate(),
            )
            .child(
                text(move || {
                    schedule.with(|s| match (&s.last_run, s.next_run_at) {
                        (Some(run), _)
                            if run.status
                                == helm_protocol::schedule::RunStatus::Failed
                                && !run.seen =>
                        {
                            t!("运行失败")
                        }
                        (_, Some(at)) => When(at, self.now.get()).to_string(),
                        _ => String::new(),
                    })
                })
                .text_size(px(SMALL))
                .text_color(token("text-muted")),
            )
    }
}
