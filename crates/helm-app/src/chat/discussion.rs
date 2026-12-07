//! Discussions in the app (`docs/specs/M5-agents.md` §7.3): the dialog
//! that starts one, each speech with its speaker, a line between rounds,
//! the chair's summary as a card, and the speakers in the `@` list.

use helm_protocol::discussion::{
    DEFAULT_ROUNDS, Discussion, GetDiscussion, MAX_SPEAKERS, NewDiscussion,
    Speaker, Speech,
};
use helm_protocol::model::{ChatContent, ConversationId, ConversationKind};
use nsh_base::{input, text_view, theme};
use nsh_core::LineHeight;
use nsh_core::element::AdaptiveColor;
use nsh_core::prelude::*;
use nsh_core::t;

use super::ChatPane;
use super::markdown;
use crate::ui::{self, Tone};
use crate::{BODY, Icon, SMALL, Workspace, token};

/// The rounds the dialog offers.
const ROUNDS: [(u32, &str); 5] = [
    (1, "1 轮"),
    (2, "2 轮"),
    (3, "3 轮"),
    (4, "4 轮"),
    (5, "5 轮"),
];

/// What the new-discussion dialog holds.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DiscussionDraft {
    title: String,
    chair: Speaker,
    members: Vec<Speaker>,
    rounds: u32,
    /// Numbers the members added here, for their keys.
    added: usize,
}

impl DiscussionDraft {
    /// A draft of two members and a chair on `agent_id`.
    fn new(agent_id: &str) -> Self {
        let mut draft = Self {
            title: String::new(),
            chair: Self::speaker(t!("主持人"), agent_id),
            members: Vec::new(),
            rounds: DEFAULT_ROUNDS,
            added: 0,
        };
        draft.add(agent_id);
        draft.add(agent_id);
        draft
    }

    /// A speaker called `name` on `agent_id`.
    fn speaker(name: String, agent_id: &str) -> Speaker {
        Speaker {
            id: String::new(),
            name,
            agent_id: agent_id.to_owned(),
            options: serde_json::json!({}),
            role: String::new(),
            conversation_id: None,
        }
    }

    /// Adds a member, named by its number.
    fn add(&mut self, agent_id: &str) {
        self.added += 1;
        let mut member =
            Self::speaker(t!("成员 %{n}", n = self.added), agent_id);
        // Only a key for the rows: the core gives the real id.
        member.id = format!("new-{}", self.added);
        self.members.push(member);
    }

    /// The speaker `key` names: the chair for `None`, else a member.
    fn seated(&self, key: Option<&str>) -> Option<&Speaker> {
        match key {
            None => Some(&self.chair),
            Some(key) => self.members.iter().find(|m| m.id == key),
        }
    }

    /// The speaker `key` names, to change: the chair for `None`, else a
    /// member.
    fn seat(&mut self, key: Option<&str>) -> Option<&mut Speaker> {
        match key {
            None => Some(&mut self.chair),
            Some(key) => self.members.iter_mut().find(|m| m.id == key),
        }
    }
}

impl From<DiscussionDraft> for NewDiscussion {
    fn from(draft: DiscussionDraft) -> Self {
        NewDiscussion::builder()
            .title(draft.title)
            .chair(draft.chair)
            .members(draft.members)
            .max_rounds(draft.rounds)
            .build()
    }
}

impl Workspace {
    /// Opens the new-discussion dialog on the first installed agent.
    pub(crate) fn open_discussion_dialog(self) {
        let agent_id = self.agents.with_untracked(|agents| {
            agents
                .iter()
                .find(|a| a.available)
                .map(|a| a.id.clone())
                .unwrap_or_default()
        });
        self.agent_menu.set(false);
        self.discussion_draft
            .set(Some(DiscussionDraft::new(&agent_id)));
    }

