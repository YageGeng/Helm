//! Ctrl+K search (`docs/specs/M3-tasks.md` §6.3), Antumi's
//! `search-palette.ts`: one box over conversations, tasks and the files
//! of the folder in view, ranked as Antumi ranks them.

use helm_protocol::model::{ConversationKind, TaskId, TaskStatus};
use nsh_base::{CommandEntry, CommandItem, command, theme};
use nsh_core::element::overlay;
use nsh_core::prelude::*;
use nsh_core::t;
use typed_builder::TypedBuilder;

use crate::Titled;
use crate::shortcuts::Action;
use crate::workbench::PanelTab;
use crate::{Route, SMALL, Workspace, token, ui};

/// Entries of each kind shown under "all".
const PER_KIND_IN_ALL: usize = 5;
/// Entries shown of one kind on its own.
const PER_KIND: usize = 50;
/// Entries shown before anything is typed.
const RECENT: usize = 8;

/// What an entry opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Conversation,
    Task,
    File,
}

impl Kind {
    /// Every kind, in Antumi's order.
    const ALL: [Self; 3] = [Self::Conversation, Self::Task, Self::File];

    /// Its section's name.
    fn label(self) -> String {
        match self {
            Self::Conversation => t!("会话"),
            Self::Task => t!("任务"),
            Self::File => t!("文件"),
        }
    }

    /// The prefix of its entries' keys.
    fn prefix(self) -> &'static str {
        match self {
            Self::Conversation => "c",
            Self::Task => "t",
            Self::File => "f",
        }
    }
}

/// The tab of the search box: every kind, or one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Category {
    All,
    Only(Kind),
}

impl Category {
    /// The tabs, in order.
    const ALL: [Self; 4] = [
        Self::All,
        Self::Only(Kind::Conversation),
        Self::Only(Kind::Task),
        Self::Only(Kind::File),
    ];

    /// The tab's name.
    fn label(self) -> String {
        match self {
            Self::All => t!("全部"),
            Self::Only(kind) => kind.label(),
        }
    }

    /// Whether it shows entries of `kind`.
    fn includes(self, kind: Kind) -> bool {
        self == Self::All || self == Self::Only(kind)
    }

    /// The entries it shows: best first, then newest, a few of each kind
    /// under "all", the kind with the best match first, so Return opens
    /// what was most likely meant.
    pub(crate) fn sections(self, entries: &[Entry]) -> Vec<Entry> {
        let limit = if self == Self::All {
            PER_KIND_IN_ALL
        } else {
            PER_KIND
        };
        let mut sections: Vec<Vec<Entry>> = Kind::ALL
            .into_iter()
            .filter(|kind| self.includes(*kind))
            .map(|kind| {
                let mut found: Vec<Entry> = entries
                    .iter()
                    .filter(|entry| entry.kind == kind)
                    .cloned()
                    .collect();
                found.sort_by(|a, b| {
                    b.score.cmp(&a.score).then(b.at.cmp(&a.at))
                });
                found.truncate(limit);
                found
            })
            .filter(|found| !found.is_empty())
            .collect();
        // A stable sort keeps Antumi's kind order among equal best scores.
        sections.sort_by_key(|found| {
            std::cmp::Reverse(found.first().map_or(0, |entry| entry.score))
        });
        sections.into_iter().flatten().collect()
    }
}

/// One row of the search box.
#[derive(Debug, Clone, PartialEq, TypedBuilder)]
pub(crate) struct Entry {
    /// What it opens.
    kind: Kind,
    /// The conversation's or task's id, or the file's path.
    #[builder(setter(into))]
    id: String,
    /// What the row shows.
    #[builder(setter(into))]
    title: String,
    /// The muted text after the title: the project, the folder.
    #[builder(default, setter(into))]
    detail: String,
    /// When it last changed, for ties.
    #[builder(default)]
    at: i64,
    /// How well it matches the query ([`match_score`]).
    #[builder(default)]
    score: u8,
}

