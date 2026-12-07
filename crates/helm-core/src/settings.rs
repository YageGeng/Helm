//! Helm's settings (`docs/specs/M5-settings.md` §3.1): `config.json` in
//! Helm's home, read once at start and rewritten whole on each change.

use std::path::PathBuf;

use helm_agents::find_adapter;
use helm_protocol::core::{CoreEvent, RpcError};
use helm_protocol::settings::{
    GeneralSettings, SetSettings, Settings, SettingsState,
};
use tokio::sync::{Mutex, broadcast};

/// Longest UI choice kept (a locale tag, a palette or appearance name).
const MAX_CHOICE: usize = 64;

/// The settings file and what it holds.
pub(crate) struct SettingsFile {
    path: PathBuf,
    events: broadcast::Sender<CoreEvent>,
    state: Mutex<SettingsState>,
}

impl SettingsFile {
    /// Reads the settings at `path`: the defaults when there is no file,
    /// and also when it cannot be read, with why kept as the problem.
    pub(crate) async fn load(
        path: PathBuf,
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
        Self {
            path,
            events,
            state: Mutex::new(state),
        }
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

    /// Writes `settings` through a temporary file renamed over the old
    /// one, so a crash midway leaves the old file whole.
    async fn write(&self, settings: &Settings) -> std::io::Result<()> {
        let json = serde_json::to_vec_pretty(settings)?;
        let temporary = self.path.with_extension("json.tmp");
        tokio::fs::write(&temporary, json).await?;
        tokio::fs::rename(&temporary, &self.path).await
    }
}
