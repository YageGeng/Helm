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

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::Language;

    /// The literal keys of every `t!("...")` in the crate's sources.
    fn literal_keys() -> Vec<String> {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        // Module folders (`chat/`) hold sources too.
        let mut dirs = vec![src];
        let mut files = Vec::new();
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).expect("src lists") {
                let path = entry.expect("an entry").path();
                if path.is_dir() {
                    dirs.push(path);
                } else {
                    files.push(path);
                }
            }
        }
        let mut keys = Vec::new();
        for path in files {
            // This file only names the macro, in comments and in this test.
            if path.ends_with("language.rs") {
                continue;
            }
            let text = std::fs::read_to_string(&path).expect("a source reads");
            let source: String = text
                .lines()
                .filter(|line| !line.trim_start().starts_with("//"))
                .collect::<Vec<_>>()
                .join("\n");
            for (at, _) in source.match_indices("t!(") {
                // `format!(` ends in `t!(` too: the macro starts a word.
                let starts_word = source
                    .get(..at)
                    .and_then(|before| before.chars().next_back())
                    .is_none_or(|c| !c.is_alphanumeric() && c != '_');
                let Some(rest) = source.get(at + 3..) else {
                    continue;
                };
                let Some(quoted) = rest.trim_start().strip_prefix('"') else {
                    continue;
                };
                if !starts_word {
                    continue;
                }
                let key: String =
                    quoted.chars().take_while(|c| *c != '"').collect();
                keys.push(key);
            }
        }
        keys
    }

    #[test]
    fn every_literal_key_has_both_languages() {
        for language in [Language::Chinese, Language::English] {
            let texts: HashMap<String, String> =
                serde_json::from_str(language.json())
                    .expect("the locale parses");
            let missing: Vec<String> = literal_keys()
                .into_iter()
                .filter(|key| !texts.contains_key(key))
                .collect();
            assert!(
                missing.is_empty(),
                "{} lacks {:?}",
                language.tag(),
                missing
            );
        }
    }
}
