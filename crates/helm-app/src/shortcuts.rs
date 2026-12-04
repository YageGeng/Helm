//! The app's keyboard shortcuts (`docs/specs/M3-tasks.md` §6.4): fixed
//! keys, Antumi's defaults. `mod` is Control on Linux.

use nsh_core::desktop::Shortcut;
use nsh_core::element::{KeyOptions, KeyScope, on_key_with};

use crate::chat::Side;
use crate::workbench::PanelTab;
use crate::{Route, Workspace};

/// What a shortcut does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Action {
    Search,
    NewTask,
    ToggleSidebar,
    ToggleSplit,
    FocusLeft,
    FocusRight,
    ToggleFiles,
    ToggleTerminal,
    ToggleGit,
}

impl Action {
    /// Every action, bound once at start.
    const ALL: [Self; 9] = [
        Self::Search,
        Self::NewTask,
        Self::ToggleSidebar,
        Self::ToggleSplit,
        Self::FocusLeft,
        Self::FocusRight,
        Self::ToggleFiles,
        Self::ToggleTerminal,
        Self::ToggleGit,
    ];

    /// Its keystroke, as `nsh/keymap` writes them.
    fn keys(self) -> &'static str {
        match self {
            Self::Search => "mod+k",
            Self::NewTask => "mod+n",
            Self::ToggleSidebar => "mod+b",
            Self::ToggleSplit => "mod+\\",
            Self::FocusLeft => "mod+1",
            Self::FocusRight => "mod+2",
            Self::ToggleFiles => "mod+e",
            Self::ToggleTerminal => "mod+`",
            Self::ToggleGit => "mod+g",
        }
    }

    /// Its keys as a hint shows them (`Ctrl+K`).
    pub(crate) fn hint(self) -> String {
        Shortcut::parse(self.keys(), false)
            .map(|shortcut| shortcut.label())
            .unwrap_or_default()
    }
}

impl Workspace {
    /// Binds every shortcut for the app's life. Call once, under the
    /// app's owner.
    pub(crate) fn bind_shortcuts(self) {
        for action in Action::ALL {
            let options = KeyOptions {
                scope: KeyScope::App,
                ..KeyOptions::default()
            };
            on_key_with(action.keys(), options, move |_| self.run(action));
        }
    }

    /// Whether a dialog or menu is open: it takes the keys, as in Antumi.
    fn overlay_open(self) -> bool {
        self.task_form_open.get_untracked()
            || self.search.open.get_untracked()
            || self.agent_menu.get_untracked()
    }

    /// Does what `action` says, unless a dialog is open.
    fn run(self, action: Action) {
        if self.overlay_open() {
            tracing::debug!("shortcut {:?} ignored under a dialog", action);
            return;
        }
        tracing::debug!("shortcut {:?}", action);
        match action {
            Action::Search => self.open_search(),
            Action::NewTask => {
                self.route.set(Route::Tasks);
                self.open_task_form();
            }
            Action::ToggleSidebar => self
                .sidebar_collapsed
                .update(|collapsed| *collapsed = !*collapsed),
            Action::ToggleSplit => self.toggle_split(),
            Action::FocusLeft => self.focus_side(Side::Left),
            Action::FocusRight => self.focus_side(Side::Right),
            Action::ToggleFiles => self.toggle_panel(PanelTab::Files),
            Action::ToggleTerminal => self.toggle_panel(PanelTab::Terminal),
            Action::ToggleGit => self.toggle_panel(PanelTab::Git),
        }
    }

    /// Opens the right panel on `tab`, or closes it when it already
    /// shows that tab.
    fn toggle_panel(self, tab: PanelTab) {
        let showing = self.inspector_open.get_untracked()
            && self.bench.tab.get_untracked() == tab;
        if showing {
            self.inspector_open.set(false);
            return;
        }
        self.inspector_note.set(None);
        self.bench.tab.set(tab);
        self.inspector_open.set(true);
    }
}
