//! The settings an agent offers for its session: model, mode, reasoning
//! effort (`docs/specs/M2-session.md` §2.9, 2.4a).

use agent_client_protocol::v1::schema::{
    SessionConfigKind, SessionConfigOption, SessionConfigSelectOption,
    SessionConfigSelectOptions, SessionModeState,
};
use helm_protocol::model::{ConfigChoice, ConfigOption};

use super::recorder::{Normalize, wire_name};

/// The id Helm gives the setting a legacy `modes` answer describes.
pub(super) const LEGACY_MODE: &str = "mode";

/// How a setting is changed at the agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ConfigRoute {
    /// `session/set_config_option`.
    Option,
    /// `session/set_mode`, for agents that only answer `modes`.
    LegacyMode,
}

/// What a session's agent offers now.
#[derive(Debug, Default)]
pub(super) struct SessionConfig {
    options: Vec<ConfigOption>,
    /// The `mode` option came from `modes`, not `configOptions`.
    legacy_mode: bool,
}

impl SessionConfig {
    /// What `session/new` or `session/load` answered: its `configOptions`,
    /// with `modes` as one more option when those name no mode.
    pub(super) fn offered(
        config_options: Option<&[SessionConfigOption]>,
        modes: Option<&SessionModeState>,
    ) -> Self {
        let mut config = Self::default();
        config.replace(config_options.unwrap_or_default());
        if let Some(modes) = modes
            && config.option(LEGACY_MODE).is_none()
        {
            config.options.push(modes.normalize());
            config.legacy_mode = true;
        }
        config
    }

    /// Takes the full set a `config_option_update` or a
    /// `set_config_option` answer carries.
    pub(super) fn replace(&mut self, options: &[SessionConfigOption]) {
        self.options =
            options.iter().filter_map(Normalize::normalize).collect();
        self.legacy_mode = false;
    }

    /// The setting `id`.
    pub(super) fn option(&self, id: &str) -> Option<&ConfigOption> {
        self.options.iter().find(|option| option.id == id)
    }

    /// How setting `id` is changed, if the agent offers it.
    pub(super) fn route(&self, id: &str) -> Option<ConfigRoute> {
        self.option(id)?;
        Some(if self.legacy_mode && id == LEGACY_MODE {
            ConfigRoute::LegacyMode
        } else {
            ConfigRoute::Option
        })
    }

    /// Records that `id` now holds `value`.
    pub(super) fn set_current(&mut self, id: &str, value: &str) {
        if let Some(option) =
            self.options.iter_mut().find(|option| option.id == id)
        {
            value.clone_into(&mut option.current);
        }
    }

    /// The model the session runs on, if the agent offers one as a setting.
    pub(super) fn model(&self) -> Option<String> {
        self.options
            .iter()
            .find(|option| {
                option.category.as_deref() == Some("model")
                    || option.id == "model"
            })
            .map(|option| option.current.clone())
    }

    /// Every setting, as clients see them.
    pub(super) fn options(&self) -> Vec<ConfigOption> {
        self.options.clone()
    }
}

impl Normalize for SessionConfigSelectOption {
    type Normalized = ConfigChoice;

    fn normalize(&self) -> ConfigChoice {
        ConfigChoice {
            value: self.value.to_string(),
            name: self.name.clone(),
            description: self.description.clone(),
        }
    }
}

impl Normalize for SessionConfigOption {
    /// `None` for anything but a select: toggles come later.
    type Normalized = Option<ConfigOption>;

    fn normalize(&self) -> Option<ConfigOption> {
        let SessionConfigKind::Select(select) = &self.kind else {
            // shortcut: boolean settings are not offered yet; add a toggle
            // when an agent needs one.
            return None;
        };
        let choices = match &select.options {
            SessionConfigSelectOptions::Ungrouped(options) => {
                options.iter().map(Normalize::normalize).collect()
            }
            SessionConfigSelectOptions::Grouped(groups) => groups
                .iter()
                .flat_map(|group| {
                    group.options.iter().map(Normalize::normalize)
                })
                .collect(),
            _ => Vec::new(),
        };
        Some(
            ConfigOption::builder()
                .id(self.id.to_string())
                .name(self.name.clone())
                .category(self.category.as_ref().map(wire_name))
                .current(select.current_value.to_string())
                .choices(choices)
                .build(),
        )
    }
}

impl Normalize for SessionModeState {
    type Normalized = ConfigOption;

    fn normalize(&self) -> ConfigOption {
        ConfigOption::builder()
            .id(LEGACY_MODE)
            .name("Mode")
            .category(Some(LEGACY_MODE.to_owned()))
            .current(self.current_mode_id.to_string())
            .choices(
                self.available_modes
                    .iter()
                    .map(|mode| ConfigChoice {
                        value: mode.id.to_string(),
                        name: mode.name.clone(),
                        description: mode.description.clone(),
                    })
                    .collect(),
            )
            .build()
    }
}
