//! Antumi's five palettes, each a light and a dark set of theme tokens
//! (`themes/*.json`, generated from Antumi's `styles.css`).

use crate::preferences::UiChoice;
use nsh_base::Theme;
use nsh_core::prelude::*;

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

impl UiChoice for Palette {
    const ALL: &'static [Self] = &[
        Self::Terracotta,
        Self::Indigo,
        Self::Nord,
        Self::Paper,
        Self::Catppuccin,
    ];

    fn tag(self) -> &'static str {
        match self {
            Self::Terracotta => "terracotta",
            Self::Indigo => "indigo",
            Self::Nord => "nord",
            Self::Paper => "paper",
            Self::Catppuccin => "catppuccin",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Terracotta => "Terracotta",
            Self::Indigo => "Indigo",
            Self::Nord => "Nord",
            Self::Paper => "Paper",
            Self::Catppuccin => "Catppuccin",
        }
    }
}

impl Palette {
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