    /// Creates the drafted discussion in the project "new conversation"
    /// is set to, and opens it.
    fn create_discussion(self) {
        let Some(draft) = self.discussion_draft.get_untracked() else {
            return;
        };
        let mut new = NewDiscussion::from(draft);
        new.project_id = self.new_in.get_untracked();
        self.task(async move {
            let Some(client) = self.client() else {
                return;
            };
            match client.call(new).await {
                Ok(conversation) => {
                    tracing::info!("created discussion {}", conversation.id);
                    self.discussion_draft.set(None);
                    self.refresh().await;
                    self.open_conversation(conversation.id);
                }
                Err(error) => {
                    tracing::warn!("creating a discussion failed: {}", error);
                    self.discussion_note.set(Some(error.to_string()));
                }
            }
        });
    }

    /// The rows of one speaker: name, role, agent, and 移除 for a member.
    fn speaker_rows(self, key: Option<String>) -> impl IntoElement {
        let draft = self.discussion_draft;
        let member = key.is_some();
        let key = stored(key);
        // `Stored::with` reads untracked: the key is taken out first so
        // that the draft read after it is tracked.
        let read = move |pick: fn(&Speaker) -> String| {
            move || {
                let key = key.get();
                draft
                    .with(|d| {
                        d.as_ref()
                            .and_then(|d| d.seated(key.as_deref()))
                            .map(pick)
                    })
                    .unwrap_or_default()
            }
        };
        let write = move |change: &dyn Fn(&mut Speaker)| {
            let key = key.get();
            draft.update(|d| {
                if let Some(speaker) =
                    d.as_mut().and_then(|d| d.seat(key.as_deref()))
                {
                    change(speaker);
                }
            })
        };
        let field = move |name: &'static str,
                          pick: fn(&Speaker) -> String,
                          put: fn(&mut Speaker, String)| {
            input()
                .label(t!(name))
                .placeholder(t!(name))
                .text_size(px(SMALL))
                .flex_1()
                .value(read(pick))
                .on_change(move |text: &str| {
                    write(&|speaker| put(speaker, text.to_owned()))
                })
        };
        view()
            .p(px(10.0))
            .gap(px(8.0))
            .rounded(px(8.0))
            .bg(token("fill"))
            .child(
                view()
                    .flex_row()
                    .gap(px(8.0))
                    .child(field(
                        "发言人名字",
                        |s| s.name.clone(),
                        |s, text| s.name = text,
                    ))
                    .child(field(
                        "立场",
                        |s| s.role.clone(),
                        |s, text| s.role = text,
                    ))
                    .child(when(member, move || {
                        ui::tool(
                            Icon::Trash,
                            t!("移除成员"),
                            26.0,
                            move || {
                                key.with(|key| {
                                    draft.update(|d| {
                                        if let (Some(d), Some(key)) = (d, key) {
                                            d.members.retain(|m| m.id != *key);
                                        }
                                    })
                                })
                            },
                        )
                    })),
            )
            .child(view().flex_row().flex_wrap().gap(px(6.0)).child(each(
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
                    ui::chip(
                        agent.name,
                        move || read(|s| s.agent_id.clone())() == chosen,
                        move || write(&|speaker| speaker.agent_id = id.clone()),
                    )
                },
            )))
    }

    /// The new-discussion dialog: title, chair, 2-5 members, rounds.
    pub(crate) fn discussion_dialog(self) -> impl IntoElement {
        let draft = self.discussion_draft;
        let close = move || {
            draft.set(None);
            self.discussion_note.set(None);
        };
        let section = |name: String| {
            text(name)
                .text_size(px(SMALL))
                .font_weight(FontWeight::MEDIUM)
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
                    .w(px(720.0))
                    .h(px(680.0))
                    .rounded(px(14.0))
                    .border_1()
                    .border_color(move || theme().border)
                    .bg(token("surface"))
                    .shadow_2xl()
                    .label(t!("新建群聊对话框"))
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .px(px(24.0))
                            .pt(px(18.0))
                            .pb(px(8.0))
                            .child(
                                text(t!("新建群聊"))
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
                                    input()
                                        .label(t!("群聊标题（可不填）"))
                                        .placeholder(t!("群聊标题（可不填）"))
                                        .text_size(px(BODY))
                                        .w_full()
                                        .value(move || {
                                            draft.with(|d| {
                                                d.as_ref()
                                                    .map(|d| d.title.clone())
                                                    .unwrap_or_default()
                                            })
                                        })
                                        .on_change(move |text: &str| {
                                            draft.update(|d| {
                                                if let Some(d) = d {
                                                    d.title = text.to_owned();
                                                }
                                            })
                                        }),
                                )
                                .child(section(t!("主持人")))
                                .child(self.speaker_rows(None))
                                .child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .child(
                                            section(t!("成员（2 到 5 位）"))
                                                .flex_1(),
                                        )
                                        .child(when(
                                            move || {
                                                draft.with(|d| {
                                                    d.as_ref().is_some_and(
                                                        |d| {
                                                            d.members.len()
                                                                < MAX_SPEAKERS
                                                        },
                                                    )
                                                })
                                            },
                                            move || {
                                                ui::button(
                                                    t!("添加成员"),
                                                    Some(Icon::Plus),
                                                    Tone::Ghost,
                                                    move || {
                                                        draft.update(|d| {
                                                            if let Some(d) = d {
                                                                let agent = d
                                                                    .chair
                                                                    .agent_id
                                                                    .clone();
                                                                d.add(&agent);
                                                            }
                                                        })
                                                    },
                                                )
                                            },
                                        )),
                                )
                                .child(each(
                                    move || {
                                        draft.with(|d| {
                                            d.as_ref()
                                                .map(|d| {
                                                    d.members
                                                        .iter()
                                                        .map(|m| m.id.clone())
                                                        .collect::<Vec<_>>()
                                                })
                                                .unwrap_or_default()
                                        })
                                    },
                                    |id| id.clone(),
                                    move |id, _| {
                                        self.speaker_rows(Some(
                                            id.get_untracked(),
                                        ))
                                    },
                                ))
                                .child(section(t!("每次讨论的轮数")))
                                .child(view().flex_row().child(ui::segmented(
                                    &ROUNDS,
                                    move || {
                                        draft.with(|d| {
                                            d.as_ref()
                                                .map_or(DEFAULT_ROUNDS, |d| {
                                                    d.rounds
                                                })
                                        })
                                    },
                                    move |rounds| {
                                        draft.update(|d| {
                                            if let Some(d) = d {
                                                d.rounds = rounds;
                                            }
                                        })
                                    },
                                ))),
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
                                    self.discussion_note
                                        .get()
                                        .unwrap_or_default()
                                })
                                .flex_1()
                                .text_size(px(SMALL))
                                .text_color(token("warning")),
                            )
                            .child(ui::button(
                                t!("取消"),
                                None,
                                Tone::Ghost,
                                close,
                            ))
                            .child(ui::button(
                                t!("创建群聊"),
                                None,
                                Tone::Primary,
                                move || self.create_discussion(),
                            )),
                    ),
            )
    }
}

