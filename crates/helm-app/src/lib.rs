//! Helm's desktop UI, written with nsh: the M1 shell (see
//! `docs/specs/M1-core-shell.md`) in Antumi's layout. A title bar over a
//! sidebar (collapsible to a rail, resizable), the page, an optional right
//! panel and a status bar; projects and conversations come from the core.

mod accounts;
mod agents;
mod board;
mod chat;
mod core_link;
mod handoff;
mod images;
mod inspector;
mod language;
mod listing;
mod mentions;
mod overview;
mod palette;
mod preferences;
mod profiles;
mod routines;
mod search;
mod sending;
mod settings;
mod shortcuts;
mod split;
mod todos;
mod ui;
mod workbench;

use std::rc::Rc;

use helm_client::CoreClient;
use helm_protocol::core::{ListConversations, ListProjects};
use helm_protocol::model::{
    Conversation, ConversationId, ConversationKind, NewConversation,
    NewProject, Project, ProjectId,
};
use nsh_base::theme;
use nsh_base::{h_resizable, resizable_panel};
use nsh_core::element::desktop::window as app_window;
use nsh_core::element::{AdaptiveColor, ImageSrc};
use nsh_core::prelude::*;
use nsh_core::t;
use typed_builder::TypedBuilder;

use crate::chat::PAGE_READING;
use crate::core_link::CoreLink;
use crate::language::Language;
use crate::palette::Palette;
use crate::preferences::UiChoice;

/// Body text size (Antumi `--chat-font-size` default).
const BODY: f32 = 14.0;
/// Small text size, two points under the body.
const SMALL: f32 = 12.0;
/// Height of the sidebar's brand row and of page headers.
const TITLE_BAR: f32 = 44.0;
/// Status bar height.
const STATUS_BAR: f32 = 30.0;
/// Width of the collapsed sidebar.
const RAIL: f32 = 56.0;

/// The UI set a TSX entry may import from `helm/native`.
#[native_module("helm/native")]
fn native(registry: &mut Registry) {
    registry.register::<App>();
}

/// Returns a binding to one of the app's own theme tokens.
///
/// Every color the UI uses is in the palette files; a missing token is a
/// bug in one of them, so it falls back to the foreground to stay visible.
fn token(name: &'static str) -> impl Fn() -> AdaptiveColor + 'static {
    move || theme().color(name).unwrap_or(theme().foreground)
}

/// A line icon from Antumi's set, drawn in the current text color.
#[derive(Debug, Clone, Copy)]
enum Icon {
    Sidebar,
    Plus,
    Chat,
    Board,
    Dashboard,
    Clock,
    Squad,
    Inspector,
    Search,
    Refresh,
    Close,
    ArrowLeft,
    ChevronRight,
    ChevronDown,
    Branch,
    Git,
    Folder,
    Terminal,
    FileChanges,
    Play,
    Check,
    Trash,
    Archive,
    Book,
    Pencil,
    Globe,
    Enter,
    Gear,
}

impl Icon {
    /// The icon's SVG.
    fn markup(self) -> &'static str {
        match self {
            Self::Sidebar => include_str!("../icons/sidebar.svg"),
            Self::Plus => include_str!("../icons/plus.svg"),
            Self::Chat => include_str!("../icons/chat.svg"),
            Self::Board => include_str!("../icons/board.svg"),
            Self::Dashboard => include_str!("../icons/dashboard.svg"),
            Self::Clock => include_str!("../icons/clock.svg"),
            Self::Squad => include_str!("../icons/squad.svg"),
            Self::Inspector => include_str!("../icons/inspector.svg"),
            Self::Search => include_str!("../icons/search.svg"),
            Self::Refresh => include_str!("../icons/refresh.svg"),
            Self::Close => include_str!("../icons/close.svg"),
            Self::ArrowLeft => include_str!("../icons/arrow-left.svg"),
            Self::ChevronRight => include_str!("../icons/chevron-right.svg"),
            Self::ChevronDown => include_str!("../icons/chevron-down.svg"),
            Self::Branch => include_str!("../icons/branch.svg"),
            Self::Git => include_str!("../icons/git.svg"),
            Self::Folder => include_str!("../icons/folder.svg"),
            Self::Terminal => include_str!("../icons/terminal.svg"),
            Self::FileChanges => include_str!("../icons/file-changes.svg"),
            Self::Play => include_str!("../icons/play.svg"),
            Self::Check => include_str!("../icons/check.svg"),
            Self::Trash => include_str!("../icons/trash.svg"),
            Self::Archive => include_str!("../icons/archive.svg"),
            Self::Book => include_str!("../icons/book.svg"),
            Self::Pencil => include_str!("../icons/pencil.svg"),
            Self::Globe => include_str!("../icons/globe.svg"),
            Self::Enter => include_str!("../icons/enter.svg"),
            Self::Gear => include_str!("../icons/gear.svg"),
        }
    }

    /// The icon drawn `size` points square.
    fn sized(self, size: f32) -> AnyElement {
        svg(ImageSrc::svg_markup(self.markup()))
            .w(px(size))
            .h(px(size))
            .flex_shrink_0()
            .into_element()
    }
}