impl Entry {
    /// Its key in the list: kind and id, so ids of two kinds never meet.
    fn key(&self) -> String {
        format!("{}:{}", self.kind.prefix(), self.id)
    }
}

impl From<&Entry> for CommandItem {
    fn from(entry: &Entry) -> Self {
        CommandItem::new(entry.key(), entry.title.clone())
            .group(entry.kind.label())
            .keywords([entry.detail.clone()])
    }
}

/// How well `text` answers `query`, Antumi's `matchScore` doubled to stay
/// whole: 0 when a word of the query is missing; 6 when the text starts
/// with the query, 4 when one of its words starts with the query's first
/// word, else 2.
pub(crate) fn match_score(text: &str, query: &str) -> u8 {
    let needle = query.trim().to_lowercase();
    let lower = text.to_lowercase();
    let mut words = needle.split_whitespace();
    let Some(first) = words.next() else {
        return 0;
    };
    if !lower.contains(first) || !words.all(|word| lower.contains(word)) {
        return 0;
    }
    if lower.starts_with(&needle) {
        return 6;
    }
    let boundary = |c: char| c.is_whitespace() || "/_.-·".contains(c);
    let starts_word = lower.match_indices(first).any(|(at, _)| {
        lower
            .get(..at)
            .and_then(|before| before.chars().next_back())
            .is_none_or(boundary)
    });
    if starts_word { 4 } else { 2 }
}

/// The search box's state.
#[derive(Clone, Copy, TypedBuilder)]
pub(crate) struct Search {
    /// The box is open.
    #[builder(default = signal(false))]
    pub(crate) open: Signal<bool>,
    /// What is typed.
    #[builder(default = signal(String::new()))]
    query: Signal<String>,
    /// The tab chosen.
    #[builder(default = signal(Category::All))]
    category: Signal<Category>,
}

impl Workspace {
    /// Opens the search box, empty, and lists the files of the folder in
    /// view for it.
    pub(crate) fn open_search(self) {
        self.search.query.set(String::new());
        self.search.category.set(Category::All);
        self.search.open.set(true);
        if let Some(dir) = self.work_dir() {
            self.load_files(dir);
        }
    }

    /// Every entry answering `query`; with nothing typed, the open
    /// conversations and tasks touched last.
    fn search_entries(self, query: &str) -> Vec<Entry> {
        let typed = !query.trim().is_empty();
        let conversations: Vec<Entry> = self.conversations.with(|all| {
            all.iter()
                .filter(|c| {
                    c.kind == ConversationKind::Chat
                        && c.archived_at.is_none()
                        && c.parent_id.is_none()
                })
                .filter_map(|c| {
                    let project = c
                        .project_id
                        .as_ref()
                        .map(|id| self.project_name(id))
                        .unwrap_or_default();
                    let score = match_score(&c.title, query)
                        .max(match_score(&project, query).saturating_sub(1));
                    (!typed || score > 0).then(|| {
                        Entry::builder()
                            .kind(Kind::Conversation)
                            .id(c.id.0.clone())
                            .title(c.shown_title())
                            .detail(project)
                            .at(c.updated_at)
                            .score(score)
                            .build()
                    })
                })
                .collect()
        });
        let tasks: Vec<Entry> = self.tasks.with(|all| {
            all.iter()
                .filter(|task| {
                    typed
                        || !matches!(
                            task.status,
                            TaskStatus::Done | TaskStatus::Abandoned
                        )
                })
                .filter_map(|task| {
                    let project = self.project_name(&task.project_id);
                    let short: String =
                        task.id.to_string().chars().take(8).collect();
                    let by_id = if match_score(&short, query) == 6 {
                        6
                    } else {
                        0
                    };
                    let score = match_score(&task.title, query)
                        .max(match_score(&project, query).saturating_sub(1))
                        .max(by_id);
                    (!typed || score > 0).then(|| {
                        Entry::builder()
                            .kind(Kind::Task)
                            .id(task.id.to_string())
                            .title(task.title.clone())
                            .detail(project)
                            .at(task.updated_at)
                            .score(score)
                            .build()
                    })
                })
                .collect()
        });
        if !typed {
            let mut recent: Vec<Entry> =
                conversations.into_iter().chain(tasks).collect();
            recent.sort_by_key(|entry| std::cmp::Reverse(entry.at));
            recent.truncate(RECENT);
            return recent;
        }
        let files = self.bench.files.with(|paths| {
            paths
                .iter()
                .filter_map(|path| {
                    let score = match_score(path, query);
                    (score > 0).then(|| {
                        let (folder, name) =
                            path.rsplit_once('/').unwrap_or(("", path));
                        Entry::builder()
                            .kind(Kind::File)
                            .id(path.clone())
                            .title(name)
                            .detail(folder)
                            .score(score)
                            .build()
                    })
                })
                .collect::<Vec<_>>()
        });
        conversations
            .into_iter()
            .chain(tasks)
            .chain(files)
            .collect()
    }

