//! Settings → 账号 and the composer's account picker
//! (`docs/specs/M5-accounts.md` §3.7): accounts listed by agent, added
//! and re-signed in through a login terminal in the right panel.

use std::fmt;

use helm_protocol::core::{
    AddAccount, DeleteAccount, ListAccounts, ListQuotas, LoginAccount,
    LoginEnded, LoginOutcome, RenameAccount, SetConversationAccount,
};
use helm_protocol::model::{Account, AccountId, AccountQuota, QuotaWindow};
use nsh_base::{input, theme};
use nsh_core::prelude::*;
use nsh_core::t;
use typed_builder::TypedBuilder;

use crate::chat::ChatPane;
use crate::ui::{self, Tone};
use crate::{BODY, Icon, PAGE_READING, SMALL, Workspace, token};

/// The agents whose accounts Helm keeps apart, as the core's adapters
/// support them.
const ACCOUNT_AGENTS: [&str; 2] = ["codex-acp", "claude-acp"];
/// The composer picker key of the account choice.
pub(crate) const ACCOUNT_PICKER: &str = "account";
/// The quota windows a row shows, by kind, and their captions' keys.
const QUOTA_BARS: [(&str, &str); 2] =
    [("five_hour", "5 小时"), ("seven_day", "7 天")];
/// How wide a quota bar is.
const QUOTA_BAR_WIDTH: f32 = 72.0;

/// Time left until something, in milliseconds, said in whole minutes,
/// hours or days.
/// `shortcut:` relative, not an "HH:mm" clock time, since the app has no
/// time-zone source; switch once a local-time crate is allowed.
pub(crate) struct Wait(pub(crate) i64);

impl fmt::Display for Wait {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let minutes = ((self.0.max(0) + 59_999) / 60_000).max(1);
        let (hours, days) = (minutes / 60, minutes / 1440);
        match () {
            () if hours < 1 => f.write_str(&t!("%{m} 分钟", m = minutes)),
            () if days < 1 => f.write_str(&t!(
                "%{h} 小时 %{m} 分",
                h = hours,
                m = minutes % 60
            )),
            () => f.write_str(&t!("%{n} 天", n = days)),
        }
    }
}

/// What the accounts section holds.
#[derive(Clone, Copy, TypedBuilder)]
pub(crate) struct AccountBook {
    /// Every account, by agent then age.
    #[builder(default = signal(Vec::new()))]
    pub(crate) accounts: Signal<Vec<Account>>,
    /// The agent choice of "add account" is open.
    #[builder(default = signal(false))]
    adding: Signal<bool>,
    /// The account being renamed, and the name typed so far.
    #[builder(default = signal(None))]
    renaming: Signal<Option<(AccountId, String)>>,
    /// The account whose deletion waits for confirmation.
    #[builder(default = signal(None))]
    deleting: Signal<Option<AccountId>>,
    /// What the last action did or why it failed.
    #[builder(default = signal(None))]
    notice: Signal<Option<String>>,
    /// The last quota reading of each account that has one.
    #[builder(default = signal(Vec::new()))]
    quotas: Signal<Vec<AccountQuota>>,
}

impl Workspace {
    /// Loads every account once connected.
    pub(crate) async fn load_accounts(self) {
        let Some(client) = self.client() else {
            return;
        };
        match client.call(ListAccounts {}).await {
            Ok(accounts) => {
                tracing::info!("loaded {} accounts", accounts.len());
                self.accounts.accounts.set(accounts);
            }
            Err(error) => tracing::warn!("loading accounts failed: {}", error),
        }
    }

    /// Loads every account's last quota reading; run as the settings page
    /// opens.
    async fn load_quotas(self) {
        let Some(client) = self.client() else {
            return;
        };
        match client.call(ListQuotas {}).await {
            Ok(quotas) => {
                tracing::info!("loaded {} quota readings", quotas.len());
                self.accounts.quotas.set(quotas);
            }
            Err(error) => tracing::warn!("loading quotas failed: {}", error),
        }
    }

