//! The right panel's file, terminal and Git tabs, all acting in the open
//! task's worktree or the open project's folder
//! (`docs/specs/M3-tasks.md` §5).

use std::cell::Cell;
use std::rc::Rc;

use helm_protocol::core::{
    CloseTerminal, FileText, GetGitStatus, GitCommit, GitStatus, ListDirFiles,
    OpenTerminal, ReadFile, ResizeTerminal, TerminalExit, TerminalOpened,
    TerminalOutput, WorkDir, WriteFile, WriteTerminal,
};
use nsh_base::{
    DiffLayout, Terminal, TerminalApi, TerminalEvent, editor, input, terminal,
    text_view, theme,
};
use nsh_core::element::ComponentRef;
use nsh_core::prelude::*;
use nsh_core::t;
use tokio::sync::mpsc;
use typed_builder::TypedBuilder;

use crate::ui::{self, Tone};
use crate::{BODY, Icon, Route, SMALL, Workspace, token};

/// Most terminal output kept for replay when the view mounts again.
const TERMINAL_LOG_BYTES: usize = 512 * 1024;
/// Most files the list shows at once; the filter narrows the rest.
const SHOWN_FILES: usize = 300;

/// The right panel's tabs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum PanelTab {
    #[default]
    Changes,
    Files,
    Terminal,
    Git,
    Todos,
}

impl PanelTab {
    /// In tab-bar order.
    const ALL: [Self; 5] = [
        Self::Changes,
        Self::Files,
        Self::Terminal,
        Self::Git,
        Self::Todos,
    ];

    /// Its name on the tab bar.
    fn label(self) -> String {
        match self {
            Self::Changes => t!("改动"),
            Self::Files => t!("文件"),
            Self::Terminal => t!("终端"),
            Self::Git => "Git".to_owned(),
            Self::Todos => t!("待办"),
        }
    }

    /// Its icon on the tab bar.
    fn icon(self) -> Icon {
        match self {
            Self::Changes => Icon::FileChanges,
            Self::Files => Icon::Folder,
            Self::Terminal => Icon::Terminal,
            Self::Git => Icon::Git,
            Self::Todos => Icon::Check,
        }
    }
}

/// The open terminal: its id and the folder it runs in; `dir` is `None`
/// for a terminal of no folder (an account's login), shown on any page.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct OpenShell {
    id: String,
    dir: Option<WorkDir>,
    cwd: String,
}

/// The file open in the editor and the folder it was read from, so a
/// save writes back where it came from.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct OpenFile {
    dir: WorkDir,
    file: FileText,
}

/// What the file, terminal and Git tabs hold.
#[derive(Clone, Copy, TypedBuilder)]
pub(crate) struct Bench {
    #[builder(default = signal(PanelTab::default()))]
    pub(crate) tab: Signal<PanelTab>,
    /// The folder's files.
    #[builder(default = signal(Vec::new()))]
    pub(crate) files: Signal<Vec<String>>,
    /// What the file list is narrowed by.
    #[builder(default = signal(String::new()))]
    filter: Signal<String>,
    /// The file open in the editor, as last read or saved.
    #[builder(default = signal(None))]
    file: Signal<Option<OpenFile>>,
    /// The editor's text.
    #[builder(default = signal(String::new()))]
    draft: Signal<String>,
    /// A Markdown file shows rendered.
    #[builder(default = signal(false))]
    preview: Signal<bool>,
    /// The open terminal.
    #[builder(default = signal(None))]
    shell: Signal<Option<OpenShell>>,
    /// The terminal's output so far, replayed when its view mounts.
    #[builder(default = stored(String::new()))]
    log: Stored<String>,
    /// Keys for the open shell, sent one request at a time so they keep
    /// their order.
    #[builder(default = stored(None))]
    keys: Stored<Option<mpsc::UnboundedSender<String>>>,
    /// The mounted terminal view, once it has replayed the log.
    #[builder(default = stored(None))]
    live: Stored<Option<ComponentRef<Terminal>>>,
    /// The folder's git state.
    #[builder(default = signal(None))]
    git: Signal<Option<GitStatus>>,
    /// The commit message being written.
    #[builder(default = signal(String::new()))]
    message: Signal<String>,
    /// How the changes tab lays a diff out.
    #[builder(default = signal(DiffLayout::Unified))]
    pub(crate) diff_layout: Signal<DiffLayout>,
}