impl IntoElement for Icon {
    fn into_element(self) -> AnyElement {
        self.sized(16.0)
    }
}

/// What the page shows.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
enum Route {
    #[default]
    Overview,
    Routines,
    Agents,
    Tasks,
    Task(helm_protocol::model::TaskId),
    Conversation(ConversationId),
    Settings,
}

impl Route {
    /// The sidebar's fixed entries, in order.
    const ENTRIES: [Self; 4] =
        [Self::Overview, Self::Routines, Self::Agents, Self::Tasks];

    /// The entry's name.
    fn label(&self) -> String {
        match self {
            Self::Overview => t!("总览"),
            Self::Routines => t!("定时"),
            Self::Agents => t!("智能体"),
            Self::Tasks => t!("任务"),
            Self::Task(_) => t!("任务"),
            Self::Conversation(_) => t!("会话"),
            Self::Settings => t!("设置"),
        }
    }

    /// The entry's icon.
    fn icon(&self) -> Icon {
        match self {
            Self::Overview => Icon::Dashboard,
            Self::Routines => Icon::Clock,
            Self::Agents => Icon::Squad,
            Self::Tasks | Self::Task(_) => Icon::Board,
            Self::Conversation(_) => Icon::Chat,
            Self::Settings => Icon::Gear,
        }
    }
}

/// How the link to the core stands, for the status bar.
#[derive(Debug, Clone, PartialEq, Eq)]
enum CoreState {
    Connecting,
    Connected(String),
    Failed(String),
}