    /// Keeps `quota` as its account's latest reading.
    pub(crate) fn quota_read(self, quota: AccountQuota) {
        self.accounts.quotas.update(|quotas| {
            match quotas
                .iter_mut()
                .find(|held| held.account_id == quota.account_id)
            {
                Some(held) => *held = quota,
                None => quotas.push(quota),
            }
        });
    }

    /// Says how a login ended.
    pub(crate) fn login_ended(self, ended: LoginEnded) {
        tracing::debug!(
            "login of account {} ended: {:?}",
            ended.account_id,
            ended.outcome
        );
        self.accounts.notice.set(Some(match ended.outcome {
            LoginOutcome::SignedIn { email } => {
                t!("已登录 %{email}", email = email)
            }
            LoginOutcome::Unchanged => {
                t!("登录未完成，账号保持原样").to_owned()
            }
            LoginOutcome::NotSignedIn => {
                t!("登录未完成，已移除这个账号").to_owned()
            }
            LoginOutcome::Duplicate { email } => {
                t!("%{email} 已经添加过，已移除重复的账号", email = email)
            }
        }));
    }

    /// Accounts of `agent_id`.
    fn accounts_of(self, agent_id: &str) -> Vec<Account> {
        self.accounts.accounts.with(|accounts| {
            accounts
                .iter()
                .filter(|account| account.agent_id == agent_id)
                .cloned()
                .collect()
        })
    }

    /// Adds an account of `agent_id`, then opens its login terminal.
    fn add_account(self, agent_id: &'static str) {
        self.accounts.adding.set(false);
        let count = untracked(|| self.accounts_of(agent_id).len());
        let label = format!("{} {}", self.agent_called(agent_id), count + 1);
        tracing::info!("adding a {} account", agent_id);
        self.request(
            AddAccount {
                agent_id: agent_id.to_owned(),
                label,
            },
            self.accounts.notice,
            |workspace, account| workspace.login_account(account.id),
        );
    }

    /// Opens the login terminal of `account_id` in the right panel.
    fn login_account(self, account_id: AccountId) {
        self.accounts.notice.set(Some(
            t!("在右侧终端里完成登录，结束后会读取账号身份").to_owned(),
        ));
        self.request(
            LoginAccount { account_id },
            self.accounts.notice,
            |workspace, opened| workspace.show_terminal(opened),
        );
    }

    /// Saves the name typed for the account being renamed.
    fn save_name(self) {
        let Some((account_id, label)) = self.accounts.renaming.get_untracked()
        else {
            return;
        };
        self.accounts.renaming.set(None);
        self.request(
            RenameAccount { account_id, label },
            self.accounts.notice,
            |_, _| {},
        );
    }

    /// Deletes the account waiting for confirmation.
    fn delete_account(self) {
        let Some(account_id) = self.accounts.deleting.get_untracked() else {
            return;
        };
        self.accounts.deleting.set(None);
        self.request(
            DeleteAccount { account_id },
            self.accounts.notice,
            |_, _| {},
        );
    }