impl Workspace {
    /// The folder the panel acts in: the open task's (or the open
    /// conversation's task's), else the open conversation's project.
    pub(crate) fn work_dir(self) -> Option<WorkDir> {
        if let Some(task_id) = self.inspected_task() {
            return Some(WorkDir {
                task_id: Some(task_id),
                project_id: None,
            });
        }
        let Route::Conversation(id) = self.route.get() else {
            return None;
        };
        let project_id = self.conversations.with(|all| {
            all.iter()
                .find(|c| c.id == id)
                .and_then(|c| c.project_id.clone())
        })?;
        Some(WorkDir {
            task_id: None,
            project_id: Some(project_id),
        })
    }

    /// Reloads the open tab's data when the panel, tab or folder changes,
    /// and closes the editor when the folder changes under it.
    pub(crate) fn watch_workbench(self) {
        // A memo, so changes to other tasks or conversations that leave the
        // folder as it was do not reload anything.
        let folder = computed(move || self.work_dir());
        effect(move || {
            let tab = self.bench.tab.get();
            let dir = folder.get().filter(|_| self.inspector_open.get());
            match (tab, dir) {
                (PanelTab::Files, Some(dir)) => self.load_files(dir),
                (PanelTab::Git, Some(dir)) => self.load_git(dir),
                _ => {}
            }
        });
        effect(move || {
            let dir = folder.get();
            let elsewhere = self.bench.file.with_untracked(|open| {
                open.as_ref()
                    .is_some_and(|open| Some(&open.dir) != dir.as_ref())
            });
            if elsewhere {
                tracing::info!("folder changed, closing the open file");
                self.bench.file.set(None);
            }
        });
    }

    /// Whether `dir` is still the folder the panel acts in, for replies
    /// that arrive after the user moved on.
    fn still_in(self, dir: &WorkDir) -> bool {
        self.work_dir().as_ref() == Some(dir)
    }

    /// Whether the editor holds edits not yet saved.
    fn unsaved(self) -> bool {
        self.bench.file.with(|open| {
            open.as_ref().is_some_and(|open| {
                self.bench.draft.with(|draft| *draft != open.file.text)
            })
        })
    }

    /// Closes the editor unless it holds unsaved edits, which it keeps
    /// and says so; whether it closed.
    fn leave_file(self) -> bool {
        if untracked(|| self.unsaved()) {
            tracing::info!("kept the editor open: it has unsaved edits");
            self.inspector_note
                .set(Some(t!("有未保存的修改，请先保存").to_owned()));
            return false;
        }
        self.bench.file.set(None);
        true
    }

    /// Runs `request` against the core; a refusal goes to the panel's
    /// note, a success to `done`.
    fn bench_call<M>(
        self,
        request: M,
        done: impl FnOnce(Self, M::Result) + 'static,
    ) where
        M: helm_protocol::core::CoreMethod + 'static,
        M::Result: 'static,
    {
        self.request(request, self.inspector_note, done);
    }

    /// Lists the folder's files.
    pub(crate) fn load_files(self, dir: WorkDir) {
        let asked = dir.clone();
        self.bench_call(ListDirFiles { dir }, move |workspace, files| {
            if workspace.still_in(&asked) {
                workspace.bench.files.set(files);
            }
        });
    }

