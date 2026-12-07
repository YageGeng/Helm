//! The settings page (`docs/specs/M5-settings.md`): its sections on the
//! left, the chosen one on the right; the 通用 section's choices, kept by
//! the core and applied here.

mod chat;

pub(crate) use chat::ArchiveShelf;

use helm_protocol::settings::{
    GeneralSettings, GetSettings, SetSettings, SettingsState,
};
use nsh_base::theme;
use nsh_core::prelude::*;
use nsh_core::t;

use crate::language::Language;
use crate::palette::Palette;
use crate::ui;
use crate::{BODY, SMALL, Workspace, token};

/// A UI choice kept in the settings under a fixed tag.
pub(crate) trait UiChoice: Copy + PartialEq + Sized + 'static {
    /// Every choice, in the order they are offered.
    const ALL: &'static [Self];
    /// How the settings name it.
    fn tag(self) -> &'static str;
    /// Its name as shown, a translation key where it differs by language.
    fn label(self) -> &'static str;
    /// The choice `tag` names, if any.
    fn from_tag(tag: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|choice| choice.tag() == tag)
    }
    /// The choice after this one in `ALL`, wrapping around.
    fn next(self) -> Self {
        // Cycle `ALL` twice so the one after the last is the first.
        Self::ALL
            .iter()
            .chain(Self::ALL)
            .skip_while(|&&choice| choice != self)
            .nth(1)
            .copied()
            .unwrap_or(self)
    }
    /// Every choice with its name, as `ui::segmented` takes them.
    fn choices() -> Vec<(Self, &'static str)> {
        Self::ALL
            .iter()
            .map(|&choice| (choice, choice.label()))
            .collect()
    }
}

impl UiChoice for Appearance {
    const ALL: &'static [Self] = &[Self::System, Self::Light, Self::Dark];

    fn tag(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::System => "跟随系统",
            Self::Light => "浅色",
            Self::Dark => "深色",
        }
    }
}

/// The sections of the settings page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum SettingsSection {
    #[default]
    General,
    Chat,
    Accounts,
}

impl SettingsSection {
    /// Every section, in the order the page lists them.
    const ALL: [Self; 3] = [Self::General, Self::Chat, Self::Accounts];

    /// Its name.
    fn label(self) -> String {
        match self {
            Self::General => t!("通用"),
            Self::Chat => t!("会话"),
            Self::Accounts => t!("账号"),
        }
    }
}

impl Workspace {
    /// Loads the settings and applies the UI's choices.
    pub(crate) async fn load_settings(self) {
        let Some(client) = self.client() else {
            return;
        };
        match client.call(GetSettings {}).await {
            Ok(state) => self.settings_changed(state),
            Err(error) => tracing::warn!("loading settings failed: {}", error),
        }
    }

    /// Takes `state` as the settings: the language, palette and
    /// appearance it names are applied when they differ from the shown.
    pub(crate) fn settings_changed(self, state: SettingsState) {
        let general = &state.settings.general;
        if let Some(language) =
            general.language.as_deref().and_then(Language::from_tag)
            && language != self.language.get_untracked()
        {
            language.apply();
            self.language.set(language);
        }
        if let Some(palette) =
            general.palette.as_deref().and_then(Palette::from_tag)
            && palette != self.palette.get_untracked()
        {
            palette.apply();
            self.palette.set(palette);
        }
        if let Some(appearance) =
            general.appearance.as_deref().and_then(Appearance::from_tag)
            && appearance != self.appearance.get_untracked()
        {
            set_color_scheme(appearance);
            self.appearance.set(appearance);
        }
        self.settings.set(state);
    }

    /// Changes the 通用 section by `change` and saves it.
    /// The kept copy changes first, so a second change made before the
    /// core answers builds on this one instead of undoing it.
    fn save_general(self, change: impl FnOnce(&mut GeneralSettings)) {
        self.settings
            .update(|state| change(&mut state.settings.general));
        self.save_settings(SetSettings {
            general: Some(
                self.settings
                    .with_untracked(|state| state.settings.general.clone()),
            ),
            ..SetSettings::default()
        });
    }