    /// The settings page: for now its 账号 section.
    pub(crate) fn settings_page(self) -> impl IntoElement {
        let book = self.accounts;
        self.task(self.load_quotas());
        view()
            .flex_1()
            .px(px(24.0))
            .pt(px(20.0))
            .gap(px(16.0))
            .child(ui::page_header(t!("设置"), t!("账号与偏好"), view()))
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        text(t!("账号"))
                            .text_size(px(BODY))
                            .font_weight(FontWeight::SEMIBOLD)
                            .flex_1(),
                    )
                    .child(ui::button(
                        t!("添加账号"),
                        Some(Icon::Plus),
                        Tone::Primary,
                        move || book.adding.update(|open| *open = !*open),
                    )),
            )
            .child(when(
                move || book.adding.get(),
                move || {
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(ui::empty_note(t!("选择智能体：")))
                        .children(ACCOUNT_AGENTS.map(|agent_id| {
                            ui::chip(
                                self.agent_called(agent_id),
                                || false,
                                move || self.add_account(agent_id),
                            )
                        }))
                },
            ))
            .child(when(
                move || book.notice.with(Option::is_some),
                move || {
                    text(move || book.notice.get().unwrap_or_default())
                        .text_size(px(SMALL))
                        .text_color(token("text-muted"))
                },
            ))
            .children(
                ACCOUNT_AGENTS.map(|agent_id| self.account_group(agent_id)),
            )
    }

    /// One agent's accounts.
    fn account_group(self, agent_id: &'static str) -> impl IntoElement {
        view()
            .gap(px(6.0))
            .child(
                text(move || self.agent_called(agent_id))
                    .text_size(px(SMALL))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(token("text-muted")),
            )
            .child(when(
                move || self.accounts_of(agent_id).is_empty(),
                || ui::empty_note(t!("还没有账号，使用本机账号")),
            ))
            .child(each(
                move || self.accounts_of(agent_id),
                // Keyed by name too: the actions' spoken labels name it.
                |account| format!("{}/{}", account.id, account.label),
                move |account, _| self.account_row(account),
            ))
    }

    /// One account: its name and identity, and what can be done to it.
    fn account_row(self, account: ReadSignal<Account>) -> impl IntoElement {
        let book = self.accounts;
        let id = account.with_untracked(|account| account.id.clone());
        let (renaming_id, deleting_id) = (id.clone(), id.clone());
        // Memos, so the three action areas share them.
        let renaming = computed(move || {
            book.renaming.with(|open| {
                open.as_ref().is_some_and(|(id, _)| *id == renaming_id)
            })
        });
        let deleting = computed(move || {
            book.deleting
                .with(|open| open.as_ref() == Some(&deleting_id))
        });
        let label = move || account.with(|account| account.label.clone());
        view()
            .px(px(12.0))
            .py(px(10.0))
            .flex_row()
            .items_center()
            .gap(px(10.0))
            .rounded(px(8.0))
            .border_1()
            .border_color(move || theme().border)
            .bg(token("surface"))
            .child(
                view()
                    .flex_1()
                    .gap(px(2.0))
                    .child(
                        text(label)
                            .text_size(px(BODY))
                            .font_weight(FontWeight::MEDIUM)
                            .truncate(),
                    )
                    .child(
                        text(move || {
                            let now = self.now.get();
                            account.with(|account| {
                                let who = account
                                    .email
                                    .clone()
                                    .unwrap_or_else(|| t!("未登录").to_owned());
                                // Marked used up by a turn's usage limit.
                                match account.limited_until {
                                    Some(until) if until > now => format!(
                                        "{who} · {}",
                                        t!(
                                            "受限，%{wait}后恢复",
                                            wait = Wait(until - now)
                                        )
                                    ),
                                    _ => who,
                                }
                            })
                        })
                        .text_size(px(SMALL))
                        .text_color(token("text-muted")),
                    )
                    .child(self.quota_line(id.clone())),
            )
            .child(when(
                move || renaming.get(),
                move || {
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            input()
                                .w(px(180.0))
                                .label(t!("账号名称"))
                                .text_size(px(SMALL))
                                .value(move || {
                                    book.renaming.with(|open| {
                                        open.as_ref()
                                            .map(|(_, name)| name.clone())
                                            .unwrap_or_default()
                                    })
                                })
                                .on_change(move |text: &str| {
                                    book.renaming.update(|open| {
                                        if let Some((_, name)) = open {
                                            *name = text.to_owned();
                                        }
                                    })
                                })
                                .on_submit(move |_: &str| self.save_name()),
                        )
                        .child(ui::button(
                            t!("保存"),
                            None,
                            Tone::Primary,
                            move || self.save_name(),
                        ))
                        .child(ui::button(
                            t!("取消"),
                            None,
                            Tone::Ghost,
                            move || book.renaming.set(None),
                        ))
                },
            ))
            .child(when(
                move || deleting.get(),
                move || {
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(ui::empty_note(t!("会停止使用它的会话")))
                        .child(ui::button(
                            t!("确认删除"),
                            Some(Icon::Trash),
                            Tone::Primary,
                            move || self.delete_account(),
                        ))
                        .child(ui::button(
                            t!("取消"),
                            None,
                            Tone::Ghost,
                            move || book.deleting.set(None),
                        ))
                },
            ))
            .child(when(
                move || !renaming.get() && !deleting.get(),
                move || {
                    let (login_id, rename_id, delete_id) =
                        (id.clone(), id.clone(), id.clone());
                    let name = label();
                    view()
                        .flex_row()
                        .gap(px(2.0))
                        .child(ui::tool(
                            Icon::Refresh,
                            t!("重新登录：%{name}", name = name),
                            28.0,
                            move || self.login_account(login_id.clone()),
                        ))
                        .child(ui::tool(
                            Icon::Pencil,
                            t!("改名：%{name}", name = name),
                            28.0,
                            move || {
                                book.deleting.set(None);
                                book.renaming
                                    .set(Some((rename_id.clone(), label())));
                            },
                        ))
                        .child(ui::tool(
                            Icon::Trash,
                            t!("删除：%{name}", name = name),
                            28.0,
                            move || {
                                book.renaming.set(None);
                                book.deleting.set(Some(delete_id.clone()));
                            },
                        ))
                },
            ))
    }
}