    /// Opens `path` in the editor, unless the open file has unsaved edits.
    pub(crate) fn open_file(self, path: String) {
        let Some(dir) = self.work_dir() else {
            return;
        };
        self.inspector_note.set(None);
        if !self.leave_file() {
            return;
        }
        let asked = dir.clone();
        self.bench_call(ReadFile { dir, path }, move |workspace, file| {
            if !workspace.still_in(&asked) {
                tracing::info!("dropped {}: the folder changed", file.path);
                return;
            }
            workspace.bench.draft.set(file.text.clone());
            workspace.bench.preview.set(false);
            workspace
                .bench
                .file
                .set(Some(OpenFile { dir: asked, file }));
        });
    }

    /// Writes the editor's text back to the folder the file came from.
    fn save_file(self) {
        let Some(open) = self.bench.file.get_untracked() else {
            return;
        };
        let text = self.bench.draft.get_untracked();
        let saved = OpenFile {
            dir: open.dir.clone(),
            file: FileText {
                path: open.file.path.clone(),
                text: text.clone(),
            },
        };
        self.bench_call(
            WriteFile {
                dir: open.dir,
                path: open.file.path,
                text,
            },
            move |workspace, _| {
                workspace
                    .inspector_note
                    .set(Some(t!("已保存 %{path}", path = saved.file.path)));
                // Only the same file, still open, takes the saved text.
                workspace.bench.file.update(|open| {
                    if let Some(open) = open.as_mut().filter(|open| {
                        open.dir == saved.dir
                            && open.file.path == saved.file.path
                    }) {
                        *open = saved;
                    }
                });
            },
        );
    }

    /// Loads the folder's git state.
    fn load_git(self, dir: WorkDir) {
        let asked = dir.clone();
        self.bench_call(GetGitStatus { dir }, move |workspace, status| {
            if workspace.still_in(&asked) {
                workspace.bench.git.set(Some(status));
            }
        });
    }

    /// Commits everything with the written message.
    fn commit(self) {
        let Some(dir) = self.work_dir() else {
            return;
        };
        let message = self.bench.message.get_untracked();
        self.inspector_note.set(None);
        self.bench_call(
            GitCommit {
                dir: dir.clone(),
                message,
            },
            move |workspace, committed| {
                if !workspace.still_in(&dir) {
                    tracing::info!(
                        "committed {} in a folder left",
                        committed.commit
                    );
                    return;
                }
                let short: String = committed.commit.chars().take(7).collect();
                workspace
                    .inspector_note
                    .set(Some(t!("已提交 %{short}", short = short)));
                workspace.bench.message.set(String::new());
                workspace.load_git(dir);
            },
        );
    }

    /// Opens a shell in the panel's folder, closing the one open before.
    fn open_shell(self) {
        let Some(dir) = self.work_dir() else {
            return;
        };
        self.close_shell();
        self.bench.log.with(String::clear);
        self.inspector_note.set(None);
        let request = OpenTerminal {
            dir: dir.clone(),
            cols: 80,
            rows: 24,
        };
        self.bench_call(request, move |workspace, opened| {
            // A second press or a folder change while it opened: keep the
            // shell already there and close this one.
            if workspace.bench.shell.with_untracked(Option::is_some)
                || !workspace.still_in(&dir)
            {
                tracing::info!(
                    "closing terminal {}: not wanted any more",
                    opened.terminal_id
                );
                workspace.bench_call(
                    CloseTerminal {
                        terminal_id: opened.terminal_id,
                    },
                    |_, _| {},
                );
                return;
            }
            workspace.attach_shell(opened, Some(dir));
        });
    }

    /// Makes `opened` the panel's terminal: keys typed go to it and its
    /// output shows. `dir` is the folder it belongs to, if any.
    fn attach_shell(self, opened: TerminalOpened, dir: Option<WorkDir>) {
        tracing::info!(
            "terminal {} opened in {}",
            opened.terminal_id,
            opened.cwd
        );
        let (keys, mut queued) = mpsc::unbounded_channel::<String>();
        self.bench.keys.with(|slot| *slot = Some(keys));
        let terminal_id = opened.terminal_id.clone();
        self.task(async move {
            // Ends when the shell closes and drops the sender.
            while let Some(data) = queued.recv().await {
                let Some(client) = self.client() else {
                    return;
                };
                let write = WriteTerminal {
                    terminal_id: terminal_id.clone(),
                    data,
                };
                if let Err(error) = client.call(write).await {
                    tracing::warn!(
                        "typing into terminal {} failed: {}",
                        terminal_id,
                        error
                    );
                }
            }
        });
        self.bench.shell.set(Some(OpenShell {
            id: opened.terminal_id,
            dir,
            cwd: opened.cwd,
        }));
    }

