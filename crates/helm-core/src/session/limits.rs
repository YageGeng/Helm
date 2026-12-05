//! Usage limits (`docs/specs/M5-accounts.md` §3.5): which account a
//! conversation moves to when its quota runs out, when it goes on by
//! itself, and the timers that make it go on.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

use helm_protocol::model::{
    Account, AccountId, AccountQuota, ConversationId, UsageLimitItem,
};
use tokio::task::AbortHandle;

/// What the core says when it goes on after a limit (Antumi's
/// `CONTINUE_TEXT`).
pub(super) const CONTINUE_TEXT: &str = "I hit my usage limit while you were working, but it has reset now. Please continue from where you left off.";
/// How long after the reset the core goes on, so the quota is back.
const GRACE_MS: i64 = 5_000;
/// `shortcut:` a limit with no reset time from the agent or a reading is
/// tried again after this, as Antumi does; read the reset from the
/// agent's other messages if retries prove too eager.
const UNKNOWN_RESET_MS: i64 = 15 * 60_000;
/// Limits in a row, with no turn finishing between, the core goes on
/// from by itself; the next is left to the user.
const AUTO_CONTINUE_LIMIT: u32 = 3;
/// A window at or above this share is used up.
const FULL_PERCENT: f64 = 100.0;

/// The accounts a conversation may move to and their last quota
/// readings, at `now` (Unix milliseconds).
pub(super) struct AccountPick<'a> {
    pub(super) accounts: &'a [Account],
    pub(super) quotas: &'a [AccountQuota],
    pub(super) now: i64,
}

impl<'a> AccountPick<'a> {
    /// The last reading of `id`, if any.
    fn quota(&self, id: &AccountId) -> Option<&AccountQuota> {
        self.quotas.iter().find(|quota| &quota.account_id == id)
    }

    /// When `id`'s used-up windows are all back, if its reading shows one
    /// used up with a known reset.
    pub(super) fn spent_until(&self, id: &AccountId) -> Option<i64> {
        self.quota(id)?
            .windows
            .iter()
            .filter(|window| window.used_percent >= FULL_PERCENT)
            .filter_map(|window| window.resets_at)
            .filter(|at| *at > self.now)
            .max()
    }

    /// Whether `account` cannot run now: marked limited, or a window of
    /// its reading used up and not yet reset.
    fn exhausted(&self, account: &Account) -> bool {
        let marked = account.limited_until.is_some_and(|at| at > self.now);
        let full = self.quota(&account.id).is_some_and(|quota| {
            quota.windows.iter().any(|window| {
                window.used_percent >= FULL_PERCENT
                    && window.resets_at.is_none_or(|at| at > self.now)
            })
        });
        marked || full
    }

    /// How much of `id`'s fullest window is used; 0 without a reading.
    fn used(&self, id: &AccountId) -> f64 {
        self.quota(id)
            .into_iter()
            .flat_map(|quota| &quota.windows)
            .map(|window| window.used_percent)
            .fold(0.0, f64::max)
    }

    /// The account of `agent_id` to move to from `current` (Antumi's
    /// `pickAccount`): signed in and not used up; the least used, then the
    /// one idle longest, then the oldest. The user's own login is never
    /// picked: Helm does not read its quota.
    pub(super) fn pick(
        &self,
        agent_id: &str,
        current: Option<&AccountId>,
    ) -> Option<&'a Account> {
        self.accounts
            .iter()
            .filter(|account| {
                account.agent_id == agent_id
                    && account.email.is_some()
                    && Some(&account.id) != current
                    && !self.exhausted(account)
            })
            // `min_by` keeps the first of equals, so ties go to the oldest.
            .min_by(|a, b| {
                self.used(&a.id).total_cmp(&self.used(&b.id)).then_with(|| {
                    // Never used is idle longest.
                    let idle = |account: &Account| {
                        account.last_used_at.unwrap_or(i64::MIN)
                    };
                    idle(a).cmp(&idle(b))
                })
            })
    }
}

/// The `streak`-th limit in a row, its quota back at `resets_at`, seen at
/// `now` (Unix milliseconds).
#[derive(Debug, Clone, Copy)]
pub(super) struct LimitHit {
    pub(super) resets_at: Option<i64>,
    pub(super) streak: u32,
    pub(super) now: i64,
}