impl Workspace {
    /// An account's two quota bars, or 额度未知 and why when there is no
    /// good reading.
    fn quota_line(self, id: AccountId) -> impl IntoElement {
        // A memo, so the line's parts share one lookup.
        let reading = computed(move || {
            self.accounts.quotas.with(|quotas| {
                quotas.iter().find(|quota| quota.account_id == id).cloned()
            })
        });
        let known = move || {
            reading.with(|quota| {
                quota.as_ref().is_some_and(|quota| quota.error.is_none())
            })
        };
        view()
            .child(when(
                move || !known(),
                move || {
                    view()
                        .flex_row()
                        .gap(px(6.0))
                        .child(ui::empty_note(t!("额度未知")))
                        .child(
                            text(move || {
                                reading
                                    .get()
                                    .and_then(|quota| quota.error)
                                    .unwrap_or_default()
                            })
                            .text_size(px(SMALL))
                            .text_color(token("text-muted"))
                            .truncate(),
                        )
                },
            ))
            .child(when(known, move || {
                view().flex_row().gap(px(12.0)).children(QUOTA_BARS.map(
                    |(kind, caption)| {
                        let window = computed(move || {
                            reading.get().and_then(|quota| {
                                quota
                                    .windows
                                    .into_iter()
                                    .find(|window| window.kind == kind)
                            })
                        });
                        self.quota_bar(t!(caption).to_owned(), window)
                    },
                ))
            }))
    }

    /// One quota bar: its caption, how full it is and when it resets.
    fn quota_bar(
        self,
        caption: String,
        window: Memo<Option<QuotaWindow>>,
    ) -> impl IntoElement {
        let used = move || {
            window.with(|window| {
                window.as_ref().map_or(0.0, |window| window.used_percent)
            })
        };
        let shown = move || match window.get() {
            None => t!("未知").to_owned(),
            Some(window) => {
                let percent = format!("{:.0}%", window.used_percent);
                match window.resets_at {
                    Some(at) => {
                        let left = at - self.now.get();
                        let resets = if left <= 0 {
                            t!("即将重置").to_owned()
                        } else {
                            t!("%{wait}后重置", wait = Wait(left)).to_owned()
                        };
                        format!("{percent} · {resets}")
                    }
                    None => percent,
                }
            }
        };
        view()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .child(
                text(caption)
                    .text_size(px(SMALL))
                    .text_color(token("text-muted")),
            )
            .child(
                view()
                    .w(px(QUOTA_BAR_WIDTH))
                    .h(px(4.0))
                    .rounded(px(2.0))
                    .bg(token("fill"))
                    .child(
                        view()
                            .h_full()
                            .w(move || {
                                px(QUOTA_BAR_WIDTH * used() as f32 / 100.0)
                            })
                            .rounded(px(2.0))
                            .bg(move || theme().primary),
                    ),
            )
            .child(
                text(shown)
                    .text_size(px(SMALL))
                    .text_color(token("text-muted")),
            )
    }
}