    /// Shows `opened`, a terminal of no folder, in the right panel's
    /// terminal tab, replacing the terminal open before.
    pub(crate) fn show_terminal(self, opened: TerminalOpened) {
        self.close_shell();
        self.bench.log.with(String::clear);
        self.inspector_note.set(None);
        self.bench.tab.set(PanelTab::Terminal);
        self.inspector_open.set(true);
        self.attach_shell(opened, None);
    }

    /// Ends the open shell, if any.
    fn close_shell(self) {
        self.bench.keys.with(|slot| *slot = None);
        if let Some(shell) = self.bench.shell.get_untracked() {
            self.bench.shell.set(None);
            self.inspector_note.set(Some(t!("终端已关闭").to_owned()));
            self.bench_call(
                CloseTerminal {
                    terminal_id: shell.id,
                },
                |_, _| {},
            );
        }
    }

    /// The open shell's id, if any.
    fn shell_id(self) -> Option<String> {
        self.bench.shell.with_untracked(|shell| {
            shell.as_ref().map(|shell| shell.id.clone())
        })
    }

    /// Keeps output of the open shell and shows it once the view replayed.
    pub(crate) fn terminal_output(self, output: TerminalOutput) {
        if self.shell_id().as_deref() != Some(output.terminal_id.as_str()) {
            return;
        }
        self.bench.log.with(|log| {
            log.push_str(&output.data);
            trim_log(log, TERMINAL_LOG_BYTES);
        });
        let live = self.bench.live.with(|live| *live);
        if let Some(api) = live.and_then(|view| view.api::<TerminalApi>()) {
            api.write(output.data);
        }
    }

    /// Notes that the open shell ended.
    pub(crate) fn terminal_exit(self, exit: TerminalExit) {
        if self.shell_id().as_deref() == Some(exit.terminal_id.as_str()) {
            self.bench.keys.with(|slot| *slot = None);
            self.bench.shell.set(None);
            self.inspector_note.set(Some(match exit.code {
                Some(code) => t!("终端已退出（%{code}）", code = code),
                None => t!("终端已退出").to_owned(),
            }));
        }
    }

    /// Reloads the file list or the Git state, as `tab` shows.
    pub(crate) fn refresh_bench(self, tab: PanelTab) {
        let Some(dir) = self.work_dir() else {
            return;
        };
        match tab {
            PanelTab::Files => self.load_files(dir),
            PanelTab::Git => self.load_git(dir),
            PanelTab::Changes | PanelTab::Terminal | PanelTab::Todos => {}
        }
    }

    /// The tab bar of the panel's header (Antumi `.inspector-tab`): an
    /// icon and a name each, the open one raised; the changes tab counts
    /// its files.
    pub(crate) fn panel_tabs(self) -> impl IntoElement {
        view()
            .flex_row()
            .gap(px(2.0))
            .child(PanelTab::ALL.map(|tab| {
                let on = move || self.bench.tab.get() == tab;
                view()
                    .h(px(28.0))
                    .px(px(8.0))
                    .flex_row()
                    .items_center()
                    .gap(px(4.0))
                    .rounded(px(6.0))
                    .bg(move || {
                        if on() {
                            token("fill")()
                        } else {
                            AdaptiveColor::TRANSPARENT
                        }
                    })
                    .text_color(move || {
                        if on() {
                            theme().foreground
                        } else {
                            token("text-muted")()
                        }
                    })
                    .hover(|s| s.bg(token("fill")))
                    .label(t!("面板：%{tab}", tab = tab.label()))
                    .on_press(move || {
                        self.inspector_note.set(None);
                        self.bench.tab.set(tab);
                    })
                    .child(tab.icon().sized(16.0))
                    .child(
                        text(tab.label())
                            .text_size(px(SMALL))
                            .font_weight(FontWeight::MEDIUM),
                    )
                    .child(when(tab == PanelTab::Todos, move || {
                        text(move || match self.open_todos() {
                            0 => String::new(),
                            open => open.to_string(),
                        })
                        .text_size(px(SMALL))
                        .text_color(token("text-muted"))
                    }))
                    .child(when(tab == PanelTab::Changes, move || {
                        text(move || {
                            self.changes
                                .with(|c| {
                                    c.as_ref()
                                        .map(|c| c.files.len().to_string())
                                })
                                .unwrap_or_default()
                        })
                        .text_size(px(SMALL))
                        .text_color(token("text-muted"))
                    }))
            }))
    }

