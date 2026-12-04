//! Antumi's five palettes, each a light and a dark set of theme tokens
//! (`themes/*.json`, generated from Antumi's `styles.css`).

use nsh_base::Theme;
use nsh_core::prelude::*;
use nsh_core::t;

/// One of the palettes the status bar cycles through.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Palette {
    /// Antumi's default.
    #[default]
    Terracotta,
    Indigo,
    Nord,
    Paper,
    Catppuccin,
}

impl Palette {
    /// The palette after this one, wrapping around.
    pub(crate) fn next(self) -> Self {
        match self {
            Self::Terracotta => Self::Indigo,
            Self::Indigo => Self::Nord,
            Self::Nord => Self::Paper,
            Self::Paper => Self::Catppuccin,
            Self::Catppuccin => Self::Terracotta,
        }
    }

    /// The name shown in the status bar.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Terracotta => "Terracotta",
            Self::Indigo => "Indigo",
            Self::Nord => "Nord",
            Self::Paper => "Paper",
            Self::Catppuccin => "Catppuccin",
        }
    }

    /// The palette's theme file.
    fn json(self) -> &'static str {
        match self {
            Self::Terracotta => include_str!("../themes/terracotta.json"),
            Self::Indigo => include_str!("../themes/indigo.json"),
            Self::Nord => include_str!("../themes/nord.json"),
            Self::Paper => include_str!("../themes/paper.json"),
            Self::Catppuccin => include_str!("../themes/catppuccin.json"),
        }
    }

    /// Makes this palette's tokens the app's.
    pub(crate) fn apply(self) {
        match Theme::from_json(self.json()) {
            Ok(theme) => set_tokens(theme),
            // The files are built in, so this is a bug in one of them.
            Err(error) => {
                tracing::error!(
                    "palette {} failed to parse: {}",
                    self.label(),
                    error
                );
            }
        }
    }
}

/// Steps through light, dark and the system's choice.
pub(crate) trait AppearanceCycle {
    /// The appearance after this one, wrapping around.
    fn next(self) -> Self;
    /// The name shown in the status bar.
    fn label(self) -> String;
}

impl AppearanceCycle for Appearance {
    fn next(self) -> Self {
        match self {
            Self::System => Self::Light,
            Self::Light => Self::Dark,
            Self::Dark => Self::System,
        }
    }

    fn label(self) -> String {
        match self {
            Self::System => t!("跟随系统"),
            Self::Light => t!("浅色"),
            Self::Dark => t!("深色"),
        }
    }
}