/// The shell's state; every part of the UI reads and writes it.
#[derive(Clone, Copy, TypedBuilder)]
struct Workspace {
    #[builder(default = signal(Route::default()))]
    route: Signal<Route>,
    #[builder(default = signal(false))]
    sidebar_collapsed: Signal<bool>,
    #[builder(default = signal(false))]
    inspector_open: Signal<bool>,
    #[builder(default = signal(Palette::default()))]
    palette: Signal<Palette>,
    #[builder(default = signal(Appearance::System))]
    appearance: Signal<Appearance>,
    #[builder(default = signal(Language::default()))]
    language: Signal<Language>,
    /// The settings as the core keeps them.
    #[builder(default = signal(Default::default()))]
    settings: Signal<helm_protocol::settings::SettingsState>,
    /// Why saving the settings failed.
    #[builder(default = signal(None))]
    settings_notice: Signal<Option<String>>,
    /// The settings page's open section.
    #[builder(default = signal(Default::default()))]
    settings_section: Signal<preferences::SettingsSection>,
    /// The 会话 section's archive and typed worktree folder.
    #[builder(default = preferences::ArchiveShelf::builder().build())]
    shelf: preferences::ArchiveShelf,
    #[builder(default = signal(CoreState::Connecting))]
    core: Signal<CoreState>,
    #[builder(default = signal(Vec::new()))]
    projects: Signal<Vec<Project>>,
    #[builder(default = signal(Vec::new()))]
    conversations: Signal<Vec<Conversation>>,
    /// Now, in Unix milliseconds, advanced each minute for relative times.
    #[builder(default = signal(listing::now_ms()))]
    now: Signal<i64>,
    /// The agents Helm knows, for new conversations.
    #[builder(default = signal(Vec::new()))]
    agents: Signal<Vec<helm_protocol::core::AgentInfo>>,
    /// The overview page.
    #[builder(default = overview::Overview::builder().build())]
    overview: overview::Overview,
    /// The schedules page and its dialogs.
    #[builder(default = routines::Routines::builder().build())]
    routines: routines::Routines,
    /// "My agents": saved profiles and their editor.
    #[builder(default = profiles::MyAgents::builder().build())]
    my_agents: profiles::MyAgents,
    /// The agent menu of "new conversation" is open.
    #[builder(default = signal(false))]
    agent_menu: Signal<bool>,
    /// The project a conversation from the agent menu works in.
    #[builder(default = signal(None))]
    new_in: Signal<Option<ProjectId>>,
    /// The two chat columns; only the left shows unless split (§6.2).
    #[builder(default = stored(Vec::new()))]
    panes: Stored<Vec<chat::ChatPane>>,
    /// The conversations split side by side, if any.
    #[builder(default = signal(split::Split::default()))]
    split: Signal<split::Split>,
    /// The split put away last, for Ctrl+\ to bring back.
    #[builder(default = signal(split::Split::default()))]
    last_split: Signal<split::Split>,
    /// The Ctrl+K search box.
    #[builder(default = search::Search::builder().build())]
    search: search::Search,
    /// Every task, newest first.
    #[builder(default = signal(Vec::new()))]
    tasks: Signal<Vec<helm_protocol::model::Task>>,
    /// The board shows the cancelled column.
    #[builder(default = signal(false))]
    show_abandoned: Signal<bool>,
    /// The new-task form is open.
    #[builder(default = signal(false))]
    task_form_open: Signal<bool>,
    /// What the new-discussion dialog holds, while it is open.
    #[builder(default = signal(None))]
    discussion_draft: Signal<Option<chat::DiscussionDraft>>,
    /// Why creating the discussion failed.
    #[builder(default = signal(None))]
    discussion_note: Signal<Option<String>>,
    /// What the new-task form holds.
    #[builder(default = signal(board::TaskDraft::builder().build()))]
    task_draft: Signal<board::TaskDraft>,
    /// The inspected task's changed files.
    #[builder(default = signal(None))]
    changes: Signal<Option<helm_protocol::core::TaskChanges>>,
    /// The diff open in the right panel.
    #[builder(default = signal(None))]
    file_diff: Signal<Option<helm_protocol::core::FileDiff>>,
    /// Settings → 账号.
    #[builder(default = accounts::AccountBook::builder().build())]
    accounts: accounts::AccountBook,
    /// The right panel's file, terminal and Git tabs.
    #[builder(default = workbench::Bench::builder().build())]
    bench: workbench::Bench,
    /// The inspected conversation's to-dos.
    #[builder(default = signal(None))]
    todos: Signal<Option<helm_protocol::todo::ConversationTodos>>,
    /// Why the right panel has no changes to show.
    #[builder(default = signal(None))]
    inspector_note: Signal<Option<String>>,
    /// Why the last task action failed, or what it did.
    #[builder(default = signal(None))]
    task_notice: Signal<Option<String>>,
    /// The app's owner: tasks run under it, so a request outlives the
    /// button that started it.
    #[builder(default = Owner::current())]
    owner: Owner,
    /// The connected client, once there is one.
    #[builder(default = stored(None))]
    client: Stored<Option<Rc<CoreClient>>>,
    /// The runtime the connection runs on, kept for the app's life.
    #[builder(default = stored(None))]
    link: Stored<Option<CoreLink>>,
}

impl Workspace {
    /// A shell with its two chat columns.
    fn with_panes() -> Self {
        let workspace = Self::builder().build();
        let panes = [chat::Side::Left, chat::Side::Right]
            .map(|side| {
                chat::ChatPane::builder()
                    .workspace(workspace)
                    .side(side)
                    .build()
            })
            .to_vec();
        workspace.panes.replace(panes);
        workspace
    }

    /// The chat column on `side`.
    pub(crate) fn pane(self, side: chat::Side) -> chat::ChatPane {
        self.panes
            .with(|panes| panes.get(side as usize).copied())
            .expect("with_panes fills both columns before any view is built")
    }

    /// Connects to the core (starting it if needed) in the background,
    /// then loads projects and conversations.
    fn connect(self) {
        self.task(async move {
            let connected = match CoreLink::new() {
                Ok(link) => {
                    let client = link.connect().await;
                    self.link.with(|slot| *slot = Some(link));
                    client
                }
                Err(error) => Err(error),
            };
            match connected {
                Ok((client, notifications)) => {
                    tracing::info!(
                        "shell connected to core {}",
                        client.core().version
                    );
                    self.core.set(CoreState::Connected(
                        client.core().version.clone(),
                    ));
                    self.client.with(|slot| *slot = Some(Rc::new(client)));
                    self.listen(notifications);
                    self.load_settings().await;
                    self.refresh().await;
                    self.load_agents().await;
                    self.load_tasks().await;
                    self.load_schedules().await;
                    self.load_profiles().await;
                    self.load_teams().await;
                    self.load_accounts().await;
                }
                Err(error) => {
                    tracing::error!("shell cannot reach the core: {}", error);
                    self.core.set(CoreState::Failed(error.to_string()));
                }
            }
        });
    }