    /// The panel's content for the open tab.
    pub(crate) fn panel_body(self) -> impl IntoElement {
        let showing = move |tab: PanelTab| move || self.bench.tab.get() == tab;
        view()
            .flex_1()
            .child(when(showing(PanelTab::Changes), move || {
                self.changes_pane()
            }))
            .child(when(showing(PanelTab::Files), move || self.files_pane()))
            .child(when(showing(PanelTab::Terminal), move || {
                self.terminal_pane()
            }))
            .child(when(showing(PanelTab::Git), move || self.git_pane()))
            .child(when(showing(PanelTab::Todos), move || self.todos_pane()))
    }

    /// What a tab shows without a folder.
    fn no_folder() -> impl IntoElement {
        view().py(px(12.0)).child(ui::empty_note(t!(
            "打开一个带项目的会话或任务，即可浏览它的文件。"
        )))
    }

    /// The panel's note line, when there is a note.
    fn note_line(self) -> impl IntoElement {
        when(
            move || self.inspector_note.with(Option::is_some),
            move || {
                text(move || self.inspector_note.get().unwrap_or_default())
                    .text_size(px(SMALL))
                    .text_color(token("text-muted"))
                    .label(t!("面板提示"))
            },
        )
    }

    /// The file list, or the open file's editor or preview.
    fn files_pane(self) -> impl IntoElement {
        when(
            move || self.work_dir().is_some(),
            move || {
                view().flex_1().gap(px(6.0)).child(self.note_line()).child(
                    when(
                        move || self.bench.file.with(Option::is_some),
                        move || self.file_editor(),
                    )
                    .otherwise(move || self.file_list()),
                )
            },
        )
        .otherwise(Self::no_folder)
    }

    /// The filter and the matching files (Antumi `.files-panel`).
    fn file_list(self) -> impl IntoElement {
        // Lowercased once per load, not on every keystroke of the filter.
        let lowered = computed(move || {
            self.bench.files.with(|files| {
                files
                    .iter()
                    .map(|path| path.to_lowercase())
                    .collect::<Vec<_>>()
            })
        });
        let shown = move || {
            let filter = self.bench.filter.get().to_lowercase();
            self.bench.files.with(|files| {
                lowered.with(|lowered| {
                    files
                        .iter()
                        .zip(lowered)
                        .filter(|(_, lower)| lower.contains(&filter))
                        .take(SHOWN_FILES)
                        .map(|(path, _)| path.clone())
                        .collect::<Vec<_>>()
                })
            })
        };
        view()
            .flex_1()
            .gap(px(6.0))
            .child(
                view()
                    .h(px(28.0))
                    .px(px(8.0))
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .rounded(px(6.0))
                    .border_1()
                    .border_color(token("border-2"))
                    .child(
                        view()
                            .text_color(token("text-3"))
                            .child(Icon::Search.sized(14.0)),
                    )
                    .child(
                        input()
                            .flex_1()
                            .placeholder(t!("筛选文件"))
                            .label(t!("筛选文件"))
                            .text_size(px(SMALL))
                            .value(move || self.bench.filter.get())
                            .on_change(move |text: &str| {
                                self.bench.filter.set(text.to_owned())
                            }),
                    ),
            )
            .child(scroll().flex_1().child(view().gap(px(1.0)).child(each(
                shown,
                |path| path.clone(),
                move |path, _| {
                    let path = path.get_untracked();
                    let opened = path.clone();
                    let (folder, name) = match path.rsplit_once('/') {
                        Some((folder, name)) => {
                            (folder.to_owned(), name.to_owned())
                        }
                        None => (String::new(), path.clone()),
                    };
                    view()
                        .h(px(28.0))
                        .px(px(6.0))
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .rounded(px(4.0))
                        .hover(|s| s.bg(token("fill")))
                        .label(t!("文件：%{path}", path = path))
                        .on_press(move || self.open_file(opened.clone()))
                        .child(
                            view()
                                .text_color(token("text-3"))
                                .child(Icon::FileChanges.sized(14.0)),
                        )
                        .child(text(name).text_size(px(SMALL)).flex_shrink_0())
                        .child(
                            text(folder)
                                .text_size(px(SMALL))
                                .text_color(token("text-3"))
                                .truncate()
                                .flex_1(),
                        )
                },
            ))))
    }