impl ChatPane {
    /// Loads conversation `id`'s discussion when it is one.
    pub(crate) fn load_discussion(self, id: ConversationId) {
        self.discussion.set(None);
        let is_discussion =
            self.workspace.conversations.with_untracked(|all| {
                all.iter().any(|c| {
                    c.id == id && c.kind == ConversationKind::Discussion
                })
            });
        if !is_discussion {
            return;
        }
        let get = GetDiscussion {
            conversation_id: id.clone(),
        };
        self.workspace
            .request(get, self.notice, move |_, discussion| {
                if self.open_id_untracked().as_ref() == Some(&id) {
                    self.discussion.set(Some(discussion));
                }
            });
    }

    /// The `@` candidates of the open discussion matching `query`:
    /// 所有人, then its speakers; `None` outside a discussion.
    pub(crate) fn speaker_mentions(self, query: &str) -> Option<Vec<String>> {
        let query = query.to_lowercase();
        self.discussion.with_untracked(|discussion| {
            let discussion: &Discussion = discussion.as_ref()?;
            // `@所有人` / `@everyone`: the core takes either.
            let names = std::iter::once(t!("所有人")).chain(
                discussion
                    .members
                    .iter()
                    .chain(std::iter::once(&discussion.chair))
                    .map(|s| s.name.clone()),
            );
            Some(
                names
                    .filter(|name| name.to_lowercase().contains(&query))
                    .collect(),
            )
        })
    }