    /// Shows the UI in `language` and keeps it.
    pub(crate) fn choose_language(self, language: Language) {
        language.apply();
        self.language.set(language);
        self.save_general(|general| {
            general.language = Some(language.tag().to_owned());
        });
    }

    /// Shows `palette` and keeps it.
    pub(crate) fn choose_palette(self, palette: Palette) {
        palette.apply();
        self.palette.set(palette);
        self.save_general(|general| {
            general.palette = Some(palette.tag().to_owned());
        });
    }

    /// Shows `appearance` and keeps it.
    pub(crate) fn choose_appearance(self, appearance: Appearance) {
        set_color_scheme(appearance);
        self.appearance.set(appearance);
        self.save_general(|general| {
            general.appearance = Some(appearance.tag().to_owned());
        });
    }

    /// The agent new conversations start on: the chosen one while it is
    /// installed, else the first installed one.
    pub(crate) fn default_agent(self) -> Option<String> {
        let chosen = self.settings.with_untracked(|state| {
            state.settings.general.default_agent.clone()
        });
        self.agents.with_untracked(|agents| {
            let installed = |id: &String| {
                agents
                    .iter()
                    .any(|agent| agent.available && agent.id == *id)
            };
            chosen.filter(installed).or_else(|| {
                agents
                    .iter()
                    .find(|agent| agent.available)
                    .map(|agent| agent.id.clone())
            })
        })
    }

    /// The settings page: the sections, then the chosen one.
    pub(crate) fn settings_page(self) -> impl IntoElement {
        let section = self.settings_section;
        view()
            .flex_1()
            .px(px(24.0))
            .pt(px(20.0))
            .gap(px(16.0))
            .child(ui::page_header(t!("设置"), t!("账号与偏好"), view()))
            .child(when(
                move || self.settings.with(|state| state.problem.is_some()),
                move || {
                    text(move || {
                        let problem = self
                            .settings
                            .with(|state| state.problem.clone())
                            .unwrap_or_default();
                        t!(
                            "设置文件有误，正在使用默认设置：%{problem}",
                            problem = problem
                        )
                    })
                    .text_size(px(SMALL))
                    .text_color(move || theme().destructive)
                },
            ))
            // Why the last save failed, whichever section made it.
            .child(when(
                move || self.settings_notice.with(Option::is_some),
                move || {
                    text(move || self.settings_notice.get().unwrap_or_default())
                        .text_size(px(SMALL))
                        .text_color(token("warning"))
                },
            ))
            .child(
                view()
                    .flex_1()
                    .flex_row()
                    .gap(px(24.0))
                    .child(view().w(px(160.0)).gap(px(2.0)).children(
                        SettingsSection::ALL.map(|entry| {
                            let on = move || section.get() == entry;
                            view()
                                .px(px(10.0))
                                .py(px(6.0))
                                .rounded(px(6.0))
                                .bg(move || {
                                    if on() {
                                        token("fill-2")()
                                    } else {
                                        token("surface")()
                                    }
                                })
                                .hover(|s| s.bg(token("fill")))
                                .label(t!(
                                    "设置分区：%{name}",
                                    name = entry.label()
                                ))
                                .on_press(move || section.set(entry))
                                .child(text(entry.label()).text_size(px(BODY)))
                        }),
                    ))
                    .child(
                        scroll().flex_1().child(
                            view()
                                .pb(px(24.0))
                                .gap(px(16.0))
                                .child(when(
                                    move || {
                                        section.get()
                                            == SettingsSection::General
                                    },
                                    move || self.general_section(),
                                ))
                                .child(when(
                                    move || {
                                        section.get() == SettingsSection::Chat
                                    },
                                    move || self.chat_section(),
                                ))
                                .child(when(
                                    move || {
                                        section.get()
                                            == SettingsSection::Accounts
                                    },
                                    move || self.accounts_section(),
                                )),
                        ),
                    ),
            )
    }