    /// The rows the search box shows now.
    fn search_rows(self) -> Vec<Entry> {
        let query = self.search.query.get();
        let category = self.search.category.get();
        let entries = self.search_entries(&query);
        if query.trim().is_empty() {
            return entries
                .into_iter()
                .filter(|entry| category.includes(entry.kind))
                .collect();
        }
        category.sections(&entries)
    }

    /// Opens what the row keyed `key` names, closing the box.
    fn choose(self, key: &str) {
        self.search.open.set(false);
        let Some((prefix, id)) = key.split_once(':') else {
            return;
        };
        tracing::info!("search opens {}", key);
        match prefix {
            "c" => self.open_conversation(
                helm_protocol::model::ConversationId(id.to_owned()),
            ),
            "t" => self.route.set(Route::Task(TaskId(id.to_owned()))),
            _ => {
                self.inspector_note.set(None);
                self.bench.tab.set(PanelTab::Files);
                self.inspector_open.set(true);
                self.open_file(id.to_owned());
            }
        }
    }

    /// The search box over a dimmed window (Antumi `.search-palette`):
    /// the tabs, then the field and the ranked rows.
    pub(crate) fn search_dialog(self) -> impl IntoElement {
        let close = move || self.search.open.set(false);
        overlay()
            .inset_0()
            .on_cancel(close)
            .child(
                view()
                    .absolute()
                    .inset_0()
                    .bg(nsh_core::Hsla::black().opacity(0.38))
                    .on_press(close),
            )
            .child(
                view()
                    .absolute()
                    .inset_0()
                    .items_center()
                    .pt(px(96.0))
                    .child(
                    view()
                        .w(px(640.0))
                        .h(px(440.0))
                        .rounded(px(14.0))
                        .bg(token("surface"))
                        .border_1()
                        .border_color(move || theme().border)
                        .shadow_2xl()
                        .overflow_hidden()
                        .label(t!("搜索"))
                        .child(
                            view()
                                .flex_row()
                                .gap(px(4.0))
                                .px(px(12.0))
                                .pt(px(12.0))
                                .child(Category::ALL.map(|category| {
                                    ui::chip(
                                        category.label(),
                                        move || {
                                            self.search.category.get()
                                                == category
                                        },
                                        move || {
                                            self.search.category.set(category)
                                        },
                                    )
                                })),
                        )
                        .child(
                            command()
                                .flex_1()
                                .items(move || {
                                    self.search_rows()
                                        .iter()
                                        .map(CommandItem::from)
                                        .collect::<Vec<_>>()
                                })
                                .filterable(false)
                                .auto_focus(true)
                                .placeholder(t!("搜索会话、任务和文件"))
                                .accessibility_label(t!("搜索结果"))
                                .search_accessibility_label(t!("搜索框"))
                                .query(move || {
                                    Some(SharedString::from(
                                        self.search.query.get(),
                                    ))
                                })
                                .on_query_change(move |query: &SharedString| {
                                    self.search.query.set(query.to_string())
                                })
                                .on_select(move |key: &SharedString| {
                                    self.choose(key)
                                })
                                .on_cancel(close)
                                // Antumi `.search-palette`: a roomy field over
                                // muted section headings and rounded rows.
                                .search_bar_class(
                                    "flex-row items-center gap-2 px-4 py-3 border-b border-border",
                                )
                                .search_class("flex-1 text-[15px]")
                                .list_class("flex-1 py-1")
                                .group_class(
                                    "px-4 pt-3 pb-1 text-[11px] font-medium text-muted-foreground",
                                )
                                .search_prefix(
                                    view()
                                        .text_color(token("text-3"))
                                        .child(crate::Icon::Search.sized(16.0)),
                                )
                                .item_class(
                                    "mx-2 px-3 py-2 rounded-md focus:bg-accent",
                                )
                                .render_item(|entry: &CommandEntry| {
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(8.0))
                                        .label(entry.label.clone())
                                        .child(
                                            text(entry.label.clone())
                                                .text_size(px(13.0))
                                                .truncate(),
                                        )
                                        .child(
                                            text(
                                                entry
                                                    .keywords
                                                    .first()
                                                    .cloned()
                                                    .unwrap_or_default(),
                                            )
                                            .text_size(px(SMALL))
                                            .text_color(token("text-3"))
                                            .truncate()
                                            .flex_1(),
                                        )
                                })
                                .empty(view().p(px(16.0)).child(
                                    ui::empty_note(t!("没有匹配的结果")),
                                )),
                        )
                        .child(
                            view()
                                .px(px(16.0))
                                .py(px(8.0))
                                .border_t_1()
                                .border_t_color(move || theme().border)
                                .child(ui::empty_note(t!(
                                    "↑↓ 选择 · Enter 打开 · Esc 关闭 · %{keys}",
                                    keys = Action::Search.hint()
                                ))),
                        ),
                ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{Category, Entry, Kind, match_score};

    #[test]
    fn scores_rank_prefix_over_word_over_contains() {
        assert_eq!(match_score("Fix pagination", "fix"), 6);
        assert_eq!(match_score("Fix pagination", "pagi"), 4);
        assert_eq!(match_score("Fix pagination", "nation"), 2);
        assert_eq!(match_score("src/order.rs", "order"), 4);
        assert_eq!(match_score("Fix pagination", "fix bug"), 0);
        assert_eq!(match_score("修复分页越界", "分页"), 2);
        assert_eq!(match_score("anything", "  "), 0);
    }

    /// An entry of `kind` scoring `score`, changed at `at`.
    fn entry(kind: Kind, id: &str, score: u8, at: i64) -> Entry {
        Entry::builder()
            .kind(kind)
            .id(id)
            .title(id)
            .at(at)
            .score(score)
            .build()
    }

    #[test]
    fn sections_lead_with_the_best_match_and_cap_each_kind() {
        let entries = [
            entry(Kind::Conversation, "c-low", 2, 9),
            entry(Kind::Task, "t-best", 6, 1),
            entry(Kind::Conversation, "c-mid", 4, 1),
            entry(Kind::Conversation, "c-mid-newer", 4, 5),
        ];
        let ids: Vec<String> = Category::All
            .sections(&entries)
            .into_iter()
            .map(|entry| entry.id)
            .collect();
        assert_eq!(ids, ["t-best", "c-mid-newer", "c-mid", "c-low"]);

        let many: Vec<Entry> = (0..60)
            .map(|at| entry(Kind::File, &format!("f{at}"), 2, at))
            .collect();
        assert_eq!(Category::All.sections(&many).len(), 5);
        assert_eq!(Category::Only(Kind::File).sections(&many).len(), 50);
        assert!(Category::Only(Kind::Task).sections(&many).is_empty());
    }
}