impl LimitHit {
    /// When the quota is taken to be back.
    pub(super) fn back_at(self) -> i64 {
        self.resets_at
            .map_or(self.now + UNKNOWN_RESET_MS, |at| at.max(self.now))
    }

    /// Whether the core still goes on by itself, by moving or waiting.
    pub(super) fn goes_on(self) -> bool {
        self.streak <= AUTO_CONTINUE_LIMIT
    }

    /// When to go on on the same account: a little after the reset.
    pub(super) fn continue_at(self) -> Option<i64> {
        self.goes_on().then(|| self.back_at() + GRACE_MS)
    }
}

/// A go-on waiting for its time: the limit item that announced it and
/// the timer that sends it.
pub(super) struct Pending {
    pub(super) seq: i64,
    pub(super) item: UsageLimitItem,
    pub(super) timer: AbortHandle,
}

/// Each conversation's limits in a row and its waiting go-on. Kept in
/// memory: a restart starts the count over (as in Antumi) and reloads the
/// waiting ones from their items.
#[derive(Default)]
struct Streak {
    count: u32,
    pending: Option<Pending>,
}

/// Every conversation's [`Streak`].
#[derive(Default)]
pub(super) struct Resumes {
    streaks: Mutex<HashMap<ConversationId, Streak>>,
}

impl Resumes {
    /// Runs `edit` on `id`'s streak under the lock, then drops a streak
    /// left with nothing in it, so only conversations in a limit are kept.
    fn with<R>(
        &self,
        id: &ConversationId,
        edit: impl FnOnce(&mut Streak) -> R,
    ) -> R {
        let mut streaks =
            self.streaks.lock().unwrap_or_else(PoisonError::into_inner);
        let streak = streaks.entry(id.clone()).or_default();
        let result = edit(streak);
        if streak.count == 0 && streak.pending.is_none() {
            streaks.remove(id);
        }
        result
    }

    /// Counts a limit; how many in a row now.
    pub(super) fn hit(&self, id: &ConversationId) -> u32 {
        self.with(id, |streak| {
            streak.count += 1;
            streak.count
        })
    }

    /// A turn finished or the user acted: the count starts over.
    pub(super) fn settle(&self, id: &ConversationId) {
        self.with(id, |streak| streak.count = 0);
    }

    /// Keeps `pending` as `id`'s waiting go-on, stopping an earlier one.
    pub(super) fn wait(&self, id: &ConversationId, pending: Pending) {
        if let Some(earlier) =
            self.with(id, |streak| streak.pending.replace(pending))
        {
            earlier.timer.abort();
        }
    }

    /// Takes `id`'s waiting go-on and stops its timer.
    pub(super) fn take(&self, id: &ConversationId) -> Option<Pending> {
        let pending = self.with(id, |streak| streak.pending.take())?;
        pending.timer.abort();
        Some(pending)
    }

