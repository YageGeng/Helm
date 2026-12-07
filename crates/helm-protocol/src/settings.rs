//! Helm's settings (`docs/specs/M5-settings.md` §3): kept by the core in
//! `~/.helm/config.json`, one section at a time.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Every setting; a missing section or field takes its default.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default)]
    pub general: GeneralSettings,
    #[serde(default)]
    pub chat: ChatSettings,
    #[serde(default)]
    pub worktree: WorktreeSettings,
}

/// The 通用 section. The UI's own choices are kept as the app names
/// them; the core does not interpret them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GeneralSettings {
    /// The UI language's locale tag, such as `zh-CN`.
    #[serde(default)]
    pub language: Option<String>,
    /// The palette, such as `terracotta`.
    #[serde(default)]
    pub palette: Option<String>,
    /// `system`, `light` or `dark`.
    #[serde(default)]
    pub appearance: Option<String>,
    /// The agent new conversations start on; `None` takes the first one
    /// installed.
    #[serde(default)]
    pub default_agent: Option<String>,
}

/// The 会话 section's conversation rules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChatSettings {
    /// Whether an untitled conversation is named after its first message.
    pub auto_title: bool,
    /// Days without a new message after which an idle conversation is
    /// archived; `None` never archives by itself.
    pub auto_archive_days: Option<u32>,
}

impl Default for ChatSettings {
    /// Titles on, nothing archived by itself.
    fn default() -> Self {
        Self {
            auto_title: true,
            auto_archive_days: None,
        }
    }
}

/// Where tasks' worktrees go and whether finished ones are removed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorktreeSettings {
    /// An absolute folder outside every project; `None` is
    /// `~/.helm/worktrees`. Only new worktrees go there.
    pub root: Option<PathBuf>,
    /// Remove a task's worktree once it is done or abandoned, when
    /// nothing in it can be lost (the rules of `worktree.clean`).
    pub auto_clean: bool,
}

/// The settings and, when `config.json` could not be read, why: then
/// the defaults are in use and nothing is saved until it is fixed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingsState {
    pub settings: Settings,
    #[serde(default)]
    pub problem: Option<String>,
}

/// Params of `settings.get`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetSettings {}

/// Params of `settings.set`: each section given replaces the kept one
/// whole; a section left out stays as it is.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetSettings {
    #[serde(default)]
    pub general: Option<GeneralSettings>,
    #[serde(default)]
    pub chat: Option<ChatSettings>,
    #[serde(default)]
    pub worktree: Option<WorktreeSettings>,
}
