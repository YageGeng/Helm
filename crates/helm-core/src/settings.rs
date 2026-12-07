//! Helm's settings (`docs/specs/M5-settings.md` §3.1): `config.json` in
//! Helm's home, read once at start and rewritten whole on each change.

use std::path::PathBuf;

use helm_agents::find_adapter;
use helm_protocol::core::{CoreEvent, RpcError};
use helm_protocol::settings::{
    ChatSettings, GeneralSettings, SetSettings, Settings, SettingsState,
    WorktreeSettings,
};
use helm_store::Store;
use tokio::sync::{Mutex, broadcast};

/// Longest UI choice kept (a locale tag, a palette or appearance name).
const MAX_CHOICE: usize = 64;

/// Most days auto-archiving may wait: ten years.
const MAX_ARCHIVE_DAYS: u32 = 3650;

/// The settings file and what it holds.
#[derive(typed_builder::TypedBuilder)]
pub(crate) struct SettingsFile {
    path: PathBuf,
    /// For checking a worktree folder against the projects.
    store: Store,
    events: broadcast::Sender<CoreEvent>,
    state: Mutex<SettingsState>,
}

impl SettingsFile {
    /// Reads the settings at `path`: the defaults when there is no file,
    /// and also when it cannot be read, with why kept as the problem.
    pub(crate) async fn load(
        path: PathBuf,
        store: Store,
        events: broadcast::Sender<CoreEvent>,
    ) -> Self {
        let state = match tokio::fs::read(&path).await {
            Ok(bytes) => match serde_json::from_slice::<Settings>(&bytes) {
                Ok(settings) => SettingsState {
                    settings,
                    problem: None,
                },
                Err(error) => Self::unreadable(&path, error.to_string()),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                tracing::info!(
                    "no settings at {}, using the defaults",
                    path.display()
                );
                SettingsState::default()
            }
            Err(error) => Self::unreadable(&path, error.to_string()),
        };
        Self::builder()
            .path(path)
            .store(store)
            .events(events)
            .state(Mutex::new(state))
            .build()
    }

    /// The defaults, with `error` as the problem of the file at `path`.
    fn unreadable(path: &std::path::Path, error: String) -> SettingsState {
        tracing::warn!(
            "the settings at {} cannot be read, using the defaults: {}",
            path.display(),
            error
        );
        SettingsState {
            settings: Settings::default(),
            problem: Some(format!("{}：{}", path.display(), error)),
        }
    }

    /// `settings.get`.
    pub(crate) async fn get(&self) -> SettingsState {
        self.state.lock().await.clone()
    }

    /// The settings in use.
    pub(crate) async fn current(&self) -> Settings {
        self.state.lock().await.settings.clone()
    }

    /// `settings.set`: the sections given are checked, written to the
    /// file and told to clients. Refused while the file has a problem,
    /// so a file the user can still fix is never overwritten.
    pub(crate) async fn set(
        &self,
        set: SetSettings,
    ) -> Result<SettingsState, RpcError> {
        let mut state = self.state.lock().await;
        if let Some(problem) = &state.problem {
            tracing::warn!("refused to save settings: {}", problem);
            return Err(RpcError::refused(format!(
                "设置文件有误，修好后重启 Helm：{problem}"
            )));
        }
        let mut settings = state.settings.clone();
        if let Some(general) = set.general {
            Self::check_general(&general)?;
            settings.general = general;
        }
        if let Some(chat) = set.chat {
            Self::check_chat(&chat)?;
            settings.chat = chat;
        }
        if let Some(worktree) = set.worktree {
            self.check_worktree(&worktree).await?;
            settings.worktree = worktree;
        }
        self.write(&settings).await.map_err(|error| {
            tracing::error!(
                "writing the settings to {} failed: {}",
                self.path.display(),
                error
            );
            RpcError::new(
                RpcError::INTERNAL_ERROR,
                format!("保存设置失败：{error}"),
            )
        })?;
        state.settings = settings;
        tracing::info!("saved the settings to {}", self.path.display());
        let _ = self.events.send(CoreEvent::SettingsChanged(state.clone()));
        Ok(state.clone())
    }

    /// `general` checked: short UI choices, and an agent Helm knows.
    fn check_general(general: &GeneralSettings) -> Result<(), RpcError> {
        let choices =
            [&general.language, &general.palette, &general.appearance];
        if choices
            .into_iter()
            .flatten()
            .any(|choice| choice.is_empty() || choice.len() > MAX_CHOICE)
        {
            return Err(RpcError::refused("a UI choice is empty or too long"));
        }
        if let Some(agent) = &general.default_agent
            && find_adapter(agent).is_none()
        {
            return Err(RpcError::refused(format!("unknown agent {agent}")));
        }
        Ok(())
    }

    /// `chat` checked: auto-archiving waits at least a day.
    fn check_chat(chat: &ChatSettings) -> Result<(), RpcError> {
        match chat.auto_archive_days {
            Some(days) if !(1..=MAX_ARCHIVE_DAYS).contains(&days) => {
                Err(RpcError::refused(format!(
                    "自动归档的天数要在 1 到 {MAX_ARCHIVE_DAYS} 之间"
                )))
            }
            _ => Ok(()),
        }
    }

    /// `worktree` checked: its folder is absolute, outside every project
    /// (a worktree inside a checkout would show up in it), and is created
    /// when missing.
    async fn check_worktree(
        &self,
        worktree: &WorktreeSettings,
    ) -> Result<(), RpcError> {
        let Some(root) = &worktree.root else {
            return Ok(());
        };
        // `..` would slip past the project check below, which compares
        // path components as written.
        if !root.is_absolute()
            || root
                .components()
                .any(|part| part == std::path::Component::ParentDir)
        {
            return Err(RpcError::refused(
                "worktree 目录必须是绝对路径，且不能含 ..",
            ));
        }
        let projects = self.store.list_projects().await?;
        if let Some(project) = projects
            .iter()
            .find(|project| root.starts_with(&project.path))
        {
            tracing::info!(
                "refused worktree folder {} inside project {}",
                root.display(),
                project.name
            );
            return Err(RpcError::refused(format!(
                "worktree 目录不能放在项目「{}」里面",
                project.name
            )));
        }
        tokio::fs::create_dir_all(root).await.map_err(|error| {
            tracing::warn!(
                "creating worktree folder {} failed: {}",
                root.display(),
                error
            );
            RpcError::refused(format!("无法创建 {}：{error}", root.display()))
        })
    }

    /// Writes `settings` through a temporary file renamed over the old
    /// one, so a crash midway leaves the old file whole.
    async fn write(&self, settings: &Settings) -> std::io::Result<()> {
        let json = serde_json::to_vec_pretty(settings)?;
        let temporary = self.path.with_extension("json.tmp");
        tokio::fs::write(&temporary, json).await?;
        tokio::fs::rename(&temporary, &self.path).await
    }
}
