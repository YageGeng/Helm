//! Antumi's shared controls, drawn from the theme tokens: text buttons,
//! icon buttons, segmented choices, tags, count pills and page headers.
//! Every page builds on these so sizes and states stay alike.

use nsh_base::{Input, theme};
use nsh_core::element::AdaptiveColor;
use nsh_core::prelude::*;
use nsh_core::t;

use crate::{Icon, SMALL, token};

/// Antumi's monospace stack, for paths, branches and counts.
pub(crate) const MONO: &str = "JetBrains Mono, Cascadia Code, monospace";

/// How a text button reads (Antumi `.button`, `.primary`, `.ghost`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tone {
    /// Bordered, on the surface.
    Plain,
    /// Filled with the brand color: the one main step.
    Primary,
    /// No border or fill until hovered.
    Ghost,
}

/// A 28px text button with an optional leading icon; `caption` also
/// names it for screen readers.
pub(crate) fn button(
    caption: impl IntoReactive<SharedString> + Clone + 'static,
    icon: Option<Icon>,
    tone: Tone,
    on_press: impl Fn() + 'static,
) -> View {
    let base = view()
        .h(px(28.0))
        .px(px(10.0))
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .flex_shrink_0()
        .rounded(px(8.0))
        .label(caption.clone())
        .on_press(on_press);
    let styled = match tone {
        Tone::Plain => base
            .border_1()
            .border_color(token("border-2"))
            .bg(token("surface"))
            .hover(|s| s.bg(token("fill"))),
        Tone::Primary => base
            .bg(move || theme().primary)
            .text_color(move || theme().primary_foreground)
            .hover(|s| s.opacity(0.88)),
        Tone::Ghost => base.text_color(token("text-muted")).hover(|s| {
            s.bg(token("fill")).text_color(move || theme().foreground)
        }),
    };
    styled.children(icon.map(|icon| icon.sized(14.0))).child(
        text(caption).text_size(px(SMALL)).font_weight(
            if tone == Tone::Primary {
                FontWeight::MEDIUM
            } else {
                FontWeight::NORMAL
            },
        ),
    )
}

/// A square icon-only button (Antumi `.icon-button`): `size` points wide,
/// muted until hovered; `label` names it for screen readers.
pub(crate) fn tool(
    icon: Icon,
    label: impl Into<SharedString>,
    size: f32,
    on_press: impl Fn() + 'static,
) -> View {
    view()
        .w(px(size))
        .h(px(size))
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .rounded(px(6.0))
        .text_color(token("text-muted"))
        .hover(|s| s.bg(token("fill")).text_color(move || theme().foreground))
        .label(label.into())
        .on_press(on_press)
        .child(icon.sized((size * 0.57).round()))
}