    /// Runs `future` under the app's owner, not the current view's.
    fn task(self, future: impl Future<Output = ()> + 'static) {
        self.owner.run(|| spawn(future));
    }

    /// The client, if connected.
    fn client(self) -> Option<Rc<CoreClient>> {
        self.client.with(|slot| slot.clone())
    }

    /// Sends `request` to the core; a refusal is logged and written to
    /// `notice`, a success goes to `done`.
    fn request<M>(
        self,
        request: M,
        notice: Signal<Option<String>>,
        done: impl FnOnce(Self, M::Result) + 'static,
    ) where
        M: helm_protocol::core::CoreMethod + 'static,
        M::Result: 'static,
    {
        self.task(async move {
            let Some(client) = self.client() else {
                tracing::warn!("{} before the core connected", M::NAME);
                return;
            };
            match client.call(request).await {
                Ok(result) => done(self, result),
                Err(error) => {
                    tracing::warn!("{} failed: {}", M::NAME, error);
                    notice.set(Some(Self::shown_error(error)));
                }
            }
        });
    }

    /// Reloads projects and the conversations of each, plus those of no
    /// project.
    async fn refresh(self) {
        let Some(client) = self.client() else {
            return;
        };
        let projects = match client.call(ListProjects {}).await {
            Ok(projects) => projects,
            Err(error) => {
                tracing::warn!("loading projects failed: {}", error);
                return;
            }
        };
        let mut conversations = Vec::new();
        let scopes = projects.iter().map(|project| Some(project.id.clone()));
        for project_id in scopes.chain([None]) {
            match client.call(ListConversations { project_id }).await {
                Ok(mut listed) => conversations.append(&mut listed),
                Err(error) => {
                    tracing::warn!("loading conversations failed: {}", error);
                }
            }
        }
        tracing::info!(
            "loaded {} projects and {} conversations",
            projects.len(),
            conversations.len()
        );
        self.projects.set(projects);
        // A notification may have landed while the list was loading: keep
        // the held entry wherever it is newer than the listed one.
        self.conversations.update(|held| {
            for listed in &mut conversations {
                if let Some(newer) = held.iter().find(|c| {
                    c.id == listed.id && c.updated_at > listed.updated_at
                }) {
                    *listed = newer.clone();
                }
            }
            *held = conversations;
        });
    }

    /// Asks for project folders and adds each, named after its folder.
    fn add_project(self) {
        self.task(async move {
            let dialog = nsh_core::file_dialog::OpenDialog::folders()
                .title(t!("添加项目"))
                .multiple(true);
            let folders = match pick_paths(dialog).await {
                Ok(Some(folders)) => folders,
                Ok(None) => return,
                Err(error) => {
                    tracing::warn!("the folder dialog failed: {}", error);
                    return;
                }
            };
            let Some(client) = self.client() else {
                tracing::warn!("adding a project before the core connected");
                return;
            };
            for path in folders {
                let name = path.file_name().map_or_else(
                    || path.to_string_lossy().into_owned(),
                    |name| name.to_string_lossy().into_owned(),
                );
                let new = NewProject {
                    path: path.clone(),
                    name,
                    color: None,
                };
                if let Err(error) = client.call(new).await {
                    tracing::warn!(
                        "adding project {} failed: {}",
                        path.display(),
                        error
                    );
                }
            }
            self.refresh().await;
        });
    }

    /// Creates an empty conversation in `project_id`, as `profile_id`
    /// when given, and opens it.
    fn new_conversation(
        self,
        agent_id: String,
        project_id: Option<ProjectId>,
        profile_id: Option<helm_protocol::profile::ProfileId>,
    ) {
        self.task(async move {
            let Some(client) = self.client() else {
                tracing::warn!("new conversation before the core connected");
                return;
            };
            // Untitled: the core names it after its first message.
            let mut new = NewConversation::builder()
                .kind(ConversationKind::Chat)
                .agent_id(agent_id)
                .build();
            new.project_id = project_id;
            new.profile_id = profile_id;
            match client.call(new).await {
                Ok(conversation) => {
                    let id = conversation.id.clone();
                    self.refresh().await;
                    self.open_conversation(id);
                }
                Err(error) => {
                    tracing::warn!("creating a conversation failed: {}", error);
                }
            }
        });
    }

