//! The overview's statistics tab: token use of the last 7, 30 or 90 days
//! as the core recorded it (`docs/specs/M5-overview-schedules.md` §2.2).

use std::fmt;

use helm_protocol::core::UsageQuery;
use helm_protocol::model::{
    AccountUsage, DayUsage, ModelUsage, UsageSummary, UsageTotals,
};
use nsh_base::theme;
use nsh_core::prelude::*;
use nsh_core::t;
use typed_builder::TypedBuilder;

use crate::{BODY, SMALL, Workspace, token, ui};

/// Height of the tallest day's bar.
const CHART_HEIGHT: f32 = 140.0;

/// The ranges offered, in days.
const RANGES: [(u32, &str); 3] = [(7, "7 天"), (30, "30 天"), (90, "90 天")];

/// What the statistics tab holds.
#[derive(Clone, Copy, TypedBuilder)]
pub(crate) struct UsageView {
    /// How many days back.
    #[builder(default = signal(7))]
    days: Signal<u32>,
    /// One agent's use, or every agent's.
    #[builder(default = signal(None))]
    agent: Signal<Option<String>>,
    /// The last summary read.
    #[builder(default = signal(None))]
    summary: Signal<Option<UsageSummary>>,
    /// Bumped when a turn records use, so a shown summary reloads.
    #[builder(default = signal(0))]
    stale: Signal<u64>,
    /// Why the last read failed.
    #[builder(default = signal(None))]
    notice: Signal<Option<String>>,
}

impl UsageView {
    /// A turn recorded use: a shown summary reads again.
    pub(crate) fn changed(self) {
        self.stale.update(|stale| *stale += 1);
    }

    /// The summary's value of `read`, or its default before one is read.
    fn read<T: Default>(self, read: impl Fn(&UsageSummary) -> T) -> T {
        self.summary
            .with(|summary| summary.as_ref().map(read))
            .unwrap_or_default()
    }
}

/// A token count as the page writes it: `950`, `12.3K`, `4.5M`.
struct Tokens(i64);

impl fmt::Display for Tokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let n = self.0 as f64;
        match self.0.abs() {
            0..1_000 => write!(f, "{}", self.0),
            1_000..1_000_000 => write!(f, "{:.1}K", n / 1e3),
            _ => write!(f, "{:.1}M", n / 1e6),
        }
    }
}

/// A cost in millionths, `—` when none was reported. `shortcut:` shown
/// in dollars, the only currency agents report today; keep the currency
/// in `usage` once one reports another.
struct Micros(Option<i64>);

impl fmt::Display for Micros {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            None => f.write_str("—"),
            Some(micros) if micros > 0 && micros < 10_000 => {
                f.write_str("<$0.01")
            }
            Some(micros) => write!(f, "${:.2}", micros as f64 / 1e6),
        }
    }
}

impl Workspace {
    /// The statistics tab: range and agent, three figures, the daily
    /// chart and the model and account tables. Reads the summary while
    /// shown, again whenever the choice changes or a turn records use.
    pub(crate) fn usage_panel(self) -> impl IntoElement {
        let usage = self.overview.usage;
        effect(move || {
            let query = UsageQuery {
                days: usage.days.get(),
                agent_id: usage.agent.get(),
            };
            // Read only to run again when it changes.
            let _ = usage.stale.get();
            self.request(query, usage.notice, move |_, summary| {
                usage.notice.set(None);
                usage.summary.set(Some(summary));
            });
        });
        scroll().flex_1().child(
            view()
                .pb(px(24.0))
                .gap(px(16.0))
                .child(self.usage_toolbar())
                .child(when(
                    move || usage.notice.with(Option::is_some),
                    move || {
                        ui::empty_note(move || {
                            usage.notice.get().unwrap_or_default()
                        })
                    },
                ))
                .child(self.usage_figures())
                .child(self.usage_chart())
                .child(self.model_table())
                .child(self.account_table()),
        )
    }

