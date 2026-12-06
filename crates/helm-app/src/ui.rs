//! Antumi's shared controls, drawn from the theme tokens: text buttons,
//! icon buttons, segmented choices, tags, count pills and page headers.
//! Every page builds on these so sizes and states stay alike.

use nsh_base::theme;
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
                                theme().foreground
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

/// A page's header row (Antumi `.page-header`): an 18px title, a muted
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
                        .text_size(px(18.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .truncate(),
                )
                .child(
                    text(subtitle)
                        .text_size(px(SMALL))
                        .text_color(token("text-3")),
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
/// fields, the search box's tabs;
/// `selected` fills it.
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
                token("border-2")()
            } else {
                theme().border
            }
        })
        .bg(move || {
            if fill() {
                token("fill-2")()
            } else {
                token("surface")()
            }
        })
        .hover(|s| s.bg(token("fill")))
        .label(label.clone())
        .on_press(on_press)
        .child(text(label).text_size(px(13.0)).text_color(move || {
            if ink() {
                theme().foreground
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