    /// The whole window: sidebar (or rail), page and right panel over
    /// the status bar. Pages draw their own headers, as in Antumi.
    fn root(self) -> impl IntoElement {
        view()
            .flex_1()
            .bg(move || theme().background)
            .text_color(move || theme().foreground)
            .child(
                view()
                    .flex_1()
                    .flex_row()
                    .child(when(
                        move || self.sidebar_collapsed.get(),
                        move || self.rail(),
                    ))
                    .child(
                        h_resizable()
                            .flex_1()
                            .handle_class("w-px bg-border")
                            .child(
                                resizable_panel()
                                    .size(px(300.0))
                                    .size_range(px(240.0)..px(480.0))
                                    .visible(move || {
                                        !self.sidebar_collapsed.get()
                                    })
                                    .child(self.sidebar()),
                            )
                            .child(resizable_panel().child(self.page()))
                            .child(
                                resizable_panel()
                                    .size(px(380.0))
                                    .size_range(px(280.0)..px(640.0))
                                    .visible(move || self.inspector_open.get())
                                    .child(self.inspector()),
                            ),
                    ),
            )
            .child(self.status_bar())
            .child(when(
                move || self.search.open.get(),
                move || self.search_dialog(),
            ))
            .child(when(
                move || self.routines.later.with(Option::is_some),
                move || self.later_dialog(),
            ))
            .child(when(
                move || self.discussion_draft.with(Option::is_some),
                move || self.discussion_dialog(),
            ))
    }

    /// The conversation page: one column, or two side by side (§6.2).
    fn chat_columns(self) -> impl IntoElement {
        let split = move || self.shown_pair().is_some();
        view().flex_1().child(
            when(split, move || {
                h_resizable()
                    .flex_1()
                    .handle_class("w-px bg-border")
                    .child(
                        resizable_panel()
                            .child(self.pane(chat::Side::Left).chat_page()),
                    )
                    .child(
                        resizable_panel()
                            .child(self.pane(chat::Side::Right).chat_page()),
                    )
            })
            .otherwise(move || self.pane(chat::Side::Left).chat_page()),
        )
    }

    /// The right panel's toggle, for the headers of pages that have one.
    fn inspector_toggle(self) -> impl IntoElement {
        ui::tool(Icon::Inspector, t!("切换右侧面板"), 28.0, move || {
            self.inspector_open.update(|open| *open = !*open);
        })
    }

    /// The raised look of the selected sidebar row (Antumi
    /// `.inbox-entry.selected`): the surface, bordered.
    fn raised(selected: bool) -> (AdaptiveColor, AdaptiveColor) {
        if selected {
            (token("surface")(), theme().border)
        } else {
            (AdaptiveColor::TRANSPARENT, AdaptiveColor::TRANSPARENT)
        }
    }

    /// One fixed sidebar entry.
    fn entry(self, route: Route) -> impl IntoElement {
        let (fill, edge) = (route.clone(), route.clone());
        let target = route.clone();
        view()
            .key(route.label())
            .px(px(12.0))
            .py(px(8.0))
            .flex_row()
            .items_center()
            .gap(px(10.0))
            .rounded(px(6.0))
            .border_1()
            .border_color(move || Self::raised(self.route.get() == edge).1)
            .bg(move || Self::raised(self.route.get() == fill).0)
            .hover(|s| s.bg(token("fill")))
            .label(route.label())
            .on_press(move || self.route.set(target.clone()))
            .child(view().text_color(token("text-muted")).child(route.icon()))
            .child(
                text(route.label())
                    .text_size(px(BODY))
                    .font_weight(FontWeight::MEDIUM)
                    .flex_1(),
            )
            // What waits for the user, beside 总览.
            .child(when(
                move || route == Route::Overview && self.waiting_on_me() > 0,
                move || {
                    ui::count_pill(move || self.waiting_on_me().to_string())
                },
            ))
    }