    /// Who speaks in the open discussion, each with its agent; nothing
    /// outside a discussion.
    pub(crate) fn speakers_line(self) -> impl IntoElement {
        // Built once per change, read by both closures below.
        let line = computed(move || {
            self.discussion.with(|discussion| {
                let discussion = discussion.as_ref()?;
                let who = |s: &Speaker| {
                    format!(
                        "{}（{}）",
                        s.name,
                        self.workspace.agent_called(&s.agent_id)
                    )
                };
                let members: Vec<String> =
                    discussion.members.iter().map(who).collect();
                Some(t!(
                    "主持：%{chair} · 成员：%{members}",
                    chair = who(&discussion.chair),
                    members = members.join("、")
                ))
            })
        });
        when(
            move || line.with(Option::is_some),
            move || {
                text(move || line.get().unwrap_or_default())
                    .text_size(px(SMALL))
                    .text_color(token("text-muted"))
            },
        )
    }

    /// One speech: a line naming the round when it opens one, then the
    /// speaker's letter, name and words; the chair's summary as a card.
    pub(crate) fn speech_row(
        self,
        seq: i64,
        content: Option<ChatContent>,
    ) -> impl IntoElement {
        let Some(ChatContent::Speech(speech)) = content else {
            return view().into_element();
        };
        // The round of the nearest loaded speech before this one; what
        // the user said in between does not split a round.
        let earlier = self.log.with(|log| {
            (0..seq)
                .rev()
                .map_while(|seq| log.get(seq))
                .find(|item| item.kind == "speech")
                .and_then(|item| match ChatContent::try_from(item) {
                    Ok(ChatContent::Speech(before)) => before.round,
                    _ => None,
                })
        });
        // The first speech of a round opens it with a line.
        let opens = speech.round.filter(|round| earlier != Some(*round));
        let Speech {
            name,
            text: said,
            summary,
            ..
        } = speech;
        let letter: String =
            name.chars().next().map(String::from).unwrap_or_default();
        let words = text_view()
            .markdown(move || {
                Some(SharedString::from(markdown::hard_breaks(&said)))
            })
            .selectable(true)
            .gap(px(8.0))
            .text_size(px(BODY))
            .line_height(LineHeight::Multiple(1.7));
        if summary {
            return ui::card_section(
                t!("主持人总结 · %{name}", name = name),
                words,
            )
            .into_element();
        }
        view()
            .gap(px(8.0))
            .child(opens.map(|round| {
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        view().flex_1().h(px(1.0)).bg(move || theme().border),
                    )
                    .child(
                        text(t!("第 %{n} 轮", n = round))
                            .text_size(px(SMALL))
                            .text_color(token("text-muted")),
                    )
                    .child(
                        view().flex_1().h(px(1.0)).bg(move || theme().border),
                    )
            }))
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .label(t!("发言：%{name}", name = name))
                    .child(
                        view()
                            .w(px(24.0))
                            .h(px(24.0))
                            .rounded(px(12.0))
                            .items_center()
                            .justify_center()
                            .bg(token("fill-2"))
                            .child(
                                text(letter)
                                    .text_size(px(SMALL))
                                    .font_weight(FontWeight::MEDIUM),
                            ),
                    )
                    .child(
                        text(name)
                            .text_size(px(BODY))
                            .font_weight(FontWeight::MEDIUM),
                    ),
            )
            .child(words)
            .into_element()
    }
}
