//! The composer's setting pickers: permission mode, model, reasoning
//! effort and plan mode, as the conversation's agent offers them
//! (`docs/specs/M2-session.md` §2.9, 2.4a).

use helm_protocol::core::{GetConfig, SetConfig};
use helm_protocol::model::{ConfigOption, ConversationId};
use nsh_base::theme;
use nsh_core::prelude::*;
use nsh_core::t;

use crate::chat::ChatPane;
use crate::{Icon, PAGE_READING, SMALL, token};

/// The categories the composer shows, in order, with what screen readers
/// call each picker.
const PICKERS: [(&str, &str); 4] = [
    ("mode", "权限模式"),
    ("model", "模型"),
    ("thought_level", "推理强度"),
    // codex's own category: default or plan (§5.2 plan card).
    ("collaboration_mode", "协作模式"),
];

/// The name of `option`'s chosen value.
fn chosen(option: &ConfigOption) -> String {
    option
        .choices
        .iter()
        .find(|choice| choice.value == option.current)
        .map_or_else(|| option.current.clone(), |choice| choice.name.clone())
}

impl ChatPane {
    /// Loads what `id`'s agent offers, starting its session.
    pub(crate) fn load_config(self, id: ConversationId) {
        self.config.set(Vec::new());
        self.picker.set(None);
        self.workspace.task(async move {
            let Some(client) = self.workspace.client() else {
                return;
            };
            match client
                .call(GetConfig {
                    conversation_id: id.clone(),
                })
                .await
            {
                // The column may show another conversation by now.
                _ if self.open_id_untracked().as_ref() != Some(&id) => {
                    tracing::info!("dropped the settings of {}: left", id);
                }
                Ok(options) => self.config.set(options),
                Err(error) => {
                    tracing::warn!(
                        "loading the settings of {} failed: {}",
                        id,
                        error
                    );
                    self.notice.set(Some(t!(
                        "agent 启动失败：%{error}",
                        error = error
                    )));
                }
            }
        });
    }

    /// Chooses `value` for setting `config_id`.
    fn choose(self, config_id: String, value: String) {
        self.picker.set(None);
        let Some(conversation_id) = self.open_id_untracked() else {
            return;
        };
        self.workspace.task(async move {
            let Some(client) = self.workspace.client() else {
                return;
            };
            let set = SetConfig {
                conversation_id: conversation_id.clone(),
                config_id,
                value,
            };
            match client.call(set).await {
                // The column may show another conversation by now.
                _ if self.open_id_untracked().as_ref()
                    != Some(&conversation_id) =>
                {
                    tracing::info!(
                        "dropped a setting change of {}: left",
                        conversation_id
                    );
                }
                Ok(options) => self.config.set(options),
                Err(error) => {
                    tracing::warn!("changing a setting failed: {}", error);
                    self.notice
                        .set(Some(t!("切换失败：%{error}", error = error)));
                }
            }
        });
    }

    /// The offered setting of `category`.
    fn setting(self, category: &str) -> Option<ConfigOption> {
        self.config.with(|options| {
            options
                .iter()
                .find(|option| option.category.as_deref() == Some(category))
                .cloned()
        })
    }

    /// The composer's picker buttons, one per offered category.
    pub(crate) fn setting_buttons(self) -> impl IntoElement {
        view().flex_row().items_center().gap(px(4.0)).child(each(
            move || {
                PICKERS
                    .into_iter()
                    .filter(|(category, _)| self.setting(category).is_some())
                    .collect::<Vec<_>>()
            },
            |(category, _)| *category,
            move |entry, _| {
                let (category, spoken) = entry.get_untracked();
                view()
                    .h(px(24.0))
                    .pl(px(8.0))
                    .pr(px(4.0))
                    .flex_row()
                    .items_center()
                    .gap(px(2.0))
                    .rounded(px(6.0))
                    .text_color(token("text-muted"))
                    .bg(move || {
                        if self.picker.get().as_deref() == Some(category) {
                            token("fill")()
                        } else {
                            nsh_core::element::AdaptiveColor::TRANSPARENT
                        }
                    })
                    .hover(|s| {
                        s.bg(token("fill"))
                            .text_color(move || theme().foreground)
                    })
                    .label(spoken)
                    .on_press(move || {
                        let open = self.picker.get_untracked();
                        self.picker.set(
                            (open.as_deref() != Some(category))
                                .then(|| category.to_owned()),
                        );
                    })
                    .child(
                        text(move || {
                            self.setting(category)
                                .as_ref()
                                .map(chosen)
                                .unwrap_or_default()
                        })
                        .text_size(px(SMALL)),
                    )
                    .child(
                        view()
                            .opacity(0.7)
                            .child(Icon::ChevronDown.sized(14.0)),
                    )
            },
        ))
    }

    /// The open picker's choices, above the composer.
    pub(crate) fn picker_list(self) -> impl IntoElement {
        let option = move || {
            self.picker
                .get()
                .and_then(|category| self.setting(&category))
        };
        view()
            .w_full()
            .max_w(px(PAGE_READING))
            .self_center()
            .px(px(16.0))
            .pb(px(8.0))
            .child(
                view()
                    .self_start()
                    .min_w(px(220.0))
                    .p(px(4.0))
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(move || theme().border)
                    .bg(token("surface"))
                    .shadow_md()
                    .child(
                        text(move || {
                            let open = self.picker.get();
                            PICKERS
                                .iter()
                                .find(|(category, _)| {
                                    open.as_deref() == Some(*category)
                                })
                                .map_or("", |(_, spoken)| *spoken)
                        })
                        .px(px(8.0))
                        .pt(px(4.0))
                        .pb(px(2.0))
                        .text_size(px(11.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(token("text-muted")),
                    )
                    .child(each(
                        move || {
                            option()
                                .map(|option| {
                                    option
                                        .choices
                                        .iter()
                                        .map(|choice| {
                                            (option.id.clone(), choice.clone())
                                        })
                                        .collect::<Vec<_>>()
                                })
                                .unwrap_or_default()
                        },
                        |(id, choice)| format!("{id}/{}", choice.value),
                        move |entry, _| {
                            let (id, choice) = entry.get_untracked();
                            let value = choice.value.clone();
                            // The row stays while the choice is offered, so
                            // the check mark follows the setting as it moves.
                            let (setting, picked) = (id.clone(), value.clone());
                            let current = move || {
                                self.config.with(|options| {
                                    options.iter().any(|option| {
                                        option.id == setting
                                            && option.current == picked
                                    })
                                })
                            };
                            view()
                                .px(px(8.0))
                                .py(px(6.0))
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .rounded(px(6.0))
                                .hover(|s| s.bg(token("fill")))
                                .label(t!("选择：%{name}", name = choice.name))
                                .on_press(move || {
                                    self.choose(id.clone(), value.clone())
                                })
                                .child(
                                    text(choice.name)
                                        .text_size(px(13.0))
                                        .flex_1(),
                                )
                                .child(when(current, || {
                                    view()
                                        .text_color(move || theme().primary)
                                        .child(Icon::Check.sized(16.0))
                                }))
                        },
                    )),
            )
    }
}