/// A segmented control (Antumi `.segmented`): one choice of `choices`
/// raised, `pick` called with the pressed one.
pub(crate) fn segmented<T: Copy + PartialEq + 'static>(
    choices: &[(T, &'static str)],
    current: impl Fn() -> T + Copy + 'static,
    pick: impl Fn(T) + Copy + 'static,
) -> impl IntoElement {
    view()
        .flex_row()
        .p(px(2.0))
        .gap(px(2.0))
        .rounded(px(8.0))
        .bg(token("fill"))
        .children(choices.iter().map(|&(value, caption)| {
            let on = move || current() == value;
            view()
                .h(px(22.0))
                .px(px(10.0))
                .justify_center()
                .rounded(px(6.0))
                .border_1()
                .border_color(move || {
                    if on() {
                        theme().border
                    } else {
                        AdaptiveColor::TRANSPARENT
                    }
                })
                .bg(move || {
                    if on() {
                        token("surface")()
                    } else {
                        AdaptiveColor::TRANSPARENT
                    }
                })
                .label(t!(caption))
                .on_press(move || pick(value))
                .child(
                    text(t!(caption))
                        .text_size(px(SMALL))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(move || {
                            if on() {
                                theme().primary
                            } else {
                                token("text-muted")()
                            }
                        }),
                )
        }))
}

/// A small tag (Antumi `.tag`): 11px muted text on a faint fill.
pub(crate) fn tag(
    caption: impl IntoReactive<SharedString>,
) -> impl IntoElement {
    view()
        .px(px(6.0))
        .h(px(18.0))
        .justify_center()
        .rounded(px(4.0))
        .bg(token("fill-2"))
        .child(
            text(caption)
                .text_size(px(11.0))
                .text_color(token("text-muted")),
        )
}

/// A round count pill (Antumi `.count-pill`).
pub(crate) fn count_pill(
    count: impl Fn() -> String + 'static,
) -> impl IntoElement {
    view()
        .px(px(6.0))
        .h(px(16.0))
        .justify_center()
        .rounded(px(999.0))
        .bg(token("fill-2"))
        .child(
            text(count)
                .text_size(px(10.0))
                .tabular_nums()
                .text_color(token("text-muted")),
        )
}

/// A page's header row (Antumi `.page-header`): a 22px title, a muted
/// subtitle under it and `trailing` controls on the right.
pub(crate) fn page_header(
    title: impl IntoReactive<SharedString>,
    subtitle: impl IntoReactive<SharedString>,
    trailing: impl IntoElement,
) -> impl IntoElement {
    view()
        .flex_row()
        .items_center()
        .gap(px(12.0))
        .child(
            view()
                .flex_1()
                .gap(px(4.0))
                .child(
                    text(title)
                        .text_size(px(22.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .truncate(),
                )
                .child(
                    text(subtitle)
                        .text_size(px(13.0))
                        .text_color(token("text-muted")),
                ),
        )
        .child(trailing)
}

/// A muted empty-state line.
pub(crate) fn empty_note(
    caption: impl IntoReactive<SharedString>,
) -> impl IntoElement {
    text(caption)
        .text_size(px(SMALL))
        .text_color(token("text-muted"))
}

/// A pill choice (Antumi `.property-chip`): the new-task dialog's
/// fields, the search box's tabs; `selected` tints it with the brand
/// color so the choice reads at a glance.
pub(crate) fn chip(
    label: String,
    selected: impl Fn() -> bool + Clone + 'static,
    on_press: impl Fn() + 'static,
) -> impl IntoElement {
    let (edge, fill, ink) = (selected.clone(), selected.clone(), selected);
    view()
        .h(px(32.0))
        .px(px(12.0))
        .justify_center()
        .rounded(px(999.0))
        .border_1()
        .border_color(move || {
            if edge() {
                theme().primary.opacity(0.55)
            } else {
                token("border-2")()
            }
        })
        .bg(move || {
            if fill() {
                token("accent-bg")()
            } else {
                token("surface")()
            }
        })
        .hover(|s| s.bg(token("fill")))
        .label(label.clone())
        .on_press(on_press)
        .child(text(label).text_size(px(13.0)).text_color(move || {
            if ink() {
                theme().primary
            } else {
                token("text-muted")()
            }
        }))
}

/// A bordered card with a small heading over `body` (Antumi `.panel`).
pub(crate) fn card_section(
    heading: impl IntoReactive<SharedString>,
    body: impl IntoElement,
) -> impl IntoElement {
    view()
        .p(px(14.0))
        .gap(px(10.0))
        .rounded(px(10.0))
        .border_1()
        .border_color(move || theme().border)
        .bg(token("surface"))
        .child(
            text(heading)
                .text_size(px(SMALL))
                .font_weight(FontWeight::MEDIUM)
                .text_color(token("text-muted")),
        )
        .child(body)
}

/// The hues agent avatars take, light and dark: the brand orange, then
/// blue, green, purple, teal, pink, amber and slate.
const AVATAR_HUES: [AdaptiveColor; 8] = [
    AdaptiveColor::rgb(0xc2542d, 0xe0754c),
    AdaptiveColor::rgb(0x2f6fdb, 0x6aa0ff),
    AdaptiveColor::rgb(0x3b8a4f, 0x6cc183),
    AdaptiveColor::rgb(0x7c4dcc, 0xa98bf0),
    AdaptiveColor::rgb(0x1f8a8a, 0x52c4c4),
    AdaptiveColor::rgb(0xc23d7a, 0xe777aa),
    AdaptiveColor::rgb(0xb07a12, 0xe0b04c),
    AdaptiveColor::rgb(0x52606d, 0x9aa8b5),
];

/// A rounded square with `name`'s first letter on a tint of a hue picked
/// from the name, so one agent or speaker keeps one color everywhere.
pub(crate) fn avatar(
    name: impl Fn() -> String + Clone + 'static,
    size: f32,
) -> View {
    let hue = move |name: &str| {
        // FNV-1a: stable across runs, unlike the std hasher.
        let hash = name.bytes().fold(0x811c_9dc5_u32, |hash, byte| {
            (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
        });
        AVATAR_HUES
            .get(hash as usize % AVATAR_HUES.len())
            .copied()
            .unwrap_or(AVATAR_HUES[0])
    };
    let (fill, ink) = (name.clone(), name.clone());
    view()
        .w(px(size))
        .h(px(size))
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .rounded(px((size * 0.3).round()))
        .bg(move || hue(&fill()).opacity(0.16))
        .child(
            text(move || {
                name()
                    .chars()
                    .next()
                    .map(|first| first.to_uppercase().collect::<String>())
                    .unwrap_or_default()
            })
            .text_size(px((size * 0.5).round()))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(move || hue(&ink())),
        )
}

/// A dialog row: its name in a fixed column, then its choices wrapping.
pub(crate) fn form_row(
    name: &'static str,
    body: impl IntoElement,
) -> impl IntoElement {
    view()
        .flex_row()
        .items_center()
        .gap(px(12.0))
        .child(
            text(t!(name))
                .w(px(64.0))
                .flex_shrink_0()
                .text_size(px(13.0))
                .text_color(token("text-muted")),
        )
        .child(
            view()
                .flex_1()
                .flex_row()
                .flex_wrap()
                .gap(px(8.0))
                .child(body),
        )
}

/// A text field drawn as a box (Antumi `.input`), so it reads as a place
/// to type before anything is in it.
pub(crate) trait Boxed {
    /// This field, bordered and padded on the surface.
    fn boxed(self) -> Self;
}

impl Boxed for Input {
    fn boxed(self) -> Self {
        self.px(px(10.0))
            .py(px(7.0))
            .rounded(px(8.0))
            .border_1()
            .border_color(token("border-2"))
            .bg(token("surface"))
    }
}

/// A page's empty state: an icon on a tinted disc, a line saying what
/// is missing, a hint on what it is for, and `action` to make the first.
pub(crate) fn empty_state(
    icon: Icon,
    title: String,
    hint: String,
    action: impl IntoElement,
) -> impl IntoElement {
    view()
        .py(px(48.0))
        .items_center()
        .gap(px(10.0))
        .child(
            view()
                .w(px(48.0))
                .h(px(48.0))
                .items_center()
                .justify_center()
                .rounded(px(24.0))
                .bg(token("accent-bg"))
                .text_color(move || theme().primary)
                .child(icon.sized(22.0)),
        )
        .child(
            text(title)
                .text_size(px(15.0))
                .font_weight(FontWeight::SEMIBOLD),
        )
        .child(
            text(hint)
                .max_w(px(360.0))
                .text_size(px(13.0))
                .text_center()
                .text_color(token("text-muted")),
        )
        .child(view().pt(px(6.0)).child(action))
}
