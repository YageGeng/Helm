//! The UI languages. Texts are looked up and formatted by nsh's `t!`
//! (rust-i18n underneath, `%{name}` placeholders); the keys are the
//! Chinese texts themselves, and `locales/*.json` hold each language.

use std::collections::HashMap;

use nsh_core::i18n::{add_translations, set_locale};
use nsh_core::platform::Locale;

/// One of the languages the status bar switches between.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub(crate) enum Language {
    /// Simplified Chinese, the default.
    #[default]
    Chinese,
    English,
}

impl Language {
    /// The other language.
    pub(crate) fn next(self) -> Self {
        match self {
            Self::Chinese => Self::English,
            Self::English => Self::Chinese,
        }
    }

    /// Its own name, shown in the status bar in that language.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Chinese => "中文",
            Self::English => "English",
        }
    }

    /// Its locale tag, as the `locales/` files are named.
    fn tag(self) -> &'static str {
        match self {
            Self::Chinese => "zh-CN",
            Self::English => "en",
        }
    }

    /// Its translations file.
    fn json(self) -> &'static str {
        match self {
            Self::Chinese => include_str!("../locales/zh-CN.json"),
            Self::English => include_str!("../locales/en.json"),
        }
    }

    /// Loads every language's texts: `nsh build` would bundle `locales/`,
    /// but `cargo run` does not, so they are built in here.
    pub(crate) fn install() {
        let map: HashMap<String, HashMap<String, String>> =
            [Self::Chinese, Self::English]
                .into_iter()
                .filter_map(|language| {
                    match serde_json::from_str(language.json()) {
                        Ok(texts) => Some((language.tag().to_owned(), texts)),
                        // The files are built in, so this is a bug in one.
                        Err(error) => {
                            tracing::error!(
                                "locale {} failed to parse: {}",
                                language.tag(),
                                error
                            );
                            None
                        }
                    }
                })
                .collect();
        add_translations(map);
    }

    /// Shows the UI in this language.
    pub(crate) fn apply(self) {
        tracing::info!("switching the UI language to {}", self.tag());
        set_locale(Locale::parse(self.tag()));
    }
}