    /// One row of a section: its name and hint over its control, which
    /// keeps its own width.
    fn setting_row(
        name: String,
        hint: String,
        control: impl IntoElement,
    ) -> impl IntoElement {
        view()
            .items_start()
            .gap(px(6.0))
            .child(
                text(name)
                    .text_size(px(BODY))
                    .font_weight(FontWeight::MEDIUM),
            )
            .child(
                text(hint)
                    .text_size(px(SMALL))
                    .text_color(token("text-muted")),
            )
            .child(control)
    }

    /// The 通用 section: language, appearance, palette, default agent.
    fn general_section(self) -> impl IntoElement {
        view()
            .gap(px(20.0))
            .child(Self::setting_row(
                t!("语言"),
                t!("界面使用的语言"),
                ui::segmented(
                    &Language::choices(),
                    move || self.language.get(),
                    move |language| self.choose_language(language),
                ),
            ))
            .child(Self::setting_row(
                t!("外观"),
                t!("浅色、深色，或跟随系统"),
                ui::segmented(
                    &Appearance::choices(),
                    move || self.appearance.get(),
                    move |appearance| self.choose_appearance(appearance),
                ),
            ))
            .child(Self::setting_row(
                t!("配色"),
                t!("界面的配色方案"),
                view().flex_row().flex_wrap().gap(px(6.0)).children(
                    Palette::ALL.iter().map(|&palette| {
                        ui::chip(
                            palette.label().to_owned(),
                            move || self.palette.get() == palette,
                            move || self.choose_palette(palette),
                        )
                    }),
                ),
            ))
            .child(Self::setting_row(
                t!("默认 Agent"),
                t!("新建会话、任务和群聊时先选中的 agent"),
                view()
                    .flex_row()
                    .flex_wrap()
                    .gap(px(6.0))
                    .child(ui::chip(
                        t!("自动"),
                        move || {
                            self.settings.with(|state| {
                                state.settings.general.default_agent.is_none()
                            })
                        },
                        move || {
                            self.save_general(|general| {
                                general.default_agent = None;
                            })
                        },
                    ))
                    .child(each(
                        move || {
                            self.agents.with(|agents| {
                                agents
                                    .iter()
                                    .filter(|agent| agent.available)
                                    .cloned()
                                    .collect::<Vec<_>>()
                            })
                        },
                        |agent| agent.id.clone(),
                        move |agent, _| {
                            let agent = agent.get_untracked();
                            let (id, chosen) = (agent.id.clone(), agent.id);
                            ui::chip(
                                agent.name,
                                move || {
                                    self.settings.with(|state| {
                                        state
                                            .settings
                                            .general
                                            .default_agent
                                            .as_ref()
                                            == Some(&chosen)
                                    })
                                },
                                move || {
                                    let id = id.clone();
                                    self.save_general(move |general| {
                                        general.default_agent = Some(id);
                                    })
                                },
                            )
                        },
                    )),
            ))
    }
}

#[cfg(test)]
mod tests {
    use nsh_core::prelude::Appearance;

    use super::UiChoice;
    use crate::language::Language;
    use crate::palette::Palette;

    #[test]
    fn every_choice_reads_back_from_its_tag() {
        fn round_trips<T: UiChoice + std::fmt::Debug>() {
            for &choice in T::ALL {
                assert_eq!(T::from_tag(choice.tag()), Some(choice));
            }
            assert_eq!(T::from_tag("nope"), None);
            // Stepping through `next` visits every choice, then wraps.
            let mut seen = vec![T::ALL[0]];
            while let next = seen.last().copied().unwrap().next()
                && next != T::ALL[0]
            {
                seen.push(next);
            }
            assert_eq!(seen, T::ALL);
        }
        round_trips::<Language>();
        round_trips::<Palette>();
        round_trips::<Appearance>();
    }
}