    /// The range switch and the agent chips.
    fn usage_toolbar(self) -> impl IntoElement {
        let usage = self.overview.usage;
        let agent_chip = move |label: String, agent: Option<String>| {
            let chosen = agent.clone();
            ui::chip(
                label,
                move || usage.agent.with(|now| *now == chosen),
                move || usage.agent.set(agent.clone()),
            )
        };
        view()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(8.0))
            .child(ui::segmented(
                &RANGES,
                move || usage.days.get(),
                move |days| usage.days.set(days),
            ))
            .child(agent_chip(t!("全部").to_owned(), None))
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
                    agent_chip(agent.name, Some(agent.id))
                },
            ))
    }

    /// Total tokens, cost and cache hits of the range.
    fn usage_figures(self) -> impl IntoElement {
        let usage = self.overview.usage;
        let figure = |caption: String,
                      value: Box<dyn Fn() -> String>,
                      foot: Box<dyn Fn() -> String>| {
            view()
                .flex_1()
                .min_w(px(180.0))
                .p(px(14.0))
                .gap(px(4.0))
                .rounded(px(10.0))
                .border_1()
                .border_color(move || theme().border)
                .bg(token("surface"))
                .label(caption.clone())
                .child(
                    text(caption)
                        .text_size(px(SMALL))
                        .text_color(token("text-muted")),
                )
                .child(
                    text(value)
                        .text_size(px(22.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .tabular_nums(),
                )
                .child(
                    text(foot).text_size(px(SMALL)).text_color(token("text-3")),
                )
        };
        let totals = move || usage.read(|summary| summary.totals.clone());
        view()
            .flex_row()
            .flex_wrap()
            .gap(px(12.0))
            .child(figure(
                t!("总 token").to_owned(),
                Box::new(move || Tokens(totals().tokens()).to_string()),
                Box::new(move || t!("%{n} 个回合", n = totals().turns)),
            ))
            .child(figure(
                t!("费用").to_owned(),
                Box::new(move || Micros(totals().cost_micros).to_string()),
                Box::new(move || {
                    let totals = totals();
                    t!(
                        "%{priced}/%{turns} 个回合有费用数据",
                        priced = totals.priced_turns,
                        turns = totals.turns
                    )
                }),
            ))
            .child(figure(
                t!("缓存命中").to_owned(),
                Box::new(move || {
                    let totals = totals();
                    match totals.input_tokens {
                        0 => "—".to_owned(),
                        input => format!(
                            "{:.0}%",
                            totals.cached_tokens as f64 * 100.0 / input as f64
                        ),
                    }
                }),
                Box::new(|| t!("缓存 token ÷ 输入 token")),
            ))
    }

    /// One bar per day, input under output, scaled to the busiest day.
    fn usage_chart(self) -> impl IntoElement {
        let usage = self.overview.usage;
        let busiest = move || {
            usage
                .read(|summary| {
                    summary.days.iter().map(|day| day.totals.tokens()).max()
                })
                .unwrap_or_default()
                .max(1)
        };
        let height = move |tokens: i64| {
            px(CHART_HEIGHT * tokens as f32 / busiest() as f32)
        };
        // Labelled every day in a short range, weekly in a long one.
        let every = move || {
            if usage.read(|summary| summary.days.len()) > 14 {
                7
            } else {
                1
            }
        };
        let legend = |caption: String, opacity: f32| {
            view()
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .child(
                    view()
                        .w(px(8.0))
                        .h(px(8.0))
                        .rounded(px(2.0))
                        .bg(move || theme().primary.opacity(opacity)),
                )
                .child(
                    text(caption)
                        .text_size(px(SMALL))
                        .text_color(token("text-muted")),
                )
        };
        ui::card_section(
            t!("每天的 token"),
            view()
                .gap(px(8.0))
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(12.0))
                        .child(
                            text(move || {
                                t!("最多 %{n}", n = Tokens(busiest()))
                            })
                            .flex_1()
                            .text_size(px(SMALL))
                            .text_color(token("text-3")),
                        )
                        .child(legend(t!("输入"), 0.45))
                        .child(legend(t!("输出"), 1.0)),
                )
                .child(
                    view()
                        .h(px(CHART_HEIGHT + 18.0))
                        .flex_row()
                        .gap(px(2.0))
                        .border_b_1()
                        .border_b_color(move || theme().border)
                        .child(each(
                            move || {
                                usage.read(|summary| {
                                    summary
                                        .days
                                        .iter()
                                        .cloned()
                                        .enumerate()
                                        .collect::<Vec<_>>()
                                })
                            },
                            |(_, day): &(usize, DayUsage)| day.day.clone(),
                            move |row, _| self.day_column(row, height, every),
                        )),
                ),
        )
    }

    /// One day of the chart: a slim bar, input under output, over the
    /// day's date when it is one of every `every`th.
    fn day_column(
        self,
        row: ReadSignal<(usize, DayUsage)>,
        height: impl Fn(i64) -> Points + Copy + 'static,
        every: impl Fn() -> usize + Copy + 'static,
    ) -> impl IntoElement {
        let day =
            move |read: fn(&DayUsage) -> i64| row.with(|(_, day)| read(day));
        let shown = move || {
            row.with(|(_, day)| {
                t!(
                    "%{day}：输入 %{input}，输出 %{output}",
                    day = day.day,
                    input = Tokens(day.totals.input_tokens),
                    output = Tokens(day.totals.output_tokens)
                )
            })
        };
        // Full height, bars at its foot: an empty day is still a column to
        // hover and read.
        view()
            .flex_1()
            .h_full()
            .min_w(px(2.0))
            .items_center()
            .justify_end()
            .gap(px(4.0))
            .label(move || SharedString::from(shown()))
            .child(
                view()
                    .w_full()
                    .max_w(px(28.0))
                    .child(
                        view()
                            .h(move || height(day(|d| d.totals.output_tokens)))
                            .rounded_t(px(3.0))
                            .bg(move || theme().primary),
                    )
                    .child(
                        view()
                            .h(move || height(day(|d| d.totals.input_tokens)))
                            .bg(move || theme().primary.opacity(0.45)),
                    ),
            )
            .child(
                text(move || {
                    row.with(|(index, day)| {
                        // `YYYY-MM-DD` shown as `MM-DD`.
                        if index % every() == 0 {
                            day.day.get(5..).unwrap_or(&day.day).to_owned()
                        } else {
                            String::new()
                        }
                    })
                })
                .h(px(14.0))
                .text_size(px(10.0))
                .tabular_nums()
                .text_color(token("text-3")),
            )
    }

    /// Use per agent and model.
    fn model_table(self) -> impl IntoElement {
        let usage = self.overview.usage;
        ui::card_section(
            t!("按模型"),
            each(
                move || usage.read(|summary| summary.models.clone()),
                |row: &ModelUsage| format!("{}/{:?}", row.agent_id, row.model),
                move |row, _| {
                    let ModelUsage {
                        agent_id, model, ..
                    } = row.get_untracked();
                    let model = model.unwrap_or_else(|| t!("未知模型"));
                    self.usage_row(
                        format!("{model} · {}", self.agent_called(&agent_id)),
                        move || row.with(|row| row.totals.clone()),
                    )
                },
            ),
        )
    }

    /// Use per account, the default login named so.
    fn account_table(self) -> impl IntoElement {
        let usage = self.overview.usage;
        ui::card_section(
            t!("按账号"),
            each(
                move || usage.read(|summary| summary.accounts.clone()),
                |row: &AccountUsage| {
                    format!("{}/{:?}", row.agent_id, row.account_id)
                },
                move |row, _| {
                    let AccountUsage {
                        agent_id,
                        account_id,
                        ..
                    } = row.get_untracked();
                    let account = match &account_id {
                        None => t!("默认登录"),
                        Some(id) => {
                            self.accounts.accounts.with_untracked(|all| {
                                all.iter()
                                    .find(|account| &account.id == id)
                                    .map_or_else(
                                        || id.0.clone(),
                                        |a| a.label.clone(),
                                    )
                            })
                        }
                    };
                    self.usage_row(
                        format!("{account} · {}", self.agent_called(&agent_id)),
                        move || row.with(|row| row.totals.clone()),
                    )
                },
            ),
        )
    }

    /// One table row: what it counts, then turns, tokens and cost, read
    /// from `totals` as the summary changes under the row's key.
    fn usage_row(
        self,
        name: String,
        totals: impl Fn() -> UsageTotals + Copy + 'static,
    ) -> impl IntoElement {
        let cells: [Box<dyn Fn() -> String>; 3] = [
            Box::new(move || t!("%{n} 个回合", n = totals().turns)),
            Box::new(move || Tokens(totals().tokens()).to_string()),
            Box::new(move || Micros(totals().cost_micros).to_string()),
        ];
        view()
            .min_h(px(30.0))
            .flex_row()
            .items_center()
            .gap(px(12.0))
            .border_b_1()
            .border_b_color(move || theme().border)
            .child(text(name).flex_1().text_size(px(BODY)).truncate())
            .children(cells.map(|cell| {
                text(cell)
                    .w(px(96.0))
                    .text_size(px(SMALL))
                    .tabular_nums()
                    .text_color(token("text-muted"))
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::{Micros, Tokens};

    #[test]
    fn counts_and_costs_read_short() {
        let tokens =
            [0, 999, 1_000, 12_345, 4_500_000].map(|n| Tokens(n).to_string());
        assert_eq!(tokens, ["0", "999", "1.0K", "12.3K", "4.5M"]);
        let costs = [None, Some(0), Some(9_999), Some(1_250_000)]
            .map(|micros| Micros(micros).to_string());
        assert_eq!(costs, ["—", "$0.00", "<$0.01", "$1.25"]);
    }
}