    /// The expanded sidebar: the brand and its toggle, the entries, then
    /// conversations by project.
    fn sidebar(self) -> impl IntoElement {
        view()
            .flex_1()
            .bg(token("sidebar"))
            .child(
                view()
                    .h(px(TITLE_BAR))
                    .flex_shrink_0()
                    .pl(px(16.0))
                    .pr(px(8.0))
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        text("Helm")
                            .text_size(px(13.0))
                            .font_weight(FontWeight::SEMIBOLD),
                    )
                    .child(ui::tool(
                        Icon::Sidebar,
                        t!("切换侧栏"),
                        24.0,
                        move || self.sidebar_collapsed.set(true),
                    ))
                    .child(view().flex_1())
                    .child(ui::tool(
                        Icon::Search,
                        t!(
                            "搜索 · %{keys}",
                            keys = shortcuts::Action::Search.hint()
                        ),
                        24.0,
                        move || self.open_search(),
                    )),
            )
            .child(
                view()
                    .px(px(8.0))
                    .gap(px(4.0))
                    .child(Route::ENTRIES.map(|route| self.entry(route)))
                    .child(self.pinned_profiles()),
            )
            .child(
                view()
                    .mt(px(12.0))
                    .min_h(px(40.0))
                    .pl(px(20.0))
                    .pr(px(8.0))
                    .flex_row()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        view()
                            .text_color(token("text-muted"))
                            .child(Icon::Chat),
                    )
                    .child(
                        text(t!("会话"))
                            .text_size(px(BODY))
                            .font_weight(FontWeight::MEDIUM),
                    )
                    .child(
                        text(move || {
                            self.conversations
                                .with(|all| {
                                    all.iter()
                                        .filter(|c| c.parent_id.is_none())
                                        .count()
                                })
                                .to_string()
                        })
                        .text_size(px(BODY))
                        .text_color(token("text-muted"))
                        .flex_1(),
                    )
                    .child(ui::tool(
                        Icon::Folder,
                        t!("添加项目"),
                        24.0,
                        move || self.add_project(),
                    ))
                    .child(ui::tool(
                        Icon::Plus,
                        t!("新建会话"),
                        24.0,
                        move || self.toggle_agent_menu(),
                    )),
            )
            .child(when(
                move || self.agent_menu.get(),
                move || self.agent_menu(),
            ))
            .child(
                scroll().flex_1().child(
                    view()
                        .px(px(8.0))
                        .pb(px(8.0))
                        .gap(px(2.0))
                        .child(when(
                            move || {
                                self.conversations.with(|all| {
                                    all.iter().all(|c| c.parent_id.is_some())
                                })
                            },
                            || {
                                view().px(px(12.0)).py(px(8.0)).child(
                                    ui::empty_note(t!(
                                        "还没有会话，点右上角的 ＋ 新建。"
                                    )),
                                )
                            },
                        ))
                        .child(each(
                            move || self.projects.get(),
                            |project| project.id.clone(),
                            move |project, _| self.project_group(project),
                        ))
                        .child(self.conversation_rows(None)),
                ),
            )
    }

    /// A project's heading over its conversations, which hang from a
    /// line under its icon.
    fn project_group(self, project: ReadSignal<Project>) -> impl IntoElement {
        let id = project.with_untracked(|project| project.id.clone());
        let counted = id.clone();
        view()
            .pt(px(4.0))
            .child(
                view()
                    .px(px(12.0))
                    .py(px(6.0))
                    .flex_row()
                    .items_center()
                    .gap(px(10.0))
                    .text_color(token("text-muted"))
                    .child(Icon::Folder)
                    .child(
                        text(move || {
                            project.with(|project| project.name.clone())
                        })
                        .text_size(px(BODY))
                        .truncate(),
                    )
                    .child(
                        text(move || {
                            self.conversations
                                .with(|all| {
                                    all.iter()
                                        .filter(|c| {
                                            c.project_id.as_ref()
                                                == Some(&counted)
                                                && c.parent_id.is_none()
                                        })
                                        .count()
                                })
                                .to_string()
                        })
                        .text_size(px(SMALL))
                        .text_color(token("text-3")),
                    ),
            )
            .child(
                view()
                    .ml(px(19.0))
                    .pl(px(4.0))
                    .gap(px(2.0))
                    .border_l_1()
                    .border_l_color(move || theme().border)
                    .child(self.conversation_rows(Some(id))),
            )
    }

    /// The conversations of one project, or of none.
    fn conversation_rows(
        self,
        project_id: Option<helm_protocol::model::ProjectId>,
    ) -> impl IntoElement {
        each(
            move || {
                self.conversations.with(|all| {
                    all.iter()
                        // Delegated children open from their parent.
                        .filter(|c| {
                            c.project_id == project_id && c.parent_id.is_none()
                        })
                        .cloned()
                        .collect::<Vec<_>>()
                })
            },
            |conversation| conversation.id.clone(),
            move |conversation, _| self.conversation_row(conversation),
        )
    }

    /// One conversation in the sidebar: its mark, title and age over the
    /// agent and state; the open one is raised.
    fn conversation_row(
        self,
        conversation: ReadSignal<Conversation>,
    ) -> impl IntoElement {
        let id = conversation.with_untracked(|c| c.id.clone());
        let (beside, shelved) = (id.clone(), id.clone());
        let splittable = conversation.with_untracked(|c| {
            c.kind == helm_protocol::model::ConversationKind::Chat
        });
        let selected = Route::Conversation(id.clone());
        let filled = selected.clone();
        view()
            .group()
            .px(px(12.0))
            .py(px(8.0))
            .rounded(px(6.0))
            .border_1()
            .border_color(move || Self::raised(self.route.get() == selected).1)
            .bg(move || Self::raised(self.route.get() == filled).0)
            .hover(|s| s.bg(token("fill")))
            .on_press(move || self.open_conversation(id.clone()))
            .flex_row()
            .gap(px(10.0))
            .child({
                let agent = conversation.with_untracked(|c| c.agent_id.clone());
                view()
                    .relative()
                    .mt(px(2.0))
                    .child(ui::avatar(move || self.agent_called(&agent), 24.0))
                    .child(self.status_badge(conversation))
            })
            .child(
                view()
                    .flex_1()
                    .gap(px(2.0))
                    .child(
                        text(move || conversation.with(Titled::shown_title))
                            .text_size(px(BODY))
                            .truncate(),
                    )
                    .child(
                        text(move || {
                            conversation.with(|c| {
                                format!(
                                    "{} · {}",
                                    self.agent_called(&c.agent_id),
                                    t!(c.status.label())
                                )
                            })
                        })
                        .text_size(px(SMALL))
                        .text_color(token("text-muted"))
                        .truncate(),
                    ),
            )
            .child(
                view()
                    .items_end()
                    .gap(px(2.0))
                    .child(
                        text(move || self.ago(conversation))
                            .pt(px(1.0))
                            .text_size(px(SMALL))
                            .text_color(token("text-3")),
                    )
                    .child(
                        view()
                            .flex_row()
                            .opacity(0.0)
                            .group_hover(|s| s.opacity(1.0))
                            .child(when(splittable, move || {
                                let beside = beside.clone();
                                let title = conversation
                                    .with_untracked(Titled::shown_title);
                                let label =
                                    t!("在旁边打开：%{title}", title = title);
                                ui::tool(
                                    Icon::Inspector,
                                    label,
                                    20.0,
                                    move || self.open_beside(beside.clone()),
                                )
                            }))
                            // A busy agent is never archived mid-turn.
                            .child(when(
                                move || {
                                    conversation.with(|c| !c.status.is_busy())
                                },
                                move || {
                                    let shelved = shelved.clone();
                                    let title = conversation
                                        .with_untracked(Titled::shown_title);
                                    ui::tool(
                                        Icon::Archive,
                                        t!("归档：%{title}", title = title),
                                        20.0,
                                        move || {
                                            self.archive_conversation(
                                                shelved.clone(),
                                            )
                                        },
                                    )
                                },
                            )),
                    ),
            )
    }

    /// The collapsed sidebar: its toggle, then icons only; the open
    /// page's icon is tinted.
    fn rail(self) -> impl IntoElement {
        view()
            .w(px(RAIL))
            .flex_shrink_0()
            .py(px(8.0))
            .gap(px(4.0))
            .items_center()
            .bg(token("sidebar"))
            .border_r_1()
            .border_r_color(move || theme().border)
            .child(ui::tool(
                Icon::Sidebar,
                t!("切换侧栏"),
                40.0,
                move || self.sidebar_collapsed.set(false),
            ))
            .child(Route::ENTRIES.map(|route| {
                let (icon, label) = (route.icon(), route.label());
                let (here, tint) = (route.clone(), route.clone());
                view()
                    .w(px(40.0))
                    .h(px(40.0))
                    .items_center()
                    .justify_center()
                    .rounded(px(8.0))
                    .bg(move || {
                        if self.route.get() == here {
                            token("accent-bg")()
                        } else {
                            AdaptiveColor::TRANSPARENT
                        }
                    })
                    .text_color(move || {
                        if self.route.get() == tint {
                            theme().primary
                        } else {
                            token("text-muted")()
                        }
                    })
                    .hover(|s| s.bg(token("fill")))
                    .label(label)
                    .on_press(move || self.route.set(route.clone()))
                    .child(icon.sized(20.0))
            }))
            .child(ui::tool(Icon::Plus, t!("新建会话"), 40.0, move || {
                self.toggle_agent_menu()
            }))
    }

    /// The page for the current route.
    fn page(self) -> impl IntoElement {
        let showing =
            move |page: fn(&Route) -> bool| move || page(&self.route.get());
        view()
            .flex_1()
            .bg(token("surface"))
            .child(when(
                showing(|route| matches!(route, Route::Conversation(_))),
                move || self.chat_columns(),
            ))
            .child(when(
                showing(|route| matches!(route, Route::Tasks)),
                move || self.board_page(),
            ))
            .child(when(
                showing(|route| matches!(route, Route::Task(_))),
                move || self.task_page(),
            ))
            .child(when(
                showing(|route| matches!(route, Route::Settings)),
                move || self.settings_page(),
            ))
            .child(when(
                showing(|route| matches!(route, Route::Overview)),
                move || self.overview_page(),
            ))
            .child(when(
                showing(|route| matches!(route, Route::Routines)),
                move || self.routines_page(),
            ))
            .child(when(
                showing(|route| matches!(route, Route::Agents)),
                move || self.profiles_page(),
            ))
    }

    /// The status bar: the core link while it is down, then language,
    /// palette and appearance switches.
    fn status_bar(self) -> impl IntoElement {
        let switch = |label: Box<dyn Fn() -> String>,
                      on_press: Box<dyn Fn()>| {
            view()
                .h(px(24.0))
                .px(px(8.0))
                .justify_center()
                .rounded(px(6.0))
                .hover(|s| s.bg(token("fill")))
                .on_press(on_press)
                .child(text(label).text_size(px(SMALL)))
        };
        let down = move || !matches!(self.core.get(), CoreState::Connected(_));
        view()
            .h(px(STATUS_BAR))
            .flex_shrink_0()
            .px(px(12.0))
            .gap(px(4.0))
            .flex_row()
            .items_center()
            .bg(token("surface"))
            .border_t_1()
            .border_t_color(move || theme().border)
            .text_color(token("text-muted"))
            .child(when(down, move || {
                let tint = move || match self.core.get() {
                    CoreState::Failed(_) => theme().destructive,
                    _ => token("warning")(),
                };
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        view().w(px(7.0)).h(px(7.0)).rounded(px(4.0)).bg(tint),
                    )
                    .child(
                        text(move || match self.core.get() {
                            CoreState::Failed(error) => {
                                t!("core 未连接：%{error}", error = error)
                            }
                            _ => t!("连接中…").to_owned(),
                        })
                        .text_size(px(SMALL))
                        .text_color(tint)
                        .truncate(),
                    )
            }))
            .child(view().flex_1())
            .child(ui::tool(Icon::Gear, t!("设置"), 24.0, move || {
                self.route.set(Route::Settings)
            }))
            .child(switch(
                Box::new(move || self.language.get().label().to_owned()),
                Box::new(move || {
                    self.choose_language(self.language.get_untracked().next())
                }),
            ))
            .child(switch(
                Box::new(move || self.palette.get().label().to_owned()),
                Box::new(move || {
                    self.choose_palette(self.palette.get_untracked().next())
                }),
            ))
            .child(switch(
                Box::new(move || t!(self.appearance.get().label())),
                Box::new(move || {
                    self.choose_appearance(
                        self.appearance.get_untracked().next(),
                    )
                }),
            ))
    }
}

