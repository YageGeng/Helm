//! The overview page: what stands now, and token use over the last days
//! (`docs/specs/M5-overview-schedules.md` §2–3).

mod now;
mod usage;

use nsh_core::prelude::*;
use nsh_core::t;
use typed_builder::TypedBuilder;

use crate::{Workspace, ui};

use self::now::Section;
pub(crate) use self::usage::UsageView;

/// The overview's two tabs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum OverviewTab {
    #[default]
    Now,
    Stats,
}

/// What the overview page holds.
#[derive(Clone, Copy, TypedBuilder)]
pub(crate) struct Overview {
    #[builder(default = signal(OverviewTab::default()))]
    tab: Signal<OverviewTab>,
    /// The figure pressed on the "now" tab: only its card shows.
    #[builder(default = signal(None))]
    focus: Signal<Option<Section>>,
    /// The statistics tab.
    #[builder(default = UsageView::builder().build())]
    pub(crate) usage: UsageView,
}

impl Workspace {
    /// The overview page: its header with the tab switch over the tab.
    pub(crate) fn overview_page(self) -> impl IntoElement {
        let tab = self.overview.tab;
        view()
            .flex_1()
            .px(px(24.0))
            .pt(px(20.0))
            .gap(px(16.0))
            .child(ui::page_header(
                t!("总览"),
                t!("此刻的状态与最近的用量"),
                ui::segmented(
                    &[(OverviewTab::Now, "现在"), (OverviewTab::Stats, "统计")],
                    move || tab.get(),
                    move |picked| tab.set(picked),
                ),
            ))
            .child(when(
                move || tab.get() == OverviewTab::Now,
                move || self.now_panel(),
            ))
            .child(when(
                move || tab.get() == OverviewTab::Stats,
                move || self.usage_panel(),
            ))
    }
}