    /// The open file: a bar with the way back, its path, the Markdown
    /// mode and saving, over the editor or the preview.
    fn file_editor(self) -> impl IntoElement {
        let path = move || {
            self.bench.file.with(|f| {
                f.as_ref().map(|f| f.file.path.clone()).unwrap_or_default()
            })
        };
        let markdown = move || {
            let path = path().to_lowercase();
            path.ends_with(".md") || path.ends_with(".markdown")
        };
        let changed = move || self.unsaved();
        view()
            .flex_1()
            .gap(px(6.0))
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(4.0))
                    .child(ui::tool(
                        Icon::ArrowLeft,
                        t!("返回文件列表"),
                        24.0,
                        move || {
                            self.leave_file();
                        },
                    ))
                    .child(
                        text(path)
                            .text_size(px(SMALL))
                            .font_family(ui::MONO)
                            .truncate(),
                    )
                    .child(when(changed, || {
                        view()
                            .w(px(8.0))
                            .h(px(8.0))
                            .rounded(px(4.0))
                            .bg(token("text-muted"))
                            .label(t!("未保存"))
                    }))
                    .child(view().flex_1())
                    .child(when(markdown, move || {
                        ui::segmented(
                            &[(false, "编辑"), (true, "预览")],
                            move || self.bench.preview.get(),
                            move |on| self.bench.preview.set(on),
                        )
                    }))
                    .child(
                        ui::button(
                            t!("保存"),
                            None,
                            Tone::Plain,
                            move || self.save_file(),
                        )
                        .label(t!("保存文件")),
                    ),
            )
            .child(
                view()
                    .flex_1()
                    .rounded(px(6.0))
                    .border_1()
                    .border_color(move || theme().border)
                    .overflow_hidden()
                    .child(
                        when(
                            move || markdown() && self.bench.preview.get(),
                            move || {
                                scroll().flex_1().child(
                                    view().p(px(12.0)).child(
                                        text_view()
                                            .markdown(move || {
                                                Some(SharedString::from(
                                                    self.bench.draft.get(),
                                                ))
                                            })
                                            .selectable(true)
                                            .text_size(px(BODY)),
                                    ),
                                )
                            },
                        )
                        .otherwise(move || {
                            view().flex_1().label(t!("文件编辑器")).child(
                                editor()
                                    .flex_1()
                                    .language(move || {
                                        Some(SharedString::from(path()))
                                    })
                                    .value(move || {
                                        Some(SharedString::from(
                                            self.bench.draft.get(),
                                        ))
                                    })
                                    .on_change(move |text: &SharedString| {
                                        self.bench.draft.set(text.to_string())
                                    }),
                            )
                        }),
                    ),
            )
    }

    /// The shell with its folder and close button, or the way to open
    /// one.
    fn terminal_pane(self) -> impl IntoElement {
        let here = move || {
            let dir = self.work_dir();
            self.bench.shell.with(|shell| {
                shell.as_ref().is_some_and(|shell| {
                    shell.dir.is_none() || shell.dir == dir
                })
            })
        };
        when(
            move || self.work_dir().is_some() || here(),
            move || {
                view().flex_1().gap(px(6.0)).child(self.note_line()).child(
                    when(here, move || {
                        view()
                            .flex_1()
                            .gap(px(6.0))
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(
                                        view()
                                            .text_color(token("text-muted"))
                                            .child(Icon::Terminal.sized(14.0)),
                                    )
                                    .child(
                                        text(move || {
                                            self.bench.shell.with(|s| {
                                                s.as_ref()
                                                    .map(|s| s.cwd.clone())
                                                    .unwrap_or_default()
                                            })
                                        })
                                        .text_size(px(SMALL))
                                        .font_family(ui::MONO)
                                        .text_color(token("text-muted"))
                                        .truncate()
                                        .flex_1(),
                                    )
                                    .child(ui::tool(
                                        Icon::Close,
                                        t!("关闭终端"),
                                        24.0,
                                        move || self.close_shell(),
                                    )),
                            )
                            .child(
                                view()
                                    .flex_1()
                                    .p(px(6.0))
                                    .rounded(px(6.0))
                                    .border_1()
                                    .border_color(move || theme().border)
                                    .child(self.shell_view()),
                            )
                    })
                    .otherwise(move || {
                        view()
                            .py(px(24.0))
                            .items_center()
                            .gap(px(10.0))
                            .child(
                                view()
                                    .text_color(token("text-3"))
                                    .child(Icon::Terminal.sized(32.0)),
                            )
                            .child(ui::empty_note(t!(
                                "在这个文件夹里打开一个终端"
                            )))
                            .child(ui::button(
                                t!("打开终端"),
                                Some(Icon::Plus),
                                Tone::Plain,
                                move || self.open_shell(),
                            ))
                    }),
                )
            },
        )
        .otherwise(Self::no_folder)
    }

    /// The terminal view: replays the kept output once it has a size,
    /// then shows the shell live.
    fn shell_view(self) -> impl IntoElement {
        let view_ref = component_ref::<Terminal>();
        self.bench.live.with(|live| *live = None);
        let replayed = Rc::new(Cell::new(false));
        view().flex_1().label(t!("终端")).child(
            terminal()
                .component_ref(&view_ref)
                .flex_1()
                .on_data(move |data: &SharedString| {
                    self.bench.keys.with(|keys| {
                        if let Some(keys) = keys {
                            let _ = keys.send(data.to_string());
                        }
                    });
                })
                .on_resize(move |event: &TerminalEvent| {
                    let TerminalEvent::Resize(cols, rows) = event else {
                        return;
                    };
                    if !replayed.replace(true)
                        && let Some(api) = view_ref.api::<TerminalApi>()
                    {
                        api.write(self.bench.log.with(|log| log.clone()));
                        self.bench.live.with(|live| *live = Some(view_ref));
                    }
                    if let Some(terminal_id) = self.shell_id() {
                        let size =
                            |n: &u32| u16::try_from(*n).unwrap_or(u16::MAX);
                        self.bench_call(
                            ResizeTerminal {
                                terminal_id,
                                cols: size(cols),
                                rows: size(rows),
                            },
                            |_, _| {},
                        );
                    }
                }),
        )
    }

    /// The Git tab (Antumi `.git-repository`): the branch line, the
    /// uncommitted files and the commit box.
    fn git_pane(self) -> impl IntoElement {
        when(
            move || self.work_dir().is_some(),
            move || {
                view()
                    .flex_1()
                    .gap(px(8.0))
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                view()
                                    .text_color(token("text-muted"))
                                    .child(Icon::Branch),
                            )
                            .child(
                                text(move || {
                                    self.bench.git.with(|git| {
                                        git.as_ref()
                                            .map(|git| {
                                                git.branch
                                                    .clone()
                                                    .unwrap_or_else(|| {
                                                        t!("分离 HEAD")
                                                            .to_owned()
                                                    })
                                            })
                                            .unwrap_or_default()
                                    })
                                })
                                .text_size(px(SMALL))
                                .font_family(ui::MONO)
                                .font_weight(FontWeight::SEMIBOLD),
                            )
                            .child(
                                text(move || {
                                    self.bench.git.with(|git| match git {
                                        Some(git) => {
                                            let state = match git.files.len() {
                                                0 => t!("干净").to_owned(),
                                                count => {
                                                    t!("%{n} 个改动", n = count)
                                                }
                                            };
                                            format!(
                                                "{state} · ↑{} ↓{}",
                                                git.ahead, git.behind
                                            )
                                        }
                                        None => t!("正在读取 Git…").to_owned(),
                                    })
                                })
                                .text_size(px(SMALL))
                                .text_color(token("text-muted")),
                            ),
                    )
                    .child(self.note_line())
                    .child(scroll().flex_1().child(view().gap(px(1.0)).child(
                        each(
                            move || {
                                self.bench.git.with(|git| {
                                    git.as_ref()
                                        .map(|git| git.files.clone())
                                        .unwrap_or_default()
                                })
                            },
                            |file| file.path.clone(),
                            move |file, _| self.file_row(file, false),
                        ),
                    )))
                    .child(
                        view()
                            .gap(px(8.0))
                            .pt(px(8.0))
                            .border_t_1()
                            .border_t_color(move || theme().border)
                            .child(
                                view()
                                    .rounded(px(8.0))
                                    .border_1()
                                    .border_color(token("border-2"))
                                    .px(px(10.0))
                                    .py(px(6.0))
                                    .child(
                                        input()
                                            .w_full()
                                            .multiline(true)
                                            .min_h(px(56.0))
                                            .placeholder(t!(
                                                "提交标题，空一行后填写说明"
                                            ))
                                            .label(t!("提交信息"))
                                            .text_size(px(13.0))
                                            .value(move || {
                                                self.bench.message.get()
                                            })
                                            .on_change(move |text: &str| {
                                                self.bench
                                                    .message
                                                    .set(text.to_owned())
                                            }),
                                    ),
                            )
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(view().flex_1().child(
                                        ui::empty_note(t!(
                                            "提交这个文件夹的全部改动"
                                        )),
                                    ))
                                    .child(
                                        ui::button(
                                            t!("提交"),
                                            Some(Icon::Check),
                                            Tone::Primary,
                                            move || self.commit(),
                                        )
                                        .label(t!("提交全部改动")),
                                    ),
                            ),
                    )
            },
        )
        .otherwise(Self::no_folder)
    }
}

/// Keeps the newest `cap` bytes of `log`, cut at a character boundary.
/// It trims only once the log passes twice the cap, so a full log is not
/// shifted on every chunk.
fn trim_log(log: &mut String, cap: usize) {
    if log.len() <= cap.saturating_mul(2) {
        return;
    }
    let cut = log.len() - cap;
    let at = (cut..log.len())
        .find(|&at| log.is_char_boundary(at))
        .unwrap_or(log.len());
    log.drain(..at);
}

#[cfg(test)]
mod tests {
    use super::trim_log;

    #[test]
    fn log_trims_past_twice_the_cap_back_to_the_cap() {
        let mut log = "a".repeat(20);
        trim_log(&mut log, 10);
        assert_eq!(log, "a".repeat(20), "at twice the cap it is kept");
        log.push('b');
        trim_log(&mut log, 10);
        assert_eq!(log, format!("{}b", "a".repeat(9)));
    }

    #[test]
    fn log_trims_at_a_character_boundary() {
        // Each "é" is two bytes; the cut falls inside one and moves past it.
        let mut log = "é".repeat(11);
        trim_log(&mut log, 9);
        assert_eq!(log, "é".repeat(4));
    }
}