    /// The timer of item `seq` fired: whether it is still the one waiting,
    /// which it then no longer is.
    pub(super) fn fired(&self, id: &ConversationId, seq: i64) -> bool {
        self.with(id, |streak| {
            let current = streak
                .pending
                .as_ref()
                .is_some_and(|pending| pending.seq == seq);
            if current {
                streak.pending = None;
            }
            current
        })
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use helm_protocol::model::QuotaWindow;

    use super::*;

    /// A signed-in codex account last used at `used_at`.
    fn account(id: &str, used_at: Option<i64>) -> Account {
        Account::builder()
            .id(AccountId(id.to_owned()))
            .agent_id("codex-acp")
            .label(id)
            .email(Some(format!("{id}@example.invalid")))
            .home_dir(PathBuf::from("/tmp/x"))
            .last_used_at(used_at)
            .created_at(0)
            .build()
    }

    /// A reading of `id` with one window used `percent`, resetting at
    /// `resets_at`.
    fn quota(id: &str, percent: f64, resets_at: Option<i64>) -> AccountQuota {
        AccountQuota {
            account_id: AccountId(id.to_owned()),
            windows: vec![QuotaWindow {
                kind: "five_hour".to_owned(),
                used_percent: percent,
                resets_at,
            }],
            checked_at: 0,
            error: None,
        }
    }

    /// The id `pick` chooses, as text.
    fn picked(pick: &AccountPick<'_>, current: Option<&str>) -> Option<String> {
        let current = current.map(|id| AccountId(id.to_owned()));
        pick.pick("codex-acp", current.as_ref())
            .map(|account| account.id.0.clone())
    }

    #[test]
    fn the_least_used_then_longest_idle_account_is_picked() {
        let accounts = [
            account("a", Some(50)),
            account("b", Some(10)),
            account("c", Some(20)),
        ];
        let quotas = [quota("a", 10.0, None), quota("b", 40.0, None)];
        let pick = AccountPick {
            accounts: &accounts,
            quotas: &quotas,
            now: 100,
        };
        // c has no reading, so counts as unused.
        assert_eq!(picked(&pick, Some("a")).as_deref(), Some("c"));
        // Equal use: the one idle longest.
        let quotas = [];
        let pick = AccountPick {
            quotas: &quotas,
            ..pick
        };
        assert_eq!(picked(&pick, None).as_deref(), Some("b"));
        assert_eq!(picked(&pick, Some("b")).as_deref(), Some("c"));
    }

    #[test]
    fn used_up_signed_out_and_other_agents_accounts_are_skipped() {
        let mut limited = account("limited", None);
        limited.limited_until = Some(200);
        let mut signed_out = account("signed_out", None);
        signed_out.email = None;
        let mut claude = account("claude", None);
        claude.agent_id = "claude-acp".to_owned();
        let full = account("full", None);
        let lapsed = account("lapsed", Some(99));
        let accounts = [limited, signed_out, claude, full, lapsed];
        let quotas = [
            quota("full", 100.0, Some(150)),
            quota("lapsed", 100.0, Some(50)),
        ];
        let pick = AccountPick {
            accounts: &accounts,
            quotas: &quotas,
            now: 100,
        };
        // Only the account whose full window already reset is left.
        assert_eq!(picked(&pick, None).as_deref(), Some("lapsed"));
        assert_eq!(picked(&pick, Some("lapsed")), None);
        assert_eq!(pick.spent_until(&AccountId("full".to_owned())), Some(150));
        assert_eq!(pick.spent_until(&AccountId("lapsed".to_owned())), None);
        // A mark that has passed no longer counts.
        let later = AccountPick { now: 300, ..pick };
        assert_eq!(picked(&later, Some("lapsed")).as_deref(), Some("limited"));
    }

    #[test]
    fn the_core_goes_on_after_the_reset_three_times_in_a_row() {
        let hit = |resets_at, streak| LimitHit {
            resets_at,
            streak,
            now: 1_000,
        };
        assert_eq!(hit(Some(60_000), 1).continue_at(), Some(65_000));
        // A reset already passed goes on soon after now.
        assert_eq!(hit(Some(10), 1).continue_at(), Some(6_000));
        // No reset time: try again after a while.
        assert_eq!(
            hit(None, 3).continue_at(),
            Some(1_000 + 15 * 60_000 + 5_000)
        );
        assert_eq!(hit(None, 4).continue_at(), None);
        assert!(!hit(None, 4).goes_on());
    }

    #[tokio::test]
    async fn only_the_waiting_timer_fires_and_the_count_starts_over() {
        let resumes = Resumes::default();
        let id = ConversationId("c".to_owned());
        assert_eq!(resumes.hit(&id), 1);
        assert_eq!(resumes.hit(&id), 2);
        resumes.settle(&id);
        assert!(resumes.streaks.lock().unwrap().is_empty(), "nothing kept");
        assert_eq!(resumes.hit(&id), 1);

        let pending = |seq| Pending {
            seq,
            item: UsageLimitItem {
                resets_at: None,
                switched_to: None,
                continue_at: Some(1),
            },
            timer: tokio::spawn(std::future::pending::<()>()).abort_handle(),
        };
        resumes.wait(&id, pending(1));
        resumes.wait(&id, pending(2));
        assert!(!resumes.fired(&id, 1), "replaced by item 2");
        assert!(resumes.fired(&id, 2));
        assert!(!resumes.fired(&id, 2), "fires once");
        resumes.wait(&id, pending(3));
        assert_eq!(resumes.take(&id).map(|pending| pending.seq), Some(3));
        assert!(resumes.take(&id).is_none());
    }
}