impl ChatPane {
    /// The accounts the open conversation's agent can run as, and the one
    /// it is set to; `None` without a conversation or accounts.
    fn account_choices(self) -> Option<(Vec<Account>, Option<AccountId>)> {
        let id = self.conversation.get()?;
        let conversation = self
            .workspace
            .conversations
            .with(|all| all.iter().find(|held| held.id == id).cloned())?;
        let accounts = self.workspace.accounts_of(&conversation.agent_id);
        // One the core moved to is still 自动.
        let chosen = conversation
            .account_id
            .filter(|_| conversation.account_pinned)
            .map(AccountId);
        (!accounts.is_empty()).then_some((accounts, chosen))
    }

    /// The composer's 账号 button, beside the model; shown once the agent
    /// has accounts.
    pub(crate) fn account_button(self) -> impl IntoElement {
        when(
            move || self.account_choices().is_some(),
            move || {
                view()
                    .h(px(24.0))
                    .pl(px(8.0))
                    .pr(px(4.0))
                    .flex_row()
                    .items_center()
                    .gap(px(2.0))
                    .rounded(px(6.0))
                    .text_color(token("text-muted"))
                    .hover(|s| {
                        s.bg(token("fill"))
                            .text_color(move || theme().foreground)
                    })
                    .label(t!("账号"))
                    .on_press(move || {
                        let open = self.picker.get_untracked();
                        self.picker.set(
                            (open.as_deref() != Some(ACCOUNT_PICKER))
                                .then(|| ACCOUNT_PICKER.to_owned()),
                        );
                    })
                    .child(
                        text(move || {
                            let Some((accounts, chosen)) =
                                self.account_choices()
                            else {
                                return String::new();
                            };
                            accounts
                                .iter()
                                .find(|account| {
                                    Some(&account.id) == chosen.as_ref()
                                })
                                .map_or_else(
                                    || t!("自动").to_owned(),
                                    |account| account.label.clone(),
                                )
                        })
                        .text_size(px(SMALL)),
                    )
                    .child(
                        view()
                            .opacity(0.7)
                            .child(Icon::ChevronDown.sized(14.0)),
                    )
            },
        )
    }

    /// Runs the open conversation as `account_id` from its next start.
    fn choose_account(self, account_id: Option<AccountId>) {
        self.picker.set(None);
        let Some(conversation_id) = self.open_id_untracked() else {
            return;
        };
        tracing::info!(
            "conversation {} chooses account {:?}",
            conversation_id,
            account_id
        );
        self.workspace.request(
            SetConversationAccount {
                conversation_id,
                account_id,
            },
            self.notice,
            |_, _| {},
        );
    }

    /// The account choices above the composer: 自动 and each account.
    pub(crate) fn account_list(self) -> impl IntoElement {
        let choices = move || {
            let Some((accounts, chosen)) = self.account_choices() else {
                return Vec::new();
            };
            std::iter::once((None, t!("自动").to_owned()))
                .chain(accounts.iter().map(|account| {
                    // Its name, and who is signed in when known.
                    let shown = match &account.email {
                        Some(email) => format!("{} · {email}", account.label),
                        None => account.label.clone(),
                    };
                    (Some(account.id.clone()), shown)
                }))
                .map(|(id, name)| {
                    let current = id == chosen;
                    (id, name, current)
                })
                .collect::<Vec<_>>()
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
                    .child(each(
                        choices,
                        |(id, name, current)| {
                            format!("{id:?}/{name}/{current}")
                        },
                        move |entry, _| {
                            let (id, name, current) = entry.get_untracked();
                            view()
                                .px(px(8.0))
                                .py(px(6.0))
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .rounded(px(6.0))
                                .hover(|s| s.bg(token("fill")))
                                .label(t!("选择账号：%{name}", name = name))
                                .on_press(move || {
                                    self.choose_account(id.clone())
                                })
                                .child(text(name).text_size(px(13.0)).flex_1())
                                .child(when(
                                    move || current,
                                    || {
                                        view()
                                            .text_color(move || theme().primary)
                                            .child(Icon::Check.sized(16.0))
                                    },
                                ))
                        },
                    )),
            )
    }
}