/// The application's root: the main window with the shell inside.
#[component]
pub fn App() -> impl IntoElement {
    let workspace = Workspace::with_panes();
    // `cargo run` applies no `nsh.json` theme, so set the palette here.
    workspace.palette.get_untracked().apply();
    Language::install();
    workspace.language.get_untracked().apply();
    workspace.connect();
    workspace.watch();
    workspace.pane(chat::Side::Left).watch_mentions();
    workspace.pane(chat::Side::Right).watch_mentions();
    workspace.watch_inspector();
    workspace.watch_workbench();
    workspace.watch_todos();
    workspace.watch_board();
    workspace.bind_shortcuts();
    // Every terminal below runs on libghostty instead of nsh's emulator.
    #[cfg(target_os = "linux")]
    provide_context(helm_terminal::GhosttyEmulator::factory());
    // Texts read once while building are not reactive, so the whole tree
    // is rebuilt when the engine's locale changes (`set_locale` lands
    // there a frame later); all state lives in signals.
    app_window().id("main").content(move || {
        each(
            || [nsh_core::element::locale().to_string()],
            String::clone,
            move |_, _| workspace.root(),
        )
    })
}

/// The title a conversation shows: its own, or 新会话 while untitled.
pub(crate) trait Titled {
    /// What lists and headers show for it.
    fn shown_title(&self) -> String;
}

impl Titled for Conversation {
    fn shown_title(&self) -> String {
        if self.title.trim().is_empty() {
            t!("新会话")
        } else {
            self.title.clone()
        }
    }
}
